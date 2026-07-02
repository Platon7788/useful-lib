//! `ProcessEnumerator` — orchestrator that drives one tick of the
//! enumeration pipeline.
//!
//! ```text
//!   query_buffer ──► walk_processes ──► commit_snapshot
//!        │                 │                   │
//!        │                 ├──► cache_name      └──► prev = current
//!        │                 ├──► cache_bits
//!        │                 └──► detect_suspended
//!        └──► (every CACHE_PRUNE_INTERVAL ticks) prune_caches + maybe_shrink_buf
//! ```
//!
//! Windows-specific FFI is fully isolated in [`crate::ntsys`]; this file
//! contains only the orchestration + caching logic. The actual `unsafe`
//! NT-syscall walk lives below in [`Self::query_all_processes`] with
//! tightly-scoped per-block SAFETY justifications.

use crate::error::Error;
use crate::types::{ProcStatus, ProcessDelta, ProcessInfo};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[cfg(windows)]
use crate::ntsys::{
    CLIENT_ID, HANDLE, NtClose, NtOpenProcess, NtQueryInformationProcess, NtQuerySystemInformation,
    OBJECT_ATTRIBUTES, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_WOW64_INFORMATION, PVOID,
    STATUS_INFO_LENGTH_MISMATCH, SYSTEM_PROCESS_INFORMATION, SYSTEM_PROCESS_INFORMATION_CLASS,
    SYSTEM_THREAD_INFORMATION, THREAD_STATE_WAITING, THREAD_WAIT_REASON_SUSPENDED, ULONG,
    UNICODE_STRING,
};

// ─── Tunables (`pub(crate)` so `error::Display` can format limits) ──────────

/// Maximum allowed size for the syscall buffer (64 MiB). Prevents
/// unbounded memory growth if `NtQuerySystemInformation` reports an
/// unexpectedly large required size (e.g. an instrumentation driver
/// leaking entries).
pub(crate) const SYS_BUF_MAX: usize = 64 * 1024 * 1024;

/// Same as [`SYS_BUF_MAX`] but in mebibytes — used by `error::Display`
/// to keep the `mod error` self-contained.
pub(crate) const SYS_BUF_MAX_MIB: usize = SYS_BUF_MAX / (1024 * 1024);

/// Hard iteration cap on the linked-list walk. ≈ 10× any realistic
/// Windows process count — past this point the buffer is malformed.
pub(crate) const LINKED_LIST_MAX_ITERATIONS: usize = 1_000_000;

/// Prune dead PIDs from caches every N ticks. At 1 Hz polling this is
/// a 15-second amortisation window — small enough that name/bits caches
/// don't accumulate exit'd PIDs forever, large enough that the
/// `live_pids.sort_unstable() + retain` overhead amortises cleanly.
const CACHE_PRUNE_INTERVAL: u32 = 15;

/// Buffer-shrink threshold: at prune time, if `sys_buf.len()` is more
/// than `needed_now × this factor`, shrink it down to `needed_now × 2`.
/// Stops a transient process spike from holding RAM forever in
/// long-running daemons.
const SYS_BUF_SHRINK_RATIO: usize = 4;

/// Initial allocations (chosen so a typical 200-process Windows desktop
/// fits without re-grow on the first tick).
const INITIAL_PROC_CAP: usize = 512;
const INITIAL_BUF_CAP: usize = 512 * 1024;
const INITIAL_DELTA_CAP: usize = 64;

// ─── Fast non-cryptographic maps ─────────────────────────────────────────────

/// `HashMap` with `foldhash::fast::FixedState` — non-cryptographic,
/// ~5× faster than the std SipHash on `u32` keys. Used for every
/// PID-keyed map in the enumerator.
type FxMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;
/// `HashSet` variant for the same hasher.
type FxSet<K> = HashSet<K, foldhash::fast::FixedState>;

#[inline]
fn fx_map_with_cap<K, V>(cap: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(cap, foldhash::fast::FixedState::default())
}

#[inline]
fn fx_set_with_cap<K>(cap: usize) -> FxSet<K> {
    FxSet::with_capacity_and_hasher(cap, foldhash::fast::FixedState::default())
}

// ─── Caches (per-PID memoisation across ticks) ────────────────────────────────

/// Cross-tick state for [`ProcessEnumerator`]. Owns every reusable
/// allocation so the steady-state hot path produces one heap alloc
/// per tick (the returned `Vec<ProcessInfo>` — by-value contract on
/// `enumerate()` precludes recycling that one).
struct Caches {
    /// Reusable syscall buffer. Grows on demand up to [`SYS_BUF_MAX`];
    /// pruning step at every [`CACHE_PRUNE_INTERVAL`] ticks shrinks it
    /// back if it stays oversized vs the steady-state working set.
    sys_buf: Vec<u8>,
    /// PID → bitness (32/64). Process bitness never changes per-PID,
    /// so once cached we never call `NtOpenProcess` for that PID again.
    bits: FxMap<u32, u8>,
    /// PID → image name. Image names are immutable per-PID; the cache
    /// stores `Arc<str>` so every snapshot of the same PID produces an
    /// `Arc::clone` (one atomic refcount bump, no UTF-16 decode, no alloc).
    names: FxMap<u32, Arc<str>>,
    /// Previous tick's PID → status. `None` until the first tick has
    /// been committed — distinguishing this from an empty `Some(map)`
    /// is what tells `enumerate_delta` to send a full snapshot rather
    /// than a real diff.
    prev: Option<FxMap<u32, ProcStatus>>,
    /// Tick counter — used for the prune cadence. Wraps at u32::MAX
    /// (≈ 136 years at 1 Hz polling) which is harmless since multiples
    /// of [`CACHE_PRUNE_INTERVAL`] stay evenly distributed across the
    /// wrap boundary.
    tick: u32,
    /// Reusable buffer for the live-PID list — populated each tick,
    /// sorted at prune time, then `binary_search`-ed to retain only
    /// alive PIDs in `bits` / `names`.
    live_pids: Vec<u32>,
    /// Reusable scratch set for delta detection — holds every PID
    /// alive in the current tick. Membership-only (`contains` is the
    /// only op used) so a `HashSet` beats the `HashMap<u32, usize>`
    /// the upstream code used to carry. (Indices were dead-code.)
    current_pids: FxSet<u32>,
    /// Reusable upsert buffer — `mem::take`'d into [`ProcessDelta::upsert`]
    /// at the end of `enumerate_delta`, leaving an empty Vec behind for
    /// next tick.
    upsert_buf: Vec<ProcessInfo>,
    /// Reusable removed buffer — same `mem::take` pattern.
    removed_buf: Vec<u32>,
}

impl Caches {
    fn new() -> Self {
        Self {
            sys_buf: Vec::with_capacity(INITIAL_BUF_CAP),
            bits: fx_map_with_cap(INITIAL_PROC_CAP),
            names: fx_map_with_cap(INITIAL_PROC_CAP),
            prev: None,
            tick: 0,
            live_pids: Vec::with_capacity(INITIAL_PROC_CAP),
            current_pids: fx_set_with_cap(INITIAL_PROC_CAP),
            upsert_buf: Vec::with_capacity(INITIAL_DELTA_CAP),
            removed_buf: Vec::with_capacity(INITIAL_DELTA_CAP),
        }
    }

    /// Drop everything except the buffer allocations themselves.
    /// Equivalent to a fresh enumerator from the next tick onwards
    /// without giving back the heap memory we already paid for.
    fn clear(&mut self) {
        self.bits.clear();
        self.names.clear();
        self.prev = None;
        // `tick` retained so prune cadence doesn't reset every clear
        // (e.g. someone calling `clear_cache` once a minute would
        // otherwise never reach the prune branch).
    }

    /// Run the periodic cache-prune step. Drops cache entries for PIDs
    /// that aren't in `self.live_pids` (sorted by caller) and shrinks
    /// the syscall buffer if it's grown well past the steady-state need.
    fn prune(&mut self, needed_now: usize) {
        // Drop name / bits entries for PIDs no longer alive.
        debug_assert!(
            self.live_pids.windows(2).all(|w| w[0] <= w[1]),
            "live_pids must be sorted before prune (binary_search invariant)"
        );
        let live = &self.live_pids;
        self.bits.retain(|pid, _| live.binary_search(pid).is_ok());
        self.names.retain(|pid, _| live.binary_search(pid).is_ok());

        // Shrink sys_buf if current need is < 1/4 of capacity. Floor at
        // `needed_now × 2` so the very next tick doesn't immediately
        // re-grow on a one-row spike.
        let cap = self.sys_buf.len();
        if needed_now > 0 && cap > needed_now.saturating_mul(SYS_BUF_SHRINK_RATIO) {
            let new_cap = needed_now.saturating_mul(2);
            self.sys_buf.truncate(new_cap);
            self.sys_buf.shrink_to_fit();
        }
    }
}

// ─── Public type ──────────────────────────────────────────────────────────────

/// Process enumerator with delta support.
///
/// Call [`enumerate`](Self::enumerate) for a full snapshot, or
/// [`enumerate_delta`](Self::enumerate_delta) for incremental updates.
/// Single-threaded: every method takes `&mut self`. `Send` is
/// auto-derived (no thread-pinned state) so the enumerator can be moved
/// between threads, just not shared concurrently.
pub struct ProcessEnumerator {
    caches: Caches,
}

impl Default for ProcessEnumerator {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessEnumerator {
    /// Create a fresh enumerator. The first call to `enumerate*` will
    /// pay the cold-start cost of populating per-PID caches.
    pub fn new() -> Self {
        Self {
            caches: Caches::new(),
        }
    }

    /// Drop every per-PID cache entry — used after long inactivity so
    /// stale `Arc<str>` names from exit'd processes don't sit in memory.
    /// Reuses the underlying buffer allocations.
    pub fn clear_cache(&mut self) {
        self.caches.clear();
    }

    /// Number of distinct PIDs currently held in the name cache. Useful
    /// for diagnostic dashboards (cache pressure, leak detection).
    pub fn cache_size(&self) -> usize {
        self.caches.names.len()
    }
}

// ─── Windows-only enumeration core ────────────────────────────────────────────

#[cfg(windows)]
impl ProcessEnumerator {
    /// Full snapshot — every live process, sorted by `create_time` desc.
    pub fn enumerate(&mut self) -> Result<Vec<ProcessInfo>, Error> {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        let current = self.query_all_processes()?;
        self.commit_snapshot(&current);
        Ok(current)
    }

    /// Incremental update. First call after `new()` (or after
    /// `clear_cache`) returns every live process in `upsert` and an
    /// empty `removed` — equivalent to a full snapshot. Subsequent calls
    /// return only PIDs that are new, exit'd, or flipped Running ↔
    /// Suspended.
    pub fn enumerate_delta(&mut self) -> Result<ProcessDelta, Error> {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        let current = self.query_all_processes()?;

        // First tick or post-`clear_cache`: caller hasn't seen any
        // state yet — synthesise a "full snapshot" delta.
        if self.caches.prev.is_none() {
            self.commit_snapshot(&current);
            let total = current.len();
            return Ok(ProcessDelta {
                upsert: current,
                removed: Vec::new(),
                total,
            });
        }

        self.compute_delta(current)
    }

    /// Drop every per-PID cache + previous snapshot. Equivalent to
    /// `clear_cache` but exposed by name so it reads better at call
    /// sites that conceptually want a "reset".
    fn commit_snapshot(&mut self, current: &[ProcessInfo]) {
        let mut prev = self.caches.prev.take().unwrap_or_else(|| {
            // Pre-size for the live PID count so we don't resize on
            // every insert during the upcoming loop.
            fx_map_with_cap(current.len().max(INITIAL_PROC_CAP))
        });
        prev.clear();
        for p in current {
            prev.insert(p.pid, p.status);
        }
        self.caches.prev = Some(prev);
    }

    /// Compare `current` against `caches.prev`, build the delta. Caller
    /// guarantees `caches.prev.is_some()` (single-tick path takes the
    /// shortcut above).
    fn compute_delta(&mut self, current: Vec<ProcessInfo>) -> Result<ProcessDelta, Error> {
        let prev = self
            .caches
            .prev
            .as_ref()
            .expect("prev guaranteed by caller");

        // Build current PID set so removed-PID detection is O(1) per probe.
        let cur_set = &mut self.caches.current_pids;
        cur_set.clear();
        cur_set.reserve(current.len());
        for p in &current {
            cur_set.insert(p.pid);
        }

        // Walk current → upsert if the PID is new OR status flipped.
        let upsert = &mut self.caches.upsert_buf;
        upsert.clear();
        for p in &current {
            match prev.get(&p.pid) {
                None => upsert.push(p.clone()),
                Some(prev_status) if *prev_status != p.status => upsert.push(p.clone()),
                _ => {}
            }
        }

        // Walk prev → any PID not in current is a removal.
        let removed = &mut self.caches.removed_buf;
        removed.clear();
        for &pid in prev.keys() {
            if !cur_set.contains(&pid) {
                removed.push(pid);
            }
        }

        let total = current.len();
        // Update prev = current.status_view (commit_snapshot uses
        // self.caches.prev, which we already hold borrowed via `prev`
        // immutable — release first).
        self.commit_snapshot(&current);

        Ok(ProcessDelta {
            upsert: std::mem::take(&mut self.caches.upsert_buf),
            removed: std::mem::take(&mut self.caches.removed_buf),
            total,
        })
    }

    /// Issue the two-step `NtQuerySystemInformation` dance, parse the
    /// returned linked list, and return a `Vec<ProcessInfo>` sorted by
    /// `create_time` descending.
    ///
    /// # Allocations
    ///
    /// One `Vec<ProcessInfo>` per call (the return value); everything
    /// else is recycled from `self.caches`.
    fn query_all_processes(&mut self) -> Result<Vec<ProcessInfo>, Error> {
        let mut result = Vec::with_capacity(INITIAL_PROC_CAP);
        let mut live_pids = std::mem::take(&mut self.caches.live_pids);
        live_pids.clear();

        // ── Step 1: probe required buffer length ──────────────────────────
        let needed = match self.probe_required_size() {
            Ok(n) => n,
            Err(e) => {
                self.caches.live_pids = live_pids;
                return Err(e);
            }
        };

        // ── Step 2: ensure capacity ───────────────────────────────────────
        if self.caches.sys_buf.len() < needed {
            self.caches.sys_buf.resize(needed, 0);
        }

        // ── Step 3: real query ────────────────────────────────────────────
        let buf_len = match self.fill_buffer() {
            Ok(n) => n,
            Err(e) => {
                self.caches.live_pids = live_pids;
                return Err(e);
            }
        };

        // ── Step 4: parse linked list ─────────────────────────────────────
        let walk_status = self.walk_processes(buf_len, &mut result, &mut live_pids);

        if let Err(e) = walk_status {
            self.caches.live_pids = live_pids;
            return Err(e);
        }

        // ── Step 5: periodic prune + buffer shrink ────────────────────────
        if self.caches.tick.is_multiple_of(CACHE_PRUNE_INTERVAL) {
            live_pids.sort_unstable();
            self.caches.live_pids = live_pids;
            self.caches.prune(buf_len);
        } else {
            self.caches.live_pids = live_pids;
        }

        // ── Step 6: sort + return ─────────────────────────────────────────
        result.sort_by_key(|p| std::cmp::Reverse(p.create_time));
        Ok(result)
    }

    /// First syscall — query required buffer size. Returns `needed_bytes`
    /// (with a 64 KiB safety margin to absorb processes that spawn
    /// between the size probe and the actual fill).
    fn probe_required_size(&mut self) -> Result<usize, Error> {
        let mut return_length: ULONG = 0;
        // SAFETY: `NtQuerySystemInformation` documented to accept a null
        // buffer with size 0 to query the required length; it writes
        // only `*return_length`. No reads from our address space.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION_CLASS,
                core::ptr::null_mut(),
                0,
                &mut return_length,
            )
        };
        // NTSTATUS sign bit = error, with the documented exception of
        // STATUS_INFO_LENGTH_MISMATCH which we expect on the size probe.
        if status != STATUS_INFO_LENGTH_MISMATCH.code() && status < 0 {
            return Err(Error::SyscallFailed(status));
        }
        // Add a 64 KiB pad so a process spawning between probe and fill
        // doesn't immediately trigger a retry.
        let needed = (return_length as usize) + 0x10000;
        if needed > SYS_BUF_MAX {
            return Err(Error::BufferTooLarge(needed));
        }
        Ok(needed)
    }

    /// Second syscall — actually fill the buffer. Returns the number of
    /// bytes the kernel wrote (use this as the upper bound for the walk,
    /// not `sys_buf.len()` — we may be over-allocated).
    fn fill_buffer(&mut self) -> Result<usize, Error> {
        let mut return_length: ULONG = 0;
        // SAFETY: `sys_buf.as_mut_ptr()` is valid for at least `sys_buf.len()`
        // bytes (Rust's Vec invariant). The kernel writes up to
        // `sys_buf.len()` bytes and reports the actual count via
        // `return_length`; never reads from our memory.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION_CLASS,
                self.caches.sys_buf.as_mut_ptr() as PVOID,
                self.caches.sys_buf.len() as ULONG,
                &mut return_length,
            )
        };
        if status < 0 {
            return Err(Error::SyscallFailed(status));
        }
        Ok(return_length as usize)
    }

    /// Walk the linked-list buffer and populate `result` + `live_pids`.
    ///
    /// `buf_len` is the kernel-reported length (≤ `self.caches.sys_buf.len()`).
    /// Loop bound is `LINKED_LIST_MAX_ITERATIONS` for malformed-response
    /// safety.
    fn walk_processes(
        &mut self,
        buf_len: usize,
        result: &mut Vec<ProcessInfo>,
        live_pids: &mut Vec<u32>,
    ) -> Result<(), Error> {
        let mut offset: usize = 0;
        let mut iterations: usize = 0;
        let header_size = core::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();

        loop {
            iterations += 1;
            if iterations > LINKED_LIST_MAX_ITERATIONS {
                return Err(Error::KernelLinkedListLoop(LINKED_LIST_MAX_ITERATIONS));
            }
            // Bounds check on the header itself.
            if offset + header_size > buf_len {
                break;
            }

            // SAFETY: `offset + header_size <= buf_len <= sys_buf.len()`,
            // so the pointer arithmetic + dereference stays within the
            // allocation. The kernel filled `[0, buf_len)` with valid
            // SPI records (or a STATUS_INFO_LENGTH_MISMATCH would have
            // fired earlier). `&*` produces a shared reference that
            // can't outlive this function (no escape).
            let spi: &SYSTEM_PROCESS_INFORMATION =
                unsafe { &*(self.caches.sys_buf.as_ptr().add(offset) as *const _) };

            let pid = spi.UniqueProcessId as u32;
            live_pids.push(pid);

            // Bytes available for this record's thread array.
            let remaining_for_threads = buf_len.saturating_sub(offset + header_size);
            let suspended = is_process_suspended(spi, remaining_for_threads);

            let name = self.caches_name(pid, &spi.ImageName);
            let bits = self.caches_bits(pid);

            result.push(ProcessInfo {
                pid,
                name,
                bits,
                status: if suspended {
                    ProcStatus::Suspended
                } else {
                    ProcStatus::Running
                },
                create_time: spi.CreateTime,
            });

            if spi.NextEntryOffset == 0 {
                break;
            }
            offset += spi.NextEntryOffset as usize;
        }
        Ok(())
    }

    /// Resolve the `Arc<str>` for `pid`, decoding the kernel-supplied
    /// UTF-16 image name on first sighting and caching it forever
    /// (modulo the periodic prune that drops dead PIDs).
    ///
    /// The single-allocation path:
    /// `String::from_utf16_lossy(slice).into_boxed_str() → Arc::from(Box<str>)`
    /// hands the `String`'s buffer ownership directly to the `Arc<str>`
    /// — no second clone of the bytes (the upstream code did
    /// `Arc::from(s.as_str())` which cloned).
    fn caches_name(&mut self, pid: u32, image_name: &UNICODE_STRING) -> Arc<str> {
        if let Some(cached) = self.caches.names.get(&pid) {
            return Arc::clone(cached);
        }
        // Cold path — decode UTF-16 then cache.
        let decoded: Arc<str> = if image_name.Buffer.is_null() || image_name.Length == 0 {
            // `System Idle Process` for PID 0, `System` for the rest of
            // the kernel-internal handle range (PIDs without an image
            // name field). Mirrors the Windows Task Manager labelling.
            match pid {
                0 => Arc::from("System Idle Process"),
                _ => Arc::from("System"),
            }
        } else {
            let len = (image_name.Length / 2) as usize;
            // SAFETY: `Buffer` is a kernel-supplied UTF-16 pointer
            // documented to be valid for `Length` bytes (Length / 2
            // u16 chars). The slice lifetime ends at the next
            // `from_utf16_lossy` call which copies the data into an
            // owned `String`.
            let slice = unsafe { core::slice::from_raw_parts(image_name.Buffer, len) };
            Arc::from(String::from_utf16_lossy(slice).into_boxed_str())
        };
        self.caches.names.insert(pid, Arc::clone(&decoded));
        decoded
    }

    /// Resolve bitness (32/64) for `pid`. Cached forever; falls back to
    /// 64 if `NtOpenProcess` fails (denied permission on protected
    /// processes — the cache stores the fallback so we don't keep
    /// retrying).
    fn caches_bits(&mut self, pid: u32) -> u8 {
        if let Some(&cached) = self.caches.bits.get(&pid) {
            return cached;
        }
        let bits = query_process_bits(pid).unwrap_or(64);
        self.caches.bits.insert(pid, bits);
        bits
    }
}

// ─── Non-Windows stubs ──────────────────────────────────────────────────────

#[cfg(not(windows))]
impl ProcessEnumerator {
    /// Stub — non-Windows targets always return `Error::NotSupported`.
    pub fn enumerate(&mut self) -> Result<Vec<ProcessInfo>, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return `Error::NotSupported`.
    pub fn enumerate_delta(&mut self) -> Result<ProcessDelta, Error> {
        Err(Error::NotSupported)
    }
}

// ─── Free-standing helpers (Windows-only) ────────────────────────────────────

/// Inspect a process's thread array to determine whether *every* thread
/// is in `Waiting + Suspended` state.
///
/// `remaining_bytes` bounds the trailing `SYSTEM_THREAD_INFORMATION`
/// array — the linked-list walker computes this from the kernel-reported
/// `buf_len`, so a malformed `NumberOfThreads` field can never read
/// past the buffer.
#[cfg(windows)]
fn is_process_suspended(spi: &SYSTEM_PROCESS_INFORMATION, remaining_bytes: usize) -> bool {
    let thread_count = spi.NumberOfThreads as usize;
    if thread_count == 0 {
        // Zero-thread processes are transient (they exist briefly during
        // teardown). Reporting them as "Suspended" would be misleading.
        return false;
    }
    let thread_size = core::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
    if thread_count.saturating_mul(thread_size) > remaining_bytes {
        return false;
    }
    // SAFETY: thread array lives immediately after the SPI header (NT
    // ABI). The bounds check above guarantees the entire array fits
    // within the kernel-provided `remaining_bytes`. The reference
    // produced by `&*` doesn't escape the loop iteration.
    unsafe {
        let threads_ptr =
            (spi as *const SYSTEM_PROCESS_INFORMATION).add(1) as *const SYSTEM_THREAD_INFORMATION;
        for i in 0..thread_count {
            let thread = &*threads_ptr.add(i);
            if thread.ThreadState != THREAD_STATE_WAITING
                || thread.WaitReason != THREAD_WAIT_REASON_SUSPENDED
            {
                return false;
            }
        }
    }
    true
}

/// Probe `pid`'s WoW64 status. Returns:
///
/// * `Some(64)` for system PIDs ≤ 4 (always 64-bit on x64 Windows).
/// * `Some(32)` if `ProcessWow64Information` reports a non-null PEB
///   (= 32-bit process running under WoW64).
/// * `Some(64)` if it reports null (= native 64-bit process).
/// * `None` when `NtOpenProcess` fails (denied permission, dead PID).
///   Callers cache the fallback so they don't retry.
#[cfg(windows)]
fn query_process_bits(pid: u32) -> Option<u8> {
    if pid <= 4 {
        return Some(64);
    }
    // SAFETY: Standard NtOpenProcess + NtQueryInformationProcess +
    // NtClose pattern. Every successful open path closes the handle on
    // the way out (success or error). All `as PVOID` casts are
    // documented in the canonical RSC signature.
    unsafe {
        let mut handle: HANDLE = core::ptr::null_mut();
        let mut client_id = CLIENT_ID {
            UniqueProcess: pid as usize as HANDLE,
            UniqueThread: core::ptr::null_mut(),
        };
        let mut oa: OBJECT_ATTRIBUTES = core::mem::zeroed();
        oa.Length = core::mem::size_of::<OBJECT_ATTRIBUTES>() as ULONG;

        let status = NtOpenProcess(
            &mut handle,
            PROCESS_QUERY_LIMITED_INFORMATION,
            &mut oa as *mut OBJECT_ATTRIBUTES as PVOID,
            &mut client_id,
        );
        if status < 0 || handle.is_null() {
            return None;
        }

        let mut is_wow64: usize = 0;
        let mut ret_len: ULONG = 0;
        let status = NtQueryInformationProcess(
            handle,
            PROCESS_WOW64_INFORMATION as usize as PVOID,
            &mut is_wow64 as *mut _ as PVOID,
            core::mem::size_of::<usize>() as ULONG,
            &mut ret_len,
        );
        NtClose(handle);

        if status < 0 {
            return None;
        }
        Some(if is_wow64 != 0 { 32 } else { 64 })
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod xplat_tests {
    use super::*;

    #[test]
    fn enumerator_default_state_is_clean() {
        let e = ProcessEnumerator::default();
        assert_eq!(e.cache_size(), 0);
        let mut e = e;
        e.clear_cache();
        assert_eq!(e.cache_size(), 0);
    }

    #[test]
    fn caches_clear_preserves_tick_counter() {
        // The prune cadence relies on `tick` being monotonic across
        // `clear_cache` calls — otherwise a daemon that calls
        // `clear_cache` once a minute would never reach the prune
        // branch (tick would reset and is_multiple_of(15) would only
        // fire at tick=15 from each clear).
        let mut c = Caches::new();
        c.tick = 42;
        c.clear();
        assert_eq!(c.tick, 42);
        assert!(c.bits.is_empty());
        assert!(c.names.is_empty());
        assert!(c.prev.is_none());
    }

    #[test]
    fn fx_set_membership_works_on_pid_keys() {
        let mut s: FxSet<u32> = fx_set_with_cap(8);
        s.insert(4);
        s.insert(1234);
        assert!(s.contains(&4));
        assert!(s.contains(&1234));
        assert!(!s.contains(&999));
    }
}

#[cfg(all(windows, test))]
mod windows_tests {
    use super::*;

    // NOTE: live-syscall tests run under `cargo test -- --ignored` only
    // — the regular harness can't always link the rsc-runtime stubs,
    // and these tests poke the live OS state which is non-deterministic.

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn enumerate_returns_nonempty_list() {
        let mut enumerator = ProcessEnumerator::new();
        let procs = enumerator.enumerate().expect("enumerate");
        assert!(!procs.is_empty(), "must have ≥1 process");

        // PID 4 (the System process) must always be present.
        assert!(
            procs.iter().any(|p| p.pid == 4),
            "PID 4 (System) should be present"
        );

        // Sort invariant: descending by create_time.
        for w in procs.windows(2) {
            assert!(
                w[0].create_time >= w[1].create_time,
                "results must be sorted by create_time desc"
            );
        }
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn delta_first_call_is_full_snapshot() {
        let mut enumerator = ProcessEnumerator::new();
        let d1 = enumerator.enumerate_delta().expect("first delta");
        assert!(!d1.upsert.is_empty(), "first delta = full snapshot");
        assert!(d1.removed.is_empty(), "first delta has no removals");
        assert_eq!(d1.upsert.len(), d1.total);
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn delta_steady_state_is_smaller_than_first() {
        let mut enumerator = ProcessEnumerator::new();
        let d1 = enumerator.enumerate_delta().expect("first delta");
        let d2 = enumerator.enumerate_delta().expect("second delta");
        // Second tick: upsert ≤ first because most processes haven't changed.
        assert!(d2.upsert.len() <= d1.upsert.len());
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn cache_grows_on_first_tick_then_holds_steady() {
        let mut enumerator = ProcessEnumerator::new();
        assert_eq!(enumerator.cache_size(), 0);
        let _ = enumerator.enumerate().expect("enumerate");
        let after_first = enumerator.cache_size();
        assert!(after_first > 0, "cache populates on first tick");

        let _ = enumerator.enumerate().expect("enumerate");
        let after_second = enumerator.cache_size();
        // Steady state ± a few processes that may have spawned/exited.
        let drift = after_second.abs_diff(after_first);
        assert!(
            drift < 50,
            "cache should be stable across ticks (drift={drift})"
        );
    }

    #[test]
    #[ignore = "requires live NT syscall binding (run with --ignored)"]
    fn clear_cache_drops_state() {
        let mut enumerator = ProcessEnumerator::new();
        let _ = enumerator.enumerate().expect("enumerate");
        assert!(enumerator.cache_size() > 0);

        enumerator.clear_cache();
        assert_eq!(enumerator.cache_size(), 0);

        // Next tick rebuilds.
        let d = enumerator.enumerate_delta().expect("post-clear delta");
        assert!(!d.upsert.is_empty());
        assert!(d.removed.is_empty(), "post-clear delta has no removals");
    }
}
