//! RatDesk 单二进制入口：`serve` / `relay` 已接 WP3；`connect` 属 WP7。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use ratdesk_core::clock::SystemClock;
use ratdesk_core::desktop::DesktopRegistry;
use ratdesk_core::fs::Fs;
use ratdesk_core::lockout::Lockout;
use ratdesk_core::platform::Platform;
use ratdesk_core::server::{ServerConfig, ServerCtx};
use ratdesk_core::tokens::Tokens;
use ratdesk_net::{cert, listen, relay, tls};
use ratdesk_platform::cli::CliSystem;
use ratdesk_platform::realfs::RealFs;
use ratdesk_proto::DEFAULT_PORT;
use ratdesk_proto::auth;

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("relay") => relay_cmd(&args[1..]),
        Some("connect") => Err("connect（控制端）属 WP7，尚未实现".into()),
        Some("-h") | Some("--help") | None => {
            print_help();
            Ok(())
        }
        Some(other) => Err(format!("未知子命令: {other}（用 --help 查看用法）")),
    }
}

fn help_text() -> String {
    format!(
        "ratdesk {}\n\n\
         用法:\n  \
         ratdesk serve --password <密码> [--port {DEFAULT_PORT}] [--root DIR] [--allow CIDR] [--no-exec] [--read-only] [--relay HOST[:PORT[:PASSWORD]]]\n  \
         ratdesk relay --password <密码> [--port 47780] [--insecure-relay]\n\n\
         connect / GUI 尚未实现。",
        env!("CARGO_PKG_VERSION")
    )
}

fn print_help() {
    println!("{}", help_text());
}

#[derive(Debug, PartialEq, Eq)]
struct ServeParsed {
    password: String,
    bind: std::net::SocketAddr,
    root: Option<PathBuf>,
    allow: Vec<String>,
    relay_addr: Option<String>,
    no_exec: bool,
    read_only: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ServeAction {
    Help,
    Run(ServeParsed),
}

fn parse_serve_args(
    args: &[String],
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<ServeAction, String> {
    let mut password = None;
    let mut password_file = None;
    let mut port = DEFAULT_PORT;
    let mut bind_host = "0.0.0.0".to_owned();
    let mut root = None;
    let mut allow = Vec::new();
    let mut relay_addr = None;
    let mut no_exec = false;
    let mut read_only = false;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--password" => password = Some(next_arg(args, &mut index, "--password")?),
            "--password-file" => {
                password_file = Some(next_arg(args, &mut index, "--password-file")?)
            }
            "--port" => port = parse_num(&next_arg(args, &mut index, "--port")?, "--port")?,
            "--listen" => bind_host = next_arg(args, &mut index, "--listen")?,
            "--root" => root = Some(PathBuf::from(next_arg(args, &mut index, "--root")?)),
            "--allow" => {
                allow = next_arg(args, &mut index, "--allow")?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "--relay" => relay_addr = Some(next_arg(args, &mut index, "--relay")?),
            "--no-exec" => no_exec = true,
            "--read-only" => read_only = true,
            "-h" | "--help" => return Ok(ServeAction::Help),
            other => return Err(format!("未知参数: {other}")),
        }
        index += 1;
    }

    if let Some(path) = password_file {
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("读取密码文件 {path} 失败: {e}"))?;
        password = text.lines().next().map(|line| line.trim().to_owned());
    }
    let password = password
        .or_else(|| env_var("RATDESK_PASSWORD"))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "serve 需要 --password（或 RATDESK_PASSWORD）".to_owned())?;
    let bind = format!("{bind_host}:{port}")
        .parse()
        .map_err(|e| format!("监听地址 {bind_host}:{port} 非法: {e}"))?;

    Ok(ServeAction::Run(ServeParsed {
        password,
        bind,
        root,
        allow,
        relay_addr,
        no_exec,
        read_only,
    }))
}

fn serve(args: &[String]) -> Result<(), String> {
    let parsed = match parse_serve_args(args, |k| std::env::var(k).ok())? {
        ServeAction::Help => {
            print_help();
            return Ok(());
        }
        ServeAction::Run(parsed) => parsed,
    };

    let data_dir = data_dir()?;
    serve_with_data_dir(parsed, &data_dir)
}

fn serve_with_data_dir(parsed: ServeParsed, data_dir: &std::path::Path) -> Result<(), String> {
    let cert = cert::load_or_create(data_dir)
        .map_err(|e| format!("加载证书 {} 失败: {e}", data_dir.display()))?;
    let server_tls = tls::server_config(&cert).map_err(|e| format!("TLS 配置失败: {e}"))?;
    let ident = auth::ident_from_fp(&cert.fingerprint);

    let platform = Arc::new(Platform {
        name: "cli",
        capturer: None,
        injector: None,
        clipboard: None,
        system: Box::new(CliSystem),
    });
    let fs: Arc<dyn Fs> = Arc::new(RealFs);
    let process_cwd = std::env::current_dir().map_err(|e| format!("读取当前目录失败: {e}"))?;
    let ctx = Arc::new(ServerCtx {
        config: ServerConfig {
            password: parsed.password,
            root: parsed.root,
            no_exec: parsed.no_exec,
            read_only: parsed.read_only,
            app_version: format!("rust-{}", env!("CARGO_PKG_VERSION")),
        },
        fs,
        platform,
        clock: Arc::new(SystemClock::default()),
        tokens: Tokens::default(),
        lockout: Lockout::default(),
        desktop: DesktopRegistry::default(),
        process_cwd,
    });

    println!(
        "RatDesk 服务端 v{}  端口: {}",
        env!("CARGO_PKG_VERSION"),
        parsed.bind.port()
    );
    println!("本机ID(中继用): {ident}");
    if parsed.relay_addr.is_some() {
        println!("已启用中继注册");
    }
    listen::serve(
        ctx,
        listen::ListenOptions {
            bind: parsed.bind,
            allow: parsed.allow,
            relay: parsed.relay_addr,
            ident,
        },
        server_tls,
    )
    .map_err(|e| format!("监听失败: {e}"))
}

#[derive(Debug, PartialEq, Eq)]
struct RelayParsed {
    bind: std::net::SocketAddr,
    password: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum RelayAction {
    Help,
    Run(RelayParsed),
}

fn parse_relay_args(
    args: &[String],
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<RelayAction, String> {
    let mut port = ratdesk_proto::DEFAULT_RELAY_PORT;
    let mut bind = "0.0.0.0".to_owned();
    let mut password = None;
    let mut insecure = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--port" => port = parse_num(&next_arg(args, &mut index, "--port")?, "--port")?,
            "--listen" => bind = next_arg(args, &mut index, "--listen")?,
            "--password" => password = Some(next_arg(args, &mut index, "--password")?),
            "--insecure-relay" => insecure = true,
            "-h" | "--help" => return Ok(RelayAction::Help),
            other => return Err(format!("未知参数: {other}")),
        }
        index += 1;
    }
    if password.is_none() {
        password = env_var("RATDESK_RELAY_PASSWORD");
    }
    if password.as_deref().unwrap_or("").is_empty() {
        if !insecure {
            return Err(
                "中继是公网入口，必须设 --password；仅隔离内网测试可用 --insecure-relay".into(),
            );
        }
        password = None;
    }
    let bind: std::net::SocketAddr = format!("{bind}:{port}")
        .parse()
        .map_err(|e| format!("监听地址非法: {e}"))?;
    Ok(RelayAction::Run(RelayParsed { bind, password }))
}

fn relay_cmd(args: &[String]) -> Result<(), String> {
    let parsed = match parse_relay_args(args, |k| std::env::var(k).ok())? {
        RelayAction::Help => {
            print_help();
            return Ok(());
        }
        RelayAction::Run(parsed) => parsed,
    };
    println!(
        "RatDesk 中继服务器 v{}  端口: {}",
        env!("CARGO_PKG_VERSION"),
        parsed.bind.port()
    );
    println!(
        "中继密码认证: {}",
        if parsed.password.is_some() {
            "已启用"
        } else {
            "未启用"
        }
    );
    relay::relay_server(parsed.bind, parsed.password).map_err(|e| format!("中继监听失败: {e}"))
}

fn next_arg(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} 缺少值"))
}

fn parse_num<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} 的值非法: {value}"))
}

fn data_dir() -> Result<PathBuf, String> {
    data_dir_from(|k| std::env::var_os(k))
}

fn data_dir_from(env_os: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    let home = env_os("USERPROFILE")
        .or_else(|| env_os("HOME"))
        .ok_or_else(|| "找不到 USERPROFILE/HOME，无法定位 ~/.ratdesk".to_owned())?;
    Ok(PathBuf::from(home).join(".ratdesk"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn run_dispatches_help_connect_and_unknown_subcommands() {
        assert!(help_text().contains("ratdesk serve"));
        assert!(run(vec![]).is_ok());
        assert!(run(sv(&["-h"])).is_ok());
        assert!(run(sv(&["--help"])).is_ok());
        assert!(run(sv(&["serve", "--help"])).is_ok());
        assert!(run(sv(&["relay", "-h"])).is_ok());

        let err = run(sv(&["connect"])).unwrap_err();
        assert!(err.contains("WP7"), "{err}");
        let err = run(sv(&["bogus"])).unwrap_err();
        assert!(err.contains("未知子命令"), "{err}");
    }

    #[test]
    fn parse_serve_args_handles_all_flags_env_and_password_file() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ratdesk-main-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pw_file = dir.join("pw.txt");
        std::fs::write(&pw_file, "  file-secret  \nsecond-line\n").unwrap();

        let action = parse_serve_args(
            &sv(&[
                "--password-file",
                pw_file.to_str().unwrap(),
                "--port",
                "48888",
                "--listen",
                "127.0.0.1",
                "--root",
                "/srv/share",
                "--allow",
                "127.0.0.1, 10.0.0.0/8 , ",
                "--relay",
                "relay.example:47780:rpw",
                "--no-exec",
                "--read-only",
            ]),
            |_| None,
        )
        .unwrap();
        let ServeAction::Run(parsed) = action else {
            panic!("应解析为 ServeAction::Run");
        };
        assert_eq!(parsed.password, "file-secret");
        assert_eq!(parsed.bind, "127.0.0.1:48888".parse().unwrap());
        assert_eq!(parsed.root, Some(PathBuf::from("/srv/share")));
        assert_eq!(parsed.allow, vec!["127.0.0.1", "10.0.0.0/8"]);
        assert_eq!(
            parsed.relay_addr.as_deref(),
            Some("relay.example:47780:rpw")
        );
        assert!(parsed.no_exec);
        assert!(parsed.read_only);

        // 环境变量回退与显式 --password 优先。
        let env_action = parse_serve_args(&sv(&[]), |k| {
            (k == "RATDESK_PASSWORD").then(|| "env-pw".to_owned())
        })
        .unwrap();
        assert_eq!(
            env_action,
            ServeAction::Run(ServeParsed {
                password: "env-pw".into(),
                bind: format!("0.0.0.0:{DEFAULT_PORT}").parse().unwrap(),
                root: None,
                allow: Vec::new(),
                relay_addr: None,
                no_exec: false,
                read_only: false,
            })
        );

        let cli_action = parse_serve_args(&sv(&["--password", "cli-pw"]), |_| None).unwrap();
        let ServeAction::Run(cli_parsed) = cli_action else {
            panic!("应解析为 Run");
        };
        assert_eq!(cli_parsed.password, "cli-pw");

        // 帮助与错误分支。
        assert_eq!(
            parse_serve_args(&sv(&["--help"]), |_| None).unwrap(),
            ServeAction::Help
        );
        assert!(parse_serve_args(&sv(&[]), |_| None).is_err());
        assert!(parse_serve_args(&sv(&["--password", ""]), |_| None).is_err());
        assert!(parse_serve_args(&sv(&["--port"]), |_| None).is_err());
        assert!(parse_serve_args(&sv(&["--port", "abc", "--password", "x"]), |_| None).is_err());
        assert!(
            parse_serve_args(&sv(&["--listen", "not-an-ip", "--password", "x"]), |_| None).is_err()
        );
        assert!(parse_serve_args(&sv(&["--unknown"]), |_| None).is_err());
        assert!(
            parse_serve_args(
                &sv(&["--password-file", "/nonexistent/ratdesk/pw.txt"]),
                |_| None
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_relay_args_enforces_password_or_insecure_flag() {
        // 无密码且未显式允许 -> 拒绝。
        let err = parse_relay_args(&sv(&[]), |_| None).unwrap_err();
        assert!(err.contains("--insecure-relay"), "{err}");

        // --insecure-relay 放行并把 password 置为 None。
        let insecure = parse_relay_args(
            &sv(&[
                "--listen",
                "127.0.0.1",
                "--port",
                "49999",
                "--insecure-relay",
            ]),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            insecure,
            RelayAction::Run(RelayParsed {
                bind: "127.0.0.1:49999".parse().unwrap(),
                password: None,
            })
        );

        // 环境变量与显式 --password。
        let env_pw = parse_relay_args(&sv(&[]), |k| {
            (k == "RATDESK_RELAY_PASSWORD").then(|| "env-rpw".to_owned())
        })
        .unwrap();
        assert_eq!(
            env_pw,
            RelayAction::Run(RelayParsed {
                bind: format!("0.0.0.0:{}", ratdesk_proto::DEFAULT_RELAY_PORT)
                    .parse()
                    .unwrap(),
                password: Some("env-rpw".into()),
            })
        );
        let cli_pw = parse_relay_args(&sv(&["--password", "cli-rpw"]), |_| None).unwrap();
        let RelayAction::Run(parsed) = cli_pw else {
            panic!("应解析为 Run");
        };
        assert_eq!(parsed.password.as_deref(), Some("cli-rpw"));

        // 帮助与错误分支。
        assert_eq!(
            parse_relay_args(&sv(&["-h"]), |_| None).unwrap(),
            RelayAction::Help
        );
        assert!(parse_relay_args(&sv(&["--unknown"]), |_| None).is_err());
        assert!(parse_relay_args(&sv(&["--port", "bad"]), |_| None).is_err());
        assert!(
            parse_relay_args(&sv(&["--listen", "bad-ip", "--password", "x"]), |_| None).is_err()
        );
    }

    #[test]
    fn data_dir_from_prefers_userprofile_then_home_and_errors_when_both_missing() {
        let win = data_dir_from(|k| match k {
            "USERPROFILE" => Some(OsString::from("/u")),
            "HOME" => Some(OsString::from("/h")),
            _ => None,
        })
        .unwrap();
        assert_eq!(win, PathBuf::from("/u").join(".ratdesk"));

        let unix = data_dir_from(|k| (k == "HOME").then(|| OsString::from("/h"))).unwrap();
        assert_eq!(unix, PathBuf::from("/h").join(".ratdesk"));

        assert!(data_dir_from(|_| None).is_err());
        assert!(data_dir().is_ok());
    }

    #[test]
    fn relay_cmd_surfaces_busy_port_error() {
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = busy.local_addr().unwrap().port().to_string();
        let err = run(sv(&[
            "relay",
            "--listen",
            "127.0.0.1",
            "--port",
            &port,
            "--password",
            "test-pw",
        ]))
        .unwrap_err();
        assert!(err.contains("中继监听失败"), "{err}");
    }

    #[test]
    fn serve_with_data_dir_generates_cert_and_surfaces_busy_port_error() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ratdesk-main-serve-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = busy.local_addr().unwrap();

        let err = serve_with_data_dir(
            ServeParsed {
                password: "pw".into(),
                bind,
                root: None,
                allow: vec!["127.0.0.1".into()],
                relay_addr: None,
                no_exec: true,
                read_only: true,
            },
            &dir,
        )
        .unwrap_err();
        assert!(err.contains("监听失败"), "{err}");
        assert!(dir.join("server_cert.pem").exists());
        assert!(dir.join("server_key.pem").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
