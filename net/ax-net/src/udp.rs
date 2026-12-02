//! UDP socket implementation.
//!
//! UDP sockets wrap smoltcp datagram sockets with POSIX-style bind/connect,
//! per-address port ownership, connected-peer filtering, route-aware source
//! selection, and MSG_MORE corking for datagram coalescing.
//!
//! # Bind And Routing Semantics
//!
//! Public binds are checked through `SocketSetWrapper` so wildcard and specific
//! address conflicts match Linux expectations. When a socket is connected or
//! sends to a destination, the control plane selects the source address and
//! device binding from the route table unless the socket was explicitly bound
//! to a concrete local address/interface.
//!
//! # Datagram Semantics
//!
//! smoltcp stores UDP payload plus metadata, while the POSIX surface exposes
//! per-call source addresses, `MSG_TRUNC`, `MSG_PEEK`, `MSG_DONTWAIT`, and
//! `MSG_MORE`. This module is responsible for preserving message boundaries and
//! for filtering connected sockets to their expected peer.
//!
//! # Polling
//!
//! UDP send/recv operations request the unique protocol executor after socket
//! state changes. They do not run the interface poll loop directly.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    task::Waker,
};

use ax_io::prelude::*;
use ax_sync::{Mutex, RawSpinLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use smoltcp::{
    iface::SocketHandle,
    phy::PacketMeta,
    socket::udp::{self as smol, UdpMetadata},
    storage::PacketMetadata,
    wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol},
};

use crate::{
    ConnectStatus, IpCmsg, NetError, NetResult, ReadinessVersion, RecvFlags, RecvOptions,
    SOCKET_SET, SendFlags, SendOptions, Shutdown, SocketAddrEx, SocketDeferPollWake, SocketOps,
    addr::allocate_ephemeral_port,
    config::{DeviceBinding, InterfaceId},
    consts::{UDP_RCVBUF_MAX, UDP_RCVBUF_MIN, UDP_RX_BUF_LEN, UDP_TX_BUF_LEN},
    flush_egress,
    general::GeneralOptions,
    get_control, interface_by_id,
    ip_tos::{EgressIpTosKey, clear_egress_ip_tos, set_egress_ip_tos},
    options::{
        Configurable, GetSocketOption, Ipv4MulticastInterface, Ipv4MulticastMembership,
        SetSocketOption,
    },
    request_poll,
    rx_meta::{ReceivedTrafficClass, received_traffic_class},
};

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = RCV_SHUTDOWN | SEND_SHUTDOWN;

/// Buffered state for MSG_MORE corking: captures the target endpoint
/// and source address at the first MSG_MORE call so the merged datagram
/// is always delivered to the correct peer regardless of subsequent
/// calls' addresses.
struct CorkState {
    buf: Vec<u8>,
    remote: IpEndpoint,
    source: IpAddress,
}

#[derive(Default)]
struct Ipv4MulticastState {
    output: Ipv4MulticastInterface,
    memberships: Vec<(Ipv4Addr, InterfaceId)>,
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    /// Handle into the global smoltcp socket set.
    handle: SocketHandle,
    /// Serializes the multi-step public bind transaction.
    bind_lock: Mutex<()>,
    /// Bound local endpoint as exposed by POSIX socket calls.
    local_addr: Mutex<Option<IpEndpoint>>,
    /// Connected remote endpoint plus selected source address.
    peer_addr: Mutex<Option<(IpEndpoint, IpAddress)>>,
    /// Permanent shutdown bits, published before waking local waiters.
    shutdown_state: AtomicU8,

    /// Shared socket options and blocking helpers.
    general: GeneralOptions,
    /// Multiplexes protocol and timer wakeups to owned poll registrations.
    poll_state: Arc<PollSet>,
    /// Generation published for each socket readiness wake.
    readiness_version: ReadinessVersion,
    /// Egress IP_TOS policies registered for recently used UDP destinations.
    tos_keys: RawSpinLock<Vec<EgressIpTosKey>>,
    /// MSG_MORE corking state: captures endpoint at first MSG_MORE
    /// so the merged datagram always goes to the correct peer.
    // Linux serializes UDP corking with the process-context socket lock. This
    // state may remain held while the global protocol socket is contended, so
    // it must be sleepable rather than an IRQ-disabling raw spin lock.
    // It also serializes sends with write shutdown. When both are needed,
    // peer_addr precedes cork; neither lock may be held across poll wakeups.
    cork: Mutex<Option<CorkState>>,
    /// Membership changes precede service/socket-set locks; the poller never
    /// takes this lock. Each entry owns one shared interface membership.
    multicast: Mutex<Ipv4MulticastState>,
    /// 生效的接收容量（= 请求值 × 2，clamp 到 MIN/MAX），getsockopt 读它
    rx_buf_size: AtomicUsize,
    /// 缩容延迟到队列排空后再真正重建（保住已入队报文）
    pending_resize: AtomicBool,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    pub fn new() -> Self {
        Self {
            handle: SOCKET_SET.add(smol::Socket::new(
                smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_RX_BUF_LEN]),
                smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN]),
            )),
            bind_lock: Mutex::new(()),
            local_addr: Mutex::new(None),
            peer_addr: Mutex::new(None),
            shutdown_state: AtomicU8::new(0),

            general: GeneralOptions::new(2, 2, 17), // SOCK_DGRAM
            poll_state: Arc::new(PollSet::new()),
            readiness_version: ReadinessVersion::new(),
            tos_keys: RawSpinLock::new(Vec::new()),
            cork: Mutex::new(None),
            multicast: Mutex::new(Ipv4MulticastState::default()),
            rx_buf_size: AtomicUsize::new(UDP_RX_BUF_LEN),
            pending_resize: AtomicBool::new(false),
        }
    }

    /// Returns the latest readiness wake generation for edge-triggered pollers.
    pub fn readiness_version(&self) -> u64 {
        self.readiness_version.current()
    }

    /// Restricts this socket to one interface for route selection.
    pub fn bind_device(&self, interface_id: InterfaceId) -> NetResult {
        if interface_by_id(interface_id).is_none() {
            return Err(NetError::NoSuchDevice);
        }
        self.general.set_device_binding(DeviceBinding {
            bound_if: Some(interface_id),
        });
        Ok(())
    }

    /// Borrows the underlying smoltcp UDP socket by handle.
    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.handle, f)
    }
    
    /// Rebuild the smoltcp socket with a new receive buffer size while
    /// preserving bind and multicast settings.
    fn rebuild_rx_buffer(&self, socket: &mut smol::Socket, new_len: usize) {
        let endpoint = socket.endpoint();
        let hop_limit = socket.hop_limit();
        let mcast_hop = socket.multicast_hop_limit();
        let mcast_loop = socket.multicast_loop();

        *socket = smol::Socket::new(
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; new_len]),
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN]),
        );

        if endpoint.port != 0 {
            let _ = socket.bind(endpoint);
        }
        if let Some(hl) = hop_limit {
            socket.set_hop_limit(Some(hl));
        }
        socket.set_multicast_hop_limit(mcast_hop);
        socket.set_multicast_loop(mcast_loop);
    }

    /// Returns the connected peer and cached source address.
    fn remote_endpoint(&self) -> NetResult<(IpEndpoint, IpAddress)> {
        let (endpoint, source) = match self.peer_addr.try_lock() {
            Some(addr) => addr.ok_or(NetError::NotConnected)?,
            None => return Err(NetError::NotConnected),
        };
        if endpoint.addr.is_multicast() {
            Ok((endpoint, self.send_source_for_remote(&endpoint.addr)?))
        } else {
            Ok((endpoint, source))
        }
    }

    /// Selects the source address used to reach `remote`.
    fn source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        Ok(get_control()
            .select_route_with_binding(remote, self.general.device_binding())?
            .source)
    }

    fn send_source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        if let IpAddress::Ipv4(group) = remote
            && group.is_multicast()
        {
            let output = self.multicast.lock().output;
            return self
                .resolve_multicast_interface(*group, output)
                .map(|(_, source)| source);
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok(local_ep.addr)
        } else {
            self.source_for_remote(remote)
        }
    }

    fn source_and_binding_update_for_remote(
        &self,
        remote: &IpAddress,
    ) -> NetResult<(IpAddress, bool)> {
        if remote.is_multicast() {
            return Ok((self.send_source_for_remote(remote)?, false));
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok((local_ep.addr, false))
        } else {
            Ok((self.source_for_remote(remote)?, true))
        }
    }

    fn track_egress_ip_tos(&self, local_addr: Option<IpAddress>, remote: IpEndpoint) {
        let tos = self.general.ip_tos();
        if tos == 0 {
            return;
        }
        let Some(local_addr) = local_addr else {
            return;
        };
        let Some(local) = self.local_addr.lock().map(|endpoint| IpEndpoint {
            addr: local_addr,
            port: endpoint.port,
        }) else {
            return;
        };
        let Some(key) = EgressIpTosKey::exact(IpProtocol::Udp, local, remote) else {
            return;
        };

        let mut keys = self.tos_keys.lock();
        if !keys.contains(&key) {
            keys.push(key);
        }
        set_egress_ip_tos(key, tos);
    }

    fn sync_tracked_egress_ip_tos(&self) {
        let tos = self.general.ip_tos();
        for key in self.tos_keys.lock().iter().copied() {
            set_egress_ip_tos(key, tos);
        }
    }

    fn clear_tracked_egress_ip_tos(&self) {
        for key in self.tos_keys.lock().drain(..) {
            clear_egress_ip_tos(key);
        }
    }

    fn resolve_multicast_interface(
        &self,
        group: Ipv4Addr,
        selection: Ipv4MulticastInterface,
    ) -> NetResult<(InterfaceId, IpAddress)> {
        let binding = self.general.device_binding();
        let selected = if let Some(interface_id) = selection.interface {
            Some(interface_id)
        } else if !selection.address.is_unspecified() {
            get_control()
                .local_binding_for(&IpListenEndpoint {
                    addr: Some(IpAddress::Ipv4(selection.address)),
                    port: 0,
                })?
                .bound_if
        } else {
            binding.bound_if
        };
        let interface_id = match selected {
            Some(interface_id) => interface_id,
            None => get_control().select_route(&IpAddress::Ipv4(group))?.interface_id,
        };
        if binding.bound_if.is_some_and(|bound| bound != interface_id) {
            return Err(NetError::InvalidInput);
        }
        let interface = interface_by_id(interface_id).ok_or(NetError::NoSuchDevice)?;
        let source = interface.ipv4.ok_or(NetError::NoSuchDeviceOrAddress)?.address.address();
        Ok((interface_id, IpAddress::Ipv4(source)))
    }

    fn add_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let (interface_id, _) =
            self.resolve_multicast_interface(request.group, request.interface)?;
        let mut multicast = self.multicast.lock();
        let membership = (request.group, interface_id);
        if multicast.memberships.contains(&membership) {
            return Err(NetError::AddrInUse);
        }
        crate::get_service().join_ipv4_multicast(request.group, interface_id)?;
        multicast.memberships.push(membership);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn drop_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let interface_id = if request.interface == Ipv4MulticastInterface::default() {
            None
        } else {
            Some(self.resolve_multicast_interface(request.group, request.interface)?.0)
        };
        let mut multicast = self.multicast.lock();
        let index = multicast.memberships.iter().position(|(group, id)| {
            *group == request.group && interface_id.is_none_or(|selected| selected == *id)
        }).ok_or(NetError::NoSuchDeviceOrAddress)?;
        let (group, interface_id) = multicast.memberships.swap_remove(index);
        crate::get_service().leave_ipv4_multicast(group, interface_id);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn leave_ipv4_memberships(&self) {
        let memberships = core::mem::take(&mut self.multicast.lock().memberships);
        if memberships.is_empty() {
            return;
        }
        {
            let mut service = crate::get_service();
            for (group, interface_id) in memberships {
                service.leave_ipv4_multicast(group, interface_id);
            }
        }
        request_poll();
    }
}

impl Configurable for UdpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    **ttl = socket.hop_limit().unwrap_or(64);
                });
            }
            O::SendBuffer(size) => {
                **size = UDP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = self.rx_buf_size.load(Ordering::Relaxed);
            }
            O::Ipv4MulticastInterface(interface) => {
                **interface = self.multicast.lock().output;
            }
            O::Ipv4MulticastTtl(ttl) => {
                **ttl = self.with_smol_socket(|socket| socket.multicast_hop_limit());
            }
            O::Ipv4MulticastLoop(enabled) => {
                **enabled = self.with_smol_socket(|socket| socket.multicast_loop());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        if let O::IpTos(tos) = option {
            self.general.set_ip_tos(*tos);
            self.sync_tracked_egress_ip_tos();
            return Ok(true);
        }

        if self.general.set_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    socket.set_hop_limit(Some(*ttl));
                });
            }
            O::Ipv4MulticastInterface(interface) => {
                if *interface != Ipv4MulticastInterface::default() {
                    self.resolve_multicast_interface(Ipv4Addr::new(224, 0, 0, 1), *interface)?;
                }
                self.multicast.lock().output = *interface;
            }
            O::Ipv4MulticastTtl(ttl) => {
                self.with_smol_socket(|socket| socket.set_multicast_hop_limit(*ttl));
            }
            O::Ipv4MulticastLoop(enabled) => {
                self.with_smol_socket(|socket| socket.set_multicast_loop(*enabled));
            }
            O::AddIpv4Membership(request) => self.add_ipv4_membership(*request)?,
            O::DropIpv4Membership(request) => self.drop_ipv4_membership(*request)?,
            O::ReceiveBuffer(&size) => {
                let effective = size
                    .saturating_mul(2)
                    .clamp(UDP_RCVBUF_MIN, UDP_RCVBUF_MAX);
                let old = self.rx_buf_size.swap(effective, Ordering::Relaxed);
                if effective > old {
                    // 扩容：立即重建，使大档能排超过原 64 KiB 的数据
                    self.with_smol_socket(|socket| self.rebuild_rx_buffer(socket, effective));
                    self.pending_resize.store(false, Ordering::Relaxed);
                } else if effective < old {
                    // 缩容：延迟到旧队列排空后再重建，保住已入队报文
                    self.pending_resize.store(true, Ordering::Relaxed);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for UdpSocket {
    /// Binds the UDP socket and records public port ownership.
    fn bind(&self, local_addr: SocketAddrEx) -> NetResult {
        let mut local_addr = local_addr.into_ip()?;
        let _bind_guard = self.bind_lock.lock();

        if self.local_addr.lock().is_some() {
            return Err(NetError::InvalidInput);
        }
        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port()?);
        }

        let local_endpoint = IpEndpoint::from(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };
        let binding = if endpoint.addr.is_some_and(|address| address.is_multicast()) {
            DeviceBinding::default()
        } else {
            get_control().local_binding_for(&endpoint)?
        };

        self.with_smol_socket(|socket| {
            socket.bind(endpoint).map_err(|e| match e {
                smol::BindError::InvalidState => NetError::InvalidInput,
                smol::BindError::Unaddressable => NetError::ConnectionRefused,
            })
        })?;
        if let Err(err) = SOCKET_SET.udp_bind(
            self.handle,
            local_endpoint.addr,
            local_endpoint.port,
            self.general.reuse_port(),
            self.general.reuse_address(),
        ) {
            self.with_smol_socket(|socket| socket.close());
            return Err(err);
        }
        if binding.bound_if.is_some() {
            self.general.set_device_binding(binding);
        }

        *self.local_addr.lock() = Some(local_endpoint);
        info!("UDP socket {}: bound on {}", self.handle, endpoint);
        Ok(())
    }

    /// Stores a default peer and source address for connected UDP semantics.
    fn start_connect(&self, remote_addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let remote_addr = remote_addr.into_ip()?;
        let mut guard = self.peer_addr.lock();

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }

        let remote_addr = IpEndpoint::from(remote_addr);
        let local_port = self.local_addr.lock().map_or(0, |endpoint| endpoint.port);
        let (src, should_update_binding) =
            self.source_and_binding_update_for_remote(&remote_addr.addr)?;

        *guard = Some((remote_addr, src));

        if should_update_binding {
            self.general
                .set_device_binding(get_control().local_binding_for(&IpListenEndpoint {
                    addr: Some(src),
                    port: local_port,
                })?);
        }

        debug!("UDP socket {}: connected to {}", self.handle, remote_addr);
        Ok(ConnectStatus::Connected)
    }

    /// Sends one datagram, or appends to/flushed a MSG_MORE corked datagram.
    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        // MSG_OOB is only valid on stream sockets (SOCK_STREAM), not DGRAM.
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        // MSG_MORE buffers one datagram, bounded by its IP/UDP length fields
        // as well as the socket's TX capacity.
        let more = options.flags.contains(SendFlags::MORE);

        if more {
            let (remote_addr, source_addr) = match options.to.clone() {
                Some(addr) => {
                    let addr = IpEndpoint::from(addr.into_ip()?);
                    let src = self.send_source_for_remote(&addr.addr)?;
                    (addr, src)
                }
                None => match self.remote_endpoint() {
                    Ok((endpoint, src)) => (endpoint, src),
                    Err(_) => return Err(NetError::DestAddrRequired),
                },
            };
            if remote_addr.port == 0 || remote_addr.addr.is_unspecified() {
                return Err(NetError::InvalidInput);
            }
            let mut cork = self.cork.lock();
            let remote = cork.as_ref().map_or(remote_addr, |pending| pending.remote);
            let previous = cork.as_ref().map_or(0, |pending| pending.buf.len());
            let len = src.remaining();
            let total = previous.checked_add(len).ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
                return Err(NetError::BrokenPipe);
            }
            let mut tmp = alloc::vec![0u8; len];
            let read = src.read(&mut tmp)?;
            if cork.is_none() {
                *cork = Some(CorkState {
                    buf: tmp[..read].to_vec(),
                    remote: remote_addr,
                    source: source_addr,
                });
            } else {
                cork.as_mut().unwrap().buf.extend_from_slice(&tmp[..read]);
            }
            return Ok(read);
        }

        // Resolve destination for direct send or cork flush.
        // None means unconnected socket without explicit destination;
        // the poller closure checks cork before demanding an address.
        let resolved = match options.to.clone() {
            Some(addr) => {
                let addr = IpEndpoint::from(addr.into_ip()?);
                let src = self.send_source_for_remote(&addr.addr)?;
                Some((addr, src))
            }
            None => self.remote_endpoint().ok(),
        };

        request_poll();
        let mut cork_guard = self.cork.lock();
        // When flushing corked data, always use the endpoint captured
        // at the first MSG_MORE call (matching Linux semantics).
        let (endpoint, local_addr, payload_len) = if let Some(ref c) = *cork_guard {
            let total = c
                .buf
                .len()
                .checked_add(src.remaining())
                .ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(c.remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            (c.remote, Some(c.source), total)
        } else {
            match resolved {
                Some((remote, source)) => {
                    if remote.port == 0 || remote.addr.is_unspecified() {
                        return Err(NetError::InvalidInput);
                    }
                    if src.remaining() > max_payload_len(remote.addr) {
                        return Err(NetError::MessageTooLong);
                    }
                    (remote, Some(source), src.remaining())
                }
                None => return Err(NetError::DestAddrRequired),
            }
        };
        if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
            return Err(NetError::BrokenPipe);
        }
        let result = self.with_smol_socket(|socket| {
            if !socket.is_open() {
                // not connected
                Err(NetError::NotConnected)
            } else if !socket.can_send() {
                Err(NetError::WouldBlock)
            } else {
                self.track_egress_ip_tos(local_addr, endpoint);
                // UDP allows zero-length payloads (IP header + UDP header only).
                if payload_len == 0 {
                    socket
                        .send(
                            0,
                            UdpMetadata {
                                endpoint,
                                local_address: local_addr,
                                meta: PacketMeta::default(),
                            },
                        )
                        .map_err(|e| match e {
                            smol::SendError::BufferFull => NetError::WouldBlock,
                            smol::SendError::Unaddressable => NetError::ConnectionRefused,
                        })?;
                    *cork_guard = None;
                    return Ok(0);
                }
                let buf = socket
                    .send(
                        payload_len,
                        UdpMetadata {
                            endpoint,
                            local_address: local_addr,
                            meta: PacketMeta::default(),
                        },
                    )
                    .map_err(|e| match e {
                        smol::SendError::BufferFull => NetError::WouldBlock,
                        smol::SendError::Unaddressable => NetError::ConnectionRefused,
                    })?;
                let mut total_written = 0;
                let mut cur_read = 0;
                if let Some(ref c) = *cork_guard {
                    let n = c.buf.len().min(buf.len());
                    buf[..n].copy_from_slice(&c.buf[..n]);
                    total_written += n;
                }
                if total_written < buf.len() {
                    cur_read = src.read(&mut buf[total_written..])?;
                    total_written += cur_read;
                }
                assert_eq!(total_written, buf.len());
                // Success — clear cork state.
                *cork_guard = None;
                // Return only bytes consumed from the *current* user buffer.
                Ok(cur_read)
            }
        })?;
        request_poll();
        Ok(result)
    }

    /// Receives one datagram while honoring peer filters and recv flags.
    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        enum ExpectedRemote<'a> {
            Any(&'a mut SocketAddrEx),
            AnyDiscard,
            Expecting(IpEndpoint),
        }
        let mut expected_remote = match options.from.as_deref_mut() {
            Some(addr) => ExpectedRemote::Any(addr),
            None => match self.remote_endpoint() {
                Ok((endpoint, _)) => ExpectedRemote::Expecting(endpoint),
                Err(_) => ExpectedRemote::AnyDiscard,
            },
        };

        request_poll();
        self.with_smol_socket(|socket| {
            if self.pending_resize.load(Ordering::Relaxed)
                && socket.recv_queue() == 0
                && !socket.can_recv()
            {
                let len = self.rx_buf_size.load(Ordering::Relaxed);
                self.rebuild_rx_buffer(socket, len);
                self.pending_resize.store(false, Ordering::Relaxed);
            }
            if !socket.can_recv() {
                // Linux dequeues datagrams before considering SHUT_RD. Its
                // empty-queue EOF path is reached only by blocking receives;
                // MSG_DONTWAIT and O_NONBLOCK still report EAGAIN.
                if self.shutdown_state.load(Ordering::Acquire) & RCV_SHUTDOWN != 0
                    && !self.general.nonblocking()
                    && !options.flags.contains(RecvFlags::DONTWAIT)
                {
                    if let Some(no_source) = options.no_source.as_deref_mut() {
                        *no_source = true;
                    }
                    Ok(0)
                } else {
                    Err(NetError::WouldBlock)
                }
            } else {
                let result = if options.flags.contains(RecvFlags::PEEK) {
                    socket.peek().map(|(data, meta)| (data, *meta))
                } else {
                    socket.recv()
                };
                match result {
                    Ok((src, meta)) => {
                        match &mut expected_remote {
                            ExpectedRemote::Any(remote_addr) => {
                                **remote_addr = SocketAddrEx::Ip(meta.endpoint.into());
                            }
                            ExpectedRemote::AnyDiscard => {
                                // recv() with no addr buffer and no peer — accept from any
                            }
                            ExpectedRemote::Expecting(expected) => {
                                if (!expected.addr.is_unspecified()
                                    && expected.addr != meta.endpoint.addr)
                                    || (expected.port != 0 && expected.port != meta.endpoint.port)
                                {
                                    return Err(NetError::WouldBlock);
                                }
                            }
                        }
                        if let Some(no_source) = options.no_source.as_deref_mut() {
                            *no_source = false;
                        }

                        let read = dst.write(src)?;
                        if read < src.len() {
                            warn!("UDP message truncated: {} -> {} bytes", src.len(), read);
                            if let Some(ref mut truncated) = options.truncated {
                                **truncated = true;
                            }
                        }

                        if let Some(cmsg) = options.cmsg.as_deref_mut()
                            && let Some(traffic_class) = received_traffic_class(meta.meta)
                        {
                            match traffic_class {
                                ReceivedTrafficClass::Ipv4(tos)
                                    if self.general.recv_traffic_class() =>
                                {
                                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tos)));
                                }
                                ReceivedTrafficClass::Ipv4(tos) if self.general.recv_tos() => {
                                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(tos)));
                                }
                                ReceivedTrafficClass::Ipv6(tclass)
                                    if self.general.recv_traffic_class() =>
                                {
                                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tclass)));
                                }
                                _ => {}
                            }
                        }

                        Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                            src.len()
                        } else {
                            read
                        })
                    }
                    Err(smol::RecvError::Exhausted) => Err(NetError::WouldBlock),
                    Err(smol::RecvError::Truncated) => {
                        unreachable!("UDP socket recv never returns Err(Truncated)")
                    }
                }
            }
        })
    }

    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        match self.local_addr.try_lock() {
            Some(addr) => addr
                .map(Into::into)
                .map(SocketAddrEx::Ip)
                .ok_or(NetError::NotConnected),
            None => Err(NetError::NotConnected),
        }
    }

    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        self.remote_endpoint()
            .map(|it| it.0.into())
            .map(SocketAddrEx::Ip)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult {
        let mut shutdown = 0;
        if how.has_read() {
            shutdown |= RCV_SHUTDOWN;
        }
        if how.has_write() {
            shutdown |= SEND_SHUTDOWN;
        }
        let connected = {
            let peer = self.peer_addr.lock();
            let mut cork = self.cork.lock();
            if how.has_write() {
                *cork = None;
            }
            self.shutdown_state.fetch_or(shutdown, Ordering::Release);
            peer.is_some()
        };

        let mut events = IoEvents::empty();
        events.set(IoEvents::IN | IoEvents::RDHUP, how.has_read());
        events.set(IoEvents::OUT, how.has_write());
        events.set(
            IoEvents::HUP,
            self.shutdown_state.load(Ordering::Acquire) == SHUTDOWN_MASK,
        );
        self.readiness_version.publish();
        // SAFETY: permanent state is published and no socket lock is held.
        // Every blocked receiver must observe EOF, including exclusive ones.
        unsafe { self.poll_state.wake_all(events) };

        // Linux inet_shutdown applies the flags and wakes waiters even when
        // an unconnected UDP socket reports ENOTCONN to the shutdown caller.
        if connected {
            Ok(())
        } else {
            Err(NetError::NotConnected)
        }
    }
}

impl Pollable for UdpSocket {
    fn poll(&self) -> IoEvents {
        request_poll();
        let shutdown = self.shutdown_state.load(Ordering::Acquire);
        let mut events = IoEvents::empty();
        self.with_smol_socket(|socket| {
            events.set(IoEvents::IN, socket.can_recv() || shutdown & RCV_SHUTDOWN != 0);
            events.set(IoEvents::OUT, socket.can_send() || shutdown & SEND_SHUTDOWN != 0);
        });
        events.set(IoEvents::RDHUP, shutdown & RCV_SHUTDOWN != 0);
        events.set(IoEvents::HUP, shutdown == SHUTDOWN_MASK);
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { sink.register_exclusive(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }
}

impl UdpSocket {
    fn arm_poll_sources(&self, events: IoEvents) {
        self.with_smol_socket(|socket| {
            if events.contains(IoEvents::IN) {
                socket.register_recv_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    IoEvents::IN,
                    self.readiness_version.clone(),
                ))));
            }
            if events.contains(IoEvents::OUT) {
                socket.register_send_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    IoEvents::OUT,
                    self.readiness_version.clone(),
                ))));
            }
        });
        if events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.general
                .register_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    events,
                    self.readiness_version.clone(),
                ))));
        }
    }
}

impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        // Dispatch any datagram still queued in the TX buffer to its destination
        // while the socket is still open, so a send immediately followed by close
        // is not lost (Linux keeps the datagram in the peer's receive buffer).
        // smoltcp's `close()` drops the send buffer, so this must run before it.
        flush_egress();
        self.with_smol_socket(|socket| socket.close());
        self.leave_ipv4_memberships();
        self.clear_tracked_egress_ip_tos();
        SOCKET_SET.remove(self.handle);
    }
}

fn get_ephemeral_port() -> NetResult<u16> {
    allocate_ephemeral_port(|port| {
        SOCKET_SET.udp_port_available(IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED), port)
    })
}

fn max_payload_len(remote: IpAddress) -> usize {
    // IPv4's total length includes the minimum 20-byte IP header, whereas
    // IPv6's payload length starts after its fixed header. UDP uses 8 bytes.
    let protocol_limit = match remote {
        IpAddress::Ipv4(_) => u16::MAX as usize - 20 - 8,
        IpAddress::Ipv6(_) => u16::MAX as usize - 8,
    };
    protocol_limit.min(UDP_TX_BUF_LEN)
}

#[cfg(all(test, feature = "host-test"))]
mod rcvbuf_tests {
    use alloc::vec;
    use smoltcp::{
        iface::{Config, Interface, PollIngressSingleResult, PollResult},
        phy::{Loopback, Medium},
        time::Instant,
        wire::{HardwareAddress, IpCidr, IpEndpoint, IpListenEndpoint, Ipv4Address},
    };

    use super::*;
    use crate::consts::{UDP_RCVBUF_MAX, UDP_RCVBUF_MIN};

    const LOCAL_IP: Ipv4Address = Ipv4Address::new(127, 0, 0, 1);
    const PAYLOAD_LEN: usize = 1024;
    const PACKET_COUNT: usize = 96; // 96 KiB > 64 KiB

    /// Bind the underlying smoltcp socket directly.
    /// UdpSocket::bind() calls get_control().local_binding_for(), which panics
    /// because the host test never initializes the network service. TCP's
    /// tests do the same: bind through with_smol_socket instead.
    fn smol_bind(socket: &UdpSocket, port: u16) {
        socket
            .with_smol_socket(|s| s.bind(IpListenEndpoint { addr: Some(LOCAL_IP.into()), port }))
            .unwrap();
    }

    fn set_rcvbuf(socket: &UdpSocket, request: usize) {
        // SetSocketOption variants borrow their value (&usize).
        socket
            .set_option(SetSocketOption::ReceiveBuffer(&request))
            .unwrap();
    }

    fn get_rcvbuf(socket: &UdpSocket) -> usize {
        let mut value = 0usize;
        socket
            .get_option(GetSocketOption::ReceiveBuffer(&mut value))
            .unwrap();
        value
    }

    fn make_interface() -> (Loopback, Interface) {
        let mut device = Loopback::new(Medium::Ip);
        let now = Instant::from_millis(0);
        let mut interface = Interface::new(Config::new(HardwareAddress::Ip), &mut device, now);
        interface
            .update_ip_addrs(|addrs| addrs.push(IpCidr::new(LOCAL_IP.into(), 8)).unwrap());
        (device, interface)
    }

    /// Drive the global socket set over loopback until idle.
    /// NOTE: this smoltcp fork's Interface has NO lifetime/generic parameters.
    fn poll_udp(interface: &mut Interface, device: &mut Loopback, now: Instant) {
        let mut sockets = SOCKET_SET.inner.lock();
        for _ in 0..256 {
            let ingress = interface.poll_ingress_single(now, device, &mut sockets);
            let egress = interface.poll_egress(now, device, &mut sockets);
            if ingress == PollIngressSingleResult::None && egress == PollResult::None {
                return;
            }
        }
    }

    /// Send the whole numbered burst to one port, flushing TX after each datagram.
    /// (TX buffer is only 64 KiB, so we must poll between sends. Polling queues
    /// packets into the peer's RX buffer but is NOT reading, so the
    /// "read only after sending finishes" requirement still holds.)
    fn send_burst(sender: &UdpSocket, interface: &mut Interface, device: &mut Loopback, port: u16) {
        let now = Instant::from_millis(0);
        for seq in 0..PACKET_COUNT {
            let mut payload = vec![0u8; PAYLOAD_LEN];
            payload[..2].copy_from_slice(&(seq as u16).to_be_bytes());
            let remote = IpEndpoint::new(LOCAL_IP.into(), port);
            sender
                .with_smol_socket(|s| s.send_slice(&payload, remote).unwrap());
            poll_udp(interface, device, now);
        }
    }

    fn drain(socket: &UdpSocket) -> (usize, usize) {
        let mut packets = 0usize;
        let mut bytes = 0usize;
        let mut buf = [0u8; PAYLOAD_LEN];
        loop {
            match socket.try_recv(&mut buf[..], &mut RecvOptions::default()) {
                Ok(n) => {
                    packets += 1;
                    bytes += n;
                }
                Err(_) => break,
            }
        }
        (packets, bytes)
    }

    /// 场景 1：两个 socket 独立 8 KiB / 128 KiB，读回遵循 Linux 翻倍规则。
    #[test]
    fn rcvbuf_is_per_socket_and_matches_linux_doubling() {
        let small = UdpSocket::new();
        let large = UdpSocket::new();

        set_rcvbuf(&small, 8192);
        set_rcvbuf(&large, 131072);
        assert_eq!(get_rcvbuf(&small), 16384);
        assert_eq!(get_rcvbuf(&large), 262144);

        // Changing one must not affect the other.
        set_rcvbuf(&small, 4096);
        assert_eq!(get_rcvbuf(&small), 8192);
        assert_eq!(get_rcvbuf(&large), 262144);

        // Clamp to the Linux lower/upper bounds.
        set_rcvbuf(&small, 1);
        assert_eq!(get_rcvbuf(&small), UDP_RCVBUF_MIN);
        set_rcvbuf(&large, UDP_RCVBUF_MAX);
        assert_eq!(get_rcvbuf(&large), UDP_RCVBUF_MAX);
    }

    /// 场景 2：两个接收端 · 同一批带序号报文 · 发送结束后才开始读 · 大档排队超过 64 KiB。
    #[test]
    fn large_rcvbuf_queues_more_than_64k_payload() {
        const PORT_SRC: u16 = 45100;
        const PORT_SMALL: u16 = 45101;
        const PORT_LARGE: u16 = 45102;

        let sender = UdpSocket::new();
        let small = UdpSocket::new();
        let large = UdpSocket::new();
        set_rcvbuf(&small, 8192);
        set_rcvbuf(&large, 131072);

        // Physical smoltcp RX buffer really grew (not just a stored number).
        let large_cap = large.with_smol_socket(|s| s.payload_recv_capacity());
        assert!(large_cap > 64 * 1024, "large RX capacity should exceed 64 KiB, got {large_cap}");

        let (mut device, mut interface) = make_interface();
        smol_bind(&sender, PORT_SRC);
        smol_bind(&small, PORT_SMALL);
        smol_bind(&large, PORT_LARGE);

        // Send the ENTIRE burst to both receivers, then read.
        send_burst(&sender, &mut interface, &mut device, PORT_SMALL);
        send_burst(&sender, &mut interface, &mut device, PORT_LARGE);

        let queued = large.with_smol_socket(|s| s.recv_queue());
        assert!(queued > 64 * 1024, "queued payload should exceed 64 KiB, got {queued}");

        let (small_pkts, _small_bytes) = drain(&small);
        let (large_pkts, large_bytes) = drain(&large);
        assert!(large_pkts > small_pkts, "large {large_pkts} should exceed small {small_pkts}");
        assert!(large_bytes > 64 * 1024, "large bytes should exceed 64 KiB, got {large_bytes}");
    }

    /// 场景 3：大档排队后缩到小档 · 旧报文原序原内容 · 排空后小档生效。
    #[test]
    fn shrink_preserves_queued_datagrams_then_applies_small_limit() {
        const PORT_SRC: u16 = 45104;
        const PORT: u16 = 45103;

        let sender = UdpSocket::new();
        let socket = UdpSocket::new();
        set_rcvbuf(&socket, 131072);
        smol_bind(&socket, PORT);

        let (mut device, mut interface) = make_interface();
        smol_bind(&sender, PORT_SRC);

        // Queue a full burst while the socket is still large.
        send_burst(&sender, &mut interface, &mut device, PORT);
        let queued_before = socket.with_smol_socket(|s| s.recv_queue());
        assert!(queued_before > 64 * 1024, "got {queued_before}");

        // Shrink while data is queued: pending_resize must defer the rebuild.
        set_rcvbuf(&socket, 8192);
        assert_eq!(get_rcvbuf(&socket), 16384);
        assert!(socket.pending_resize.load(Ordering::Relaxed));
        let cap_during = socket.with_smol_socket(|s| s.payload_recv_capacity());
        assert!(cap_during > 64 * 1024, "old buffer must stay until drained, got {cap_during}");

        // Drain queued data: every datagram keeps original order and content.
        let mut drained = 0usize;
        let mut buf = [0u8; PAYLOAD_LEN];
        loop {
            let n = match socket.try_recv(&mut buf[..], &mut RecvOptions::default()) {
                Ok(n) => n,
                Err(_) => break,
            };
            let seq = u16::from_be_bytes([buf[0], buf[1]]) as usize;
            assert_eq!(seq, drained, "datagram {drained} changed order or content");
            assert_eq!(n, PAYLOAD_LEN);
            drained += 1;
        }
        assert!(drained > 0);
        assert!(!socket.pending_resize.load(Ordering::Relaxed), "resize must apply after drain");
        let cap_after = socket.with_smol_socket(|s| s.payload_recv_capacity());
        assert!(cap_after <= 16 * 1024, "small buffer should now be active, got {cap_after}");

        // Re-send the same burst: the small buffer must now bound the queue.
        send_burst(&sender, &mut interface, &mut device, PORT);
        let queued_after = socket.with_smol_socket(|s| s.recv_queue());
        assert!(queued_after <= 16 * 1024, "small buffer must bound requeue, got {queued_after}");
        assert!(queued_after < queued_before);
    }
}