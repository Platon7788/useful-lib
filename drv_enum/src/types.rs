//! Driver-enumeration data types — shared between the syscall core and
//! every consumer (CLI tools, GUI widgets, daemons …).
//!
//! Minimal [`DriverInfo`] struct covering the fields surfaced by
//! `NtQuerySystemInformation(SystemModuleInformation)` and enriched with
//! optional SCM service-name and state via an SCM join.
//!
//! `module_name` and `image_path` are [`Arc<str>`] so the enumerator can
//! hand the same heap allocation to every snapshot of a given module —
//! only the first sighting pays the ANSI → UTF-8 decode + alloc; every
//! subsequent tick is just an `Arc::clone` (single atomic refcount bump).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

// ─── Driver state ─────────────────────────────────────────────────────────────

/// SCM-reported running state of a kernel driver service.
///
/// `Default` is [`Running`](Self::Running) because a module that is present
/// in the `NtQuerySystemInformation` list but has no SCM entry (SCM orphan)
/// is by definition in-memory and executing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverInfo {
    /// Basename of the kernel image, e.g. `"ntoskrnl.exe"`.
    /// Derived from `RTL_PROCESS_MODULE_INFORMATION::FullPathName` +
    /// `OffsetToFileName`.
    #[serde(with = "arc_str_serde")]
    pub module_name: Arc<str>,

    /// SCM service name if a matching service was found, e.g. `Some("ntoskrnl")`.
    /// `None` for SCM orphans (modules loaded outside of SCM control, or
    /// whose service name does not match the module basename heuristic).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_arc_str_serde"
    )]
    pub service_name: Option<Arc<str>>,

    /// SCM-reported running state (defaults to `Running` for SCM orphans).
    pub state: DriverState,

    /// Full kernel image path as reported by the NT module list,
    /// e.g. `"\SystemRoot\system32\ntoskrnl.exe"`.
    #[serde(with = "arc_str_serde")]
    pub image_path: Arc<str>,

    /// Kernel virtual base address of the loaded image.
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriverDelta {
    /// New or changed drivers (upsert).
    pub upsert: Vec<DriverInfo>,
    /// Module names of drivers that have been unloaded (remove).
    #[serde(with = "vec_arc_str_serde")]
    pub removed: Vec<Arc<str>>,
    /// Total driver count in the system.
    pub total: usize,
}

// ─── Serde helpers ────────────────────────────────────────────────────────────

/// `Arc<str>` ↔ JSON string — `serde` cannot derive this automatically.
/// Serialise as the plain string content; deserialise back through
/// `String → Arc::from` so cross-process round-trips behave identically
/// to the in-process variant.
mod arc_str_serde {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(s: &Arc<str>, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Arc<str>, D::Error> {
        let s = String::deserialize(de)?;
        Ok(Arc::from(s))
    }
}

/// `Vec<Arc<str>>` ↔ JSON array of strings.
mod vec_arc_str_serde {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(v: &Vec<Arc<str>>, ser: S) -> Result<S::Ok, S::Error> {
        // Serialize as a sequence of plain strings.
        use serde::ser::SerializeSeq;
        let mut seq = ser.serialize_seq(Some(v.len()))?;
        for s in v {
            seq.serialize_element(s.as_ref())?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<Arc<str>>, D::Error> {
        let strings: Vec<String> = Vec::deserialize(de)?;
        Ok(strings.into_iter().map(Arc::from).collect())
    }
}

/// `Option<Arc<str>>` ↔ optional JSON string — handles the `None` case
/// (absent field) and `Some(s)` (string value) symmetrically.
mod opt_arc_str_serde {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        opt: &Option<Arc<str>>,
        ser: S,
    ) -> Result<S::Ok, S::Error> {
        match opt {
            Some(s) => ser.serialize_str(s),
            None => ser.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Option<Arc<str>>, D::Error> {
        let opt: Option<String> = Option::deserialize(de)?;
        Ok(opt.map(Arc::from))
    }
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
        // Exercises all three variants so a new variant without a label
        // update fails at compile time (match exhaustiveness) AND here.
        assert_eq!(DriverState::Running.label(), "Running");
        assert_eq!(DriverState::Paused.label(), "Paused");
        assert_eq!(DriverState::Unloading.label(), "Unloading");
    }

    #[test]
    fn module_name_clones_share_allocation() {
        // Cloning a `DriverInfo` is a refcount bump — the heap buffer
        // backing `module_name` must be shared between the two clones.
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
}
