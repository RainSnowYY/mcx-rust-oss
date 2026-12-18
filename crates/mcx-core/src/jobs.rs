//! Lightweight background job slots (`JobManager`) for running dev servers, watchers,
//! or parallel long-running commands alongside normal agent work.
//!
//! Hard constraint C4: ZERO `#[cfg(windows)]` here — process creation & tree kill go
//! exclusively through `PlatformHooks`.

use crate::tools::shaper::clean_shell_text;
use crate::tools::{PlatformHooks, ShellKind};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

const MAX_RUNNING_JOBS: usize = 8;
const MAX_RETAINED_JOBS: usize = 24;
const LOG_BUF_CAP_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum JobStatus {
    Running,
    Exited(i32),
    Stopped,
}

impl JobStatus {
    fn display_label(&self) -> String {
        match self {
            JobStatus::Running => "running".to_string(),
            JobStatus::Exited(code) if *code < 0 => "exited(unknown)".to_string(),
            JobStatus::Exited(code) => format!("exited({})", code),
            JobStatus::Stopped => "stopped".to_string(),
        }
    }
}

struct JobEntry {
    id: String,
    command: String,
    cwd: String,
    pid: Option<u32>,
    started_at: Instant,
    finished_at: Option<Instant>,
    status: JobStatus,
    output: Arc<Mutex<Vec<u8>>>,
    kill_tx: Option<oneshot::Sender<()>>,
    notified: bool,
}

pub struct JobManager {
    next_id: AtomicUsize,
    jobs: Arc<Mutex<VecDeque<JobEntry>>>,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self {
            next_id: AtomicUsize::new(1),
            jobs: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn running_count(&self) -> usize {
        crate::lock_unpoison(&self.jobs)
            .iter()
            .filter(|j| j.status == JobStatus::Running)
            .count()
    }

    pub fn has_capacity(&self) -> bool {
        self.running_count() < MAX_RUNNING_JOBS
    }

    fn register_child(
        &self,
        command: &str,
        cwd: &Path,
        mut child: tokio::process::Child,
        output: Arc<Mutex<Vec<u8>>>,
        started_at: Instant,
    ) -> Result<(String, Option<u32>), String> {
        if !self.has_capacity() {
            return Err(format!(
                "后台任务槽已满（上限 {} 个运行中任务），请先停掉不需要的任务再开新的。",
                MAX_RUNNING_JOBS
            ));
        }

        let pid = child.id();
        let id = format!("job-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (kill_tx, kill_rx) = oneshot::channel::<()>();

        let entry = JobEntry {
            id: id.clone(),
            command: command.to_string(),
            cwd: cwd.display().to_string(),
            pid,
            started_at,
            finished_at: None,
            status: JobStatus::Running,
            output,
            kill_tx: Some(kill_tx),
            notified: false,
        };

        {
            let mut list = crate::lock_unpoison(&self.jobs);
            list.push_back(entry);
            while list.len() > MAX_RETAINED_JOBS {
                if let Some(pos) = list.iter().position(|j| j.status != JobStatus::Running) {
                    list.remove(pos);
                } else {
                    break;
                }
            }
        }

        // Background waiter tracks natural completion or explicit kill signal
        let jobs_ref = self.jobs.clone();
        let id_for_task = id.clone();
        tokio::spawn(async move {
            let final_status = tokio::select! {
                st = child.wait() => {
                    let code = st.ok().and_then(|s| s.code()).unwrap_or(-1);
                    JobStatus::Exited(code)
                }
                _ = kill_rx => {
                    let _ = child.kill().await;
                    JobStatus::Stopped
                }
            };
            let mut list = crate::lock_unpoison(&jobs_ref);
            if let Some(j) = list.iter_mut().find(|j| j.id == id_for_task) {
                if j.status == JobStatus::Running {
                    j.status = final_status;
                    j.finished_at = Some(Instant::now());
                    j.kill_tx = None;
                }
            }
        });

        Ok((id, pid))
    }

    pub fn spawn(
        &self,
        command: &str,
        cwd: &Path,
        platform: &dyn PlatformHooks,
    ) -> Result<String, String> {
        self.spawn_with_shell(command, cwd, ShellKind::default(), platform)
    }

    pub fn spawn_with_shell(
        &self,
        command: &str,
        cwd: &Path,
        shell: ShellKind,
        platform: &dyn PlatformHooks,
    ) -> Result<String, String> {
        if command.trim().is_empty() {
            return Err("缺少 command 参数".to_string());
        }
        if !self.has_capacity() {
            return Err(format!(
                "后台任务槽已满（上限 {} 个运行中任务），请先停掉不需要的任务再开新的。",
                MAX_RUNNING_JOBS
            ));
        }

        let mut cmd = platform
            .build_shell_command_with(shell, command, cwd)
            .map_err(|e| format!("后台启动失败：{}", e))?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| format!("后台启动失败：{}", e))?;

        let output = Arc::new(Mutex::new(Vec::new()));
        if let Some(stdout) = child.stdout.take() {
            spawn_ring_reader(stdout, output.clone(), false);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_ring_reader(stderr, output.clone(), true);
        }

        let (id, pid) = self.register_child(command, cwd, child, output, Instant::now())?;
        let pid_str = pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        Ok(format!(
            "已启动后台任务 {}（PID {}）\n命令：{}\n目录：{}\n查看日志：shell(job_action=\"logs\", job_id=\"{}\") 或 /jobs logs {}",
            id,
            pid_str,
            command,
            cwd.display(),
            id,
            id
        ))
    }

    /// Adopt an already-running foreground child process into a background job slot
    /// without interrupting the process or losing captured output.
    pub fn adopt(
        &self,
        command: &str,
        cwd: &Path,
        child: tokio::process::Child,
        output: Arc<Mutex<Vec<u8>>>,
        started_at: Instant,
    ) -> Result<String, String> {
        self.register_child(command, cwd, child, output, started_at)
            .map(|(id, _)| id)
    }

    /// Collect one-shot completion notices for background jobs finished since the last check.
    pub fn drain_completed_notices(&self) -> Option<String> {
        let mut list = crate::lock_unpoison(&self.jobs);
        let lines: Vec<String> = list
            .iter_mut()
            .filter(|j| j.status != JobStatus::Running && !j.notified)
            .map(|j| {
                j.notified = true;
                let state = j.status.display_label();
                let elapsed = j
                    .finished_at
                    .unwrap_or_else(Instant::now)
                    .duration_since(j.started_at)
                    .as_secs_f64();
                let cmd_short = if j.command.chars().count() > 72 {
                    format!("{}...", j.command.chars().take(72).collect::<String>())
                } else {
                    j.command.clone()
                };
                let raw = crate::lock_unpoison(&j.output).clone();
                let cleaned = clean_shell_text(&String::from_utf8_lossy(&raw))
                    .trim()
                    .to_string();
                let tail = if cleaned.is_empty() {
                    "(无输出)".to_string()
                } else {
                    let total = cleaned.chars().count();
                    let snippet = if total > 240 {
                        format!("...{}", cleaned.chars().skip(total - 240).collect::<String>())
                    } else {
                        cleaned
                    };
                    snippet.replace('\n', " | ")
                };
                format!(
                    "- {} · {} · {:.1}s · `{}`\n  尾部输出：{}\n  完整日志：shell(job_action=\"logs\", job_id=\"{}\")",
                    j.id, state, elapsed, cmd_short, tail, j.id
                )
            })
            .collect();
        (!lines.is_empty()).then(|| format!("[后台任务完成通知]\n{}", lines.join("\n")))
    }

    pub fn list(&self) -> String {
        let list = crate::lock_unpoison(&self.jobs);
        if list.is_empty() {
            return "当前没有后台任务。".to_string();
        }
        let mut lines = Vec::with_capacity(list.len() + 1);
        let running = list
            .iter()
            .filter(|j| j.status == JobStatus::Running)
            .count();
        lines.push(format!(
            "后台任务槽（{} 运行中 / 共 {} 条，上限 {}）：",
            running,
            list.len(),
            MAX_RUNNING_JOBS
        ));
        for j in list.iter() {
            let elapsed = j
                .finished_at
                .unwrap_or_else(Instant::now)
                .duration_since(j.started_at)
                .as_secs_f64();
            let state = j.status.display_label();
            let preview: String = j.command.replace('\n', " ").chars().take(56).collect();
            let pid_s = j
                .pid
                .map(|p| format!("pid={}", p))
                .unwrap_or_else(|| "pid=-".to_string());
            lines.push(format!(
                "  {:<7} [{:<10}] {:>5.1}s  {:<10}  {}",
                j.id, state, elapsed, pid_s, preview
            ));
        }
        lines.join("\n")
    }

    pub fn logs(&self, id: &str, max_chars: usize) -> Result<String, String> {
        let list = crate::lock_unpoison(&self.jobs);
        let target = if id.trim().is_empty() {
            list.back()
        } else {
            list.iter().find(|j| j.id == id.trim())
        };
        let Some(j) = target else {
            return Err(format!("找不到后台任务：{}", id));
        };
        let elapsed = j
            .finished_at
            .unwrap_or_else(Instant::now)
            .duration_since(j.started_at)
            .as_secs_f64();
        let state = j.status.display_label();
        let raw_bytes = crate::lock_unpoison(&j.output).clone();
        let cleaned = clean_shell_text(&String::from_utf8_lossy(&raw_bytes))
            .trim()
            .to_string();
        let cap = max_chars.clamp(500, 32_000);
        let body = if cleaned.is_empty() {
            if j.status == JobStatus::Running {
                let pid_s = j
                    .pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                format!(
                    "(进程运行中 PID {} · 已运行 {:.1}s · 暂无新输出，部分命令会缓冲输出直至结束)",
                    pid_s, elapsed
                )
            } else {
                "(暂无输出)".to_string()
            }
        } else {
            let total = cleaned.chars().count();
            if total > cap {
                let tail: String = cleaned.chars().skip(total - cap).collect();
                format!("...[仅显示最新 {} 字符]...\n{}", cap, tail)
            } else {
                cleaned
            }
        };
        Ok(format!(
            "[{} · {} · {:.1}s · {}]\n$ {}\n{}",
            j.id, state, elapsed, j.cwd, j.command, body
        ))
    }

    pub fn stop(&self, id: &str, platform: &dyn PlatformHooks) -> Result<String, String> {
        let key = id.trim();
        if key.eq_ignore_ascii_case("all") {
            let n = self.stop_all(platform);
            return Ok(if n == 0 {
                "当前没有运行中的后台任务。".to_string()
            } else {
                format!("已停止全部 {} 个运行中的后台任务。", n)
            });
        }
        let mut list = crate::lock_unpoison(&self.jobs);
        let Some(j) = list.iter_mut().find(|j| j.id == key) else {
            return Err(format!("找不到后台任务：{}", key));
        };
        if j.status != JobStatus::Running {
            return Ok(format!("{} 已经结束，无需停止。", j.id));
        }
        platform.kill_process_tree(j.pid);
        if let Some(tx) = j.kill_tx.take() {
            let _ = tx.send(());
        }
        j.status = JobStatus::Stopped;
        j.finished_at = Some(Instant::now());
        Ok(format!("已停止后台任务 {}。", j.id))
    }

    pub fn stop_all(&self, platform: &dyn PlatformHooks) -> usize {
        let mut list = crate::lock_unpoison(&self.jobs);
        let mut count = 0usize;
        for j in list.iter_mut() {
            if j.status == JobStatus::Running {
                platform.kill_process_tree(j.pid);
                if let Some(tx) = j.kill_tx.take() {
                    let _ = tx.send(());
                }
                j.status = JobStatus::Stopped;
                j.finished_at = Some(Instant::now());
                count += 1;
            }
        }
        count
    }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        if let Ok(mut list) = self.jobs.lock() {
            for j in list.iter_mut() {
                if let Some(tx) = j.kill_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

pub(crate) fn spawn_ring_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<Vec<u8>>>,
    is_stderr: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tmp = [0u8; 4096];
        let mut tagged = false;
        loop {
            match reader.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut g = crate::lock_unpoison(&buf);
                    if is_stderr && !tagged {
                        if !g.is_empty() && !g.ends_with(b"\n") {
                            g.push(b'\n');
                        }
                        g.extend_from_slice(b"[stderr]\n");
                        tagged = true;
                    }
                    g.extend_from_slice(&tmp[..n]);
                    if g.len() > LOG_BUF_CAP_BYTES {
                        let drop_n = g.len() - LOG_BUF_CAP_BYTES;
                        g.drain(0..drop_n);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_completed_notices_fires_once_per_finished_job() {
        let mgr = JobManager::new();
        let now = Instant::now();
        {
            let mut list = crate::lock_unpoison(&mgr.jobs);
            list.push_back(JobEntry {
                id: "job-1".to_string(),
                command: "echo done".to_string(),
                cwd: ".".to_string(),
                pid: None,
                started_at: now,
                finished_at: Some(now),
                status: JobStatus::Exited(0),
                output: Arc::new(Mutex::new(b"all tests passed\n".to_vec())),
                kill_tx: None,
                notified: false,
            });
            list.push_back(JobEntry {
                id: "job-2".to_string(),
                command: "sleep 99".to_string(),
                cwd: ".".to_string(),
                pid: None,
                started_at: now,
                finished_at: None,
                status: JobStatus::Running,
                output: Arc::new(Mutex::new(Vec::new())),
                kill_tx: None,
                notified: false,
            });
        }

        let first = mgr
            .drain_completed_notices()
            .expect("should emit notice for finished job");
        assert!(first.contains("job-1"));
        assert!(first.contains("exited(0)"));
        assert!(first.contains("all tests passed"));
        assert!(!first.contains("job-2"));
        assert!(
            mgr.drain_completed_notices().is_none(),
            "second drain must be empty"
        );
    }

    #[test]
    fn unknown_exit_code_and_running_empty_logs_format_clearly() {
        let mgr = JobManager::new();
        let now = Instant::now();
        {
            let mut list = crate::lock_unpoison(&mgr.jobs);
            list.push_back(JobEntry {
                id: "job-1".to_string(),
                command: "killed-proc".to_string(),
                cwd: ".".to_string(),
                pid: Some(4242),
                started_at: now,
                finished_at: Some(now),
                status: JobStatus::Exited(-1),
                output: Arc::new(Mutex::new(Vec::new())),
                kill_tx: None,
                notified: false,
            });
            list.push_back(JobEntry {
                id: "job-2".to_string(),
                command: "long-build".to_string(),
                cwd: ".".to_string(),
                pid: Some(9876),
                started_at: now,
                finished_at: None,
                status: JobStatus::Running,
                output: Arc::new(Mutex::new(Vec::new())),
                kill_tx: None,
                notified: false,
            });
        }

        let listed = mgr.list();
        assert!(listed.contains("exited(unknown)"), "list={listed}");
        assert!(
            !listed.contains("exited(0)"),
            "must not mask -1 as 0: {listed}"
        );

        let notice = mgr
            .drain_completed_notices()
            .expect("should notify unknown-exit job");
        assert!(notice.contains("exited(unknown)"), "notice={notice}");

        let log_done = mgr.logs("job-1", 1000).expect("logs job-1");
        assert!(log_done.contains("exited(unknown)"), "log_done={log_done}");
        assert!(log_done.contains("(暂无输出)"), "log_done={log_done}");

        let log_running = mgr.logs("job-2", 1000).expect("logs job-2");
        assert!(
            log_running.contains("进程运行中 PID 9876"),
            "log_running={log_running}"
        );
        assert!(
            log_running.contains("暂无新输出"),
            "log_running={log_running}"
        );
    }
}
