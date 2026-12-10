//! 中继：服务器端（部署在公网 VPS）与被控端注册循环（spec §7；py:1534–1758）。
//! 中继只转发字节，看不到 TLS 内容。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use ratdesk_core::server::{ServerCtx, handle_connection};
use ratdesk_proto::auth;
use ratdesk_proto::relay::{Hello, Reply, Role, read_line, write_line};

use crate::dial::{DIAL_TIMEOUT, connect_bounded, parse_relay};
use crate::tls::{accept_tls, tune};

/// 中继里暂存的 client 连接，等 target 来 dial。
struct Session {
    client: TcpStream,
    deadline: Instant,
}

/// 在线目标机注册表：每个目标机句柄带独立互斥锁，避免多流并发写 `dial` 通知交错或无锁竞争。
type TargetMap = Arc<Mutex<HashMap<String, Arc<Mutex<TcpStream>>>>>;

/// 运行中继服务器。`password` 为 `None` 时任何人都能用——调用方必须显式确认（`--insecure-relay`）。
/// client 暂存 15 s 等 target 来 dial；桥接后双向泵字节，任一侧断开就两侧都关。
pub fn relay_server(bind: SocketAddr, password: Option<String>) -> io::Result<()> {
    let listener = TcpListener::bind(bind)
        .map_err(|e| io::Error::new(e.kind(), format!("中继端口 {} 无法监听（{e}）", bind)))?;
    let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
    let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));

    {
        let sessions = sessions.clone();
        thread::spawn(move || reap_sessions(sessions));
    }

    for incoming in listener.incoming() {
        let sock = match incoming {
            Ok(sock) => sock,
            Err(e) => {
                eprintln!("中继接受连接失败: {e}");
                continue;
            }
        };
        let targets = targets.clone();
        let sessions = sessions.clone();
        let password = password.clone();
        thread::spawn(move || {
            if let Err(e) = handle_relay(sock, targets, sessions, password) {
                eprintln!("中继连接异常: {e}");
            }
        });
    }
    Ok(())
}

fn handle_relay(
    mut sock: TcpStream,
    targets: TargetMap,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    password: Option<String>,
) -> io::Result<()> {
    let _ = tune(&sock);
    sock.set_read_timeout(Some(Duration::from_secs(90)))?;
    sock.set_write_timeout(Some(Duration::from_secs(90)))?;
    let line = read_line(&mut sock).map_err(io::Error::other)?;
    let hello: Hello =
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let role = match hello.role {
        Role::Target => "target",
        Role::Client => "client",
        Role::Dial => "dial",
        Role::Ping => "ping",
    };
    if !auth_ok(
        password.as_deref(),
        role,
        &hello.session,
        &hello.id,
        &hello.auth,
    ) {
        // 同参考实现：只记角色，不记 auth 值和会话内容（py:1657）。公网中继上的密码爆破靠这行日志才能察觉。
        eprintln!("中继: 认证失败 ({role})");
        reject(&mut sock, "relay auth failed");
        return Ok(());
    }

    match hello.role {
        Role::Target => target_register(sock, hello, targets),
        Role::Client => client_register(sock, hello, targets, sessions),
        Role::Dial => dial_bridge(sock, hello, sessions),
        Role::Ping => {
            let online = lock(&targets).contains_key(&hello.id);
            let reply = Reply {
                ok: Some(true),
                online: Some(online),
                ..Reply::default()
            };
            let _ = write_line(&mut sock, &reply);
            let _ = sock.shutdown(Shutdown::Both);
            Ok(())
        }
    }
}

fn target_register(mut sock: TcpStream, hello: Hello, targets: TargetMap) -> io::Result<()> {
    if hello.id.is_empty() {
        reject(&mut sock, "missing id");
        return Ok(());
    }
    let ident = hello.id.clone();
    let writer = Arc::new(Mutex::new(sock.try_clone()?));
    {
        let mut targets = lock(&targets);
        if targets.contains_key(&ident) {
            drop(targets);
            reject(&mut sock, "id already online");
            return Ok(());
        }
        targets.insert(ident.clone(), Arc::clone(&writer));
    }
    sock.set_read_timeout(None)?;
    sock.set_write_timeout(None)?;
    let mut buf = [0u8; 1024];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(_) => {}
        }
    }
    let mut targets = lock(&targets);
    if targets
        .get(&ident)
        .is_some_and(|current| Arc::ptr_eq(current, &writer))
    {
        targets.remove(&ident);
    }
    Ok(())
}

fn client_register(
    mut sock: TcpStream,
    hello: Hello,
    targets: TargetMap,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
) -> io::Result<()> {
    if hello.session.is_empty() {
        reject(&mut sock, "missing session");
        return Ok(());
    }
    let Some(target) = lock(&targets).get(&hello.id).cloned() else {
        reject(&mut sock, "target offline");
        return Ok(());
    };
    let reply = Reply {
        ok: Some(true),
        ..Reply::default()
    };
    write_line(&mut sock, &reply).map_err(io::Error::other)?;
    sock.set_read_timeout(None)?;
    sock.set_write_timeout(None)?;
    lock(&sessions).insert(
        hello.session.clone(),
        Session {
            client: sock,
            deadline: Instant::now() + Duration::from_secs(15),
        },
    );
    let dial = Reply {
        op: Some("dial".into()),
        session: Some(hello.session.clone()),
        ..Reply::default()
    };
    let notify = {
        let mut target = lock(&target);
        let _ = target.set_write_timeout(Some(DIAL_TIMEOUT));
        let res = write_line(&mut *target, &dial);
        let _ = target.set_write_timeout(None);
        if res.is_err() {
            // 通知写失败或超时说明目标长连接已失效：主动 shutdown 唤醒 target_register 退出。
            let _ = target.shutdown(Shutdown::Both);
        }
        res
    };
    if notify.is_err() {
        lock(&sessions).remove(&hello.session);
        let mut map = lock(&targets);
        if map
            .get(&hello.id)
            .is_some_and(|current| Arc::ptr_eq(current, &target))
        {
            map.remove(&hello.id);
        }
    }
    Ok(())
}

fn dial_bridge(
    sock: TcpStream,
    hello: Hello,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
) -> io::Result<()> {
    let Some(session) = lock(&sessions).remove(&hello.session) else {
        let _ = sock.shutdown(Shutdown::Both);
        return Ok(());
    };
    bridge(sock, session.client);
    Ok(())
}

fn bridge(a: TcpStream, b: TcpStream) {
    let _ = a.set_read_timeout(None);
    let _ = a.set_write_timeout(None);
    let _ = b.set_read_timeout(None);
    let _ = b.set_write_timeout(None);
    let Ok(b_for_a) = b.try_clone() else {
        return;
    };
    let Ok(a_for_b) = a.try_clone() else {
        return;
    };
    let t1 = thread::spawn(move || pump(a, b_for_a));
    let t2 = thread::spawn(move || pump(b, a_for_b));
    let _ = t1.join();
    let _ = t2.join();
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 64 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

fn reap_sessions(sessions: Arc<Mutex<HashMap<String, Session>>>) {
    loop {
        thread::sleep(Duration::from_secs(5));
        reap_expired_sessions(&sessions, Instant::now());
    }
}

fn reap_expired_sessions(sessions: &Mutex<HashMap<String, Session>>, now: Instant) {
    let mut sessions = lock(sessions);
    let expired: Vec<String> = sessions
        .iter()
        .filter(|(_, session)| session.deadline < now)
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        if let Some(session) = sessions.remove(&key) {
            let _ = session.client.shutdown(Shutdown::Both);
        }
    }
}

fn auth_ok(password: Option<&str>, role: &str, session: &str, id: &str, got: &str) -> bool {
    match password {
        None | Some("") => true,
        Some(password) => {
            let want = auth::relay_auth(Some(password), role, session, id);
            auth::proof_eq(&want, got)
        }
    }
}

fn reject(sock: &mut TcpStream, why: &str) {
    let reply = Reply {
        ok: Some(false),
        error: Some(why.to_owned()),
        ..Reply::default()
    };
    let _ = write_line(sock, &reply);
    let _ = sock.shutdown(Shutdown::Both);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 被控端向中继注册并等 dial 通知；每个 dial 起一个线程，以 TLS 服务端身份握手后
/// 交给 `handle_connection`，peer 记作 `"relay"`。断线 10 s 后重连，永不返回。
pub fn target_loop(
    ctx: Arc<ServerCtx>,
    relay_addr: String,
    ident: String,
    tls: Arc<rustls::ServerConfig>,
) {
    let Some((host, port, password)) = parse_relay(&relay_addr) else {
        // 原始串里可能带着中继密码，不能打进日志。
        eprintln!("中继地址格式错误：应为 host[:port[:密码]]，密码里不能有冒号");
        return;
    };
    loop {
        if let Err(e) = register_once(&ctx, &host, port, password.as_deref(), &ident, &tls) {
            eprintln!("中继注册失败({e})，10 秒后重试");
        }
        thread::sleep(Duration::from_secs(10));
    }
}

fn register_once(
    ctx: &Arc<ServerCtx>,
    host: &str,
    port: u16,
    password: Option<&str>,
    ident: &str,
    tls: &Arc<rustls::ServerConfig>,
) -> io::Result<()> {
    let mut sock = connect_bounded(host, port, DIAL_TIMEOUT)?;
    tune(&sock)?;
    // 写注册 hello 也受 15 s 期限保护（connect_bounded 只设建连超时，不设读写超时）。
    sock.set_read_timeout(Some(DIAL_TIMEOUT))?;
    sock.set_write_timeout(Some(DIAL_TIMEOUT))?;
    let hello = Hello {
        role: Role::Target,
        id: ident.to_owned(),
        session: String::new(),
        auth: auth::relay_auth(password, "target", "", ident),
    };
    // 注册连接要一直等 dial 通知，写完 hello 之后不再设读写上限（同参考实现）。
    write_line(&mut sock, &hello).map_err(io::Error::other)?;
    sock.set_read_timeout(None)?;
    sock.set_write_timeout(None)?;
    loop {
        let line = read_line(&mut sock).map_err(io::Error::other)?;
        let Ok(reply) = serde_json::from_str::<Reply>(&line) else {
            continue;
        };
        if reply.ok == Some(false) {
            let reason = reply.error.unwrap_or_else(|| "未知错误".to_owned());
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("中继拒绝注册: {reason}"),
            ));
        }
        if reply.op.as_deref() == Some("dial") {
            let Some(session) = reply.session else {
                continue;
            };
            let ctx = ctx.clone();
            let host = host.to_owned();
            let password = password.map(str::to_owned);
            let tls = tls.clone();
            thread::spawn(move || {
                if let Err(e) = dial_back(&ctx, &host, port, password.as_deref(), &session, &tls) {
                    eprintln!("中继拨入失败: {e}");
                }
            });
        }
    }
}

fn dial_back(
    ctx: &Arc<ServerCtx>,
    host: &str,
    port: u16,
    password: Option<&str>,
    session: &str,
    tls: &Arc<rustls::ServerConfig>,
) -> io::Result<()> {
    let mut sock = connect_bounded(host, port, DIAL_TIMEOUT)?;
    tune(&sock)?;
    // 参考实现对回拨有 15 s 上限（py:1832）：中继或对端连上之后不回数据，线程和套接字不能一直占着。
    sock.set_read_timeout(Some(DIAL_TIMEOUT))?;
    sock.set_write_timeout(Some(DIAL_TIMEOUT))?;
    let hello = Hello {
        role: Role::Dial,
        id: String::new(),
        session: session.to_owned(),
        auth: auth::relay_auth(password, "dial", session, ""),
    };
    write_line(&mut sock, &hello).map_err(io::Error::other)?;
    let mut conn = accept_tls(sock, tls, DIAL_TIMEOUT)?;
    handle_connection(ctx, &mut conn, "relay");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;

    use ratdesk_core::clock::SystemClock;
    use ratdesk_core::desktop::DesktopRegistry;
    use ratdesk_core::fs::{Fs, Meta, ReadSeek, WriteSeek};
    use ratdesk_core::lockout::Lockout;
    use ratdesk_core::platform::{ExecOutput, PResult, Platform, PlatformError, System};
    use ratdesk_core::server::ServerConfig;
    use ratdesk_core::tokens::Tokens;

    struct DummyFs;
    impl Fs for DummyFs {
        fn metadata(&self, _p: &Path) -> io::Result<Meta> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn symlink_metadata(&self, _p: &Path) -> io::Result<Meta> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn read_dir(&self, _p: &Path) -> io::Result<Vec<(String, Meta)>> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn create_dir_all(&self, _p: &Path) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn remove_all(&self, _p: &Path) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn canonicalize(&self, _p: &Path) -> io::Result<PathBuf> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn read_link(&self, _p: &Path) -> io::Result<PathBuf> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn open_read(&self, _p: &Path) -> io::Result<Box<dyn ReadSeek>> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn open_rw(&self, _p: &Path) -> io::Result<Box<dyn WriteSeek>> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn create_truncate(&self, _p: &Path) -> io::Result<Box<dyn WriteSeek>> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn read_to_string(&self, _p: &Path) -> io::Result<String> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        fn write_string(&self, _p: &Path, _s: &str) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    struct DummySystem;
    impl System for DummySystem {
        fn exec(&self, _cmd: &str, _cwd: &Path, _timeout: Duration) -> PResult<ExecOutput> {
            Err(PlatformError::Unsupported("unused".into()))
        }
        fn decode_output(&self, bytes: &[u8]) -> String {
            String::from_utf8_lossy(bytes).into_owned()
        }
        fn screenshot_png(&self) -> PResult<Vec<u8>> {
            Err(PlatformError::Unsupported("unused".into()))
        }
        fn msgbox(&self, _text: &str) -> PResult<()> {
            Err(PlatformError::Unsupported("unused".into()))
        }
        fn info(&self) -> serde_json::Map<String, serde_json::Value> {
            serde_json::Map::new()
        }
    }

    fn dummy_ctx_and_tls() -> (Arc<ServerCtx>, Arc<rustls::ServerConfig>) {
        let generated = rcgen::generate_simple_self_signed(vec!["ratdesk".to_owned()]).unwrap();
        let cert_der = generated.cert.der().to_vec();
        let bundle = crate::cert::CertBundle {
            fingerprint: auth::fingerprint(&cert_der),
            cert_der,
            key_der: generated.signing_key.serialize_der(),
            key_kind: crate::cert::KeyKind::Pkcs8,
        };
        let tls = crate::tls::server_config(&bundle).unwrap();
        let ctx = Arc::new(ServerCtx {
            config: ServerConfig {
                password: "pw".into(),
                root: None,
                no_exec: false,
                read_only: false,
                app_version: "test".into(),
            },
            fs: Arc::new(DummyFs),
            platform: Arc::new(Platform {
                name: "cli",
                capturer: None,
                injector: None,
                clipboard: None,
                system: Box::new(DummySystem),
            }),
            clock: Arc::new(SystemClock::default()),
            tokens: Tokens::default(),
            lockout: Lockout::default(),
            desktop: DesktopRegistry::default(),
            process_cwd: PathBuf::from("."),
        });
        (ctx, tls)
    }

    #[test]
    fn register_once_surfaces_relay_rejection_reason() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (srv_done_tx, srv_done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = read_line(&mut sock);
            reject(&mut sock, "relay auth failed");
            let _ = srv_done_tx.send(());
        });

        let (ctx, tls) = dummy_ctx_and_tls();
        let (cli_done_tx, cli_done_rx) = mpsc::channel();
        let client = thread::spawn(move || {
            let res = register_once(&ctx, "127.0.0.1", port, Some("wrong"), "AB12CD", &tls);
            let _ = cli_done_tx.send(res);
        });

        let err = cli_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("register_once 应在截止时间内返回")
            .unwrap_err();
        srv_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("测试中继应在截止时间内退出");
        client.join().unwrap();
        server.join().unwrap();

        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            err.to_string().contains("relay auth failed"),
            "错误里应带中继返回的拒绝原因，实际: {err}"
        );
    }

    #[test]
    fn concurrent_client_registers_serialize_dial_lines() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let mut target_rx = TcpStream::connect(target_addr).unwrap();
        let (target_tx, _) = target_listener.accept().unwrap();
        target_rx
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
        lock(&targets).insert("AB12CD".to_owned(), Arc::new(Mutex::new(target_tx)));
        let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));

        const N: usize = 8;
        let mut handles = Vec::with_capacity(N);
        let mut client_peers = Vec::with_capacity(N);
        for idx in 0..N {
            let lsn = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = lsn.local_addr().unwrap();
            let peer = TcpStream::connect(addr).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (sock, _) = lsn.accept().unwrap();
            client_peers.push(peer);

            let targets = Arc::clone(&targets);
            let sessions = Arc::clone(&sessions);
            let hello = Hello {
                role: Role::Client,
                id: "AB12CD".to_owned(),
                session: format!("sess-{idx:02}"),
                auth: String::new(),
            };
            let (done_tx, done_rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                let res = client_register(sock, hello, targets, sessions);
                let _ = done_tx.send(res);
            });
            handles.push((done_rx, handle));
        }

        let mut received = std::collections::BTreeSet::new();
        for _ in 0..N {
            let line = read_line(&mut target_rx).expect("目标机应收到完整的 dial 行");
            let reply: Reply = serde_json::from_str(&line).expect("并发写出的 JSON 行不应交错损坏");
            assert_eq!(reply.op.as_deref(), Some("dial"));
            received.insert(reply.session.expect("应携带 session"));
        }
        for (done_rx, handle) in handles {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("client_register 应在截止时间内返回")
                .unwrap();
            handle.join().unwrap();
        }
        for mut peer in client_peers {
            let line = read_line(&mut peer).expect("客户端应收到 ok:true 回应");
            let reply: Reply = serde_json::from_str(&line).unwrap();
            assert_eq!(reply.ok, Some(true));
        }
        let expected: std::collections::BTreeSet<String> =
            (0..N).map(|idx| format!("sess-{idx:02}")).collect();
        assert_eq!(received, expected);
    }

    #[test]
    fn client_register_rejects_empty_session() {
        let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));
        let lsn = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lsn.local_addr().unwrap();
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (sock, _) = lsn.accept().unwrap();

        let hello = Hello {
            role: Role::Client,
            id: "AB12CD".to_owned(),
            session: String::new(),
            auth: String::new(),
        };
        client_register(sock, hello, Arc::clone(&targets), Arc::clone(&sessions)).unwrap();
        let line = read_line(&mut peer).unwrap();
        let reply: Reply = serde_json::from_str(&line).unwrap();
        assert_eq!(reply.ok, Some(false));
        assert_eq!(reply.error.as_deref(), Some("missing session"));
        assert!(lock(&sessions).is_empty());
    }

    #[test]
    fn client_register_evicts_dead_target_on_notify_failure() {
        let target_lsn = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_lsn.local_addr().unwrap();
        let target_peer = TcpStream::connect(target_addr).unwrap();
        let (target_tx, _) = target_lsn.accept().unwrap();
        // 关闭本地写端并丢弃对端，制造必定失败的写目标连接。
        let _ = target_tx.shutdown(Shutdown::Both);
        drop(target_peer);

        let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
        lock(&targets).insert("AB12CD".to_owned(), Arc::new(Mutex::new(target_tx)));
        let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));

        let client_lsn = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = client_lsn.local_addr().unwrap();
        let _client_peer = TcpStream::connect(client_addr).unwrap();
        let (client_sock, _) = client_lsn.accept().unwrap();

        let hello = Hello {
            role: Role::Client,
            id: "AB12CD".to_owned(),
            session: "dead-sess".to_owned(),
            auth: String::new(),
        };
        client_register(
            client_sock,
            hello,
            Arc::clone(&targets),
            Arc::clone(&sessions),
        )
        .unwrap();
        assert!(
            !lock(&sessions).contains_key("dead-sess"),
            "通知目标失败后应立即清理 session"
        );
        assert!(
            !lock(&targets).contains_key("AB12CD"),
            "通知目标失败后应立即移出失联 target，避免阻塞重连"
        );
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let a = TcpStream::connect(addr).unwrap();
        let (b, _) = listener.accept().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        a.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        b.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        (a, b)
    }

    #[test]
    fn handle_relay_covers_ping_auth_errors_and_duplicate_target() {
        let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));
        let pw = Some("secret-rpw".to_owned());

        // 1. 非法 JSON 报错退出。
        let (mut cli, srv) = tcp_pair();
        cli.write_all(b"not-json\n").unwrap();
        let err =
            handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 2. 认证失败返回 relay auth failed。
        let (mut cli, srv) = tcp_pair();
        write_line(
            &mut cli,
            &Hello {
                role: Role::Ping,
                id: "AB12CD".into(),
                session: String::new(),
                auth: "bad-hmac".into(),
            },
        )
        .unwrap();
        handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap();
        let reply: Reply = serde_json::from_str(&read_line(&mut cli).unwrap()).unwrap();
        assert_eq!(reply.ok, Some(false));
        assert_eq!(reply.error.as_deref(), Some("relay auth failed"));

        // 3. Ping 离线目标 -> online: false。
        let (mut cli, srv) = tcp_pair();
        write_line(
            &mut cli,
            &Hello {
                role: Role::Ping,
                id: "AB12CD".into(),
                session: String::new(),
                auth: auth::relay_auth(pw.as_deref(), "ping", "", "AB12CD"),
            },
        )
        .unwrap();
        handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap();
        let reply: Reply = serde_json::from_str(&read_line(&mut cli).unwrap()).unwrap();
        assert_eq!(reply.ok, Some(true));
        assert_eq!(reply.online, Some(false));

        // 4. Target 空 id -> missing id。
        let (mut cli, srv) = tcp_pair();
        write_line(
            &mut cli,
            &Hello {
                role: Role::Target,
                id: String::new(),
                session: String::new(),
                auth: auth::relay_auth(pw.as_deref(), "target", "", ""),
            },
        )
        .unwrap();
        handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap();
        let reply: Reply = serde_json::from_str(&read_line(&mut cli).unwrap()).unwrap();
        assert_eq!(reply.ok, Some(false));
        assert_eq!(reply.error.as_deref(), Some("missing id"));

        // 5. Client 目标离线 -> target offline。
        let (mut cli, srv) = tcp_pair();
        write_line(
            &mut cli,
            &Hello {
                role: Role::Client,
                id: "AB12CD".into(),
                session: "s1".into(),
                auth: auth::relay_auth(pw.as_deref(), "client", "s1", "AB12CD"),
            },
        )
        .unwrap();
        handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap();
        let reply: Reply = serde_json::from_str(&read_line(&mut cli).unwrap()).unwrap();
        assert_eq!(reply.ok, Some(false));
        assert_eq!(reply.error.as_deref(), Some("target offline"));

        // 6. Dial 未知 session -> 直接断开并返回 Ok(())。
        let (mut cli, srv) = tcp_pair();
        write_line(
            &mut cli,
            &Hello {
                role: Role::Dial,
                id: String::new(),
                session: "no-such-session".into(),
                auth: auth::relay_auth(pw.as_deref(), "dial", "no-such-session", ""),
            },
        )
        .unwrap();
        handle_relay(srv, Arc::clone(&targets), Arc::clone(&sessions), pw.clone()).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(cli.read(&mut buf).unwrap(), 0);

        // 7. 正常注册 Target -> 重复注册被拒 -> Ping 在线为 true -> Target 断开后自动摘除。
        let (mut target_cli, target_srv) = tcp_pair();
        write_line(
            &mut target_cli,
            &Hello {
                role: Role::Target,
                id: "AB12CD".into(),
                session: String::new(),
                auth: auth::relay_auth(pw.as_deref(), "target", "", "AB12CD"),
            },
        )
        .unwrap();
        let (target_done_tx, target_done_rx) = mpsc::channel();
        let t_targets = Arc::clone(&targets);
        let t_sessions = Arc::clone(&sessions);
        let t_pw = pw.clone();
        let target_thread = thread::spawn(move || {
            let res = handle_relay(target_srv, t_targets, t_sessions, t_pw);
            let _ = target_done_tx.send(res);
        });

        // 轮询有界等待 target 登记（通过 ping 观察外部边界，避免 sleep）。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (mut p_cli, p_srv) = tcp_pair();
            write_line(
                &mut p_cli,
                &Hello {
                    role: Role::Ping,
                    id: "AB12CD".into(),
                    session: String::new(),
                    auth: auth::relay_auth(pw.as_deref(), "ping", "", "AB12CD"),
                },
            )
            .unwrap();
            handle_relay(
                p_srv,
                Arc::clone(&targets),
                Arc::clone(&sessions),
                pw.clone(),
            )
            .unwrap();
            let reply: Reply = serde_json::from_str(&read_line(&mut p_cli).unwrap()).unwrap();
            if reply.online == Some(true) {
                break;
            }
            assert!(Instant::now() < deadline, "target 未在截止时间内上线");
            thread::yield_now();
        }

        // 重复注册同一 ID 必须被拒。
        let (mut dup_cli, dup_srv) = tcp_pair();
        write_line(
            &mut dup_cli,
            &Hello {
                role: Role::Target,
                id: "AB12CD".into(),
                session: String::new(),
                auth: auth::relay_auth(pw.as_deref(), "target", "", "AB12CD"),
            },
        )
        .unwrap();
        handle_relay(
            dup_srv,
            Arc::clone(&targets),
            Arc::clone(&sessions),
            pw.clone(),
        )
        .unwrap();
        let reply: Reply = serde_json::from_str(&read_line(&mut dup_cli).unwrap()).unwrap();
        assert_eq!(reply.ok, Some(false));
        assert_eq!(reply.error.as_deref(), Some("id already online"));

        // Target 发任意心跳字节后关闭连接，target_register 退出并清理注册表。
        target_cli.write_all(b"keepalive").unwrap();
        drop(target_cli);
        target_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("target_register 应在断连后退出")
            .unwrap();
        target_thread.join().unwrap();
        assert!(!lock(&targets).contains_key("AB12CD"));
    }

    #[test]
    fn reap_expired_sessions_closes_and_removes_only_expired() {
        let (mut expired_peer, expired_srv) = tcp_pair();
        let (_fresh_peer, fresh_srv) = tcp_pair();
        let now = Instant::now();
        let sessions: Mutex<HashMap<String, Session>> = Mutex::new(HashMap::new());
        {
            let mut map = lock(&sessions);
            map.insert(
                "old".into(),
                Session {
                    client: expired_srv,
                    deadline: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
                },
            );
            map.insert(
                "fresh".into(),
                Session {
                    client: fresh_srv,
                    deadline: now + Duration::from_secs(60),
                },
            );
        }

        reap_expired_sessions(&sessions, now);
        {
            let map = lock(&sessions);
            assert!(!map.contains_key("old"));
            assert!(map.contains_key("fresh"));
        }
        // 已过期的对端已被 shutdown，读到 EOF。
        let mut buf = [0u8; 8];
        assert_eq!(expired_peer.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn relay_end_to_end_target_dial_bridge_and_relay_dialer() {
        use ratdesk_core::client::Dialer;
        use ratdesk_proto::wire;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let temp_dir = std::env::temp_dir().join(format!(
            "ratdesk-relay-e2e-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let known_hosts = temp_dir.join("known_hosts.json");

        // 启动有界测试中继：恰好接受 4 条连接（target、ping、client、dial）后自然退出。
        let relay_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_port = relay_listener.local_addr().unwrap().port();
        let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));
        let relay_pw = Some("rpw-e2e".to_owned());

        let (relay_done_tx, relay_done_rx) = mpsc::channel();
        let relay_targets = Arc::clone(&targets);
        let relay_sessions = Arc::clone(&sessions);
        let relay_pw_srv = relay_pw.clone();
        let relay_thread = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..4 {
                let (sock, _) = relay_listener.accept().unwrap();
                let t = Arc::clone(&relay_targets);
                let s = Arc::clone(&relay_sessions);
                let p = relay_pw_srv.clone();
                let (w_tx, w_rx) = mpsc::channel();
                let handle = thread::spawn(move || {
                    let _ = handle_relay(sock, t, s, p);
                    let _ = w_tx.send(());
                });
                workers.push((w_rx, handle));
            }
            for (w_rx, handle) in workers {
                w_rx.recv_timeout(Duration::from_secs(10))
                    .expect("中继连接工作线程应在截止时间内退出");
                handle.join().unwrap();
            }
            let _ = relay_done_tx.send(());
        });

        let (ctx, tls) = dummy_ctx_and_tls();
        let (target_done_tx, target_done_rx) = mpsc::channel();
        let target_ctx = Arc::clone(&ctx);
        let target_tls = Arc::clone(&tls);
        let target_thread = thread::spawn(move || {
            let res = register_once(
                &target_ctx,
                "127.0.0.1",
                relay_port,
                Some("rpw-e2e"),
                "AB12CD",
                &target_tls,
            );
            let _ = target_done_tx.send(res);
        });

        // 通过 ping 确认目标已在中继上线（同时消耗第 2 条连接）。
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock(&targets).contains_key("AB12CD") {
            assert!(Instant::now() < deadline, "target 未在截止时间内注册");
            thread::yield_now();
        }
        {
            let mut ping = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            ping.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            write_line(
                &mut ping,
                &Hello {
                    role: Role::Ping,
                    id: "AB12CD".into(),
                    session: String::new(),
                    auth: auth::relay_auth(relay_pw.as_deref(), "ping", "", "AB12CD"),
                },
            )
            .unwrap();
            let reply: Reply = serde_json::from_str(&read_line(&mut ping).unwrap()).unwrap();
            assert_eq!(reply.online, Some(true));
        }

        // 用真实 RelayDialer 拨号（消耗第 3 条 client 与第 4 条 dial 连接，跑通 dial_back + bridge + pump + TLS）。
        let dialer = crate::dial::RelayDialer {
            relay_host: "127.0.0.1".into(),
            relay_port,
            relay_password: Some("rpw-e2e".into()),
            ident: "AB12CD".into(),
            known_hosts: known_hosts.clone(),
            trust_new: true,
            fingerprint: Arc::default(),
        };
        let mut conn = dialer.dial().expect("经中继建立 TLS 连接应成功");
        assert!(dialer.fingerprint().is_some());
        conn.set_timeout(Some(Duration::from_secs(5))).unwrap();
        // 发送 auth1（非预期密码也无需完成全部 PBKDF2，发送版本过低立即收到服务端回包，验证双向 TLS 泵通畅）。
        wire::write_json(
            &mut *conn,
            &serde_json::json!({"op": "auth1", "nc": "00", "ver": 1}),
        )
        .unwrap();
        conn.flush().unwrap();
        let resp = wire::read_json(&mut *conn).unwrap();
        assert_eq!(resp.get("ok").and_then(|v| v.as_bool()), Some(false));
        drop(conn);

        // 关闭中继里保存的目标长连接，促使 register_once 干净退出。
        if let Some(target_sock) = lock(&targets).get("AB12CD").cloned() {
            let _ = lock(&target_sock).shutdown(Shutdown::Both);
        }
        let _ = target_done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("register_once 应在目标连接关闭后退出");
        target_thread.join().unwrap();
        relay_done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("测试中继应在 4 条连接完成后退出");
        relay_thread.join().unwrap();

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn relay_dialer_surfaces_rejection_and_target_loop_exits_on_bad_addr() {
        use ratdesk_core::client::Dialer;

        // target_loop 对格式非法的地址立即返回，不进入无限重试循环。
        let (ctx, tls) = dummy_ctx_and_tls();
        target_loop(ctx, String::new(), "AB12CD".into(), tls);

        // 中继拒绝客户端密码时，RelayDialer::dial 返回带原因的错误。
        let lsn = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = lsn.local_addr().unwrap().port();
        let (srv_tx, srv_rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            let (sock, _) = lsn.accept().unwrap();
            let targets: TargetMap = Arc::new(Mutex::new(HashMap::new()));
            let sessions: Arc<Mutex<HashMap<String, Session>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let _ = handle_relay(sock, targets, sessions, Some("right-pw".into()));
            let _ = srv_tx.send(());
        });

        let dialer = crate::dial::RelayDialer {
            relay_host: "127.0.0.1".into(),
            relay_port: port,
            relay_password: Some("wrong-pw".into()),
            ident: "AB12CD".into(),
            known_hosts: PathBuf::from("unused.json"),
            trust_new: false,
            fingerprint: Arc::default(),
        };
        let err = dialer.dial().err().expect("密码错误时拨号应失败");
        srv_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("测试中继线程应退出");
        srv.join().unwrap();
        assert!(err.to_string().contains("relay auth failed"), "{err}");
    }

    #[test]
    fn relay_server_rejects_busy_port() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = busy.local_addr().unwrap();
        let err = relay_server(addr, None).unwrap_err();
        assert!(err.to_string().contains("无法监听"), "{err}");
    }
}
