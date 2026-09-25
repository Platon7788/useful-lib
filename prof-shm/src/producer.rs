//! Продюсер: профайлер приложения → вьюер через xshm (SPEC §7.2–7.5).
//!
//! Синк профайлера копит wire-блоки в **истории** (последние
//! `history_bytes`, по умолчанию 32 МиБ — поздний вьюер видит недавнее
//! прошлое) и, пока вьюер подключён, в очереди отправки (не больше
//! `backlog_bytes`; переполнение выбрасывает старейшие блоки — вьюер видит
//! разрыв `seq` блока и честно закрывает оборванные зоны).
//!
//! Поток `prof-shm` — только по событиям:
//! - нет вьюера — спит на маяке лобби (`xshm::Beacon`) и своём сигнале
//!   остановки: ни одного пробуждения, ни одной попытки подключения;
//! - вьюер появился — подключается, шлёт `HELLO` (заголовок потока),
//!   `DEFS` (все определения — из таблиц последнего слива), историю
//!   (`DATA` с [`FLAG_BACKLOG`](crate::proto::FLAG_BACKLOG)),
//!   `BACKLOG_END`, дальше — живые блоки: спит на условной переменной,
//!   будит слив профайлера;
//! - отправка — только `try_send` (без перезаписи непрочитанного); очередь
//!   xshm полна — единственное место с коротким отступом (1 мс): у
//!   очереди нет события «освободилось место»;
//! - вьюер ушёл или умер (xshm замечает смерть за 1–4 мс) — снова сон на
//!   маяке, история продолжает копиться.
//!
//! Команды вьюера ([`Control`](crate::proto::Control)) применяются к
//! профайлеру сразу, в потоке xshm.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use prof_core::format::{BlockWriter, PlotDef, StreamInfo};
use prof_core::{Location, LocationId, Profiler, Sink, SinkId, Snapshot, ThreadDef};
use xshm::{
    Beacon, ClientRegistration, DisconnectReason, DispatchClient, DispatchClientHandler,
    DispatchClientOptions, MAX_MESSAGE_SIZE, ShmError,
};

use crate::proto::{self, Control, Header};

/// Настройки продюсера.
#[derive(Clone, Debug)]
pub struct ShmConfig {
    /// Имя лобби (`PROF_SHM_LOBBY` или `prof.lobby`; без префикса —
    /// `Local\`, вьюер из другой сессии — `Global\...`).
    pub lobby: String,
    /// Имя приложения в лобби (`None` — из заголовка потока).
    pub name: Option<String>,
    /// История для позднего вьюера, байт wire-блоков (0 — без истории).
    pub history_bytes: usize,
    /// Очередь отправки подключённому вьюеру, байт.
    pub backlog_bytes: usize,
    /// Писать только пока вьюер подключён: синк профайлера цепляется при
    /// подключении и снимается при отключении — с
    /// `Profiler::set_on_demand(true)` приложение без вьюера платит только
    /// выключенный путь. История при этом не ведётся.
    pub on_demand: bool,
}

impl Default for ShmConfig {
    /// `PROF_SHM_LOBBY` / `prof.lobby`, история и очередь по 32 МиБ.
    fn default() -> Self {
        Self {
            lobby: std::env::var("PROF_SHM_LOBBY").unwrap_or_else(|_| "prof.lobby".to_owned()),
            name: None,
            history_bytes: 32 << 20,
            backlog_bytes: 32 << 20,
            on_demand: false,
        }
    }
}

/// Счётчики продюсера.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShmStats {
    /// Вьюер подключён.
    pub connected: bool,
    /// Подключений за жизнь продюсера.
    pub connects: u64,
    /// Отправлено сообщений.
    pub sent_messages: u64,
    /// Отправлено байт (с заголовками).
    pub sent_bytes: u64,
    /// Блоков выброшено из переполненной очереди отправки.
    pub dropped_blocks: u64,
    /// Байт в истории.
    pub history_bytes: usize,
    /// Ожиданий места в очереди xshm (вьюер не успевал читать).
    pub backpressure_waits: u64,
    /// Команд вьюера применено.
    pub controls: u64,
}

/// Таблицы определений последнего слива.
#[derive(Clone)]
struct Tables {
    info: Arc<StreamInfo>,
    locations: Arc<[Location]>,
    threads: Arc<[ThreadDef]>,
    plots: Arc<[(LocationId, PlotDef)]>,
}

#[derive(Default)]
struct Queue {
    history: VecDeque<Arc<[u8]>>,
    history_bytes: usize,
    pending: VecDeque<Arc<[u8]>>,
    pending_bytes: usize,
    tables: Option<Tables>,
    /// Идёт передача вьюеру: новые блоки — и в очередь отправки.
    streaming: bool,
    /// Канал поднят (событие xshm `on_connect`).
    channel_up: bool,
    /// Канал разорван.
    disconnected: bool,
}

struct State {
    config: ShmConfig,
    queue: Mutex<Queue>,
    cv: Condvar,
    stop: AtomicBool,
    stop_beacon: Beacon,
    stats: Mutex<ShmStats>,
    seq: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn wait<'a>(&self, q: MutexGuard<'a, Queue>) -> MutexGuard<'a, Queue> {
        self.cv.wait(q).unwrap_or_else(PoisonError::into_inner)
    }
}

/// Синк: блоки — в историю и (при передаче) в очередь отправки.
struct ShmSink(Arc<State>);

impl Sink for ShmSink {
    fn on_snapshot(&mut self, snap: &Snapshot) {
        let s = &self.0;
        let mut q = lock(&s.queue);
        q.tables = Some(Tables {
            info: Arc::clone(&snap.info),
            locations: Arc::clone(&snap.locations),
            threads: Arc::clone(&snap.threads),
            plots: Arc::clone(&snap.plots),
        });
        let mut dropped = 0u64;
        for b in &snap.blocks {
            let block: Arc<[u8]> = Arc::from(&b.bytes[..]);
            if s.config.history_bytes > 0 && !s.config.on_demand {
                q.history_bytes += block.len();
                q.history.push_back(Arc::clone(&block));
                while q.history_bytes > s.config.history_bytes {
                    match q.history.pop_front() {
                        Some(old) => q.history_bytes -= old.len(),
                        None => break,
                    }
                }
            }
            if q.streaming {
                q.pending_bytes += block.len();
                q.pending.push_back(block);
                while q.pending_bytes > s.config.backlog_bytes {
                    match q.pending.pop_front() {
                        Some(old) => {
                            q.pending_bytes -= old.len();
                            dropped += 1;
                        }
                        None => break,
                    }
                }
            }
        }
        let history = q.history_bytes;
        let wake = q.streaming && !q.pending.is_empty();
        drop(q);
        {
            let mut st = lock(&s.stats);
            st.dropped_blocks += dropped;
            st.history_bytes = history;
        }
        if wake {
            s.cv.notify_all();
        }
    }
}

/// Обработчик канала: подключение, разрыв, команды вьюера.
struct Handler {
    state: Arc<State>,
    profiler: Profiler,
}

impl DispatchClientHandler for Handler {
    fn on_connect(&self, _client_id: u32, _channel_name: &str) {
        lock(&self.state.queue).channel_up = true;
        self.state.cv.notify_all();
    }

    fn on_disconnect(&self) {
        lock(&self.state.queue).disconnected = true;
        self.state.cv.notify_all();
    }

    fn on_disconnect_reason(&self, _reason: DisconnectReason) {
        self.on_disconnect();
    }

    fn on_message(&self, data: &[u8]) {
        let Some((h, payload)) = Header::parse(data) else {
            return;
        };
        match h.ty {
            proto::CONTROL => {
                let Some(c) = Control::decode(payload) else {
                    return;
                };
                match c {
                    Control::CallsiteState(id, state) => prof_core::set_callsite_state(id, state),
                    Control::MinZoneNs(ns) => self.profiler.set_min_zone_ns(ns),
                    Control::Enabled(on) => self.profiler.set_enabled(on),
                }
                lock(&self.state.stats).controls += 1;
            }
            proto::BYE => self.on_disconnect(),
            _ => {}
        }
    }
}

/// Продюсер: передача записи профайлера вьюеру (см. модуль).
pub struct ShmProducer {
    state: Arc<State>,
    profiler: Profiler,
    sink: Arc<Mutex<Option<SinkId>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ShmProducer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShmProducer")
            .field("lobby", &self.state.config.lobby)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

static NEXT_STOP: AtomicU64 = AtomicU64::new(1);

impl ShmProducer {
    /// Запустить продюсер. Если у профайлера нет фонового коллектора, он
    /// запускается (1 мс): слив будит передачу.
    ///
    /// # Errors
    ///
    /// Маяк лобби или сигнал остановки не открылись, поток не создан.
    pub fn start(profiler: &Profiler, config: ShmConfig) -> Result<Self, ShmError> {
        if !profiler.collector_running() {
            let _ = profiler.start_collector(Duration::from_millis(1));
        }
        let stop_name = format!(
            "prof.shm.stop.{}.{}",
            std::process::id(),
            NEXT_STOP.fetch_add(1, Ordering::Relaxed)
        );
        let state = Arc::new(State {
            config,
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            stop_beacon: Beacon::open(&stop_name)?,
            stats: Mutex::new(ShmStats::default()),
            seq: AtomicU64::new(0),
        });
        let lobby = Beacon::open(&state.config.lobby)?;
        let sink = Arc::new(Mutex::new(None));
        if !state.config.on_demand {
            *lock(&sink) = Some(profiler.add_sink(Box::new(ShmSink(Arc::clone(&state)))));
        }
        let thread = {
            let (state, profiler, sink) = (Arc::clone(&state), profiler.clone(), Arc::clone(&sink));
            std::thread::Builder::new()
                .name("prof-shm".into())
                .spawn(move || run(&state, &profiler, &sink, &lobby))
                .map_err(|e| ShmError::WindowsError {
                    code: e.raw_os_error().map_or(u32::MAX, |c| c as u32),
                    context: "spawn prof-shm",
                })?
        };
        Ok(Self {
            state,
            profiler: profiler.clone(),
            sink,
            thread: Some(thread),
        })
    }

    /// Счётчики.
    #[must_use]
    pub fn stats(&self) -> ShmStats {
        *lock(&self.state.stats)
    }

    /// Вьюер подключён.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.stats().connected
    }

    /// Остановить (то же делает `Drop`): штатный `BYE` вьюеру, поток
    /// дожидается.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        let _ = self.state.stop_beacon.raise();
        self.state.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(id) = lock(&self.sink).take() {
            self.profiler.remove_sink(id);
        }
    }
}

impl Drop for ShmProducer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Цикл потока `prof-shm`.
fn run(state: &Arc<State>, profiler: &Profiler, sink: &Mutex<Option<SinkId>>, lobby: &Beacon) {
    while !state.stop.load(Ordering::Acquire) {
        // Ждать вьюер или остановку — без опроса.
        match Beacon::wait_any(&[lobby, &state.stop_beacon], None) {
            Ok(Some(0)) => {}
            _ => break,
        }
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let connected = session(state, profiler, sink);
        if !connected && !state.stop.load(Ordering::Acquire) {
            // Маяк взведён, а лобби не отвечает (вьюер упал, не сбросив
            // маяк): отступ, а не холостой цикл.
            let _ = Beacon::wait_any(&[&state.stop_beacon], Some(Duration::from_secs(1)));
        }
    }
}

/// Одно подключение: `true`, если канал поднялся.
fn session(state: &Arc<State>, profiler: &Profiler, sink: &Mutex<Option<SinkId>>) -> bool {
    let info = profiler.stream_info_arc();
    let name = state.config.name.clone().unwrap_or_else(|| {
        let exe = std::path::Path::new(info.exe_path.as_ref())
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        match (info.app_name.is_empty(), exe.is_empty()) {
            (false, false) => format!("{} ({exe})", info.app_name),
            (false, true) => info.app_name.to_string(),
            (true, _) => exe,
        }
    });
    {
        let mut q = lock(&state.queue);
        q.channel_up = false;
        q.disconnected = false;
    }
    let handler = Arc::new(Handler {
        state: Arc::clone(state),
        profiler: profiler.clone(),
    });
    let options = DispatchClientOptions {
        lobby_timeout: Duration::from_millis(200),
        response_timeout: Duration::from_secs(1),
        channel_timeout: Duration::from_secs(2),
        max_send_queue: 512,
        ..DispatchClientOptions::default()
    };
    let registration = ClientRegistration {
        pid: std::process::id(),
        revision: proto::PROTO_REV,
        name,
    };
    let Ok(client) = DispatchClient::connect(&state.config.lobby, registration, handler, options)
    else {
        return false;
    };
    // Канал поднимается асинхронно — ждать события `on_connect`.
    {
        let mut q = lock(&state.queue);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !q.channel_up && !q.disconnected && !state.stop.load(Ordering::Acquire) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            q = state
                .cv
                .wait_timeout(q, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !q.channel_up {
            drop(q);
            client.stop();
            return false;
        }
    }
    if state.config.on_demand {
        *lock(sink) = Some(profiler.add_sink(Box::new(ShmSink(Arc::clone(state)))));
        // Преамбула позднего синка (все определения) — сразу.
        profiler.drain_now();
    }
    lock(&state.stats).connects += 1;
    lock(&state.stats).connected = true;
    state.seq.store(0, Ordering::Relaxed);
    let _ = stream(state, &client);
    {
        let mut q = lock(&state.queue);
        q.streaming = false;
        q.pending.clear();
        q.pending_bytes = 0;
    }
    if state.config.on_demand
        && let Some(id) = lock(sink).take()
    {
        profiler.remove_sink(id);
    }
    if state.stop.load(Ordering::Acquire) {
        let _ = send(state, &client, proto::BYE, 0, &[]);
    }
    client.stop();
    lock(&state.stats).connected = false;
    true
}

/// Передача: заголовок, определения, история, живые блоки.
fn stream(state: &State, client: &DispatchClient) -> Result<(), ShmError> {
    let (history, tables) = {
        let mut q = lock(&state.queue);
        q.streaming = true;
        (
            q.history.iter().cloned().collect::<Vec<_>>(),
            q.tables.clone(),
        )
    };
    let info = tables
        .as_ref()
        .map_or_else(StreamInfo::default, |t| (*t.info).clone());
    let mut payload = Vec::new();
    info.encode(&mut payload);
    send(state, client, proto::HELLO, 0, &payload)?;
    if let Some(t) = &tables {
        send(state, client, proto::DEFS, 0, &defs_block(t))?;
    }
    send_blocks(state, client, proto::FLAG_BACKLOG, &history)?;
    send(state, client, proto::BACKLOG_END, 0, &[])?;
    loop {
        let batch: Vec<Arc<[u8]>> = {
            let mut q = lock(&state.queue);
            while q.pending.is_empty() && !q.disconnected && !state.stop.load(Ordering::Acquire) {
                q = state.wait(q);
            }
            if q.disconnected || state.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            q.pending_bytes = 0;
            q.pending.drain(..).collect()
        };
        send_blocks(state, client, 0, &batch)?;
    }
}

/// Блок системного потока со всеми определениями.
fn defs_block(t: &Tables) -> Vec<u8> {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    for (i, loc) in t.locations.iter().enumerate() {
        let id = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
        w.def_callsite(id, loc);
    }
    for th in t.threads.iter() {
        w.def_thread(th.stream_id, th.os_tid, &th.name);
    }
    for (id, def) in t.plots.iter() {
        w.def_plot(*id, def);
    }
    w.finish()
}

/// Упаковать блоки в сообщения `DATA` (сколько влезет в одно) и отправить.
fn send_blocks(
    state: &State,
    client: &DispatchClient,
    flags: u8,
    blocks: &[Arc<[u8]>],
) -> Result<(), ShmError> {
    let max = MAX_MESSAGE_SIZE - proto::HEADER;
    let mut payload = Vec::with_capacity(max);
    for b in blocks {
        if proto::framed_len(b.len()) > max {
            continue; // блок потока ≤ 60 КиБ — сюда не попасть
        }
        if payload.len() + proto::framed_len(b.len()) > max {
            send(state, client, proto::DATA, flags, &payload)?;
            payload.clear();
        }
        proto::push_block(&mut payload, b);
    }
    if !payload.is_empty() {
        send(state, client, proto::DATA, flags, &payload)?;
    }
    Ok(())
}

/// Отправить без потерь: очередь xshm полна — ждать места (1 мс, до
/// разрыва или остановки).
fn send(
    state: &State,
    client: &DispatchClient,
    ty: u8,
    flags: u8,
    payload: &[u8],
) -> Result<(), ShmError> {
    let mut msg = Vec::with_capacity(proto::HEADER + payload.len());
    Header {
        ty,
        flags,
        seq: u32::try_from(state.seq.fetch_add(1, Ordering::Relaxed) & u64::from(u32::MAX))
            .unwrap_or(0),
    }
    .write(&mut msg);
    msg.extend_from_slice(payload);
    loop {
        match client.try_send(&msg) {
            Ok(()) => {
                let mut st = lock(&state.stats);
                st.sent_messages += 1;
                st.sent_bytes += msg.len() as u64;
                return Ok(());
            }
            Err(ShmError::QueueFull) => {
                lock(&state.stats).backpressure_waits += 1;
                if lock(&state.queue).disconnected || state.stop.load(Ordering::Acquire) {
                    return Err(ShmError::NotConnected);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
}
