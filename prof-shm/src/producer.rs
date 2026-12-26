//! Продюсер: профайлер приложения → вьюер через xshm (SPEC §7.2–7.5).
//!
//! Синк профайлера копит wire-блоки в **истории** (последние
//! `history_bytes`, по умолчанию 32 МиБ — поздний вьюер видит недавнее
//! прошлое) и, пока вьюер подключён, в очереди отправки (не больше
//! `backlog_bytes`; переполнение выбрасывает старейшие блоки потоков —
//! вьюер видит разрыв `seq` блока и честно закрывает оборванные зоны;
//! блоки системного потока с определениями не выбрасываются, а если
//! пришлось — перед следующими данными заново уходят все определения).
//!
//! Поток `prof-shm` — только по событиям:
//! - нет вьюера — спит в наблюдателе (`xshm::ServerWatch`) до его появления или
//!   остановки: без попыток подключения, с одной страховочной проверкой в 10 с;
//! - вьюер появился — подключается (если у вьюера нет мест, спит до
//!   свободного), шлёт `HELLO` (заголовок потока), `DEFS` (все определения — из
//!   таблиц последнего слива, блоками ≤ 60 КиБ), историю (`DATA` с
//!   [`FLAG_BACKLOG`](crate::proto::FLAG_BACKLOG)), `BACKLOG_END`, дальше —
//!   живые блоки: спит на условной переменной, будит слив профайлера;
//! - отправка — только `try_send` (без перезаписи непрочитанного); очередь
//!   xshm полна — сон до события «вьюер освободил место»
//!   (`ClientEvent::QueueAvailable`), без опроса;
//! - вьюер ушёл или умер — отступ и снова сон до следующего вьюера, история
//!   продолжает копиться;
//! - вьюер отказал (`BYE` с причиной: чужая ревизия протокола, сессию
//!   закрыли во вьюере, ошибка) — сон до конца того запуска вьюера, который
//!   принял подключение (остановка, смерть процесса или смена другим); к нему
//!   же не переподключается;
//! - любая другая ошибка — экспоненциальный отступ (100 мс … 30 с),
//!   прерываемый остановкой; у нового запуска вьюера он начинается заново, но
//!   наименьшая пауза есть всегда: мгновенных переподключений нет.
//!
//! Команды вьюера ([`Control`](crate::proto::Control)) применяются к
//! профайлеру сразу, в потоке xshm; id колсайта проверяется по таблице
//! последнего слива.
//!
//! **Память продюсера** (верхняя граница): история `history_bytes` +
//! очередь отправки `backlog_bytes` + порция в полёте ≤ 1 МиБ + очередь
//! xshm ≤ 64 сообщения × 64 КиБ = 4 МиБ + кольца канала 2 × 2 МиБ
//! (разделяемая память). Блок, лежащий и в истории, и в очереди, хранится
//! один раз.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use prof_core::format::{BlockWriter, MAX_BLOCK_BYTES, MAX_BUILD_ID_BYTES, PlotDef};
use prof_core::mem::{Definition, MAX_CALLSTACK_FRAMES};
use prof_core::{Location, LocationId, Profiler, Sink, SinkId, Snapshot, ThreadDef};
use xshm::{
    CancellationToken, Client, ClientEvent, ClientSender, ClientWorker, ConnectBudget,
    DispatchClientOptions, Error as ShmError, QueueLimits, ServerInstance, ServerTrust,
    ServerWatch, Wait, WatchOptions, WhenFull, wait_any,
};

use crate::proto::{self, Bye, ByeReason, Control, Header};

/// Порция истории / очереди за один проход потока передачи.
const CHUNK_BYTES: usize = 1 << 20;
/// Очередь xshm (сообщений ≤ 64 КиБ): вдвое больше кольца канала (2 МиБ).
const MAX_SEND_QUEUE: usize = 64;
/// Отступ после ошибки: от…
const BACKOFF_MIN: Duration = Duration::from_millis(100);
/// …до.
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Сессия не короче этого — отступ сбрасывается к минимуму.
const STABLE_SESSION: Duration = Duration::from_secs(5);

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
    /// Какому вьюеру верить. По умолчанию — [`ServerTrust::SameUser`]: вьюеру
    /// того же пользователя, SYSTEM или администраторов. Продюсеру другого
    /// пользователя, в том числе службе SYSTEM при вьюере обычного
    /// пользователя, нужен [`ServerTrust::AnyUser`]; иначе —
    /// [`ShmError::Untrusted`] в [`ShmProducer::last_error`]. Доступ к лобби
    /// задаёт вьюер ([`ShmServer::start_with`](crate::ShmServer::start_with)).
    ///
    /// Пока вьюера нет, ждущий продюсер держит одно именованное событие,
    /// `<лобби>.up`: им новый вьюер будит ждущих. Кто может его открыть, решает
    /// тоже это поле — те, кому продюсер верит.
    pub trust: ServerTrust,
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
            trust: ServerTrust::default(),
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
    /// Блоков потеряно: вытеснены из переполненной очереди отправки, из
    /// истории до отправки позднему вьюеру, или не влезли в сообщение.
    pub dropped_blocks: u64,
    /// Байт в истории.
    pub history_bytes: usize,
    /// Ожиданий места в очереди xshm (вьюер не успевал читать).
    pub backpressure_waits: u64,
    /// Команд вьюера применено.
    pub controls: u64,
    /// Команд вьюера отвергнуто (неизвестный колсайт, битый payload).
    pub rejected_controls: u64,
    /// Неудачных попыток (поиск вьюера, подключение, канал, ошибка передачи) —
    /// после каждой отступ; последняя ошибка — [`ShmProducer::last_error`].
    /// Сессия с отказавшим каналом — одна неудача. Ожидание места у полного
    /// вьюера — не неудача.
    pub failures: u64,
    /// Отказов вьюера — после каждого сон до конца этого запуска вьюера.
    pub rejections: u64,
    /// Причина последнего отказа. `None` — отказов не было либо последний раз
    /// вьюер не принял саму регистрацию и причины не назвал.
    pub last_rejection: Option<ByeReason>,
    /// Поток передачи остановлен ошибкой ожидания ОС (см.
    /// [`ShmProducer::last_error`]); передачи больше не будет.
    pub halted: bool,
}

/// Таблицы определений последнего слива.
#[derive(Clone)]
struct Tables {
    locations: Arc<[Location]>,
    threads: Arc<[ThreadDef]>,
    plots: Arc<[(LocationId, PlotDef)]>,
}

/// Wire-блок в истории / очереди отправки.
#[derive(Clone)]
struct Block {
    /// Сквозной номер (порядок; граница истории при подключении).
    id: u64,
    /// Блок системного потока (определения).
    system: bool,
    /// Последний блок слива профайлера: сообщение `DATA` с ним
    /// закрывается и несёт [`proto::FLAG_FLUSH_END`].
    flush_end: bool,
    bytes: Arc<[u8]>,
}

#[derive(Default)]
struct Queue {
    history: VecDeque<Block>,
    history_bytes: usize,
    next_id: u64,
    pending: VecDeque<Block>,
    pending_bytes: usize,
    /// Из очереди выброшен системный блок — перед следующими данными снова
    /// отправить все определения.
    resend_defs: bool,
    tables: Option<Tables>,
    /// Идёт передача вьюеру: новые блоки — и в очередь отправки.
    streaming: bool,
    /// Канал разорван (или вьюер прислал `BYE`).
    disconnected: bool,
    /// `BYE` вьюера в этом подключении.
    bye: Option<Bye>,
    /// Счётчик событий «вьюер освободил место» (ожидание `QueueFull`).
    space_epoch: u64,
    /// Остановка (пишется под этим мьютексом — без потерянных пробуждений).
    stop: bool,
}

impl Queue {
    /// Уложить очередь отправки в `limit` байт: сначала выбрасываются
    /// старейшие блоки потоков (вьюер увидит разрыв `seq`), системные — только
    /// если одних их больше лимита (тогда определения уйдут заново).
    /// Возвращает число выброшенных блоков.
    fn trim_pending(&mut self, limit: usize) -> u64 {
        if self.pending_bytes <= limit {
            return 0;
        }
        let mut excess = self.pending_bytes - limit;
        let (mut dropped, mut freed) = (0u64, 0usize);
        self.pending.retain(|b| {
            if excess == 0 || b.system {
                return true;
            }
            excess = excess.saturating_sub(b.bytes.len());
            freed += b.bytes.len();
            dropped += 1;
            false
        });
        self.pending_bytes -= freed;
        while self.pending_bytes > limit {
            let Some(old) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes -= old.bytes.len();
            dropped += 1;
            self.resend_defs |= old.system;
        }
        dropped
    }
}

struct State {
    config: ShmConfig,
    queue: Mutex<Queue>,
    cv: Condvar,
    /// Безымянный сигнал остановки: прерывает ожидания xshm и отступ.
    stop: CancellationToken,
    stats: Mutex<ShmStats>,
    last_error: Mutex<Option<Arc<ShmError>>>,
    /// Номер следующего сообщения в подключении. Только поток `run`
    /// формирует сообщения: `stream` / `send`, затем `send_bye`.
    seq: AtomicU32,
    /// Вызывается один раз между «вьюер найден» и подключением: иначе смену
    /// вьюера в этот миг не воспроизвести.
    #[cfg(test)]
    before_connect: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Сколько раз [`wait_viewer`] обращалась к наблюдателю.
    #[cfg(test)]
    looks: AtomicU32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn new(config: ShmConfig) -> Result<Self, ShmError> {
        Ok(Self {
            config,
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            stop: CancellationToken::new()?,
            stats: Mutex::new(ShmStats::default()),
            last_error: Mutex::new(None),
            seq: AtomicU32::new(0),
            #[cfg(test)]
            before_connect: Mutex::new(None),
            #[cfg(test)]
            looks: AtomicU32::new(0),
        })
    }

    /// Остановить поток передачи. Флаг — под мьютексом очереди: поток
    /// проверяет его и засыпает под тем же мьютексом, пробуждение не теряется.
    fn request_stop(&self) {
        lock(&self.queue).stop = true;
        self.cv.notify_all();
        let _ = self.stop.cancel();
    }

    fn wait<'a>(&self, q: MutexGuard<'a, Queue>) -> MutexGuard<'a, Queue> {
        self.cv.wait(q).unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        lock(&self.queue).stop
    }

    /// Неудачная попытка: счётчик и последняя ошибка.
    fn record_failure(&self, err: ShmError) {
        lock(&self.stats).failures += 1;
        *lock(&self.last_error) = Some(Arc::new(err));
    }

    /// Отказ вьюера и его причина, если он её назвал.
    fn record_rejection(&self, reason: Option<ByeReason>) {
        let mut st = lock(&self.stats);
        st.rejections += 1;
        st.last_rejection = reason;
    }

    /// Ожидание ОС невозможно — поток передачи останавливается (без
    /// холостого цикла); видно в статистике.
    fn halt(&self, err: ShmError) {
        lock(&self.stats).halted = true;
        *lock(&self.last_error) = Some(Arc::new(err));
    }
}

/// Синк: блоки — в историю и (при передаче) в очередь отправки.
struct ShmSink(Arc<State>);

impl Sink for ShmSink {
    fn on_snapshot(&mut self, snap: &Snapshot) {
        let s = &self.0;
        let keep_history = s.config.history_bytes > 0 && !s.config.on_demand;
        let mut q = lock(&s.queue);
        q.tables = Some(Tables {
            locations: Arc::clone(&snap.locations),
            threads: Arc::clone(&snap.threads),
            plots: Arc::clone(&snap.plots),
        });
        let last = snap.blocks.len().saturating_sub(1);
        for (i, b) in snap.blocks.iter().enumerate() {
            let block = Block {
                id: q.next_id,
                system: b.stream_id == 0,
                flush_end: i == last,
                bytes: Arc::from(&b.bytes[..]),
            };
            q.next_id += 1;
            if keep_history {
                q.history_bytes += block.bytes.len();
                q.history.push_back(block.clone());
                while q.history_bytes > s.config.history_bytes {
                    match q.history.pop_front() {
                        Some(old) => q.history_bytes -= old.bytes.len(),
                        None => break,
                    }
                }
            }
            if q.streaming {
                q.pending_bytes += block.bytes.len();
                q.pending.push_back(block);
            }
        }
        let dropped = if q.streaming {
            q.trim_pending(s.config.backlog_bytes)
        } else {
            0
        };
        let history = q.history_bytes;
        let wake = q.streaming && (!q.pending.is_empty() || q.resend_defs);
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

/// Обработчик канала: подключение, разрыв, место, команды вьюера.
struct Handler {
    state: Arc<State>,
    profiler: Profiler,
}

impl Handler {
    fn update(&self, f: impl FnOnce(&mut Queue)) {
        f(&mut lock(&self.state.queue));
        self.state.cv.notify_all();
    }

    /// Команда вьюера: id колсайта — только из таблицы последнего слива
    /// (иначе чужой или испорченный id раздувал бы таблицы состояний
    /// профайлера).
    /// Id колсайта — в таблице последнего слива (`1..=N`).
    fn known_callsite(&self, id: LocationId) -> bool {
        let known = lock(&self.state.queue)
            .tables
            .as_ref()
            .map_or(0, |t| t.locations.len());
        let raw = id.raw() as usize;
        raw != 0 && raw <= known
    }

    fn apply(&self, c: Control) -> bool {
        match c {
            Control::CallsiteState(id, state) => {
                if !self.known_callsite(id) {
                    return false;
                }
                prof_core::set_callsite_state(id, state);
            }
            Control::CallsiteStack(id, stack) => {
                if !self.known_callsite(id) {
                    return false;
                }
                // Без фичи `callstack` у prof-core или на цели без стеков
                // `set_callsite_stack` ничего не запоминает — команда
                // принята и ничего не меняет (PROTOCOL §3.4).
                prof_core::set_callsite_stack(id, stack);
            }
            Control::MinZoneNs(ns) => self.profiler.set_min_zone_ns(ns),
            Control::Enabled(on) => self.profiler.set_enabled(on),
        }
        true
    }
}

impl Handler {
    fn on_event(&self, event: ClientEvent<'_>) {
        match event {
            ClientEvent::Message { data } => self.on_message(data),
            ClientEvent::QueueAvailable | ClientEvent::Writable { .. } => self.on_space_available(),
            // Причину отказа вернёт `ClientWorker::stop`, там он и попадёт в
            // счёт: см. `settle`.
            ClientEvent::Disconnected { .. } | ClientEvent::Failed { .. } => self.on_disconnect(),
            _ => {}
        }
    }

    fn on_disconnect(&self) {
        self.update(|q| q.disconnected = true);
    }

    fn on_space_available(&self) {
        self.update(|q| q.space_epoch = q.space_epoch.wrapping_add(1));
    }

    fn on_message(&self, data: &[u8]) {
        // Поток xshm: команды вьюера — не работа программы.
        let _quiet = prof_core::mem::quiet();
        let Some((h, payload)) = Header::parse(data) else {
            return;
        };
        match h.ty {
            proto::CONTROL => {
                let applied = Control::decode(payload).is_some_and(|c| self.apply(c));
                let mut st = lock(&self.state.stats);
                if applied {
                    st.controls += 1;
                } else {
                    st.rejected_controls += 1;
                }
            }
            proto::BYE => {
                let bye = Bye::decode(payload);
                self.update(|q| {
                    q.bye = Some(bye);
                    q.disconnected = true;
                });
            }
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

/// Запустить коллектор, если его нет. Звать после синка: слив без синков
/// выбросил бы записанное до [`ShmProducer::start`].
fn ensure_collector(profiler: &Profiler) {
    if !profiler.collector_running() {
        #[cfg(test)]
        tests::SINKS_AT_COLLECTOR.set(Some(profiler.sink_count()));
        let _ = profiler.start_collector(Duration::from_millis(1));
    }
}

impl ShmProducer {
    /// Запустить продюсер. Если у профайлера нет фонового коллектора, он
    /// запускается (1 мс): слив будит передачу.
    ///
    /// # Errors
    ///
    /// Имя лобби недопустимо, наблюдатель за вьюером или сигнал остановки не
    /// создались, поток не создан.
    pub fn start(profiler: &Profiler, config: ShmConfig) -> Result<Self, ShmError> {
        let state = Arc::new(State::new(config)?);
        let watch = open_watch(&state.config)?;
        let sink = Arc::new(Mutex::new(None));
        if !state.config.on_demand {
            *lock(&sink) = Some(profiler.add_sink(Box::new(ShmSink(Arc::clone(&state)))));
        }
        let spawned = {
            let (state, profiler, sink) = (Arc::clone(&state), profiler.clone(), Arc::clone(&sink));
            // Поток транспорта — внутренний для учёта памяти: создан «тихо»,
            // «тихий» с первой строки (`prof_core::mem::spawn_internal`).
            prof_core::mem::spawn_internal(
                std::thread::Builder::new().name("prof-shm".into()),
                move || run(&state, &profiler, &sink, watch),
            )
        };
        let thread = match spawned {
            Ok(t) => t,
            Err(e) => {
                // Синк без потока передачи копил бы историю впустую.
                if let Some(id) = lock(&sink).take() {
                    profiler.remove_sink(id);
                }
                return Err(ShmError::Os(e));
            }
        };
        ensure_collector(profiler);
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

    /// Последняя ошибка передачи (подключение, канал, ожидание ОС).
    #[must_use]
    pub fn last_error(&self) -> Option<Arc<ShmError>> {
        lock(&self.state.last_error).clone()
    }

    /// Вьюер подключён.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.stats().connected
    }

    /// Остановить (то же делает `Drop`): штатный `BYE` вьюеру, поток
    /// дожидается. Отправка истории прерывается сразу.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.state.request_stop();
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

/// Экспоненциальный отступ с разбросом ±25 % (продюсеры, разбуженные
/// одним событием, не бьются в лобби строем). Растёт от неудач с одним
/// запуском вьюера: следующий запуск за них не отвечает.
struct Backoff {
    next: Duration,
    /// Последний увиденный запуск вьюера.
    server: Option<ServerInstance>,
}

impl Backoff {
    const fn new() -> Self {
        Self {
            next: BACKOFF_MIN,
            server: None,
        }
    }

    const fn reset(&mut self) {
        self.next = BACKOFF_MIN;
    }

    /// Найден вьюер; другой запуск — отсчёт заново.
    fn meet(&mut self, server: ServerInstance) {
        if self.server.replace(server) != Some(server) {
            self.reset();
        }
    }

    /// Выждать очередной отступ (прерывается остановкой). `false` — стоп.
    ///
    /// Конец запуска `server` кончает отступ раньше, но не раньше
    /// [`BACKOFF_MIN`] с разбросом: иначе вьюер, который падает сразу после
    /// старта и запускается снова, крутил бы цикл без пауз.
    fn wait(
        &mut self,
        state: &State,
        watch: &mut ServerWatch,
        server: Option<ServerInstance>,
    ) -> bool {
        let base = self.next;
        self.next = (self.next * 2).min(BACKOFF_MAX);
        let spread = base.as_millis().max(4) as u64 / 2;
        let jitter = random_u64() % spread;
        let delay = base - Duration::from_millis(spread / 2) + Duration::from_millis(jitter);
        let Some(server) = server else {
            return pause(state, delay);
        };
        let least = delay.min(BACKOFF_MIN);
        if !pause(state, least) {
            return false;
        }
        let rest = delay - least;
        if rest.is_zero() {
            return true;
        }
        match watch.wait_gone(server, Wait::For(rest), Some(&state.stop)) {
            Ok(()) | Err(ShmError::Timeout) => !state.stopped(),
            Err(ShmError::Cancelled) => false,
            // О конце запуска не узнать: отступ выдерживается целиком.
            Err(_) => pause(state, rest),
        }
    }
}

/// Сон, прерываемый остановкой. `false` — стоп.
fn pause(state: &State, delay: Duration) -> bool {
    match wait_any(&[&state.stop], Wait::For(delay)) {
        Ok(_) => false,
        Err(ShmError::Timeout) => !state.stopped(),
        Err(err) => {
            state.halt(err);
            false
        }
    }
}

/// Случайное число из ОС-энтропии (`RandomState`), без зависимостей.
fn random_u64() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.finish()
}

/// Чем закончилась попытка подключения.
enum Outcome {
    /// Остановка продюсера.
    Stopped,
    /// Канал закрыт без отказа (вьюер ушёл, умер, разрыв).
    Ended {
        /// Сессия была устойчивой: история отправлена, прошло не меньше
        /// [`STABLE_SESSION`].
        stable: bool,
    },
    /// Ошибка — отступ.
    Failed {
        error: ShmError,
        /// То же, что в `Ended`: отказ не отменяет сброса отступа.
        stable: bool,
    },
    /// Вьюер не принял регистрацию: подключения не было.
    NotAdmitted,
    /// Вьюер принял подключение и отказал через `BYE`.
    Refused {
        reason: ByeReason,
        /// Запуск вьюера, принявший это подключение.
        server: ServerInstance,
    },
}

impl Outcome {
    /// Отступ после этой сессии, если до неё он был `next`: устойчивая
    /// начинает отсчёт заново, чем бы она ни кончилась.
    const fn next_backoff(&self, next: Duration) -> Duration {
        match self {
            Self::Ended { stable: true } | Self::Failed { stable: true, .. } => BACKOFF_MIN,
            _ => next,
        }
    }
}

/// Наблюдатель за вьюером лобби.
fn open_watch(config: &ShmConfig) -> Result<ServerWatch, ShmError> {
    let options = WatchOptions {
        trust: config.trust,
        ..WatchOptions::default()
    };
    ServerWatch::open(&config.lobby, options)
}

/// Ждать вьюера, но не дольше `wait`.
fn wait_viewer(
    state: &State,
    watch: &mut ServerWatch,
    wait: Wait,
) -> Result<xshm::ServerInfo, ShmError> {
    #[cfg(test)]
    state.looks.fetch_add(1, Ordering::Relaxed);
    watch.wait_present(wait, Some(&state.stop))
}

/// Цикл потока `prof-shm`. Каждый его проход кончается отступом, хотя бы
/// наименьшим.
fn run(
    state: &Arc<State>,
    profiler: &Profiler,
    sink: &Mutex<Option<SinkId>>,
    mut watch: ServerWatch,
) {
    // Поток транспорта — внутренний: его выделения (сообщения, история)
    // не память программы, их учёт порождал бы новые события на каждой
    // отправке (`prof_core::mem`). Рабочие потоки xshm, которые создаст
    // клиент этого потока (канал), — тоже: хук старта xshm наследуется.
    prof_core::mem::quiet_thread();
    xshm::set_thread_start_hook(Some(prof_core::mem::quiet_thread));
    let mut backoff = Backoff::new();
    loop {
        // Вьюер, с которым связан отступ этого прохода.
        let mut seen = None;
        let refused_by = match wait_viewer(state, &mut watch, Wait::Infinite) {
            Ok(viewer) => {
                backoff.meet(viewer.instance);
                seen = Some(viewer.instance);
                #[cfg(test)]
                if let Some(hook) = lock(&state.before_connect).take() {
                    hook();
                }
                let outcome = session(state, profiler, sink);
                backoff.next = outcome.next_backoff(backoff.next);
                match outcome {
                    Outcome::Stopped => return,
                    Outcome::Ended { .. } => None,
                    Outcome::Failed { error, .. } => {
                        state.record_failure(error);
                        None
                    }
                    // Кто отказал, неизвестно: подключения не было. Если вьюер
                    // успел смениться, ожидание кончится сразу и к отказавшему
                    // будет ещё одна попытка, не больше.
                    Outcome::NotAdmitted => {
                        state.record_rejection(None);
                        Some(viewer.instance)
                    }
                    // Именно принявший запуск: `viewer` мог смениться до
                    // подключения.
                    Outcome::Refused { reason, server } => {
                        state.record_rejection(Some(reason));
                        Some(server)
                    }
                }
            }
            Err(ShmError::Cancelled) => return,
            // Вьюер есть, но не наш: другая версия, нет прав, чужой.
            Err(err) => {
                state.record_failure(err);
                None
            }
        };
        if let Some(instance) = refused_by {
            seen = None;
            // К отказавшему вьюеру не возвращаться: ждать его конца.
            match watch.wait_gone(instance, Wait::Infinite, Some(&state.stop)) {
                Ok(()) => backoff.reset(),
                Err(ShmError::Cancelled) => return,
                Err(err) => state.record_failure(err),
            }
        }
        if !backoff.wait(state, &mut watch, seen) {
            return;
        }
    }
}

/// Имя приложения в лобби.
fn app_name(state: &State, profiler: &Profiler) -> String {
    state.config.name.clone().unwrap_or_else(|| {
        let info = profiler.stream_info_arc();
        let exe = std::path::Path::new(info.exe_path.as_ref())
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        match (info.app_name.is_empty(), exe.is_empty()) {
            (false, false) => format!("{} ({exe})", info.app_name),
            (false, true) => info.app_name.to_string(),
            (true, _) => exe,
        }
    })
}

/// Одно подключение.
fn session(state: &Arc<State>, profiler: &Profiler, sink: &Mutex<Option<SinkId>>) -> Outcome {
    {
        let mut q = lock(&state.queue);
        q.disconnected = false;
        q.bye = None;
    }
    let handler = Handler {
        state: Arc::clone(state),
        profiler: profiler.clone(),
    };
    // Срок бесконечный, место ждать: при полном вьюере поток спит, а не
    // повторяет попытки. Остальные ошибки приходят сразу.
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        trust: state.config.trust,
        ..DispatchClientOptions::default()
    };
    let (connection, info) = match Client::connect_dispatch(
        &state.config.lobby,
        proto::PROTO_REV,
        &app_name(state, profiler),
        options,
        ConnectBudget::Infinite,
        Some(&state.stop),
    ) {
        Ok(result) => result,
        Err(_) if state.stopped() => return Outcome::Stopped,
        Err(ShmError::Rejected) => return Outcome::NotAdmitted,
        Err(error) => {
            return Outcome::Failed {
                error,
                stable: false,
            };
        }
    };
    let mut worker = match ClientWorker::spawn(
        connection,
        QueueLimits {
            commands: MAX_SEND_QUEUE,
            bytes: MAX_SEND_QUEUE * proto::MAX_MESSAGE_SIZE,
        },
        move |_, event| handler.on_event(event),
    ) {
        Ok(worker) => worker,
        Err(refused) => {
            return Outcome::Failed {
                error: refused.into(),
                stable: false,
            };
        }
    };
    let client = worker.sender();
    state.seq.store(0, Ordering::Relaxed);
    let start = begin_streaming(state);
    if state.config.on_demand {
        // Передача уже включена: преамбула позднего синка (все определения)
        // ляжет в очередь отправки, а не пропадёт.
        *lock(sink) = Some(profiler.add_sink(Box::new(ShmSink(Arc::clone(state)))));
        profiler.drain_now();
    }
    {
        let mut st = lock(&state.stats);
        st.connects += 1;
        st.connected = true;
    }
    let began = Instant::now();
    let mut streamed = false;
    let end = stream(state, profiler, &client, start, &mut streamed);
    let stable = streamed && began.elapsed() >= STABLE_SESSION;
    {
        let mut q = lock(&state.queue);
        q.streaming = false;
        q.pending.clear();
        q.pending_bytes = 0;
        q.resend_defs = false;
    }
    if state.config.on_demand
        && let Some(id) = lock(sink).take()
    {
        profiler.remove_sink(id);
    }
    lock(&state.stats).connected = false;
    let outcome = match end {
        Ok(()) | Err(Interrupt::Stopped) => {
            send_bye(state, &client);
            Outcome::Stopped
        }
        Err(Interrupt::Disconnected) => match lock(&state.queue).bye.take() {
            Some(bye) if bye.reason.is_rejection() => Outcome::Refused {
                reason: bye.reason,
                server: info.server,
            },
            _ => Outcome::Ended { stable },
        },
        Err(Interrupt::Failed(error)) => Outcome::Failed { error, stable },
    };
    settle(state, worker.stop().err(), outcome)
}

/// Итог сессии с учётом отказа канала. Отказ — причина и её разрыва, и ошибок
/// отправки, поэтому неудача одна, и считает её `run`.
fn settle(state: &State, failure: Option<ShmError>, outcome: Outcome) -> Outcome {
    match (failure, outcome) {
        (None, outcome) => outcome,
        (Some(error), Outcome::Ended { stable } | Outcome::Failed { stable, .. }) => {
            Outcome::Failed { error, stable }
        }
        // Остановка и отказ вьюера остаются собой.
        (Some(error), outcome) => {
            state.record_failure(error);
            outcome
        }
    }
}

/// Начало передачи: что из истории и какие определения отправить.
struct StreamStart {
    /// Блоки истории `[history_from, history_to)`; новые — в очереди.
    history_from: u64,
    history_to: u64,
    tables: Option<Tables>,
}

/// Включить передачу (новые блоки — в очередь) и зафиксировать границу
/// истории — атомарно, под одним захватом.
fn begin_streaming(state: &State) -> StreamStart {
    let mut q = lock(&state.queue);
    q.streaming = true;
    q.pending.clear();
    q.pending_bytes = 0;
    q.resend_defs = false;
    StreamStart {
        history_from: q.history.front().map_or(q.next_id, |b| b.id),
        history_to: q.next_id,
        tables: q.tables.clone(),
    }
}

/// Почему передача прервана.
enum Interrupt {
    /// Остановка продюсера.
    Stopped,
    /// Канал разорван (или `BYE` вьюера).
    Disconnected,
    /// Ошибка отправки.
    Failed(ShmError),
}

/// Остановка или разрыв (под захваченной очередью).
const fn interrupted(q: &Queue) -> Option<Interrupt> {
    if q.stop {
        Some(Interrupt::Stopped)
    } else if q.disconnected {
        Some(Interrupt::Disconnected)
    } else {
        None
    }
}

/// Передача: заголовок, определения, история, живые блоки. Возвращает
/// только при прерывании.
fn stream(
    state: &State,
    profiler: &Profiler,
    client: &ClientSender,
    start: StreamStart,
    streamed: &mut bool,
) -> Result<(), Interrupt> {
    // Заголовок — из профайлера (таблиц может ещё не быть, а заголовок по
    // умолчанию сделал бы непонятными часы).
    let mut payload = Vec::new();
    profiler.stream_info_arc().encode(&mut payload);
    send(state, client, proto::HELLO, 0, &payload)?;
    if let Some(t) = &start.tables {
        send_defs(state, client, t, profiler.memory_mark())?;
    }

    // История — порциями: память не удваивается, остановка не ждёт всей
    // истории.
    let mut cursor = start.history_from;
    loop {
        let chunk = {
            let q = lock(&state.queue);
            if let Some(i) = interrupted(&q) {
                return Err(i);
            }
            let at = q.history.partition_point(|b| b.id < cursor);
            let mut chunk = Vec::new();
            let mut bytes = 0usize;
            let mut skipped = 0u64;
            for b in q.history.range(at..) {
                if b.id >= start.history_to || (bytes >= CHUNK_BYTES && !chunk.is_empty()) {
                    break;
                }
                if chunk.is_empty() {
                    // Вытеснены из истории, пока шла передача.
                    skipped = b.id - cursor;
                }
                bytes += b.bytes.len();
                chunk.push(b.clone());
            }
            if chunk.is_empty() && cursor < start.history_to {
                skipped = start.history_to - cursor;
            }
            if skipped > 0 {
                lock(&state.stats).dropped_blocks += skipped;
            }
            chunk
        };
        let Some(last) = chunk.last() else {
            break;
        };
        cursor = last.id + 1;
        send_blocks(state, client, proto::FLAG_BACKLOG, &chunk)?;
    }
    send(state, client, proto::BACKLOG_END, 0, &[])?;
    *streamed = true;

    loop {
        let (chunk, defs) = {
            let mut q = lock(&state.queue);
            loop {
                if let Some(i) = interrupted(&q) {
                    return Err(i);
                }
                if q.resend_defs || !q.pending.is_empty() {
                    break;
                }
                q = state.wait(q);
            }
            let defs = if std::mem::take(&mut q.resend_defs) {
                q.tables.clone()
            } else {
                None
            };
            let mut chunk = Vec::new();
            let mut bytes = 0usize;
            while let Some(b) = q.pending.front() {
                if bytes >= CHUNK_BYTES && !chunk.is_empty() {
                    break;
                }
                bytes += b.bytes.len();
                if let Some(b) = q.pending.pop_front() {
                    chunk.push(b);
                }
            }
            q.pending_bytes -= bytes;
            (chunk, defs)
        };
        if let Some(t) = &defs {
            send_defs(state, client, t, profiler.memory_mark())?;
        }
        send_blocks(state, client, 0, &chunk)?;
    }
}

/// Предел одной строки определения на проводе: запись определения — не
/// больше ~4 × `MAX_DEF_STR` + заголовок, то есть всегда меньше блока.
const MAX_DEF_STR: usize = 8 * 1024;

/// Строка не длиннее `MAX_DEF_STR` байт (по границе символа, с «…»).
fn clip(s: &str) -> std::borrow::Cow<'_, str> {
    if s.len() <= MAX_DEF_STR {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut end = MAX_DEF_STR - '…'.len_utf8();
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    std::borrow::Cow::Owned(format!("{}…", &s[..end]))
}

/// Колсайт с обрезанными строками (если что-то длиннее `MAX_DEF_STR`).
fn clipped(loc: &Location) -> std::borrow::Cow<'_, Location> {
    let long = [&loc.name, &loc.function, &loc.file, &loc.category]
        .iter()
        .any(|s| s.len() > MAX_DEF_STR);
    if !long {
        return std::borrow::Cow::Borrowed(loc);
    }
    let mut l = loc.clone();
    l.name = clip(&loc.name).into_owned().into();
    l.function = clip(&loc.function).into_owned().into();
    l.file = clip(&loc.file).into_owned().into();
    l.category = clip(&loc.category).into_owned().into();
    std::borrow::Cow::Owned(l)
}

/// Определения из таблиц — блоками системного потока ≤ 60 КиБ (как
/// преамбула профайлера): сколько бы ни было колсайтов, каждое сообщение
/// укладывается в лимит xshm. Место под запись считается по её длине
/// (строки + 64 байта полей), сверхдлинные строки обрезаются
/// (`MAX_DEF_STR`), стек — до `MAX_CALLSTACK_FRAMES` кадров — определение
/// не теряется. Последней записью — отметка перезапуска учёта памяти
/// `mark` (`MemSampleMark`: тик, шаг семплинга), если учёт что-то писал.
fn defs_blocks(t: &Tables, mark: Option<(u64, u64)>) -> Vec<Vec<u8>> {
    defs_blocks_from(t, mark, &prof_core::mem::def_sources())
}

/// [`defs_blocks`] с явным списком источников определений расширений.
fn defs_blocks_from(
    t: &Tables,
    mark: Option<(u64, u64)>,
    sources: &[&'static dyn prof_core::mem::DefSource],
) -> Vec<Vec<u8>> {
    struct Roll {
        w: BlockWriter,
        out: Vec<Vec<u8>>,
        open: bool,
        seq: u64,
    }
    impl Roll {
        fn before_record(&mut self, need: usize) {
            if self.open && self.w.len() + need <= MAX_BLOCK_BYTES {
                return;
            }
            self.finish();
            self.w.begin(Vec::new(), 0, self.seq, 0);
            self.seq += 1;
            self.open = true;
        }
        fn finish(&mut self) {
            if std::mem::take(&mut self.open) {
                self.out.push(self.w.finish());
            }
        }
    }
    let mut r = Roll {
        w: BlockWriter::new(),
        out: Vec::new(),
        open: false,
        seq: 0,
    };
    // Поля записи помимо строк (id, строка, цвет, роль, длины, заголовок).
    const FIXED: usize = 64;
    // Хвост идентичности сборки `DefModule` (тег, длина, данные).
    const MODULE_TAIL: usize = 2 + MAX_BUILD_ID_BYTES;
    for (i, loc) in t.locations.iter().enumerate() {
        let loc = clipped(loc);
        r.before_record(
            FIXED + loc.name.len() + loc.function.len() + loc.file.len() + loc.category.len(),
        );
        let id = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
        r.w.def_callsite(id, &loc);
    }
    for th in t.threads.iter() {
        let name = clip(&th.name);
        r.before_record(FIXED + name.len());
        r.w.def_thread(th.stream_id, th.os_tid, &name);
    }
    for (id, def) in t.plots.iter() {
        r.before_record(4096);
        r.w.def_plot(*id, def);
    }
    // Определения расширений (стеки и модули `prof-alloc`): их нет в
    // таблицах слива — источник отдаёт все с начала. Без них вьюер,
    // подключившийся после среза истории, видел бы id стеков без адресов.
    for source in sources {
        source.definitions(0, &mut |d| match d {
            // Id 0 — «нет модуля / стека»: не определяется.
            Definition::Module { id: 0, .. } | Definition::Callstack { id: 0, .. } => {}
            Definition::Module {
                id,
                base,
                size,
                path,
                identity,
            } => {
                let path = clip(path);
                // Хвост идентичности — не больше `2 + MAX_BUILD_ID_BYTES`.
                r.before_record(FIXED + MODULE_TAIL + path.len());
                r.w.def_module_with(id, base, size, &path, identity);
            }
            Definition::Callstack { id, frames } => {
                let frames = &frames[..frames.len().min(MAX_CALLSTACK_FRAMES)];
                r.before_record(FIXED + frames.len() * 10);
                r.w.def_callstack(id, frames);
            }
        });
    }
    if let Some((tick, sample_bytes)) = mark {
        r.before_record(FIXED);
        r.w.mem_sample_mark(tick, sample_bytes);
    }
    r.finish();
    r.out
}

/// Отправить определения (`DEFS` на блок).
fn send_defs(
    state: &State,
    client: &ClientSender,
    t: &Tables,
    mark: Option<(u64, u64)>,
) -> Result<(), Interrupt> {
    for block in defs_blocks(t, mark) {
        // Строки обрезаны (`MAX_DEF_STR`), место считано по длине записи.
        debug_assert!(block.len() <= proto::MAX_PAYLOAD, "{}", block.len());
        send(state, client, proto::DEFS, 0, &block)?;
    }
    Ok(())
}

/// Упаковать блоки в сообщения `DATA` (сколько влезет в одно) и
/// отправить. Сообщение с последним блоком слива профайлера закрывается и
/// несёт [`proto::FLAG_FLUSH_END`] (граница целых сливов для приёма
/// вьюера): блоки двух сливов в одно сообщение не попадают.
fn send_blocks(
    state: &State,
    client: &ClientSender,
    flags: u8,
    blocks: &[Block],
) -> Result<(), Interrupt> {
    let mut payload = Vec::with_capacity(proto::MAX_PAYLOAD);
    let mut result = Ok(());
    let dropped = pack_blocks(flags, blocks, &mut payload, |flags, p| {
        if result.is_ok() {
            result = send(state, client, proto::DATA, flags, p);
        }
    });
    if dropped > 0 {
        // Блок потока ≤ 60 КиБ — сюда не попасть; не молча.
        lock(&state.stats).dropped_blocks += dropped;
    }
    result
}

/// Нарезка блоков на payload-ы `DATA` (`emit(флаги, payload)` на
/// сообщение): сколько влезет в одно, конец слива закрывает сообщение
/// флагом [`proto::FLAG_FLUSH_END`]. Возвращает число блоков, не
/// поместившихся и в пустое сообщение (выброшены).
fn pack_blocks(
    flags: u8,
    blocks: &[Block],
    payload: &mut Vec<u8>,
    mut emit: impl FnMut(u8, &[u8]),
) -> u64 {
    let max = proto::MAX_PAYLOAD;
    let mut dropped = 0u64;
    payload.clear();
    for b in blocks {
        let fits = proto::framed_len(b.bytes.len()) <= max;
        if fits {
            if payload.len() + proto::framed_len(b.bytes.len()) > max {
                emit(flags, payload);
                payload.clear();
            }
            proto::push_block(payload, &b.bytes);
        } else {
            dropped += 1;
        }
        if b.flush_end && !payload.is_empty() {
            emit(flags | proto::FLAG_FLUSH_END, payload);
            payload.clear();
        }
    }
    if !payload.is_empty() {
        emit(flags, payload);
        payload.clear();
    }
    dropped
}

/// Payload-ы `DATA` сливов профайлера `flushes` — так, как их шлёт
/// продюсер (блоки слива по порядку, последний закрывает сообщение
/// флагом [`proto::FLAG_FLUSH_END`]): для тестов приёма вьюера.
#[cfg(test)]
pub(crate) fn data_payloads(flushes: &[Snapshot]) -> Vec<(u8, Vec<u8>)> {
    let mut blocks = Vec::new();
    for snap in flushes {
        let last = snap.blocks.len().saturating_sub(1);
        for (i, b) in snap.blocks.iter().enumerate() {
            blocks.push(Block {
                id: blocks.len() as u64,
                system: b.stream_id == 0,
                flush_end: i == last,
                bytes: Arc::from(&b.bytes[..]),
            });
        }
    }
    let mut out = Vec::new();
    let mut payload = Vec::new();
    let dropped = pack_blocks(0, &blocks, &mut payload, |flags, p| {
        out.push((flags, p.to_vec()));
    });
    assert_eq!(dropped, 0);
    out
}

/// Подготовить сообщение, не расходуя номер до принятия в очередь xshm.
/// Прерывание до submit (в том числе после Full) не означает потерю в канале.
fn message(state: &State, ty: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(proto::HEADER + payload.len());
    Header {
        ty,
        flags,
        seq: state.seq.load(Ordering::Relaxed),
    }
    .write(&mut msg);
    msg.extend_from_slice(payload);
    msg
}

/// Отправить без потерь: очередь xshm полна — спать до события «вьюер
/// освободил место» (или остановки / разрыва), без опроса.
fn send(
    state: &State,
    client: &ClientSender,
    ty: u8,
    flags: u8,
    payload: &[u8],
) -> Result<(), Interrupt> {
    let mut msg = message(state, ty, flags, payload);
    let message_len = msg.len();
    loop {
        // Номер события места — ДО попытки: событие между отказом и
        // засыпанием не теряется.
        let seen = {
            let q = lock(&state.queue);
            if let Some(i) = interrupted(&q) {
                return Err(i);
            }
            q.space_epoch
        };
        match client.submit_lossless_owned(msg) {
            Ok(_completion) => {
                // submit принял буфер: команда уже принадлежит worker.
                // Только теперь номер занят, даже если stop пришёл параллельно.
                state.seq.fetch_add(1, Ordering::Relaxed);
                let mut st = lock(&state.stats);
                st.sent_messages += 1;
                st.sent_bytes += message_len as u64;
                return Ok(());
            }
            Err(xshm::OwnedSendError {
                error: ShmError::Full,
                data,
            }) => {
                // Возвращён тот же буфер: повторная попытка без сериализации
                // и копирования. space_epoch защищает от потерянного wake.
                msg = data;
                lock(&state.stats).backpressure_waits += 1;
                let mut q = lock(&state.queue);
                while q.space_epoch == seen && interrupted(&q).is_none() {
                    q = state.wait(q);
                }
            }
            // Сессия кончилась: worker закрывает очередь, лишь дочитав
            // сообщения вьюера, поэтому его `BYE`, если был, уже принят.
            Err(xshm::OwnedSendError {
                error: ShmError::WorkerStopped | ShmError::SendClosed | ShmError::Disconnected(_),
                ..
            }) => return Err(Interrupt::Disconnected),
            Err(error) => return Err(Interrupt::Failed(error.error)),
        }
    }
}

/// Штатный `BYE` вьюеру при остановке — одна попытка без ожидания места
/// в кольце, с общим сроком очереди 100 мс (без `BYE` вьюер всё равно
/// увидит штатное отключение).
fn send_bye(state: &State, client: &ClientSender) {
    let mut payload = Vec::new();
    Bye {
        reason: ByeReason::Normal,
    }
    .encode(&mut payload);
    if let Ok(completion) = client.submit_try_send_owned(message(state, proto::BYE, 0, &payload)) {
        state.seq.fetch_add(1, Ordering::Relaxed);
        if completion
            .wait(Wait::For(Duration::from_millis(100)))
            .is_ok()
        {
            lock(&state.stats).sent_messages += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prof_core::format::BlockReader;

    thread_local! {
        /// Сколько синков было, когда этот поток запускал коллектор.
        pub(super) static SINKS_AT_COLLECTOR: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn the_collector_starts_after_the_sink() {
        let p = Profiler::builder().enabled(true).build();
        let config = ShmConfig {
            lobby: format!("prof.shm.collector.{}", std::process::id()),
            ..ShmConfig::default()
        };
        ShmProducer::start(&p, config).unwrap().stop();
        assert_eq!(SINKS_AT_COLLECTOR.get(), Some(1));
    }

    /// Без вьюера продюсер спит, а не опрашивает: одно обращение, сколько бы ни
    /// прошло времени.
    #[test]
    fn a_producer_without_a_viewer_does_not_poll() {
        let p = Profiler::builder().enabled(true).build();
        let config = ShmConfig {
            lobby: format!("prof.shm.looks.{}", std::process::id()),
            ..ShmConfig::default()
        };
        let producer = ShmProducer::start(&p, config).unwrap();
        let looks = || producer.state.looks.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(10);
        while looks() == 0 {
            assert!(Instant::now() < deadline, "поток не дошёл до ожидания");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(looks(), 1);
    }

    /// Stopping between two stream messages must not manufacture a transport gap:
    /// an interrupted DATA was never submitted, so BYE must reuse its sequence.
    #[test]
    fn interrupted_send_does_not_leave_a_sequence_gap_before_bye() {
        interrupted_send_before_bye(false);
    }

    #[test]
    fn backpressured_send_does_not_leave_a_sequence_gap_before_bye() {
        interrupted_send_before_bye(true);
    }

    fn interrupted_send_before_bye(backpressure: bool) {
        let lobby = format!(
            "prof.shm.interrupted-send.{}.{backpressure}",
            std::process::id()
        );
        let server = crate::ShmServer::start(&lobby).unwrap();
        let (connection, _) = Client::connect_dispatch(
            &lobby,
            proto::PROTO_REV,
            "interrupted-send",
            DispatchClientOptions::default(),
            ConnectBudget::Attempt,
            None,
        )
        .unwrap();
        let mut worker = ClientWorker::spawn(
            connection,
            QueueLimits {
                commands: 4,
                bytes: proto::HEADER + 128,
            },
            |_, _| {},
        )
        .unwrap();
        let client = worker.sender();
        let state = State::new(ShmConfig::default()).unwrap();
        assert!(send(&state, &client, proto::BACKLOG_END, 0, &[]).is_ok());
        if backpressure {
            std::thread::scope(|scope| {
                // This message cannot fit the local byte budget. Wait for the
                // actual Full result before cancelling, rather than racing a sleep.
                let pending = scope.spawn(|| send(&state, &client, proto::DATA, 0, &[0; 129]));
                let deadline = Instant::now() + Duration::from_secs(5);
                while lock(&state.stats).backpressure_waits == 0 {
                    assert!(Instant::now() < deadline, "send never reached backpressure");
                    std::thread::yield_now();
                }
                lock(&state.queue).stop = true;
                state.cv.notify_all();
                assert!(matches!(pending.join().unwrap(), Err(Interrupt::Stopped)));
            });
        } else {
            lock(&state.queue).stop = true;
            assert!(matches!(
                send(&state, &client, proto::DATA, 0, &[]),
                Err(Interrupt::Stopped)
            ));
        }
        send_bye(&state, &client);
        let deadline = Instant::now() + Duration::from_secs(5);
        let session = loop {
            if let Some(session) = server.sessions().first()
                && session.status() == crate::SessionStatus::Exited
            {
                break Arc::clone(session);
            }
            assert!(Instant::now() < deadline, "BYE was not received");
            std::thread::yield_now();
        };
        assert_eq!(session.stats().messages, 2);
        assert_eq!(session.stats().lost_messages, 0);
        worker.stop().unwrap();
    }

    /// Вьюер сменился между «найден» и подключением, и отказал новый. Ждать
    /// надо конца нового: прежний уже кончился, и ожидание его конца
    /// вернулось бы сразу, а отказавший получал бы подключение за подключением.
    #[test]
    fn a_refusal_is_waited_out_at_the_run_that_has_accepted() {
        use std::sync::mpsc;
        use xshm::{DispatchOptions, DispatchWorker, DispatchWorkerEvent};

        let limit = Duration::from_secs(10);
        let lobby = format!("prof.shm.changed-viewer.{}", std::process::id());
        let start = {
            let lobby = lobby.clone();
            move |accepted: Arc<AtomicU32>| {
                DispatchWorker::start(
                    &lobby,
                    DispatchOptions::default(),
                    QueueLimits::default(),
                    move |sender, event| {
                        if let DispatchWorkerEvent::Connected { peer, .. } = event {
                            accepted.fetch_add(1, Ordering::AcqRel);
                            let mut msg = Vec::new();
                            Header {
                                ty: proto::BYE,
                                flags: 0,
                                seq: 0,
                            }
                            .write(&mut msg);
                            Bye {
                                reason: ByeReason::Closed,
                            }
                            .encode(&mut msg);
                            let _ = sender.submit_try_send_owned(&peer, msg);
                            let _ = sender.submit_disconnect(&peer);
                        }
                    },
                )
                .unwrap()
            }
        };
        let (first_seen, second_seen) = (Arc::default(), Arc::default());
        let mut first = start(Arc::clone(&first_seen));
        let state = Arc::new(
            State::new(ShmConfig {
                lobby,
                ..ShmConfig::default()
            })
            .unwrap(),
        );
        let (changed, second) = mpsc::channel();
        let seen = Arc::clone(&second_seen);
        *lock(&state.before_connect) = Some(Box::new(move || {
            first.stop().unwrap();
            changed.send(start(seen)).unwrap();
        }));
        let watch = open_watch(&state.config).unwrap();
        let thread = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || run(&state, &Profiler::new(), &Mutex::new(None), watch))
        };
        let mut second = second.recv_timeout(limit).unwrap();
        let deadline = Instant::now() + limit;
        while lock(&state.stats).rejections == 0 {
            assert!(Instant::now() < deadline, "отказ не принят");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(first_seen.load(Ordering::Acquire), 0);
        assert_eq!(second_seen.load(Ordering::Acquire), 1);
        let st = *lock(&state.stats);
        assert_eq!((st.rejections, st.connects, st.failures), (1, 1, 0));
        assert_eq!(st.last_rejection, Some(ByeReason::Closed));
        state.request_stop();
        thread.join().unwrap();
        second.stop().unwrap();
    }

    /// Отказ канала посреди сессии — одна неудача, сколько бы мест его ни
    /// заметило: событие канала, прерванная отправка, остановка worker. Была ли
    /// сессия устойчивой, отказ не меняет: по этому сбрасывается отступ.
    #[test]
    fn a_failed_channel_is_counted_once() {
        let state = Arc::new(State::new(ShmConfig::default()).unwrap());
        let handler = Handler {
            state: Arc::clone(&state),
            profiler: Profiler::new(),
        };
        let cause = Arc::new(ShmError::KernelCall { status: 1 });
        handler.on_event(ClientEvent::Failed {
            error: Arc::clone(&cause),
        });
        assert!(lock(&state.queue).disconnected);
        let stopped = || Some(ShmError::WorkerFailed(Arc::clone(&cause)));
        for was in [false, true] {
            let interrupted = Outcome::Failed {
                error: ShmError::WorkerStopped,
                stable: was,
            };
            for outcome in [Outcome::Ended { stable: was }, interrupted] {
                let outcome = settle(&state, stopped(), outcome);
                let Outcome::Failed {
                    error: ShmError::WorkerFailed(error),
                    stable,
                } = outcome
                else {
                    panic!("отказ потерян");
                };
                assert!(Arc::ptr_eq(&error, &cause));
                assert_eq!(stable, was);
            }
        }
        // Эти неудачи посчитал бы `run`.
        assert_eq!(lock(&state.stats).failures, 0);
        assert!(matches!(
            settle(&state, stopped(), Outcome::Stopped),
            Outcome::Stopped
        ));
        assert_eq!(lock(&state.stats).failures, 1);
    }

    /// Отступ сбрасывает только устойчивая сессия, в том числе когда её кончил
    /// отказ канала.
    #[test]
    fn a_stable_session_resets_the_backoff_even_after_a_failure() {
        let failed = |stable| Outcome::Failed {
            error: ShmError::WorkerStopped,
            stable,
        };
        for (outcome, next) in [
            (Outcome::Ended { stable: true }, BACKOFF_MIN),
            (failed(true), BACKOFF_MIN),
            (Outcome::Ended { stable: false }, BACKOFF_MAX),
            (failed(false), BACKOFF_MAX),
            (Outcome::NotAdmitted, BACKOFF_MAX),
        ] {
            assert_eq!(outcome.next_backoff(BACKOFF_MAX), next);
        }
    }

    /// Отказ самого поиска вьюера виден и не останавливает продюсер. Отказ
    /// даёт приватное пространство, которое вьюер описал иначе: другого способа
    /// без чужих объектов нет.
    #[test]
    fn a_failed_search_is_reported_and_repeated() {
        use xshm::{ChannelConfig, PrivateNamespace, Server};

        let boundary = format!("prof.shm.search.{}", std::process::id());
        let config = ChannelConfig {
            namespace: Some(PrivateNamespace::open(&boundary).unwrap()),
            ..ChannelConfig::default()
        };
        let _viewer = Server::bind("viewer", config).unwrap();
        let options = WatchOptions {
            namespace: Some(PrivateNamespace::open_allow_low(&boundary).unwrap()),
            ..WatchOptions::default()
        };
        let watch = ServerWatch::open("viewer", options).unwrap();
        let state = Arc::new(State::new(ShmConfig::default()).unwrap());
        let thread = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || run(&state, &Profiler::new(), &Mutex::new(None), watch))
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while lock(&state.stats).failures < 2 {
            assert!(Instant::now() < deadline, "отказ не виден");
            std::thread::sleep(Duration::from_millis(5));
        }
        let error = lock(&state.last_error).clone().unwrap();
        assert!(matches!(*error, ShmError::SecurityMismatch), "{error}");
        assert!(!lock(&state.stats).halted);
        state.request_stop();
        thread.join().unwrap();
    }

    fn block(id: u64, system: bool, len: usize) -> Block {
        Block {
            id,
            system,
            flush_end: false,
            bytes: Arc::from(vec![0u8; len]),
        }
    }

    fn queue_with(blocks: &[Block]) -> Queue {
        let mut q = Queue::default();
        for b in blocks {
            q.pending_bytes += b.bytes.len();
            q.pending.push_back(b.clone());
        }
        q
    }

    /// Регрессия (аудит 2026-09-25): переполнение очереди выбрасывало и
    /// системные блоки с новыми определениями — колсайты у вьюера
    /// оставались неизвестными. Теперь сначала уходят блоки потоков.

    #[test]
    fn giant_callsite_strings_are_clipped_not_dropped() {
        let huge = "x".repeat(200 * 1024);
        let mut loc = Location::new("big", file!(), line!(), "f");
        loc.name = huge.clone().into();
        loc.file = huge.clone().into();
        let t = Tables {
            locations: Arc::from(vec![loc, Location::new("small", file!(), line!(), "f")]),
            threads: Arc::from(Vec::new()),
            plots: Arc::from(Vec::new()),
        };
        let blocks = defs_blocks(&t, None);
        assert!(!blocks.is_empty());
        for b in &blocks {
            assert!(b.len() <= MAX_BLOCK_BYTES, "блок {} байт", b.len());
        }
        assert!(clip(&huge).len() <= MAX_DEF_STR);
        assert!(clip(&huge).ends_with('…'));
        // Многобайтовые символы режутся по границе.
        let ru = "я".repeat(MAX_DEF_STR);
        assert!(clip(&ru).len() <= MAX_DEF_STR);
    }

    #[test]
    fn trim_keeps_system_blocks_and_drops_oldest_thread_blocks() {
        let mut q = queue_with(&[
            block(0, false, 100),
            block(1, true, 100),
            block(2, false, 100),
            block(3, false, 100),
        ]);
        assert_eq!(q.trim_pending(250), 2);
        let ids: Vec<u64> = q.pending.iter().map(|b| b.id).collect();
        assert_eq!(ids, [1, 3], "системный остался, старейшие потоковые ушли");
        assert_eq!(q.pending_bytes, 200);
        assert!(!q.resend_defs);
    }

    /// Одних системных блоков больше лимита — выбрасываются и они, но тогда
    /// определения уходят заново.
    #[test]
    fn trim_of_system_blocks_requests_defs_resend() {
        let mut q = queue_with(&[block(0, true, 100), block(1, true, 100)]);
        assert_eq!(q.trim_pending(150), 1);
        assert_eq!(q.pending_bytes, 100);
        assert!(q.resend_defs);
    }

    /// Регрессия (аудит 2026-09-25): все определения шли одним блоком, и
    /// при сотнях колсайтов сообщение превышало лимит xshm (65 535 байт) —
    /// `MessageTooLarge` и шторм переподключений. Теперь блоки ≤ 60 КиБ.
    #[test]
    fn defs_are_split_into_blocks_that_fit_one_message() {
        let names: Vec<&'static str> = (0..3000)
            .map(|i| {
                &*Box::leak(format!("callsite.with.a.fairly.long.name.{i:05}").into_boxed_str())
            })
            .collect();
        let locations: Vec<Location> = names
            .iter()
            .map(|n| Location::new(n, "some/rather/long/path/to/a/source/file.rs", 42, "fn"))
            .collect();
        let t = Tables {
            locations: locations.into(),
            threads: Arc::from(Vec::new()),
            plots: Arc::from(Vec::new()),
        };
        let blocks = defs_blocks(&t, None);
        assert!(blocks.len() > 1, "3000 колсайтов — несколько блоков");
        let mut defs = 0usize;
        for b in &blocks {
            assert!(b.len() <= MAX_BLOCK_BYTES, "блок {} байт", b.len());
            assert!(b.len() <= proto::MAX_PAYLOAD);
            let reader = BlockReader::new(b).expect("блок читается");
            assert_eq!(reader.header().stream_id, 0, "системный поток");
            defs += reader.filter(Result::is_ok).count();
        }
        assert_eq!(defs, 3000, "все определения на месте");
    }

    /// Аудит фазы 6: `DEFS` несёт отметку перезапуска учёта памяти
    /// (`MemSampleMark`) последней записью, стек обрезается до
    /// `MAX_CALLSTACK_FRAMES` кадров, определения с id 0 не пишутся.
    #[test]
    fn defs_carry_the_memory_mark_and_bounded_callstacks() {
        use prof_core::ModuleIdentity;
        use prof_core::format::Record;
        use prof_core::mem::{DefSource, Definition};

        struct Source;
        impl DefSource for Source {
            fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
                let frames: Vec<u64> = (1..=300).collect();
                emit(Definition::Module {
                    id: 0,
                    base: 0x1000,
                    size: 0x100,
                    path: "zero.dll",
                    identity: &ModuleIdentity::Unknown,
                });
                emit(Definition::Module {
                    id: 1,
                    base: 0x10_0000,
                    size: 0x1000,
                    path: "app.exe",
                    identity: &ModuleIdentity::Pdb {
                        guid: [7; 16],
                        age: 3,
                    },
                });
                emit(Definition::Callstack {
                    id: 0,
                    frames: &frames,
                });
                emit(Definition::Callstack {
                    id: 1,
                    frames: &frames,
                });
                from + 1
            }
        }
        static SOURCE: Source = Source;
        let t = Tables {
            locations: Arc::from(Vec::new()),
            threads: Arc::from(Vec::new()),
            plots: Arc::from(Vec::new()),
        };
        let blocks = defs_blocks_from(&t, Some((12_345, 4096)), &[&SOURCE]);
        let records: Vec<Record<'_>> = blocks
            .iter()
            .flat_map(|b| BlockReader::new(b).expect("блок").filter_map(Result::ok))
            .collect();
        let modules: Vec<(u32, &ModuleIdentity)> = records
            .iter()
            .filter_map(|r| match r {
                Record::DefModule { id, identity, .. } => Some((*id, identity)),
                _ => None,
            })
            .collect();
        assert_eq!(
            modules,
            [(
                1,
                &ModuleIdentity::Pdb {
                    guid: [7; 16],
                    age: 3
                }
            )],
            "модуль с id 0 не пишется, идентичность сборки — в DEFS"
        );
        let stacks: Vec<(u32, usize)> = records
            .iter()
            .filter_map(|r| match r {
                Record::DefCallstack { id, frames } => Some((*id, frames.iter().count())),
                _ => None,
            })
            .collect();
        assert_eq!(
            stacks,
            [(1, MAX_CALLSTACK_FRAMES)],
            "стек обрезан, id 0 не пишется"
        );
        assert!(
            matches!(
                records.last(),
                Some(Record::MemSampleMark {
                    tick: 12_345,
                    sample_bytes: 4096
                })
            ),
            "отметка перезапуска — последней записью"
        );
    }

    /// Граница слива: сообщение с последним блоком слива закрывается и
    /// несёт `FLAG_FLUSH_END`; блоки двух сливов в одно сообщение не
    /// попадают.
    #[test]
    fn flush_end_closes_the_data_message() {
        let mut blocks = vec![block(0, true, 100), block(1, false, 40_000)];
        blocks[1].flush_end = true;
        blocks.push(block(2, false, 40_000));
        blocks.push(block(3, false, 40_000));
        blocks[3].flush_end = true;
        let mut sent = Vec::new();
        let mut payload = Vec::new();
        pack_blocks(proto::FLAG_BACKLOG, &blocks, &mut payload, |flags, p| {
            sent.push((flags, proto::blocks(p).count()));
        });
        assert_eq!(
            sent,
            [
                (proto::FLAG_BACKLOG | proto::FLAG_FLUSH_END, 2),
                (proto::FLAG_BACKLOG, 1),
                (proto::FLAG_BACKLOG | proto::FLAG_FLUSH_END, 1),
            ]
        );
    }
}
