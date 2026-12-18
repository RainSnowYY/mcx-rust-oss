//! `shell` tool: non-interactive stdin (`ignore`), UTF-8 lossy decoding on raw bytes,
//! ANSI stripping, separated `[stderr]`, middle truncation, timeout, and abort.

use crate::jobs::{spawn_ring_reader, JobManager};
use crate::tools::shaper::{self, clean_shell_text};
use crate::tools::{PlatformHooks, ShellKind, ToolResult};
use regex::Regex;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

fn bashism_hint(command: &str, output: &str, is_win: bool) -> String {
    if !is_win {
        return String::new();
    }
    static ERR_RE: OnceLock<Regex> = OnceLock::new();
    let err_re = ERR_RE.get_or_init(|| {
        Regex::new(r"(?i)not recognized|无法将|无法识别|不会被识别|CommandNotFoundException|不是内部或外部命令|术语")
            .expect("INVARIANT: static regex")
    });
    if !err_re.is_match(output) {
        return String::new();
    }
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (r"\bhead\b", "head -n N → Select-Object -First N"),
            (r"\btail\b", "tail -n N → Select-Object -Last N"),
            (
                r"\bgrep\b",
                "grep → Select-String，或直接用 search_files 工具",
            ),
            (r"\bsed\b", "sed → 用 edit_file 工具改文件"),
            (r"\bawk\b", "awk → 没有等价物，用 search_files"),
            (
                r"\bwc\b",
                "wc -l → (Get-Content x | Measure-Object -Line).Lines",
            ),
            (r"\bwhich\b", "which → (Get-Command x).Source"),
            (
                r"\b(uniq|cut|xargs|chmod|touch)\b",
                "uniq/cut/xargs/chmod/touch 不存在，用 PowerShell cmdlet",
            ),
        ]
        .into_iter()
        .map(|(pat, tip)| (Regex::new(pat).expect("INVARIANT: static regex"), tip))
        .collect()
    });
    let mut hits = Vec::new();
    for (re, tip) in rules {
        if re.is_match(command) {
            hits.push(format!("  · {}", tip));
        }
    }
    if hits.is_empty() {
        String::new()
    } else {
        format!(
            "\n💡 这行命令用了 bash 写法，在 PowerShell 下不存在：\n{}",
            hits.join("\n")
        )
    }
}

pub(crate) fn is_dangerous_command(command: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)\b(rm\s+-rf|del\s+/[sqf]|rmdir\s+/s|format\s+[a-z]:|reg\s+delete|shutdown|diskpart|git\s+reset\s+--hard|git\s+clean\s+-[a-z]*f|Remove-Item[^\n]*-Recurse)")
            .expect("INVARIANT: static regex")
    });
    re.is_match(command)
}

pub fn writes_to_disk(command: &str) -> bool {
    // 纯流重定向不算写盘：`2>&1` / `2>nul` / `>$null` 只是换个 fd 说话，不碰文件系统。
    // 早期版本把它们也当成写盘，跑个 `git log 2>&1` 都会多出一行提醒。
    static STRIP: OnceLock<Vec<Regex>> = OnceLock::new();
    static REDIR: OnceLock<Regex> = OnceLock::new();
    static CMD: OnceLock<Regex> = OnceLock::new();

    let strips = STRIP.get_or_init(|| {
        vec![
            Regex::new(r"\d?>&\d").expect("INVARIANT: static regex"),
            Regex::new(r"(?i)\d?>\s*(nul|\$null)\b").expect("INVARIANT: static regex"),
            Regex::new(r"(?i)>\s*\*?>\s*\$null").expect("INVARIANT: static regex"),
            Regex::new(r"(?i)\$ProgressPreference\s*=\s*\S+").expect("INVARIANT: static regex"),
        ]
    });
    let mut s = command.to_string();
    for re in strips {
        s = re.replace_all(&s, " ").into_owned();
    }

    let redir = REDIR.get_or_init(|| {
        Regex::new(r"(^|[^>])>{1,2}\s*[^\s>&]").expect("INVARIANT: static regex")
    });
    if redir.is_match(&s) {
        return true;
    }
    let cmd = CMD.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[;&|]\s*)(?:Set-Content|Add-Content|Out-File|Copy-Item|Move-Item|Remove-Item|New-Item|robocopy|rename|mkdir|tee|del|rm|mv|cp|ren)\b|WriteAllText|WriteAllLines|WriteAllBytes")
            .expect("INVARIANT: static regex")
    });
    if cmd.is_match(&s) {
        return true;
    }
    // Script interpreters only count as potentially write-capable when actually running
    // inline code (`-c`/`-e`) or a script file — never for `Get-Process node` or `node --version`.
    static SCRIPT_EXEC: OnceLock<Regex> = OnceLock::new();
    let script_re = SCRIPT_EXEC.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[;&|]\s*)(?:python3?|py|node|perl)\s+(?:-[ce]\b|[^-\s]\S*\.(?:py|js|mjs|cjs|pl)\b)")
            .expect("INVARIANT: static regex")
    });
    script_re.is_match(&s)
}

/// Pure-Rust tracker for explicit `cd` / `Set-Location` / `sl` segments in a shell command.
/// Returns the updated directory when a command intentionally changes directory and succeeds.
pub fn resolve_shell_cd(
    command: &str,
    current_cwd: &Path,
    workspace_root: &Path,
) -> Option<std::path::PathBuf> {
    let mut cur = current_cwd.to_path_buf();
    let mut changed = false;
    for seg in command.split(';') {
        let trimmed = seg.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(head) = parts.next() else { continue };
        if !head.eq_ignore_ascii_case("cd")
            && !head.eq_ignore_ascii_case("set-location")
            && !head.eq_ignore_ascii_case("sl")
            && !head.eq_ignore_ascii_case("chdir")
        {
            continue;
        }
        let mut rest: Vec<&str> = parts.collect();
        // Handle `Set-Location -Path <dir>` / `Set-Location -LiteralPath <dir>`
        if let Some(first) = rest.first() {
            if first.eq_ignore_ascii_case("-path") || first.eq_ignore_ascii_case("-literalpath") {
                rest.remove(0);
            }
        }
        if rest.is_empty() {
            cur = workspace_root.to_path_buf();
            changed = true;
            continue;
        }
        let raw_target = rest.join(" ");
        let target = raw_target.trim_matches(|c| matches!(c, '"' | '\''));
        if target.is_empty() || target.starts_with('-') {
            continue;
        }
        let cand = if Path::new(target).is_absolute() {
            std::path::PathBuf::from(target)
        } else {
            cur.join(target)
        };
        if cand.is_dir() {
            cur = std::fs::canonicalize(&cand).unwrap_or(cand);
            changed = true;
        }
    }
    changed.then_some(cur)
}

/// Collect existing workspace files that a write-capable `shell` command could plausibly modify:
/// all files read in this session (`read_stamps`) plus any existing file paths referenced in `command`.
pub fn collect_shell_snapshot_targets(
    command: &str,
    target_cwd: &Path,
    read_stamps: &std::collections::HashMap<std::path::PathBuf, Option<std::time::SystemTime>>,
) -> Vec<std::path::PathBuf> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();

    let mut push_if_file = |p: std::path::PathBuf| {
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.is_file() && meta.len() <= MAX_BYTES {
                let canon = std::fs::canonicalize(&p).unwrap_or(p);
                if seen.insert(canon.clone()) {
                    out.push(canon);
                }
            }
        }
    };

    for p in read_stamps.keys() {
        push_if_file(p.clone());
    }

    for raw in command.split(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>' | '<' | '(' | ')' | ',')
    }) {
        let tok = raw.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
        if tok.is_empty() || tok.starts_with('-') || tok.len() > 260 {
            continue;
        }
        let cand = Path::new(tok);
        let full = if cand.is_absolute() {
            cand.to_path_buf()
        } else {
            target_cwd.join(cand)
        };
        push_if_file(full);
    }

    out
}

async fn read_capped_into<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    shared: Arc<Mutex<Vec<u8>>>,
) {
    const CAP: usize = 4_000_000;
    let mut tmp = [0u8; 8192];
    loop {
        match reader.read(&mut tmp).await {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = crate::lock_unpoison(&shared);
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > CAP {
                    let head = buf[..1_500_000].to_vec();
                    let tail = buf[buf.len() - 1_500_000..].to_vec();
                    buf.clear();
                    buf.extend_from_slice(&head);
                    buf.extend_from_slice(b"\n...[truncated]...\n");
                    buf.extend_from_slice(&tail);
                }
            }
            Err(_) => break,
        }
    }
}

async fn wait_cancel(cancel: Option<&mut watch::Receiver<bool>>) {
    match cancel {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await
        }
        None => std::future::pending::<()>().await,
    }
}

pub struct ShellRunOutcome {
    pub result: ToolResult,
    pub detached: bool,
}

pub async fn run_shell(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
    max_output_chars: usize,
    cancel: Option<&mut watch::Receiver<bool>>,
    platform: &dyn PlatformHooks,
) -> ToolResult {
    run_shell_impl(
        command,
        cwd,
        ShellKind::default(),
        timeout_ms,
        None,
        max_output_chars,
        cancel,
        platform,
    )
    .await
    .result
}

/// Foreground shell with optional non-blocking auto-detach (`yield_after_ms`):
/// if still running after `yield_after_ms` and a background slot is free, adopts
/// the live child into `JobManager` without interrupting it or losing output.
#[allow(clippy::too_many_arguments)]
pub async fn run_shell_with_yield(
    command: &str,
    cwd: &Path,
    shell: ShellKind,
    timeout_ms: u64,
    yield_after_ms: Option<u64>,
    max_output_chars: usize,
    cancel: Option<&mut watch::Receiver<bool>>,
    platform: &dyn PlatformHooks,
    jobs: &JobManager,
) -> ShellRunOutcome {
    let yield_ctx = yield_after_ms
        .filter(|&ms| ms > 0 && ms < timeout_ms && jobs.has_capacity())
        .map(|ms| (ms, jobs));
    run_shell_impl(
        command,
        cwd,
        shell,
        timeout_ms,
        yield_ctx,
        max_output_chars,
        cancel,
        platform,
    )
    .await
}

enum PipeCollector {
    Capped {
        out_buf: Arc<Mutex<Vec<u8>>>,
        err_buf: Arc<Mutex<Vec<u8>>>,
        out: tokio::task::JoinHandle<()>,
        err: tokio::task::JoinHandle<()>,
    },
    Ring {
        buf: Arc<Mutex<Vec<u8>>>,
        out: Option<tokio::task::JoinHandle<()>>,
        err: Option<tokio::task::JoinHandle<()>>,
    },
}

async fn await_or_abort(handle: &mut tokio::task::JoinHandle<()>, budget: Duration) {
    if tokio::time::timeout(budget, &mut *handle).await.is_err() {
        handle.abort();
    }
}

impl PipeCollector {
    /// Drain stdout/stderr reader tasks with a strict deadline so an orphaned descendant holding
    /// an inherited pipe handle can NEVER hang the shell tool forever, while preserving all
    /// bytes already captured in the shared buffers.
    async fn finish_combined(self, drain_timeout_ms: u64) -> String {
        let budget = Duration::from_millis(drain_timeout_ms);
        match self {
            Self::Capped {
                out_buf,
                err_buf,
                mut out,
                mut err,
            } => {
                tokio::join!(
                    await_or_abort(&mut out, budget),
                    await_or_abort(&mut err, budget),
                );
                let out_raw = crate::lock_unpoison(&out_buf).clone();
                let err_raw = crate::lock_unpoison(&err_buf).clone();
                // Decode full byte buffers so multi-byte UTF-8 boundaries never split.
                let out_clean = clean_shell_text(&String::from_utf8_lossy(&out_raw))
                    .trim()
                    .to_string();
                let err_clean = clean_shell_text(&String::from_utf8_lossy(&err_raw))
                    .trim()
                    .to_string();
                match (out_clean.is_empty(), err_clean.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => out_clean,
                    (true, false) => format!("[stderr]\n{}", err_clean),
                    (false, false) => format!("{}\n[stderr]\n{}", out_clean, err_clean),
                }
            }
            Self::Ring { buf, out, err } => {
                match (out, err) {
                    (Some(mut t1), Some(mut t2)) => {
                        tokio::join!(
                            await_or_abort(&mut t1, budget),
                            await_or_abort(&mut t2, budget),
                        );
                    }
                    (Some(mut t), None) | (None, Some(mut t)) => {
                        await_or_abort(&mut t, budget).await;
                    }
                    (None, None) => {}
                }
                let raw = crate::lock_unpoison(&buf).clone();
                clean_shell_text(&String::from_utf8_lossy(&raw))
                    .trim()
                    .to_string()
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_shell_impl(
    command: &str,
    cwd: &Path,
    shell: ShellKind,
    timeout_ms: u64,
    yield_ctx: Option<(u64, &JobManager)>,
    max_output_chars: usize,
    cancel: Option<&mut watch::Receiver<bool>>,
    platform: &dyn PlatformHooks,
) -> ShellRunOutcome {
    let started = Instant::now();
    let mut child = match platform.spawn_shell_command_with(shell, command, cwd) {
        Ok(c) => c,
        Err(e) => {
            return ShellRunOutcome {
                result: ToolResult::err(format!("[启动失败] {}", e)),
                detached: false,
            };
        }
    };

    let pid = child.id();
    let collector = if yield_ctx.is_some() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let out = child
            .stdout
            .take()
            .map(|r| spawn_ring_reader(r, buf.clone(), false));
        let err = child
            .stderr
            .take()
            .map(|r| spawn_ring_reader(r, buf.clone(), true));
        PipeCollector::Ring { buf, out, err }
    } else {
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let out_buf_c = out_buf.clone();
        let err_buf_c = err_buf.clone();
        PipeCollector::Capped {
            out_buf,
            err_buf,
            out: tokio::spawn(async move {
                if let Some(r) = stdout_pipe {
                    read_capped_into(r, out_buf_c).await;
                }
            }),
            err: tokio::spawn(async move {
                if let Some(r) = stderr_pipe {
                    read_capped_into(r, err_buf_c).await;
                }
            }),
        }
    };

    let wait_dur = match yield_ctx {
        Some((ym, _)) => Duration::from_millis(ym),
        None => Duration::from_millis(timeout_ms.max(1000)),
    };

    enum WaitOutcome {
        Exited(i32),
        Deadline,
        Aborted,
    }

    let outcome = tokio::select! {
        biased;
        _ = wait_cancel(cancel) => {
            platform.kill_process_tree(pid);
            let _ = tokio::time::timeout(Duration::from_millis(200), child.kill()).await;
            WaitOutcome::Aborted
        }
        st = child.wait() => WaitOutcome::Exited(st.ok().and_then(|s| s.code()).unwrap_or(-1)),
        _ = tokio::time::sleep(wait_dur) => WaitOutcome::Deadline,
    };

    // Non-blocking auto-detach: hand live child + ring buffer straight to JobManager.
    if let (WaitOutcome::Deadline, Some((_, jobs)), PipeCollector::Ring { buf, .. }) =
        (&outcome, yield_ctx, &collector)
    {
        let wall = started.elapsed().as_secs_f64();
        let preview_raw = crate::lock_unpoison(buf).clone();
        return match jobs.adopt(command, cwd, child, buf.clone(), started) {
            Ok(job_id) => {
                let cleaned = clean_shell_text(&String::from_utf8_lossy(&preview_raw))
                    .trim()
                    .to_string();
                let preview = if cleaned.is_empty() {
                    "(暂无输出)".to_string()
                } else {
                    let total = cleaned.chars().count();
                    if total > 1500 {
                        let tail: String = cleaned.chars().skip(total - 1500).collect();
                        format!("...[仅显示最新 1500 字符]...\n{}", tail)
                    } else {
                        cleaned
                    }
                };
                ShellRunOutcome {
                    result: ToolResult::ok(format!(
                        "[已自动转入后台 {} · 已运行 {:.1}s（进程未中断）]\n命令：{}\n当前已捕获输出：\n{}\n\n提示：你可以先回复用户或继续处理其他任务；随时可用 shell(job_action=\"logs\", job_id=\"{}\") 查看最新进度，或 shell(job_action=\"stop\", job_id=\"{}\") 终止它。任务结束后会在下一轮自动通知你。",
                        job_id, wall, command, preview, job_id, job_id
                    )),
                    detached: true,
                }
            }
            Err(e) => {
                platform.kill_process_tree(pid);
                ShellRunOutcome {
                    result: ToolResult::err(format!("[后台转入失败] {}", e)),
                    detached: false,
                }
            }
        };
    }

    let (exit_code, timed_out, aborted) = match outcome {
        WaitOutcome::Exited(code) => (code, false, false),
        WaitOutcome::Aborted => (-1, false, true),
        WaitOutcome::Deadline => {
            platform.kill_process_tree(pid);
            let _ = tokio::time::timeout(Duration::from_millis(200), child.kill()).await;
            (-1, true, false)
        }
    };

    let drain_ms = if aborted || timed_out { 150 } else { 350 };
    let combined = collector.finish_combined(drain_ms).await;

    let cap = max_output_chars.clamp(4_000, shaper::DEFAULT_MAX_OUTPUT_CHARS);
    let shaped = shaper::shape_output(&combined, cap, Some(&shaper::spill_dir()), shaper::next_seq());
    let clipped = shaped.text.as_str();
    let wall = started.elapsed().as_secs_f64();
    let total_lines = if combined.is_empty() {
        0
    } else {
        combined.lines().count()
    };

    let mut meta = vec![
        format!("Exit code: {}", exit_code),
        format!("Wall time: {:.1} seconds", wall),
    ];
    if shaped.truncated {
        meta.push(format!("Total output lines: {}", total_lines));
    }
    meta.push("Output:".to_string());
    let meta_str = meta.join("\n");

    let hint_note = if exit_code == 0 || shell != ShellKind::PowerShell {
        String::new()
    } else {
        bashism_hint(command, &combined, platform.is_windows())
    };

    let result = if aborted {
        ToolResult::err(format!(
            "[已被用户中止]\n{}\n{}{}",
            meta_str, clipped, hint_note
        ))
    } else if timed_out {
        ToolResult::err(format!(
            "[超时 {}s 已终止]\n{}\n{}{}",
            timeout_ms / 1000,
            meta_str,
            clipped,
            hint_note
        ))
    } else {
        let body = if clipped.is_empty() {
            "(无输出)"
        } else {
            clipped
        };
        let text = format!("{}\n{}{}", meta_str, body, hint_note);
        if exit_code == 0 {
            ToolResult::ok(text)
        } else {
            ToolResult::err(text)
        }
    };
    let mut result = result;
    result.compact_summary = Some(shaper::build_compact_summary(
        command,
        exit_code,
        (wall * 1000.0) as u64,
        &shaped,
    ));
    ShellRunOutcome {
        result,
        detached: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_to_disk_avoids_read_only_interpreter_false_positives() {
        // Read-only commands mentioning `node` / `python` must NOT trigger write detection
        assert!(!writes_to_disk("Get-Process node"));
        assert!(!writes_to_disk("node --version"));
        assert!(!writes_to_disk("python --version"));
        assert!(!writes_to_disk("git log 2>&1"));
        assert!(!writes_to_disk("cargo test --workspace > $null"));
        // Real write-capable commands MUST trigger
        assert!(writes_to_disk("Set-Content -Path a.txt -Value 'hi'"));
        assert!(writes_to_disk("echo hi > out.txt"));
        assert!(writes_to_disk("python -c \"open('a.rs','w').write('x')\""));
        assert!(writes_to_disk("node script.mjs"));
    }

    #[test]
    fn resolve_shell_cd_tracks_valid_subdirectories() {
        let base = std::env::temp_dir().join(format!("mcx-cd-test-{}", std::process::id()));
        let sub = base.join("nested").join("deep");
        let _ = std::fs::create_dir_all(&sub);

        let r1 = resolve_shell_cd("cd nested", &base, &base).expect("cd nested");
        assert_eq!(r1, std::fs::canonicalize(base.join("nested")).unwrap());

        let r2 =
            resolve_shell_cd("Set-Location -Path deep; cargo test", &r1, &base).expect("sl deep");
        assert_eq!(r2, std::fs::canonicalize(&sub).unwrap());

        let r3 = resolve_shell_cd("cd", &r2, &base).expect("bare cd resets to workspace");
        assert_eq!(r3, base);

        assert!(resolve_shell_cd("cargo test --workspace", &base, &base).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
