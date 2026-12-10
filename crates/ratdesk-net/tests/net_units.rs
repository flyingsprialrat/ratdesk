//! WP3 的小单元：中继地址解析、TOFU 记录、证书生成/复用、TLS 握手的期限。
//!
//! 握手期限一条要用真实套接字（回环地址上的临时端口），其余不碰网络。
#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratdesk_core::client::Dialer;
use ratdesk_core::server::Conn;
use ratdesk_net::cert::{CertBundle, KeyKind, load_or_create};
use ratdesk_net::dial::{DirectDialer, connect_bounded, parse_relay, probe_direct};
use ratdesk_net::tls::{TlsConn, accept_tls, connect_tls, server_config};
use ratdesk_net::tofu::{Verdict, check, record, verify};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 系统临时目录下的独立目录，离开作用域时删除——断言失败的路径上也会删。
/// 里面会有测试生成的私钥文件，不能留在磁盘上。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ratdesk-{tag}-{nanos}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn relay_address_parsing() {
    assert_eq!(
        parse_relay("example.com"),
        Some(("example.com".into(), 47780, None))
    );
    assert_eq!(
        parse_relay("example.com:1234"),
        Some(("example.com".into(), 1234, None))
    );
    assert_eq!(
        parse_relay("example.com:1234:pw"),
        Some(("example.com".into(), 1234, Some("pw".into())))
    );
    assert_eq!(
        parse_relay("example.com::pw"),
        Some(("example.com".into(), 47780, Some("pw".into())))
    );
    assert_eq!(parse_relay(""), None);
    assert_eq!(parse_relay("host:notaport"), None);
    // 密码里带冒号就说不清哪一段是密码：拒绝，由调用方提示改写，不去猜。
    assert_eq!(parse_relay("a:b:c:d"), None);
}

#[test]
fn tofu_first_seen_match_and_mismatch() {
    let dir = TempDir::new("tofu");
    let path = dir.path().join("known_hosts.json");
    assert_eq!(
        check(&path, "1.2.3.4:47777", "aa", true).unwrap(),
        Verdict::FirstSeen
    );
    assert_eq!(
        check(&path, "1.2.3.4:47777", "aa", true).unwrap(),
        Verdict::Match
    );
    assert_eq!(
        check(&path, "1.2.3.4:47777", "bb", true).unwrap(),
        Verdict::Mismatch {
            recorded: "aa".into()
        }
    );
    assert!(check(&path, "new:1", "cc", false).is_err());
}

#[test]
fn cert_generation_is_stable() {
    let dir = TempDir::new("cert");
    let first = load_or_create(dir.path()).unwrap();
    assert_eq!(first.fingerprint.len(), 64);
    assert!(dir.path().join("server_cert.pem").exists());
    assert!(dir.path().join("server_key.pem").exists());
    let second = load_or_create(dir.path()).unwrap();
    assert_eq!(first.cert_der, second.cert_der);
    assert_eq!(first.key_der, second.key_der);
    assert_eq!(first.fingerprint, second.fingerprint);
    let config = server_config(&first).unwrap();
    assert_eq!(config.max_early_data_size, 0);
}

#[test]
fn server_does_not_issue_session_tickets() {
    // 参考实现把 `ctx.num_tickets` 设成 0（py:1289）：控制端的数据连接发完就关、不读回，
    // 留在它接收缓冲里的票据会让关闭变成复位，被控端还没读走的数据就丢了（上传丢尾）。
    // 实测 Python 控制端连 Rust 被控端：不关会话恢复时 5 字节的上传都会传成 0 字节。
    let dir = TempDir::new("cert-tickets");
    let cert = load_or_create(dir.path()).unwrap();
    let config = server_config(&cert).unwrap();
    assert_eq!(
        config.send_tls13_tickets, 0,
        "被控端不能发 TLS 1.3 会话票据"
    );
}

#[test]
fn debug_output_never_shows_the_private_key() {
    let dir = TempDir::new("cert-debug");
    let cert = load_or_create(dir.path()).unwrap();
    let shown = format!("{cert:?}");
    assert!(shown.contains("<redacted>"), "{shown}");
    assert!(!shown.contains(&format!("{:?}", cert.key_der)), "{shown}");
}

/// 对端连上之后一直不说话：握手必须在给定的期限内放弃。
/// 没有期限的话，这样一条连接的线程和套接字会一直占着，谁都能连几下把它们耗光。
#[test]
fn tls_handshake_gives_up_when_the_peer_stays_silent() {
    let dir = TempDir::new("cert-silent");
    let cert = load_or_create(dir.path()).unwrap();
    let tls = Arc::new(server_config(&cert).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // 客户端只连不发，握手的材料永远到不齐。
    let _silent = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_side, _) = listener.accept().unwrap();

    let started = Instant::now();
    let error = accept_tls(server_side, &tls, Duration::from_millis(300)).unwrap_err();
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "{error}"
    );
    // 只卡宽松的上界：防止实现退回成「一直等」。不卡下界，慢机器上不会误报。
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "握手等了 {:?}",
        started.elapsed()
    );
}

#[test]
fn tofu_verify_is_read_only_and_record_refuses_overwrite() {
    let dir = TempDir::new("tofu-split");
    let path = dir.path().join("known_hosts.json");

    // verify 绝不写盘：即使 trust_new=true 也不能提前建出 known_hosts.json。
    assert_eq!(
        verify(&path, "1.2.3.4:47777", "aa", true).unwrap(),
        Verdict::FirstSeen
    );
    assert!(!path.exists(), "verify 不应提前写盘");

    record(&path, "1.2.3.4:47777", "aa").unwrap();
    assert_eq!(
        verify(&path, "1.2.3.4:47777", "aa", false).unwrap(),
        Verdict::Match
    );
    // 同指纹重复 record 幂等成功；不同指纹拒绝覆盖。
    record(&path, "1.2.3.4:47777", "aa").unwrap();
    let err = record(&path, "1.2.3.4:47777", "bb").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
}

/// 服务端发出的证书与握手签名所用的私钥不匹配时，握手必须失败且绝不能把未验真证书写进 known_hosts.json。
#[test]
fn failed_tls_handshake_does_not_pollute_known_hosts() {
    let dir = TempDir::new("tofu-spoof");
    let known_hosts = dir.path().join("known_hosts.json");

    let cert_a = load_or_create(&dir.path().join("a")).unwrap();
    let cert_b = load_or_create(&dir.path().join("b")).unwrap();
    // 伪造服务端：发送 cert_a 的证书，却用 cert_b 的私钥签名，握手会在 CertificateVerify 阶段失败。
    let spoofed = CertBundle {
        cert_der: cert_a.cert_der.clone(),
        key_der: cert_b.key_der.clone(),
        key_kind: KeyKind::Pkcs8,
        fingerprint: cert_a.fingerprint.clone(),
    };
    let spoof_tls = server_config(&spoofed).unwrap();
    let real_tls = server_config(&cert_a).unwrap();

    let run_handshake = |srv_tls: Arc<rustls::ServerConfig>| -> io::Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            if let Ok((tcp, _)) = listener.accept() {
                let _ = accept_tls(tcp, &srv_tls, Duration::from_secs(5));
            }
            let _ = done_tx.send(());
        });
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let res = connect_tls(tcp, &known_hosts, "spoof.test:47777", "spoof.test", true)
            .map(|(_, fp)| fp);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("测试 TLS 服务端应在截止时间内退出");
        srv.join().unwrap();
        res
    };

    assert!(
        run_handshake(spoof_tls).is_err(),
        "证书与私钥不匹配时 TLS 握手必须失败"
    );
    assert!(
        !known_hosts.exists(),
        "握手签名未通过时绝不能向 known_hosts.json 落盘"
    );

    // 换回真正持有 cert_a 私钥的服务端：首次连接应成功，并在此之后把 cert_a 指纹落盘。
    let fp = run_handshake(real_tls).unwrap();
    assert_eq!(fp, cert_a.fingerprint);
    assert_eq!(
        verify(&known_hosts, "spoof.test:47777", &cert_a.fingerprint, false).unwrap(),
        Verdict::Match
    );
}

#[test]
fn accept_tls_enables_tcp_nodelay() {
    let dir = TempDir::new("nodelay");
    let cert = load_or_create(dir.path()).unwrap();
    let cfg = server_config(&cert).unwrap();
    let known_hosts = dir.path().join("known_hosts.json");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let srv = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = accept_tls(tcp, &cfg, Duration::from_secs(5)).unwrap();
        let nodelay = match conn {
            TlsConn::Server(stream) => stream.sock.nodelay().unwrap(),
            TlsConn::Client(_) => unreachable!(),
        };
        let _ = done_tx.send(nodelay);
    });

    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let (client_conn, _) =
        connect_tls(tcp, &known_hosts, "nodelay.test:47777", "localhost", true).unwrap();
    let client_nodelay = match client_conn {
        TlsConn::Client(stream) => stream.sock.nodelay().unwrap(),
        TlsConn::Server(_) => unreachable!(),
    };
    let server_nodelay = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("服务端 TLS 握手应在截止时间内结束");
    srv.join().unwrap();

    assert!(server_nodelay, "accept_tls 必须开启 TCP_NODELAY");
    assert!(client_nodelay, "connect_tls 必须开启 TCP_NODELAY");
}

#[test]
fn direct_dialer_roundtrip_pins_fingerprint_and_rejects_swap() {
    let dir = TempDir::new("direct-dialer");
    let cert_a = load_or_create(&dir.path().join("a")).unwrap();
    let cert_b = load_or_create(&dir.path().join("b")).unwrap();
    let tls_a = server_config(&cert_a).unwrap();
    let tls_b = server_config(&cert_b).unwrap();
    let known_hosts = dir.path().join("known_hosts.json");

    let run_echo_server =
        |cfg: Arc<rustls::ServerConfig>| -> (u16, mpsc::Receiver<()>, thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (done_tx, done_rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                if let Ok((tcp, _)) = listener.accept()
                    && let Ok(mut conn) = accept_tls(tcp, &cfg, Duration::from_secs(5))
                {
                    let _ = conn.set_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4];
                    if conn.read_exact(&mut buf).is_ok() {
                        let _ = conn.write_all(&buf);
                        let _ = conn.flush();
                    }
                }
                let _ = done_tx.send(());
            });
            (port, done_rx, handle)
        };

    // 1. 首次连接 trust_new=false 必须被拒。
    let (port0, rx0, srv0) = run_echo_server(Arc::clone(&tls_a));
    let untrusted = DirectDialer {
        host: "127.0.0.1".into(),
        port: port0,
        known_hosts: known_hosts.clone(),
        trust_new: false,
        fingerprint: Arc::default(),
    };
    assert!(untrusted.dial().is_err());
    rx0.recv_timeout(Duration::from_secs(5)).unwrap();
    srv0.join().unwrap();

    // 2. 首次连接 trust_new=true 成功，验证 TlsConn 双向读写并固定会话指纹。
    let (port1, rx1, srv1) = run_echo_server(Arc::clone(&tls_a));
    let mut dialer = DirectDialer {
        host: "127.0.0.1".into(),
        port: port1,
        known_hosts: known_hosts.clone(),
        trust_new: true,
        fingerprint: Arc::default(),
    };
    let mut conn = dialer.dial().unwrap();
    assert_eq!(
        dialer.fingerprint().as_deref(),
        Some(cert_a.fingerprint.as_str())
    );
    conn.set_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(b"ping").unwrap();
    conn.flush().unwrap();
    let mut reply = [0u8; 4];
    conn.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"ping");
    drop(conn);
    rx1.recv_timeout(Duration::from_secs(5)).unwrap();
    srv1.join().unwrap();

    // 3. 换用另一把证书（即使端口不同、known_hosts 无该端口记录且 trust_new=true）：
    //    控制连接已固定会话指纹，数据连接必须将 trust_new 置为 false 并拒绝未知新证书。
    let (port2, rx2, srv2) = run_echo_server(Arc::clone(&tls_b));
    dialer.port = port2;
    assert!(
        dialer.dial().is_err(),
        "会话指纹固定后，后续连接不允许再信任未知新证书"
    );
    rx2.recv_timeout(Duration::from_secs(5)).unwrap();
    srv2.join().unwrap();
}

#[test]
fn probe_direct_and_connect_bounded_cover_success_and_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(probe_direct("127.0.0.1", port));
    assert!(connect_bounded("127.0.0.1", port, Duration::from_secs(2)).is_ok());

    // 语法非法的地址与已关闭的回环端口均返回 false / Err（不触发外部 DNS）。
    assert!(!probe_direct(":::invalid", 47777));
    assert!(connect_bounded(":::invalid", 47777, Duration::from_millis(200)).is_err());
    drop(listener);
    assert!(!probe_direct("127.0.0.1", port));
    assert!(connect_bounded("127.0.0.1", port, Duration::from_millis(500)).is_err());
}

#[test]
fn cert_error_paths_and_unix_key_permissions() {
    // 1. 仅存在证书文件（缺私钥）-> 报错不覆盖。
    let dir_only_cert = TempDir::new("cert-only");
    fs::write(dir_only_cert.path().join("server_cert.pem"), "dummy").unwrap();
    let err = load_or_create(dir_only_cert.path()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("不完整"), "{err}");

    // 2. 仅存在私钥文件（缺证书）-> 报错不覆盖。
    let dir_only_key = TempDir::new("key-only");
    fs::write(dir_only_key.path().join("server_key.pem"), "dummy").unwrap();
    let err = load_or_create(dir_only_key.path()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

    // 3. 证书文件为空 -> InvalidData。
    let dir_empty_cert = TempDir::new("cert-empty");
    fs::write(dir_empty_cert.path().join("server_cert.pem"), "").unwrap();
    fs::write(dir_empty_key_path(&dir_empty_cert), "").unwrap();
    let err = load_or_create(dir_empty_cert.path()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("证书文件为空"), "{err}");

    // 4. 合法证书 + 空私钥文件 -> InvalidData。
    let dir_valid = TempDir::new("cert-valid-src");
    let _ = load_or_create(dir_valid.path()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir_valid.path().join("server_key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "私钥文件在 Unix 上必须为 0600 权限");
    }
    let dir_empty_key = TempDir::new("key-empty");
    fs::copy(
        dir_valid.path().join("server_cert.pem"),
        dir_empty_key.path().join("server_cert.pem"),
    )
    .unwrap();
    fs::write(dir_empty_key.path().join("server_key.pem"), "").unwrap();
    let err = load_or_create(dir_empty_key.path()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("私钥文件为空"), "{err}");
}

fn dir_empty_key_path(dir: &TempDir) -> PathBuf {
    dir.path().join("server_key.pem")
}

#[test]
fn tofu_handles_whitespace_and_rejects_corrupted_json() {
    let dir = TempDir::new("tofu-corrupt");
    let path = dir.path().join("known_hosts.json");

    // 仅空白的文件视为空主机簿。
    fs::write(&path, "   \n\t  ").unwrap();
    assert_eq!(
        verify(&path, "h:1", "aa", true).unwrap(),
        Verdict::FirstSeen
    );

    // 损坏 JSON 必须报 InvalidData，绝不当成空文件悄悄覆盖。
    fs::write(&path, "{corrupted").unwrap();
    let err = verify(&path, "h:1", "aa", true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    let err = record(&path, "h:1", "aa").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "{corrupted");
}
