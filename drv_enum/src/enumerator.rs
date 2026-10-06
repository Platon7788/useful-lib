//! `DriverEnumerator` — orchestrator that drives one tick of the
//! enumeration pipeline.
//!
//! ```text
//!   refresh_snapshot ──► parse_modules ──► scm_join ──► commit_prev
//!         │                    │              │              │
//!         │                    ├──► name_dedup └──► state_map └──► prev ↔ spare_prev swap
//!         │                    └──► bounds_check
//!         └──► (every CACHE_PRUNE_INTERVAL ticks) prune_caches + maybe_shrink_buf
//! ```
//!
//! Windows-specific FFI is fully isolated in `crate::nt` and
//! `crate::scm`; this file contains only orchestration + caching logic.
//!
//! # SCM join strategy
//!
//! We join by **case-insensitive basename match**: strip `.sys` from the
//! module name (case-insensitively), lowercase it, and look it up in the
//! SCM snapshot keyed by `service_name.to_lowercase()` (also `.sys`-stripped
//! and lowercased). This is a heuristic (not a measured coverage guarantee) that avoids
//! N extra `QueryServiceConfigW` round-trips per tick. Drivers whose
//! service name differs from the filename stem appear with
//! `service_name = None` and `state = Running` — an acceptable miss. See
//! `crate::scm` for the full tradeoff discussion.
//!
//! # Buffer layout & parsing
//!
//! `NtQuerySystemInformation(SystemModuleInformation=11)` returns a flat
//! byte buffer whose header is `ULONG NumberOfModules` followed by
//! platform-specific padding (4 bytes on x86_64) and then a flat array of
//! `RTL_PROCESS_MODULE_INFORMATION` records. The pure `parse::Cursor`
//! module below performs every bounds check against a `&[u8]` slice so
//! synthetic buffers can exercise malformed-response paths in unit tests
//! without a live syscall.

use crate::error::Error;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use crate::types::DriverState;
use crate::types::{DriverDelta, DriverInfo};
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use std::collections::HashMap;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use std::sync::Arc;

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use crate::nt::{
    NtQuerySystemInformation, PVOID, STATUS_INFO_LENGTH_MISMATCH, SYSTEM_MODULE_INFORMATION_CLASS,
    ULONG,
};
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
use crate::scm::{ScmSnapshot, strip_sys_ext_ci};

// ─── Tunables ────────────────────────────────────────────────────────────────

/// Maximum allowed size for the syscall buffer (16 MiB). The loaded-module
/// list on a typical Windows system is ~50–200 drivers; even 1000 modules
/// × 296 bytes = ~290 KiB. 16 MiB is an extremely generous cap that guards
/// against unbounded memory growth without ever being hit in practice.
pub const SYS_BUF_MAX: usize = 16 * 1024 * 1024;

/// Same as [`SYS_BUF_MAX`] but in mebibytes — used by `error::Display`
/// to keep `mod error` self-contained.
pub(crate) const SYS_BUF_MAX_MIB: usize = SYS_BUF_MAX / (1024 * 1024);

/// Hard upper bound on the parsed module count. The module array is flat
/// (not a linked list), so this guards the bounds check after the count
/// field is read, not a cycle. ≈ 1000× any realistic loaded-driver count.
pub const MODULE_COUNT_MAX: usize = 65_536;

/// Max retries for the "fill the buffer, grow on `STATUS_INFO_LENGTH_MISMATCH`"
/// loop. Each retry doubles the buffer (bounded by [`SYS_BUF_MAX`]) so
/// 8 attempts covers a ~256× spike from steady state before we surrender.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYSCALL_MAX_RETRIES: u32 = 8;

/// Prune the name cache every N ticks. At 2 Hz polling this is a
/// 7.5-second amortisation window — small enough that unloaded-module names
/// don't accumulate forever, large enough that the prune overhead
/// amortises cleanly.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const CACHE_PRUNE_INTERVAL: u32 = 15;

/// Buffer-shrink threshold: at prune time, if `sys_buf` capacity in bytes
/// is more than `needed_now × this factor`, shrink it to `needed_now × 2`.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYS_BUF_SHRINK_RATIO: usize = 4;

/// Initial capacities (generous for a loaded-module list).
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const INITIAL_DRV_CAP: usize = 256;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const INITIAL_BUF_BYTES: usize = 256 * 1024; // 256 KiB — covers ~870 modules

/// Element size of [`Caches::sys_buf`] in bytes. `Vec<u64>` guarantees
/// 8-byte alignment which matches `RTL_PROCESS_MODULE_INFORMATION`'s
/// alignment (`usize` fields → 8 on x64, 4 on x86, both ≤ 8).
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
const SYS_BUF_ELEM: usize = std::mem::size_of::<u64>();

// ─── Fast non-cryptographic maps ─────────────────────────────────────────────

/// `HashMap` with `foldhash::fast::FixedState` — non-cryptographic,
/// faster than stdlib SipHash on short string keys.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
type FxMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;

#[inline]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
fn fx_map_with_cap<K, V>(cap: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(cap, foldhash::fast::FixedState::default())
}

/// Value stored in [`Caches::prev`]: last-seen driver-state signature per
/// module name. Change any of these ⇒ upsert.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct PrevEntry {
    info: DriverInfo,
}

// ─── Caches (cross-tick memoisation) ─────────────────────────────────────────

/// Cross-tick state for [`DriverEnumerator`]. Owns every reusable
/// allocation so the steady-state hot path produces minimal heap activity.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct Caches {
    /// Reusable syscall buffer, `u64`-aligned so `&RTL_PROCESS_MODULE_INFORMATION`
    /// refs into it satisfy the struct's `usize` alignment (asserted at
    /// compile time in `nt.rs`). Grows on demand up to [`SYS_BUF_MAX`];
    /// the periodic prune step at every [`CACHE_PRUNE_INTERVAL`] ticks
    /// shrinks it back if it stays oversized vs the steady-state working
    /// set.
    sys_buf: Vec<u64>,

    /// `module_name_lowercase` → `Arc<str>` (canonical casing preserved).
    /// Canonical names share an Arc; the bounded ANSI parser still
    /// decodes each snapshot before consulting the cache.
    names: FxMap<String, CachedName>,
    key_scratch: String,

    /// Previous tick's `module_name` → `PrevEntry`. `None` until the first
    /// tick is committed — the `None` state tells `enumerate_delta` to
    /// return a full snapshot rather than a diff.
    prev: Option<FxMap<Arc<str>, PrevEntry>>,

    /// Empty scratch map kept around so each delta tick can build the
    /// new `prev` snapshot into an already-allocated map. Rotates with
    /// `prev` at tick end (zero allocations in steady state).
    spare_prev: FxMap<Arc<str>, PrevEntry>,

    /// Tick counter for prune cadence. Wraps at `u32::MAX` (≈ 68 years at
    /// 2 Hz polling); the wrap does shift the phase of
    /// `is_multiple_of(15)` — `2^32 mod 15 = 1` — but that just means
    /// the prune cadence skips one tick every ~4.5 billion.
    tick: u32,
    paths: FxMap<Arc<str>, Arc<str>>,
    scm_error: Option<Error>,
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    entries: Vec<parse::RawEntry>,
    modules: Vec<RawModule>,
    module_keys: Vec<Arc<str>>,
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
impl Caches {
    fn new() -> Self {
        let initial_u64s = INITIAL_BUF_BYTES / SYS_BUF_ELEM;
        Self {
            // Pre-size so the first syscall doesn't need a `resize`.
            sys_buf: vec![0u64; initial_u64s],
            names: fx_map_with_cap(INITIAL_DRV_CAP),
            key_scratch: String::with_capacity(256),
            prev: None,
            spare_prev: fx_map_with_cap(INITIAL_DRV_CAP),
            tick: 0,
            paths: fx_map_with_cap(INITIAL_DRV_CAP),
            scm_error: None,
            #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
            entries: Vec::with_capacity(INITIAL_DRV_CAP),
            modules: Vec::with_capacity(INITIAL_DRV_CAP),
            module_keys: Vec::with_capacity(INITIAL_DRV_CAP),
        }
    }

    fn clear(&mut self) {
        self.names.clear();
        self.key_scratch.clear();
        if let Some(mut prev) = self.prev.take() {
            prev.clear();
            self.spare_prev = prev;
        }
        self.spare_prev.clear();
        self.paths.clear();
        self.scm_error = None;
        self.modules.clear();
        self.module_keys.clear();
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        self.entries.clear();
        // `tick` retained — see proc_enum::Caches::clear rationale.
    }

    fn prune(&mut self, needed_now_bytes: usize) {
        // Buffer shrink.
        let cap_bytes = self.sys_buf.len().saturating_mul(SYS_BUF_ELEM);
        if needed_now_bytes > 0 && cap_bytes > needed_now_bytes.saturating_mul(SYS_BUF_SHRINK_RATIO)
        {
            let new_bytes = needed_now_bytes.saturating_mul(2);
            let new_u64s = new_bytes.div_ceil(SYS_BUF_ELEM);
            self.sys_buf.truncate(new_u64s);
            self.sys_buf.shrink_to_fit();
        }
        // Каноническое имя хранится в cache: прямой lookup в prev
        // не требует временного HashSet и lowercase-строк для каждого имени.
        if let Some(ref prev) = self.prev {
            self.names
                .retain(|_, cached| prev.contains_key(&cached.name));
            self.paths.retain(|k, _| prev.contains_key(k));
        }
    }
}

// ─── Public type ──────────────────────────────────────────────────────────────

/// Driver enumerator with delta support.
///
/// Call [`enumerate`](Self::enumerate) for a full snapshot, or
/// [`enumerate_delta`](Self::enumerate_delta) for incremental updates.
/// Both have `_into` counterparts that write into a caller-supplied
/// buffer so tight loops can amortise output-vector allocation as well.
///
/// Single-threaded: every method takes `&mut self`. `Send` is
/// auto-derived (no thread-pinned state) so the enumerator can be moved
/// between threads, just not shared concurrently.
pub struct DriverEnumerator {
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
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
    #[must_use]
    pub fn new() -> Self {
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        {
            // Best-effort: the return value is ignored on purpose —
            // we'd rather hand the caller zeroed addresses than panic
            // (e.g. when running under a hardened CI account).
            let _ = crate::privilege::enable_se_debug();
        }
        Self {
            #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
            caches: Caches::new(),
        }
    }

    /// Drop every cache entry — resets state without releasing buffer memory.
    pub fn clear_cache(&mut self) {
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        self.caches.clear();
    }

    /// Number of distinct module names currently held in the name cache.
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

    /// Последняя ошибка необязательного SCM-обогащения. Сам список
    /// модулей остаётся доступен; успешный следующий запрос сбрасывает её.
    #[must_use]
    pub fn last_scm_error(&self) -> Option<Error> {
        #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
        {
            self.caches.scm_error
        }
        #[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
        {
            None
        }
    }
}

// ─── Windows-only enumeration core ────────────────────────────────────────────

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
impl DriverEnumerator {
    /// Full snapshot — every currently-loaded kernel driver.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the underlying `NtQuerySystemInformation`
    /// dance fails, exceeds the buffer cap, or produces a malformed
    /// module list.
    pub fn enumerate(&mut self) -> Result<Vec<DriverInfo>, Error> {
        let mut out = Vec::with_capacity(INITIAL_DRV_CAP);
        self.enumerate_into(&mut out)?;
        Ok(out)
    }

    /// Same as [`enumerate`](Self::enumerate) but recycles the caller's
    /// output buffer. Clears `out` first (preserving capacity), then fills
    /// it. Output-vector capacity is reused; parsing and SCM still allocate.
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_into(&mut self, out: &mut Vec<DriverInfo>) -> Result<(), Error> {
        out.clear();
        let buf_bytes = self.refresh_snapshot()?;
        let raw = self.parse_and_dedup(buf_bytes)?;
        let scm = self.scm_snapshot();
        self.join_and_commit_full(raw, scm.as_ref(), out);
        self.finalise_tick(buf_bytes);
        Ok(())
    }

    /// Incremental update. First call after `new()` (or after `clear_cache`)
    /// returns every loaded driver in `upsert` and an empty `removed` —
    /// equivalent to a full snapshot. Subsequent calls return only drivers
    /// that are new, unloaded, or whose state / service_name / base_va
    /// changed.
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_delta(&mut self) -> Result<DriverDelta, Error> {
        let mut delta = DriverDelta::default();
        self.enumerate_delta_into(&mut delta)?;
        Ok(delta)
    }

    /// Same as [`enumerate_delta`](Self::enumerate_delta) but writes
    /// into the caller-supplied [`DriverDelta`], recycling its `upsert`
    /// and `removed` vectors. Parser and SCM snapshot allocations remain;
    /// output vectors, scratch vectors, names and paths are reused.
    ///
    /// # Errors
    ///
    /// See [`enumerate`](Self::enumerate).
    pub fn enumerate_delta_into(&mut self, delta: &mut DriverDelta) -> Result<(), Error> {
        delta.upsert.clear();
        delta.removed.clear();
        delta.total = 0;
        let buf_bytes = self.refresh_snapshot()?;
        let raw = self.parse_and_dedup(buf_bytes)?;
        let scm = self.scm_snapshot();

        if self.caches.prev.is_none() {
            self.join_and_commit_full(raw, scm.as_ref(), &mut delta.upsert);
            delta.total = delta.upsert.len();
            self.finalise_tick(buf_bytes);
            return Ok(());
        }

        let total = self.join_and_commit_delta(raw, scm.as_ref(), delta);
        delta.total = total;
        self.finalise_tick(buf_bytes);
        Ok(())
    }

    // ── Internal helpers ────────────────────────────────────────────

    /// Ensure `caches.sys_buf` holds a fresh
    /// `SystemModuleInformation` snapshot. Returns the number of
    /// meaningful bytes the kernel wrote (may be less than
    /// `sys_buf.len() * SYS_BUF_ELEM`).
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
                    SYSTEM_MODULE_INFORMATION_CLASS,
                    self.caches.sys_buf.as_mut_ptr().cast::<std::ffi::c_void>() as PVOID,
                    buf_bytes as ULONG,
                    &raw mut return_length,
                )
            };

            if status == STATUS_INFO_LENGTH_MISMATCH {
                if attempts >= SYSCALL_MAX_RETRIES {
                    return Err(Error::SyscallFailed {
                        syscall: "NtQuerySystemInformation",
                        status,
                    });
                }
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
                return Err(Error::SyscallFailed {
                    syscall: "NtQuerySystemInformation",
                    status,
                });
            }
            let written = return_length as usize;
            if written == 0 || written > buf_bytes {
                return Err(Error::MalformedBuffer(written));
            }
            return Ok(written);
        }
    }

    /// Parse the module array and produce a raw-module vec with
    /// `Arc<str>` names/paths already deduped. The pure `parse::Cursor`
    /// runs against an immutable view of `sys_buf`; string dedup happens
    /// in a second pass so the mutable name-cache write doesn't collide
    /// with the buffer borrow.
    fn scm_snapshot(&mut self) -> Option<ScmSnapshot> {
        match ScmSnapshot::build() {
            Ok(snapshot) => {
                self.caches.scm_error = None;
                Some(snapshot)
            }
            Err(error) => {
                self.caches.scm_error = Some(error);
                None
            }
        }
    }

    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn parse_and_dedup(&mut self, buf_bytes: usize) -> Result<Vec<RawModule>, Error> {
        let mut entries = std::mem::take(&mut self.caches.entries);
        entries.clear();
        let bytes = buf_bytes.min(self.caches.sys_buf.len() * SYS_BUF_ELEM);
        // SAFETY: sys_buf инициализирован и не изменяется при разборе;
        // срез ограничен действительным размером выделения.
        let buf =
            unsafe { std::slice::from_raw_parts(self.caches.sys_buf.as_ptr().cast::<u8>(), bytes) };
        let result = (|| {
            for entry in parse::Cursor::new(buf, MODULE_COUNT_MAX)? {
                entries.push(entry?);
            }
            Ok(())
        })();
        if let Err(error) = result {
            entries.clear();
            self.caches.entries = entries;
            return Err(error);
        }
        let mut modules = std::mem::take(&mut self.caches.modules);
        modules.clear();
        for entry in &entries {
            let (name, scm_key) = self.dedup_name(&entry.basename());
            let decoded_path = entry.full_path();
            let path = match self.caches.paths.get(&name) {
                Some(path) if path.as_ref() == decoded_path.as_ref() => Arc::clone(path),
                _ => {
                    let path: Arc<str> = Arc::from(decoded_path.as_ref());
                    self.caches
                        .paths
                        .insert(Arc::clone(&name), Arc::clone(&path));
                    path
                }
            };
            modules.push(RawModule {
                module_name: name,
                scm_key,
                image_path: path,
                base_va: entry.image_base,
                image_size: entry.image_size,
                load_index: entry.load_index,
            });
        }
        entries.clear();
        self.caches.entries = entries;
        self.caches.module_keys.clear();
        self.caches
            .module_keys
            .extend(modules.iter().map(|module| Arc::clone(&module.module_name)));
        self.caches.module_keys.sort_unstable();
        if self
            .caches
            .module_keys
            .windows(2)
            .any(|pair| pair[0] == pair[1])
        {
            modules.clear();
            self.caches.modules = modules;
            return Err(Error::MalformedBuffer(0));
        }
        Ok(modules)
    }

    fn module_info(
        module: &RawModule,
        scm: Option<&ScmSnapshot>,
        previous: Option<&DriverInfo>,
    ) -> DriverInfo {
        let (service_name, state) = match scm.and_then(|snapshot| snapshot.lookup(&module.scm_key))
        {
            Some((name, state)) => (Some(Arc::clone(name)), state),
            None if scm.is_none()
                && previous.is_some_and(|old| {
                    old.base_va == module.base_va
                        && old.image_path == module.image_path
                        && old.image_size == module.image_size
                        && old.load_index == module.load_index
                }) =>
            {
                let old = previous.expect("guard requires previous");
                (old.service_name.clone(), old.state)
            }
            None => (None, DriverState::Running),
        };
        DriverInfo {
            module_name: Arc::clone(&module.module_name),
            service_name,
            state,
            image_path: Arc::clone(&module.image_path),
            base_va: module.base_va,
            image_size: module.image_size,
            load_index: module.load_index,
        }
    }

    fn join_and_commit_full(
        &mut self,
        mut modules: Vec<RawModule>,
        scm: Option<&ScmSnapshot>,
        out: &mut Vec<DriverInfo>,
    ) {
        self.caches.spare_prev.clear();
        self.caches.spare_prev.reserve(modules.len());
        out.reserve(modules.len());
        for module in &modules {
            let previous = self
                .caches
                .prev
                .as_ref()
                .and_then(|prev| prev.get(&module.module_name))
                .map(|entry| &entry.info);
            let info = Self::module_info(module, scm, previous);
            self.caches.spare_prev.insert(
                Arc::clone(&module.module_name),
                PrevEntry { info: info.clone() },
            );
            out.push(info);
        }
        modules.clear();
        self.caches.modules = modules;
    }

    fn join_and_commit_delta(
        &mut self,
        mut modules: Vec<RawModule>,
        scm: Option<&ScmSnapshot>,
        delta: &mut DriverDelta,
    ) -> usize {
        self.caches.spare_prev.clear();
        self.caches.spare_prev.reserve(modules.len());
        let total = modules.len();
        let prev = self.caches.prev.as_ref().expect("delta requires prev");
        for module in &modules {
            let mut info = Self::module_info(
                module,
                scm,
                prev.get(&module.module_name).map(|entry| &entry.info),
            );
            if let Some(old) = prev.get(&module.module_name)
                && old.info.service_name == info.service_name
            {
                // Равное имя сохраняет уже опубликованную Arc-аллокацию.
                info.service_name = old.info.service_name.clone();
            }
            if prev
                .get(&module.module_name)
                .is_none_or(|old| old.info != info)
            {
                delta.upsert.push(info.clone());
            }
            self.caches
                .spare_prev
                .insert(Arc::clone(&module.module_name), PrevEntry { info });
        }
        for name in prev.keys() {
            if !self.caches.spare_prev.contains_key(name) {
                delta.removed.push(Arc::clone(name));
            }
        }
        delta.removed.sort_unstable();
        modules.clear();
        self.caches.modules = modules;
        total
    }

    /// Post-walk bookkeeping: swap `spare_prev` into `prev`, run the
    /// periodic prune step.
    fn finalise_tick(&mut self, buf_bytes: usize) {
        self.caches.tick = self.caches.tick.wrapping_add(1);
        let mut old_prev = self
            .caches
            .prev
            .take()
            .unwrap_or_else(|| fx_map_with_cap(INITIAL_DRV_CAP));
        old_prev.clear();
        std::mem::swap(&mut old_prev, &mut self.caches.spare_prev);
        self.caches.prev = Some(old_prev);

        if self.caches.tick.is_multiple_of(CACHE_PRUNE_INTERVAL) {
            self.caches.prune(buf_bytes);
        }
    }

    /// Resolve the `Arc<str>` for a module name, caching by lowercase key
    /// to share the canonical name allocation across ticks.
    fn dedup_name(&mut self, name: &str) -> (Arc<str>, Arc<str>) {
        self.caches.key_scratch.clear();
        self.caches
            .key_scratch
            .extend(name.chars().flat_map(char::to_lowercase));
        if let Some(cached) = self.caches.names.get(self.caches.key_scratch.as_str()) {
            return (Arc::clone(&cached.name), Arc::clone(&cached.scm_key));
        }
        let cached = CachedName {
            name: Arc::from(name),
            scm_key: Arc::from(strip_sys_ext_ci(&self.caches.key_scratch)),
        };
        let result = (Arc::clone(&cached.name), Arc::clone(&cached.scm_key));
        self.caches
            .names
            .insert(self.caches.key_scratch.clone(), cached);
        result
    }
}

// ─── Non-Windows / unsupported-arch stubs ─────────────────────────────────────

#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
impl DriverEnumerator {
    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate(&mut self) -> Result<Vec<DriverInfo>, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_into(&mut self, out: &mut Vec<DriverInfo>) -> Result<(), Error> {
        out.clear();
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_delta(&mut self) -> Result<DriverDelta, Error> {
        Err(Error::NotSupported)
    }

    /// Stub — non-Windows targets always return [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// Always [`Error::NotSupported`].
    pub fn enumerate_delta_into(&mut self, delta: &mut DriverDelta) -> Result<(), Error> {
        delta.upsert.clear();
        delta.removed.clear();
        delta.total = 0;
        Err(Error::NotSupported)
    }
}

// ─── Free-standing helpers ────────────────────────────────────────────────────

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct CachedName {
    name: Arc<str>,
    scm_key: Arc<str>,
}

/// Intermediate raw-parsed module before the SCM join.
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
struct RawModule {
    module_name: Arc<str>,
    scm_key: Arc<str>,
    image_path: Arc<str>,
    base_va: u64,
    image_size: u32,
    load_index: u16,
}

/// Decode a bounded ANSI path through the Windows ACP. ASCII has a
/// direct fast path; unsupported targets use UTF-8 loss replacement.
#[cfg(any(all(windows, any(target_arch = "x86", target_arch = "x86_64")), test))]
#[allow(unsafe_code)]
pub(crate) fn ansi_slice_to_str(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    if !bytes[..len].is_ascii()
        && let Ok(length) = i32::try_from(len)
    {
        let mut wide = vec![0u16; len];
        // SAFETY: входной срез и выходной UTF-16 буфер живы; число
        // UTF-16 единиц не превышает число байтов ANSI. Windows выполняет
        // преобразование через ACP, поэтому UTF-8 replacement не искажает
        // имена из однобайтовой системной кодировки.
        let written = unsafe {
            windows_sys::Win32::Globalization::MultiByteToWideChar(
                windows_sys::Win32::Globalization::CP_ACP,
                0,
                bytes.as_ptr(),
                length,
                wide.as_mut_ptr(),
                length,
            )
        };
        if written > 0 {
            return std::borrow::Cow::Owned(String::from_utf16_lossy(&wide[..written as usize]));
        }
    }
    String::from_utf8_lossy(&bytes[..len])
}

// ─── Pure buffer parser (Windows-only — RPMI is an FFI struct) ────────────────

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
pub(crate) mod parse {
    use super::{Error, ansi_slice_to_str};
    use crate::nt::{RPMI_PATH_LEN, RTL_PROCESS_MODULE_INFORMATION};

    /// Parsed fields for one module — extracted from the FFI struct as
    /// owned primitives so downstream code doesn't need to hold an
    /// unsafe reference across cache mutations.
    pub struct RawEntry {
        path: [u8; RPMI_PATH_LEN],
        name_offset: usize,
        path_len: usize,
        pub image_base: u64,
        pub image_size: u32,
        pub load_index: u16,
    }

    impl RawEntry {
        pub fn basename(&self) -> std::borrow::Cow<'_, str> {
            ansi_slice_to_str(&self.path[self.name_offset..self.path_len])
        }
        pub fn full_path(&self) -> std::borrow::Cow<'_, str> {
            ansi_slice_to_str(&self.path[..self.path_len])
        }
    }

    /// Iterator-style cursor over the flat
    /// `RTL_PROCESS_MODULE_INFORMATION` array embedded in a byte buffer.
    /// Header (`ULONG NumberOfModules` + platform padding) is consumed
    /// on construction; `next` yields one parsed entry at a time.
    #[derive(Debug)]
    pub(crate) struct Cursor<'a> {
        buf: &'a [u8],
        count: usize,
        header_size: usize,
        entry_size: usize,
        index: usize,
    }

    impl<'a> Cursor<'a> {
        /// Construct a cursor from a raw `SystemModuleInformation`
        /// buffer. Returns [`Error::MalformedBuffer`] if the buffer is
        /// too small for the header, or [`Error::KernelLinkedListLoop`]
        /// if the reported module count exceeds `max_modules`.
        pub fn new(buf: &'a [u8], max_modules: usize) -> Result<Self, Error> {
            // Header layout: `ULONG NumberOfModules` (4 B) + padding to
            // the RPMI alignment. On x64 the align-of RPMI is 8, so the
            // header takes 8 bytes; on x86 it takes 4. We derive the
            // header size from `align_of::<usize>()` because RPMI's
            // first field is a `usize`.
            let align = std::mem::align_of::<RTL_PROCESS_MODULE_INFORMATION>();
            let header_size = 4usize.next_multiple_of(align);
            if buf.len() < header_size {
                return Err(Error::MalformedBuffer(buf.len()));
            }
            let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if count > max_modules {
                return Err(Error::KernelLinkedListLoop(max_modules));
            }
            let entry_size = std::mem::size_of::<RTL_PROCESS_MODULE_INFORMATION>();
            let required = header_size.saturating_add(count.saturating_mul(entry_size));
            if buf.len() < required {
                return Err(Error::MalformedBuffer(buf.len()));
            }
            Ok(Self {
                buf,
                count,
                header_size,
                entry_size,
                index: 0,
            })
        }
    }

    impl<'a> Iterator for Cursor<'a> {
        type Item = Result<RawEntry, Error>;

        // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
        #[allow(unsafe_code)]
        fn next(&mut self) -> Option<Self::Item> {
            if self.index >= self.count {
                return None;
            }
            let offset = self.header_size + self.index * self.entry_size;
            self.index += 1;

            // Bounds check — `Cursor::new` already validated the whole
            // range, but keep the guard for defence in depth.
            let end = offset.saturating_add(self.entry_size);
            if end > self.buf.len() {
                return Some(Err(Error::MalformedBuffer(offset)));
            }

            // SAFETY: Весь модуль помещается в buf; read_unaligned копирует FFI-структуру из инициализированных байтов, не создавая ссылок.
            let entry: RTL_PROCESS_MODULE_INFORMATION = unsafe {
                self.buf
                    .as_ptr()
                    .add(offset)
                    .cast::<RTL_PROCESS_MODULE_INFORMATION>()
                    .read_unaligned()
            };

            // Смещение имени должно лежать внутри фактической строки.
            // Повреждённое поле не превращается в неверный ключ дельты.
            let path_end = entry
                .full_path_name
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(RPMI_PATH_LEN);
            let offset_to_name = entry.offset_to_file_name as usize;
            if offset_to_name >= path_end {
                return Some(Err(Error::MalformedBuffer(offset)));
            }

            Some(Ok(RawEntry {
                path: entry.full_path_name,
                name_offset: offset_to_name,
                path_len: path_end,
                image_base: entry.image_base as u64,
                image_size: entry.image_size,
                load_index: entry.load_order_index,
            }))
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod xplat_tests {
    use super::*;

    #[test]
    fn enumerator_default_state_is_clean() {
        let mut e = DriverEnumerator::default();
        assert_eq!(e.cache_size(), 0);
        e.clear_cache();
        assert_eq!(e.cache_size(), 0);
    }

    #[test]
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    fn caches_clear_preserves_tick_counter() {
        let mut c = Caches::new();
        c.tick = 42;
        c.clear();
        assert_eq!(c.tick, 42);
        assert!(c.names.is_empty());
        assert!(c.prev.is_none());
        assert!(c.spare_prev.is_empty());
    }

    #[test]
    fn ansi_slice_to_str_stops_at_null() {
        let mut buf = [0u8; 16];
        buf[..4].copy_from_slice(b"hal\0");
        assert_eq!(ansi_slice_to_str(&buf), "hal");
    }

    #[test]
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    fn sys_buf_is_u64_aligned() {
        let c = Caches::new();
        let addr = c.sys_buf.as_ptr() as usize;
        assert_eq!(addr % std::mem::align_of::<u64>(), 0);
    }
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64"), test))]
mod parse_tests {
    //! Unit tests for the pure buffer walker. Synthesise RPMI byte
    //! blobs by hand and drive `parse::Cursor` over them — every branch
    //! (empty buffer, count-too-large, truncated tail, offset-to-name
    //! overflow) exercised without a live syscall.

    use super::parse::Cursor;
    use super::*;
    use crate::nt::RTL_PROCESS_MODULE_INFORMATION;
    use std::mem::size_of;

    fn header_size() -> usize {
        let align = std::mem::align_of::<RTL_PROCESS_MODULE_INFORMATION>();
        4usize.next_multiple_of(align)
    }

    fn write_entry(buf: &mut [u8], offset: usize, entry: &RTL_PROCESS_MODULE_INFORMATION) {
        // Отдельные поля не читают padding repr(C)-структуры.
        macro_rules! field {
            ($field:ident, $value:expr) => {{
                let bytes = $value.to_ne_bytes();
                let start = offset + std::mem::offset_of!(RTL_PROCESS_MODULE_INFORMATION, $field);
                buf[start..start + bytes.len()].copy_from_slice(&bytes);
            }};
        }
        field!(image_base, entry.image_base);
        field!(image_size, entry.image_size);
        field!(load_order_index, entry.load_order_index);
        field!(offset_to_file_name, entry.offset_to_file_name);
        let start = offset + std::mem::offset_of!(RTL_PROCESS_MODULE_INFORMATION, full_path_name);
        buf[start..start + 256].copy_from_slice(&entry.full_path_name);
    }

    fn zero_entry() -> RTL_PROCESS_MODULE_INFORMATION {
        RTL_PROCESS_MODULE_INFORMATION {
            section: 0,
            mapped_base: 0,
            image_base: 0,
            image_size: 0,
            flags: 0,
            load_order_index: 0,
            init_order_index: 0,
            load_count: 0,
            offset_to_file_name: 0,
            full_path_name: [0; 256],
        }
    }

    #[test]
    fn empty_buffer_is_malformed() {
        let buf: [u8; 0] = [];
        assert!(matches!(
            Cursor::new(&buf, 65_536),
            Err(Error::MalformedBuffer(0))
        ));
    }

    #[test]
    fn header_only_zero_count() {
        let hdr = header_size();
        let buf = vec![0u8; hdr];
        let cursor = Cursor::new(&buf, 65_536).unwrap();
        assert_eq!(cursor.count(), 0);
    }

    #[test]
    fn count_too_large_errors() {
        let hdr = header_size();
        let mut buf = vec![0u8; hdr];
        // Set count to MODULE_COUNT_MAX + 1 → error.
        let bad = (MODULE_COUNT_MAX as u32) + 1;
        buf[..4].copy_from_slice(&bad.to_le_bytes());
        let err = Cursor::new(&buf, MODULE_COUNT_MAX).unwrap_err();
        assert!(matches!(err, Error::KernelLinkedListLoop(_)));
    }

    #[test]
    fn truncated_tail_errors() {
        let hdr = header_size();
        let entry_size = size_of::<RTL_PROCESS_MODULE_INFORMATION>();
        // Claim 2 entries but only allocate room for 1.
        let mut buf = vec![0u8; hdr + entry_size];
        buf[..4].copy_from_slice(&2u32.to_le_bytes());
        let err = Cursor::new(&buf, 65_536).unwrap_err();
        assert!(matches!(err, Error::MalformedBuffer(_)));
    }

    #[test]
    fn single_entry_parses_basename() {
        let hdr = header_size();
        let entry_size = size_of::<RTL_PROCESS_MODULE_INFORMATION>();
        let mut buf = vec![0u8; hdr + entry_size];
        buf[..4].copy_from_slice(&1u32.to_le_bytes());

        let mut e = zero_entry();
        // Path: "\SystemRoot\system32\ntoskrnl.exe"
        let path = b"\\SystemRoot\\system32\\ntoskrnl.exe";
        e.full_path_name[..path.len()].copy_from_slice(path);
        // Basename starts after the last '\'.
        let idx = path.iter().rposition(|&b| b == b'\\').unwrap() + 1;
        e.offset_to_file_name = idx as u16;
        // Kept small so the same literal builds on 32-bit targets too.
        e.image_base = 0xDEAD_BEEF_usize;
        e.image_size = 0xABCD;
        e.load_order_index = 0;
        write_entry(&mut buf, hdr, &e);

        let cursor = Cursor::new(&buf, 65_536).unwrap();
        let parsed: Vec<_> = cursor.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].basename(), "ntoskrnl.exe");
        assert_eq!(
            parsed[0].full_path(),
            "\\SystemRoot\\system32\\ntoskrnl.exe"
        );
        assert_eq!(parsed[0].image_size, 0xABCD);
    }

    #[test]
    fn offset_to_name_overflow_is_malformed() {
        // Повреждённое смещение не подменяет basename полным путём.
        let hdr = header_size();
        let entry_size = size_of::<RTL_PROCESS_MODULE_INFORMATION>();
        let mut buf = vec![0u8; hdr + entry_size];
        buf[..4].copy_from_slice(&1u32.to_le_bytes());

        let mut e = zero_entry();
        let path = b"weird_no_backslash.sys";
        e.full_path_name[..path.len()].copy_from_slice(path);
        e.offset_to_file_name = 999; // недопустимое смещение
        write_entry(&mut buf, hdr, &e);

        let cursor = Cursor::new(&buf, 65_536).unwrap();
        assert!(matches!(
            cursor.collect::<Result<Vec<_>, _>>(),
            Err(Error::MalformedBuffer(_))
        ));
    }

    #[test]
    fn duplicate_names_are_rejected_and_paths_share_allocation() {
        let header = header_size();
        let entry_size = size_of::<RTL_PROCESS_MODULE_INFORMATION>();
        let length = header + 2 * entry_size;
        let mut bytes = vec![0; length.next_multiple_of(8)];
        let mut entry = zero_entry();
        entry.full_path_name[..11].copy_from_slice(b"example.sys");
        bytes[..4].copy_from_slice(&1u32.to_ne_bytes());
        write_entry(&mut bytes, header, &entry);
        let mut enumerator = DriverEnumerator::new();
        enumerator.caches.sys_buf = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_ne_bytes(*chunk))
            .collect();
        let modules = enumerator.parse_and_dedup(header + entry_size).unwrap();
        let path = Arc::clone(&modules[0].image_path);
        enumerator.join_and_commit_full(modules, None, &mut Vec::new());
        enumerator.finalise_tick(header + entry_size);
        let modules = enumerator.parse_and_dedup(header + entry_size).unwrap();
        assert!(Arc::ptr_eq(&path, &modules[0].image_path));
        enumerator.join_and_commit_full(modules, None, &mut Vec::new());
        let previous = enumerator.caches.prev.clone();
        bytes[..4].copy_from_slice(&2u32.to_ne_bytes());
        write_entry(&mut bytes, header + entry_size, &entry);
        enumerator.caches.sys_buf = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_ne_bytes(*chunk))
            .collect();
        assert!(matches!(
            enumerator.parse_and_dedup(length),
            Err(Error::MalformedBuffer(_))
        ));
        assert_eq!(enumerator.caches.prev, previous);
    }
}

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64"), test))]
mod windows_tests {
    //! Live-syscall smoke tests. Run with a normal `cargo test` on
    //! Windows — no `--ignored` gating needed since the syscall stubs
    //! link automatically for `target_os = "windows"` on `x86_64` / x86.
    use super::*;

    fn module() -> RawModule {
        RawModule {
            module_name: Arc::from("example.sys"),
            scm_key: Arc::from("example"),
            image_path: Arc::from("\\SystemRoot\\example.sys"),
            base_va: 0,
            image_size: 4096,
            load_index: 1,
        }
    }

    #[test]
    fn delta_covers_size_path_load_index_and_service_name_changes() {
        for field in 0..4 {
            let mut enumerator = DriverEnumerator::new();
            let scm = ScmSnapshot::from_services(&[("example", DriverState::Paused)]);
            enumerator.join_and_commit_full(vec![module()], Some(&scm), &mut Vec::new());
            enumerator.finalise_tick(0);
            let mut changed = module();
            match field {
                0 => changed.image_size += 1,
                1 => changed.image_path = Arc::from("\\SystemRoot\\changed.sys"),
                2 => changed.load_index += 1,
                _ => (),
            }
            let changed_scm = ScmSnapshot::from_services(&[("EXAMPLE", DriverState::Paused)]);
            let mut delta = DriverDelta::default();
            enumerator.join_and_commit_delta(
                vec![changed],
                Some(if field == 3 { &changed_scm } else { &scm }),
                &mut delta,
            );
            assert_eq!(delta.upsert.len(), 1, "field {field} must trigger upsert");
            assert!(delta.removed.is_empty());
        }
    }

    #[test]
    fn transient_scm_failure_retains_known_metadata_but_successful_empty_snapshot_clears_it() {
        let mut enumerator = DriverEnumerator::new();
        let scm = ScmSnapshot::from_services(&[("example", DriverState::Paused)]);
        enumerator.join_and_commit_full(vec![module()], Some(&scm), &mut Vec::new());
        enumerator.finalise_tick(0);
        let mut delta = DriverDelta::default();
        enumerator.join_and_commit_delta(vec![module()], None, &mut delta);
        assert!(delta.upsert.is_empty());
        enumerator.finalise_tick(0);
        enumerator.join_and_commit_delta(
            vec![module()],
            Some(&ScmSnapshot::from_services(&[])),
            &mut delta,
        );
        assert_eq!(delta.upsert.len(), 1);
        assert!(delta.upsert[0].service_name.is_none());
        assert_eq!(delta.upsert[0].state, DriverState::Running);
    }

    #[test]
    fn transient_scm_failure_does_not_copy_metadata_to_changed_image() {
        let mut enumerator = DriverEnumerator::new();
        let scm = ScmSnapshot::from_services(&[("example", DriverState::Paused)]);
        enumerator.join_and_commit_full(vec![module()], Some(&scm), &mut Vec::new());
        enumerator.finalise_tick(0);
        let mut changed = module();
        changed.image_size += 1;
        let mut delta = DriverDelta::default();
        enumerator.join_and_commit_delta(vec![changed], None, &mut delta);
        assert_eq!(delta.upsert.len(), 1);
        assert_eq!(delta.upsert[0].state, DriverState::Running);
        assert!(delta.upsert[0].service_name.is_none());
    }

    #[test]
    fn removals_and_unchanged_service_arcs_are_reused() {
        let mut enumerator = DriverEnumerator::new();
        let scm = ScmSnapshot::from_services(&[("example", DriverState::Running)]);
        let mut out = Vec::new();
        enumerator.join_and_commit_full(vec![module()], Some(&scm), &mut out);
        let service = out[0].service_name.clone().unwrap();
        enumerator.finalise_tick(0);
        let scm = ScmSnapshot::from_services(&[("example", DriverState::Running)]);
        let mut delta = DriverDelta::default();
        enumerator.join_and_commit_delta(vec![module()], Some(&scm), &mut delta);
        assert!(delta.upsert.is_empty());
        assert!(Arc::ptr_eq(
            &service,
            enumerator
                .caches
                .spare_prev
                .get("example.sys")
                .unwrap()
                .info
                .service_name
                .as_ref()
                .unwrap()
        ));
        enumerator.finalise_tick(0);
        enumerator.join_and_commit_delta(Vec::new(), Some(&scm), &mut delta);
        assert_eq!(delta.removed, [Arc::<str>::from("example.sys")]);
    }

    #[test]
    fn enumerate_returns_nonempty_list() {
        let mut enumerator = DriverEnumerator::new();
        let drivers = enumerator.enumerate().expect("enumerate");
        assert!(!drivers.is_empty(), "must have ≥1 driver");
        assert!(
            drivers
                .iter()
                .any(|d| d.module_name.to_lowercase().contains("ntoskrnl")),
            "ntoskrnl.exe should be present in every Windows module list"
        );
    }

    #[test]
    fn delta_first_call_is_full_snapshot() {
        let mut enumerator = DriverEnumerator::new();
        let d1 = enumerator.enumerate_delta().expect("first delta");
        assert!(!d1.upsert.is_empty(), "first delta = full snapshot");
        assert!(d1.removed.is_empty(), "first delta has no removals");
        assert_eq!(d1.upsert.len(), d1.total);
    }

    #[test]
    fn second_live_delta_is_consistent() {
        let mut enumerator = DriverEnumerator::new();
        let _ = enumerator.enumerate_delta().expect("first delta");
        let d2 = enumerator.enumerate_delta().expect("second delta");
        // Фоновая установка/выгрузка драйвера легальна между снимками.
        assert!(d2.upsert.len() <= d2.total);
        assert!(
            d2.upsert
                .iter()
                .all(|driver| !d2.removed.contains(&driver.module_name))
        );
    }

    #[test]
    fn enumerate_into_recycles_output_buffer() {
        let mut enumerator = DriverEnumerator::new();
        let mut out = Vec::with_capacity(1024);
        let cap_before = out.capacity();
        enumerator.enumerate_into(&mut out).expect("enumerate_into");
        assert!(!out.is_empty());
        assert!(out.capacity() >= cap_before);
    }
}
