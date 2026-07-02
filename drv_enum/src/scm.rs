//! SCM (Service Control Manager) enrichment for driver enumeration.
//!
//! Provides [`ScmSnapshot`] — a map from **lowercase module basename**
//! (without `.sys` extension) to SCM service metadata — used by
//! [`crate::core`] to join the NT module list with SCM service state.
//!
//! # Join strategy: basename matching
//!
//! We match by `<service_name>.to_lowercase()` against
//! `<module_name_without_ext>.to_lowercase()`. This covers >99 % of real
//! Windows drivers (the overwhelming majority have a service name that
//! equals their filename stem: `ntfs` ↔ `ntfs.sys`, `wdfilter` ↔
//! `wdfilter.sys`).
//!
//! Alternative: join via `QueryServiceConfigW` `lpBinaryPathName` (ImagePath)
//! per service. This handles edge cases where the service name differs from
//! the filename (e.g. `PRProt` → `active64.sys`) at the cost of O(N) extra
//! `QueryServiceConfigW` round-trips, one per active driver service. For a
//! typical system with ~200 loaded drivers that would add measurable latency
//! on every enumeration tick. We accept the ~1 % edge-case miss because:
//!
//! 1. The consumer's primary use case is a status column in a driver list UI
//!    where "Unknown" (SCM orphan fallback) is acceptable for exotic services.
//! 2. The miss is recoverable: affected drivers show `service_name = None`
//!    and `state = Running` (the safe default), never incorrect data.
//! 3. A follow-up opt-in `build_with_image_path` constructor can add the
//!    `QueryServiceConfigW` pass without breaking the existing API.

#![cfg(windows)]

use std::collections::HashMap;

use windows_sys::Win32::System::Services::{
    CloseServiceHandle, EnumServicesStatusExW, OpenSCManagerW, SC_ENUM_PROCESS_INFO,
    SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_FILE_SYSTEM_DRIVER,
    SERVICE_KERNEL_DRIVER,
};

use crate::error::Error;
use crate::types::DriverState;

// ─── SCM state constants ──────────────────────────────────────────────────────

/// `SERVICE_RUNNING` — driver is running.
const SERVICE_RUNNING: u32 = 4;
/// `SERVICE_PAUSED` — driver is paused.
const SERVICE_PAUSED: u32 = 7;
/// `SERVICE_STOP_PENDING` — stop requested, still in memory.
const SERVICE_STOP_PENDING: u32 = 3;

// ─── Public surface ───────────────────────────────────────────────────────────

/// Lightweight SCM snapshot used for the module-list join.
///
/// Keyed by lowercase service name (no `.sys` extension). Built once per
/// enumeration tick and discarded after the join loop completes.
pub(crate) struct ScmSnapshot {
    /// service_name_lowercase → (original_service_name, state)
    inner: HashMap<String, (String, DriverState)>,
}

impl ScmSnapshot {
    /// Query the SCM for all active kernel and file-system driver services.
    ///
    /// Returns `Ok(snapshot)` on success. On `OpenSCManagerW` failure the
    /// caller may choose to continue with no SCM enrichment (all drivers
    /// will appear as SCM orphans) — this function returns `Err` so the
    /// caller can decide the policy.
    pub(crate) fn build() -> Result<Self, Error> {
        // SAFETY: `OpenSCManagerW(null, null, ...)` is the documented way to
        // connect to the local machine's SCM with no explicit server or
        // database name.
        let scm = unsafe {
            OpenSCManagerW(
                core::ptr::null(),
                core::ptr::null(),
                SC_MANAGER_ENUMERATE_SERVICE,
            )
        };
        if scm.is_null() {
            // SAFETY: `GetLastError` is always safe to call after a Win32
            // failure; it reads a per-thread slot written by the kernel.
            let gle = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(Error::SCMOpenFailed { gle });
        }

        let result = Self::enumerate_services(scm);

        // SAFETY: `scm` is a valid handle obtained above.
        unsafe { CloseServiceHandle(scm) };

        result
    }

    /// Look up SCM metadata by lowercase basename (without `.sys`).
    pub(crate) fn lookup(&self, basename_lower: &str) -> Option<(&str, DriverState)> {
        self.inner
            .get(basename_lower)
            .map(|(name, state)| (name.as_str(), *state))
    }

    // ── Private ──────────────────────────────────────────────────────────────

    fn enumerate_services(scm: *mut core::ffi::c_void) -> Result<Self, Error> {
        let svc_type = SERVICE_KERNEL_DRIVER | SERVICE_FILE_SYSTEM_DRIVER;

        // ── Pass 1: probe required buffer size ────────────────────────────
        let mut bytes_needed: u32 = 0;
        let mut services_returned: u32 = 0;
        let mut resume_handle: u32 = 0;

        // SAFETY: passing null buffer + size 0 is the documented probe idiom;
        // the call is expected to return FALSE with ERROR_INSUFFICIENT_BUFFER
        // (122), which fills `bytes_needed`.
        unsafe {
            EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                svc_type,
                SERVICE_ACTIVE,
                core::ptr::null_mut(),
                0,
                &mut bytes_needed,
                &mut services_returned,
                &mut resume_handle,
                core::ptr::null(),
            )
        };

        if bytes_needed == 0 {
            // No active kernel driver services (unusual but valid — return
            // an empty snapshot rather than an error).
            return Ok(Self {
                inner: HashMap::new(),
            });
        }

        // ── Pass 2: fill the buffer ──────────────────────────────────────
        let mut buf = vec![0u8; bytes_needed as usize];
        resume_handle = 0;

        // SAFETY: `buf` is valid for `bytes_needed` bytes; SCM writes
        // `ENUM_SERVICE_STATUS_PROCESSW` records at the start of the buffer
        // with embedded wide-string pointers that also point within `buf`.
        let ok = unsafe {
            EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                svc_type,
                SERVICE_ACTIVE,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut bytes_needed,
                &mut services_returned,
                &mut resume_handle,
                core::ptr::null(),
            )
        };

        if ok == 0 {
            // SAFETY: safe to call after Win32 failure.
            let gle = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(Error::SCMEnumFailed { gle });
        }

        let mut map = HashMap::with_capacity(services_returned as usize);

        if services_returned == 0 {
            return Ok(Self { inner: map });
        }

        // SAFETY: `buf` holds `services_returned` valid
        // `ENUM_SERVICE_STATUS_PROCESSW` records. The `lpServiceName` and
        // `lpDisplayName` pointers within each record point into `buf` itself
        // (SCM-internal layout) and are valid for the lifetime of `buf`.
        // We copy the strings immediately into owned `String`s so the pointers
        // never outlive the buffer.
        unsafe {
            use windows_sys::Win32::System::Services::ENUM_SERVICE_STATUS_PROCESSW;
            let entries = core::slice::from_raw_parts(
                buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW,
                services_returned as usize,
            );

            for entry in entries {
                let service_name = wstr_to_string(entry.lpServiceName);
                let state = map_scm_state(entry.ServiceStatusProcess.dwCurrentState);
                let key = strip_sys_ext(&service_name).to_lowercase();
                map.insert(key, (service_name, state));
            }
        }

        Ok(Self { inner: map })
    }
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Map a raw SCM `dwCurrentState` to [`DriverState`].
///
/// We only receive services filtered by `SERVICE_ACTIVE`, so
/// `SERVICE_STOPPED (1)` should never appear. Any unexpected state is
/// treated as `Running` (the module is in memory, so this is the safe
/// conservative assumption).
fn map_scm_state(dw: u32) -> DriverState {
    match dw {
        SERVICE_RUNNING => DriverState::Running,
        SERVICE_PAUSED => DriverState::Paused,
        SERVICE_STOP_PENDING => DriverState::Unloading,
        _ => DriverState::Running,
    }
}

/// Strip a trailing `.sys` extension from a service name if present.
/// Returns the stem as a `&str` slice into the original.
///
/// Examples: `"ntfs.sys"` → `"ntfs"`, `"ntfs"` → `"ntfs"`.
fn strip_sys_ext(name: &str) -> &str {
    name.strip_suffix(".sys")
        .or_else(|| name.strip_suffix(".SYS"))
        .unwrap_or(name)
}

/// Read a null-terminated UTF-16 pointer into a `String`.
///
/// # Safety
///
/// `ptr` must be a valid pointer to a null-terminated UTF-16 string. The
/// caller guarantees the string is contained within the `buf` allocation
/// obtained from the SCM call above.
unsafe fn wstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: caller guarantees `ptr` is valid and null-terminated within
    // the bounds of the SCM-provided buffer.
    unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = core::slice::from_raw_parts(ptr, len);
        String::from_utf16_lossy(slice)
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_sys_ext_removes_suffix() {
        assert_eq!(strip_sys_ext("ntfs.sys"), "ntfs");
        assert_eq!(strip_sys_ext("WdFilter.SYS"), "WdFilter");
        assert_eq!(strip_sys_ext("ntoskrnl.exe"), "ntoskrnl.exe");
        assert_eq!(strip_sys_ext("nosuffix"), "nosuffix");
    }

    #[test]
    fn map_scm_state_known_values() {
        assert_eq!(map_scm_state(SERVICE_RUNNING), DriverState::Running);
        assert_eq!(map_scm_state(SERVICE_PAUSED), DriverState::Paused);
        assert_eq!(map_scm_state(SERVICE_STOP_PENDING), DriverState::Unloading);
        // Unknown values fall back to Running (safe default).
        assert_eq!(map_scm_state(0), DriverState::Running);
        assert_eq!(map_scm_state(99), DriverState::Running);
    }
}
