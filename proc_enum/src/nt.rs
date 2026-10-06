//! Windows NT kernel structure layouts + syscall constants.
//!
//! Isolates every Win32-specific type so [`crate::enumerator`] can stay
//! focused on enumeration logic. Re-exports `syscalls` (syscalls-rust)
//! stubs and the struct definitions consumed by the linked-list walk.
//!
//! # Why an internal module instead of inlined `#[cfg(windows)]` blocks
//!
//! The original `core.rs` had ~120 LOC of `#[cfg(windows)]`-gated FFI
//! noise interleaved with enumeration logic. Pulling those out into a
//! dedicated `#[cfg(windows, x86/x86_64)]` module makes the orchestrator
//! readable and the FFI surface auditable in one place.
//!
//! # Target gating
//!
//! `syscalls-rust` currently only ships x86 / x86_64 syscall stubs. This
//! module is gated on `all(windows, any(target_arch = "x86", target_arch
//! = "x86_64"))` — everything else falls through to the crate-level
//! `NotSupported` stub in [`crate::enumerator`].
//!
//! # Naming
//!
//! `syscalls-rust` exposes syscall stubs in snake_case (`nt_close`), so
//! we alias them to the conventional PascalCase (`NtClose`) on re-export.

#![cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
#![allow(non_snake_case, non_camel_case_types)]

pub use syscalls::{CLIENT_ID, HANDLE, OBJECT_ATTRIBUTES, PVOID, ULONG, UNICODE_STRING};
pub use syscalls::{PROCESS_QUERY_LIMITED_INFORMATION, STATUS_INFO_LENGTH_MISMATCH};
pub use syscalls::{
    nt_close as NtClose, nt_open_process as NtOpenProcess,
    nt_query_information_process as NtQueryInformationProcess,
    nt_query_system_information as NtQuerySystemInformation,
};

// ─── Syscall classes ──────────────────────────────────────────────────────────

/// `SystemProcessInformation` — class `5` of `NtQuerySystemInformation`.
/// Returns a flat byte buffer holding a linked list of
/// [`SYSTEM_PROCESS_INFORMATION`] records, each followed by its
/// `NumberOfThreads` × [`SYSTEM_THREAD_INFORMATION`] entries.
pub const SYSTEM_PROCESS_INFORMATION_CLASS: u32 = 5;

/// `ProcessWow64Information` — class `26` of `NtQueryInformationProcess`.
/// Reports whether a 64-bit OS hosts a 32-bit guest process (non-null
/// peb pointer) or a native 64-bit process (null peb pointer).
pub const PROCESS_WOW64_INFORMATION: u32 = 26;

/// ProcessTimes — класс 4, четыре LARGE_INTEGER: create/exit/kernel/user.
pub const PROCESS_TIMES_INFORMATION: u32 = 4;

// ─── Thread state constants ──────────────────────────────────────────────────

/// `KTHREAD_STATE::Waiting` — thread is parked on a dispatcher object.
/// Combined with `WaitReason == THREAD_WAIT_REASON_SUSPENDED` it identifies
/// a suspended thread. ([thread states reference](https://learn.microsoft.com/en-us/windows/win32/api/winternl/ne-winternl-kthread_state))
pub const THREAD_STATE_WAITING: u32 = 5;

/// `KWAIT_REASON::Suspended` — wait was triggered by `NtSuspendThread`.
pub const THREAD_WAIT_REASON_SUSPENDED: u32 = 5;

// ─── NT structures (not exposed by `syscalls`) ────────────────────────────────

/// `SYSTEM_PROCESS_INFORMATION` — header for one process record returned
/// by `NtQuerySystemInformation(SystemProcessInformation)`.
///
/// Followed in memory by `NumberOfThreads` × [`SYSTEM_THREAD_INFORMATION`].
/// `NextEntryOffset` is in bytes from the start of *this* record;
/// 0 means end-of-list.
#[repr(C)]
#[derive(Default)]
pub struct SYSTEM_PROCESS_INFORMATION {
    pub NextEntryOffset: u32,
    pub NumberOfThreads: u32,
    pub WorkingSetPrivateSize: i64,
    pub HardFaultCount: u32,
    pub NumberOfThreadsHighWatermark: u32,
    pub CycleTime: u64,
    pub CreateTime: i64,
    pub UserTime: i64,
    pub KernelTime: i64,
    pub ImageName: UNICODE_STRING,
    pub BasePriority: i32,
    pub UniqueProcessId: usize,
    pub InheritedFromUniqueProcessId: usize,
    pub HandleCount: u32,
    pub SessionId: u32,
    pub UniqueProcessKey: usize,
    pub PeakVirtualSize: usize,
    pub VirtualSize: usize,
    pub PageFaultCount: u32,
    pub PeakWorkingSetSize: usize,
    pub WorkingSetSize: usize,
    pub QuotaPeakPagedPoolUsage: usize,
    pub QuotaPagedPoolUsage: usize,
    pub QuotaPeakNonPagedPoolUsage: usize,
    pub QuotaNonPagedPoolUsage: usize,
    pub PagefileUsage: usize,
    pub PeakPagefileUsage: usize,
    pub PrivatePageCount: usize,
    pub ReadOperationCount: i64,
    pub WriteOperationCount: i64,
    pub OtherOperationCount: i64,
    pub ReadTransferCount: i64,
    pub WriteTransferCount: i64,
    pub OtherTransferCount: i64,
    // Followed by NumberOfThreads × SYSTEM_THREAD_INFORMATION
}

/// `SYSTEM_THREAD_INFORMATION` — one thread entry trailing a
/// [`SYSTEM_PROCESS_INFORMATION`] record.
#[repr(C)]
#[derive(Default)]
pub struct SYSTEM_THREAD_INFORMATION {
    pub KernelTime: i64,
    pub UserTime: i64,
    pub CreateTime: i64,
    pub WaitTime: u32,
    pub StartAddress: usize,
    pub ClientId: CLIENT_ID,
    pub Priority: i32,
    pub BasePriority: i32,
    pub ContextSwitches: u32,
    pub ThreadState: u32,
    pub WaitReason: u32,
}

// ─── ABI compile-time size assertions ────────────────────────────────────────
//
// These pin the on-wire layout so a `#[repr(C)]` field-order mistake (or
// a future `usize` width change) surfaces at compile time rather than as
// a mis-aligned read against a live NT buffer. Values come from the
// `winternl.h` layout that ships in current SDKs.

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(
        std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() == 0x100,
        "SYSTEM_PROCESS_INFORMATION on x86_64 must be exactly 0x100 bytes"
    );
    assert!(
        std::mem::size_of::<SYSTEM_THREAD_INFORMATION>() == 0x50,
        "SYSTEM_THREAD_INFORMATION on x86_64 must be exactly 0x50 bytes"
    );
};

#[cfg(target_arch = "x86")]
const _: () = {
    // x86: usize/pointer = 4 B → SPI = 0xB8, STI = 0x40.
    assert!(
        std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() == 0xB8,
        "SYSTEM_PROCESS_INFORMATION on x86 must be exactly 0xB8 bytes"
    );
    assert!(
        std::mem::size_of::<SYSTEM_THREAD_INFORMATION>() == 0x40,
        "SYSTEM_THREAD_INFORMATION on x86 must be exactly 0x40 bytes"
    );
};

// SPI alignment guarantees `&SYSTEM_PROCESS_INFORMATION` refs into the
// syscall buffer are well-aligned iff the buffer is `u64`-aligned. That
// invariant is enforced by `Vec<u64>` in `enumerator::Caches::sys_buf`.
const _: () = assert!(
    std::mem::align_of::<SYSTEM_PROCESS_INFORMATION>() <= std::mem::align_of::<u64>(),
    "SPI alignment must fit inside u64 alignment (Caches::sys_buf storage)"
);
