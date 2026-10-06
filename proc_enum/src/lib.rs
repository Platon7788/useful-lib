//! # proc_enum — Windows process enumeration with delta updates
//!
//! Headless, UI-agnostic. Single-syscall steady-state hot path,
//! `Arc<str>` per-(PID, create_time) name caching, and direct NT syscalls
//! through `syscalls` (syscalls-rust). Designed to drive GUIs, CLI tools,
//! daemons, and alternative-UI implementations off of one shared
//! enumeration core.
//!
//! ## Feature highlights
//!
//! * **Single syscall/tick in steady state** — the probe/fill dance is
//!   replaced by a "fill and retry on `STATUS_INFO_LENGTH_MISMATCH`" loop
//!   that halves kernel work on the hot path.
//! * **Reused allocations** — `enumerate_into` / `enumerate_delta_into`
//!   let the caller pass the output vectors back in, keeping their
//!   capacity across ticks. The by-value variants exist for one-shot use.
//! * **Aligned syscall buffer** — backed by `Vec<u64>` so a
//!   `&SYSTEM_PROCESS_INFORMATION` reference over it is well-aligned
//!   (avoids the technical UB the previous `Vec<u8>` layout carried).
//! * **PID-reuse-safe caching** — name / bitness caches are keyed by
//!   `(pid, create_time)`. When Windows recycles a PID within a tick,
//!   the cache invalidates automatically instead of returning stale data.
//! * **`Arc<str>` name dedup** — image-name UTF-16 → UTF-8 decode runs
//!   exactly once per `(pid, create_time)`; subsequent ticks pay one
//!   atomic refcount bump.
//! * **`foldhash` u32 maps** — non-cryptographic hashing for PID keys.
//! * **Bounds-checked linked-list walk** — every `NextEntryOffset` step
//!   is validated against the record header, and each record's thread
//!   array is clamped to that record's slot (not to the whole buffer).
//!   Malformed responses produce [`Error::MalformedBuffer`] rather than UB.
//! * **Cross-platform stub** — non-Windows targets and Windows on ARM64
//!   (no `syscalls-rust` stubs) compile against a stub that returns
//!   [`Error::NotSupported`] from every enumeration call.
//!
//! ## Quick start
//!
//! ```no_run
//! use proc_enum::ProcessEnumerator;
//! # fn main() -> Result<(), proc_enum::Error> {
//!
//! let mut enumerator = ProcessEnumerator::new();
//! loop {
//!     let delta = enumerator.enumerate_delta()?;
//!     for p in &delta.upsert { println!("+ {} {}", p.pid, p.name); }
//!     for pid in &delta.removed { println!("- {pid}"); }
//!     std::thread::sleep(std::time::Duration::from_secs(1));
//! }
//! # }
//! ```
//!
//! ## Module map
//!
//! | Module        | Visibility | Contents                                        |
//! |---------------|------------|-------------------------------------------------|
//! | [`types`]     | public     | `ProcessInfo`, `ProcessDelta`, `ProcStatus`     |
//! | [`error`]     | public     | `Error` enum (`#[non_exhaustive]`)              |
//! | `enumerator`  | public     | `ProcessEnumerator` orchestrator + `Caches`     |
//! | `nt`          | private    | Windows-only NT FFI structs + syscall constants |

pub mod enumerator;
pub mod error;
pub mod types;

/// Совместимый путь прежнего публичного модуля; новые потребители
/// используют `enumerator` или реэкспорты в корне крейта.
pub use enumerator as core;

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod nt;

pub use enumerator::ProcessEnumerator;
pub use error::Error;
pub use types::{ProcStatus, ProcessDelta, ProcessInfo};
