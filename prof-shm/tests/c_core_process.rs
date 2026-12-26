//! Обмен между настоящими процессами, включая подтверждённую смерть пира.
#![cfg(windows)]
use prof_core::{CallsiteState, ClockSource, Location, LocationId, LocationSlot, Profiler};
use prof_shm::{Control, SessionStatus, ShmConfig, ShmProducer, ShmServer};
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use xshm::{
    ChannelConfig, Client, ConnectBudget, DispatchClientOptions, DispatchOptions, DispatchWorker,
    QueueLimits, Server, Wait,
};
const CHILD_LOBBY: &str = "PROF_SHM_PROCESS_TEST_LOBBY";
const CHILD_MODE: &str = "PROF_SHM_PROCESS_TEST_MODE";
const PEER_EXE: &str = "PROF_SHM_PROCESS_TEST_PEER";
const VIEWER_READY: &str = "viewer-ready";
fn until(condition: impl FnMut() -> bool) {
    until_in(Duration::from_secs(15), condition);
}
fn until_in(limit: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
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
fn next_lobby() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "prof.process.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn exercise(mode: &str, expected: SessionStatus) {
    let lobby = next_lobby();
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
        .wait(Wait::For(Duration::from_secs(5)))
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
/// Вьюер либо молчащий продюсер в своём процессе, до закрытия stdin. Без
/// переменной окружения — пустой тест.
#[test]
fn waiting_process_child() {
    let (Ok(lobby), Ok(mode)) = (std::env::var(CHILD_LOBBY), std::env::var(CHILD_MODE)) else {
        return;
    };
    let eof = || {
        let _ = std::io::stdin().read(&mut [0]);
    };
    if mode == "viewer" {
        let start = Instant::now();
        let _server = ShmServer::start(&lobby).unwrap();
        // Ядро ждёт прежнего сервера до 6,3 с.
        assert!(start.elapsed() < Duration::from_secs(10));
        println!("{VIEWER_READY}");
        eof();
        return;
    }
    let profiler = Profiler::new();
    // Свой коллектор, чтобы не мерить миллисекундный, который запустил бы продюсер.
    assert!(profiler.start_collector(Duration::from_secs(600)));
    let config = ShmConfig {
        lobby,
        ..ShmConfig::default()
    };
    let _producer = ShmProducer::start(&profiler, config).unwrap();
    eof();
}
/// Вьюер в своём процессе, старт которого уже вернулся.
fn ready_viewer(lobby: &str) -> ChildGuard {
    let mut child = waiting(lobby, "viewer");
    let output = BufReader::new(child.0.stdout.take().unwrap());
    let (ready, started) = mpsc::channel();
    std::thread::spawn(move || {
        // Перед словом в той же строке может стоять имя теста.
        if output
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains(VIEWER_READY))
        {
            let _ = ready.send(());
        }
    });
    // 10 с старту, остальное — запуску процесса. Не вышло — канал закроется сразу.
    started
        .recv_timeout(Duration::from_secs(20))
        .expect("вьюер не запустился");
    child
}
fn waiting(lobby: &str, mode: &str) -> ChildGuard {
    ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "waiting_process_child", "--nocapture"])
            .env(CHILD_LOBBY, lobby)
            .env(CHILD_MODE, mode)
            .stdin(Stdio::piped())
            .stdout(if mode == "viewer" {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()
            .unwrap(),
    )
}
/// Убитый вьюер не успел ничего сообщить: продюсер замечает его конец сам и
/// подключается к следующему.
#[test]
fn a_killed_viewer_is_replaced_by_the_next_one() {
    let lobby = next_lobby();
    let profiler = Profiler::new();
    let producer = ShmProducer::start(
        &profiler,
        ShmConfig {
            lobby: lobby.clone(),
            ..ShmConfig::default()
        },
    )
    .unwrap();
    // Меньше 10 с, через которые ядро перепроверяет само: иначе потерянного
    // сигнала тест не заметил бы. Старт вьюера в этот срок не входит.
    let limit = Duration::from_secs(5);
    for viewer in 1..=3 {
        let child = ready_viewer(&lobby);
        until_in(limit, || producer.stats().connects == viewer);
        drop(child); // kill
        until_in(limit, || !producer.is_connected());
    }
    let stats = producer.stats();
    assert_eq!((stats.rejections, stats.halted), (0, false), "{stats:?}");
}
/// Процессорное время процесса, мс: ядро и пользователь.
fn processor_ms(child: &ChildGuard) -> u64 {
    let ask = format!(
        "[int64](Get-Process -Id {}).TotalProcessorTime.TotalMilliseconds",
        child.0.id()
    );
    let answer = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ask])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&answer.stdout);
    text.trim().parse().unwrap()
}
/// Ждущий продюсер не крутится: без вьюера, рядом с полным вьюером и рядом с
/// чужим сервером, к которому подключиться нельзя. Редкий опрос так не
/// заметить: его ловит `a_producer_without_a_viewer_does_not_poll`.
#[test]
fn a_waiting_producer_costs_no_processor_time() {
    /// Десятая часть ядра: холостой цикл занимает его целиком.
    const LIMIT_MS: u64 = 1000;
    let lobbies = [next_lobby(), next_lobby(), next_lobby()];
    let options = DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    };
    let _full =
        DispatchWorker::start(&lobbies[1], options, QueueLimits::default(), |_, _| {}).unwrap();
    let _occupant = Client::connect_dispatch(
        &lobbies[1],
        0,
        "occupant",
        DispatchClientOptions::default(),
        ConnectBudget::Attempt,
        None,
    )
    .unwrap();
    let _foreign = Server::bind(&lobbies[2], ChannelConfig::default()).unwrap();
    let producers = lobbies.each_ref().map(|lobby| waiting(lobby, "producer"));
    std::thread::sleep(Duration::from_secs(3));
    let before = producers.each_ref().map(processor_ms);
    std::thread::sleep(Duration::from_secs(10));
    let after = producers.each_ref().map(processor_ms);
    for (place, (before, after)) in ["нет вьюера", "полный вьюер", "чужой сервер"]
        .into_iter()
        .zip(before.into_iter().zip(after))
    {
        let spent = after - before;
        eprintln!("{place}: {spent} мс за 10 с");
        assert!(spent < LIMIT_MS, "{place}: {spent} мс за 10 с");
    }
}
