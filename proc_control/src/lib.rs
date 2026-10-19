//! Owned process lifecycle with explicit access, bounded waits and cancellation.
//! Native process operations use `syscalls`; there is no Win32 process-control
//! fallback. This crate has no UI, async-runtime or application-domain dependency.
//! Dropping a process closes its handle and never terminates it implicitly.
#![doc = include_str!("../README.md")]

use std::{
    ffi::OsString,
    fmt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod native;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
mod parameters;
#[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
pub use native::{Handle, Process, SuspendedProcess};
#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
mod unsupported;
#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
pub use unsupported::{Handle, Process, SuspendedProcess};

// Exercise the unsupported-platform contract even on our Windows CI host.
#[cfg(all(test, windows, any(target_arch = "x86", target_arch = "x86_64")))]
#[allow(dead_code)]
#[path = "unsupported.rs"]
mod unsupported_contract;

/// An operation and its original failure; no Windows last-error translation.
#[derive(Debug)]
pub struct Error {
    pub operation: &'static str,
    pub kind: ErrorKind,
}
#[derive(Debug)]
pub enum ErrorKind {
    Nt {
        status: i32,
        create_state: Option<u32>,
    },
    InvalidInput(String),
    /// The PID now refers to a different process than the caller expected.
    IdentityMismatch {
        expected: ProcessIdentity,
        actual: ProcessIdentity,
    },
    MalformedState(&'static str),
    PartialRead {
        expected: usize,
        actual: usize,
    },
    Io(std::io::Error),
    NotSupported,
}
impl Error {
    /// Original NT status, when the failure came from an NT operation.
    /// Keep the complete error for the operation name and other context.
    pub fn nt_status(&self) -> Option<i32> {
        match self.kind {
            ErrorKind::Nt { status, .. } => Some(status),
            _ => None,
        }
    }

    /// Recognize permission failures without parsing display text.
    pub fn is_access_denied(&self) -> bool {
        match &self.kind {
            ErrorKind::Nt { status, .. } => *status as u32 == 0xc0000022,
            ErrorKind::Io(error) => error.kind() == std::io::ErrorKind::PermissionDenied,
            _ => false,
        }
    }
    pub(crate) fn input(message: impl Into<String>) -> Self {
        Self {
            operation: "validate",
            kind: ErrorKind::InvalidInput(message.into()),
        }
    }
    pub(crate) fn io(operation: &'static str, error: std::io::Error) -> Self {
        Self {
            operation,
            kind: ErrorKind::Io(error),
        }
    }
    pub(crate) fn malformed(message: &'static str) -> Self {
        Self {
            operation: "observe startup",
            kind: ErrorKind::MalformedState(message),
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.operation)?;
        match &self.kind {
            ErrorKind::Nt {
                status,
                create_state,
            } => write!(
                f,
                "NTSTATUS {:#010x}, create state {create_state:?}",
                *status as u32
            ),
            ErrorKind::InvalidInput(s) => f.write_str(s),
            ErrorKind::IdentityMismatch { expected, actual } => write!(
                f,
                "process identity mismatch: expected {expected:?}, found {actual:?}"
            ),
            ErrorKind::MalformedState(s) => f.write_str(s),
            ErrorKind::PartialRead { expected, actual } => {
                write!(f, "read {actual} of {expected} bytes")
            }
            ErrorKind::Io(e) => e.fmt(f),
            ErrorKind::NotSupported => f.write_str("requires Windows x86/x64"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ErrorKind::Io(e) => Some(e),
            _ => None,
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// Shared cooperative cancellation. Cancelling a wait does not kill its process.
#[derive(Clone, Default, Debug)]
pub struct CancellationToken(Arc<AtomicBool>);
impl CancellationToken {
    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome<T> {
    Ready(T),
    TimedOut,
    Cancelled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus(pub i32);
impl ExitStatus {
    /// Preserve all 32 bits, including Windows exception exit codes.
    pub fn code(self) -> u32 {
        self.0 as u32
    }

    pub fn success(self) -> bool {
        self.0 == 0
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    X86,
    X64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created_at_100ns: i64,
}

/// Deliberate capabilities. The default is identity queries and waiting only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessAccess(pub(crate) u32);
impl Default for ProcessAccess {
    fn default() -> Self {
        Self(0x1000 | 0x100000)
    }
}
impl ProcessAccess {
    /// Requested access mask, useful for logging. An open can still be denied
    /// by the OS; this does not describe rights on an existing handle.
    pub fn requested_mask(self) -> u32 {
        self.0
    }
    pub fn with_memory_read(self) -> Self {
        Self(self.0 | 0x10 | 0x400)
    }
    pub fn with_terminate(self) -> Self {
        Self(self.0 | 1)
    }
    pub fn with_suspend_resume(self) -> Self {
        Self(self.0 | 0x800)
    }
}
#[derive(Clone, Debug, Default)]
pub enum Environment {
    /// A safe snapshot through Rust's environment API, used only to build
    /// input data; this is not a fallback process-creation backend.
    #[default]
    Inherit,
    Empty,
    Explicit(Vec<(OsString, OsString)>),
}

/// Optional standard streams. Handles must be private inheritable duplicates;
/// they are automatically included in the exact inheritance allow-list.
#[derive(Clone, Debug, Default)]
pub struct StandardHandles {
    pub stdin: Option<Handle>,
    pub stdout: Option<Handle>,
    pub stderr: Option<Handle>,
}
/// Ordinary executable launch. Shell syntax, AppX activation and automatic
/// elevation are not part of this API. Arguments are individually quoted.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    pub executable: PathBuf,
    pub arguments: Vec<OsString>,
    pub current_directory: Option<PathBuf>,
    pub environment: Environment,
    /// Only this allow-list is inherited. Entries must be private duplicates
    /// from Handle::inheritable_duplicate; their raw values are stable and can
    /// be passed to the child in arguments. Source flags are never changed.
    pub inherit_handles: Vec<Handle>,
    pub standard_handles: Option<StandardHandles>,
}
impl LaunchOptions {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            arguments: Vec::new(),
            current_directory: None,
            environment: Environment::Inherit,
            inherit_handles: Vec::new(),
            standard_handles: None,
        }
    }
}
/// Required basenames chosen by the consumer, independent of game semantics.
#[derive(Clone, Debug)]
pub struct StartupRequirements {
    pub modules: Vec<String>,
    pub max_modules: usize,
}
impl Default for StartupRequirements {
    fn default() -> Self {
        Self {
            modules: vec!["kernel32.dll".into(), "kernelbase.dll".into()],
            max_modules: 1024,
        }
    }
}
impl StartupRequirements {
    pub(crate) fn validate(&self) -> Result<()> {
        if !(1..=65536).contains(&self.max_modules) {
            return Err(Error::input("module-walk bound must be 1..=65536"));
        }
        if self.modules.len() > 1024
            || self.modules.iter().any(|s| {
                s.is_empty()
                    || s.len() > 256
                    || !s.is_ascii()
                    || s.bytes().any(|c| c == 0 || c == b'/' || c == b'\\')
            })
        {
            return Err(Error::input(
                "required modules must be nonempty ASCII basenames",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupState {
    Pending,
    Ready,
    Exited(ExitStatus),
}

pub(crate) fn wait_loop<T>(
    timeout: Duration,
    cancel: &CancellationToken,
    mut poll: impl FnMut(Duration) -> Result<Option<T>>,
) -> Result<WaitOutcome<T>> {
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::input("timeout exceeds clock range"))?;
    loop {
        if cancel.is_cancelled() {
            return Ok(WaitOutcome::Cancelled);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        // A zero timeout still permits one nonblocking observation.
        if let Some(value) = poll(left.min(Duration::from_millis(25)))? {
            return Ok(WaitOutcome::Ready(value));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(WaitOutcome::TimedOut);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_timeout_observes_ready_but_cancel_wins_before_poll() {
        let cancel = CancellationToken::default();
        assert_eq!(
            wait_loop(Duration::ZERO, &cancel, |_| Ok(Some(7))).unwrap(),
            WaitOutcome::Ready(7)
        );
        assert_eq!(
            wait_loop::<()>(Duration::ZERO, &cancel, |_| Ok(None)).unwrap(),
            WaitOutcome::TimedOut
        );
        cancel.cancel();
        assert_eq!(
            wait_loop::<()>(Duration::ZERO, &cancel, |_| panic!(
                "must not poll after cancellation"
            ))
            .unwrap(),
            WaitOutcome::Cancelled
        );
    }

    #[test]
    fn cancellation_from_another_owner_stops_before_the_next_poll() {
        let token = CancellationToken::default();
        let other_owner = token.clone();
        let mut polls = 0;
        let outcome = wait_loop::<()>(Duration::from_secs(1), &token, |slice| {
            assert!(slice <= Duration::from_millis(25));
            polls += 1;
            other_owner.cancel();
            Ok(None)
        })
        .unwrap();
        assert_eq!(outcome, WaitOutcome::Cancelled);
        assert_eq!(polls, 1);
    }

    #[test]
    fn wait_errors_keep_the_original_operation_and_status() {
        let error = wait_loop::<()>(
            Duration::from_secs(1),
            &CancellationToken::default(),
            |_| {
                Err(Error {
                    operation: "test wait",
                    kind: ErrorKind::Nt {
                        status: 0xc0000022u32 as i32,
                        create_state: None,
                    },
                })
            },
        )
        .unwrap_err();
        assert_eq!(error.operation, "test wait");
        assert_eq!(error.nt_status(), Some(0xc0000022u32 as i32));
        assert!(error.is_access_denied());
    }

    #[test]
    fn diagnostics_preserve_non_native_errors_and_exit_bits() {
        use std::error::Error as _;
        let error = Error::io("test open", std::io::ErrorKind::PermissionDenied.into());
        assert!(error.is_access_denied());
        assert_eq!(error.nt_status(), None);
        assert!(error.source().is_some());
        assert!(!Error::input("bad input").is_access_denied());
        assert!(ExitStatus(0).success());
        assert!(!ExitStatus(259).success());
        assert_eq!(ExitStatus(0xc0000005u32 as i32).code(), 0xc0000005);
    }

    #[test]
    fn default_access_does_not_request_mutation_or_memory_reads() {
        let base = ProcessAccess::default();
        assert_eq!(base.requested_mask() & (1 | 0x10 | 0x800), 0);
        assert_eq!(
            base.with_terminate().requested_mask(),
            base.requested_mask() | 1
        );
        assert_eq!(
            base.requested_mask(),
            ProcessAccess::default().requested_mask()
        );
    }

    #[test]
    #[cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]
    fn unsupported_backend_rejects_open_and_creation() {
        use unsupported_contract::Process;
        let error = Process::open(1, ProcessAccess::default(), None).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::NotSupported));
        let error = Process::spawn(&LaunchOptions::new("unused.exe")).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::NotSupported));
    }
}
