//! Error type for driver enumeration.

/// Failures that can surface from [`DriverEnumerator`](crate::DriverEnumerator).
///
/// Marked `#[non_exhaustive]` so future kernel-side anomalies can be added
/// as new variants without breaking downstream `match` arms.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Error {
    /// An NT syscall returned a negative NTSTATUS.
    /// Carries the raw status code so callers can map it to a human-friendly
    /// message via `RtlNtStatusToDosError` or a static lookup table.
    SyscallFailed {
        /// Syscall name for diagnostics (e.g. `"NtQuerySystemInformation"`).
        syscall: &'static str,
        /// Raw NTSTATUS value (negative → error).
        status: i32,
    },

    /// `OpenSCManagerW` failed. Carries the Win32 last-error code.
    /// The SCM is optional enrichment; callers may treat this as a warning
    /// and fall back to SCM-orphan state for all modules.
    SCMOpenFailed {
        /// `GetLastError()` value at the time of failure.
        gle: u32,
    },

    /// `EnumServicesStatusExW` failed after the size probe succeeded.
    SCMEnumFailed {
        /// `GetLastError()` value at the time of failure.
        gle: u32,
    },

    /// The kernel reported a required buffer size above the safety cap
    /// ([`SYS_BUF_MAX`](crate::core::SYS_BUF_MAX)).
    /// Almost always means a runaway driver is inflating the module list.
    BufferTooLarge(usize),

    /// Reserved variant for a malformed module-list response.
    ///
    /// `RTL_PROCESS_MODULES` is a flat array (not a linked list), so a
    /// loop-detection guard is not needed in the current parsing path.
    /// This variant is retained for API compatibility with `proc_enum::Error`
    /// and for future use if the parsing strategy changes.
    KernelLinkedListLoop(usize),

    /// Compiled but called on a non-Windows target. The data API still
    /// links so consumers can `cfg`-gate at higher layers.
    NotSupported,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SyscallFailed { syscall, status } => write!(
                f,
                "Syscall `{syscall}` failed with NTSTATUS 0x{:08X}",
                *status as u32
            ),
            Self::SCMOpenFailed { gle } => {
                write!(f, "OpenSCManagerW failed with GLE={gle}")
            }
            Self::SCMEnumFailed { gle } => {
                write!(f, "EnumServicesStatusExW failed with GLE={gle}")
            }
            Self::BufferTooLarge(size) => write!(
                f,
                "Buffer too large: {size} bytes (max {} MiB)",
                crate::core::SYS_BUF_MAX_MIB
            ),
            Self::KernelLinkedListLoop(cap) => write!(
                f,
                "Module-list traversal exceeded {cap} entries — \
                 malformed kernel response or filter-driver corruption"
            ),
            Self::NotSupported => {
                write!(f, "Driver monitoring not supported on this platform")
            }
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
        let cases: &[Error] = &[
            Error::SyscallFailed {
                syscall: "NtQuerySystemInformation",
                status: -0x3FFFFFFC,
            },
            Error::SCMOpenFailed { gle: 5 },
            Error::SCMEnumFailed { gle: 122 },
            Error::BufferTooLarge(1024),
            Error::KernelLinkedListLoop(42),
            Error::NotSupported,
        ];
        for e in cases {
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
}
