//! Windows NT kernel structure layouts + syscall constants for driver
//! enumeration.
//!
//! Isolates every Win32-specific type so [`crate::core`] can stay focused
//! on enumeration logic. Re-exports `syscalls` (syscalls-rust) stubs and the
//! struct definitions consumed by the module-array walk.
//!
//! # Why an internal module instead of inlined `#[cfg(windows)]` blocks
//!
//! Pulling NT-specific types out into a dedicated `#[cfg(windows)]` module
//! makes the orchestrator readable and the FFI surface auditable in one
//! place. Mirrors the identical pattern in `proc_enum::ntsys`.

#![cfg(windows)]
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
/// Reference: NX_DRV-MOD `driver_enum.rs` + ReactOS `ntexapi.h`.
pub const SYSTEM_MODULE_INFORMATION_CLASS: u32 = 11;

// ─── NT structures ────────────────────────────────────────────────────────────

/// `RTL_PROCESS_MODULE_INFORMATION` — one entry in the flat array returned
/// by `NtQuerySystemInformation(SystemModuleInformation)`.
///
/// Layout verified against NX_DRV-MOD `driver_enum.rs` (x64). Total size
/// on x64: 296 bytes (`size_of::<usize>()×5` + `u32×2` + `u16×4` + `[u8;256]`
/// = 40 + 8 + 8 + 256 = 296 — confirmed by `std::mem::size_of` at runtime).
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
