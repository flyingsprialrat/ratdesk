//! 控制端 TOFU：`~/.ratdesk/known_hosts.json`（spec §1.1、§8；py:1369–1398）。
//! 文件格式是持久化契约：`{label: 小写 sha256 hex}`，与 Python 共用。
//!
//! Note: 为什么握手回调只调用只读的 [`verify`]、签名验证完成后再调用 [`record`] 原子落盘，见
//! .agents/notes/implemented/bug-fix/2026-12-09-rust-tofu-persists-only-after-handshake.md

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static KNOWN_HOSTS_LOCK: Mutex<()> = Mutex::new(());
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 校验结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 首次见到（由 [`verify`] 返回时**尚未**写入磁盘；由 [`check`] 返回时已写入）。
    FirstSeen,
    /// 与记录一致。
    Match,
    /// 与记录不一致（可能中间人，也可能对端重装）：由调用方决定是否继续。
    Mismatch { recorded: String },
}

/// 只读校验 `label` 对应的指纹，**绝不写入磁盘**。
///
/// 供 TLS 握手期 `ServerCertVerifier::verify_server_cert` 调用：此时尚未验证对端的
/// `CertificateVerify` 签名，不能提前把未验真的指纹写进 `known_hosts.json`。
pub fn verify(
    known_hosts: &Path,
    label: &str,
    fingerprint: &str,
    trust_new: bool,
) -> io::Result<Verdict> {
    let _guard = lock_known_hosts();
    let known = read(known_hosts)?;
    judge(&known, label, fingerprint, trust_new)
}

/// 在 TLS 握手（含签名验证）全部成功后持久化 `label -> fingerprint`（原子替换写入）。
///
/// 若并发连接已经为同一 `label` 写入了不同的指纹，拒绝覆盖并返回 `PermissionDenied`。
pub fn record(known_hosts: &Path, label: &str, fingerprint: &str) -> io::Result<()> {
    let _guard = lock_known_hosts();
    let mut known = read(known_hosts)?;
    if let Some(recorded) = known.get(label) {
        if recorded == fingerprint {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("证书指纹与记录不一致（记录 {recorded}，当前 {fingerprint}）"),
        ));
    }
    known.insert(label.to_owned(), fingerprint.to_owned());
    write_atomic(known_hosts, &known)
}

/// 一步完成校验并按需记录指纹（仅适合已完成签名校验的调用方或离线工具）。
pub fn check(
    known_hosts: &Path,
    label: &str,
    fingerprint: &str,
    trust_new: bool,
) -> io::Result<Verdict> {
    let _guard = lock_known_hosts();
    let mut known = read(known_hosts)?;
    let verdict = judge(&known, label, fingerprint, trust_new)?;
    if verdict == Verdict::FirstSeen {
        known.insert(label.to_owned(), fingerprint.to_owned());
        write_atomic(known_hosts, &known)?;
    }
    Ok(verdict)
}

fn judge(
    known: &BTreeMap<String, String>,
    label: &str,
    fingerprint: &str,
    trust_new: bool,
) -> io::Result<Verdict> {
    if let Some(recorded) = known.get(label) {
        if recorded == fingerprint {
            return Ok(Verdict::Match);
        }
        return Ok(Verdict::Mismatch {
            recorded: recorded.clone(),
        });
    }
    if !trust_new {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("首次连接 {label}，需要信任其证书指纹"),
        ));
    }
    Ok(Verdict::FirstSeen)
}

fn lock_known_hosts() -> std::sync::MutexGuard<'static, ()> {
    KNOWN_HOSTS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read(path: &Path) -> io::Result<BTreeMap<String, String>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&text).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("known_hosts 解析失败: {e}"),
        )
    })
}

/// 同目录临时文件 + 原子替换写入，避免并发写入或中途断电把 `known_hosts.json` 写残。
fn write_atomic(path: &Path, known: &BTreeMap<String, String>) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(known)
        .map_err(|e| io::Error::other(format!("known_hosts 序列化失败: {e}")))?;
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp_path = std::path::PathBuf::from(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    Ok(())
}
