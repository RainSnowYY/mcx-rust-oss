//! Per-turn file snapshot stack (`/undo` up to 20 turns).

use std::fs;
use std::path::{Path, PathBuf};

const MAX_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
enum Prior {
    Absent,
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
struct SnapshotEntry {
    file: PathBuf,
    prior: Prior,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoResult {
    pub ok: bool,
    pub count: usize,
    pub files: Vec<String>,
}

#[derive(Debug)]
pub struct UndoStack {
    limit: usize,
    turns: Vec<Vec<SnapshotEntry>>,
    current: Option<Vec<SnapshotEntry>>,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new(20)
    }
}

impl UndoStack {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            turns: Vec::new(),
            current: None,
        }
    }

    pub fn depth(&self) -> usize {
        self.turns.len()
    }

    pub fn current_count(&self) -> usize {
        self.current.as_ref().map_or(0, Vec::len)
    }

    fn format_batch_files(batch: &[SnapshotEntry], cwd: &Path) -> String {
        batch
            .iter()
            .map(|item| {
                let rel = item
                    .file
                    .strip_prefix(cwd)
                    .unwrap_or(&item.file)
                    .to_string_lossy()
                    .replace('\\', "/");
                let tag = match item.prior {
                    Prior::Absent => "new",
                    Prior::Bytes(_) => "mod",
                };
                format!("{}({})", rel, tag)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Read-only summary of uncommitted current-turn snapshots + recent completed turns
    /// (newest first) for `undo_history`.
    pub fn format_history(&self, cwd: &Path) -> String {
        let cur_batch = self.current.as_deref().filter(|b| !b.is_empty());
        if cur_batch.is_none() && self.turns.is_empty() {
            return format!("当前没有可回滚的快照记录（0/{} 轮）。", self.limit);
        }
        let mut out = String::new();
        if let Some(batch) = cur_batch {
            out.push_str(&format!(
                "本轮未提交改动（当前优先回滚对象）：{} 个文件：{}\n",
                batch.len(),
                Self::format_batch_files(batch, cwd)
            ));
        }
        if !self.turns.is_empty() {
            out.push_str(&format!(
                "历史已完成轮次（共 {}/{} 轮，最新在前）：\n",
                self.turns.len(),
                self.limit
            ));
            for (idx, batch) in self.turns.iter().rev().enumerate() {
                let label = if idx == 0 {
                    "上一已完成轮".to_string()
                } else {
                    format!("前第 {} 轮", idx + 1)
                };
                out.push_str(&format!(
                    "  {}. [{}] {} 个文件：{}\n",
                    idx + 1,
                    label,
                    batch.len(),
                    Self::format_batch_files(batch, cwd)
                ));
            }
        }
        out.trim_end().to_string()
    }

    pub fn begin_turn(&mut self) {
        self.current = Some(Vec::new());
    }

    pub fn snapshot(&mut self, abs_path: &Path) {
        let Some(curr) = self.current.as_mut() else {
            return;
        };
        if curr.iter().any(|s| s.file == abs_path) {
            return;
        }
        if abs_path.is_file() {
            if let Ok(meta) = fs::metadata(abs_path) {
                if meta.len() > MAX_SNAPSHOT_BYTES {
                    return;
                }
            }
            if let Ok(bytes) = fs::read(abs_path) {
                curr.push(SnapshotEntry {
                    file: abs_path.to_path_buf(),
                    prior: Prior::Bytes(bytes),
                });
            }
        } else {
            curr.push(SnapshotEntry {
                file: abs_path.to_path_buf(),
                prior: Prior::Absent,
            });
        }
    }

    /// Restore a single file from the active turn's snapshot (used for multi-file atomic rollback).
    pub fn restore_in_turn(&self, abs_path: &Path) {
        let Some(curr) = self.current.as_ref() else {
            return;
        };
        if let Some(entry) = curr.iter().find(|s| s.file == abs_path) {
            Self::restore_entry(entry);
        }
    }

    fn restore_entry(item: &SnapshotEntry) {
        match &item.prior {
            Prior::Bytes(bytes) => {
                if let Some(parent) = item.file.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&item.file, bytes);
            }
            Prior::Absent => {
                if item.file.exists() {
                    let _ = fs::remove_file(&item.file);
                }
            }
        }
    }

    pub fn has_snapshot(&self, abs_path: &Path) -> bool {
        self.current
            .as_ref()
            .is_some_and(|curr| curr.iter().any(|s| s.file == abs_path))
    }

    /// Remove pre-snapshots from the active turn if the file still exists with identical bytes.
    pub fn prune_unchanged(&mut self, candidates: &[PathBuf]) {
        let Some(curr) = self.current.as_mut() else {
            return;
        };
        curr.retain(|entry| {
            if !candidates.contains(&entry.file) {
                return true;
            }
            match &entry.prior {
                Prior::Absent => entry.file.exists(),
                Prior::Bytes(before) => match fs::read(&entry.file) {
                    Ok(after) => before != &after,
                    Err(_) => true,
                },
            }
        });
    }

    /// Human-readable line diff of the most recent active (uncommitted) or completed turn
    /// against current disk state.
    pub fn format_last_diff(&self, cwd: &Path) -> String {
        let (title, batch) = match self.current.as_deref().filter(|b| !b.is_empty()) {
            Some(cur) => ("\n >_ Current Turn Diff (uncommitted /undo snapshot vs disk)\n", cur),
            None => match self.turns.last() {
                Some(last) => ("\n >_ Last Turn Diff (/undo snapshot vs disk)\n", last.as_slice()),
                None => return " ● No snapshotted changes yet.\n".to_string(),
            },
        };
        let mut out = String::from(title);
        for item in batch {
            let rel = item
                .file
                .strip_prefix(cwd)
                .unwrap_or(&item.file)
                .to_string_lossy()
                .replace('\\', "/");
            let (existed, before) = match &item.prior {
                Prior::Bytes(b) => (true, String::from_utf8_lossy(b).into_owned()),
                Prior::Absent => (false, String::new()),
            };
            let after_opt = fs::read(&item.file)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            match (existed, after_opt) {
                (false, Some(after)) => {
                    let n = after.lines().count();
                    out.push_str(&format!("   + {} (new file, {} lines)\n", rel, n));
                }
                (true, None) => {
                    let n = before.lines().count();
                    out.push_str(&format!("   - {} (deleted, was {} lines)\n", rel, n));
                }
                (true, Some(after)) => {
                    let bl: Vec<&str> = before.lines().collect();
                    let al: Vec<&str> = after.lines().collect();
                    if bl == al {
                        out.push_str(&format!("   · {} (unchanged)\n", rel));
                        continue;
                    }
                    let mut p = 0;
                    while p < bl.len() && p < al.len() && bl[p] == al[p] {
                        p += 1;
                    }
                    let mut s = 0;
                    while s < bl.len().saturating_sub(p)
                        && s < al.len().saturating_sub(p)
                        && bl[bl.len() - 1 - s] == al[al.len() - 1 - s]
                    {
                        s += 1;
                    }
                    let rem = &bl[p..bl.len() - s];
                    let add = &al[p..al.len() - s];
                    out.push_str(&format!(
                        "   ~ {} (L{}: -{} / +{} lines)\n",
                        rel,
                        p + 1,
                        rem.len(),
                        add.len()
                    ));
                    for line in rem.iter().take(12) {
                        out.push_str(&format!("     - {}\n", line));
                    }
                    if rem.len() > 12 {
                        out.push_str(&format!("     - ... ({} more removed)\n", rem.len() - 12));
                    }
                    for line in add.iter().take(12) {
                        out.push_str(&format!("     + {}\n", line));
                    }
                    if add.len() > 12 {
                        out.push_str(&format!("     + ... ({} more added)\n", add.len() - 12));
                    }
                }
                (false, None) => {}
            }
        }
        out
    }

    pub fn commit_turn(&mut self) -> usize {
        let Some(curr) = self.current.take() else {
            return 0;
        };
        let count = curr.len();
        if count > 0 {
            self.turns.push(curr);
            if self.turns.len() > self.limit {
                self.turns.remove(0);
            }
        }
        count
    }

    pub fn undo_last(&mut self) -> UndoResult {
        let Some(batch) = self.turns.pop() else {
            return UndoResult {
                ok: false,
                count: 0,
                files: Vec::new(),
            };
        };
        Self::restore_batch(batch)
    }

    /// Roll back uncommitted changes in the active turn if any exist; otherwise roll back
    /// the latest completed turn. Returns `(UndoResult, restored_current_turn, restored_paths)`.
    pub fn undo_current_or_last(&mut self) -> (UndoResult, bool, Vec<PathBuf>) {
        if let Some(cur) = self.current.as_mut() {
            if !cur.is_empty() {
                let batch = std::mem::take(cur);
                let paths: Vec<PathBuf> = batch.iter().map(|b| b.file.clone()).collect();
                return (Self::restore_batch(batch), true, paths);
            }
        }
        let Some(batch) = self.turns.pop() else {
            return (
                UndoResult {
                    ok: false,
                    count: 0,
                    files: Vec::new(),
                },
                false,
                Vec::new(),
            );
        };
        let paths: Vec<PathBuf> = batch.iter().map(|b| b.file.clone()).collect();
        (Self::restore_batch(batch), false, paths)
    }

    fn restore_batch(batch: Vec<SnapshotEntry>) -> UndoResult {
        if batch.is_empty() {
            return UndoResult {
                ok: false,
                count: 0,
                files: Vec::new(),
            };
        }
        for item in batch.iter().rev() {
            Self::restore_entry(item);
        }
        let files = batch
            .iter()
            .map(|b| {
                b.file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        UndoResult {
            ok: true,
            count: batch.len(),
            files,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_last_diff_reports_added_modified_and_deleted_files() {
        let dir = std::env::temp_dir().join(format!("mcx-undo-diff-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mod_file = dir.join("mod.txt");
        let del_file = dir.join("del.txt");
        let new_file = dir.join("new.txt");
        fs::write(&mod_file, "line1\nold\nline3\n").unwrap();
        fs::write(&del_file, "bye1\nbye2\n").unwrap();

        let mut stack = UndoStack::new(5);
        assert!(stack
            .format_last_diff(&dir)
            .contains("No snapshotted changes"));

        stack.begin_turn();
        stack.snapshot(&mod_file);
        stack.snapshot(&del_file);
        stack.snapshot(&new_file);

        fs::write(&mod_file, "line1\nnewA\nnewB\nline3\n").unwrap();
        fs::remove_file(&del_file).unwrap();
        fs::write(&new_file, "fresh\n").unwrap();
        assert_eq!(stack.commit_turn(), 3);

        let diff = stack.format_last_diff(&dir);
        assert!(
            diff.contains("~ mod.txt (L2: -1 / +2 lines)"),
            "diff:\n{diff}"
        );
        assert!(
            diff.contains("- del.txt (deleted, was 2 lines)"),
            "diff:\n{diff}"
        );
        assert!(
            diff.contains("+ new.txt (new file, 1 lines)"),
            "diff:\n{diff}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_current_or_last_restores_uncommitted_turn_before_previous_turn() {
        let dir = std::env::temp_dir().join(format!("mcx-undo-cur-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let prev_file = dir.join("prev.txt");
        let cur_file = dir.join("cur.txt");
        fs::write(&prev_file, "v1\n").unwrap();
        fs::write(&cur_file, "good\n").unwrap();

        let mut stack = UndoStack::new(5);
        // Turn 1 (completed & committed)
        stack.begin_turn();
        stack.snapshot(&prev_file);
        fs::write(&prev_file, "v2-good\n").unwrap();
        assert_eq!(stack.commit_turn(), 1);

        // Turn 2 (in progress, uncommitted)
        stack.begin_turn();
        stack.snapshot(&cur_file);
        fs::write(&cur_file, "broken\n").unwrap();

        let hist = stack.format_history(&dir);
        assert!(hist.contains("本轮未提交改动"), "{hist}");
        assert!(hist.contains("cur.txt(mod)"), "{hist}");
        assert!(hist.contains("prev.txt(mod)"), "{hist}");
        assert!(stack.format_last_diff(&dir).contains("Current Turn Diff"));

        // First restore must roll back Turn 2 (current), leaving Turn 1 intact!
        let (r1, was_cur1, _) = stack.undo_current_or_last();
        assert!(r1.ok && was_cur1);
        assert_eq!(fs::read_to_string(&cur_file).unwrap(), "good\n");
        assert_eq!(fs::read_to_string(&prev_file).unwrap(), "v2-good\n");

        // Second restore now rolls back Turn 1 (previous completed turn)
        let (r2, was_cur2, _) = stack.undo_current_or_last();
        assert!(r2.ok && !was_cur2);
        assert_eq!(fs::read_to_string(&prev_file).unwrap(), "v1\n");

        let _ = fs::remove_dir_all(&dir);
    }
}
