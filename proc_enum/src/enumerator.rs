//! `ProcessEnumerator` — orchestrator that drives one tick of the
//! enumeration pipeline.
//!
//! ```text
//!   refresh_snapshot ──► walk_processes ──► commit_prev
//!         │                    │                  │
//!         │                    ├──► cache_name    └──► prev ↔ spare_prev swap
//!         │                    ├──► cache_bits
//!         │                    └──► detect_suspended
//!         └──► (every CACHE_PRUNE_INTERVAL ticks) prune_caches + maybe_shrink_buf
//! ```
//!
//! Windows-specific FFI is fully isolated in `crate::nt`; this file
//! contains only the orchestration + caching logic. The actual `unsafe`
//! NT-syscall walk lives below in `refresh_snapshot` with tightly-scoped
//! per-block SAFETY justifications, and the pure buffer parser lives
//! in `parse::Cursor::next` so it can be exercised by unit tests against
//! synthetic byte buffers on supported Windows targets — no live syscall required.

use crate::error::Error;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use crate::types::ProcStatus;
use crate::types::{ProcessDelta, ProcessInfo};
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use std::collections::HashMap;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use std::sync::Arc;

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use crate::nt::{
    CLIENT_ID, HANDLE, NtClose, NtOpenProcess, NtQueryInformationProcess, NtQuerySystemInformation,
    OBJECT_ATTRIBUTES, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TIMES_INFORMATION,
    PROCESS_WOW64_INFORMATION, PVOID, STATUS_INFO_LENGTH_MISMATCH,
    SYSTEM_PROCESS_INFORMATION_CLASS, ULONG,
};

// ─── Tunables ────────────────────────────────────────────────────────────────

/// Maximum allowed size for the syscall buffer (64 MiB). Prevents
/// unbounded memory growth if `NtQuerySystemInformation` reports an
/// unexpectedly large required size (e.g. an instrumentation driver
/// leaking entries).
pub const SYS_BUF_MAX: usize = 64 * 1024 * 1024;

/// Same as [`SYS_BUF_MAX`] but in mebibytes — used by `error::Display`
/// to keep the `mod error` self-contained.
pub(crate) const SYS_BUF_MAX_MIB: usize = SYS_BUF_MAX / (1024 * 1024);

/// Hard iteration cap on the linked-list walk. ≈ 10× any realistic
/// Windows process count — past this point the buffer is malformed.
pub const LINKED_LIST_MAX_ITERATIONS: usize = 1_000_000;

/// Max retries for the "fill the buffer, grow on `STATUS_INFO_LENGTH_MISMATCH`"
/// loop. Each retry doubles the buffer (bounded by [`SYS_BUF_MAX`]),
/// so 8 attempts covers a ~256× spike from steady state before we
/// surrender.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYSCALL_MAX_RETRIES: u32 = 8;

/// Prune dead PIDs from caches every N ticks. At 1 Hz polling this is
/// a 15-second amortisation window — small enough that name/bits caches
/// don't accumulate exit'd PIDs forever, large enough that the
/// `live_pids.sort_unstable() + retain` overhead amortises cleanly.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const CACHE_PRUNE_INTERVAL: u32 = 15;

/// Buffer-shrink threshold: at prune time, if `sys_buf.len()` is more
/// than `needed_now × this factor`, shrink it down to `needed_now × 2`.
/// Stops a transient process spike from holding RAM forever in
/// long-running daemons.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYS_BUF_SHRINK_RATIO: usize = 4;

/// Initial allocations (chosen so a typical 200-process Windows desktop
/// fits without re-grow on the first tick).
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const INITIAL_PROC_CAP: usize = 512;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const INITIAL_BUF_BYTES: usize = 512 * 1024;

/// Element size of [`Caches::sys_buf`] in bytes. `Vec<u64>` guarantees
/// 8-byte alignment which is exactly what a `&SYSTEM_PROCESS_INFORMATION`
/// reference into the buffer needs — the previous `Vec<u8>` layout was
/// technical UB (SPI's align-of is 8, `Vec<u8>` guarantees only 1).
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYS_BUF_ELEM: usize = std::mem::size_of::<u64>();

// ─── Fast non-cryptographic maps ─────────────────────────────────────────────

/// `HashMap` with `foldhash::fast::FixedState` — non-cryptographic,
/// Optimised for non-cryptographic PID keys. Used for every
/// PID-keyed map in the enumerator.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
type FxMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;

#[inline]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
fn fx_map_with_cap<K, V>(cap: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(cap, foldhash::fast::FixedState::default())
}

/// Value stored in [`Caches::prev`]: last-seen `(create_time, status, bits)`
/// per PID. `create_time` is part of the value (not the key) so a
/// recycled PID with a different birth timestamp is treated as a *new*
/// process in the delta — flipping status via PID reuse can't hide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct PrevEntry {
    create_time: i64,
    status: ProcStatus,
    bits: u8,
}

/// Value stored in [`Caches::names`]: the decoded name plus the
/// `create_time` it was decoded for. Lookup invalidates the entry when
/// the queried `create_time` differs — PID reuse can't return the
/// previous occupant's image name.
#[derive(Debug, Clone)]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct NameEntry {
    create_time: i64,
    name: Arc<str>,
}

/// Value stored in [`Caches::bits`]: bitness (`32` / `64`) plus the
/// `create_time` it was resolved for. Same PID-reuse-safety story as
/// [`NameEntry`]. Failures are NOT cached — a protected process that
/// denied `NtOpenProcess` will be re-probed each tick, but that's an
/// unavoidable price of not misclassifying protected 32-bit processes
/// as 64-bit forever.
#[derive(Debug, Clone, Copy)]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct BitsEntry {
    create_time: i64,
    bits: u8,
}

// ─── Caches (per-PID memoisation across ticks) ────────────────────────────────

/// Cross-tick state for [`ProcessEnumerator`]. Owns every reusable
/// allocation so the steady-state hot path produces at most one heap
/// alloc per tick (the returned `Vec<ProcessInfo>` in the by-value
/// `enumerate*` variants; the `_into` variants recycle the caller's Vec
/// too and hit zero allocations).
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct Caches {
    /// Reusable syscall buffer, `u64`-aligned so `&SYSTEM_PROCESS_INFORMATION`
    /// refs into it satisfy the struct's 8-byte alignment. Grows on
    /// demand up to [`SYS_BUF_MAX`]; the periodic prune step at every
    /// [`CACHE_PRUNE_INTERVAL`] ticks shrinks it back if it stays
    /// oversized vs the steady-state working set.
    ///
    /// Allocated as `Vec<u64>` (not `Box<[u64]>`) so `resize()` can grow
    /// it without wholesale reallocation whenever possible.
    sys_buf: Vec<u64>,
    /// PID → last-seen `(create_time, bits)`. See [`BitsEntry`].
    bits: FxMap<u32, BitsEntry>,
    /// PID → last-seen `(create_time, Arc<str>)`. See [`NameEntry`].
    names: FxMap<u32, NameEntry>,
    /// Previous tick's PID → `(create_time, status, bits)`. `None` until the
    /// first tick has been committed — distinguishing this from an empty
    /// `Some(map)` is what tells `enumerate_delta` to send a full
    /// snapshot rather than a real diff.
    prev: Option<FxMap<u32, PrevEntry>>,
    /// Empty scratch map kept around so each delta tick can build the
    /// new `prev` snapshot into an already-allocated map. On tick end
    /// we swap: this becomes the retired `prev`, retired `prev` becomes
    /// this. Zero allocations after the first tick.
    spare_prev: FxMap<u32, PrevEntry>,
    /// Tick counter — used for the prune cadence. Wraps at `u32::MAX`
    /// (≈ 136 years at 1 Hz polling). The wrap DOES shift the phase of
    /// `is_multiple_of(15)` — `2^32 mod 15 = 1` — but that just means
    /// the prune cadence skips one tick every ~4.5 billion ticks. Not
    /// worth defending against.
    tick: u32,
    /// Reusable buffer for the live-PID list — populated each tick,
    /// sorted at prune time, then `binary_search`-ed to retain only
    /// alive PIDs in `bits` / `names`.
    live_pids: Vec<u32>,
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    pending: Vec<parse::EntryView>,
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
impl Caches {
    fn new() -> Self {
        let initial_u64s = INITIAL_BUF_BYTES / SYS_BUF_ELEM;
        Self {
            // Pre-size so the first syscall doesn't need a `resize`.
            sys_buf: vec![0u64; initial_u64s],
            bits: fx_map_with_cap(INITIAL_PROC_CAP),
            names: fx_map_with_cap(INITIAL_PROC_CAP),
            prev: None,
            spare_prev: fx_map_with_cap(INITIAL_PROC_CAP),
            tick: 0,
            live_pids: Vec::with_capacity(INITIAL_PROC_CAP),
            #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
            pending: Vec::with_capacity(INITIAL_PROC_CAP),
        }
    }

    /// Drop every per-PID cache and forget the previous-tick snapshot.
    /// Reuses the underlying buffer allocations (name / bits maps stay
    /// heap-resident, only their entries are cleared). Callers use this
    /// after long inactivity so stale `Arc<str>` names from exit'd
    /// processes don't sit in memory.
    fn clear(&mut self) {
        self.bits.clear();
        self.names.clear();
        if let Some(mut prev) = self.prev.take() {
            prev.clear();
            self.spare_prev = prev;
        }
        self.spare_prev.clear();
        self.live_pids.clear();
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        self.pending.clear();
        // `tick` retained so prune cadence doesn't reset every clear
        // (e.g. someone calling `clear_cache` once a minute would
        // otherwise never reach the prune branch).
    }

    /// Run the periodic cache-prune step. Drops cache entries for PIDs
    /// that aren't in `self.live_pids` (sorted by caller) and shrinks
    /// the syscall buffer if it's grown well past the steady-state need.
    fn prune(&mut self, needed_now_bytes: usize) {
        debug_assert!(
            self.live_pids.windows(2).all(|w| w[0] <= w[1]),
            "live_pids must be sorted before prune (binary_search invariant)"
        );
        let live = &self.live_pids;
        self.bits.retain(|pid, _| live.binary_search(pid).is_ok());
        self.names.retain(|pid, _| live.binary_search(pid).is_ok());

        // Shrink sys_buf if capacity in BYTES is > 4× current need. Floor
        // at `needed_now × 2` so the very next tick doesn't immediately
        // re-grow on a one-row spike.
        let cap_bytes = self.sys_buf.len().saturating_mul(SYS_BUF_ELEM);
        if needed_now_bytes > 0 && cap_bytes > needed_now_bytes.saturating_mul(SYS_BUF_SHRINK_RATIO)
        {
            let new_bytes = needed_now_bytes.saturating_mul(2);
            let new_u64s = new_bytes.div_ceil(SYS_BUF_ELEM);
            self.sys_buf.truncate(new_u64s);
            self.sys_buf.shrink_to_fit();
        }
    }
}

// ─── Public type ──────────────────────────────────────────────────────────────

/// Process enumerator with delta support.
///
/// Call [`enumerate`](Self::enumerate) for a full snapshot, or
/// [`enumerate_delta`](Self::enumerate_delta) for incremental updates.
/// Both have `_into` counterparts that write into a caller-supplied
/// buffer so tight loops can amortise output-vector allocation as well.
///
/// Single-threaded: every method takes `&mut self`. `Send` is
/// auto-derived (no thread-pinned state) so the enumerator can be moved
/// between threads, just not shared concurrently.
pub struct ProcessEnumerator {
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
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
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
            caches: Caches::new(),
        }
    }

    /// Drop every per-PID cache + previous snapshot. Reuses the
    /// underlying buffer allocations.
    pub fn clear_cache(&mut self) {
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        self.caches.clear();
    }

    /// Number of distinct PIDs currently held in the name cache. Useful
    /// for diagnostic dashboards (cache pressure, leak detection).
    #[must_use]
    pub fn cache_size(&self) -> usize {
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        {
            self.caches.names.len()
        }
        #[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
        {
            0
        }
    }
}

// ─── Windows-only enumeration core ────────────────────────────────────────────

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
impl ProcessEnumerator {
    /// Full snapshot — every live process, sorted by `create_time` desc.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the underlying `NtQuerySystemInformation`
    /// dance fails, exceeds the buffer cap, or produces a malformed
    /// linked list.
    pub fn enumerate(&mut self) -> Result<Vec<ProcessInfo>, Error> {
        let mut out = Vec::with_capacity(INITIAL_PROC_CAP);
        self.enumerate_into(&mut out)?;
        Ok(out)
    }

    /// Same as [`enumerate`](Self::enumerate) but recycles the caller's
    /// output buffer. Clears `out` first (preserving capacity), then
    /// fills it. Zero heap allocations in steady state.
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_into(&mut self, out: &mut Vec<ProcessInfo>) -> Result<(), Error> {
        out.clear();
        let buf_bytes = self.refresh_snapshot()?;
        // Full-snapshot path: build every process, commit prev, sort.
        self.walk_and_collect_full(buf_bytes, out)?;
        self.finalise_tick(buf_bytes);
        out.sort_unstable_by_key(|p| (std::cmp::Reverse(p.create_time), p.pid));
        Ok(())
    }

    /// Incremental update. First call after `new()` (or after
    /// `clear_cache`) returns every live process in `upsert` and an
    /// empty `removed` — equivalent to a full snapshot. Subsequent calls
    /// return only PIDs that are new, exit'd, or flipped Running ↔
    /// Suspended, or whose bitness became known (PID reuse is detected
    /// via `create_time`).
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_delta(&mut self) -> Result<ProcessDelta, Error> {
        let mut delta = ProcessDelta::default();
        self.enumerate_delta_into(&mut delta)?;
        Ok(delta)
    }

    /// Same as [`enumerate_delta`](Self::enumerate_delta) but writes
    /// into the caller-supplied [`ProcessDelta`], recycling its `upsert`
    /// and `removed` vectors. Zero heap allocations in steady state.
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_delta_into(&mut self, delta: &mut ProcessDelta) -> Result<(), Error> {
        delta.upsert.clear();
        delta.removed.clear();
        delta.total = 0;
        let buf_bytes = self.refresh_snapshot()?;

        if self.caches.prev.is_none() {
            // First tick — synthesise a "full snapshot" delta.
            self.walk_and_collect_full(buf_bytes, &mut delta.upsert)?;
            delta.total = delta.upsert.len();
            self.finalise_tick(buf_bytes);
            // Full-snapshot upsert is sorted for cosmetic parity with
            // `enumerate_into`.
            delta
                .upsert
                .sort_unstable_by_key(|p| (std::cmp::Reverse(p.create_time), p.pid));
            return Ok(());
        }

        // Delta path — walk buffer, only emit new/changed to upsert.
        // Requires `caches.prev` to be `Some`; the branch above handles
        // the other case.
        let total = self.walk_and_collect_delta(buf_bytes, delta)?;
        delta.total = total;
        self.finalise_tick(buf_bytes);
        Ok(())
    }

    // ── Internal helpers ────────────────────────────────────────────

    /// Ensure `caches.sys_buf` holds a fresh
    /// `SystemProcessInformation` snapshot. Returns the number of
    /// meaningful bytes the kernel wrote (may be less than
    /// `sys_buf.len() * 8`).
    ///
    /// Uses a single syscall in steady state — the buffer is called
    /// with the current capacity; a `STATUS_INFO_LENGTH_MISMATCH` reply
    /// triggers a grow-and-retry (bounded by [`SYSCALL_MAX_RETRIES`]
    /// and [`SYS_BUF_MAX`]).
    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn refresh_snapshot(&mut self) -> Result<usize, Error> {
        let mut attempts: u32 = 0;
        loop {
            attempts += 1;
            let buf_bytes = self.caches.sys_buf.len().saturating_mul(SYS_BUF_ELEM);
            let mut return_length: ULONG = 0;

            // SAFETY: Vec<u64> выровнен для NT-layout; буфер и return_length доступны для записи, размеры ограничены SYS_BUF_MAX.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION_CLASS,
                    self.caches.sys_buf.as_mut_ptr().cast::<std::ffi::c_void>() as PVOID,
                    buf_bytes as ULONG,
                    &raw mut return_length,
                )
            };

            if status == STATUS_INFO_LENGTH_MISMATCH {
                if attempts >= SYSCALL_MAX_RETRIES {
                    return Err(Error::SyscallFailed(status));
                }
                // Grow: prefer the kernel's hint; else double. Add
                // 64 KiB of slop so a process spawning between the
                // failed call and the retry doesn't trigger another
                // mismatch.
                let hinted = return_length as usize;
                let doubled = buf_bytes.saturating_mul(2);
                if hinted > SYS_BUF_MAX || buf_bytes >= SYS_BUF_MAX {
                    return Err(Error::BufferTooLarge(
                        hinted.max(buf_bytes.saturating_add(1)),
                    ));
                }
                let target = hinted.max(doubled).saturating_add(0x10000).min(SYS_BUF_MAX);
                let new_u64s = target.div_ceil(SYS_BUF_ELEM);
                self.caches.sys_buf.resize(new_u64s, 0);
                continue;
            }
            if status < 0 {
                return Err(Error::SyscallFailed(status));
            }
            let written = return_length as usize;
            if written == 0 || written > buf_bytes {
                return Err(Error::MalformedBuffer(written));
            }
            return Ok(written);
        }
    }

    /// Snapshot the raw pointer + usable byte length of `sys_buf`. Both
    /// are `usize` values — no borrow of `self` — so cache mutations
    /// can run alongside subsequent byte-slice reconstructions. The
    /// pointer stays valid for the whole tick because `sys_buf` isn't
    /// resized after `refresh_snapshot` returns.
    fn sys_buf_view(&self, buf_bytes: usize) -> (usize, usize) {
        let total_bytes = self.caches.sys_buf.len().saturating_mul(SYS_BUF_ELEM);
        let usable = buf_bytes.min(total_bytes);
        (self.caches.sys_buf.as_ptr() as usize, usable)
    }

    /// Full-snapshot walk: every process becomes a `ProcessInfo`,
    /// `caches.spare_prev` collects the new `(pid → PrevEntry)` map
    /// which `finalise_tick` promotes to `caches.prev`.
    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn read_entries(&mut self, buf_bytes: usize) -> Result<Vec<parse::EntryView>, Error> {
        let (buf_start_addr, buf_len) = self.sys_buf_view(buf_bytes);
        let mut pending = std::mem::take(&mut self.caches.pending);
        pending.clear();
        self.caches.spare_prev.clear();
        let result = (|| {
            // SAFETY: буфер принадлежит sys_buf и не изменяется до конца разбора.
            // Срез не переживает эту область; чтение NT-layout требует FFI.
            let buf = unsafe { std::slice::from_raw_parts(buf_start_addr as *const u8, buf_len) };
            let mut cursor = parse::Cursor::new(buf, LINKED_LIST_MAX_ITERATIONS);
            loop {
                let offset = cursor.offset();
                let Some(entry) = cursor.next()? else { break };
                if self
                    .caches
                    .spare_prev
                    .insert(
                        entry.pid,
                        PrevEntry {
                            create_time: entry.create_time,
                            status: entry.status,
                            bits: 0,
                        },
                    )
                    .is_some()
                {
                    return Err(Error::MalformedBuffer(offset));
                }
                pending.push(entry);
            }
            Ok(())
        })();
        if let Err(error) = result {
            pending.clear();
            self.caches.pending = pending;
            self.caches.spare_prev.clear();
            return Err(error);
        }
        self.caches.live_pids.clear();
        self.caches
            .live_pids
            .extend(pending.iter().map(|entry| entry.pid));
        Ok(pending)
    }

    fn walk_and_collect_full(
        &mut self,
        buf_bytes: usize,
        out: &mut Vec<ProcessInfo>,
    ) -> Result<(), Error> {
        let (buf_start_addr, buf_len) = self.sys_buf_view(buf_bytes);
        let mut pending = self.read_entries(buf_bytes)?;
        out.reserve(pending.len());
        for entry in &pending {
            let name =
                self.resolve_name(entry.pid, entry.create_time, entry, buf_start_addr, buf_len);
            let bits = self.get_or_cache_bits(entry.pid, entry.create_time);
            self.caches.spare_prev.insert(
                entry.pid,
                PrevEntry {
                    create_time: entry.create_time,
                    status: entry.status,
                    bits,
                },
            );
            out.push(ProcessInfo {
                pid: entry.pid,
                name,
                bits,
                status: entry.status,
                create_time: entry.create_time,
            });
        }
        pending.clear();
        self.caches.pending = pending;
        Ok(())
    }

    /// Разбор полностью завершается до публикации: ошибка не заменяет prev
    /// частичным снимком. Неизвестная разрядность проверяется повторно.
    fn walk_and_collect_delta(
        &mut self,
        buf_bytes: usize,
        delta: &mut ProcessDelta,
    ) -> Result<usize, Error> {
        let (buf_start_addr, buf_len) = self.sys_buf_view(buf_bytes);
        let mut pending = self.read_entries(buf_bytes)?;
        let total = pending.len();
        for entry in &pending {
            let bits = self.get_or_cache_bits(entry.pid, entry.create_time);
            let signature = PrevEntry {
                create_time: entry.create_time,
                status: entry.status,
                bits,
            };
            let prev = self.caches.prev.as_ref().expect("delta requires prev");
            let changed = prev.get(&entry.pid) != Some(&signature);
            self.caches.spare_prev.insert(entry.pid, signature);
            if changed {
                let name =
                    self.resolve_name(entry.pid, entry.create_time, entry, buf_start_addr, buf_len);
                delta.upsert.push(ProcessInfo {
                    pid: entry.pid,
                    name,
                    bits,
                    status: entry.status,
                    create_time: entry.create_time,
                });
            }
        }
        for &pid in self
            .caches
            .prev
            .as_ref()
            .expect("delta requires prev")
            .keys()
        {
            if !self.caches.spare_prev.contains_key(&pid) {
                delta.removed.push(pid);
            }
        }
        delta
            .upsert
            .sort_unstable_by_key(|p| (std::cmp::Reverse(p.create_time), p.pid));
        delta.removed.sort_unstable();
        pending.clear();
        self.caches.pending = pending;
        Ok(total)
    }

    /// Post-walk bookkeeping: swap `spare_prev` into `prev`, run the
    /// periodic prune step.
    fn finalise_tick(&mut self, buf_bytes: usize) {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        // Rotate prev ↔ spare_prev. `prev` is None on the very first
        // tick — take `spare_prev` directly then.
        let mut old_prev = self
            .caches
            .prev
            .take()
            .unwrap_or_else(|| fx_map_with_cap(INITIAL_PROC_CAP));
        old_prev.clear();
        // `spare_prev` currently holds the freshly-built new snapshot.
        // Swap: `prev` becomes new, `spare_prev` becomes cleared old.
        std::mem::swap(&mut old_prev, &mut self.caches.spare_prev);
        self.caches.prev = Some(old_prev);

        if self.caches.tick.is_multiple_of(CACHE_PRUNE_INTERVAL) {
            self.caches.live_pids.sort_unstable();
            self.caches.prune(buf_bytes);
        }
    }

    /// Cache lookup for the image name, keyed by `(pid, create_time)`.
    /// Reconstructs a byte-slice view of `sys_buf` internally so the
    /// call site doesn't have to hold an immutable borrow of `self`
    /// (which would collide with the cache-map mutation below).
    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn resolve_name(
        &mut self,
        pid: u32,
        create_time: i64,
        entry: &parse::EntryView,
        buf_start_addr: usize,
        buf_len: usize,
    ) -> Arc<str> {
        if let Some(cached) = self.caches.names.get(&pid)
            && cached.create_time == create_time
        {
            return Arc::clone(&cached.name);
        }
        // Cold path — decode UTF-16 then cache. `image_name_slice_in`
        // bounds-checks the kernel-supplied pointer against the buffer.
        // SAFETY: `buf_start_addr..+buf_len` is the same syscall buffer
        // we've been walking; nothing mutates `caches.sys_buf` on this
        // call path. The slice is local to this fn.
        let buf: &[u8] =
            // SAFETY: Адрес и длина принадлежат sys_buf; буфер не перераспределяется и не изменяется при записи других caches.
            unsafe { std::slice::from_raw_parts(buf_start_addr as *const u8, buf_len) };
        let decoded: Arc<str> = match entry.image_name_slice_in(buf, buf_start_addr) {
            Some(u16_slice) if !u16_slice.is_empty() => {
                Arc::from(String::from_utf16_lossy(u16_slice).into_boxed_str())
            }
            _ => match pid {
                0 => Arc::from("System Idle Process"),
                4 => Arc::from("System"),
                _ => Arc::from(format!("PID {pid}")),
            },
        };
        self.caches.names.insert(
            pid,
            NameEntry {
                create_time,
                name: Arc::clone(&decoded),
            },
        );
        decoded
    }

    /// Cache lookup for the process bitness, keyed by `(pid, create_time)`.
    /// Failed probes are NOT cached (see [`BitsEntry`] docs).
    fn get_or_cache_bits(&mut self, pid: u32, create_time: i64) -> u8 {
        if let Some(cached) = self.caches.bits.get(&pid)
            && cached.create_time == create_time
        {
            return cached.bits;
        }
        // Not cached, or create_time mismatch: re-probe.
        match query_process_bits(pid, create_time) {
            Some(bits) => {
                self.caches
                    .bits
                    .insert(pid, BitsEntry { create_time, bits });
                bits
            }
            None => {
                // Drop any stale entry so a permission grant on a
                // future tick actually takes effect.
                self.caches.bits.remove(&pid);
                // Public contract: `0` = unknown. Preserves the type
                // (u8) without lying about the process's bitness.
                0
            }
        }
    }
}

// ─── Non-Windows / unsupported-arch stubs ─────────────────────────────────────

#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
impl ProcessEnumerator {
    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate(&mut self) -> Result<Vec<ProcessInfo>, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_into(&mut self, out: &mut Vec<ProcessInfo>) -> Result<(), Error> {
        out.clear();
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_delta(&mut self) -> Result<ProcessDelta, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_delta_into(&mut self, delta: &mut ProcessDelta) -> Result<(), Error> {
        delta.upsert.clear();
        delta.removed.clear();
        delta.total = 0;
        Err(Error::NotSupported)
    }
}

// ─── Pure buffer parser (Windows-only — SPI/STI are FFI structs) ─────────────
//
// This module is the whole reason unit tests can hit the walk logic
// without spawning `NtQuerySystemInformation` — every bounds check is
// against a plain `&[u8]`, and the public `EntryView` carries only
// primitive fields.

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
pub(crate) mod parse {
    use super::Error;
    use crate::nt::{
        SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION, THREAD_STATE_WAITING,
        THREAD_WAIT_REASON_SUSPENDED,
    };
    use crate::types::ProcStatus;

    /// Parsed per-record fields — extracted from the FFI struct as
    /// primitives so the walker can build higher-level `ProcessInfo`s
    /// without holding an unsafe reference across cache mutations.
    #[derive(Debug, Clone)]
    pub struct EntryView {
        pub pid: u32,
        pub create_time: i64,
        pub status: ProcStatus,
        /// `ImageName.Buffer` as a raw address (kernel-provided). We
        /// keep it as `usize` (not a pointer) so `EntryView` is `Send`
        /// / `Sync` / trivial to construct in tests.
        image_name_buf_addr: usize,
        /// Length in *bytes* of the UTF-16 string that
        /// `image_name_buf_addr` points to.
        image_name_len_bytes: u16,
    }

    impl EntryView {
        /// If the record's `ImageName.Buffer` pointer sits inside the
        /// syscall buffer (`buf_start_addr..buf_start_addr + buf.len()`)
        /// and the declared length fits, return the corresponding
        /// `&[u16]` slice. Otherwise return `None` — the caller falls
        /// back to a synthetic name.
        ///
        /// This function does NOT dereference an out-of-range pointer.
        // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
        #[allow(unsafe_code)]
        pub fn image_name_slice_in<'a>(
            &self,
            buf: &'a [u8],
            buf_start_addr: usize,
        ) -> Option<&'a [u16]> {
            if self.image_name_buf_addr == 0 || self.image_name_len_bytes == 0 {
                return None;
            }
            let name_addr = self.image_name_buf_addr;
            let name_len = self.image_name_len_bytes as usize;
            // The pointer must sit inside `buf`.
            let offset = name_addr.checked_sub(buf_start_addr)?;
            let end = offset.checked_add(name_len)?;
            if end > buf.len() {
                return None;
            }
            // UTF-16 alignment: the pointer must be `u16`-aligned.
            if !name_addr.is_multiple_of(std::mem::align_of::<u16>()) {
                return None;
            }
            let byte_slice = buf.get(offset..end)?;
            // SAFETY: Срез ограничен buf; align_to проверяет действительное выравнивание и хвост, u16 допускает все битовые шаблоны.
            let (head, u16_slice, tail) = unsafe { byte_slice.align_to::<u16>() };
            if !head.is_empty() || !tail.is_empty() {
                return None;
            }
            Some(u16_slice)
        }
    }

    /// Iterator-style cursor over the `SYSTEM_PROCESS_INFORMATION`
    /// linked list embedded in a byte buffer. Every step performs
    /// structural bounds checks (header fits, `NextEntryOffset`
    /// monotone-forward, thread array within record slot) so malformed
    /// buffers produce [`Error::MalformedBuffer`] rather than UB.
    pub(crate) struct Cursor<'a> {
        buf: &'a [u8],
        offset: usize,
        max_iterations: usize,
        iteration: usize,
        finished: bool,
    }

    impl<'a> Cursor<'a> {
        pub fn new(buf: &'a [u8], max_iterations: usize) -> Self {
            Self {
                buf,
                offset: 0,
                max_iterations,
                iteration: 0,
                finished: false,
            }
        }

        pub fn offset(&self) -> usize {
            self.offset
        }

        /// Parse the next entry. Returns:
        /// * `Ok(Some(entry))` — one process record.
        /// * `Ok(None)` — end of list (either the final record's
        ///   `NextEntryOffset` was 0). Truncation is an error.
        /// * `Err(...)` — bounds check failure or iteration cap hit.
        // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
        #[allow(unsafe_code)]
        pub fn next(&mut self) -> Result<Option<EntryView>, Error> {
            if self.finished {
                return Ok(None);
            }
            self.iteration += 1;
            if self.iteration > self.max_iterations {
                return Err(Error::KernelLinkedListLoop(self.max_iterations));
            }

            let header_size = std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
            let thread_size = std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();

            // Header bounds.
            let hdr_end = self
                .offset
                .checked_add(header_size)
                .ok_or(Error::MalformedBuffer(self.offset))?;
            if hdr_end > self.buf.len() {
                return Err(Error::MalformedBuffer(self.offset));
            }

            // SAFETY: Полный заголовок помещается в buf; read_unaligned копирует FFI-структуру без ссылок и не разыменовывает её указатели.
            let spi: SYSTEM_PROCESS_INFORMATION = unsafe {
                self.buf
                    .as_ptr()
                    .add(self.offset)
                    .cast::<SYSTEM_PROCESS_INFORMATION>()
                    .read_unaligned()
            };

            // The slot this record OCCUPIES: from `offset` to either
            // `offset + NextEntryOffset` (if non-zero) or the buffer
            // end (last record).
            let is_last = spi.NextEntryOffset == 0;
            let record_end = if is_last {
                self.buf.len()
            } else {
                let next_offset = spi.NextEntryOffset as usize;
                if next_offset < header_size {
                    // Non-terminal record whose next-pointer would
                    // overlap its own header — corrupt buffer.
                    return Err(Error::MalformedBuffer(self.offset));
                }
                let abs_end = self
                    .offset
                    .checked_add(next_offset)
                    .ok_or(Error::MalformedBuffer(self.offset))?;
                if abs_end
                    .checked_add(header_size)
                    .is_none_or(|end| end > self.buf.len())
                {
                    return Err(Error::MalformedBuffer(self.offset));
                }
                abs_end
            };

            // Thread array: fits entirely within the record slot
            // (before `NextEntryOffset` on non-terminal records,
            // before buffer-end on the last record).
            let thread_count = spi.NumberOfThreads as usize;
            let threads_bytes = thread_count.saturating_mul(thread_size);
            let threads_available = record_end.saturating_sub(hdr_end);
            if threads_bytes > threads_available {
                return Err(Error::MalformedBuffer(self.offset));
            }

            // Suspended-status probe.
            let status = if thread_count == 0 {
                // Zero-thread processes are transient teardown states.
                ProcStatus::Running
            } else {
                let mut all_suspended = true;
                for i in 0..thread_count {
                    let t_off = hdr_end + i * thread_size;
                    // SAFETY: Массив потоков целиком проверен внутри текущей записи; read_unaligned не требует выравнивания.
                    let ti: SYSTEM_THREAD_INFORMATION = unsafe {
                        self.buf
                            .as_ptr()
                            .add(t_off)
                            .cast::<SYSTEM_THREAD_INFORMATION>()
                            .read_unaligned()
                    };
                    if ti.ThreadState != THREAD_STATE_WAITING
                        || ti.WaitReason != THREAD_WAIT_REASON_SUSPENDED
                    {
                        all_suspended = false;
                        break;
                    }
                }
                if all_suspended {
                    ProcStatus::Suspended
                } else {
                    ProcStatus::Running
                }
            };

            let entry = EntryView {
                pid: spi.UniqueProcessId as u32,
                create_time: spi.CreateTime,
                status,
                image_name_buf_addr: spi.ImageName.Buffer as usize,
                image_name_len_bytes: spi.ImageName.Length,
            };

            if entry.image_name_len_bytes > spi.ImageName.MaximumLength
                || (entry.image_name_len_bytes != 0
                    && entry
                        .image_name_slice_in(self.buf, self.buf.as_ptr() as usize)
                        .is_none())
                || usize::try_from(entry.pid).ok() != Some(spi.UniqueProcessId)
            {
                return Err(Error::MalformedBuffer(self.offset));
            }

            if is_last {
                self.finished = true;
            } else {
                self.offset = record_end;
            }
            Ok(Some(entry))
        }
    }
}

// ─── Free-standing helpers (Windows-only) ────────────────────────────────────

/// Probe `pid`'s WoW64 status. Returns:
///
/// * `Some(64)` for system PIDs ≤ 4 (always 64-bit on x64 Windows).
/// * `Some(32)` if `ProcessWow64Information` reports a non-null PEB
///   (= 32-bit process running under WoW64).
/// * Native OS bitness if it reports null (32 or 64).
/// * `None` when `NtOpenProcess` fails (denied permission, dead PID).
///   Callers do NOT cache the fallback so protected-process denials
///   don't get frozen into a wrong bitness classification forever.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
// Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
#[allow(unsafe_code)]
fn query_process_bits(pid: u32, create_time: i64) -> Option<u8> {
    if pid <= 4 {
        return native_bits();
    }
    // SAFETY: Все NT-выходы имеют точный размер и допустимые битовые шаблоны; каждый успешный NtOpenProcess закрывается на всех путях.
    unsafe {
        let mut handle: HANDLE = std::ptr::null_mut();
        let mut client_id = CLIENT_ID {
            UniqueProcess: pid as usize as HANDLE,
            UniqueThread: std::ptr::null_mut(),
        };
        let mut oa: OBJECT_ATTRIBUTES = std::mem::zeroed();
        oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as ULONG;

        let status = NtOpenProcess(
            &raw mut handle,
            PROCESS_QUERY_LIMITED_INFORMATION,
            &raw mut oa,
            &raw mut client_id,
        );
        if status < 0 || handle.is_null() {
            return None;
        }

        // ProcessTimes (4) связывает открытый HANDLE с именно тем процессом,
        // который был в снимке: PID мог уже достаться новому процессу.
        let mut times = [0i64; 4];
        let mut ret_len: ULONG = 0;
        let status = NtQueryInformationProcess(
            handle,
            PROCESS_TIMES_INFORMATION,
            times.as_mut_ptr().cast::<std::ffi::c_void>() as PVOID,
            std::mem::size_of_val(&times) as ULONG,
            &raw mut ret_len,
        );
        if status < 0
            || ret_len as usize != std::mem::size_of_val(&times)
            || times[0] != create_time
        {
            NtClose(handle);
            return None;
        }
        let mut is_wow64: usize = 0;
        let mut ret_len: ULONG = 0;
        let status = NtQueryInformationProcess(
            handle,
            PROCESS_WOW64_INFORMATION,
            (&raw mut is_wow64).cast::<std::ffi::c_void>() as PVOID,
            std::mem::size_of::<usize>() as ULONG,
            &raw mut ret_len,
        );
        NtClose(handle);

        if status < 0 || ret_len as usize != std::mem::size_of::<usize>() {
            return None;
        }
        if is_wow64 != 0 {
            Some(32)
        } else {
            native_bits()
        }
    }
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
// Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
#[allow(unsafe_code)]
fn native_bits() -> Option<u8> {
    #[cfg(target_arch = "x86_64")]
    {
        Some(64)
    }
    #[cfg(target_arch = "x86")]
    {
        static BITS: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
        *BITS.get_or_init(|| {
            let mut wow64 = 0usize;
            let mut length = 0;
            // SAFETY: -1 — псевдодескриптор текущего процесса; выходные
            // адреса указывают на живые значения нужного размера. Это
            // единственный NT-запрос для определения native/WoW64 host.
            let status = unsafe {
                NtQueryInformationProcess(
                    usize::MAX as HANDLE,
                    PROCESS_WOW64_INFORMATION,
                    (&raw mut wow64).cast::<std::ffi::c_void>() as PVOID,
                    std::mem::size_of::<usize>() as ULONG,
                    &raw mut length,
                )
            };
            (status >= 0 && length as usize == std::mem::size_of::<usize>())
                .then_some(if wow64 == 0 { 32 } else { 64 })
        })
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod xplat_tests {
    use super::*;

    #[test]
    fn enumerator_default_state_is_clean() {
        let mut e = ProcessEnumerator::default();
        assert_eq!(e.cache_size(), 0);
        e.clear_cache();
        assert_eq!(e.cache_size(), 0);
    }

    #[test]
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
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
        assert!(c.spare_prev.is_empty());
    }

    #[test]
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    fn sys_buf_is_u64_aligned() {
        // The safety story for the walk depends on `sys_buf`'s raw
        // pointer being `u64`-aligned. `Vec<u64>` guarantees this by
        // construction; a regression to `Vec<u8>` would break the
        // alignment assumption silently.
        let c = Caches::new();
        let addr = c.sys_buf.as_ptr() as usize;
        assert_eq!(addr % std::mem::align_of::<u64>(), 0);
    }
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64"), test))]
mod parse_tests {
    //! Unit tests for the pure buffer walker. Synthesise SPI/STI byte
    //! blobs by hand and drive `parse::Cursor` over them — every branch
    //! (well-formed, truncated header, self-overlapping next-offset,
    //! oversized thread array, end-of-buffer wrap) exercised without a
    //! live syscall.

    use super::parse::{Cursor, EntryView};
    use super::*;
    use crate::nt::SYSTEM_PROCESS_INFORMATION;
    use std::mem::size_of;

    /// Serialise an SPI header into a byte buffer at `offset`.
    ///
    /// # Safety
    ///
    /// The test constructs `spi` locally and copies it via
    /// `to_ne_bytes`-style raw bytes; the buffer must be large enough
    /// (asserted).
    fn write_spi(buf: &mut [u8], offset: usize, spi: &SYSTEM_PROCESS_INFORMATION) {
        // Отдельные поля не читают неинициализированный padding repr(C).
        macro_rules! field {
            ($field:ident, $value:expr) => {{
                let bytes = $value.to_ne_bytes();
                let start = offset + std::mem::offset_of!(SYSTEM_PROCESS_INFORMATION, $field);
                buf[start..start + bytes.len()].copy_from_slice(&bytes);
            }};
        }
        field!(NextEntryOffset, spi.NextEntryOffset);
        field!(NumberOfThreads, spi.NumberOfThreads);
        field!(CreateTime, spi.CreateTime);
        field!(UniqueProcessId, spi.UniqueProcessId);
        let image = offset + std::mem::offset_of!(SYSTEM_PROCESS_INFORMATION, ImageName);
        let length = spi.ImageName.Length.to_ne_bytes();
        buf[image..image + 2].copy_from_slice(&length);
        buf[image + 2..image + 4].copy_from_slice(&spi.ImageName.MaximumLength.to_ne_bytes());
        let start = image + std::mem::offset_of!(crate::nt::UNICODE_STRING, Buffer);
        let pointer = (spi.ImageName.Buffer as usize).to_ne_bytes();
        buf[start..start + pointer.len()].copy_from_slice(&pointer);
    }

    fn make_spi(
        pid: u32,
        create_time: i64,
        next_entry_offset: u32,
        threads: u32,
    ) -> SYSTEM_PROCESS_INFORMATION {
        SYSTEM_PROCESS_INFORMATION {
            NextEntryOffset: next_entry_offset,
            NumberOfThreads: threads,
            CreateTime: create_time,
            UniqueProcessId: pid as usize,
            ..SYSTEM_PROCESS_INFORMATION::default()
        }
    }

    #[test]
    fn empty_buffer_is_malformed() {
        let buf: [u8; 0] = [];
        let mut cursor = Cursor::new(&buf, 100);
        assert!(matches!(cursor.next(), Err(Error::MalformedBuffer(0))));
    }

    #[test]
    fn single_entry_terminating() {
        let mut buf = vec![0u8; size_of::<SYSTEM_PROCESS_INFORMATION>()];
        let spi = make_spi(1234, 42, 0, 0);
        write_spi(&mut buf, 0, &spi);

        let mut cursor = Cursor::new(&buf, 100);
        let e: EntryView = cursor.next().unwrap().unwrap();
        assert_eq!(e.pid, 1234);
        assert_eq!(e.create_time, 42);
        assert_eq!(e.status, ProcStatus::Running); // zero threads → Running
        assert!(cursor.next().unwrap().is_none());
    }

    fn snapshot(enumerator: &mut ProcessEnumerator, records: &[(u32, i64)]) -> usize {
        let size = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut bytes = vec![0; size * records.len()];
        for (index, &(pid, time)) in records.iter().enumerate() {
            let next = if index + 1 == records.len() {
                0
            } else {
                size as u32
            };
            write_spi(&mut bytes, index * size, &make_spi(pid, time, next, 0));
        }
        enumerator.caches.sys_buf = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_ne_bytes(*chunk))
            .collect();
        bytes.len()
    }

    #[test]
    fn delta_reports_pid_reuse_bitness_retry_and_removals() {
        let mut enumerator = ProcessEnumerator::new();
        let size = snapshot(&mut enumerator, &[(42, 1), (46, 1)]);
        let mut delta = ProcessDelta::default();
        enumerator
            .walk_and_collect_full(size, &mut delta.upsert)
            .unwrap();
        enumerator.finalise_tick(size);
        let name = Arc::clone(&delta.upsert[0].name);
        assert_eq!(delta.upsert[0].bits, 0);
        enumerator.caches.bits.insert(
            42,
            BitsEntry {
                create_time: 1,
                bits: 32,
            },
        );
        delta.upsert.clear();
        enumerator.walk_and_collect_delta(size, &mut delta).unwrap();
        assert_eq!(delta.upsert.len(), 1);
        assert_eq!(delta.upsert[0].bits, 32);
        assert!(Arc::ptr_eq(&name, &delta.upsert[0].name));
        enumerator.finalise_tick(size);
        let size = snapshot(&mut enumerator, &[(42, 2)]);
        delta.upsert.clear();
        delta.removed.clear();
        enumerator.walk_and_collect_delta(size, &mut delta).unwrap();
        assert_eq!(delta.removed, [46]);
        assert_eq!(delta.upsert[0].create_time, 2);
        assert_eq!(delta.upsert[0].bits, 0);
        assert!(!Arc::ptr_eq(&name, &delta.upsert[0].name));
    }

    #[test]
    fn malformed_snapshot_keeps_previous_state_and_reusable_scratch() {
        let mut enumerator = ProcessEnumerator::new();
        let size = snapshot(&mut enumerator, &[(42, 1)]);
        enumerator
            .walk_and_collect_full(size, &mut Vec::new())
            .unwrap();
        enumerator.finalise_tick(size);
        let before = enumerator.caches.prev.clone();
        let capacity = enumerator.caches.pending.capacity();
        let size = snapshot(&mut enumerator, &[(42, 1), (42, 2)]);
        let mut delta = ProcessDelta::default();
        assert!(matches!(
            enumerator.walk_and_collect_delta(size, &mut delta),
            Err(Error::MalformedBuffer(_))
        ));
        assert_eq!(enumerator.caches.prev, before);
        assert!(delta.upsert.is_empty());
        assert!(delta.removed.is_empty());
        assert!(enumerator.caches.pending.capacity() >= capacity);
        let size = snapshot(&mut enumerator, &[(42, 1)]);
        enumerator.walk_and_collect_delta(size, &mut delta).unwrap();
        assert!(delta.upsert.is_empty());
    }

    #[test]
    fn linked_list_requires_complete_terminal_record() {
        let size = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut bytes = vec![0; size + size - 1];
        write_spi(&mut bytes, 0, &make_spi(42, 0, size as u32, 0));
        assert!(matches!(
            Cursor::new(&bytes, 100).next(),
            Err(Error::MalformedBuffer(0))
        ));
    }

    #[test]
    fn odd_or_misaligned_image_name_is_rejected() {
        let size = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut bytes = vec![0; size + 8];
        for (offset, length) in [(size, 3u16), (size + 1, 2)] {
            let mut record = make_spi(42, 0, 0, 0);
            record.ImageName.Buffer = (bytes.as_ptr() as usize + offset) as *mut u16;
            record.ImageName.Length = length;
            record.ImageName.MaximumLength = length;
            write_spi(&mut bytes, 0, &record);
            assert!(matches!(
                Cursor::new(&bytes, 100).next(),
                Err(Error::MalformedBuffer(0))
            ));
        }
    }

    #[test]
    fn suspended_requires_every_thread_to_be_waiting_for_suspend() {
        use crate::nt::SYSTEM_THREAD_INFORMATION as Thread;
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let thread_size = size_of::<Thread>();
        let mut bytes = vec![0; header + 2 * thread_size];
        write_spi(&mut bytes, 0, &make_spi(42, 0, 0, 2));
        for index in 0..2 {
            for (field, value) in [
                (std::mem::offset_of!(Thread, ThreadState), 5u32),
                (std::mem::offset_of!(Thread, WaitReason), 5),
            ] {
                let start = header + index * thread_size + field;
                bytes[start..start + 4].copy_from_slice(&value.to_ne_bytes());
            }
        }
        assert_eq!(
            Cursor::new(&bytes, 100).next().unwrap().unwrap().status,
            ProcStatus::Suspended
        );
        let start = header + thread_size + std::mem::offset_of!(Thread, WaitReason);
        bytes[start..start + 4].copy_from_slice(&0u32.to_ne_bytes());
        assert_eq!(
            Cursor::new(&bytes, 100).next().unwrap().unwrap().status,
            ProcStatus::Running
        );
    }

    #[test]
    fn truncated_header_is_malformed() {
        let buf = vec![0u8; size_of::<SYSTEM_PROCESS_INFORMATION>() - 1];
        let mut cursor = Cursor::new(&buf, 100);
        assert!(matches!(cursor.next(), Err(Error::MalformedBuffer(0))));
    }

    #[test]
    fn self_overlapping_next_offset_errors() {
        // NextEntryOffset < header_size — the "next" record would
        // overlap this record's header. Must reject.
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let bad_offset = (header / 2) as u32; // strictly < header
        let mut buf = vec![0u8; 4 * header];
        let spi = make_spi(1, 0, bad_offset, 0);
        write_spi(&mut buf, 0, &spi);

        let mut cursor = Cursor::new(&buf, 100);
        let err = cursor.next().unwrap_err();
        assert!(matches!(err, Error::MalformedBuffer(_)));
    }

    #[test]
    fn next_offset_past_buffer_end_errors() {
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut buf = vec![0u8; 2 * header];
        // Say NextEntryOffset = 4× header — extends far past the buffer.
        let spi = make_spi(1, 0, (4 * header) as u32, 0);
        write_spi(&mut buf, 0, &spi);

        let mut cursor = Cursor::new(&buf, 100);
        assert!(matches!(
            cursor.next().unwrap_err(),
            Error::MalformedBuffer(_)
        ));
    }

    #[test]
    fn thread_array_overflow_errors() {
        // Last record (NextEntryOffset == 0). Buffer size = 1 × header —
        // NO room for the threads. But `NumberOfThreads = 5` claims 5
        // trailing thread structs. Must reject.
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut buf = vec![0u8; header];
        let spi = make_spi(1, 0, 0, 5);
        write_spi(&mut buf, 0, &spi);

        let mut cursor = Cursor::new(&buf, 100);
        assert!(matches!(
            cursor.next().unwrap_err(),
            Error::MalformedBuffer(_)
        ));
    }

    #[test]
    fn two_entry_chain_walks_correctly() {
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut buf = vec![0u8; 2 * header];

        let spi1 = make_spi(100, 1000, header as u32, 0);
        let spi2 = make_spi(200, 2000, 0, 0);
        write_spi(&mut buf, 0, &spi1);
        write_spi(&mut buf, header, &spi2);

        let mut cursor = Cursor::new(&buf, 100);
        let e1 = cursor.next().unwrap().unwrap();
        assert_eq!(e1.pid, 100);
        assert_eq!(e1.create_time, 1000);
        let e2 = cursor.next().unwrap().unwrap();
        assert_eq!(e2.pid, 200);
        assert_eq!(e2.create_time, 2000);
        assert!(cursor.next().unwrap().is_none());
    }

    #[test]
    fn iteration_cap_produces_loop_error() {
        // Fill a buffer with tiny non-terminal records so the cursor
        // would keep looping past the cap. NextEntryOffset = header
        // (the minimum legal non-terminal value) keeps the record
        // shape valid, so the ONLY termination is the iteration cap.
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let entries = 50;
        let mut buf = vec![0u8; entries * header];
        for i in 0..entries {
            let next = if i == entries - 1 { 0 } else { header as u32 };
            let spi = make_spi(i as u32 + 1, 0, next, 0);
            write_spi(&mut buf, i * header, &spi);
        }
        let mut cursor = Cursor::new(&buf, 5);
        for _ in 0..5 {
            let _ = cursor.next();
        }
        // The 6th iteration must trip the cap.
        assert!(matches!(
            cursor.next().unwrap_err(),
            Error::KernelLinkedListLoop(5)
        ));
    }

    #[test]
    fn image_name_out_of_range_is_malformed() {
        // Point ImageName.Buffer completely outside the syscall buffer.
        // `image_name_slice_in` must not dereference the raw pointer.
        let header = size_of::<SYSTEM_PROCESS_INFORMATION>();
        let mut buf = vec![0u8; header];
        let mut spi = make_spi(42, 0, 0, 0);
        // A wild kernel-space-ish pointer that definitely isn't in
        // our test buffer's address range.
        spi.ImageName.Buffer = (usize::MAX & !1) as *mut u16;
        spi.ImageName.Length = 20; // 10 UTF-16 chars
        spi.ImageName.MaximumLength = 20;
        write_spi(&mut buf, 0, &spi);

        let mut cursor = Cursor::new(&buf, 100);
        assert!(matches!(cursor.next(), Err(Error::MalformedBuffer(0))));
    }
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64"), test))]
mod windows_tests {
    //! Live-syscall smoke tests. Run with a normal `cargo test` on
    //! Windows — no `--ignored` gating needed since the syscall stubs
    //! link automatically for `target_os = "windows"` on x86_64 / x86.
    use super::*;

    #[test]
    fn current_process_bitness_matches_caller_and_stale_identity_is_rejected() {
        let process = ProcessEnumerator::new()
            .enumerate()
            .unwrap()
            .into_iter()
            .find(|process| process.pid == std::process::id())
            .unwrap();
        assert_eq!(process.bits, usize::BITS as u8);
        assert_eq!(
            query_process_bits(process.pid, process.create_time + 1),
            None
        );
    }

    #[test]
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
    fn delta_first_call_is_full_snapshot() {
        let mut enumerator = ProcessEnumerator::new();
        let d1 = enumerator.enumerate_delta().expect("first delta");
        assert!(!d1.upsert.is_empty(), "first delta = full snapshot");
        assert!(d1.removed.is_empty(), "first delta has no removals");
        assert_eq!(d1.upsert.len(), d1.total);
    }

    #[test]
    fn second_live_delta_is_consistent() {
        let mut enumerator = ProcessEnumerator::new();
        let _ = enumerator.enumerate_delta().expect("first delta");
        let d2 = enumerator.enumerate_delta().expect("second delta");
        // Новые процессы могут массово появиться между двумя запросами.
        assert!(d2.upsert.len() <= d2.total);
        assert!(
            d2.upsert
                .iter()
                .all(|process| !d2.removed.contains(&process.pid))
        );
    }

    #[test]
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

    #[test]
    fn enumerate_into_recycles_output_buffer() {
        let mut enumerator = ProcessEnumerator::new();
        let mut out = Vec::with_capacity(1024);
        let cap_before = out.capacity();
        enumerator.enumerate_into(&mut out).expect("enumerate_into");
        assert!(!out.is_empty());
        // Capacity must not shrink — the whole point of the API is
        // that the caller's buffer keeps its heap allocation.
        assert!(out.capacity() >= cap_before);
    }
}
