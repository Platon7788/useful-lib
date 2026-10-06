//! `SE_DEBUG_NAME` (`SeDebugPrivilege`) token-privilege adjustment.
//!
//! Windows ≥ 8.1 zeroes out the `ImageBase` and `ImageSize` fields of
//! `RTL_PROCESS_MODULE_INFORMATION` returned by
//! `NtQuerySystemInformation(SystemModuleInformation)` whenever the
//! calling token lacks `SeDebugPrivilege` — even for elevated
//! processes (admin token != SE_DEBUG enabled).  Without this
//! adjustment every driver in the enumeration list shows
//! `base_va = 0`, which makes any forensic / reverse-engineering use
//! of the crate useless.
//!
//! This module exposes [`enable_se_debug`] which performs the standard
//! three-step `OpenProcessToken` → `LookupPrivilegeValueW` →
//! `AdjustTokenPrivileges` dance.  It is idempotent — calling it twice
//! is a no-op the second time.  Silent failure on hardened tokens
//! (non-admin, AppContainer, etc.) is the documented behaviour:
//! callers will observe `base_va = 0` and can surface a UX hint.
//!
//! The fix lives in `drv_enum` rather than in the host because the
//! crate's value proposition (kernel module enumeration with real
//! addresses) is meaningless without it — every consumer would
//! otherwise have to remember to enable the privilege itself.

#![cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `SeDebugPrivilege` as a UTF-16 null-terminated wide string.
///
/// `windows-sys` (the `-sys` crate) does not provide the `w!` macro
/// that the higher-level `windows` crate offers, so we hand-encode
/// the string literal.  Equivalent to `winnt.h`'s
/// `#define SE_DEBUG_NAME L"SeDebugPrivilege"`.
#[rustfmt::skip]
const SE_DEBUG_NAME_W: [u16; 17] = [
    b'S' as u16, b'e' as u16, b'D' as u16, b'e' as u16, b'b' as u16,
    b'u' as u16, b'g' as u16, b'P' as u16, b'r' as u16, b'i' as u16,
    b'v' as u16, b'i' as u16, b'l' as u16, b'e' as u16, b'g' as u16,
    b'e' as u16, 0,
];

/// Enable `SeDebugPrivilege` for the current process token.
///
/// Returns `true` if the privilege ends up enabled (whether by this
/// call or because it was already enabled), `false` on any failure
/// path (no admin, token doesn't carry the privilege, syscall error).
///
/// Idempotent — calling repeatedly is harmless.  The cost of one
/// call is three syscalls + one wide-string scan; insignificant
/// against the cost of the `NtQuerySystemInformation` it unlocks.
// Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
#[allow(unsafe_code)]
pub(crate) fn enable_se_debug() -> bool {
    // ── Step 1: open the current process token with adjust-rights ──────
    //
    // `GetCurrentProcess()` returns a pseudo-handle (constant -1) that
    // never needs closing.  `OpenProcessToken` writes a real handle
    // into `token` which we DO need to close before returning.
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle that
    // requires no permissions to use.  `OpenProcessToken` takes a
    // valid `&mut HANDLE` out-pointer; on success it writes a kernel
    // handle, on failure it writes NULL.
    let opened = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &raw mut token,
        )
    };
    if opened == 0 || token.is_null() {
        return false;
    }

    // ── Step 2: look up the LUID for SE_DEBUG_NAME ─────────────────────
    //
    // The LUID is system-allocated at boot and stable for the session;
    // it identifies the privilege in subsequent `AdjustTokenPrivileges`
    // calls (privilege names are textual, LUIDs are not — the API
    // requires the LUID form).
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: `SE_DEBUG_NAME_W` is a static UTF-16 NUL-terminated
    // string.  `LookupPrivilegeValueW` reads only the wide string and
    // writes only `*luid`.  Passing NULL for `lpSystemName` queries
    // the local machine, which is what we want.
    let lookup_ok =
        unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME_W.as_ptr(), &raw mut luid) };
    if lookup_ok == 0 {
        // SAFETY: `token` was successfully opened above and is not NULL.
        unsafe { CloseHandle(token) };
        return false;
    }

    // ── Step 3: adjust the token to enable SE_DEBUG ────────────────────
    //
    // `TOKEN_PRIVILEGES` is a variable-length struct in C; the Rust
    // FFI representation has a single trailing `LUID_AND_ATTRIBUTES`
    // and we set `PrivilegeCount = 1`, which is the documented way
    // to enable exactly one privilege.
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `tp` is a fully-initialised `TOKEN_PRIVILEGES` with
    // `PrivilegeCount = 1` matching its single inline LUID entry.
    // `token` is a valid handle.  We pass NULL for the
    // previous-state buffer and 0 for its size — we don't care to
    // restore the old state when the process exits, because the
    // token is per-process and Windows reclaims it on exit.
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token,
            0,
            &raw const tp,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };

    // SAFETY: код AdjustTokenPrivileges нужно прочитать до CloseHandle:
    // ненулевой BOOL не означает, что привилегия была назначена.
    let last_error = unsafe { GetLastError() };
    // SAFETY: `token` was opened in step 1 and is non-NULL.
    unsafe { CloseHandle(token) };

    // ERROR_NOT_ALL_ASSIGNED также является неуспехом, даже при BOOL != 0.
    adjusted != 0 && last_error == ERROR_SUCCESS
}
