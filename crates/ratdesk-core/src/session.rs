//! 会话工作目录与 `--root` 路径守卫（spec §4.4 文首、§5；py:483–515）。

use std::io;
use std::path::{Component, Path, PathBuf};

use crate::fs::Fs;

/// 一条控制连接的会话状态。
#[derive(Debug, Clone)]
pub struct Session {
    pub root: Option<PathBuf>,
    pub cwd: PathBuf,
}

impl Session {
    /// 有 root 时 cwd 从 root 开始，否则从进程当前目录开始。
    pub fn new(root: Option<PathBuf>, process_cwd: PathBuf) -> Self {
        let root = root.map(|r| {
            let joined = if r.is_absolute() {
                r
            } else {
                process_cwd.join(r)
            };
            display_path(dots_resolved(joined))
        });
        let cwd = root.clone().unwrap_or(process_cwd);
        Self { root, cwd }
    }

    // Note: 词法规范化在前、链接（含悬空链接）跟到底的解析顺序，见
    // .agents/notes/implemented/bug-fix/2026-12-04-rust-controlled-end-fs-semantics.md
    /// 相对路径按 cwd 解析并规范化；设了 root 时，解析结果（跟随符号链接后）必须在 root 内，
    /// 否则返回 `PermissionDenied`（错误文案参照 Python）。Windows 上比较时不区分大小写。
    pub fn resolve(&self, fs: &dyn Fs, p: &str) -> io::Result<PathBuf> {
        let candidate = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            self.cwd.join(p)
        };
        // 先做词法规范化（消解 `.` 和 `..`），再按需解析链接，
        // 与参考实现的 normpath(abspath(p)) 加 realpath 一致。
        let candidate = lexical_absolute(candidate)?;
        match &self.root {
            Some(root) => check_root(fs, root, candidate),
            None => Ok(candidate),
        }
    }
}

/// 词法上的绝对路径：消解 `.` 和 `..`，不碰文件系统。
/// 对应参考实现的 `os.path.normpath(os.path.abspath(p))`，`cd ..` 之后回给控制端的 `cwd`
/// 不能带着 `..`。
fn lexical_absolute(path: PathBuf) -> io::Result<PathBuf> {
    std::path::absolute(path)
        .map(dots_resolved)
        .map(display_path)
}

/// 按路径组件消解 `..`：前一段是普通目录名就回退一级，紧跟在根目录后面的 `..` 直接去掉
/// （同 `os.path.normpath`）。`std::path::absolute` 只在 Windows 上做这件事，POSIX 上会保留 `..`。
fn dots_resolved(path: PathBuf) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    resolved.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    resolved.pop();
                }
            }
            component => resolved.push(component.as_os_str()),
        }
    }
    resolved
}

/// 去掉 Windows 的 `\\?\` 前缀。`std::path::absolute` 和 `canonicalize` 都会加这个前缀，
/// 回给控制端的 `cwd` / `base` 应当和参考实现一样是普通路径。长路径不受影响：
/// std 在调用系统接口时会按需把前缀加回去。
fn display_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.as_os_str().to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// 把批量传输的相对路径安全地拼到 `base` 下（规则见 `ratdesk_proto::batch::validate_rel`），
/// 设了 root 时再做一次越界检查。用于接收来自控制端的不可信路径（`batch_put`、`mkdirs`）。
pub fn safe_join(fs: &dyn Fs, base: &Path, rel: &str, root: Option<&Path>) -> io::Result<PathBuf> {
    let parts = ratdesk_proto::batch::validate_rel(rel).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("非法相对路径: {rel:?}"),
        )
    })?;
    let mut path = base.to_path_buf();
    for part in parts {
        path.push(part);
    }
    match root {
        Some(root) => check_root(fs, root, path),
        None => Ok(path),
    }
}

/// 把服务端自己列出的目录清单相对路径（以 `/` 分隔）拼回 `base` 下，供 `batch_get` 读取。
///
/// 与 [`safe_join`] 的区别是保留类 Unix 合法文件名里的 `:` 与 `\`（不调用接收方向的 `validate_rel`），
/// 仍拒绝空段、`.`、`..` 以及任何带前缀或根目录的组件；设了 `root` 时仍做越界检查。
/// Note: 为什么发送方向不走 `validate_rel`，见 .agents/notes/implemented/bug-fix/2026-12-04-rust-wire-codecs-validate-on-receive-only.md
pub fn join_server_rel(
    fs: &dyn Fs,
    base: &Path,
    rel: &str,
    root: Option<&Path>,
) -> io::Result<PathBuf> {
    if rel.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("非法相对路径: {rel:?}"),
        ));
    }
    let mut path = base.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("非法相对路径: {rel:?}"),
            ));
        }
        let mut components = Path::new(part).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) => path.push(name),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("非法相对路径: {rel:?}"),
                ));
            }
        }
    }
    match root {
        Some(root) => check_root(fs, root, path),
        None => Ok(path),
    }
}

pub(crate) fn check_root(fs: &dyn Fs, root: &Path, candidate: PathBuf) -> io::Result<PathBuf> {
    // root 本身可能还不存在（全新部署时 `--root` 指向还没建的目录）：和候选项用同一种方式解析，
    // 否则一边带 Windows 的 `\\?\` 前缀、一边不带，前缀比较永远对不上，所有路径都会被误判越界。
    let canonical_root = canonicalize_lenient(fs, root)?;
    let canonical_candidate = canonicalize_lenient(fs, &candidate)?;
    if !is_within(&canonical_root, &canonical_candidate) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("路径超出被控端 --root 限制: {}", candidate.display()),
        ));
    }
    Ok(display_path(canonical_candidate))
}

/// 解析出 `path` 的真实位置。`canonicalize` 对不存在的路径和悬空链接会失败：这时先把父目录
/// 解析出来、拼上最后一段；最后一段如果是悬空链接，再顺着链接目标解析。
/// 参考实现的 `os.path.realpath` 就是这么做的——少了这一步，root 里的悬空链接能把写入引到 root 外。
fn canonicalize_lenient(fs: &dyn Fs, path: &Path) -> io::Result<PathBuf> {
    resolve_lenient(fs, path, 0)
}

/// 跟随链接的最大层数，防止悬空链接互相指向时无限递归。
const MAX_LINK_DEPTH: usize = 32;
/// 单条路径允许的最大组件数（含盘符、根目录）。控制消息可以带上百万个 `a/`，
/// 按组件逐级 `canonicalize` 会把连接线程占死；超过就直接拒绝。
/// Note: 为什么必须是显式栈、而且组件上限不能代替显式栈，见
/// .agents/notes/implemented/bug-fix/2026-12-04-rust-connection-threads-never-die.md
const MAX_PATH_COMPONENTS: usize = 1024;

fn resolve_lenient(fs: &dyn Fs, path: &Path, depth: usize) -> io::Result<PathBuf> {
    if path.components().count() > MAX_PATH_COMPONENTS {
        return Err(io::Error::other("路径组件过多"));
    }
    if let Ok(canonical) = fs.canonicalize(path) {
        return Ok(canonical);
    }

    // 从叶子往已存在的祖先收集尚未解析的各级路径，再从祖先往叶子套用原来的
    // 「拼上最后一段、是链接就跟过去」规则。父路径放在堆上的 Vec 里，不放在调用栈上：
    // 缺失的级数由控制端决定，递归会把整个进程打掉。链接跟随仍受 [`MAX_LINK_DEPTH`] 限制。
    let mut pending = Vec::new();
    let mut cursor = path.to_path_buf();
    let mut resolved = loop {
        let Some(parent) = cursor.parent().map(Path::to_path_buf) else {
            return fs.canonicalize(&cursor);
        };
        if parent == cursor {
            return fs.canonicalize(&cursor);
        }
        pending.push(cursor);
        if pending.len() > MAX_PATH_COMPONENTS {
            return Err(io::Error::other("路径组件过多"));
        }
        cursor = parent;
        if let Ok(canonical) = fs.canonicalize(&cursor) {
            break canonical;
        }
    };

    while let Some(path) = pending.pop() {
        let Some(name) = path.file_name() else {
            continue;
        };
        let candidate = resolved.join(name);
        let Ok(target) = fs.read_link(&candidate) else {
            // 最后一段只是还不存在：用父目录的真实位置拼出来就够了。
            resolved = candidate;
            continue;
        };
        if depth >= MAX_LINK_DEPTH {
            return Err(io::Error::other("符号链接层数过多"));
        }
        let target = if target.is_absolute() {
            target
        } else {
            resolved.join(target)
        };
        // 目标存在时优先交由文件系统解析（保留中间链接的真实语义）；不存在时再做词法消解，
        // 否则 `nonexistent/../../outside` 里的 `..` 会因 `file_name()` 为 None 被静默丢弃。
        if let Ok(canonical) = fs.canonicalize(&target) {
            resolved = canonical;
            continue;
        }
        let target = dots_resolved(target);
        resolved = resolve_lenient(fs, &target, depth + 1)?;
    }
    Ok(resolved)
}

fn is_within(root: &Path, candidate: &Path) -> bool {
    #[cfg(windows)]
    {
        let root = root.to_string_lossy().to_lowercase();
        let candidate = candidate.to_string_lossy().to_lowercase();
        if candidate == root {
            return true;
        }
        // 盘符根目录（如 `\\?\c:\`）已经自带尾随分隔符，不能再拼一个 `\` 变成 `\\?\c:\\`。
        if root.ends_with(std::path::MAIN_SEPARATOR) {
            candidate.starts_with(&root)
        } else {
            let prefix = format!("{root}{}", std::path::MAIN_SEPARATOR);
            candidate.starts_with(&prefix)
        }
    }
    #[cfg(not(windows))]
    {
        candidate == root || candidate.starts_with(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fs, Meta, ReadSeek, WriteSeek};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// 只有根目录「存在」的文件系统：用来把解析停在 root，而不去碰真实磁盘。
    struct RootOnlyFs {
        root: PathBuf,
    }

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "路径解析测试不会读写文件")
    }

    impl Fs for RootOnlyFs {
        fn metadata(&self, _p: &Path) -> io::Result<Meta> {
            Err(unsupported())
        }
        fn symlink_metadata(&self, _p: &Path) -> io::Result<Meta> {
            Err(unsupported())
        }
        fn read_dir(&self, _p: &Path) -> io::Result<Vec<(String, Meta)>> {
            Err(unsupported())
        }
        fn create_dir_all(&self, _p: &Path) -> io::Result<()> {
            Err(unsupported())
        }
        fn remove_all(&self, _p: &Path) -> io::Result<()> {
            Err(unsupported())
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            if p == self.root {
                Ok(self.root.clone())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "不存在"))
            }
        }
        fn read_link(&self, _p: &Path) -> io::Result<PathBuf> {
            Err(io::Error::new(io::ErrorKind::NotFound, "不是链接"))
        }
        fn open_read(&self, _p: &Path) -> io::Result<Box<dyn ReadSeek>> {
            Err(unsupported())
        }
        fn open_rw(&self, _p: &Path) -> io::Result<Box<dyn WriteSeek>> {
            Err(unsupported())
        }
        fn create_truncate(&self, _p: &Path) -> io::Result<Box<dyn WriteSeek>> {
            Err(unsupported())
        }
        fn read_to_string(&self, _p: &Path) -> io::Result<String> {
            Err(unsupported())
        }
        fn write_string(&self, _p: &Path, _s: &str) -> io::Result<()> {
            Err(unsupported())
        }
    }

    fn jail_root() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\jail")
        } else {
            PathBuf::from("/jail")
        }
    }

    fn nested(root: &Path, depth: usize) -> PathBuf {
        let mut path = root.to_path_buf();
        for _ in 0..depth {
            path.push("a");
        }
        path
    }

    #[test]
    fn dots_are_resolved_on_every_platform() {
        // 用 `/` 分隔：Windows 上同样按组件切开，两种平台的期望值写法一致。
        assert_eq!(
            dots_resolved(PathBuf::from("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(dots_resolved(PathBuf::from("/../a")), PathBuf::from("/a"));
        assert_eq!(
            dots_resolved(PathBuf::from("/a/b/../..")),
            PathBuf::from("/")
        );
        assert_eq!(dots_resolved(PathBuf::from("/a/..")), PathBuf::from("/"));
        assert_eq!(dots_resolved(PathBuf::from("/")), PathBuf::from("/"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_is_within_handles_drive_roots_and_case() {
        assert!(is_within(Path::new(r"\\?\C:\"), Path::new(r"\\?\C:\")));
        assert!(is_within(
            Path::new(r"\\?\C:\"),
            Path::new(r"\\?\c:\Windows")
        ));
        assert!(!is_within(Path::new(r"\\?\C:\"), Path::new(r"\\?\D:\a")));
        assert!(is_within(
            Path::new(r"\\?\C:\FreshRoot"),
            Path::new(r"\\?\C:\freshroot")
        ));
        assert!(is_within(
            Path::new(r"\\?\C:\FreshRoot"),
            Path::new(r"\\?\C:\freshroot\sub")
        ));
        assert!(!is_within(
            Path::new(r"\\?\C:\FreshRoot"),
            Path::new(r"\\?\C:\FreshRoot2")
        ));
    }

    #[test]
    fn resolve_survives_deep_missing_paths_on_a_small_stack() {
        // 按父路径递归时，大约 160 层就会撑满 128 KiB 栈并中止进程。
        // 512 层高于这个溢出点、又低于组件上限，用来证明活下来是因为显式栈。
        // 超过上限的路径必须返回错误，而不是继续对每一级调用 canonicalize。
        const STACK: usize = 128 * 1024;
        const WITHIN_CAP: usize = 512;
        let root = jail_root();
        let over_cap = MAX_PATH_COMPONENTS + 1;
        assert!(
            WITHIN_CAP > 200 && WITHIN_CAP < MAX_PATH_COMPONENTS && over_cap > 1000,
            "回归深度必须高于旧递归的溢出点，炸弹路径必须超过组件上限"
        );

        let fs = RootOnlyFs { root: root.clone() };
        let session = Session::new(Some(root.clone()), root.clone());
        let within = nested(&root, WITHIN_CAP);
        let bomb = nested(&root, over_cap);
        let within_text = within.to_string_lossy().into_owned();
        let bomb_text = bomb.to_string_lossy().into_owned();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                let shallow = session.resolve(&fs, &within_text);
                let deep = session.resolve(&fs, &bomb_text);
                let _ = done_tx.send((shallow, deep.map(|path| path.display().to_string())));
            })
            .unwrap();

        let (shallow, deep) = match done_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(report) => {
                worker.join().unwrap();
                report
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("解析没有在截止时间内结束")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                worker.join().unwrap();
                panic!("解析线程没有报告结果就结束了")
            }
        };

        let shallow = shallow.expect("组件数在上限内的缺失路径应当解析成功");
        assert_eq!(shallow, within);
        let deep = deep.expect_err("超过组件上限的路径应当被拒绝");
        assert!(
            deep.to_string().contains("路径组件过多"),
            "应当拒绝超长路径，实际是 {deep}"
        );
    }
}
