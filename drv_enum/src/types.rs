//! Driver-enumeration data types — shared between the syscall core and
//! every consumer (CLI tools, GUI widgets, daemons …).
//!
//! Minimal [`DriverInfo`] struct covering the fields surfaced by
//! `NtQuerySystemInformation(SystemModuleInformation)` and enriched with
//! optional SCM service-name and state via an SCM join.
//!
//! `module_name` and `image_path` are [`Arc<str>`] so the enumerator can
//! hand the same heap allocation to every snapshot of a given module —
//! stable canonical names and unchanged paths share their Arc allocation.
//! The NT/SCM parsers still decode each raw snapshot.
//!
//! Optionally serializable via the `serde` crate feature (on by default —
//! disable via `default-features = false` for minimal builds). `serde/rc`
//! covers the `Arc<str>` round-trip natively.

use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

// ─── Driver state ─────────────────────────────────────────────────────────────

/// SCM-reported running state of a kernel driver service.
///
/// `Default` is [`Running`](Self::Running) because a module that is present
/// in the `NtQuerySystemInformation` list but has no SCM entry (SCM orphan)
/// is by definition in-memory and executing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum DriverState {
    /// Driver is running normally (SCM `SERVICE_RUNNING` or SCM-orphan).
    #[default]
    Running,
    /// All threads are paused (SCM `SERVICE_PAUSED`).
    Paused,
    /// Stop has been requested; driver is still in memory (SCM `SERVICE_STOP_PENDING`).
    Unloading,
}

impl DriverState {
    /// Returns a static label for the state, suitable for display.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Paused => "Paused",
            Self::Unloading => "Unloading",
        }
    }
}

// ─── Driver information ───────────────────────────────────────────────────────

/// Snapshot of a single loaded kernel driver.
///
/// Fields sourced from `RTL_PROCESS_MODULE_INFORMATION` via
/// `NtQuerySystemInformation(SystemModuleInformation=11)`, optionally
/// enriched with SCM service metadata.
///
/// `module_name` and `image_path` are [`Arc<str>`] so cloning a `DriverInfo`
/// is just a refcount bump (no ANSI decode, no heap copy). The enumerator
/// caches one `Arc<str>` per module name and clones it for every emitted
/// snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DriverInfo {
    /// Basename of the kernel image, e.g. `"ntoskrnl.exe"`.
    /// Derived from `RTL_PROCESS_MODULE_INFORMATION::FullPathName` +
    /// `OffsetToFileName`.
    pub module_name: Arc<str>,

    /// SCM service name if a matching service was found, e.g. `Some("ntoskrnl")`.
    /// `None` for SCM orphans (modules loaded outside of SCM control, or
    /// whose service name does not match the module basename heuristic).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub service_name: Option<Arc<str>>,

    /// SCM-reported running state (defaults to `Running` for SCM orphans).
    pub state: DriverState,

    /// Full kernel image path as reported by the NT module list,
    /// e.g. `"\SystemRoot\system32\ntoskrnl.exe"`.
    pub image_path: Arc<str>,

    /// Kernel virtual base address of the loaded image.
    /// `0` when the calling token lacks `SeDebugPrivilege` on
    /// Windows ≥ 8.1.
    pub base_va: u64,

    /// Image size in bytes.
    pub image_size: u32,

    /// Load order index (position in the module list at boot).
    pub load_index: u16,
}

impl Default for DriverInfo {
    fn default() -> Self {
        Self {
            module_name: Arc::from(""),
            service_name: None,
            state: DriverState::Running,
            image_path: Arc::from(""),
            base_va: 0,
            image_size: 0,
            load_index: 0,
        }
    }
}

// ─── Delta update ─────────────────────────────────────────────────────────────

/// Incremental update for the driver list.
///
/// Designed for efficient consumer updates: only changed/new/removed drivers
/// after the first tick. The first delta after a fresh
/// [`DriverEnumerator`](crate::DriverEnumerator) is created contains every
/// loaded driver in `upsert` and an empty `removed` — equivalent to a full
/// snapshot.
///
/// The removal key is `module_name` (an `Arc<str>`), not a numeric ID —
/// kernel modules don't have stable numeric identifiers comparable to PIDs.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DriverDelta {
    /// New or changed drivers (upsert).
    pub upsert: Vec<DriverInfo>,
    /// Module names of drivers that have been unloaded (remove).
    pub removed: Vec<Arc<str>>,
    /// Total driver count in the system.
    pub total: usize,
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_state_default_is_running() {
        assert_eq!(DriverState::default(), DriverState::Running);
    }

    #[test]
    fn driver_state_label_covers_all_variants() {
        assert_eq!(DriverState::Running.label(), "Running");
        assert_eq!(DriverState::Paused.label(), "Paused");
        assert_eq!(DriverState::Unloading.label(), "Unloading");
    }

    #[test]
    fn module_name_clones_share_allocation() {
        let info = DriverInfo {
            module_name: Arc::from("ntoskrnl.exe"),
            ..DriverInfo::default()
        };
        let cloned = info.clone();
        assert!(
            Arc::ptr_eq(&info.module_name, &cloned.module_name),
            "DriverInfo::clone must share the `Arc<str>` allocation for module_name",
        );
    }

    #[test]
    fn service_name_none_by_default() {
        let info = DriverInfo::default();
        assert!(
            info.service_name.is_none(),
            "SCM orphan drivers must have service_name = None"
        );
    }

    #[test]
    fn driver_delta_default_is_empty() {
        let d = DriverDelta::default();
        assert!(d.upsert.is_empty());
        assert!(d.removed.is_empty());
        assert_eq!(d.total, 0);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_roundtrip_and_legacy_missing_service_name() {
        let info = DriverInfo {
            module_name: Arc::from("драйвер.sys"),
            image_path: Arc::from("\\SystemRoot\\драйвер.sys"),
            ..DriverInfo::default()
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("service_name"));
        assert_eq!(serde_json::from_str::<DriverInfo>(&json).unwrap(), info);
        let with_service = DriverInfo {
            service_name: Some(Arc::from("driver")),
            state: DriverState::Paused,
            ..info
        };
        let json = serde_json::to_string(&with_service).unwrap();
        assert_eq!(
            serde_json::from_str::<DriverInfo>(&json).unwrap(),
            with_service
        );
    }
}
