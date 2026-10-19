//! Lifecycle tests deliberately launch children with the standard library.
//! They do not exercise startup inspection or alternative creation backends.
#![cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]

use proc_control::{CancellationToken, ErrorKind, ExitStatus, Process, ProcessAccess, WaitOutcome};
use std::{
    process::{Child, Command},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MODE: &str = "PROC_CONTROL_LIFECYCLE_CHILD";

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn child(mode: &str) -> ChildGuard {
    ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lifecycle_fixture", "--nocapture"])
            .env(MODE, mode)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    )
}
fn observe(child: &ChildGuard) -> Process {
    Process::open(child.0.id(), ProcessAccess::default(), None).unwrap()
}

#[test]
fn lifecycle_fixture() {
    match std::env::var(MODE).as_deref() {
        Ok("exit259") => std::process::exit(259),
        Ok("sleep") => std::thread::sleep(Duration::from_secs(30)),
        _ => (),
    }
}

#[test]
fn duplicate_ownership_survives_the_original_owner() {
    let mut child = child("sleep");
    let original = observe(&child);
    let identity = original.identity();
    assert_eq!(
        std::fs::canonicalize(original.image_path().unwrap()).unwrap(),
        std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
    );
    let shared = original.handle().clone();
    let duplicate = original.try_duplicate().unwrap();
    assert_eq!(shared.as_raw(), original.handle().as_raw());
    assert_ne!(duplicate.handle().as_raw(), original.handle().as_raw());
    drop(original);
    drop(shared);
    assert_eq!(duplicate.identity(), identity);
    assert_eq!(duplicate.try_wait().unwrap(), None);
    drop(duplicate);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "dropping all observers must leave the child alive"
    );
}

#[test]
fn cancellation_and_timeout_leave_the_process_alive() {
    let mut child = child("sleep");
    let process = observe(&child);
    assert_eq!(
        process
            .wait(Duration::ZERO, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::TimedOut
    );
    let token = CancellationToken::default();
    let other = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        other.cancel();
    });
    let outcome = process.wait(TIMEOUT, &token).unwrap();
    canceller.join().unwrap();
    assert_eq!(outcome, WaitOutcome::Cancelled);
    assert!(child.0.try_wait().unwrap().is_none());
    // A fresh token can still observe this process after a cancelled wait.
    child.0.kill().unwrap();
    assert!(matches!(
        process
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(_)
    ));
}

#[test]
fn default_rights_are_enforced_and_identity_mismatch_is_rejected() {
    let child = child("sleep");
    let process = observe(&child);
    let error = process.terminate(0).unwrap_err();
    assert!(error.is_access_denied(), "{error}");
    assert!(error.nt_status().is_some());
    let mut wrong = process.identity();
    wrong.created_at_100ns += 1;
    let mismatch = Process::open(child.0.id(), ProcessAccess::default(), Some(wrong)).unwrap_err();
    assert!(
        matches!(mismatch.kind, ErrorKind::IdentityMismatch { expected, actual }
        if expected == wrong && actual == process.identity())
    );
    let authorized = Process::open(
        child.0.id(),
        ProcessAccess::default().with_terminate(),
        Some(process.identity()),
    )
    .unwrap();
    authorized.terminate(23).unwrap();
    assert_eq!(
        process
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(23))
    );
}

#[test]
fn completed_exit_code_259_is_not_mistaken_for_a_running_process() {
    let child = child("exit259");
    let process = observe(&child);
    assert_eq!(
        process
            .wait(TIMEOUT, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(259))
    );
    assert_eq!(process.try_wait().unwrap(), Some(ExitStatus(259)));
    assert_eq!(
        process
            .wait(Duration::ZERO, &CancellationToken::default())
            .unwrap(),
        WaitOutcome::Ready(ExitStatus(259))
    );
}
