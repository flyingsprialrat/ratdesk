//! 无图形会话时的 `System` 实现：只有 exec 和 info；截图 / 消息框返回 `Unsupported`（照实上报，不假装成功）。
//! Note: 命令串为什么必须原样交给 shell、输出怎么解码，见
//! .agents/notes/implemented/bug-fix/2026-12-04-rust-exec-shell-and-identity.md

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ratdesk_core::platform::{EXEC_OUTPUT_MAX, ExecOutput, PResult, PlatformError, System};
use serde_json::{Map, Value};

/// 终止子进程树后等待输出读取线程收尾的上限；正常情况下管道写端会随进程退出在毫秒内关闭。
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// 无桌面环境的系统能力。
#[derive(Debug, Default, Clone, Copy)]
pub struct CliSystem;

impl System for CliSystem {
    fn exec(&self, cmd: &str, cwd: &Path, timeout: Duration) -> PResult<ExecOutput> {
        let start = Instant::now();
        let deadline = start.checked_add(timeout);
        let mut command = shell_command(cmd);
        let mut child = command
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| PlatformError::Os(e.to_string()))?;
        let mut tree = ProcessTree::attach(&child);

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();
        if let Some(pipe) = stdout {
            thread::spawn(move || {
                let data = read_capped(pipe, EXEC_OUTPUT_MAX);
                let _ = stdout_tx.send(data);
            });
        } else {
            let _ = stdout_tx.send(Vec::new());
        }
        if let Some(pipe) = stderr {
            thread::spawn(move || {
                let data = read_capped(pipe, EXEC_OUTPUT_MAX);
                let _ = stderr_tx.send(data);
            });
        } else {
            let _ = stderr_tx.send(Vec::new());
        }

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // 子进程已正常退出：管道写端若已关闭，给读取线程至少 PIPE_DRAIN_GRACE 完成排空，
                    // 避免子进程在 deadline 边缘正常退出时因调度抖动被误判为超时。
                    let pipe_deadline = pipe_deadline_after_exit(Instant::now(), deadline);
                    let mut out = recv_until(&stdout_rx, pipe_deadline);
                    let mut err = recv_until(&stderr_rx, pipe_deadline);
                    if out.is_none() || err.is_none() {
                        // shell 已退出但后台孙进程仍占着管道写端并拖过超时：杀整棵进程树并按超时返回。
                        tree.terminate(&mut child);
                        let grace = Instant::now() + PIPE_DRAIN_GRACE;
                        if out.is_none() {
                            out = recv_until(&stdout_rx, grace);
                        }
                        if err.is_none() {
                            err = recv_until(&stderr_rx, grace);
                        }
                        return Ok(timeout_output(
                            timeout,
                            start.elapsed(),
                            out.unwrap_or_default(),
                            err.unwrap_or_default(),
                        ));
                    }
                    return Ok(ExecOutput {
                        code: exit_code(&status),
                        elapsed: start.elapsed(),
                        stdout: out.unwrap_or_default(),
                        stderr: err.unwrap_or_default(),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    tree.terminate(&mut child);
                    return Err(PlatformError::Os(error.to_string()));
                }
            }
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                tree.terminate(&mut child);
                let grace = Instant::now() + PIPE_DRAIN_GRACE;
                let out = recv_until(&stdout_rx, grace).unwrap_or_default();
                let err = recv_until(&stderr_rx, grace).unwrap_or_default();
                return Ok(timeout_output(timeout, start.elapsed(), out, err));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn decode_output(&self, bytes: &[u8]) -> String {
        crate::locale::decode_command_output(bytes)
    }

    fn host_name(&self) -> String {
        crate::identity::host_name()
    }

    fn user_name(&self) -> String {
        crate::identity::user_name()
    }

    fn screenshot_png(&self) -> PResult<Vec<u8>> {
        Err(PlatformError::Unsupported("该会话没有截图能力".into()))
    }

    fn msgbox(&self, _text: &str) -> PResult<()> {
        Err(PlatformError::Unsupported("该会话没有消息框能力".into()))
    }

    fn info(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("platform".into(), std::env::consts::OS.into());
        out.insert(
            "cpu".into(),
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .into(),
        );
        out
    }
}

/// 退出码：正常退出取 `code`；类 Unix 上被信号终止时是负的信号号，同参考实现的 `returncode`。
fn exit_code(status: &ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    -1
}

fn shell_command(cmd: &str) -> Command {
    // 整条命令必须原样交给 shell。Command::arg 会按 C 运行库的规则把参数里的双引号转义成
    // 反斜杠加引号，cmd.exe 不认这套规则，带引号的命令（dir "C:\Program Files"）会被改坏。
    // 参考实现用 subprocess 的 shell=True，命令串同样是不加转义地交给 cmd /c 的。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut command = Command::new("cmd");
        command.arg("/C").raw_arg(cmd);
        command
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut command = Command::new("sh");
        command.arg("-c").arg(cmd).process_group(0);
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let mut command = Command::new("sh");
        command.arg("-c").arg(cmd);
        command
    }
}

fn pipe_deadline_after_exit(now: Instant, deadline: Option<Instant>) -> Instant {
    let floor = now + PIPE_DRAIN_GRACE;
    deadline.map_or(floor, |limit| limit.max(floor))
}

fn recv_until(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    let wait = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(wait).ok()
}

fn timeout_output(
    timeout: Duration,
    elapsed: Duration,
    stdout: Vec<u8>,
    mut err: Vec<u8>,
) -> ExecOutput {
    // 同参考实现：超时前已经产出的 stdout 照常带回，stderr 前面接一段超时说明。
    let mut prefixed = format!("TIMEOUT after {}s", timeout.as_secs()).into_bytes();
    prefixed.append(&mut err);
    ExecOutput {
        code: -1,
        elapsed,
        stdout,
        stderr: prefixed,
    }
}

/// 跟踪并终止 shell 及其派生的整棵子进程树，避免超时后孤儿孙进程继续持有输出管道。
#[cfg(windows)]
struct ProcessTree {
    job: Option<windows::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl ProcessTree {
    fn attach(child: &Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows::core::PCWSTR;

        // SAFETY: 默认安全属性与空名称创建匿名 Job Object；返回的句柄由本结构体独占并在 Drop 关闭。
        let Ok(job) = (unsafe { CreateJobObjectW(None, PCWSTR::null()) }) else {
            return Self { job: None };
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: job 为刚创建的有效句柄，info 指针与字节长度严格匹配 JobObjectExtendedLimitInformation。
        let configured = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured.is_err() {
            // SAFETY: job 有效且即将丢弃，立刻关闭句柄避免资源泄漏。
            let _ = unsafe { CloseHandle(job) };
            return Self { job: None };
        }
        let process = HANDLE(child.as_raw_handle());
        // SAFETY: job 与 child 进程句柄均有效（child 仍在当前作用域存活）。
        if unsafe { AssignProcessToJobObject(job, process) }.is_err() {
            // SAFETY: 关联失败时立即释放 job 句柄，后续退回 child.kill + 有界管道等待。
            let _ = unsafe { CloseHandle(job) };
            return Self { job: None };
        }
        Self { job: Some(job) }
    }

    fn terminate(&mut self, child: &mut Child) {
        use windows::Win32::System::JobObjects::TerminateJobObject;
        if let Some(job) = self.job {
            // SAFETY: job 为本结构体持有的有效 Job Object 句柄，终止其下整棵子进程树。
            let _ = unsafe { TerminateJobObject(job, 1) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(windows)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        if let Some(job) = self.job.take() {
            // SAFETY: job 由 CreateJobObjectW 创建且在此仅关闭一次。
            let _ = unsafe { CloseHandle(job) };
        }
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
struct ProcessTree {
    pgid: Option<i32>,
}

#[cfg(unix)]
impl ProcessTree {
    fn attach(child: &Child) -> Self {
        // shell_command 已通过 process_group(0) 将子进程放入以自身 PID 为 PGID 的独立进程组；
        // 仅记录 pid > 1，绝不向 -1 群发信号。
        let pgid = i32::try_from(child.id()).ok().filter(|&pid| pid > 1);
        Self { pgid }
    }

    fn terminate(&mut self, child: &mut Child) {
        const SIGKILL: i32 = 9;
        if let Some(pgid) = self.pgid {
            // SAFETY: pgid > 1 为本进程刚创建的子进程组 ID，kill(-pgid, SIGKILL) 仅终止该进程树。
            let _ = unsafe { kill(-pgid, SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(not(any(windows, unix)))]
struct ProcessTree;

#[cfg(not(any(windows, unix)))]
impl ProcessTree {
    fn attach(_child: &Child) -> Self {
        Self
    }

    fn terminate(&mut self, child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// 读完管道直到 EOF，但只保留前 `cap` 字节；超出部分继续读出并丢弃，
/// 既防止子进程写满管道阻塞，也防止大输出命令把被控端内存撑爆。
fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                if room > 0 {
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_capped_retains_prefix_and_drains_remaining_bytes() {
        let total: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
        let mut cursor = Cursor::new(total.as_slice());
        let kept = read_capped(&mut cursor, 1024);
        assert_eq!(kept, &total[..1024]);
        // 管道中剩余字节必须全部排空，避免子进程卡在写管道上。
        assert_eq!(cursor.position() as usize, total.len());
    }

    #[test]
    fn read_capped_retries_on_interrupted() {
        struct FlakyReader<'a> {
            interrupts_left: usize,
            inner: Cursor<&'a [u8]>,
        }
        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.interrupts_left > 0 {
                    self.interrupts_left -= 1;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                }
                self.inner.read(buf)
            }
        }

        let mut reader = FlakyReader {
            interrupts_left: 2,
            inner: Cursor::new(b"hello world"),
        };
        assert_eq!(read_capped(&mut reader, 64), b"hello world");
    }

    #[test]
    fn pipe_deadline_after_exit_preserves_drain_grace() {
        let now = Instant::now();
        // 子进程刚好贴近 deadline 退出时，仍保留至少 PIPE_DRAIN_GRACE 供读取线程收尾。
        assert_eq!(
            pipe_deadline_after_exit(now, Some(now)),
            now + PIPE_DRAIN_GRACE
        );
        // 剩余 timeout 更充裕时沿用更晚的 deadline。
        let later = now + Duration::from_secs(60);
        assert_eq!(pipe_deadline_after_exit(now, Some(later)), later);
        // 极大 timeout 导致 deadline 溢出为 None 时同样有界。
        assert_eq!(pipe_deadline_after_exit(now, None), now + PIPE_DRAIN_GRACE);
    }
}
