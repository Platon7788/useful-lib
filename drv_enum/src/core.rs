//! `DriverEnumerator` — orchestrator that drives one tick of the
//! enumeration pipeline.
//!
//! ```text
//!   query_buffer ──► parse_modules ──► scm_join ──► commit_snapshot
//!        │                │               │               │
//!        │                └──► name_dedup  └──► state_map  └──► prev = current
//!        └──► (every CACHE_PRUNE_INTERVAL ticks) maybe_shrink_buf
//! ```
//!
//! Windows-specific FFI is fully isolated in [`crate::ntsys`] and
//! [`crate::scm`]; this file contains only orchestration + caching logic.
//!
//! # SCM join strategy
//!
//! We join by **case-insensitive basename match**: strip `.sys` from the
//! module name, lowercase it, and look it up in the SCM snapshot keyed by
//! `service_name.to_lowercase()`. This is correct for >99 % of real drivers
//! and avoids N extra `QueryServiceConfigW` round-trips per tick. Drivers
//! whose service name differs from the filename stem (rare third-party
//! drivers, e.g. `PRProt` → `active64.sys`) appear with
//! `service_name = None` and `state = Running` — an acceptable miss. See
//! [`crate::scm`] for the full tradeoff discussion.

use crate::error::Error;
use crate::types::{DriverDelta, DriverInfo, DriverState};
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(windows)]
use crate::ntsys::{
    NtQuerySystemInformation, PVOID, RTL_PROCESS_MODULE_INFORMATION, STATUS_INFO_LENGTH_MISMATCH,
    SYSTEM_MODULE_INFORMATION_CLASS, ULONG,
};
#[cfg(windows)]
use crate::scm::ScmSnapshot;

// ─── Tunables (`pub(crate)` so `error::Display` can format limits) ──────────

/// Maximum allowed size for the syscall buffer (16 MiB). The loaded-module
/// list on a typical Windows system is ~50–200 drivers; even 1000 modules
/// × 296 bytes = ~290 KiB. 16 MiB is an extremely generous cap that guards
/// against unbounded memory growth without ever being hit in practice.
pub(crate) const SYS_BUF_MAX: usize = 16 * 1024 * 1024;

/// Same as [`SYS_BUF_MAX`] but in mebibytes — used by `error::Display`
/// to keep `mod error` self-contained.
pub(crate) const SYS_BUF_MAX_MIB: usize = SYS_BUF_MAX / (1024 * 1024);

/// Hard upper bound on the parsed module count. The module array is flat
/// (not a linked list), so this guards the bounds check after the count
/// field is read, not a cycle.
pub(crate) const LINKED_LIST_MAX_ITERATIONS: usize = 65_536;

/// Prune the name cache every N ticks. At 2 Hz polling this is a
/// 30-second amortisation window — small enough that unloaded-module names
/// don't accumulate forever.
const CACHE_PRUNE_INTERVAL: u32 = 15;

/// Buffer-shrink threshold: at prune time, if `sys_buf.len()` is more than
/// `needed_now × this factor`, shrink it to `needed_now × 2`.
const SYS_BUF_SHRINK_RATIO: usize = 4;

/// Initial capacities (generous for a loaded-module list).
const INITIAL_DRV_CAP: usize = 256;
const INITIAL_BUF_CAP: usize = 256 * 1024; // 256 KiB — covers ~870 modules
const INITIAL_DELTA_CAP: usize = 32;

// ─── Fast non-cryptographic maps ─────────────────────────────────────────────

/// `HashMap` with `foldhash::fast::FixedState` — non-cryptographic,
/// faster than stdlib SipHash on short string keys.
type FxMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;

#[inline]
fn fx_map_with_cap<K, V>(cap: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(cap, foldhash::fast::FixedState::default())
}

// ─── Caches (cross-tick memoisation) ─────────────────────────────────────────

/// Cross-tick state for [`DriverEnumerator`]. Owns every reusable
/// allocation so the steady-state hot path produces minimal heap activity.
struct Caches {
    /// Reusable syscall buffer. Grows on demand up to [`SYS_BUF_MAX`];
    /// pruning step at every [`CACHE_PRUNE_INTERVAL`] ticks shrinks it
    /// back if it's oversized vs the current working set.
    sys_buf: Vec<u8>,

    /// `module_name_lowercase` → `Arc<str>` (canonical casing preserved).
    /// Deduplicates ANSI→UTF-8 decodes: first sighting allocates, every
    /// subsequent tick is `Arc::clone`.
    names: FxMap<String, Arc<str>>,

    /// Previous tick's `module_name` → `(base_va, state, service_name_is_some)`.
    /// `None` until the first tick is committed — the `None` state tells
    /// `enumerate_delta` to return a full snapshot rather than a diff.
    prev: Option<FxMap<Arc<str>, (u64, DriverState, bool)>>,

    /// Tick counter for prune cadence. Wraps harmlessly at `u32::MAX`.
    tick: u32,

    /// Reusable upsert buffer — `mem::take`'d into [`DriverDelta::upsert`].
    upsert_buf: Vec<DriverInfo>,

    /// Reusable removed buffer — `mem::take`'d into [`DriverDelta::removed`].
    removed_buf: Vec<Arc<str>>,
}

impl Caches {
    fn new() -> Self {
        Self {
            sys_buf: Vec::with_capacity(INITIAL_BUF_CAP),
            names: fx_map_with_cap(INITIAL_DRV_CAP),
            prev: None,
            tick: 0,
            upsert_buf: Vec::with_capacity(INITIAL_DELTA_CAP),
            removed_buf: Vec::with_capacity(INITIAL_DELTA_CAP),
        }
    }

    fn clear(&mut self) {
        self.names.clear();
        self.prev = None;
        // `tick` retained — see proc_enum::Caches::clear rationale.
    }

    fn prune(&mut self, needed_now: usize) {
        let cap = self.sys_buf.len();
        if needed_now > 0 && cap > needed_now.saturating_mul(SYS_BUF_SHRINK_RATIO) {
            let new_cap = needed_now.saturating_mul(2);
            self.sys_buf.truncate(new_cap);
            self.sys_buf.shrink_to_fit();
        }
        // Name cache prune: retain only entries still in the prev snapshot.
        // Drivers rarely unload, so the map stays small — this is just a
        // safety valve for long-running daemons.
        if let Some(ref prev) = self.prev {
            self.names
                .retain(|k, _| prev.keys().any(|arc_key| arc_key.to_lowercase() == *k));
        }
    }
}

// ─── Public type ──────────────────────────────────────────────────────────────

/// Driver enumerator with delta support.
///
/// Call [`enumerate`](Self::enumerate) for a full snapshot, or
/// [`enumerate_delta`](Self::enumerate_delta) for incremental updates.
/// Single-threaded: every method takes `&mut self`. `Send` is auto-derived
/// (no thread-pinned state) so the enumerator can be moved between threads.
pub struct DriverEnumerator {
    caches: Caches,
}

impl Default for DriverEnumerator {
    fn default() -> Self {
        Self::new()
    }
}

impl DriverEnumerator {
    /// Create a fresh enumerator. The first call to `enumerate*` will
    /// pay the cold-start cost of populating the name cache.
    ///
    /// Side effect on Windows: enables `SeDebugPrivilege` on the
    /// current process token. Without this Windows ≥ 8.1 returns
    /// `ImageBase = 0` for every kernel module from
    /// `NtQuerySystemInformation(SystemModuleInformation)` — even
    /// for elevated processes. Silent failure on hardened tokens
    /// (non-admin, AppContainer) — base addresses will show as `0`
    /// and the host UI can surface a hint. The adjustment is
    /// idempotent so re-creating an enumerator is harmless.
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            // Best-effort: the return value is ignored on purpose —
            // we'd rather hand the caller zeroed addresses than panic
            // (e.g. when running under a hardened CI account).
            let _ = crate::privilege::enable_se_debug();
        }
        Self {
            caches: Caches::new(),
        }
    }

    /// Drop every cache entry — resets state without releasing buffer memory.
    pub fn clear_cache(&mut self) {
        self.caches.clear();
    }

    /// Number of distinct module names currently held in the name cache.
    pub fn cache_size(&self) -> usize {
        self.caches.names.len()
    }
}

// ─── Windows-only enumeration core ────────────────────────────────────────────

#[cfg(windows)]
impl DriverEnumerator {
    /// Full snapshot — every currently-loaded kernel driver.
    pub fn enumerate(&mut self) -> Result<Vec<DriverInfo>, Error> {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        let current = self.query_all_drivers()?;
        self.commit_snapshot(&current);
        Ok(current)
    }

    /// Incremental update. First call after `new()` (or after `clear_cache`)
    /// returns every loaded driver in `upsert` and an empty `removed` —
    /// equivalent to a full snapshot. Subsequent calls return only drivers
    /// that are new, unloaded, or whose state / service_name changed.
    pub fn enumerate_delta(&mut self) -> Result<DriverDelta, Error> {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        let current = self.query_all_drivers()?;

        // First tick or post-clear: synthesise a full-snapshot delta.
        if self.caches.prev.is_none() {
            let total = current.len();
            self.commit_snapshot(&current);
            return Ok(DriverDelta {
                upsert: current,
                removed: Vec::new(),
                total,
            });
        }

        self.compute_delta(current)
    }

    // ── Internal ─────────────────────────────────────────────────────────────

    fn commit_snapshot(&mut self, current: &[DriverInfo]) {
        let mut prev = self
            .caches
            .prev
            .take()
            .unwrap_or_else(|| fx_map_with_cap(current.len().max(INITIAL_DRV_CAP)));
        prev.clear();
        for d in current {
            prev.insert(
                Arc::clone(&d.module_name),
                (d.base_va, d.state, d.service_name.is_some()),
            );
        }
        self.caches.prev = Some(prev);
    }

    fn compute_delta(&mut self, current: Vec<DriverInfo>) -> Result<DriverDelta, Error> {
        // `prev` is guaranteed `Some` by the caller (`enumerate_delta` checks
        // `is_none()` and returns a full-snapshot delta before reaching here).
        // If somehow it is `None`, treat it as a first-tick full snapshot.
        let Some(prev) = self.caches.prev.as_ref() else {
            let total = current.len();
            self.commit_snapshot(&current);
            return Ok(DriverDelta {
                upsert: current,
                removed: Vec::new(),
                total,
            });
        };

        // Upsert: new or changed drivers.
        let upsert = &mut self.caches.upsert_buf;
        upsert.clear();
        for d in &current {
            match prev.get(&d.module_name) {
                None => upsert.push(d.clone()),
                Some(&(prev_va, prev_state, prev_svc)) => {
                    if d.base_va != prev_va
                        || d.state != prev_state
                        || d.service_name.is_some() != prev_svc
                    {
                        upsert.push(d.clone());
                    }
                }
            }
        }

        // Removed: names in prev not in current.
        let cur_names: std::collections::HashSet<&Arc<str>> =
            current.iter().map(|d| &d.module_name).collect();
        let removed = &mut self.caches.removed_buf;
        removed.clear();
        for key in prev.keys() {
            if !cur_names.contains(key) {
                removed.push(Arc::clone(key));
            }
        }

        let total = current.len();
        self.commit_snapshot(&current);

        Ok(DriverDelta {
            upsert: std::mem::take(&mut self.caches.upsert_buf),
            removed: std::mem::take(&mut self.caches.removed_buf),
            total,
        })
    }

    /// Issue the two-step `NtQuerySystemInformation` dance, parse the
    /// returned flat array, join with SCM state, and return a `Vec<DriverInfo>`.
    fn query_all_drivers(&mut self) -> Result<Vec<DriverInfo>, Error> {
        // ── Step 1: probe required buffer length ──────────────────────────
        let needed = self.probe_required_size()?;

        // ── Step 2: ensure capacity ───────────────────────────────────────
        if self.caches.sys_buf.len() < needed {
            self.caches.sys_buf.resize(needed, 0);
        }

        // ── Step 3: real query ────────────────────────────────────────────
        let buf_len = self.fill_buffer()?;

        // ── Step 4: parse flat array ──────────────────────────────────────
        let modules = self.parse_modules(buf_len)?;

        // ── Step 5: SCM join (best-effort; missing SCM → orphan fallback) ─
        let scm = ScmSnapshot::build().ok();
        let result = self.join_with_scm(modules, scm.as_ref());

        // ── Step 6: periodic prune + buffer shrink ────────────────────────
        if self.caches.tick.is_multiple_of(CACHE_PRUNE_INTERVAL) {
            self.caches.prune(buf_len);
        }

        Ok(result)
    }

    fn probe_required_size(&mut self) -> Result<usize, Error> {
        let mut return_length: ULONG = 0;
        // SAFETY: `NtQuerySystemInformation` is documented to accept a null
        // buffer with size 0 to query the required length; it writes only
        // `*return_length`. No reads from our address space occur.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_MODULE_INFORMATION_CLASS,
                core::ptr::null_mut(),
                0,
                &mut return_length,
            )
        };
        if status != STATUS_INFO_LENGTH_MISMATCH.code() && status < 0 {
            return Err(Error::SyscallFailed {
                syscall: "NtQuerySystemInformation",
                status,
            });
        }
        // Add a 64 KiB pad so modules loaded between probe and fill don't
        // immediately cause a STATUS_INFO_LENGTH_MISMATCH retry.
        let needed = (return_length as usize) + 0x10000;
        if needed > SYS_BUF_MAX {
            return Err(Error::BufferTooLarge(needed));
        }
        Ok(needed)
    }

    fn fill_buffer(&mut self) -> Result<usize, Error> {
        let mut return_length: ULONG = 0;
        // SAFETY: `sys_buf.as_mut_ptr()` is valid for at least `sys_buf.len()`
        // bytes (Rust Vec invariant). The kernel writes up to `sys_buf.len()`
        // bytes and reports the actual written count via `return_length`.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_MODULE_INFORMATION_CLASS,
                self.caches.sys_buf.as_mut_ptr() as PVOID,
                self.caches.sys_buf.len() as ULONG,
                &mut return_length,
            )
        };
        if status < 0 {
            return Err(Error::SyscallFailed {
                syscall: "NtQuerySystemInformation",
                status,
            });
        }
        Ok(return_length as usize)
    }

    /// Parse `RTL_PROCESS_MODULES` from `sys_buf[..buf_len]`.
    ///
    /// Layout (x64):
    /// - Bytes 0–3: `NumberOfModules` (ULONG, little-endian)
    /// - Bytes 4–7: 4-byte padding (aligns the first entry to 8 bytes / pointer size)
    /// - Bytes 8..: `RTL_PROCESS_MODULE_INFORMATION[NumberOfModules]`
    fn parse_modules(&mut self, buf_len: usize) -> Result<Vec<RawModule>, Error> {
        // ── Phase A: extract raw strings from the buffer (immutable borrow) ──
        // We must release the `&sys_buf` borrow before calling `dedup_name`
        // (which takes `&mut self`). Collect all string data into an owned
        // intermediate vec first, then name-dedup in Phase B.
        let raw_entries: Vec<(String, String, u64, u32, u16)> = {
            let buf = &self.caches.sys_buf[..buf_len.min(self.caches.sys_buf.len())];

            let header = core::mem::size_of::<usize>(); // 8 on x64 (ULONG + 4-byte padding)
            if buf.len() < header {
                return Ok(Vec::new());
            }

            let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if count > LINKED_LIST_MAX_ITERATIONS {
                return Err(Error::KernelLinkedListLoop(LINKED_LIST_MAX_ITERATIONS));
            }

            let entry_size = core::mem::size_of::<RTL_PROCESS_MODULE_INFORMATION>();
            let required = header + count * entry_size;
            if buf.len() < required {
                // Buffer was too small — graceful fallback.
                return Ok(Vec::new());
            }

            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let offset = header + i * entry_size;
                // SAFETY: `offset + entry_size <= required <= buf.len()` proven
                // by the check above. `header` = `size_of::<usize>()` (8 bytes),
                // so the pointer is naturally aligned for the struct. The
                // reference is restricted to this block and does not escape.
                let entry = unsafe {
                    &*(buf.as_ptr().add(offset) as *const RTL_PROCESS_MODULE_INFORMATION)
                };

                let offset_to_name = entry.offset_to_file_name as usize;
                let basename = ansi_slice_to_str(if offset_to_name < 256 {
                    &entry.full_path_name[offset_to_name..]
                } else {
                    &entry.full_path_name
                });
                let full_path = ansi_slice_to_str(&entry.full_path_name);
                out.push((
                    basename,
                    full_path,
                    entry.image_base as u64,
                    entry.image_size,
                    entry.load_order_index,
                ));
            }
            out
            // `buf` borrow released here
        };

        // ── Phase B: name-dedup (mutable borrow of self, `buf` gone) ─────────
        let mut modules = Vec::with_capacity(raw_entries.len());
        for (basename, full_path, base_va, image_size, load_index) in raw_entries {
            let module_name = self.dedup_name(&basename);
            let image_path: Arc<str> = Arc::from(full_path.as_str());
            modules.push(RawModule {
                module_name,
                image_path,
                base_va,
                image_size,
                load_index,
            });
        }

        Ok(modules)
    }

    /// Join raw module list with SCM snapshot.
    fn join_with_scm(&self, modules: Vec<RawModule>, scm: Option<&ScmSnapshot>) -> Vec<DriverInfo> {
        modules
            .into_iter()
            .map(|m| {
                // Basename without `.sys` extension, lowercased, for SCM lookup.
                let stem_lower = strip_sys_ext_lower(&m.module_name);
                let (service_name, state) = match scm.and_then(|s| s.lookup(&stem_lower)) {
                    Some((svc, st)) => (Some(Arc::from(svc)), st),
                    None => (None, DriverState::Running),
                };
                DriverInfo {
                    module_name: m.module_name,
                    service_name,
                    state,
                    image_path: m.image_path,
                    base_va: m.base_va,
                    image_size: m.image_size,
                    load_index: m.load_index,
                }
            })
            .collect()
    }

    /// Resolve the `Arc<str>` for a module name, caching by lowercase key
    /// to deduplicate ANSI → UTF-8 decode across ticks.
    fn dedup_name(&mut self, name: &str) -> Arc<str> {
        let key = name.to_lowercase();
        if let Some(cached) = self.caches.names.get(&key) {
            return Arc::clone(cached);
        }
        let arc: Arc<str> = Arc::from(name);
        self.caches.names.insert(key, Arc::clone(&arc));
        arc
    }
}

// ─── Non-Windows stubs ──────────────────────────────────────────────────────

#[cfg(not(windows))]
impl DriverEnumerator {
    /// Stub — non-Windows targets always return `Error::NotSupported`.
    pub fn enumerate(&mut self) -> Result<Vec<DriverInfo>, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return `Error::NotSupported`.
    pub fn enumerate_delta(&mut self) -> Result<DriverDelta, Error> {
        Err(Error::NotSupported)
    }
}

// ─── Free-standing helpers ────────────────────────────────────────────────────

/// Intermediate raw-parsed module before the SCM join.
struct RawModule {
    module_name: Arc<str>,
    image_path: Arc<str>,
    base_va: u64,
    image_size: u32,
    load_index: u16,
}

/// Convert a null-terminated ANSI byte slice to a `String` via
/// `from_utf8_lossy`. Kernel paths are plain ASCII in practice; the lossy
/// conversion is a safe fallback for any non-ASCII bytes.
fn ansi_slice_to_str(bytes: &[u8]) -> String {
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

/// Strip `.sys` extension and lowercase the result for SCM lookup.
/// Examples: `"ntfs.sys"` → `"ntfs"`, `"ntoskrnl.exe"` → `"ntoskrnl.exe"`.
fn strip_sys_ext_lower(name: &str) -> String {
    let stem = name
        .strip_suffix(".sys")
        .or_else(|| name.strip_suffix(".SYS"))
        .unwrap_or(name);
    stem.to_lowercase()
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod xplat_tests {
    use super::*;

    #[test]
    fn enumerator_default_state_is_clean() {
        let e = DriverEnumerator::default();
        assert_eq!(e.cache_size(), 0);
        let mut e = e;
        e.clear_cache();
        assert_eq!(e.cache_size(), 0);
    }

    #[test]
    fn caches_clear_preserves_tick_counter() {
        // The prune cadence relies on `tick` being monotonic across
        // `clear_cache` calls — otherwise a daemon that clears once a minute
        // would never reach the prune branch.
        let mut c = Caches::new();
        c.tick = 42;
        c.clear();
        assert_eq!(c.tick, 42);
        assert!(c.names.is_empty());
        assert!(c.prev.is_none());
    }

    #[test]
    fn strip_sys_ext_lower_works() {
        assert_eq!(strip_sys_ext_lower("ntfs.sys"), "ntfs");
        assert_eq!(strip_sys_ext_lower("NTFS.SYS"), "ntfs");
        assert_eq!(strip_sys_ext_lower("ntoskrnl.exe"), "ntoskrnl.exe");
        assert_eq!(strip_sys_ext_lower("WdFilter.sys"), "wdfilter");
    }

    #[test]
    fn ansi_slice_to_str_stops_at_null() {
        let mut buf = [0u8; 16];
        buf[..4].copy_from_slice(b"hal\0");
        assert_eq!(ansi_slice_to_str(&buf), "hal");
    }

    #[test]
    fn fx_map_with_cap_is_empty_initially() {
        let m: FxMap<String, u32> = fx_map_with_cap(16);
        assert!(m.is_empty());
    }

    #[test]
    fn non_windows_enumerate_returns_not_supported() {
        // This test compiles and runs on all platforms; on Windows the
        // cfg-gated stub is absent but this path exercises the not-windows
        // cfg arm in CI.
        #[cfg(not(windows))]
        {
            let mut e = DriverEnumerator::new();
            assert!(matches!(e.enumerate(), Err(Error::NotSupported)));
            assert!(matches!(e.enumerate_delta(), Err(Error::NotSupported)));
        }
        #[cfg(windows)]
        {
            // On Windows we just ensure constructors work without panicking.
            let e = DriverEnumerator::new();
            assert_eq!(e.cache_size(), 0);
        }
    }
}

#[cfg(all(windows, test))]
mod windows_tests {
    use super::*;

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn enumerate_returns_nonempty_list() {
        let mut enumerator = DriverEnumerator::new();
        let drivers = enumerator.enumerate().expect("enumerate");
        assert!(!drivers.is_empty(), "must have ≥1 driver");

        // ntoskrnl.exe must always be present.
        assert!(
            drivers
                .iter()
                .any(|d| d.module_name.to_lowercase().contains("ntoskrnl")),
            "ntoskrnl.exe should be present in every Windows module list"
        );
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn delta_first_call_is_full_snapshot() {
        let mut enumerator = DriverEnumerator::new();
        let d1 = enumerator.enumerate_delta().expect("first delta");
        assert!(!d1.upsert.is_empty(), "first delta = full snapshot");
        assert!(d1.removed.is_empty(), "first delta has no removals");
        assert_eq!(d1.upsert.len(), d1.total);
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn delta_steady_state_has_no_changes() {
        let mut enumerator = DriverEnumerator::new();
        let _ = enumerator.enumerate_delta().expect("first delta");
        let d2 = enumerator.enumerate_delta().expect("second delta");
        // Driver list is static on a quiescent system.
        assert!(
            d2.upsert.is_empty(),
            "second delta should have no upserts on a quiescent system"
        );
        assert!(
            d2.removed.is_empty(),
            "second delta should have no removals on a quiescent system"
        );
    }
}
