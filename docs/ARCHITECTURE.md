# Architecture Overview

Mcx-Rust is organized as a 5-crate desktop Cargo workspace (plus the optional `mcx-android-ffi` JNI crate for the Android client) with a strict one-way dependency graph so that core agent logic and gateway networking remain completely decoupled from terminal rendering and OS-specific APIs.

## Crate Dependency Graph

```text
mcx-cli ──▶ mcx-tui ──▶ mcx-core ──▶ mcx-gw
   │           │
   └───────────┴──────▶ mcx-win (sole platform layer)
```

- **`mcx-gw`**: Reusable HTTP connection pool, SSE line parser, dual-protocol request/response adapter (`/chat/completions` and `/responses`), `reasoning_content` passthrough, and `Usage` / `cached_tokens` extraction. Zero UI or filesystem side effects.
- **`mcx-core`**: Strongly typed `Message` enum, agent execution loop (`agent.rs`), 3-tier `ApprovalGate` (`approval.rs` + `UiSink::request_approval`), configuration & session persistence, zero-allocation slash-command parser (`slash.rs`), application state (`state.rs`), undo stack (`undo.rs`), background job manager (`jobs.rs`), read-only parallel `subagent.rs`, optional JSONL call tracing (`trace.rs`), and the 15 tools under `tools/` (including the error-aware output shaper in `tools/shaper.rs` and the pure-`std` `code_outline` skeleton tool in `tools/outline.rs`), plus read-only `/doctor` diagnostics (`doctor.rs`).
- **`mcx-tui`**: Custom alt-screen viewport with line-level differential rendering (`viewport.rs`), streaming Markdown & adaptive table renderer (`markdown.rs`), CJK/ANSI display-width & escape sanitizer (`width.rs`), virtual character-screen test harness (`screen.rs`), single-owner event pump (`inputbus.rs`), multi-line composer (`composer.rs`), interactive filter picker (`choice.rs`), inline approval bar (`approval.rs`), 360ms `MX` empty-screen splash (`splash.rs`), and theme/OSC capability gating (`theme.rs`).
- **`mcx-win`**: The **only** crate permitted to contain `#[cfg(windows)]`. Provides native Win32 clipboard image/text access, console clock helpers, taskbar attention flash, and Windows process handling. Non-Windows targets compile clean stub implementations.
- **`mcx-cli`**: Argument parsing (`clap`), TTY vs. non-TTY pipe mode routing, lock-free panic terminal restoration hook, and the first-run configuration wizard (`wizard.rs`).

## Key Engineering Decisions

### 1. Platform Isolation (C4 Rule)
All Windows-specific APIs and `#[cfg(windows)]` gates stay strictly inside `mcx-win`. `mcx-core` and `mcx-gw` have zero dependency on `mcx-tui` or `mcx-win`, ensuring the core agent engine compiles and passes tests identically on Linux, macOS, and Windows.

### 2. KV-Cache Preservation
- Normal turns keep conversation history strictly **append-only**.
- Background job completion notices are prepended only to the newly appended user message rather than mutating prior turns.
- When context usage exceeds the high-water threshold, old tool outputs are folded in a single batch down to a low-water target so subsequent turns immediately regain a stable prefix.
- Supports `prompt_cache_key` and explicit cache-control hints with automatic 400-error downgrade for strict proxy gateways.

### 3. Parallel Read-Only Execution & Subagent
- Read-only tools (`read_file`, `read_many_files`, `list_files`, `search_files`, `code_outline`, `web_fetch`, and `subagent`) are batched and executed concurrently via `tokio::task::JoinSet`.
- `subagent` runs in-process with an isolated temporary message history and a hard-locked whitelist of 6 read-only tools—preventing write races and recursive spawning while returning concise findings to the parent turn.

### 4. Non-Blocking Shell Adoption
- Foreground shell commands that run past `yield_after_sec` (default 90s when no explicit `timeout_sec` is set) are seamlessly handed off to `JobManager::adopt` without killing the child process or dropping buffered output.
- Finished background jobs emit a one-time completion notice at the start of the next turn.

### 5. Differential Viewport & Self-Healing
- The bottom area keeps a constant height (dedicated tool status line + composer) to eliminate vertical jitter.
- Every frame diffs against the previously rendered screen buffer to prevent flicker during 75ms spinner updates.
- A full redraw runs every 10 seconds to self-heal any terminal width/font-metric drift.

### 6. Trait-Based Approval Gate (`Ask / YOLO`)
- `ApprovalGate` in `mcx-core` classifies every tool call deterministically into L0 (read-only, never prompts), L1 (in-workspace write, supports session `[A]` grant), L2 (shell / out-of-workspace write), or `HighRisk` (destructive shell patterns, never auto-approved by `[A]`).
- Both `mcx-tui` (inline clickable overlay via `PauseCancelGuard` + `inputbus` lease) and non-TTY/future desktop shells plug into `UiSink::request_approval`, with non-interactive pipe mode failing closed in `Ask` mode.
