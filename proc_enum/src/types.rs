//! Process-enumeration data types — shared between the syscall core and
//! every consumer (CLI tools, GUI widgets, daemons …).
//!
//! Minimal 5-field [`ProcessInfo`] matching the `IMGUI_NXT` reference
//! engine: `pid`, `name`, `bits`, `status`, `create_time`. Optionally
//! serializable with `serde` (crate feature `serde`, on by default —
//! disable via `default-features = false` for minimal builds).
//!
//! `name` is an [`Arc<str>`] so the enumerator can hand the same heap
//! allocation to every snapshot of a given `(pid, create_time)` — only
//! the first sighting pays the UTF-16 → UTF-8 decode + alloc; every
//! subsequent tick is just an `Arc::clone` (single atomic refcount bump).

use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

// ─── Process status ───────────────────────────────────────────────────────────

/// Process running state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum ProcStatus {
    /// Process is running normally.
    #[default]
    Running,
    /// All threads are suspended.
    Suspended,
}

impl ProcStatus {
    /// Returns a static label for the status.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Suspended => "Suspended",
        }
    }
}

// ─── Process information ───────────────────────────────────────────────────────

/// Snapshot of a single OS process — minimal 5-field version matching the
/// `IMGUI_NXT` reference engine. Anything beyond these five fields pays
/// memory and syscall-result-parsing cost for nothing when all the UI
/// wants is a classic "process list" dialog.
///
/// Times are in 100-nanosecond units (NT FILETIME).
///
/// `name` is `Arc<str>` so cloning a `ProcessInfo` is just a refcount
/// bump (no UTF-16 decode, no heap copy). The enumerator caches one
/// `Arc<str>` per `(pid, create_time)` and clones it for every emitted
/// snapshot.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProcessInfo {
    /// Process ID.
    pub pid: u32,
    /// Process name (image name without path). Backed by `Arc<str>` —
    /// see the type-level docs for the per-PID caching contract.
    /// `serde/rc` handles the `Arc<str>` round-trip natively when the
    /// `serde` feature is enabled.
    pub name: Arc<str>,
    /// Process bitness: 32 or 64. `0` when the OS refused to open the
    /// process for bitness probing (protected processes) — treat as
    /// "unknown" rather than assuming 64.
    pub bits: u8,
    /// Running or suspended.
    pub status: ProcStatus,
    /// Process creation time (NT FILETIME: 100-ns ticks since 1601-01-01).
    /// Used as a stable sort key — newest first — and as part of the
    /// cache key so a recycled PID with a different birth time gets a
    /// fresh cache entry rather than stale name/bits from its predecessor.
    pub create_time: i64,
}

impl Default for ProcessInfo {
    fn default() -> Self {
        Self {
            pid: 0,
            name: Arc::from(""),
            bits: 64,
            status: ProcStatus::Running,
            create_time: 0,
        }
    }
}

// ─── Delta update ──────────────────────────────────────────────────────────────

/// Incremental update for the process list.
///
/// Designed for efficient consumer updates: only changed/new/removed processes
/// after the first tick. The first delta after a fresh
/// [`ProcessEnumerator`](crate::ProcessEnumerator) is created contains
/// every live process in `upsert` and an empty `removed` — equivalent to
/// a full snapshot.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProcessDelta {
    /// New or changed processes (upsert).
    pub upsert: Vec<ProcessInfo>,
    /// PIDs that have exited (remove).
    pub removed: Vec<u32>,
    /// Total process count in the system.
    pub total: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_clones_share_allocation() {
        // Cloning a `ProcessInfo` is a refcount bump — the heap buffer
        // backing `name` must be shared between the two clones.
        let info = ProcessInfo {
            pid: 42,
            name: Arc::from("notepad.exe"),
            ..ProcessInfo::default()
        };
        let cloned = info.clone();
        assert!(
            Arc::ptr_eq(&info.name, &cloned.name),
            "ProcessInfo::clone must share the `Arc<str>` allocation",
        );
    }

    #[test]
    fn name_from_string_literal_works() {
        // `Arc::from(&str)` and `.into()` should both produce equal values.
        let a: Arc<str> = Arc::from("explorer.exe");
        let b: Arc<str> = "explorer.exe".into();
        assert_eq!(&*a, "explorer.exe");
        assert_eq!(&*a, &*b);
    }

    #[test]
    fn proc_status_label() {
        assert_eq!(ProcStatus::Running.label(), "Running");
        assert_eq!(ProcStatus::Suspended.label(), "Suspended");
    }

    #[test]
    fn proc_status_default_is_running() {
        assert_eq!(ProcStatus::default(), ProcStatus::Running);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_roundtrip_preserves_unknown_bits_and_delta() {
        let delta = ProcessDelta {
            upsert: vec![ProcessInfo {
                pid: 42,
                name: Arc::from("процесс.exe"),
                bits: 0,
                status: ProcStatus::Suspended,
                create_time: 123,
            }],
            removed: vec![44],
            total: 1,
        };
        let json = serde_json::to_string(&delta).unwrap();
        let decoded: ProcessDelta = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.upsert[0].name, delta.upsert[0].name);
        assert_eq!(decoded.upsert[0].bits, 0);
        assert_eq!(decoded.upsert[0].status, ProcStatus::Suspended);
        assert_eq!(decoded.upsert[0].create_time, 123);
        assert_eq!(decoded.removed, [44]);
        assert_eq!(decoded.total, 1);
    }
}
