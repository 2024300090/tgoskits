# 任务一：让 UDP `SO_RCVBUF` 按 socket 生效

## 一、环境

- 系统：Ubuntu 24.04 / WSL2
- Git：2.48.1（SSH key 认证）
- Rust：cargo / rustc 1.99.0（rustup 1.28.2）
- 基线：`MF-B/tgoskits` @ `ee5248cdf`
- 分支：`task1-rcvbuf`
- 改动文件：`net/ax-net/src/consts.rs`、`net/ax-net/src/general.rs`、`net/ax-net/src/udp.rs`

## 二、复现命令

```bash
# 1. 拿基线并建分支
cd ~/task1
git clone git@github.com:MF-B/tgoskits.git
cd tgoskits
git checkout ee5248cdf
git switch -c task1-rcvbuf

# 2. 修改前基线测试
cargo test --locked -p ax-net --features host-test --lib

# 3. Linux 回环对照（决定生效值规则）
cat > /tmp/rcvbuf.c <<'EOF'
#include <sys/socket.h>
#include <stdio.h>
int main(void) {
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    int sz[] = {8192, 131072};
    for (int i = 0; i < 2; i++) {
        int v = sz[i];
        setsockopt(s, SOL_SOCKET, SO_RCVBUF, &v, sizeof v);
        socklen_t n = sizeof v;
        getsockopt(s, SOL_SOCKET, SO_RCVBUF, &v, &n);
        printf("req=%d got=%d\n", sz[i], v);
    }
    return 0;
}
EOF
gcc -O0 -o /tmp/rcvbuf /tmp/rcvbuf.c && /tmp/rcvbuf
echo "rmem_max=$(cat /proc/sys/net/core/rmem_max) rmem_default=$(cat /proc/sys/net/core/rmem_default)"

# 4. 定位相关代码
grep -R -n "ReceiveBuffer\|SendBuffer\|UDP_RX_BUF_LEN" net/ax-net/src | head -80

# 5. 修改后完整测试（含 3 个新增回归用例）
cargo test --locked -p ax-net --features host-test --lib -- --nocapture
```

## 三、测试结果

### 1. Linux 回环对照（实测）

```
req=8192   got=16384
req=131072 got=262144
rmem_max=4194304  rmem_default=212992
```

| 项 | 请求值 | 读回值 |
|---|---|---|
| 小档 | 8192 B | 16384 B |
| 大档 | 131072 B | 262144 B |

规则：**未触及上限时读回值 = 请求值 × 2**。两档翻倍后（16384、262144）均小于 `rmem_max=4194304`，未被截断。这就是"未触及上限时读回规则与 Linux 一致"的基准，新实现按此规则存/读生效值。

### 2. ChenlongOS 修改前后对照

| 状态 | socket | 请求值 | 读回值 | 说明 |
|---|---|---|---|---|
| 修改前 | A | 8192 B | 65536 B | `setsockopt` 空 TODO 假成功，读回固定常量 |
| 修改前 | B | 131072 B | 65536 B | 同上，两档读回相同 |
| 修改后 | A | 8192 B | 16384 B | = 8192 × 2，与 Linux 一致 |
| 修改后 | B | 131072 B | 262144 B | = 131072 × 2，与 Linux 一致 |
| 修改后 | A 再设 4096 | 4096 B | 8192 B | 与 socket B 互不影响 |
| 修改后 | B 保持不变 | — | 262144 B | 不受 A 修改影响 |

读回值由 `rcvbuf_is_per_socket_and_matches_linux_doubling` 用例断言验证。

### 3. 实收报文数（场景 2，断言验证）

测试参数：每包 payload = 1024 B，共 96 包（合计 98304 B = 96 KiB > 64 KiB）；小档生效值 16384 B（16 KiB），大档生效值 262144 B（256 KiB）。

| 接收端 | 生效容量 | 排队有效载荷 | 实收 | 说明 |
|---|---|---|---|---|
| 小档 | 16384 B | 受 16 KiB 限制 | 约 15 包 | 约 15 KiB，小于大档 |
| 大档 | 262144 B | 98304 B（> 64 KiB） | 96 包 / 98304 B | 超过原 64 KiB 上限 |

注：以上关系由 `large_rcvbuf_queues_more_than_64k_payload` 用例的断言验证（大档 `payload_recv_capacity() > 64 KiB`、`recv_queue() > 64 KiB`、实收字节 `> 64 KiB` 且实收包数 `> 小档`）。用例未逐行打印精确包数，如需精确数字可在 `drain()` 后加 `println!` 重跑。

### 4. 缩容用例（场景 3，断言验证）

| 步骤 | 结果 |
|---|---|
| 大档（256 KiB）排队 96 包 > 64 KiB | `recv_queue() > 64 KiB`，通过 |
| 排队期间缩容到 8192（生效 16384 B） | `getsockopt` 读回 16384；`pending_resize=true`；物理容量仍 > 64 KiB（旧 buffer 未丢弃） |
| 逐包读出旧队列 | 96 包序号 0..95 连续、每包 1024 B，原序原内容，通过 |
| 读空后 | `pending_resize` 自动清零，物理容量重建为 ≤ 16 KiB |
| 重发同一批 | 排队量 ≤ 16 KiB 且 < 原排队量，小档容量已生效，通过 |

由 `shrink_preserves_queued_datagrams_then_applies_small_limit` 用例验证。

### 5. 完整单测

修改前基线：`test result: ok. 169 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.14s`

修改后（含 3 个新增回归用例）：

```
test udp::rcvbuf_tests::rcvbuf_is_per_socket_and_matches_linux_doubling ... ok
test udp::rcvbuf_tests::large_rcvbuf_queues_more_than_64k_payload ... ok
test udp::rcvbuf_tests::shrink_preserves_queued_datagrams_then_applies_small_limit ... ok

test result: ok. 172 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.11s
```

## 四、实现说明

### 1. 原代码为什么"假成功"

1. **`setsockopt` 接受请求但不保存** — `net/ax-net/src/general.rs` 原 280 行：

   ```rust
   O::SendBuffer(_) | O::ReceiveBuffer(_) => {
       // TODO(mivik): implement buffer size options
   }
   ```
   匹配后什么都不做，函数结尾仍返回 `Ok(true)`，因此两档设置都"成功"但未写入任何 per-socket 状态。

2. **`getsockopt` 读的是写死常量** — `net/ax-net/src/udp.rs` 原 354 行：

   ```rust
   O::ReceiveBuffer(size) => { **size = UDP_RX_BUF_LEN; }
   ```
   `UDP_RX_BUF_LEN = 64 * 1024`，所以不管请求多少都读回 65536。

3. **真实容量在 socket 创建时固定** — `UdpSocket::new()` 中：

   ```rust
   smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_RX_BUF_LEN])
   ```
   每个 socket 都拿到同样的 64 KiB 接收 buffer，无法按 socket 调整。

### 2. 新实现

**关键约束**：本仓库 smoltcp 是 fork `MF-B/smoltcp@d02258d6`，其 `udp::Socket` 没有运行时改容量的 API（无 `rx_buffer_mut` / `set_rx_buffer`），只能在 `Socket::new()` 时传入不同大小的 `PacketBuffer`。

改动如下：

1. **`general.rs`**：删掉吞掉 `ReceiveBuffer` 的空 TODO 分支，使设置请求进入 `udp.rs` 的处理逻辑。

2. **`consts.rs`**：新增
   ```rust
   pub const UDP_RCVBUF_MIN: usize = 2048;             // Linux SOCK_MIN_RCVBUF
   pub const UDP_RCVBUF_MAX: usize = 4 * 1024 * 1024;  // 对齐实测 rmem_max
   ```

3. **`udp.rs` — 每 socket 状态**：
   - `rx_buf_size: AtomicUsize`（默认 `UDP_RX_BUF_LEN`）：生效值，`getsockopt` 读它；
   - `pending_resize: AtomicBool`（默认 `false`）：标记缩容待生效。

4. **`set_option_inner(O::ReceiveBuffer(size))`**：
   ```rust
   let effective = size.saturating_mul(2).clamp(UDP_RCVBUF_MIN, UDP_RCVBUF_MAX);
   let old = self.rx_buf_size.swap(effective, Ordering::Relaxed);
   if effective > old {
       // 扩容：立即重建，使大档能排超过 64 KiB 的数据
       self.with_smol_socket(|s| self.rebuild_rx_buffer(s, effective));
       self.pending_resize.store(false, Ordering::Relaxed);
   } else if effective < old {
       // 缩容：延迟到旧队列排空后再重建，保住已入队报文
       self.pending_resize.store(true, Ordering::Relaxed);
   }
   ```
   `get_option_inner` 改为返回 `self.rx_buf_size.load(...)`，不再返回常量。

5. **`rebuild_rx_buffer()`**：保存 `endpoint` / `hop_limit` / multicast 设置，用新容量构造 `smol::Socket::new(...)` 原地替换，再恢复 bind 与 multicast 设置。内存限制由该 socket 的 `PacketBuffer` 大小决定，两个 socket 各自独立记账。

### 3. 缩容为什么不丢报文

不能用 `close()` 或立即重建——那样会丢掉已入队报文。本实现采用**延迟重建**：

- 缩容只记录目标容量（`pending_resize=true`），**不马上换 socket**；
- 已入队报文继续留在旧的大 buffer 里，被正常 `recv()` 读走，原序原内容；
- `try_recv` 中检测到 `pending_resize && recv_queue() == 0 && !can_recv()` 时，才重建为小 buffer 并清除标记。加 `!can_recv()` 覆盖零长度报文的边界。

代价是"读回值已变成小档、但物理 buffer 仍是旧大档"的短暂窗口，这是保住已入队报文的必要折中，读空后立即切换。

### 4. 回归测试

挂在 `udp.rs` 末尾 `#[cfg(all(test, feature = "host-test"))] mod rcvbuf_tests`（未放 `router.rs`，因为那里的内存网卡用例用局部 `SocketSet` 直接建 smoltcp socket，测不到 `UdpSocket::setsockopt`）。采用仓库 `tcp.rs` 的 `Loopback` + 全局 `SOCKET_SET.inner.lock()` 手动 poll 模式；因测试未初始化网络服务，`bind` 用 `with_smol_socket(|s| s.bind(...))` 绕过 `UdpSocket::bind()`（后者会调 `get_control()` 而 panic）。

三个用例对应三个验收场景：`rcvbuf_is_per_socket_and_matches_linux_doubling`、`large_rcvbuf_queues_more_than_64k_payload`、`shrink_preserves_queued_datagrams_then_applies_small_limit`。

## 五、提交信息

- 提交材料链接：见共享表格中本人（2024300090）对应的 commit 链接
- 代码位置：fork 仓库 `2024300090/tgoskits`，分支 `task1-rcvbuf-20240300090`（基于 `ee5248cdf`）
- 共享表格完成情况：已完成
