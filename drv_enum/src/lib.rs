//! # drv_enum — Windows kernel-driver enumeration with delta updates
//!
//! Headless, UI-agnostic. Single-allocation steady-state hot path,
//! `Arc<str>` per-module name caching, and direct NT syscalls through
//! `syscalls` (syscalls-rust). Designed to drive GUIs (`dear-imgui-custom-mod`),
//! CLI tools, daemons, and alternative-UI implementations off of one
//! shared enumeration core.
//!
//! ## Feature highlights
//!
//! * **Single Vec/tick on steady state** — `sys_buf`, `upsert_buf`,
//!   `removed_buf`, `names` all live on `Caches` with `mem::take` reuse.
//! * **`Arc<str>` name dedup** — module name ANSI → UTF-8 decode runs
//!   exactly once per module; subsequent ticks pay one atomic refcount bump.
//! * **`foldhash` string maps** — non-cryptographic, fast on short string keys.
//! * **Delta detection via `Option<prev>`** — `None` until first tick
//!   committed; replaces `first_tick: bool` with an idiomatic Rust pattern.
//! * **SCM join by basename** — no per-service `QueryServiceConfigW` calls;
//!   documented tradeoff in [`core`].
//! * **Periodic shrink-to-fit** — `sys_buf` shrinks back at every
//!   `CACHE_PRUNE_INTERVAL` ticks.
//! * **Cross-platform stub** — non-Windows targets compile but every
//!   enumeration call returns `Error::NotSupported`.
//!
//! ## Quick start
//!
//! ```rust,ignore
//! use drv_enum::DriverEnumerator;
//!
//! let mut enumerator = DriverEnumerator::new();
//! loop {
//!     let delta = enumerator.enumerate_delta()?;
//!     for d in &delta.upsert { println!("+ {} @ {:#x}", d.module_name, d.base_va); }
//!     for name in &delta.removed { println!("- {name}"); }
//!     std::thread::sleep(std::time::Duration::from_secs(2));
//! }
//! ```
//!
//! ## Module map
//!
//! | Module    | Visibility | Contents                                           |
//! |-----------|------------|----------------------------------------------------|
//! | [`types`] | public     | `DriverInfo`, `DriverDelta`, `DriverState`         |
//! | [`error`] | public     | `Error` enum (`#[non_exhaustive]`)                 |
//! | `core`    | public     | `DriverEnumerator` orchestrator + `Caches`         |
//! | `ntsys`   | private    | Windows-only NT FFI structs + syscall constants    |
//! | `scm`     | private    | Windows-only SCM enumeration helpers               |
//!
//! ## Lineage
//!
//! Extracted from `NX_DRV-MOD::engine::driver_enum` reference implementation,
//! restructured to mirror the `proc_enum` crate pattern for consistency
//! within `useful-lib`.

pub mod core;
pub mod error;
pub mod types;

#[cfg(windows)]
mod ntsys;
#[cfg(windows)]
mod privilege;
#[cfg(windows)]
mod scm;

pub use core::DriverEnumerator;
pub use error::Error;
pub use types::{DriverDelta, DriverInfo, DriverState};
