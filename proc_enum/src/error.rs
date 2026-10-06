//! Error type for process enumeration.

/// Failures that can surface from [`ProcessEnumerator`](crate::ProcessEnumerator).
///
/// Marked `#[non_exhaustive]` so future kernel-side anomalies (`SeLockMemoryPrivilege`
/// missing, syscall-table tampering, etc.) can be added as new variants without
/// breaking downstream `match` arms.
///
/// Every variant carries at most one `Copy` payload, so the whole enum
/// is `Copy` / `PartialEq` / `Eq` / `Hash` — cheap to pass around and
/// usable as a `HashMap` key for retry-counter telemetry.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Error {
    /// Syscall returned a negative NTSTATUS (`status < 0`).
    /// Carries the raw status code so callers can map it to a human-friendly
    /// message via `RtlNtStatusToDosError` or a static lookup table.
    SyscallFailed(i32),
    /// The kernel asked for more bytes than
    /// [`SYS_BUF_MAX`](crate::enumerator::SYS_BUF_MAX)
    /// — almost always means an instrumentation driver is leaking entries
    /// or a runaway service spawned tens of thousands of processes.
    BufferTooLarge(usize),
    /// Linked-list traversal exceeded
    /// [`LINKED_LIST_MAX_ITERATIONS`](crate::enumerator::LINKED_LIST_MAX_ITERATIONS).
    /// Indicates a malformed `NextEntryOffset` chain — the buffer either
    /// got corrupted in transit or a hostile filter driver is rewriting
    /// the response. Carries the cap so the caller can surface it.
    KernelLinkedListLoop(usize),
    /// Kernel-supplied buffer failed a structural bounds check
    /// (`NextEntryOffset` smaller than the record header, thread array
    /// exceeding its record's slot, `ImageName.Buffer` pointing outside
    /// the response, or a truncated final record). Carries the byte
    /// offset at which the corruption was detected.
    MalformedBuffer(usize),
    /// Compiled but called on a non-Windows target (or Windows on an
    /// architecture without `syscalls-rust` stubs, i.e. ARM64). The data
    /// API still links so consumers can `cfg`-gate at higher layers.
    NotSupported,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SyscallFailed(status) => {
                write!(f, "Syscall failed with status 0x{:08X}", *status as u32)
            }
            Self::BufferTooLarge(size) => write!(
                f,
                "Buffer too large: {size} bytes (max {} MiB)",
                crate::enumerator::SYS_BUF_MAX_MIB
            ),
            Self::KernelLinkedListLoop(cap) => write!(
                f,
                "NtQuerySystemInformation linked-list walk exceeded {cap} entries — \
                 likely a malformed kernel response or filter-driver corruption"
            ),
            Self::MalformedBuffer(off) => write!(
                f,
                "NtQuerySystemInformation buffer failed bounds check at byte offset {off}"
            ),
            Self::NotSupported => write!(f, "Process monitoring not supported on this platform"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_covers_every_variant() {
        // Catches the failure-mode where a new variant is added but
        // `Display` isn't updated — Rust's match exhaustiveness on
        // `&self` already enforces this at compile time, but the test
        // also exercises the format strings against actual values.
        let cases: [Error; 5] = [
            Error::SyscallFailed(-0x10),
            Error::BufferTooLarge(1024),
            Error::KernelLinkedListLoop(42),
            Error::MalformedBuffer(123),
            Error::NotSupported,
        ];
        for e in &cases {
            let s = format!("{e}");
            assert!(!s.is_empty(), "Display for {e:?} produced empty string");
        }
    }

    #[test]
    fn implements_std_error() {
        // Ensures the std::error::Error blanket impl chain is intact —
        // downstream consumers often expect `?` to work via
        // `Box<dyn std::error::Error>` or anyhow conversion.
        fn assert_error<E: std::error::Error>(_: &E) {}
        assert_error(&Error::NotSupported);
    }

    #[test]
    fn error_is_copy_and_eq() {
        // `Copy` avoids `.clone()` at every propagation site;
        // `PartialEq` lets telemetry buckets identify recurring statuses.
        let a = Error::SyscallFailed(-1);
        let b = a;
        assert_eq!(a, b);
        assert_ne!(a, Error::NotSupported);
    }
}
