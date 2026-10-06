//! Windows NT kernel structure layouts + syscall constants for driver
//! enumeration.
//!
//! Isolates every Win32-specific type so [`crate::enumerator`] can stay
//! focused on enumeration logic. Re-exports `syscalls` (syscalls-rust)
//! stubs and the struct definitions consumed by the module-array walk.
//!
//! # Target gating
//!
//! `syscalls-rust` currently only ships x86 / x86_64 syscall stubs. This
//! module is gated on `all(windows, any(target_arch = "x86", target_arch
//! = "x86_64"))` — everything else falls through to the crate-level
//! `NotSupported` stub in [`crate::enumerator`].

#![cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
#![allow(non_snake_case, non_camel_case_types)]

pub use syscalls::STATUS_INFO_LENGTH_MISMATCH;
pub use syscalls::nt_query_system_information as NtQuerySystemInformation;
pub use syscalls::{PVOID, ULONG};

// ─── Syscall class ────────────────────────────────────────────────────────────

/// `SystemModuleInformation` — class `11` of `NtQuerySystemInformation`.
///
/// Returns a flat byte buffer whose layout is:
///
/// ```text
/// ULONG           NumberOfModules          (4 bytes)
/// u8[4]           padding on x64           (4 bytes, aligns array to 8 bytes)
/// RTL_PROCESS_MODULE_INFORMATION[N]        (N × 296 bytes on x64)
/// ```
///
/// On x86 the header is 4 bytes (no padding) and each entry is 284 bytes.
///
/// Reference: NX_DRV-MOD `driver_enum.rs` + ReactOS `ntexapi.h`.
pub const SYSTEM_MODULE_INFORMATION_CLASS: u32 = 11;

// ─── NT structures ────────────────────────────────────────────────────────────

/// `RTL_PROCESS_MODULE_INFORMATION` — one entry in the flat array returned
/// by `NtQuerySystemInformation(SystemModuleInformation)`.
///
/// Fields not exposed in [`crate::types::DriverInfo`] (`section`,
/// `mapped_base`, `flags`, `init_order_index`, `load_count`) are preserved
/// in the struct for layout correctness but not surfaced in the public API.
#[repr(C)]
pub struct RTL_PROCESS_MODULE_INFORMATION {
    /// Handle to the section object (not used by the enumerator).
    pub section: usize,
    /// Mapped base address (distinct from the image base in some cases).
    pub mapped_base: usize,
    /// Kernel virtual base address of the loaded image.
    pub image_base: usize,
    /// Size of the image in bytes.
    pub image_size: u32,
    /// Module flags (not surfaced in the public API).
    pub flags: u32,
    /// Position in the load-order list (0-based).
    pub load_order_index: u16,
    /// Position in the init-order list (not surfaced).
    pub init_order_index: u16,
    /// Reference count (not surfaced; always ≥1 for loaded modules).
    pub load_count: u16,
    /// Byte offset within `full_path_name` where the basename starts.
    pub offset_to_file_name: u16,
    /// Null-terminated ANSI path, e.g. `\SystemRoot\system32\ntoskrnl.exe`.
    /// 256 bytes including the terminating null.
    pub full_path_name: [u8; 256],
}

/// Length of `RTL_PROCESS_MODULE_INFORMATION::full_path_name` — reused
/// by the parse layer for bounds checks on `offset_to_file_name`.
pub const RPMI_PATH_LEN: usize = 256;

// ─── ABI compile-time size / alignment assertions ─────────────────────────────
//
// These pin the on-wire layout so a `#[repr(C)]` field-order mistake (or
// a future `usize` width change) surfaces at compile time rather than as
// a mis-aligned read against a live NT buffer.

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(
        std::mem::size_of::<RTL_PROCESS_MODULE_INFORMATION>() == 0x128,
        "RTL_PROCESS_MODULE_INFORMATION on x86_64 must be exactly 296 (0x128) bytes"
    );
};

#[cfg(target_arch = "x86")]
const _: () = {
    // x86: 3×4 + 4 + 4 + 4×2 + 256 = 284; tail padding отсутствует.
    assert!(
        std::mem::size_of::<RTL_PROCESS_MODULE_INFORMATION>() == 0x11C,
        "RTL_PROCESS_MODULE_INFORMATION on x86 must be exactly 284 bytes"
    );
};

// RPMI alignment guarantees `&RTL_PROCESS_MODULE_INFORMATION` refs into
// the syscall buffer are well-aligned iff the buffer is `usize`-aligned.
// That invariant is enforced by `Vec<u64>` in `enumerator::Caches::sys_buf`.
const _: () = assert!(
    std::mem::align_of::<RTL_PROCESS_MODULE_INFORMATION>() <= std::mem::align_of::<u64>(),
    "RPMI alignment must fit inside u64 alignment (Caches::sys_buf storage)"
);
