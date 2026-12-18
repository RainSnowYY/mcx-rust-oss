# Changelog

All notable changes to Mcx-Rust will be documented in this file.

## [3.7.0] - 2026-12-19

### Added
- **`code_outline` tool (15th)**: pure-`std` heuristic structural outline for Rust / Python / JS / TS / Go files or directories (`struct` / `enum` / `trait` / `impl` / `fn` / `class` / `def` / `interface` ...), honors `.gitignore`, skips `target` / `.git`, and caps output with a `max_chars` budget (plus `max_depth` / `max_files` for directory scans). Read-only (L0), parallel-safe, and whitelisted for `subagent`.
- **`/doctor` and `mcx --doctor`**: read-only self-check covering workspace instructions (`MCX.md` / `AGENTS.md`), config hit and legacy fallback status, gateway reachability (cancellable short-timeout probe), shell / `rg` availability, Computer Use mode, and session / context headroom — rendered as a Clear Frost checklist card.
- **Composer caret & selection**: mouse clicks place the caret precisely (CJK / Emoji double-width, soft wrap, horizontal scroll); keyboard selection (`Shift+arrows/Home/End`, `Ctrl+A`), selection-aware `Backspace` / `Delete`, and type/paste replacement of the selection.

### Changed
- **`PlatformHooks::shell_probe`** bridges Windows PowerShell / POSIX shell detection for `/doctor` without any platform code in `mcx-core`; `/doctor` is cancellable and never freezes the TUI.
- **`tools/shaper.rs`**: spillover `read_file` hints use forward-slash paths; **`tools/fs_tools.rs`** exposes `resolve_ripgrep` for reuse.
- **Docs**: README / README_EN (TUI screenshot, 15 tools, `/doctor`, v3.7 highlights), `AGENTS.md`, `docs/ARCHITECTURE.md`, and `docs/CODEBASE_MAP.md` synced to v3.7.0.

## [3.6.1] - 2026-12-18

### Fixed
- **UTF-8 slicing crash in `edit_file` reindentation**: removing a multi-byte indent prefix (e.g. full-width spaces `\u{3000}`) could slice inside a char and abort the process under `panic = "abort"`; byte counts now snap to a UTF-8 char boundary first.

### Changed (structure only — no behavior change)
- **`tools/edit.rs`**: `edit_file` / `write_file` arguments are now typed `Deserialize` structs (behind lenient adapters that keep the old argument-tolerant coercion); `plan_edits` split into `parse_edits` → `group_by_file` → `stage_file` → `apply_one_edit`; exact / trim-fuzzy / Unicode matchers merged into one projected matcher with whole-file normalization cached per stage; `lexical_normalize` shared by stamp & group keys; `find_closest_hint` split into candidate picking and diagnostic rendering; `write_file` delete branch reads the file once.
- **`agent.rs`**: `run_agent_turn` split into `prepare_turn` / `call_model_step` / `record_model_reply` / `ToolStep::run` (+ parallel & serial batch helpers) / `flush_pending`; parallel and serial tool tails unified in `ToolStep::finish_tool`; serial dispatch uses `match ToolName`; shared `parse_args` helpers; folding ratios, fan-out caps, retry budget and watchdog thresholds are named constants; inline semaphore-or-cancel `select!` extracted as `acquire_or_cancel`.
- **`AGENTS.md`**: delivery checklist now includes `cargo clippy --workspace --all-targets -- -D warnings`.

## [3.6.0] - 2026-12-18

### Added
- **`undo_history` tool (14th tool)**: `list` / `diff` / `restore` over `UndoStack` snapshots. `list` and `diff` are L0 read-only; `restore` always asks for confirmation, even in YOLO mode.
- **Keyless `web_fetch` web search**: pass `query` to `web_fetch` for DuckDuckGo / Bing HTML results (title, URL, snippet) with no search API key.
- **Error-aware output shaping (`tools/shaper.rs`)**: shell output is stripped of ANSI/OSC sequences, shaped to "head + error excerpt + tail" on failure, and spilled to a temp log file when oversized.
- **Real token anchors & optional trace (`trace.rs`)**: live token usage anchors in the status card; set `MCXR_TRACE_PATH` to emit a JSONL call trace (off by default).
- **Directory memory**: `/cd -` returns to the previous working directory (`last_cwd` / `prev_cwd` persisted across sessions).
- **Shift-free mouse drag-select**: `?1002h` drag mode selects across the screen (auto-scrolls past edges) and copies to the clipboard on release.
- **Workspace lints**: `[workspace.lints.clippy]` denies `unwrap_used`, `undocumented_unsafe_blocks`, `let_underscore_future` and `perf`; `cargo clippy --workspace --all-targets -- -D warnings` passes clean.

### Changed
- **Hash-free Clear Frost Markdown**: headings render without literal `#` markers; nested bold and inline code inside headings are supported.
- **Computer Use**: default `Ask` mode, new `double_click` / `wait_ms` actions.
- **`subagent`**: honors `subagent_effort` with a 120s timeout.
- **`search_files`**: `rg --no-config` with a round-robin match cap and per-file banner for noisy matches.
- **`edit_file`**: stale-mtime guard before applying fuzzy edits.
- **`shell`**: anti-hang fixes and watchdog decoupling so non-zero exits are reported instead of hanging.
- **KV-cache prompt split**: static prefix + dynamic session context suffix.
- Workspace version bumped from `0.1.0` to `3.6.0`; `tools/deploy.ps1` now defaults to `$env:CARGO_TARGET_DIR\release\mcx.exe` with a `target\release\mcx.exe` fallback.

## [3.5.0] - 2026-12-15

### Added
- **Native Win32 Computer Use (`computer`, P0+P1+P2)** & **`ask_user`**: Opt-in desktop GUI automation (GDI+ capture, DPI `0..1000` normalized coordinates, stealth clipboard paste, host self-protection, `/computer`) and interactive in-turn `ask_user` prompt with 15-min idle timeout.
- **Optional `shell: "bash"` & 90s auto-detach**: Switch to Git Bash on Windows for heredoc, multi-line scripts, and Unix pipes; default foreground auto-detach raised to 90s; `search_files` adds `files_only: true`.
- **Fast/lean tool guidance & semaphore-capped fan-out**: `prompt.rs` guides single-turn parallel read batching, dedicated read tools over `shell`, and right-sizing `update_plan`/`subagent`; `agent.rs` caps parallel fan-out (6 reads / 3 subagents) while preserving strict `tool_call_id` writeback order.
- **Dual-mode Android client (`mcx-android-ffi` + `android/`)** & **Single-tool emergency stop (`Ctrl+X` / `Ctrl+Shift+X`)** with native Win32 process-tree kill and TUI single-line sanitization.

### Added (2026-12-13)
- **Minimal 3-Tier Approval Gate (`ApprovalGate` + `UiSink::request_approval`)**: L0 read-only tools never prompt; L1 in-workspace edits support `[A] Session` auto-allow; L2 shell/external writes and high-risk commands always confirm in `Ask` mode (`--yolo`, `--approval <ask|yolo>`, `MCX_APPROVAL`, `/mode ask|yolo|save`); non-TTY pipe mode fails closed in `Ask` mode.
- **Strict CWD-only `<cwd>/AGENTS.md` loading**: Loaded right before `<cwd>/MCX.md` without walking parent/sub/global directories.
- **360ms Empty-Screen `MX` ①→②→③ Splash & TUI Polish**: Centered `MX` dual-blade/X/M opening animation (Unicode `▀▄█` half-block + pure-Rust Sixel encoder, skip on any key without losing input, 1-frame dismiss on first message); `× ✕ ✖ ✕` gradient spinner with English dry-humor status pool; `✦ Minimal Core, eXecution Refined. ✦` footer; left accent bar `▎` on user messages; flushed composer right edge; clickable SGR inline approval bar with `OSC 9;4` paused state and `OSC 8` URL/file hyperlinks.

### Fixed
- **Gateway (`mcx-gw`)**: Surface empty SSE streams, raw JSON error bodies, truncated streams, and `finish_reason == "length"` tool-call truncations as explicit errors; fix `await_with_idle_and_cancel` spurious/dropped-sender aborts and cancel retry backoff `sleep` + `fetch_url` body reads; scope 400 feature downgrade cache by `(base_url, model)` committed only after retry succeeds; cap streaming `tool_calls` index at 256.
- **Core (`mcx-core`)**: Namespace synthetic `tool_call_id`s per step and filter inline JSON tool extraction against `KNOWN_TOOLS`; canonical/normalized path grouping in `edit_file`; preserve `/undo` snapshots when `shell` auto-detaches to background; inject synthetic `ToolResult` on `subagent` `JoinError`; high-entropy session IDs + atomic temp+rename `save_session`; strict whitelist `parse_bool_env`; reset `undo_stack` on `/clear`/`/resume`/`/cd`; `/key` writes strictly to global config; guard `on_choice` bounds.
- **CLI / Platform (`mcx-cli`, `mcx-win`)**: Fail non-zero on nonexistent `-C <dir>`; fail fast in non-TTY pipe mode without an API key; POSIX process-group (`process_group(0)`) + `SIGKILL -pid` cleanup.
- **TUI (`mcx-tui`)**: Fix CJK panic in composer `@` Tab completion (unified char indices) and preserve directory prefix; strip untrusted CSI/OSC escape sequences via `strip_unsafe_ansi` across Markdown, notices, plans, diffs, and pickers.

## [0.1.0] - 2026-12-12

Initial open-source release of Mcx-Rust under GPL-3.0.

### Added
- **5-crate Rust workspace** (`mcx-gw`, `mcx-core`, `mcx-tui`, `mcx-win`, `mcx-cli`) compiling to a ~3 MB standalone release binary with zero runtime dependencies.
- **Dual-protocol streaming gateway** supporting `/chat/completions` and `/responses`, `reasoning_content` passthrough, `Usage` & `cached_tokens` tracking, and automatic parameter fallback.
- **KV-Cache friendly context management** with append-only turn history, batch folding on threshold, and cache-key / cache-control support.
- **11 atomic tools**: `read_file`, `read_many_files`, `list_files`, `search_files`, `edit_file` (multi-file atomic + indentation-tolerant matching), `write_file`, `view_image`, `web_fetch`, `shell`, `update_plan`, and parallel read-only `subagent`.
- **Non-blocking shell execution** with automatic 30s background adoption (`JobManager::adopt`) and one-shot completion notices.
- **Custom differential TUI** featuring streaming Markdown & adaptive tables, live line preview, `@` file completion, `/` interactive filter pickers, mid-turn steering, `Ctrl+C` cancellation, lock-free panic terminal restoration, and Windows Terminal OSC 9;4 / OSC 8 / TrueColor enhancements.
- **Session persistence & undo**: Full session save/resume (`/resume`), workspace edit rollback (`/undo`), skill loading (`/skill`), and first-run interactive setup wizard.
