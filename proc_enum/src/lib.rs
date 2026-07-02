//! # proc_enum — Windows process enumeration with delta updates
//!
//! Headless, UI-agnostic. Single-allocation steady-state hot path,
//! `Arc<str>` per-PID name caching, and direct NT syscalls through
//! `syscalls` (syscalls-rust). Designed to drive GUIs (`dear-imgui-custom-mod`),
//! CLI tools, daemons, and alternative-UI implementations off of one
//! shared enumeration core.
//!
//! ## Feature highlights
//!
//! * **Single Vec/tick on steady state** — `live_pids`, `current_pids`,
//!   `upsert_buf`, `removed_buf`, `sys_buf`, `bits`, `names` all live
//!   on `Caches` with `mem::take` reuse.
//! * **`Arc<str>` name dedup** — image name UTF-16 → UTF-8 decode runs
//!   exactly once per PID; subsequent ticks pay one atomic refcount bump.
//! * **`foldhash` u32 maps** — non-cryptographic, ~5× faster than the
//!   stdlib SipHash on PID keys.
//! * **Delta detection via `Option<prev>`** — `None` until first tick
//!   committed; replaces the upstream `first_tick: bool` with an
//!   idiomatic Rust pattern that makes intent self-documenting.
//! * **Iteration-cap defence** — linked-list walk bails with
//!   [`Error::KernelLinkedListLoop`] if the kernel buffer's
//!   `NextEntryOffset` chain produces a cycle.
//! * **Periodic shrink-to-fit** — `sys_buf` shrinks back at every
//!   `CACHE_PRUNE_INTERVAL` ticks if it's grown well past steady-state.
//! * **Cross-platform stub** — non-Windows targets compile (the API
//!   exists) but every enumeration call returns `Error::NotSupported`.
//!
//! ## Quick start
//!
//! ```rust,ignore
//! use proc_enum::ProcessEnumerator;
//!
//! let mut enumerator = ProcessEnumerator::new();
//! loop {
//!     let delta = enumerator.enumerate_delta()?;
//!     for p in &delta.upsert { println!("+ {} {}", p.pid, p.name); }
//!     for pid in &delta.removed { println!("- {pid}"); }
//!     std::thread::sleep(std::time::Duration::from_secs(1));
//! }
//! ```
//!
//! ## Module map
//!
//! | Module    | Visibility | Contents                                           |
//! |-----------|------------|----------------------------------------------------|
//! | [`types`] | public     | `ProcessInfo`, `ProcessDelta`, `ProcStatus`        |
//! | [`error`] | public     | `Error` enum (`#[non_exhaustive]`)                 |
//! | `core`    | public     | `ProcessEnumerator` orchestrator + `Caches`        |
//! | `ntsys`   | private    | Windows-only NT FFI structs + syscall constants    |
//!
//! ## Lineage
//!
//! Originally part of `dear_imgui_custom_mod::proc_mon` (commit history
//! pre-extraction). The widget that consumes this crate's data lives
//! there; the enumeration core was lifted to `useful-lib/proc_enum` so
//! Vex0r's domain layer no longer carries any UI dependency.

pub mod core;
pub mod error;
pub mod types;

#[cfg(windows)]
mod ntsys;

pub use core::ProcessEnumerator;
pub use error::Error;
pub use types::{ProcStatus, ProcessDelta, ProcessInfo};
