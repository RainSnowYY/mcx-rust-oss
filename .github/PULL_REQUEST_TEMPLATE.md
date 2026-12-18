## What & why

<!-- One or two sentences: what does this PR change, and what problem does it solve? -->

## Checklist

- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes
- [ ] `cargo test --workspace` passes
- [ ] `cargo build --release` succeeds
- [ ] No `#[cfg(windows)]` outside `crates/mcx-win` (C4 platform isolation)
- [ ] Docs updated if user-facing behavior changed (`README.md`, `README_EN.md`, `CHANGELOG.md`, `docs/CODEBASE_MAP.md`)

## Notes for reviewers

<!-- Trade-offs, follow-ups, screenshots of TUI changes — anything non-obvious. -->
