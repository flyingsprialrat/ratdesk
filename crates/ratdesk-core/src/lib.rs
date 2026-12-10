//! 会话状态机、操作分派、令牌表、续传 sidecar、路径守卫、桌面管线逻辑、控制端逻辑。
//!
//! 不碰真实世界：网络只见泛型 `Read + Write` 流（TLS 由 `ratdesk-net` 提供），
//! 文件系统走 [`fs::Fs`]，系统能力走 [`platform`] 里的 trait（实现在 `ratdesk-platform`），
//! 时间走 [`clock::Clock`]。测试注入假实现。
//!
//! **状态：** WP2 被控端核心（认证、会话、路径守卫、令牌、锁定、续传、操作分派、落盘屏障与数据连接）
//! 及 WP4 `quality` / `DesktopRegistry` 已实现；`client`（WP7）与 `desktop::{diff,stream,input}`（WP4）仍为桩。
#![forbid(unsafe_code)]

pub mod client;
pub mod clock;
pub mod data;
pub mod desktop;
pub mod fs;
pub mod lockout;
pub mod ops;
pub mod platform;
pub mod resume;
pub mod server;
pub mod session;
pub mod settle;
pub mod tokens;
