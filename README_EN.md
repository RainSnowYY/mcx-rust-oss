# Mcx-Rust

> *Minimal Core, eXecution Refined.* — A lightweight, portable, single-binary terminal coding agent written in Rust.

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/RainSnowYY/mcx-rust-oss?label=release&color=orange)](https://github.com/RainSnowYY/mcx-rust-oss/releases)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-dea584?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Single Binary](https://img.shields.io/badge/binary-~3%20MB-2ea44f)](https://github.com/RainSnowYY/mcx-rust-oss/releases/latest)
[![Build MCX Mobile APK](https://github.com/RainSnowYY/mcx-rust-oss/actions/workflows/android-apk.yml/badge.svg)](https://github.com/RainSnowYY/mcx-rust-oss/actions/workflows/android-apk.yml)

[中文文档](README.md) | [Architecture](docs/ARCHITECTURE.md) | [Changelog](CHANGELOG.md) | [Contributing](CONTRIBUTING.md)

**Mcx-Rust** (`mcx` / `mcxr`) is a minimalist CLI coding agent built in pure Rust. It compiles down to a **~3 MB standalone binary** with zero runtime dependencies (no Node.js, no Python, no external DLLs). Drop it onto a USB drive, launch it anywhere, and connect it to any OpenAI-compatible Chat Completions or Responses API gateway (DeepSeek, GLM, Qwen, Kimi, Claude, GPT, etc.).

> Current version **v3.7.0** — grab `mcx-windows-x86_64.exe` from [Releases](https://github.com/RainSnowYY/mcx-rust-oss/releases/latest) and run it without building.

![Mcx-Rust TUI screenshot](docs/assets/tui.png)

### Architecture at a glance

```mermaid
flowchart LR
    CLI["mcx-cli<br/>entry · TTY/pipe routing · wizard · serve.rs"]
    TUI["mcx-tui<br/>differential viewport · Markdown · input bus · modals"]
    CORE["mcx-core<br/>agent loop · 15 tools · approvals · undo · subagent"]
    GW["mcx-gw<br/>HTTP pool · SSE · chat/completions + responses"]
    WIN["mcx-win<br/>sole platform layer: Win32 CUA · hotkeys · clipboard"]
    AND["mcx-android-ffi + android/<br/>JNI bridge · Kotlin dual-mode app"]
    API(("Any OpenAI-compatible gateway<br/>DeepSeek · GLM · Qwen · Claude · GPT · OpenRouter"))

    CLI --> TUI --> CORE --> GW --> API
    CLI --> WIN
    TUI --> WIN
    CORE --> WIN
    AND --> CORE
    AND --> WIN
```

> Note: the in-depth docs under `docs/` (`ARCHITECTURE.md`, `CODEBASE_MAP.md`, `MCX.md`) and the TUI strings are currently written in Chinese. The README, CHANGELOG and CONTRIBUTING files are available in English.

## Highlights

- **Tiny Single Binary**: 5 focused desktop crates (plus optional Android JNI bridge), zero C/C++ build-time dependencies, built with `opt-level = "z"`, `lto = "fat"`, and `strip = true` (~3 MB desktop release executable).
- **Dual-Protocol Gateway**: Supports streaming SSE for both `/chat/completions` and `/responses`, native `reasoning_content` passthrough, graceful parameter fallback for diverse proxy gateways, and live `Usage` / `cached_tokens` hit-rate reporting.
- **KV-Cache Friendly Context Management**: Keeps conversation history append-only during normal turns so prefixes stay hot; folds old tool outputs in a single batch once crossing threshold instead of mutating history every step.
- **15 Focused Atomic Tools (14 built-in + opt-in Computer Use)**:
  - Read & search: `read_file`, `read_many_files`, `list_files`, `search_files` (`rg` content search + `files_only: true` fast filename lookup, pure-Rust fallback), `code_outline` (pure-`std` zero-dependency structural skeleton for Rust / Python / JS / TS / Go files or directories, honoring `.gitignore` with a `max_chars` budget)
  - Atomic edits & history: `edit_file` (multi-file atomic apply + indentation-tolerant matching + precise line diagnostics), `write_file`, `undo_history` (`list` / `diff` / `restore` over undo snapshots; `restore` always requires confirmation even in YOLO mode)
  - Vision & web: `view_image` (paths, screen capture, and clipboard images), `web_fetch` (page fetch plus **keyless** DuckDuckGo / Bing search via `query`)
  - Execution & interaction: `shell` (Windows PowerShell default or `shell: "bash"` for Git Bash heredoc/multi-line scripts; non-blocking 90s auto-background adoption + completion notices; error-aware output shaping with ANSI cleanup, error excerpts, head/tail truncation and a spillover log), `update_plan`, `ask_user` (in-turn choice/free-text prompt)
  - Parallel read-only exploration: `subagent` (6 read-only tools, semaphore-capped parallel fan-out with strict `tool_call_id` writeback order)
  - Native desktop control (opt-in): `computer` (Win32 GDI+ capture, normalized DPI coordinates, stealth clipboard paste, host self-protection, process denylist via `/computer`)
- **Custom Differential TUI**: Alt-screen line-diff renderer with 60fps coalescing and 10-second full self-healing redraws; Clear Frost Markdown headings rendered without literal `#`, streaming tables, `@` file completion, `/` filter pickers, mid-turn steering, Shift-free cross-screen mouse drag-select with copy-on-release, `Ctrl+X` / global `Ctrl+Shift+X` single-tool emergency stop, and `Ctrl+C` turn abort. The composer supports mouse-click caret placement (CJK / Emoji double-width and soft-wrap aware) plus selection editing (`Shift+arrows/Home/End`, `Ctrl+A`, type-to-replace, delete-selection), and `/doctor` runs a read-only self-check over workspace instructions, config fallback, gateway latency, tools and context headroom.
- **Strict Platform Isolation**: Every `#[cfg(windows)]` block is confined to `mcx-win`. On Windows Terminal, it enables OSC 9;4 taskbar progress indicators, OSC 8 clickable file paths, TrueColor shimmer, and sub-millisecond Win32 clipboard access—degrading cleanly on legacy consoles.

### What's new in v3.5 → v3.6

- **Hash-free Markdown headings**: Clear Frost headings no longer print literal `#` markers; nested bold and inline code inside headings are supported
- **Shift-free drag-select**: Press and drag anywhere (auto-scrolls past viewport edges), release to copy to the clipboard
- **Directory memory**: `/cd -` toggles between the current and previous directory (persisted as `last_cwd`)
- **Keyless `web_fetch` search**: `query` hits DuckDuckGo / Bing HTML directly, no search API key required
- **Real token anchors & output shaping**: status card shows live usage anchors; `shell` output is shaped into head + error excerpt + tail with a spillover log
- **Strict workspace lints**: `[workspace.lints]` denies `unwrap_used`, `undocumented_unsafe_blocks`, `let_underscore_future`, and `perf` — `cargo clippy --workspace --all-targets -- -D warnings` is clean
- **Optional tracing**: set `MCXR_TRACE_PATH` to emit a JSONL call trace (off by default)

### What's new in v3.6 → v3.7

- **`code_outline` tool**: pure-`std`, zero-dependency structural skeleton for Rust / Python / JS / TS / Go files or directories (honors `.gitignore`, skips `target`/`.git`, `max_chars` budget); wired into parallel read-only batches and the `subagent` whitelist (15 tools total)
- **`/doctor` and `mcx --doctor`**: read-only diagnostics for workspace instructions, config hit/fallback, cancellable short-timeout gateway reachability, shell / `rg` availability, computer mode, and context headroom — rendered as a Clear Frost checklist
- **Composer mouse caret & selection**: click to place the caret (CJK / Emoji double-width, soft-wrap, horizontal scroll aware); `Shift+arrows/Home/End` and `Ctrl+A` selections; delete or replace selected text directly
- **Polish**: `shaper.rs` spillover log hints now use forward-slash paths; `fs_tools` reuses `resolve_ripgrep`; `/doctor` probes are cancellable and never freeze the TUI

## Philosophy & Non-Goals

Mcx-Rust follows a strict restraint rule: *"if 10 lines work, never write 50."* The following are intentional non-goals:

- **Lightweight 3-tier approval (no heavy sandbox)**: L0 read-only auto-pass, L1 session-allowable edits, L2 shell/external confirmation with instant `/mode ask|yolo` switching, `UndoStack` / `undo_history`, and `Ctrl+X` stop.
- **No MCP, plugin runtime, vector DB, or complex multi-agent orchestration**: Keeps the tool surface tight at 15 predictable atomic tools.
- **No heavy TUI framework or C/C++ `-sys` build chains**: Preserves fast builds and single-file portability.

## Quick Start

### Build from Source

Requires Rust 1.80+ (edition 2021):

```bash
git clone https://github.com/RainSnowYY/mcx-rust-oss.git
cd mcx-rust-oss
cargo build --release
cargo test --workspace
```

The release binary is generated at `target/release/mcx` (`target\release\mcx.exe` on Windows).

### First Run & Configuration

Run `./mcx`. If no global config exists or it has no `apiKey`, an interactive setup wizard prompts for your Base URL, API Key, and model selection.

Configuration lookup order (first match wins):

1. `<cwd>/mcx.json` (legacy name `minicodex.json`; read-only whitelist fields so untrusted repos cannot hijack the gateway URL)
2. `<exe dir>/mcx.json` (portable mode, travels with the USB drive)
3. `~/.mcx/mcx.json` (default global config; `/key` and friends write here)
4. `~/.minicodex/minicodex.json` (legacy fallback)

Sessions live in `~/.mcx/sessions/` and local state in `~/.mcx/state.json`:

```json
{
  "baseUrl": "https://api.example.com/v1",
  "apiKey": "your-api-key",
  "model": "deepseek-chat",
  "apiMode": "chat",
  "stream": true
}
```

Pipe mode is also supported for non-TTY scripts:

```bash
echo "Summarize this repository structure" | ./mcx
```

## Slash Commands

- `/help` or `?` — Show commands and shortcuts
- `/status` — Inspect model, context usage, token stats, and cache hit rate
- `/doctor` — Read-only self-check: workspace instructions, config fallback, gateway latency, shell/`rg`, context headroom
- `/model [name]` — Filter and switch models
- `/effort [level]` — Adjust reasoning effort
- `/mode [ask|yolo]` — Switch approval mode (`Ask` / `YOLO`)
- `/computer [off|ask|yolo]` — Toggle and configure desktop Computer Use
- `/resume [session]` — Search and resume previous sessions
- `/compact` / `/clear` — Compact context or start a fresh session
- `/diff` / `/undo` — Inspect workspace changes or roll back the last edit batch
- `/jobs` — Manage background shell tasks
- `/cd [dir]` — Change working directory; `/cd -` returns to the previous one
- `/skill [name]` — Load local `SKILL.md` skills
- `/key` / `/copy` / `/mouse` — Update API key, copy last reply, or toggle mouse wheel scrolling
- `!<cmd>` — Run a local shell command directly
- `/exit` or `/quit` — Exit

## Workspace Layout

```text
crates/
├── mcx-gw/          # HTTP pool, SSE parser, dual-protocol gateway client, usage tracking
├── mcx-core/        # Agent loop, 15 tools, approvals, subagent, jobs, undo, protocol.rs
├── mcx-tui/         # Alt-screen differential viewport, streaming Markdown, composer, input bus
├── mcx-win/         # Sole platform crate isolating all #[cfg(windows)] and Win32 CUA/hotkeys
├── mcx-cli/         # CLI entrypoint, TTY/pipe routing, setup wizard, remote server (serve.rs)
└── mcx-android-ffi/ # Android Phone Local JNI bridge
android/             # Kotlin + Jetpack Compose dual-mode mobile client
docs/
├── ARCHITECTURE.md      # Architecture and key design constraints
├── CODEBASE_MAP.md      # Codebase map (read before editing)
├── MCX.md               # Project-level behavior contract (loaded as workspace instructions)
└── ANDROID_APK_GUIDE.md # Android APK build guide
tools/
├── deploy.ps1  # Windows hot-swap deploy script (never kills the running process)
└── tui-send.ps1
```

## License

Licensed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) for the full text.
