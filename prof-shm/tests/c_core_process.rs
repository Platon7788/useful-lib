//! Обмен между настоящими процессами, включая подтверждённую смерть пира.
#![cfg(windows)]
use prof_core::{CallsiteState, ClockSource, Location, LocationId, LocationSlot, Profiler};
use prof_shm::{Control, SessionStatus, ShmConfig, ShmProducer, ShmServer};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
const CHILD_LOBBY: &str = "PROF_SHM_PROCESS_TEST_LOBBY";
const CHILD_MODE: &str = "PROF_SHM_PROCESS_TEST_MODE";
const PEER_EXE: &str = "PROF_SHM_PROCESS_TEST_PEER";
fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "межпроцессный обмен не завершился"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn producer_process_child() {
    let Ok(lobby) = std::env::var(CHILD_LOBBY) else {
        return;
    };
    let profiler = Profiler::builder()
        .clock(ClockSource::Manual)
        .enabled(true)
        .build();
    let producer = ShmProducer::start(
        &profiler,
        ShmConfig {
            lobby,
            name: Some("child-profiler".into()),
            ..ShmConfig::default()
        },
    )
    .unwrap();
    let slot = LocationSlot::new();
    for _ in 0..127 {
        let _zone = profiler.zone(&slot, Location::new("ipc.process", file!(), line!(), "shm"));
        profiler.advance(100);
    }
    profiler.drain_now();
    until(|| producer.stats().rejected_controls == 1);
    assert!(producer.last_error().is_none());
    if std::env::var(CHILD_MODE).as_deref() == Ok("abrupt") {
        // Не вызываем Drop транспорта: родитель должен увидеть PeerDied,
        // а не локальное/штатное отключение. Код выхода успешный намеренно.
        std::process::exit(0);
    }
    drop(producer);
}
fn exercise(mode: &str, expected: SessionStatus) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let lobby = format!(
        "prof.process.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let server = ShmServer::start(&lobby).unwrap();
    let executable = std::env::var_os(PEER_EXE)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap());
    let mut child = ChildGuard(
        Command::new(executable)
            .args(["--exact", "producer_process_child", "--nocapture"])
            .env(CHILD_LOBBY, &lobby)
            .env(CHILD_MODE, mode)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until(|| !server.sessions().is_empty());
    let session = server.sessions()[0].clone();
    assert_eq!(session.pid(), child.0.id());
    assert_eq!(session.name(), "child-profiler");
    until(|| session.live().read().zone_count() == 127);
    session
        .send_control(Control::CallsiteState(
            LocationId::from_raw(4_000_000),
            CallsiteState::Off,
        ))
        .unwrap()
        .wait_timeout(Duration::from_secs(5))
        .unwrap();
    until(|| session.status() != SessionStatus::Streaming);
    assert_eq!(session.status(), expected);
    assert_eq!(session.stats().lost_messages, 0);
    assert_eq!(session.live().read().zone_count(), 127);
    let mut status = None;
    until(|| {
        status = child.0.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success());
}
#[test]
fn c_core_cross_process_graceful_exit_preserves_capture() {
    exercise("graceful", SessionStatus::Exited);
}
#[test]
fn c_core_cross_process_abrupt_exit_is_crashed_and_preserves_capture() {
    exercise("abrupt", SessionStatus::Crashed);
}
