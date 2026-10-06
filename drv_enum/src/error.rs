//! Error type for driver enumeration.

/// Failures that can surface from [`DriverEnumerator`](crate::DriverEnumerator).
///
/// Marked `#[non_exhaustive]` so future kernel-side anomalies can be added
/// as new variants without breaking downstream `match` arms.
///
/// Every payload is a plain integer, so the whole enum is `Copy` /
/// `PartialEq` / `Eq` / `Hash` — cheap to pass around and usable as a
/// `HashMap` key for retry-counter telemetry.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// ([`SYS_BUF_MAX`](crate::enumerator::SYS_BUF_MAX)).
    /// Almost always means a runaway driver is inflating the module list.
    BufferTooLarge(usize),

    /// Kernel-supplied buffer failed a structural bounds check: reported
    /// `NumberOfModules` doesn't fit in the returned byte length, or an
    /// entry's `offset_to_file_name` overflows the 256-byte path field.
    /// Carries the byte offset at which corruption was detected.
    MalformedBuffer(usize),

    /// The parsed module count exceeded
    /// [`MODULE_COUNT_MAX`](crate::enumerator::MODULE_COUNT_MAX). This
    /// indicates a corrupt or hostile kernel response — the parser bails
    /// rather than allocate a Vec of that size.
    KernelLinkedListLoop(usize),

    /// Compiled but called on a non-Windows target (or Windows on an
    /// architecture without `syscalls-rust` stubs, i.e. ARM64). The data
    /// API still links so consumers can `cfg`-gate at higher layers.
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
                crate::enumerator::SYS_BUF_MAX_MIB
            ),
            Self::MalformedBuffer(off) => write!(
                f,
                "NtQuerySystemInformation module buffer failed bounds check at byte offset {off}"
            ),
            Self::KernelLinkedListLoop(cap) => write!(
                f,
                "Module-list count exceeded {cap} entries — \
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
        let cases: &[Error] = &[
            Error::SyscallFailed {
                syscall: "NtQuerySystemInformation",
                status: -0x3FFF_FFFC,
            },
            Error::SCMOpenFailed { gle: 5 },
            Error::SCMEnumFailed { gle: 122 },
            Error::BufferTooLarge(1024),
            Error::MalformedBuffer(123),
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
        fn assert_error<E: std::error::Error>(_: &E) {}
        assert_error(&Error::NotSupported);
    }

    #[test]
    fn error_is_copy_and_eq() {
        let a = Error::SCMOpenFailed { gle: 5 };
        let b = a;
        assert_eq!(a, b);
        assert_ne!(a, Error::NotSupported);
    }
}
