# Contributing to Mcx-Rust

Thank you for your interest in contributing to Mcx-Rust. Before opening a pull request, please review the project's core constraints so your changes fit cleanly with the codebase.

## Design Guardrails

1. **Keep it minimal**: Prefer 10 clear lines over 50 lines of abstraction. Avoid deep trait hierarchies or unnecessary indirection.
2. **Respect platform isolation (C4)**: All `#[cfg(windows)]` code must live exclusively inside `crates/mcx-win`. Do not introduce OS-specific blocks into `mcx-core`, `mcx-gw`, or `mcx-tui`.
3. **Zero C/C++ build dependencies**: Do not add crates whose `build.rs` invokes a C/C++ compiler (such as `openssl-sys` or `git2`). The workspace must remain buildable as a small (~3 MB) standalone binary.
4. **Preserve session & config compatibility**: Changes to `~/.mcx/mcx.json`, `~/.mcx/sessions/`, or `~/.mcx/state.json` JSON formats must remain backward compatible with existing user files (legacy `~/.minicodex*` paths stay supported as read fallbacks).
5. **Respect non-goals**: Please open an issue before proposing major scope expansions (such as MCP, plugin systems, or sandboxing).

## Local Development & Verification

Before submitting a PR, ensure all workspace checks pass cleanly with zero warnings:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
```

> Formatting: run `cargo fmt` on the files you touch, but the full workspace is not currently fmt-enforced as a merge gate.

For TUI changes:
- Add deterministic layout assertions using the virtual screen harness in `crates/mcx-tui/src/screen.rs` where applicable.
- Ensure any Windows Terminal / TrueColor / OSC sequences degrade cleanly on plain consoles without leaking escape garbage.

## License

By contributing to Mcx-Rust, you agree that your contributions will be licensed under the **GNU General Public License v3.0 (GPL-3.0)** as specified in [LICENSE](LICENSE).
