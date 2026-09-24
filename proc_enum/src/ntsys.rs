//! Windows NT kernel structure layouts + syscall constants.
//!
//! Isolates every Win32-specific type so [`crate::core`] can stay focused
//! on enumeration logic. Re-exports `syscalls` (syscalls-rust) stubs and the
//! struct definitions consumed by the linked-list walk.
//!
//! # Why an internal module instead of inlined `#[cfg(windows)]` blocks
//!
//! The original `core.rs` had ~120 LOC of `#[cfg(windows)]`-gated FFI
//! noise interleaved with enumeration logic. Pulling those out into a
//! dedicated `#[cfg(windows)]` module makes the orchestrator readable
//! and the FFI surface auditable in one place.
//!
//! # Naming
//!
//! `syscalls-rust` exposes syscall stubs in snake_case (`nt_close`), so we
//! alias them to the conventional PascalCase (`NtClose`) on re-export.
//! Callers in `core.rs` remain unchanged.

#![cfg(windows)]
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
