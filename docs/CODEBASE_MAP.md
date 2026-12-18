# MCX-Rust Codebase Map (`mcx-rust-oss`)

> **Snapshot**: `2026-12-18` (**MCX v3.6.0**: `#`-free Frost Markdown, `/cd -` & `last_cwd`, keyless `web_fetch` search, `undo_history`, shell anti-hang + watchdog, `rg --no-config` + round-robin cap, `subagent` effort/120s timeout, `computer` `Ask` + `double_click`/`wait_ms`, `?1002h` no-Shift drag-select & auto-copy, `shaper.rs` output shaping, `trace.rs` JSONL trace, strict `[workspace.lints]`) · **6 Crates · ~33kL** (`3.08 MiB` Release, 183 tests)
> **Usage**: Read this map FIRST instead of scanning all 24k+ lines. Always `view_file` target lines before patching, check **§2 Coupling Chains**, and **after any feature/tool/prompt update, verify & sync `prompt.rs`, `tools/mod.rs`, `README*`, `AGENTS.md`, and this map** (keep map <= 18 KB).

## 1. Architecture & Hard Rules

```text
mcx-cli (~1.3kL, +serve.rs) ─▶ mcx-tui (~7.5kL) ─▶ mcx-core (~9.1kL, +protocol.rs) ─▶ mcx-gw (~2.3kL)
 │                               │                     ▲
 └───────────────────────────────┴──▶ mcx-win (~2.0kL) └── mcx-android-ffi/ ◀─ android/ (Kotlin M3)
                                      [sole #[cfg(windows)] crate]
```

- **C4 (Platform Isolation)**: ZERO `#[cfg(windows)]` outside `crates/mcx-win/`. `mcx-core`/`mcx-gw` have zero `mcx-tui`/`mcx-win` deps (`cargo test` passes identically on Linux/Windows).
- **C7 (Schema Parity)**: `mcx.json`, `~/.mcx/sessions/*.json`, `~/.mcx/state.json`, and tool schemas keep legacy field names verbatim (old `minicodex.json` / `~/.minicodex*` paths remain read fallbacks).
- **KV-Cache Append-Only**: Never mutate prior turns; prepend job notices only to the new user message; fold old tool outputs in one batch only above high-water mark.
- **Zero Heavy Deps**: No `syntect`/`tree-sitter`/`pulldown-cmark`/`dirs`; `regex` (`std`,`perf`,`unicode-case`,`unicode-perl`) and `clap` (`std`,`derive`,`help`,`usage`) stay trimmed in root `Cargo.toml`.

## 2. CRITICAL: Cross-File Coupling Chains (改 A 必查 B)

| Chain | Files & Exact Sync Points | Hidden Trap / Invariant |
|---|---|---|
| **A. Tools (5 files)** | `mcx-gw/types.rs` (`KNOWN_TOOLS`, 14 tools) · `mcx-core/tools/mod.rs` (`ToolName`, `tool_schemas`, `tool_schemas_for`, `execute_readonly_tool`, `execute_tool`) · `mcx-core/approval.rs` (`classify`, `check`) · `mcx-core/agent.rs` (`format_tool_label`, `run_ask_user_tool`, parallel batch) · `mcx-core/subagent.rs` (`subagent_schemas`) | Read-only tools share `tools::execute_readonly_tool()`. `computer` defaults to `Ask` on desktop (forced `Off` in `mcx-android-ffi`), injected ONLY via `tool_schemas_for(true)` when `computer_mode != Off`. `undo_history` (`list`/`diff` L0; `restore` ALWAYS prompts even in YOLO) & `ask_user` (L0) stay serial + subagent-disallowed. Omitting `KNOWN_TOOLS` breaks inline tool parsing. |
| **B. Slash Cmds (4 files)** | `mcx-core/slash.rs` (`SlashCmd`, `parse_slash`) · `mcx-core/state.rs` (`needs_cancel_guard`, `format_help_card`) · `mcx-core/commands.rs` · `mcx-tui/composer.rs` (`COMMANDS`) | **DEADLOCK**: Interactive picker commands (`/model`, `/resume`, `/cd`, `/effort`, `/mode`, `/computer`) MUST return `false` in `needs_cancel_guard()`, else `CancelGuard` holds `inputbus` lease and deadlocks `Choice::open`. |
| **C. InputBus & Modals (6 files)** | `inputbus.rs` (sole reader thread, `BUS`, `lease()`) · `cancel.rs` (`PENDING_GLOBAL`, `PauseCancelGuard`, `CancelGuard`) · `approval.rs` · `splash.rs` · `choice.rs` · `composer.rs` | Only ONE `Lease` at a time. `approval.rs` MUST call `PauseCancelGuard::acquire()` before `lease()`. `splash.rs` stashes keypress via `stash_pending()` for `composer` to drain via `take_pending()`. `main.rs` sets `input_active` during `read_line`. |
| **D. Viewport & Overlays (5 files)** | `viewport.rs` (`COMPOSER_ROWS=5`, `SPINNER_ROWS=1`, `BOTTOM_ROWS=6`, `overlay_choice`, `splash_rows`, `selection`, `render(false)` 60fps) · `composer.rs` · `approval.rs` · `choice.rs` · `main.rs` · `sink.rs` | `build_bottom`/`build_locked_bottom` MUST emit 5 rows. 75ms ticker skips `refresh_bottom` during overlays, ticks stream cursor & copy-flash, and flushes `dirty`. |
| **E. Config & CLI (4 files)** | `mcx-core/config.rs` (`FileConfig`, `CliOverrides`, `Config`, `load_config`) · `mcx-cli/main.rs` (`Cli`) · `mcx-cli/wizard.rs` · `mcx-core/session.rs` | Adding a config field requires syncing `FileConfig` (camelCase), `CliOverrides`, `Config`, and `Cli`. Home directory resolution shares `mcx_core::home_dir()`. |
| **F. Trait Bridges** | `UiSink` (`mcx-core/agent.rs`: incl. `on_reasoning_delta`) → `TuiSink` (`mcx-tui/sink.rs`) & `PlainSink` (`mcx-cli/main.rs`). `PlatformHooks` (`mcx-core/tools/mod.rs`) → `DefaultPosixPlatform` & `HostPlatform` (`mcx-win/lib.rs`). | Always give new `UiSink` methods a default body so pipe mode & test sinks don't break. |
| **G. Globals & Debug** | `mcx-gw/client.rs` (`SET` 400-downgrade cache, `CLIENT`) · `inputbus.rs` (`BUS`) · `cancel.rs` (`PENDING_GLOBAL`, `PAUSE_FOR_MODAL`) · Env: `MCX_DEBUG`, `MCX_DEBUG_FILE`. | `SET` caches `(base_url, model, opt)` 400 downgrades process-wide. |

## 3. Task-to-File Jump Table (精确跳转)

| Task | Primary Files & Symbols | Verify Coupling |
|---|---|---|
| Top-left mini logo | `mcx-tui/src/splash.rs` (`render_mini_mx_rows`, `15×8` grid, solid ice-blue) · `mcx-cli/src/main.rs` (4-row header) | `splash.rs` test asserts `mini.len() == 4` |
| Splash animation | `mcx-tui/src/splash.rs` (`rasterize_mx`, `play_splash`: 520ms settle / 1000ms / 25ms) | `main.rs` · `viewport.rs` (`splash_avail_height`, `resize`) |
| Reasoning breathing UI | `mcx-gw/src/client.rs` (`call_gateway_with_reasoning`) · `mcx-core/src/agent.rs` (`on_reasoning_delta`) · `mcx-tui/src/sink.rs` + `viewport.rs` | Single-cell breathing glyph; no token/time numbers |
| Composer / status bar / `/` | `mcx-tui/src/composer.rs` (`BottomInfo`, `build_bottom`: always-visible mode + 70%/88% color %) · `mcx-cli/src/main.rs` (`sync_bottom_info`) | `viewport.rs` (`COMPOSER_ROWS = 5`) |
| Clear Frost Markdown & Highlight | `mcx-tui/src/theme.rs` (17 Clear Frost semantic colors + xterm-256) · `mcx-tui/src/markdown.rs` (`MarkdownStream`, `highlight_code_line`, `inline_styled`, `preview_partial`) | `width.rs` (CJK/ANSI width) |
| Streaming Pacer & Breathing Cursor | `mcx-tui/src/sink.rs` (`StreamCore`, `StreamPump::run` Notify 16ms pacer, `finish_markdown_with`) · `mcx-tui/src/viewport.rs` (`set_stream_live`, `clear_stream_live`, `tick_stream_cursor`) · `mcx-cli/src/main.rs` (`pump_task`) | Must keep `if !burst && core.pending.is_empty()` and drain `pending` in `finish_markdown_with` |
| Approval rules / bar UI | `mcx-core/src/approval.rs` · `mcx-tui/src/approval.rs` (`prompt_inline_approval`) | `cancel.rs` (`PauseCancelGuard`) · `main.rs` ticker |
| `ask_user` popup (15 min idle timeout) | `mcx-core/src/agent.rs` (`AskUserOption`, `AskUserAnswer`, `UiSink::on_ask_user`, `run_ask_user_tool`) · `mcx-tui/src/choice.rs` (`open_with_timeout`, `prompt_ask_user`) · `mcx-tui/src/sink.rs` (`on_ask_user`) | `approval.rs` (L0) · `prompt.rs` (usage rule) · `cancel.rs` (`PauseCancelGuard`) |
| Overlay never covers transcript | `mcx-tui/src/viewport.rs` (`overlay_h`, `max_scroll`, `paint_now` body_h + overlay rows) | `choice.rs` / `approval.rs` / `splash.rs` overlay users · `screen.rs` frame assertions |
| Mouse drag-select & auto-copy | `mcx-tui/src/lib.rs` (`set_mouse_wheel` `?1000h+?1002h+?1006h`, `copy_to_clipboard`) · `inputbus.rs` (SGR `Drag`/`Up`) · `viewport.rs` (`TranscriptSelection`, `start/extend/scroll_with/finish_selection`, `highlight_ansi_range`) · `composer.rs` · `cancel.rs` · `mcx-win/src/lib.rs` (`set_clipboard_text`) | Bottom-right toggle & active overlays take click priority; OSC 52 fallback off Windows |
| Computer Use (P0+P1+P2) | `mcx-core/src/tools/computer.rs` (`run_computer_tool`, `ComputerSession`, 10 actions incl. `double_click`, `wait_ms`, `auto_screenshot`) · `mcx-win/src/computer.rs` (GDI+ capture, `EnumWindows`, `SendInput`, `Ctrl+Shift+X`) | `config.rs` defaults `Ask` (`mcx-android-ffi` forces `Off`); `approval.rs` (`HighRisk` keys) · `cancel.rs` · `sink.rs` folding |
| Agent loop / steer / trim | `mcx-core/src/agent.rs` (`TurnWatchdog`, `run_agent_turn`, `trim_old_tool_outputs`) | `commands.rs` · `cancel.rs` |
| Shell / bg jobs / snapshot | `mcx-core/src/tools/shell.rs` (`ShellKind`) · `mcx-core/src/jobs.rs` | `mcx-win/src/lib.rs` (`HostPlatform`, `bash_path`) |
| Edit / write / undo | `mcx-core/src/tools/edit.rs` · `mcx-core/src/undo.rs` | `fs_tools.rs` (`mtime_of`) |
| System prompt / skills | `mcx-core/src/prompt.rs` | `state.rs` (`refresh_system_prompt`) |
| Gateway HTTP / SSE / retry | `mcx-gw/src/client.rs` · `sse.rs` · `types.rs` | `types.rs` (`KNOWN_TOOLS`) |
| Windows keys / clipboard / icon | `mcx-win/src/lib.rs` · `mcx-cli/build.rs` | `inputbus.rs` (`WinConsoleReader`) |

## 4. File & Key-Symbol Index

### `crates/mcx-gw/` (~2.3kL)
- `lib.rs` (69L): Re-exports; `fetch_url`.
- `types.rs` (475L): `Message`, `KNOWN_TOOLS`, `ToolCall`, `Usage`, `GatewayRequestConfig`, `GatewayError`, `extract_inline_tool_calls`, `normalize_tool_calls`, `finalize_reply`.
- `sse.rs` (147L): `SseEvent`, `SseParser` (`push_bytes`, `finish`).
- `models.rs` (119L): `ModelInfo`, `parse_models_json`, `fetch_models`.
- `client.rs` (~1.6kL): `SET` (400-downgrade cache), `shared_client`, `wait_cancel`, `StreamDelta`, `call_gateway`, `call_gateway_with_reasoning` (`/chat/completions` & `/responses`, SSE, idle timeout, retry).

### `crates/mcx-core/` (~9.1kL)
- `lib.rs` (57L): Exports, `home_dir()` (`USERPROFILE` → `HOME` → `HOMEDRIVE+HOMEPATH`, zero `dirs` crate), `VERSION_STRING`, `lock_unpoison`.
- `config.rs` (~970L): `DEFAULT_*`, `ComputerMode` (default `Ask`), `FileConfig`, `CliOverrides`, `Config` (incl. `computer_mode`, `computer_deny_processes`, `subagent_model`, `subagent_effort`), `load_config`, `save_global_config`, `save_user_config`, `save_full_config`.
- `session.rs` (~425L): `LocalState` (incl. `last_cwd`, `prev_cwd`), `SessionMeta`, `SessionRecord`, `sanitize_messages_for_disk`, `save_session`, `list_saved_sessions`, `find_session_by_id_or_latest`.
- `prompt.rs` (~540L): `detect_model_family`, `load_layered_instructions`, `load_skills`, `load_skill_body`, `build_system_prompt` (KV-cache static prefix + `# Session Context` dynamic suffix with live `cwd`/`approval`/`computer_mode` truth), `estimate_tokens`.
- `slash.rs` (104L): `SlashCmd<'a>`, `parse_slash`, `strip_invisible`.
- `state.rs` (~620L): `AppState`, `LineAction`, `needs_cancel_guard`, `adopt_session`, `format_status_card`, `apply_workspace_switch`, `record_workspace_switch`, `resolve_cd_path`, `toggle_approval_mode`, `apply_model_switch`, `replayable`, `format_help_card`.
- `commands.rs` (1,015L): `AppState::handle_input_line*` (slash match incl. `/cd -`, `/copy`, `/mouse` + job notice prepend + `run_agent_turn`).
- `agent.rs` (~1.43kL): `AskUserOption`, `AskUserAnswer`, `UiSink`, `TurnWatchdog` (shell non-zero decoupled), `prune_old_images`, `strip_old_reasoning`, `filter_duplicate_tool_calls`, `trim_old_tool_outputs`, `format_tool_label`, `run_ask_user_tool`, `build_tool_batches`, `run_agent_turn`.
- `approval.rs` (~700L): `ApprovalMode`, `RiskLevel`, `ApprovalRequest`, `ApprovalDecision`, `ApprovalGate` (`classify` incl. L0 `ask_user`, `check`, independent `computer_mode`), `is_high_risk_command`, `is_high_risk_computer_keys`, `is_path_inside_workspace`.
- `subagent.rs` (~260L): `subagent_schemas`, `run_subagent_tool` (5 read-only tools via `execute_readonly_tool`, no recursion).
- `jobs.rs` (537L): `JobManager` (`spawn`, `adopt`, `drain_completed_notices`, `list`, `logs` [running PID/elapsed hint], `stop`, `stop_all`), `JobStatus` (`unwrap_or(-1)` -> `exited(unknown)`), `spawn_ring_reader`.
- `undo.rs` (296L): `UndoStack` (max 20 turns: `begin_turn`, `snapshot`, `restore_in_turn`, `format_last_diff`, `commit_turn`, `undo_last`).
- `tools/mod.rs` (~1.46kL): `ToolName` (14 tools, incl. `AskUser`, `UndoHistory`), `ToolResult`, `WindowInfo`, `CaptureMeta`, `MouseButton`, `MouseOp`, `PlatformHooks`, `DefaultPosixPlatform`, `middle_truncate`, `tool_schemas` (13 base), `tool_schemas_for` (14 w/ `computer`), `is_parallel_safe_tool`, `ToolContext`, `execute_readonly_tool`, `execute_tool`.
- `tools/computer.rs` (~1.16kL): `ComputerSession`, `BUILTIN_DENY_PROCESSES`, `computer_tool_schema`, `resolve_physical_point`, `match_window`, `format_visible_windows_brief`, `format_computer_label`, `run_computer_tool` (10 actions incl. `double_click`, `wait_ms`, `auto_screenshot`).
- `tools/edit.rs` (~910L): `mtime_of`, `plan_edits` (4-level fuzzy + reindent + conditional stale-mtime fuzzy guard), `apply_edit_plan`, `edit_file_tool`, `write_file_tool` (post-write byte-length check).
- `tools/fs_tools.rs` (~790L): `glob_to_regex`, `read_file_tool`, `read_many_files_tool`, `list_files_tool`, `search_files_tool` (`rg --no-config`, >200 match per-file banner + round-robin sampling, `files_only: true`), `load_image_data_url`, `extract_prompt_image_paths`, `view_image_tool`.
- `tools/shell.rs` (561L): `clean_shell_text`, `is_dangerous_command`, `writes_to_disk`, `resolve_shell_cd`, `collect_shell_snapshot_targets`, `run_shell`, `run_shell_with_yield`.
- `tools/web.rs` (~230L): `web_fetch_tool` (browser headers, 2 cancel-aware retries, newline-preserving `strip_html` + entity decode, keyless DuckDuckGo/Bing HTML search via `query`).
- `tools/shaper.rs` (~370L): `clean_shell_text`, `is_error_line`, `ShapedOutput` (head+error-excerpt+tail shaping + spillover log).
- `trace.rs` (~120L): `enabled`, `record_gateway`, `ToolTrace`, `record_tool` — optional `MCXR_TRACE_PATH` JSONL trace (off by default).

### `crates/mcx-tui/` (~7.5kL)
- `lib.rs` (118L): `enter_raw_mode`, `leave_raw_mode`, `restore_terminal` (lock-free panic safe), `set_taskbar_progress`, `lock_unpoison`, `drain_input`, `set_mouse_wheel`, `terminal_size`, re-exports `StreamPump`.
- `inputbus.rs` (883L): `InputEvent`, `BUS`, `PasteAssembler`, `start_pump`, `Lease`, `try_lease`/`lease_wait`/`lease`, `take_ctrl_c`, `drain`.
- `viewport.rs` (~1.2kL): `COMPOSER_ROWS=5`, `BOTTOM_ROWS=6`, `TextPos`, `TranscriptSelection`, `Viewport` (`open`/`close`, `resize`, `set_live_line`, `set_stream_live`, `tick_stream_cursor`, `ingest`, `scroll_by`, `start/extend/scroll_with/finish_selection`, `extract_selected_text`, `flash_copy_notice`, `highlight_ansi_range`, `begin_busy`/`tick_busy`/`end_busy`, `reasoning_preview`, `overlay_h`, `render` [diff + 16ms 60fps + 10s self-heal]), `SharedSink`.
- `composer.rs` (~1.1kL): `LineOutcome`, `BottomInfo`, `History`, `COMMANDS`, `Buf`, `build_bottom` (composable right badges + always-visible mode + 70%/88% color %), `refresh_bottom`, `render_user_message*`, `read_line`.
- `cancel.rs` (~385L): `PENDING_GLOBAL`, `PauseCancelGuard`, `stash_pending`/`take_pending`, `CancelGuard` (`start`, `start_with_steer`, bridges `mcx_win::global_tool_cancel_gen()` → `tool_skip_tx`).
- `approval.rs` (649L): `prompt_inline_approval` (overlay bar, `1/2/3/4`, mouse hitboxes, IME shortcuts).
- `choice.rs` (~695L): `ChoiceOutcome`, `Choice::open` (live-filtered overlay picker), `Choice::open_or_input` (list + direct paste/drag path input + `Ctrl+V` for `/cd`), `Choice::open_with_timeout` (optional idle timeout), `prompt_ask_user` (options + custom free-text, 15 min idle timeout), `prompt_free_text_overlay`.
- `splash.rs` (~540L): `X_POLY`/`M_POLY`/`SLASH_1`/`SLASH_2`/`M_TRACE`, `rasterize_mx`, `render_halfblock_rows` (solid ice-blue), `encode_sixel`, `render_mini_mx_rows` (`15×8` hand-crafted solid ice-blue), `build_splash_rows`, `play_splash` (520ms full settle / 1000ms / 25ms).
- `sink.rs` (770L): `StreamCore`, `StreamPump` (`run` via `tokio::sync::Notify` zero-idle-poll 16ms adaptive burst pacer), `TuiSink` impl `UiSink` (ordered burst queuing, `finish_markdown_with` safe pending drain, breathing reasoning preview, consecutive `computer` single-line folding, diffs, plans, choice, `on_ask_user`, approval).
- `markdown.rs` (1,230L): `MarkdownStream` (`in_code`, `preview_partial`, `line`, `flush`), Clear Frost H1/H2/H3, `[x]/[ ]` tasks, `~~strike~~`, numbered lists, blockquote bar, adaptive tables (`hairline` + `h2`), `inline`/`inline_styled`, pure-Rust 11-lang `highlight_code_line` (incl. Python f-string prefix & `{var}` interpolation).
- `theme.rs` (298L): Clear Frost 17 semantic TrueColor + xterm-256 helpers (`h1`–`hairline`), `format_directory`, `format_tokens`, `supports_truecolor`, `gradient_text*`, `shimmer_text`, `osc8_*_link`.
- `width.rs` (464L): `strip_ansi`, `strip_unsafe_ansi`, `sanitize_single_line`, `sanitize_single_line_ansi`, `char_width`, `display_width`, `truncate_display`, `truncate_ansi_keep` (both unconditionally sanitize single-line/controls), `wrap_line` (expands tabs to 4 spaces & strips stray controls).
- `replay.rs` (133L): `replay` (400L/msg, 2000L budget).
- `screen.rs` (366L): Virtual terminal `Screen` for headless frame assertions.

### `crates/mcx-win/` (~2.0kL) & `crates/mcx-cli/` (~1.3kL)
- `mcx-win/lib.rs` (~1.46kL): `is_windows_platform`, `init_computer_runtime`, `global_tool_cancel_gen`, `ensure_global_cancel_hotkey`, `WinKey`/`WinInputEvent`/`SurrogateAssembler`, `mod win32`, `HostPlatform` impl `PlatformHooks` (UTF-8 no-BOM PowerShell + `chcp 65001` + `PYTHONUTF8`/`PYTHONIOENCODING`).
- `mcx-win/computer.rs` (~720L, `#[cfg(windows)]`): Per-Monitor V2 DPI, `SelfGuard`, `Ctrl+Shift+X` global hotkey thread, pure GDI `BitBlt` + dynamic `gdiplus.dll` Bicubic JPEG/PNG `capture_region`, `list_windows`, `focus_window`, `foreground_window`, `get_clipboard_text`, `send_mouse`, `send_keys`, `send_unicode_text`.
- `mcx-cli/main.rs` (999L): `Cli` (incl. `--computer`, `--serve`), `PlainSink`, `main` (`init_computer_runtime`), `sync_bottom_info`, `update_window_title`, `run_tui` (4-row header, raw mode + panic hook, `play_splash`, `StreamPump::run` task + 75ms ticker, clean abort on exit).
- `mcx-cli/serve.rs`: Remote HTTP + SSE server (`--serve --bind 0.0.0.0:3426`, Bearer Token auth, `/api/v1/health|status|sessions|events`, compatible with MCX Mobile PC Remote).
- `mcx-cli/wizard.rs` (165L): `WizardOutcome`, `run_first_run_wizard`.
- `mcx-cli/build.rs` (51L): Embeds `assets/mcx-solid.ico` via MinGW `windres`.
- `mcx-cli/tests/cli_safety.rs` (68L): CLI safety / non-TTY tests.
