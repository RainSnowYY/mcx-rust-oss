//! Core logic for MCX RUST: config, sessions, prompts, tools, undo, and agent loop.
//!
//! Must never depend on `mcx-tui` or `mcx-win` so all core logic can be tested on Linux.

pub mod agent;
pub mod approval;
pub mod commands;
pub mod config;
pub mod doctor;
pub mod jobs;
pub mod prompt;
pub mod protocol;
pub mod session;
pub mod slash;
pub mod state;
pub mod subagent;
pub mod tools;
pub mod trace;
pub mod undo;

pub use mcx_gw::{ContentPart, ImageUrlPart, Message, UserContent};

/// Minimal OS home directory (replaces the `dirs` crate on Windows/Unix).
pub fn home_dir() -> Option<std::path::PathBuf> {
    let non_empty =
        |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    non_empty("USERPROFILE")
        .or_else(|| non_empty("HOME"))
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
            let path = std::env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;
            let mut joined = drive;
            joined.push(path);
            Some(std::path::PathBuf::from(joined))
        })
}

pub const VERSION_STRING: &str = "MCX RUST";

pub fn gateway_crate_name() -> &'static str {
    mcx_gw::crate_name()
}

/// Acquire a `Mutex` guard even if a previous holder panicked (prevents cascading poison).
#[inline]
pub(crate) fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_string_matches_user_spec() {
        assert_eq!(VERSION_STRING, "MCX RUST");
        assert_eq!(gateway_crate_name(), "mcx-gw");
    }
}
