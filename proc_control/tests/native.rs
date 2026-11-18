#![cfg(windows)]
use proc_control::*;
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
static SERIAL: Mutex<()> = Mutex::new(());
static NEXT: AtomicUsize = AtomicUsize::new(1);
const TIMEOUT: Duration = Duration::from_secs(10);

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_proc-control-fixture"))
}
fn options(args: &[&str]) -> LaunchOptions {
    let mut options = LaunchOptions::new(fixture());
    options.arguments = args.iter().map(OsString::from).collect();
    options
}
struct Child(Process);
impl Drop for Child {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.terminate(0x55);
        }
        let _ = self.0.wait(TIMEOUT, &CancellationToken::default());
    }
}
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "proc control тест {} {}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_creation_exit_status_and_identity() {
    let _serial = SERIAL.lock().unwrap();
    let child = Child(Process::spawn(&options(&["exit", "7"])).unwrap());
    assert_ne!(child.0.pid(), 0);
    assert!(child.0.identity().created_at_100ns > 0);
    assert_eq!(
        child
            .0
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(7))
    );
    assert_eq!(child.0.try_wait().unwrap(), Some(ExitStatus(7)));
}

#[test]
fn ordinary_gui_subsystem_image_initializes_user32() {
    let _serial = SERIAL.lock().unwrap();
    let child = Child(
        Process::spawn(&LaunchOptions::new(env!(
            "CARGO_BIN_EXE_proc-control-gui-fixture"
        )))
        .unwrap(),
    );
    assert_eq!(
        child
            .0
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(0))
    );
}

#[test]
fn explicit_standard_output_uses_only_the_supplied_handle() {
    use std::os::windows::io::IntoRawHandle;
    let _serial = SERIAL.lock().unwrap();
    let directory = Directory::new();
    let path = directory.0.join("stdout.txt");
    let file = std::fs::File::create(&path).unwrap();
    // SAFETY: into_raw_handle transfers the File's unique handle to this owner.
    let file = unsafe { Handle::from_raw_owned(file.into_raw_handle() as usize) }.unwrap();
    let output = file.inheritable_duplicate().unwrap();
    let mut opts = options(&["stdout"]);
    opts.standard_handles = Some(StandardHandles {
        stdout: Some(output),
        ..Default::default()
    });
    let child = Child(Process::spawn(&opts).unwrap());
    assert_eq!(
        child
            .0
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(0))
    );
    drop(opts);
    drop(file);
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "native standard output\n"
    );
}

#[test]
fn report_roundtrips_unicode_arguments_cwd_and_environment() {
    use std::os::windows::ffi::OsStrExt;
    let _serial = SERIAL.lock().unwrap();
    let directory = Directory::new();
    let report = directory.0.join("report.txt");
    let mut opts = LaunchOptions::new(fixture());
    opts.current_directory = Some(directory.0.clone());
    let args: Vec<OsString> = ["", "a b", "a\"b", "tail\\", "\\\"", "Проверка 日本語"]
        .iter()
        .map(OsString::from)
        .collect();
    opts.arguments = [
        vec!["report".into(), report.as_os_str().into()],
        args.clone(),
    ]
    .concat();
    opts.environment =
        Environment::Explicit(vec![("PROC_CONTROL_TEST".into(), "Значение 日本語".into())]);
    let child = Child(Process::spawn(&opts).unwrap());
    assert_eq!(
        child
            .0
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(0))
    );
    let actual = std::fs::read_to_string(&report).unwrap();
    let hex = |s: &std::ffi::OsStr| {
        s.encode_wide()
            .map(|c| format!("{c:04x}"))
            .collect::<String>()
    };
    assert!(actual.contains(&format!(
        "env={}\n",
        hex(std::ffi::OsStr::new("Значение 日本語"))
    )));
    assert!(
        actual.contains(&format!("cwd={}\n", hex(directory.0.as_os_str()))),
        "{actual}"
    );
    let expected: Vec<_> = args.iter().map(|a| format!("arg={}", hex(a))).collect();
    let lines: Vec<_> = actual.lines().filter(|l| l.starts_with("arg=")).collect();
    assert_eq!(lines, expected);
}

#[test]
fn suspended_startup_timeout_cancellation_resume_and_drop_ownership() {
    let _serial = SERIAL.lock().unwrap();
    let mut suspended = Process::spawn_suspended(&options(&["sleep"])).unwrap();
    let keeper = Child(suspended.process.try_duplicate().unwrap());
    assert!(suspended.primary_thread_id().unwrap() > 0);
    let req = StartupRequirements::default();
    assert_eq!(
        suspended.process.probe_startup(&req).unwrap(),
        StartupState::Pending
    );
    assert_eq!(
        suspended
            .process
            .wait_startup(
                &req,
                Duration::from_millis(40),
                &CancellationToken::default()
            )
            .unwrap(),
        WaitOutcome::TimedOut
    );
    let cancelled = CancellationToken::default();
    cancelled.cancel();
    assert_eq!(
        suspended
            .process
            .wait_startup(&req, TIMEOUT, &cancelled)
            .unwrap(),
        WaitOutcome::Cancelled
    );
    suspended.resume().unwrap();
    assert!(suspended.resume().is_err());
    assert_eq!(
        suspended
            .process
            .wait_startup(&req, TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(StartupState::Ready)
    );
    drop(suspended);
    assert_eq!(
        keeper.0.try_wait().unwrap(),
        None,
        "dropping an owner must not kill the child"
    );
    assert_eq!(
        keeper
            .0
            .wait(Duration::ZERO, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::TimedOut
    );
    keeper.0.suspend().unwrap();
    keeper.0.resume().unwrap();
}

#[test]
fn opening_checks_identity_and_does_not_silently_escalate_access() {
    let _serial = SERIAL.lock().unwrap();
    let child = Child(Process::spawn(&options(&["sleep"])).unwrap());
    let observed = Process::open(
        child.0.pid(),
        ProcessAccess::default(),
        Some(child.0.identity()),
    )
    .unwrap();
    assert_eq!(observed.identity(), child.0.identity());
    assert!(observed.terminate(0).is_err());
    let mut wrong = child.0.identity();
    wrong.created_at_100ns += 1;
    assert!(Process::open(child.0.pid(), ProcessAccess::default(), Some(wrong)).is_err());
    assert!(Process::open(0, ProcessAccess::default(), None).is_err());
}

#[test]
fn explicitly_inherited_handle_has_a_stable_child_value() {
    let _serial = SERIAL.lock().unwrap();
    let mut event = std::ptr::null_mut();
    // SAFETY: receives an owned synchronization event; no existing object is changed.
    let status =
        unsafe { syscalls::nt_create_event(&mut event, 0x1f0003, std::ptr::null_mut(), 0, 0) };
    assert!(status >= 0);
    // SAFETY: the successful call above transferred one unique event handle.
    let event = unsafe { Handle::from_raw_owned(event as usize) }.unwrap();
    let inherited = event.inheritable_duplicate().unwrap();
    let value = format!("{:x}", inherited.as_raw());
    let mut opts = options(&["signal", &value]);
    opts.inherit_handles.push(inherited);
    let child = Child(Process::spawn(&opts).unwrap());
    assert_eq!(
        child
            .0
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(0))
    );
    let mut timeout = 0;
    assert_eq!(
        // SAFETY: retained event handle and a nonblocking timeout.
        unsafe {
            syscalls::nt_wait_for_single_object(event.as_raw() as syscalls::HANDLE, 0, &mut timeout)
        },
        0
    );
}

#[test]
fn allow_list_rejects_handles_that_are_not_private_inheritable_duplicates() {
    let _serial = SERIAL.lock().unwrap();
    let mut event = std::ptr::null_mut();
    // SAFETY: receives an owned synchronization event; no existing object is changed.
    let status =
        unsafe { syscalls::nt_create_event(&mut event, 0x1f0003, std::ptr::null_mut(), 0, 0) };
    assert!(status >= 0);
    // SAFETY: the successful call above transferred one unique event handle.
    let raw = unsafe { Handle::from_raw_owned(event as usize) }.unwrap();
    // `raw` was NOT produced through inheritable_duplicate, so the allow-list
    // guard in spawn_suspended must refuse it before NtCreateUserProcess runs.
    let mut opts = options(&["exit", "0"]);
    opts.inherit_handles.push(raw);
    let error = Process::spawn(&opts).expect_err("non-inheritable handle must be rejected");
    assert!(
        matches!(error.kind, ErrorKind::InvalidInput(_)),
        "expected InvalidInput, got {error:?}"
    );
}

#[test]
#[ignore = "requires a separately built i686 fixture; see README.md"]
fn x64_host_controls_a_real_x86_child() {
    let _serial = SERIAL.lock().unwrap();
    if !cfg!(target_arch = "x86_64") {
        return;
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/i686-pc-windows-msvc/debug/proc-control-fixture.exe");
    assert!(
        path.is_file(),
        "build the i686 test fixture before this integration suite: {}",
        path.display()
    );
    let mut opts = LaunchOptions::new(path);
    opts.arguments = vec!["sleep".into()];
    let child = Child(Process::spawn(&opts).unwrap());
    assert_eq!(child.0.architecture().unwrap(), Architecture::X86);
    assert_eq!(
        child
            .0
            .wait_startup(
                &StartupRequirements::default(),
                TIMEOUT,
                &CancellationToken::default()
            )
            .unwrap(),
        WaitOutcome::Ready(StartupState::Ready)
    );
}

fn handle_count() -> u32 {
    let (mut count, mut length) = (0u32, 0u32);
    assert_eq!(
        // SAFETY: current-process pseudo-handle and correctly sized u32 output.
        unsafe {
            syscalls::nt_query_information_process(
                usize::MAX as syscalls::HANDLE,
                20,
                (&mut count as *mut u32).cast(),
                4,
                &mut length,
            )
        },
        0
    );
    count
}

#[test]
fn failed_image_creation_closes_partial_handles() {
    let _serial = SERIAL.lock().unwrap();
    let directory = Directory::new();
    let invalid = directory.0.join("not-an-image.exe");
    std::fs::write(&invalid, b"not an executable").unwrap();
    let before = handle_count();
    for _ in 0..32 {
        assert!(Process::spawn(&LaunchOptions::new(&invalid)).is_err());
    }
    let after = handle_count();
    assert!(
        after <= before + 2,
        "native creation leaked handles: {before} -> {after}"
    );
}

#[test]
fn repeated_suspended_creation_retains_process_and_thread_handles() {
    let _serial = SERIAL.lock().unwrap();
    for iteration in 0..128 {
        let suspended = Process::spawn_suspended(&options(&["sleep"]))
            .unwrap_or_else(|error| panic!("creation {iteration}: {error:?}"));
        let keeper = Child(suspended.process.try_duplicate().unwrap());
        let thread_id = suspended
            .primary_thread_id()
            .unwrap_or_else(|error| panic!("thread {iteration}: {error:?}"));
        assert_ne!(thread_id, 0);
        assert_eq!(keeper.0.try_wait().unwrap(), None);
        drop(suspended);
        assert_eq!(keeper.0.try_wait().unwrap(), None);
    }
}
