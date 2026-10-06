//! # drv_enum — Windows kernel-driver enumeration with delta updates
//!
//! Headless, UI-agnostic. Single-syscall steady-state hot path,
//! `Arc<str>` per-module name caching, and direct NT syscalls through
//! `syscalls` (syscalls-rust). Designed to drive GUIs, CLI tools,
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
//!   capacity across ticks.
//! * **Aligned syscall buffer** — backed by `Vec<u64>` so a
//!   `&RTL_PROCESS_MODULE_INFORMATION` reference over it is well-aligned
//!   (avoids the technical UB the previous `Vec<u8>` layout carried).
//! * **Shared strings** — canonical module names and unchanged image
//!   paths share Arc allocations; the bounded parser still decodes each
//!   NT snapshot and SCM builds a fresh service snapshot.
//! * **`foldhash` string maps** — non-cryptographic, fast on short keys.
//! * **Delta detection via `Option<prev>` + `spare_prev`** — two-map
//!   swap avoids the per-tick `HashSet<&Arc<str>>` the previous version
//!   built for removal detection.
//! * **SCM join by basename** — no per-service `QueryServiceConfigW`
//!   calls; documented tradeoff in [`enumerator`].
//! * **Bounds-checked module walk** — every entry's `offset_to_file_name`
//!   is validated against the 256-byte path buffer; kernel `NumberOfModules`
//!   is validated against the actual byte length. Malformed responses
//!   produce [`Error::MalformedBuffer`] rather than UB.
//! * **Cross-platform stub** — non-Windows targets and Windows on ARM64
//!   (no `syscalls-rust` stubs) compile against a stub that returns
//!   [`Error::NotSupported`] from every enumeration call.
//!
//! ## Quick start
//!
//! ```no_run
//! use drv_enum::DriverEnumerator;
//! # fn main() -> Result<(), drv_enum::Error> {
//!
//! let mut enumerator = DriverEnumerator::new();
//! loop {
//!     let delta = enumerator.enumerate_delta()?;
//!     for d in &delta.upsert { println!("+ {} @ {:#x}", d.module_name, d.base_va); }
//!     for name in &delta.removed { println!("- {name}"); }
//!     std::thread::sleep(std::time::Duration::from_secs(2));
//! }
//! # }
//! ```
//!
//! ## Module map
//!
//! | Module        | Visibility | Contents                                        |
//! |---------------|------------|-------------------------------------------------|
//! | [`types`]     | public     | `DriverInfo`, `DriverDelta`, `DriverState`      |
//! | [`error`]     | public     | `Error` enum (`#[non_exhaustive]`)              |
//! | `enumerator`  | public     | `DriverEnumerator` orchestrator + `Caches`      |
//! | `nt`          | private    | Windows-only NT FFI structs + syscall constants |
//! | `scm`         | private    | Windows-only SCM enumeration helpers            |
//! | `privilege`   | private    | Windows-only `SeDebugPrivilege` adjustment      |

pub mod enumerator;
pub mod error;
pub mod types;

/// Совместимый путь прежнего публичного модуля; новые потребители
/// используют `enumerator` или реэкспорты в корне крейта.
pub use enumerator as core;

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod nt;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod privilege;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod scm;

pub use enumerator::DriverEnumerator;
pub use error::Error;
pub use types::{DriverDelta, DriverInfo, DriverState};
