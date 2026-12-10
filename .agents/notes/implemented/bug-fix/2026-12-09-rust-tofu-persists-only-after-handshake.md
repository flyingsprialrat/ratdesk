# Agent 笔记：控制端 TOFU 指纹只在 TLS 握手签名验证通过后原子落盘

状态：已实现

## 先说结论

`rustls` 的 `ServerCertVerifier::verify_server_cert` 在收到服务端 `Certificate` 消息时即被调用，**早于**校验对端是否真正持有私钥的 `CertificateVerify` 签名验证。PR 初版在 `verify_server_cert` 内直接调用会写盘的 `tofu::check`，导致无私钥的伪造证书或握手失败的连接（含当前 X.509 v1 握手失败）就能把未验真指纹写进 `known_hosts.json` 并永久锁定该主机。

现在定下来：**握手回调只做只读校验（`tofu::verify`），绝不写盘；只有整个 TLS 握手（含签名验证与 Finished 校验）完成后，才调用 `tofu::record` 通过同目录临时文件 + 原子替换写入 `known_hosts.json`**。改 `ratdesk-net/src/tls.rs`、`tofu.rs` 或 `dial.rs` 前先读本篇。

## 问题

- **未验证证书可污染 TOFU 记录。** 证书本身是公开的，主动中间人无需拥有对应私钥，只要在首次连接（`trust_new = true`）时回复伪造证书加非法签名，即可在 `verify_tls13_signature` / `verify_tls12_signature` 拒绝连接之前就把伪造指纹写入 `known_hosts.json`，导致后续连向真实服务端被永久拦下。
- **失败握手也会改写持久化状态。** 连向当前尚不兼容握手签名的 Python X.509 v1 服务端时，连接明明失败，`known_hosts.json` 却已被写入记录。
- **并发非原子覆盖易损坏文件。** 原 `tofu::write` 无锁且直接 `fs::write` 覆盖；多条并发连接或写入中断一旦写残 `known_hosts.json`，Rust 端按 `spec/protocol.md §0.2` 会拒绝全部后续连接。
- **同会话数据连接指纹未被钉死。** `DirectDialer` / `RelayDialer` 此前每次 `dial()` 直接覆写内存里的 `self.fingerprint`，未在会话层校验数据连接指纹必须与控制连接一致（`spec/protocol.md §1.1`）。

## 决策

1. **拆分只读校验与握手后落盘。** `crates/ratdesk-net/src/tofu.rs` 提供只读 `verify(...)` 与持久化 `record(...)`；`ToFuVerifier::verify_server_cert`（`crates/ratdesk-net/src/tls.rs`）只能调用 `verify`：遇到 `Mismatch` 或 `!trust_new` 的首次连接立即在握手期拒绝（延续 `docs/DECISIONS.md` D7），遇到 `trust_new = true` 的首次连接放行进入签名校验，但绝不写盘。
2. **仅在 `complete_io` 成功后写入。** `connect_tls` 在 `stream.conn.complete_io(&mut stream.sock)` 返回 `Ok` 后才调用 `tofu::record(known_hosts, label, &fingerprint)`；此时对端持有证书私钥已由 `rustls` 完成密码学验真。
3. **加锁 + 原子替换写入，拒绝覆写不同指纹。** `tofu::record` 在进程内互斥锁保护下重读 `known_hosts.json`：若并发连接已为同一 `label` 写入不同指纹则报 `PermissionDenied`；写入时先落同目录临时文件并 `sync_all()`，再 `fs::rename` 原子替换目标文件，失败时清理临时文件。
4. **会话指纹钉死在 `Dialer`。** `DirectDialer` 与 `RelayDialer`（`crates/ratdesk-net/src/dial.rs`）在首次握手记录 `self.fingerprint` 后，后续同一会话的所有数据连接指纹必须与之完全一致，否则立即拒绝。

### 正确做法

- 在 `ServerCertVerifier::verify_server_cert` 里只调用 `tofu::verify`，由 `connect_tls` 在 `complete_io()` 成功后调用 `tofu::record`。
- 新增控制端 TLS 连接入口时复用 `connect_tls`，或在 `complete_io()` 之后再显式调用 `tofu::record`。

### 不要这样做

- 在 `verify_server_cert` 回调中直接写 `known_hosts.json` 或调用 `tofu::check`。
- 用裸 `fs::write` 直接覆盖 `known_hosts.json`，或在 `record` 遇到已有不同指纹时静默覆盖。

## 考虑过的备选方案

### 仍采用「握手期不校验、握手后再比对并落盘」

只需要一处逻辑。没采用：已被 `docs/DECISIONS.md` D7 明确否决——对已知主机指纹变化或 `!trust_new` 首次连接，应在 TLS 握手阶段立即断开，不让握手走到完成。

### 在 `ToFuVerifier` 内部缓存状态并在 `verify_tls13_signature` 里写盘

可以不依赖外层 `connect_tls`。没采用：`verify_tls12_signature` / `verify_tls13_signature` 没有拿到 `label` 之外的 Finished 验证结果，且 TLS 1.2 与 1.3 有两条分支；把只读校验留在 `ToFuVerifier`、把写盘放在 `complete_io()` 之后的单一路径更简单也更不容易漏分支。

## 后果

- 收益：伪造证书或握手签名失败再也无法污染 `known_hosts.json`；并发连接不会写残 TOFU 记录；同会话数据连接强制校验与控制连接指纹一致。
- 代价：直接只调用 `client_config` 而不走 `connect_tls` 的调用方需要自行在 `complete_io()` 成功后调用 `tofu::record`（已在 `client_config` 文档注记）。
- 需要重新评估的触发条件：WP7 引入多进程同时写同一个 `known_hosts.json` 的并发场景时，可补充跨进程文件锁。

## 验证

- `cargo test -p ratdesk-net --test net_units`：`tofu_verify_is_read_only_and_record_refuses_overwrite`、`failed_tls_handshake_does_not_pollute_known_hosts`、`tofu_first_seen_match_and_mismatch`。
- `node .agents/skills/stable-tests/scripts/verify-test-stability.mjs`

## 适用范围

- `crates/ratdesk-net/src/tofu.rs`
- `crates/ratdesk-net/src/tls.rs`
- `crates/ratdesk-net/src/dial.rs`
- `crates/ratdesk-net/tests/net_units.rs`
