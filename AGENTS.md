# AGENTS.md — MCX Repository Guardrails

> Read this before editing any file in `mcx-rust-oss`. Keep changes minimal, scoped, and verified.

## 1. Architecture Map (1 Brain + 3 Thin Shells)

| Path | Role | Scope Rule |
| :--- | :--- | :--- |
| `crates/mcx-gw/` | OpenAI-compatible HTTP/SSE gateway client & message types | Shared by PC & Android |
| `crates/mcx-core/` | Single source of truth: agent loop, 14 tools (13 built-in + opt-in `computer`), sessions, approvals, `protocol.rs` (`McxEvent`) | Shared by PC & Android |
| `crates/mcx-tui/` | Desktop terminal UI (alt-screen viewport, composer, splash, diff, cancel guard) | Desktop only |
| `crates/mcx-win/` | Windows-specific Computer Use & global hotkey (`Ctrl+Shift+X`) | **ONLY** place allowed to use `#[cfg(windows)]` |
| `crates/mcx-cli/` | Desktop entry (`main.rs`), setup wizard, and remote server (`serve.rs` HTTP + SSE) | Desktop only |
| `crates/mcx-android-ffi/` | `cdylib` + `rlib` JNI bridge (`libmcx_android_ffi.so`) for Android Phone Local mode | Android local engine; `ComputerMode::Off` |
| `android/` | Kotlin + Jetpack Compose Material 3 dual-mode App (`Phone Local` + `PC Remote`) | Android UI shell |
| `.github/workflows/android-apk.yml` | CI cross-compile (`aarch64-linux-android` + `cargo-ndk` + Gradle) → `mcx-mobile-arm64.apk` | CI/CD |

## 2. Hard Invariants (NEVER Violate)

1. **Strict Scope & Minimal Diff**: Only modify files explicitly requested by the task. Never refactor, reformat, or "clean up" unrelated files.
2. **C4 Platform Isolation**: Zero `#[cfg(windows)]` outside `crates/mcx-win/`. Never add `mcx-tui` or `mcx-win` as dependencies of `mcx-core` or `mcx-android-ffi`.
3. **Dual-Mode Protocol Alignment**: Any change to `McxEvent` in `crates/mcx-core/src/protocol.rs` or HTTP routes in `serve.rs` must stay aligned with `android/.../model/Models.kt` and `transport/McxTransport.kt`.
4. **JNI 1-to-1 Alignment**: Every `external fun` in `android/.../engine/NativeBridge.kt` must have a matching `#[no_mangle] pub extern "system" fn Java_com_mcx_mobile_engine_NativeBridge_<name>` in `crates/mcx-android-ffi/src/lib.rs`.
5. **GitHub Actions Safety**: Never reference `secrets.*` directly inside a step-level `if:` expression in `.github/workflows/*.yml`; pass via `env:` and check inside `run:`.
6. **Branch Hygiene**: Work on a feature branch (`feat/...` or `fix/...`). Never force-push or push unverified changes directly to `main`.

## 3. Mandatory Verification Before Delivery

Run these commands after any Rust change and confirm **0 errors, 0 warnings**:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p mcx-android-ffi
```

Before touching `NativeBridge.kt` or `crates/mcx-android-ffi/src/lib.rs`, verify symbol alignment:

```bash
diff -u \
  <(grep -oE 'external fun [a-zA-Z0-9_]+' android/app/src/main/java/com/mcx/mobile/engine/NativeBridge.kt | awk '{print $3}' | sort) \
  <(grep -oE 'Java_com_mcx_mobile_engine_NativeBridge_[a-zA-Z0-9_]+' crates/mcx-android-ffi/src/lib.rs | sed 's/Java_com_mcx_mobile_engine_NativeBridge_//' | sort)
```
