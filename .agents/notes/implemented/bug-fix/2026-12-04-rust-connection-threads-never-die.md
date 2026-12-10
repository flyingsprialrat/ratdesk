# Agent 笔记：连接线程的底线——不 panic、不压爆栈、不无限等待

状态：已实现

## 先说结论

被控端每条连接一个线程，线程里发生的三件事都会让「一条连接」升级成「整个被控端不可用」：`expect` 触发的 panic、按外部数据递归压爆线程栈、没有期限的读写把线程永远挂住。令牌签发改成返回 `io::Result`（随机数不可用时回错误响应，不 panic）；目录遍历和 `--root` 路径解析都改成堆上的显式栈；路径组件超过 1024 直接拒绝，避免一条缺失路径打出上万次 `canonicalize`。TLS 握手和拨号各环节都有期限。改 `walk`、`resolve_lenient`、`Tokens::issue` 和网络侧超时前先读本篇。

## 问题

- **令牌签发会 panic。** `Tokens::issue` 里 `getrandom::fill(...).expect("系统随机数不可用")`。随机数源出问题时（容器、受限环境），`put_file`、`get_begin` 等操作会让连接线程直接 panic，控制端只看到连接断开。
- **目录遍历受线程栈限制。** PR 初版的 `walk` 是递归的，深度由目录树决定、由被控端决定不了。3000 层的目录树在 128 KiB 的栈上就会溢出；栈溢出中止的是整个进程，不是一条连接。实测同形状的递归实现每层约 800 字节，128 KiB 的栈约 160 层就溢出。
- **`--root` 路径解析同样按父路径递归。** `resolve_lenient` 在目标还不存在时对每一级父路径递归调用自己，组件数没有上限。已认证的控制端发一条 `stat`，路径是几千个 `a/`，就能把设了 `--root` 的进程打掉。`--read-only` 拦不住，因为读操作也会解析路径。没设 `--root` 时只做词法规范化，不走这条路径。
- **握手和对端不回数据的连接没有期限。** PR 初版监听线程接受 TCP 后直接 `complete_io` 做 TLS 握手，对端连上不说话就一直等；中继回拨 `dial_back` 同样没有读写期限。谁都能连几下把线程和套接字耗光。

## 决策

1. **令牌签发返回错误。** `Tokens::issue` 签名是 `io::Result<String>`；`getrandom` 失败时回 `系统随机数不可用: <原因>`，由操作层转成 `{"ok":false,...}`。`ops.rs` 里所有 `ctx.tokens.issue(...)` 调用点都用 `?`。不要恢复 `expect`：这是外部环境问题，不是程序错误。
2. **目录遍历用显式栈。** `ops::walk` 用一个 `Vec<WalkFrame>`（目录 + 未处理的条目迭代器）逐层推进：父目录先压回栈，子目录压在它上面，保证深度优先、访问顺序和递归版一致。以后加遍历功能也用这个栈，不要改回递归、也不要对目录链接递归（见 fs 语义笔记）。遍历本身不设深度上限：上限会改变 `get_begin` 对合法深目录的输出，参考实现没有这个限制。
3. **`--root` 的路径解析用显式栈，并拒绝过长的组件序列。** `session::resolve_lenient` 先把尚未存在的各级路径收进 `Vec`，再从已存在的祖先往叶子拼回去；链接跟随仍最多 32 层。另外，一条路径的组件数（含盘符和根）超过 `MAX_PATH_COMPONENTS`（1024）时直接返回 `路径组件过多`，不再对每一级调用 `canonicalize`。控制消息上限是 64 MiB，不设这个上限的话，显式栈也挡不住上万次系统调用把这条连接占死。已经存在的路径只要组件数不超过上限，仍然一次 `canonicalize` 成功就返回。
4. **握手有期限。** `ratdesk-net` 的 `accept_tls(tcp, config, timeout)` 在握手前设读写超时；监听路径用 `HANDSHAKE_TIMEOUT = 30 s`（同参考实现 py:1346）。握手完成后连接交给 `server::handle_connection`，它会按阶段重设超时（首条消息 30 s、认证后 1800 s、数据连接 600 s），所以握手的 30 s 不会残留到会话里。
5. **拨号与中继转发每一段都有期限，且串行化每目标写通知。** `connect_bounded` 逐个地址用 `connect_timeout(DIAL_TIMEOUT = 15 s)`（同参考实现 `create_connection(timeout=15)`）；`register_once` 在写注册 hello 前同样显式设置 `DIAL_TIMEOUT` 读写超时（`connect_bounded` 不会为返回的 `TcpStream` 自动设读写超时），写完 hello 后再清掉期限（`None`），否则空闲的注册连接会被 15 s 掐断；收到中继返回的 `{"ok":false,"error":...}` 时直接把拒绝原因（如 `relay auth failed` / `id already online`）作为错误返回，不再吞成「连接被对端关闭」。回拨 `dial_back` 的握手读写同样为 15 s；中继服务端 `relay_server` 握手期同时设 90 s 读写超时，并为每个在线目标机维护独立写锁（`Arc<Mutex<TcpStream>>`）配合 `DIAL_TIMEOUT` 写超时发送 `dial` 通知，避免多流并发写交错或因半开目标阻塞，且读循环遇 `EINTR` 重试。
6. **分段计算防溢出并封顶并发流数，`exec` 终止整棵子进程树并有界回收管道。** `ratdesk_proto::ranges::split_ranges` 使用 `saturating_add` 防止 `size` 接近 `u64::MAX` 触发 Debug panic 或 Release 死循环 OOM；`op_put_file` 与 `op_get_file` 将并发流数封顶为 `MAX_STREAMS = 64`。`CliSystem::exec` 通过 Windows Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `TerminateJobObject`）或 Unix 独立进程组（`process_group(0)` + `kill(-pgid, SIGKILL)`）在超时时终止整棵子进程树，并对 `stdout`/`stderr` 读取通道施加有界 `recv_timeout`，杜绝孙进程持有管道把控制连接线程永久挂死。
7. **这些期限互不替代。** 握手期限只保护「握手完成」，会话期的期限由 `conn.set_timeout` 按阶段设置；给某一层加期限时，确认下一层会在合适的时候重设。

### 正确做法

- 新的重试、轮询、等待：要么有截止时间，要么能被关闭信号打断；不要写「一直等」。
- 递归处理外部数据（目录、路径、链式结构）前先想栈：深度不可控就用显式栈。客户端能决定组件数、而且每一级都要做系统调用时，再加一个组件上限。
- 系统随机数、文件句柄这类外部资源失败：返回错误，让调用方决定。

### 不要这样做

- 在连接线程里用 `expect`/`unwrap` 处理外部环境失败——panic 杀掉的是线程，控制端只看到断连，排查时没有任何上下文。
- 用深度上限代替 `walk` 的显式栈。那会截断合法深目录的 `get_begin`。
- 只给 `resolve_lenient` 加组件上限、父路径仍按递归走。1024 层在 128 KiB 栈上一样会溢出；上限只负责在显式栈之外挡住系统调用。
- 在注册连接上保留握手的 15 s 期限：空闲时中继不回包，连接会被当成失联反复重连。

## 考虑过的备选方案

### 目录遍历限制深度（例如 64 层）

改动最小，不碰遍历结构。没采用：限制深度会改变 `get_begin` 对合法深目录树的输出，参考实现没有这个限制；显式栈没有这个副作用，代价只是一次性改写。

### 把遍历放到独立的大栈线程里跑

可以让递归版继续用。没采用：每次 `get_begin` 多一个线程，栈大小仍然是个上限；显式栈把「深度」从资源约束里拿掉，更彻底。

### 路径解析只加组件上限，保持对父路径递归

上限设在 1024 时，还没越界的缺失路径仍有几百层调用。实测同形状的递归大约 160 层就会撑满 128 KiB 栈。没采用：组件上限挡的是「上万次 `canonicalize`」，挡不住栈溢出。

### 路径解析改成循环，但不限制组件数

栈不会爆。没采用：一条 `a/a/a/...` 可以吃满 64 MiB 的控制消息，连接线程会对每一级做系统调用，这条连接等于被占死。循环和上限一起用。

## 后果

- 收益：随机数源异常时控制端得到明确错误；深目录树和超深的 `--root` 路径都不会让被控端进程崩溃；超过 1024 个组件的路径只失败这一条请求；TLS 握手、中继拨号、注册的全过程都有期限，半开连接不再堆积。
- 代价：`walk` 和 `resolve_lenient` 比递归版长；`Tokens::issue` 的调用点都要处理错误；组件数超过 1024 的路径（包括已经存在的）会被拒绝。
- 需要重新评估的触发条件：参考实现给握手换了超时值；控制端提出需要「无限等待」的特定操作。

## 验证

- `cargo test -p ratdesk-core --lib`：`walk_does_not_recurse_into_the_thread_stack`（3000 层、128 KiB 线程栈；同形状的递归实现约 160 层就溢出，见问题一节）；`resolve_survives_deep_missing_paths_on_a_small_stack`（512 层缺失路径在同样的小栈上解析成功，1025 层返回 `路径组件过多`）。
- `cargo test -p ratdesk-proto --lib`：`ranges::tests::split_ranges_handles_u64_max_without_overflow`。
- `cargo test -p ratdesk-core --test server_wp2`、`--test contracts`：含 `put_file_caps_huge_nstreams_and_handles_max_size`（全部通过）。
- `cargo test -p ratdesk-net --lib`：`relay::tests::register_once_surfaces_relay_rejection_reason`、`relay::tests::concurrent_client_registers_serialize_dial_lines`。
- `cargo test -p ratdesk-net --test net_units`：`tls_handshake_gives_up_when_the_peer_stays_silent`、`accept_tls_enables_tcp_nodelay`。
- `cargo test -p ratdesk-platform --test cli_exec`：`timeout_keeps_the_output_produced_before_it`（30 s 孙进程在 1.5 s 超时后立即终止并释放管道）。
- `node .agents/skills/stable-tests/scripts/verify-test-stability.mjs`

## 适用范围

- `crates/ratdesk-proto/src/ranges.rs`
- `crates/ratdesk-core/src/tokens.rs`
- `crates/ratdesk-core/src/ops.rs`
- `crates/ratdesk-core/src/session.rs`
- `crates/ratdesk-net/src/tls.rs`
- `crates/ratdesk-net/src/dial.rs`
- `crates/ratdesk-net/src/listen.rs`
- `crates/ratdesk-net/src/relay.rs`
- `crates/ratdesk-platform/src/cli.rs`
- `crates/ratdesk-core/tests/server_wp2.rs`
- `crates/ratdesk-net/tests/net_units.rs`
- `crates/ratdesk-platform/tests/cli_exec.rs`
