//! 被控端监听：接受 TCP → IP 白名单 → TLS 握手 → 每条连接一个线程交给
//! `ratdesk_core::server::handle_connection`（py:1225–1347）。可选同时向中继注册（[`crate::relay::target_loop`]）。

use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread;

use ratdesk_core::server::{ServerCtx, handle_connection};

use crate::tls::{HANDSHAKE_TIMEOUT, accept_tls};

/// 监听选项（对应 `serve` 的网络相关开关）。
#[derive(Clone)]
pub struct ListenOptions {
    pub bind: SocketAddr,
    /// IP 白名单（CIDR 文本，格式照 py `--allow`）；空表示不限。
    pub allow: Vec<String>,
    /// 中继地址 `host[:port[:password]]`；`None` 不注册。
    pub relay: Option<String>,
    /// 注册到中继时使用的 6 位目标机 ID。
    pub ident: String,
}

impl std::fmt::Debug for ListenOptions {
    /// `relay` 里带着中继密码，不能进 Debug 输出。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenOptions")
            .field("bind", &self.bind)
            .field("allow", &self.allow)
            .field("relay", &self.relay.as_ref().map(|_| "<redacted>"))
            .field("ident", &self.ident)
            .finish()
    }
}

/// 阻塞运行直到监听失败。端口被占用要响亮失败并给出可读原因。
pub fn serve(
    ctx: Arc<ServerCtx>,
    opts: ListenOptions,
    tls: Arc<rustls::ServerConfig>,
) -> io::Result<()> {
    let listener = TcpListener::bind(opts.bind)
        .map_err(|e| io::Error::new(e.kind(), format!("端口 {} 无法监听（{e}）", opts.bind)))?;

    if let Some(relay) = opts.relay.clone() {
        let ctx = ctx.clone();
        let tls = tls.clone();
        let ident = opts.ident.clone();
        thread::spawn(move || crate::relay::target_loop(ctx, relay, ident, tls));
    }

    for incoming in listener.incoming() {
        let tcp = match incoming {
            Ok(tcp) => tcp,
            Err(e) => {
                eprintln!("接受连接失败: {e}");
                continue;
            }
        };
        handle_accepted(tcp, &opts.allow, ctx.clone(), tls.clone());
    }
    Ok(())
}

fn handle_accepted(
    tcp: std::net::TcpStream,
    allow: &[String],
    ctx: Arc<ServerCtx>,
    tls: Arc<rustls::ServerConfig>,
) -> Option<thread::JoinHandle<()>> {
    let Ok(peer) = tcp.peer_addr() else {
        return None;
    };
    if !allowed(allow, peer.ip()) {
        eprintln!("拒绝连接：{} 不在 --allow 白名单", peer.ip());
        return None;
    }
    Some(thread::spawn(move || {
        let mut conn = match accept_tls(tcp, &tls, HANDSHAKE_TIMEOUT) {
            Ok(conn) => conn,
            Err(e) => {
                eprintln!("TLS 握手失败 {}: {e}", peer.ip());
                return;
            }
        };
        handle_connection(&ctx, &mut conn, &peer.ip().to_string());
    }))
}

fn allowed(allow: &[String], ip: IpAddr) -> bool {
    if allow.is_empty() {
        return true;
    }
    allow.iter().any(|entry| cidr_contains(entry, ip))
}

fn cidr_contains(spec: &str, ip: IpAddr) -> bool {
    let Ok(parsed) = spec.trim().parse::<IpAddr>() else {
        let Some((addr, prefix)) = spec.trim().split_once('/') else {
            return false;
        };
        let Ok(addr) = addr.parse::<IpAddr>() else {
            return false;
        };
        let Ok(prefix) = prefix.parse::<u32>() else {
            return false;
        };
        return match (addr, ip) {
            (IpAddr::V4(base), IpAddr::V4(ip)) if prefix <= 32 => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                u32::from(base) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(base), IpAddr::V6(ip)) if prefix <= 128 => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                u128::from(base) & mask == u128::from(ip) & mask
            }
            _ => false,
        };
    };
    parsed == ip
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn v6(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn empty_allowlist_admits_everyone() {
        assert!(allowed(&[], v4("203.0.113.9")));
        assert!(allowed(&[], v6("2001:db8::1")));
    }

    #[test]
    fn exact_addresses_and_cidr_blocks() {
        let allow = [
            "192.0.2.7".to_owned(),
            "10.0.0.0/8".to_owned(),
            "2001:db8::/32".to_owned(),
        ];
        assert!(allowed(&allow, v4("192.0.2.7")));
        assert!(!allowed(&allow, v4("192.0.2.8")));
        assert!(allowed(&allow, v4("10.1.2.3")));
        assert!(!allowed(&allow, v4("11.0.0.1")));
        assert!(allowed(&allow, v6("2001:db8::dead")));
        assert!(!allowed(&allow, v6("2001:db9::1")));
    }

    #[test]
    fn prefix_boundaries() {
        assert!(cidr_contains("0.0.0.0/0", v4("255.255.255.255")));
        assert!(cidr_contains("::/0", v6("2001:db8::1")));
        assert!(cidr_contains("198.51.100.3/32", v4("198.51.100.3")));
        assert!(!cidr_contains("198.51.100.3/32", v4("198.51.100.4")));
        assert!(cidr_contains("2001:db8::1/128", v6("2001:db8::1")));
        // 同一网段放行，下一个网段不放行；1 位、31 位这类容易移位出错的也要对。
        assert!(cidr_contains("192.0.2.1/24", v4("192.0.2.200")));
        assert!(!cidr_contains("192.0.2.1/24", v4("192.0.3.1")));
        assert!(cidr_contains("128.0.0.0/1", v4("255.0.0.1")));
        assert!(!cidr_contains("128.0.0.0/1", v4("127.255.255.255")));
        assert!(cidr_contains("192.0.2.0/31", v4("192.0.2.1")));
    }

    #[test]
    fn families_must_match_and_bad_entries_never_admit() {
        // IPv4 条目不匹配 IPv6 来源，反过来也一样；IPv4-mapped 的 IPv6 地址不算 IPv4（宁可拒绝）。
        assert!(!cidr_contains("192.0.2.1", v6("::ffff:192.0.2.1")));
        assert!(!cidr_contains("0.0.0.0/0", v6("::ffff:192.0.2.1")));
        assert!(!cidr_contains("2001:db8::/32", v4("192.0.2.1")));
        // 非法条目一律不匹配：前缀越界、空串、乱写。
        let bad = [
            "192.0.2.0/33",
            "2001:db8::/129",
            "192.0.2.0/",
            "/24",
            "192.0.2.0/-1",
            "",
            "not an ip",
        ];
        for entry in bad {
            assert!(!cidr_contains(entry, v4("192.0.2.1")), "{entry:?}");
            assert!(!cidr_contains(entry, v6("2001:db8::1")), "{entry:?}");
        }
        // 两头的空白不算错。
        assert!(cidr_contains("  192.0.2.0/24 ", v4("192.0.2.9")));
    }

    #[test]
    fn debug_output_never_shows_the_relay_password() {
        let opts = ListenOptions {
            bind: "127.0.0.1:47777".parse().unwrap(),
            allow: Vec::new(),
            relay: Some("relay.example:47780:hunter2".to_owned()),
            ident: "AB12CD".to_owned(),
        };
        let shown = format!("{opts:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    #[test]
    fn serve_rejects_busy_port_and_handle_accepted_enforces_allowlist() {
        use std::io::Read;
        use std::net::TcpStream;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;

        use ratdesk_core::client::Dialer;
        use ratdesk_core::clock::SystemClock;
        use ratdesk_core::desktop::DesktopRegistry;
        use ratdesk_core::fs::{Fs, Meta, ReadSeek, WriteSeek};
        use ratdesk_core::lockout::Lockout;
        use ratdesk_core::platform::{ExecOutput, PResult, Platform, PlatformError, System};
        use ratdesk_core::server::ServerConfig;
        use ratdesk_core::tokens::Tokens;
        use ratdesk_proto::{auth, wire};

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

        // 1. 已被占用的端口必须响亮报错。
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_addr = busy.local_addr().unwrap();
        let err = serve(
            Arc::clone(&ctx),
            ListenOptions {
                bind: busy_addr,
                allow: Vec::new(),
                relay: None,
                ident: "AB12CD".into(),
            },
            Arc::clone(&tls),
        )
        .unwrap_err();
        assert!(err.to_string().contains("无法监听"), "{err}");

        // 2. 白名单外的 IP 直接拒绝（不建线程、立即关连接）。
        let mut denied_cli = TcpStream::connect(busy_addr).unwrap();
        denied_cli
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (denied_srv, _) = busy.accept().unwrap();
        assert!(
            handle_accepted(
                denied_srv,
                &["10.0.0.0/8".to_owned()],
                Arc::clone(&ctx),
                Arc::clone(&tls),
            )
            .is_none()
        );
        let mut buf = [0u8; 8];
        assert_eq!(denied_cli.read(&mut buf).unwrap(), 0);

        // 3. 白名单内 IP：TLS 握手成功并进入 handle_connection。
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let temp_dir = std::env::temp_dir().join(format!(
            "ratdesk-listen-allow-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let known_hosts = temp_dir.join("known_hosts.json");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let accept_ctx = Arc::clone(&ctx);
        let accept_tls_cfg = Arc::clone(&tls);
        let accept_thread = thread::spawn(move || {
            let (srv_tcp, _) = busy.accept().unwrap();
            let handle = handle_accepted(
                srv_tcp,
                &["127.0.0.0/8".to_owned()],
                accept_ctx,
                accept_tls_cfg,
            )
            .expect("回环地址在白名单内应被放行");
            handle.join().unwrap();
            let _ = done_tx.send(());
        });

        let dialer = crate::dial::DirectDialer {
            host: "127.0.0.1".into(),
            port: busy_addr.port(),
            known_hosts,
            trust_new: true,
            fingerprint: Arc::default(),
        };
        let mut conn = dialer.dial().unwrap();
        conn.set_timeout(Some(Duration::from_secs(5))).unwrap();
        wire::write_json(
            &mut *conn,
            &serde_json::json!({"op": "auth1", "nc": "00", "ver": 1}),
        )
        .unwrap();
        conn.flush().unwrap();
        let reply = wire::read_json(&mut *conn).unwrap();
        assert_eq!(reply.get("ok").and_then(|v| v.as_bool()), Some(false));
        drop(conn);

        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("服务端连接线程应在客户端断开后退出");
        accept_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
