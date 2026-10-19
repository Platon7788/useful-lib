use crate::*;
fn unsupported<T>() -> Result<T> {
    Err(Error {
        operation: "process control",
        kind: ErrorKind::NotSupported,
    })
}
#[derive(Clone, Debug)]
pub struct Handle {
    // No public constructor and no inhabited value: a failed platform check
    // cannot leave callers with a fictitious owned handle.
    unavailable: std::convert::Infallible,
}
impl Handle {
    /// # Safety
    /// This unsupported-platform stub never accepts ownership.
    pub unsafe fn from_raw_owned(_: usize) -> Result<Self> {
        unsupported()
    }
    pub fn as_raw(&self) -> usize {
        match self.unavailable {}
    }
    pub fn try_duplicate(&self) -> Result<Self> {
        unsupported()
    }
    pub fn inheritable_duplicate(&self) -> Result<Self> {
        unsupported()
    }
}
#[derive(Debug)]
pub struct Process {
    unavailable: std::convert::Infallible,
}
impl Process {
    pub fn spawn(_: &LaunchOptions) -> Result<Self> {
        unsupported()
    }
    pub fn spawn_suspended(_: &LaunchOptions) -> Result<SuspendedProcess> {
        unsupported()
    }
    pub fn open(_: u32, _: ProcessAccess, _: Option<ProcessIdentity>) -> Result<Self> {
        unsupported()
    }
    pub fn pid(&self) -> u32 {
        match self.unavailable {}
    }
    pub fn identity(&self) -> ProcessIdentity {
        match self.unavailable {}
    }
    pub fn image_path(&self) -> Result<PathBuf> {
        unsupported()
    }
    pub fn handle(&self) -> &Handle {
        match self.unavailable {}
    }
    pub fn try_duplicate(&self) -> Result<Self> {
        unsupported()
    }
    pub fn architecture(&self) -> Result<Architecture> {
        unsupported()
    }
    pub fn try_wait(&self) -> Result<Option<ExitStatus>> {
        unsupported()
    }
    pub fn wait(&self, _: Duration, _: &CancellationToken) -> Result<WaitOutcome<ExitStatus>> {
        unsupported()
    }
    pub fn terminate(&self, _: i32) -> Result<()> {
        unsupported()
    }
    pub fn suspend(&self) -> Result<()> {
        unsupported()
    }
    pub fn resume(&self) -> Result<()> {
        unsupported()
    }
    pub fn read_memory(&self, _: u64, _: &mut [u8]) -> Result<()> {
        unsupported()
    }
    pub fn probe_startup(&self, _: &StartupRequirements) -> Result<StartupState> {
        unsupported()
    }
    pub fn wait_startup(
        &self,
        _: &StartupRequirements,
        _: Duration,
        _: &CancellationToken,
    ) -> Result<WaitOutcome<StartupState>> {
        unsupported()
    }
}
#[derive(Debug)]
pub struct SuspendedProcess {
    pub process: Process,
}
impl SuspendedProcess {
    pub fn primary_thread_id(&self) -> Result<u32> {
        unsupported()
    }
    pub fn resume(&mut self) -> Result<()> {
        unsupported()
    }
    pub fn into_process(self) -> Process {
        self.process
    }
}
