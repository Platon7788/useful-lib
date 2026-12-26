//! Сервер во вьюере: лобби, сессии, живые истории (SPEC §7.2, §7.6).
//!
//! [`ShmServer::start`] поднимает лобби xshm (`DispatchWorker`, синхронно:
//! занятое имя — ошибка); продюсеров, которые ждут вьюера, будит само
//! C-ядро, и оно же сообщает им о конце вьюера, даже убитого. Каждое приложение — [`Session`] со
//! своей живой историей ([`prof_core::LiveCapture`]): сообщения из канала
//! складываются во входящий слив и будят поток приёма сессии (всё по
//! событиям; UI читает опубликованные снимки и получает событие
//! публикации). Процесс вышел штатно — [`SessionStatus::Exited`], умер —
//! [`SessionStatus::Crashed`] (по сигналу завершения процесса): история остаётся
//! для анализа и сохранения.
//!
//! Отказы продюсеру — `BYE` с причиной (продюсер не переподключается, пока
//! этот запуск вьюера не кончится): чужая ревизия
//! протокола, не создался приём, битый или отсутствующий заголовок потока,
//! сессию закрыли ([`ShmServer::disconnect_session`]).
//!
//! Входящий слив сессии ограничен ([`INBOX_LIMIT`]): если приём не успевает,
//! лишние блоки потоков выбрасываются (счётчик в [`SessionStats`]; история
//! видит разрыв `seq` и закрывает оборванные зоны), определения — никогда.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use prof_core::format::{BlockMeta, BlockReader, StreamInfo};
use prof_core::{CollectorStats, LiveCapture, LiveSource, LiveWaker, Snapshot, WireBlock};
use xshm::{
    ChannelConfig, CommandCompletion, DisconnectReason, DispatchOptions, DispatchPeer,
    DispatchSender, DispatchWorker, DispatchWorkerEvent, Error as ShmError, QueueLimits,
    Registration, Security as ObjectSecurity, Sent, Wait,
};

use crate::proto::{self, Bye, ByeReason, Control, Header};

/// Потолок входящего слива сессии, байт wire-блоков (между пробуждениями
/// потока приёма).
pub const INBOX_LIMIT: usize = 64 << 20;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Состояние сессии.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SessionStatus {
    /// Канал поднят, идёт передача.
    Streaming,
    /// Приложение отключилось штатно, сессию закрыли во вьюере либо отказал
    /// транспорт вьюера (причину возвращает [`Session::send_control`]).
    Exited,
    /// Процесс приложения умер без отключения.
    Crashed,
}

/// Счётчики сессии.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Принято сообщений.
    pub messages: u64,
    /// Принято байт.
    pub bytes: u64,
    /// Пропущено сообщений (разрыв номера, включая потерю первого —
    /// нумерация с 0).
    pub lost_messages: u64,
    /// История продюсера передана, дальше — живые данные.
    pub backlog_done: bool,
    /// Команд принято в локальную очередь; фактический результат — в подтверждении.
    pub controls: u64,
    /// Блоков выброшено при приёме: входящий слив переполнен
    /// ([`INBOX_LIMIT`]) или блок не разобрался.
    pub dropped_blocks: u64,
    /// Байт в выброшенных блоках.
    pub dropped_bytes: u64,
}

/// Входящий слив сессии.
#[derive(Default)]
struct Inbox {
    snapshot: Snapshot,
    info: Option<Arc<StreamInfo>>,
    /// Байт блоков в `snapshot`.
    bytes: usize,
    /// Последнее принятое сообщение `DATA` закрыло слив продюсера
    /// ([`proto::FLAG_FLUSH_END`]): всё во входящем — целые сливы.
    flush_end: bool,
}

/// Источник живой истории сессии — входящий слив.
struct InboxSource(Arc<Mutex<Inbox>>);

impl LiveSource for InboxSource {
    fn take(&mut self, into: &mut Snapshot, _stats: &mut CollectorStats) {
        let mut inbox = lock(&self.0);
        into.clear();
        // Без заголовка потока блоки не разобрать (часы) — ждать HELLO.
        let Some(info) = inbox.info.clone() else {
            return;
        };
        std::mem::swap(&mut inbox.snapshot, into);
        inbox.bytes = 0;
        into.info = info;
        // Граница целых сливов — только по флагу продюсера; без него (или
        // посреди слива) — часть потока: приём ждёт отстающие потоки.
        // Флаг — этой выдачи: следующая из одних `DEFS` — ещё не слив, и
        // рубежи приёма («два целых слива назад») двигать не должна.
        into.whole_flush = std::mem::take(&mut inbox.flush_end);
    }
}

/// Приложение, подключённое к вьюеру.
pub struct Session {
    id: u32,
    pid: u32,
    name: String,
    started: Instant,
    status: AtomicU8,
    /// Отказ транспорта вьюера, оборвавший сессию.
    failure: OnceLock<Arc<ShmError>>,
    live: LiveCapture,
    inbox: Arc<Mutex<Inbox>>,
    waker: LiveWaker,
    stats: Mutex<SessionStats>,
    expected_seq: Mutex<Option<u32>>,
    sender: DispatchSender,
    peer: DispatchPeer,
    out_seq: AtomicU32,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .field("name", &self.name)
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Id сессии (клиента лобби).
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    /// PID процесса приложения.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Имя приложения (из регистрации).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Когда подключилось.
    #[must_use]
    pub fn started(&self) -> Instant {
        self.started
    }

    /// Состояние.
    #[must_use]
    pub fn status(&self) -> SessionStatus {
        match self.status.load(Ordering::Acquire) {
            0 => SessionStatus::Streaming,
            1 => SessionStatus::Exited,
            _ => SessionStatus::Crashed,
        }
    }

    /// Живая история приложения (снимки, пауза, удержание, событие
    /// публикации).
    #[must_use]
    pub fn live(&self) -> &LiveCapture {
        &self.live
    }

    /// Счётчики.
    #[must_use]
    pub fn stats(&self) -> SessionStats {
        *lock(&self.stats)
    }

    /// Поставить команду приложению в очередь (управление записью).
    /// Возвращённое подтверждение позволяет проверить фактическую отправку
    /// C-ядром, включая заполненное кольцо. Drop подтверждения не отменяет
    /// команду. В callback сервера используйте неблокирующий try_result;
    /// синхронно ждать собственный поток нельзя.
    ///
    /// # Errors
    ///
    /// Сессия уже не подключена, очередь канала полна. Если сессию оборвал
    /// отказ транспорта вьюера — [`ShmError::WorkerFailed`] с его причиной:
    /// этот сервер больше никого не примет, его нужно создать заново.
    pub fn send_control(&self, control: Control) -> Result<CommandCompletion<Sent>, ShmError> {
        if self.status() != SessionStatus::Streaming {
            if let Some(error) = self.failure.get() {
                return Err(ShmError::WorkerFailed(Arc::clone(error)));
            }
            return Err(ShmError::Disconnected(DisconnectReason::Local));
        }
        let mut payload = Vec::with_capacity(16);
        control.encode(&mut payload);
        let completion = self.send(proto::CONTROL, &payload)?;
        lock(&self.stats).controls += 1;
        Ok(completion)
    }

    /// Сообщение приложению (номер — свой счётчик вьюера, с 0).
    fn send(&self, ty: u8, payload: &[u8]) -> Result<CommandCompletion<Sent>, ShmError> {
        let mut msg = Vec::with_capacity(proto::HEADER + payload.len());
        Header {
            ty,
            flags: 0,
            seq: self.out_seq.fetch_add(1, Ordering::Relaxed),
        }
        .write(&mut msg);
        msg.extend_from_slice(payload);
        self.sender
            .submit_try_send_owned(&self.peer, msg)
            .map_err(|error| error.error)
    }

    /// `BYE` с причиной (одна попытка: канал сейчас будет закрыт; xshm
    /// дописывает принятое до закрытия).
    fn send_bye(&self, reason: ByeReason) -> Option<CommandCompletion<Sent>> {
        let mut payload = Vec::with_capacity(1);
        Bye { reason }.encode(&mut payload);
        self.send(proto::BYE, &payload).ok()
    }

    fn set_status(&self, status: SessionStatus) {
        let v = match status {
            SessionStatus::Streaming => 0,
            SessionStatus::Exited => 1,
            SessionStatus::Crashed => 2,
        };
        self.status.store(v, Ordering::Release);
    }

    /// Отпустить входящий слив (сессия закрыта).
    fn release_inbox(&self) {
        let mut inbox = lock(&self.inbox);
        inbox.snapshot = Snapshot::new();
        inbox.bytes = 0;
    }

    /// Сообщение канала → входящий слив. `Err` — нарушение протокола:
    /// сессию отключить с этой причиной.
    fn receive(&self, data: &[u8]) -> Result<(), ByeReason> {
        let Some((h, payload)) = Header::parse(data) else {
            return Ok(()); // не наше сообщение — не повод рвать канал
        };
        {
            let mut st = lock(&self.stats);
            st.messages += 1;
            st.bytes += data.len() as u64;
            let mut expected = lock(&self.expected_seq);
            // Нумерация с 0: потеря даже первого сообщения видна.
            let e = expected.unwrap_or(0);
            if h.seq > e {
                st.lost_messages += u64::from(h.seq - e);
            }
            *expected = Some(h.seq.wrapping_add(1));
        }
        let mut wake = false;
        match h.ty {
            proto::HELLO => {
                let Ok((info, _)) = StreamInfo::decode(payload) else {
                    return Err(ByeReason::Protocol);
                };
                lock(&self.inbox).info = Some(Arc::new(info));
                wake = true;
            }
            proto::DEFS | proto::DATA => {
                let mut inbox = lock(&self.inbox);
                if inbox.info.is_none() {
                    // Данные до заголовка потока: не копить (их не разобрать),
                    // сессия без заголовка бесполезна.
                    drop(inbox);
                    let mut st = lock(&self.stats);
                    st.dropped_blocks += 1;
                    st.dropped_bytes += payload.len() as u64;
                    return Err(ByeReason::Protocol);
                }
                let (dropped, dropped_bytes) = receive_blocks(&mut inbox, h.ty, h.flags, payload);
                drop(inbox);
                if dropped > 0 {
                    let mut st = lock(&self.stats);
                    st.dropped_blocks += dropped;
                    st.dropped_bytes += dropped_bytes;
                }
                wake = true;
            }
            proto::BACKLOG_END => lock(&self.stats).backlog_done = true,
            proto::BYE => self.set_status(SessionStatus::Exited),
            _ => {}
        }
        if wake {
            self.waker.wake();
        }
        Ok(())
    }
}

/// `DEFS` / `DATA` → входящий слив (граница слива продюсера — по
/// [`proto::FLAG_FLUSH_END`] последнего `DATA`). Возвращает выброшенные
/// блоки и их байты ([`push`]).
fn receive_blocks(inbox: &mut Inbox, ty: u8, flags: u8, payload: &[u8]) -> (u64, u64) {
    let (mut dropped, mut dropped_bytes) = (0u64, 0u64);
    let accept = |inbox: &mut Inbox,
                  block: &[u8],
                  always: bool,
                  dropped: &mut u64,
                  dropped_bytes: &mut u64| {
        if !push(inbox, block, always) {
            *dropped += 1;
            *dropped_bytes += block.len() as u64;
            if BlockReader::new(block).is_ok() {
                inbox.snapshot.transport_dropped_blocks += 1;
            }
        }
    };
    if ty == proto::DEFS {
        if BlockReader::new(payload).is_err() {
            inbox.snapshot.malformed_blocks += 1;
        }
        accept(inbox, payload, true, &mut dropped, &mut dropped_bytes);
    } else {
        let mut blocks = proto::checked_blocks(payload);
        let mut valid = true;
        for block in blocks.by_ref() {
            match block {
                Ok(block) => {
                    // Неразборчивый wire-заголовок — повреждение, а
                    // переполнение inbox — отдельно считаемая перегрузка.
                    if BlockReader::new(block).is_err() {
                        inbox.snapshot.malformed_blocks += 1;
                        valid = false;
                    }
                    accept(inbox, block, false, &mut dropped, &mut dropped_bytes);
                }
                Err(bytes) => {
                    dropped += 1;
                    dropped_bytes += bytes as u64;
                    inbox.snapshot.malformed_blocks += 1;
                    valid = false;
                }
            }
        }
        inbox.flush_end = valid
            && inbox.snapshot.malformed_blocks == 0
            && inbox.snapshot.transport_dropped_blocks == 0
            && flags & proto::FLAG_FLUSH_END != 0;
    }
    (dropped, dropped_bytes)
}

/// Блок во входящий слив. Блок потока сверх [`INBOX_LIMIT`] (приём не
/// успевает) и неразборчивый блок — `false`; системные блоки (определения)
/// принимаются всегда (`always` — определения из `DEFS`).
fn push(inbox: &mut Inbox, block: &[u8], always: bool) -> bool {
    let Ok(reader) = BlockReader::new(block) else {
        return false;
    };
    let stream_id = reader.header().stream_id;
    if !always && stream_id != 0 && inbox.bytes + block.len() > INBOX_LIMIT {
        return false;
    }
    inbox.bytes += block.len();
    inbox.snapshot.blocks.push(WireBlock {
        stream_id,
        bytes: block.to_vec(),
        meta: BlockMeta::default(),
    });
    true
}

/// Общее состояние сервера и обработчика лобби.
struct Shared {
    sessions: Mutex<Vec<Arc<Session>>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Отказ транспорта: сервер больше никого не примет.
    failure: OnceLock<Arc<ShmError>>,
    /// Последний отказ, после которого сервер работает дальше.
    fault: Mutex<Option<Arc<ShmError>>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(Vec::new()),
            on_change: Mutex::new(None),
            failure: OnceLock::new(),
            fault: Mutex::new(None),
        }
    }

    fn changed(&self) {
        let hook = lock(&self.on_change).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn session(&self, id: u32) -> Option<Arc<Session>> {
        lock(&self.sessions)
            .iter()
            .rev()
            .find(|s| s.id == id)
            .cloned()
    }

    /// Отказать клиенту без сессии: `BYE` с причиной и отключение.
    fn refuse(&self, sender: &DispatchSender, peer: &DispatchPeer, reason: ByeReason) {
        let mut msg = Vec::with_capacity(proto::HEADER + 1);
        Header {
            ty: proto::BYE,
            flags: 0,
            seq: 0,
        }
        .write(&mut msg);
        Bye { reason }.encode(&mut msg);
        let _ = sender.submit_try_send_owned(peer, msg);
        let _ = sender.submit_disconnect(peer);
    }
}

struct Handler(Arc<Shared>);

impl Handler {
    fn on_event(&self, sender: &DispatchSender, event: DispatchWorkerEvent<'_>) {
        match event {
            DispatchWorkerEvent::Connected { peer, registration } => {
                self.on_client_connect(sender, peer, &registration);
            }
            DispatchWorkerEvent::Message { peer, data, .. } => {
                self.on_message(peer.client_id(), data);
            }
            DispatchWorkerEvent::Disconnected { peer, reason, .. } => {
                self.on_client_disconnect_reason(peer.client_id(), reason);
            }
            DispatchWorkerEvent::Fault { error, .. } => {
                *lock(&self.0.fault) = Some(Arc::new(error));
                self.0.changed();
            }
            DispatchWorkerEvent::Failed { error } => self.on_failed(&error),
            _ => {}
        }
    }

    /// Транспорт вьюера отказал. Это последнее событие, отдельных отключений
    /// клиентов не будет: сессии завершаются здесь, их истории остаются.
    fn on_failed(&self, error: &Arc<ShmError>) {
        // Раньше сессий и независимо от них: их может не быть.
        let _ = self.0.failure.set(Arc::clone(error));
        let sessions = lock(&self.0.sessions).clone();
        for s in sessions {
            if s.status() == SessionStatus::Streaming {
                // Причина — раньше состояния: увидевший конец сессии её найдёт.
                let _ = s.failure.set(Arc::clone(error));
                s.set_status(SessionStatus::Exited);
            }
            s.waker.wake();
        }
        self.0.changed();
    }

    fn on_client_connect(&self, sender: &DispatchSender, peer: DispatchPeer, info: &Registration) {
        let client_id = peer.client_id();
        if info.revision != proto::PROTO_REV {
            // Чужая версия протокола: отказ с причиной — продюсер не будет
            // переподключаться к этому вьюеру.
            self.0.refuse(sender, &peer, ByeReason::Revision);
            return;
        }
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let waker = LiveCapture::waker();
        let Ok(live) = LiveCapture::new(Box::new(InboxSource(Arc::clone(&inbox))), &waker) else {
            // Приём не создался (поток ОС) — не оставлять клиента висеть.
            self.0.refuse(sender, &peer, ByeReason::Error);
            return;
        };
        let session = Arc::new(Session {
            id: client_id,
            pid: info.pid,
            name: info.name.clone(),
            started: Instant::now(),
            status: AtomicU8::new(0),
            failure: OnceLock::new(),
            live,
            inbox,
            waker,
            stats: Mutex::new(SessionStats::default()),
            expected_seq: Mutex::new(None),
            sender: sender.clone(),
            peer,
            out_seq: AtomicU32::new(0),
        });
        lock(&self.0.sessions).push(session);
        self.0.changed();
    }

    fn on_client_disconnect_reason(&self, client_id: u32, reason: DisconnectReason) {
        if let Some(s) = self.0.session(client_id) {
            if s.status() == SessionStatus::Streaming {
                s.set_status(if reason == DisconnectReason::PeerDied {
                    SessionStatus::Crashed
                } else {
                    SessionStatus::Exited
                });
            }
            // Хвост канала уже во входящем сливе — принять.
            s.waker.wake();
        }
        self.0.changed();
    }

    fn on_message(&self, client_id: u32, data: &[u8]) {
        // Приём истории сессии — память вьюера-профайлера, не программы.
        let _quiet = prof_core::mem::quiet();
        // xshm гарантирует: сообщения клиента — только после его
        // `on_client_connect`, так что сессия уже есть.
        let Some(s) = self.0.session(client_id) else {
            return;
        };
        if s.status() != SessionStatus::Streaming {
            return;
        }
        if let Err(reason) = s.receive(data) {
            let _ = s.send_bye(reason);
            let _ = s.sender.submit_disconnect(&s.peer);
        }
    }
}

/// Сервер вьюера (см. модуль).
pub struct ShmServer {
    dispatch: Mutex<DispatchWorker>,
    shared: Arc<Shared>,
    lobby: String,
}

impl std::fmt::Debug for ShmServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShmServer")
            .field("lobby", &self.lobby)
            .field("sessions", &lock(&self.shared.sessions).len())
            .finish_non_exhaustive()
    }
}

impl ShmServer {
    /// Поднять лобби `lobby`: ждущие продюсеры проснутся и подключатся.
    /// Объекты — с политикой xshm по умолчанию
    /// ([`ObjectSecurity::CurrentUser`]: открыть их могут процессы того же
    /// пользователя и SYSTEM); другая — [`ShmServer::start_with`].
    ///
    /// # Errors
    ///
    /// Как у [`ShmServer::start_with`].
    pub fn start(lobby: &str) -> Result<Self, ShmError> {
        Self::start_with(lobby, &ObjectSecurity::default())
    }

    /// [`ShmServer::start`] с политикой безопасности `security` для лобби и
    /// каналов сессий. Она говорит, кого пустить. Служба SYSTEM входит в
    /// политику по умолчанию, но сама вьюеру обычного пользователя не верит:
    /// ей нужен [`ShmConfig::trust`](crate::ShmConfig::trust) =
    /// [`ServerTrust::AnyUser`](crate::ServerTrust::AnyUser). Продюсеру другого
    /// обычного пользователя нужно и то и другое: здесь
    /// [`ObjectSecurity::Everyone`] или свой дескриптор, у него — `AnyUser`.
    /// Песочнице — [`ObjectSecurity::CurrentUserAllowLow`].
    ///
    /// # Errors
    ///
    /// Имя лобби занято другим вьюером — [`ShmError::NameCollision`]; его ещё
    /// держат с другой политикой — [`ShmError::SecurityMismatch`]; его объекты
    /// созданы другим пользователем — [`ShmError::AccessDenied`] или
    /// [`ShmError::Untrusted`]; некорректный дескриптор —
    /// [`ShmError::InvalidConfig`]; ошибка ОС. После гибели прежнего вьюера
    /// старт ждёт, пока исчезнут его объекты: обычно 10 мс, в худшем случае 6,3 с.
    pub fn start_with(lobby: &str, security: &ObjectSecurity) -> Result<Self, ShmError> {
        // Вьюер — не программа: его выделения «тихие» (учёт памяти
        // процесса вьюера, `prof_core::mem`), а рабочие потоки xshm,
        // созданные отсюда (лобби, каналы сессий), — внутренние с первой
        // строки (хук старта xshm; прежний хук потока возвращается).
        let _quiet = prof_core::mem::quiet();
        let hook = xshm::thread_start_hook();
        xshm::set_thread_start_hook(Some(prof_core::mem::quiet_thread));
        let started = Self::start_quiet(lobby, security);
        xshm::set_thread_start_hook(hook);
        started
    }

    fn start_quiet(lobby: &str, security: &ObjectSecurity) -> Result<Self, ShmError> {
        let shared = Arc::new(Shared::new());
        // Лобби создаётся синхронно: занято — ошибка здесь.
        let handler = Handler(Arc::clone(&shared));
        let dispatch = DispatchWorker::start(
            lobby,
            DispatchOptions {
                channel: ChannelConfig {
                    security: security.clone(),
                    ..ChannelConfig::default()
                },
                ..DispatchOptions::default()
            },
            QueueLimits::default(),
            move |sender, event| handler.on_event(sender, event),
        )?;
        Ok(Self {
            dispatch: Mutex::new(dispatch),
            shared,
            lobby: lobby.to_owned(),
        })
    }

    /// Имя лобби.
    #[must_use]
    pub fn lobby(&self) -> &str {
        &self.lobby
    }

    /// Почему транспорт вьюера отказал; `None` — работает. После отказа этот
    /// сервер никого не примет, его нужно создать заново. О самом отказе
    /// сообщает [`set_on_change`](Self::set_on_change), в том числе когда
    /// сессий нет.
    #[must_use]
    pub fn failure(&self) -> Option<Arc<ShmError>> {
        self.shared.failure.get().cloned()
    }

    /// Последний отказ, после которого сервер работает дальше; `None` — их не
    /// было. Например, не хватило памяти на место для следующего приложения
    /// или отказало ожидание. О новом сообщает
    /// [`set_on_change`](Self::set_on_change). Когда всё снова заработало,
    /// событий нет, поэтому отказ остаётся здесь и после этого.
    ///
    /// Отказ, после которого сервер нужно создать заново, —
    /// [`failure`](Self::failure).
    #[must_use]
    pub fn last_fault(&self) -> Option<Arc<ShmError>> {
        lock(&self.shared.fault).clone()
    }

    /// Сессии (подключённые и завершившиеся — пока не убраны).
    #[must_use]
    pub fn sessions(&self) -> Vec<Arc<Session>> {
        lock(&self.shared.sessions).clone()
    }

    /// Сессия по id.
    #[must_use]
    pub fn session(&self, id: u32) -> Option<Arc<Session>> {
        self.shared.session(id)
    }

    /// Убрать завершившуюся сессию из списка (история уйдёт, когда её
    /// отпустят все держатели `Arc`). Подключённую не трогает — для неё
    /// [`ShmServer::disconnect_session`].
    pub fn remove_session(&self, id: u32) {
        lock(&self.shared.sessions)
            .retain(|s| s.id != id || s.status() == SessionStatus::Streaming);
        self.shared.changed();
    }

    /// Закрыть сессию во вьюере (вкладку приложения закрыли): приложению —
    /// `BYE` «закрыто вьюером» (оно не переподключится к этому вьюеру, пока
    /// тот не перезапустится), канал отключается, входящий слив
    /// освобождается, сессия убирается из списка (статус —
    /// [`SessionStatus::Exited`]). Поток приёма `LiveCapture` спит без
    /// данных и завершается, когда отпущен последний `Arc<Session>`.
    /// `false` — такой сессии нет.
    #[allow(clippy::must_use_candidate)]
    pub fn disconnect_session(&self, id: u32) -> bool {
        let Some(s) = self.shared.session(id) else {
            return false;
        };
        if s.status() == SessionStatus::Streaming {
            let _ = s.send_bye(ByeReason::Closed);
            let _ = s.sender.submit_disconnect(&s.peer);
            if s.status() == SessionStatus::Streaming {
                s.set_status(SessionStatus::Exited);
            }
        }
        s.release_inbox();
        lock(&self.shared.sessions).retain(|x| x.id != id);
        self.shared.changed();
        true
    }

    /// Событие «список сессий или их состояние изменились» (из потоков
    /// xshm; UI заказывает кадр). Приходит и при отказах: полном
    /// ([`failure`](Self::failure)) и проходящем
    /// ([`last_fault`](Self::last_fault)). `None` — снять.
    ///
    /// Отказ до этого вызова события уже не даст: сразу после него прочтите
    /// [`failure`](Self::failure) и [`last_fault`](Self::last_fault).
    pub fn set_on_change(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.on_change) = hook;
    }
}

impl Drop for ShmServer {
    fn drop(&mut self) {
        // Штатное прощание: xshm дописывает его в канал перед закрытием.
        let deadline = Instant::now() + std::time::Duration::from_millis(100);
        for s in self.sessions() {
            if s.status() == SessionStatus::Streaming
                && let Some(completion) = s.send_bye(ByeReason::Normal)
            {
                let _ = completion.wait(Wait::For(
                    deadline.saturating_duration_since(Instant::now()),
                ));
            }
        }
        let _ = lock(&self.dispatch).stop();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_data_tail_is_not_a_whole_flush() {
        for tail in [&[1u8][..], &[1, 2], &[1, 2, 3], &[9, 0, 0, 0, 1]] {
            let mut inbox = super::Inbox::default();
            let (lost, bytes) = super::receive_blocks(
                &mut inbox,
                super::proto::DATA,
                super::proto::FLAG_FLUSH_END,
                tail,
            );
            assert_eq!(lost, 1, "повреждённый хвост должен учитываться");
            assert_eq!(bytes, tail.len() as u64);
            assert!(!inbox.flush_end, "повреждённая партия не целая");
        }
    }

    #[test]
    fn invalid_zero_length_data_block_is_not_a_whole_flush() {
        let mut inbox = super::Inbox::default();
        let (lost, _) = super::receive_blocks(
            &mut inbox,
            super::proto::DATA,
            super::proto::FLAG_FLUSH_END,
            &[0; 4],
        );
        assert_eq!(lost, 1);
        assert!(!inbox.flush_end);
    }
    #[test]
    fn inbox_overflow_is_an_incomplete_loss_only_publication() {
        let mut writer = prof_core::format::BlockWriter::new();
        writer.begin(Vec::new(), 7, 0, 0);
        let block = writer.finish();
        let mut payload = Vec::new();
        payload.extend_from_slice(&(block.len() as u32).to_le_bytes());
        payload.extend_from_slice(&block);
        let mut inbox = Inbox {
            bytes: INBOX_LIMIT,
            ..Inbox::default()
        };
        let (lost, _) = receive_blocks(&mut inbox, proto::DATA, proto::FLAG_FLUSH_END, &payload);
        assert_eq!(lost, 1);
        assert!(
            !inbox.snapshot.is_empty(),
            "loss-only приём обязан публиковаться"
        );
        assert!(!inbox.flush_end);
        let mut capture = prof_core::Capture::new();
        capture.ingest(&inbox.snapshot);
        assert!(!capture.integrity().is_complete());
    }

    #[test]
    fn valid_prefix_survives_and_loss_only_reaches_capture() {
        use prof_core::format::BlockWriter;
        let mut writer = BlockWriter::new();
        writer.begin(Vec::new(), 7, 0, 0);
        let block = writer.finish();
        let mut payload = Vec::new();
        payload.extend_from_slice(&(block.len() as u32).to_le_bytes());
        payload.extend_from_slice(&block);
        payload.extend_from_slice(&[1, 2]);
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        lock(&inbox).info = Some(Arc::new(StreamInfo::default()));
        receive_blocks(
            &mut lock(&inbox),
            proto::DATA,
            proto::FLAG_FLUSH_END,
            &payload,
        );
        assert_eq!(lock(&inbox).snapshot.blocks.len(), 1);
        let mut source = InboxSource(Arc::clone(&inbox));
        let mut out = Snapshot::new();
        source.take(&mut out, &mut CollectorStats::default());
        assert_eq!(out.malformed_blocks, 1);
        assert!(!out.whole_flush);
        let mut capture = prof_core::Capture::new();
        capture.ingest(&out);
        assert_eq!(capture.integrity().malformed_records, 1);
    }

    use super::*;
    use crate::producer::data_payloads;

    /// Отказ транспорта посреди передачи: сессии завершаются, причину видно.
    /// Настоящего отказа из теста не вызвать, поэтому событие подаётся
    /// обработчику напрямую.
    #[test]
    fn worker_failure_ends_sessions_and_tells_the_owner() {
        use std::sync::mpsc;
        use std::time::Duration;
        use xshm::{Client, ConnectBudget, DispatchClientOptions};

        let limit = Duration::from_secs(10);
        let lobby = format!("prof.shm.failed.{}", std::process::id());
        let server = ShmServer::start(&lobby).unwrap();
        let (changed, changes) = mpsc::channel();
        let seen = Arc::downgrade(&server.shared);
        server.set_on_change(Some(Arc::new(move || {
            let shared = seen.upgrade().unwrap();
            let statuses: Vec<_> = lock(&shared.sessions).iter().map(|s| s.status()).collect();
            let _ = changed.send(statuses);
        })));
        let _client = Client::connect_dispatch(
            &lobby,
            proto::PROTO_REV,
            "good",
            DispatchClientOptions::default(),
            ConnectBudget::Attempt,
            None,
        )
        .unwrap();
        assert_eq!(
            changes.recv_timeout(limit),
            Ok(vec![SessionStatus::Streaming])
        );
        let session = Arc::clone(&server.sessions()[0]);
        drop(session.send_control(Control::Enabled(true)).unwrap());
        assert!(server.failure().is_none());

        let cause = Arc::new(ShmError::KernelCall { status: 1 });
        Handler(Arc::clone(&server.shared)).on_failed(&cause);
        assert_eq!(session.status(), SessionStatus::Exited);
        assert_eq!(
            changes.recv_timeout(limit),
            Ok(vec![SessionStatus::Exited]),
            "владельца известили после смены состояния"
        );
        let refused = session.send_control(Control::Enabled(true));
        assert!(
            matches!(&refused, Err(ShmError::WorkerFailed(error)) if Arc::ptr_eq(error, &cause)),
            "{refused:?}"
        );
        let failure = server.failure();
        assert!(failure.is_some_and(|error| Arc::ptr_eq(&error, &cause)));
    }

    /// Без сессий отказ не пропадает: владелец извещён и может узнать причину.
    #[test]
    fn worker_failure_is_seen_without_sessions() {
        let lobby = format!("prof.shm.failed-empty.{}", std::process::id());
        let server = ShmServer::start(&lobby).unwrap();
        let (changed, changes) = std::sync::mpsc::channel();
        server.set_on_change(Some(Arc::new(move || {
            let _ = changed.send(());
        })));
        let cause = Arc::new(ShmError::KernelCall { status: 1 });
        Handler(Arc::clone(&server.shared)).on_failed(&cause);
        assert_eq!(changes.try_recv(), Ok(()));
        let failure = server.failure();
        assert!(failure.is_some_and(|error| Arc::ptr_eq(&error, &cause)));
    }

    /// Проходящий отказ сервера виден приложению и не выдаётся за полный.
    #[test]
    fn a_passing_fault_is_seen_and_is_not_a_failure() {
        let lobby = format!("prof.shm.fault.{}", std::process::id());
        let server = ShmServer::start(&lobby).unwrap();
        assert!(server.last_fault().is_none());
        let (changed, changes) = std::sync::mpsc::channel();
        server.set_on_change(Some(Arc::new(move || {
            let _ = changed.send(());
        })));
        let sender = lock(&server.dispatch).sender();
        for status in [1, 2] {
            Handler(Arc::clone(&server.shared)).on_event(
                &sender,
                DispatchWorkerEvent::Fault {
                    client_id: None,
                    error: ShmError::KernelCall { status },
                    registration: None,
                },
            );
            assert_eq!(changes.try_recv(), Ok(()));
            let fault = server.last_fault().unwrap();
            assert!(
                matches!(*fault, ShmError::KernelCall { status: s } if s == status),
                "{fault}"
            );
        }
        assert!(server.failure().is_none());
    }

    /// Граница целых сливов (`FLAG_FLUSH_END`): вход, кончающийся
    /// сообщением с флагом, отдаётся приёму с `whole_flush = true`;
    /// посреди слива и без флага (продюсер до 26.09.2026) — `false`.
    #[test]
    fn inbox_marks_whole_flushes_only_at_the_producer_flush_end() {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let mut source = InboxSource(Arc::clone(&inbox));
        let mut stats = CollectorStats::default();
        let mut out = Snapshot::new();
        lock(&inbox).info = Some(Arc::new(StreamInfo::default()));
        for (flags, whole) in [
            (0, false),
            (proto::FLAG_FLUSH_END, true),
            (proto::FLAG_BACKLOG | proto::FLAG_FLUSH_END, true),
            (proto::FLAG_BACKLOG, false),
        ] {
            lock(&inbox).flush_end = flags & proto::FLAG_FLUSH_END != 0;
            source.take(&mut out, &mut stats);
            assert_eq!(out.whole_flush, whole, "флаги {flags}");
        }
    }

    /// Определения между сливами: выдачи из одних `DEFS` не считаются
    /// сливами, иначе рубеж приёма обгоняет ещё не пришедшие события.
    #[test]
    fn definitions_alone_are_not_a_flush() {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let mut source = InboxSource(Arc::clone(&inbox));
        let mut stats = CollectorStats::default();
        let mut out = Snapshot::new();
        lock(&inbox).info = Some(Arc::new(StreamInfo::default()));
        let mut w = prof_core::format::BlockWriter::new();
        let mut empty = |stream| {
            w.begin(Vec::new(), stream, 0, 0);
            w.finish()
        };
        let mut data = Vec::new();
        proto::push_block(&mut data, &empty(1));
        receive_blocks(&mut lock(&inbox), proto::DATA, proto::FLAG_FLUSH_END, &data);
        source.take(&mut out, &mut stats);
        assert!(out.whole_flush);
        receive_blocks(&mut lock(&inbox), proto::DEFS, 0, &empty(0));
        source.take(&mut out, &mut stats);
        assert_eq!(out.blocks.len(), 1);
        assert!(!out.whole_flush);
    }

    /// Слив продюсера из блоков `(поток, байты)`.
    fn flush_of(blocks: Vec<(u32, Vec<u8>)>) -> Snapshot {
        let mut snap = Snapshot::new();
        snap.blocks = blocks
            .into_iter()
            .map(|(stream_id, bytes)| WireBlock {
                stream_id,
                bytes,
                meta: BlockMeta::default(),
            })
            .collect();
        snap
    }

    /// Пар выделение/освобождение в блоке потоков-«наполнителей»: блок —
    /// больше половины сообщения `DATA`.
    const PAIRS: u64 = 1_700;

    /// Блок потока `thread` (в `w` уже начат) — пары выделение/освобождение
    /// своих адресов от `t0`: больше половины сообщения `DATA`.
    fn fill(w: &mut prof_core::format::BlockWriter, thread: u32, t0: u64) {
        let base = u64::from(thread) << 32;
        for k in 0..PAIRS {
            let t = t0 + 100 + k * 150;
            w.mem_alloc(
                t,
                &prof_core::format::AllocRecord {
                    ptr: base + k * 64,
                    size: 64,
                    align: 8,
                    ..prof_core::format::AllocRecord::default()
                },
            );
            w.mem_free(t + 100, base + k * 64, 0, 0);
        }
    }

    /// Блок — на своё сообщение `DATA`.
    fn big(bytes: Vec<u8>) -> Vec<u8> {
        assert!(
            bytes.len() > proto::MAX_PAYLOAD / 2
                && bytes.len() <= prof_core::format::MAX_BLOCK_BYTES,
            "{}",
            bytes.len()
        );
        bytes
    }

    /// Сливы сценария: освобождающий поток зарегистрирован первым — его
    /// блок в сливе **раньше** блока выделяющего (кольца — в порядке
    /// регистрации); освобождения — сразу за выделением на другом потоке,
    /// адреса переиспользуются. Блоки потоков, кроме выделяющего, — каждый
    /// на своё сообщение `DATA`: слив идёт 4 сообщениями, выделения — в
    /// последнем.
    fn cross_thread_flushes() -> Vec<Snapshot> {
        use prof_core::format::{AllocRecord, BlockWriter};
        let alloc = |ptr: u64| AllocRecord {
            ptr,
            size: 64,
            align: 8,
            ..AllocRecord::default()
        };
        let mut w = BlockWriter::new();
        let mut seq = [0u64; 6];
        let mut begin = |w: &mut BlockWriter, thread: u32| {
            w.begin(Vec::new(), thread, seq[thread as usize], 0);
            seq[thread as usize] += 1;
        };
        let mut flushes = Vec::new();
        for f in 0..3u64 {
            let t0 = 1_000_000 + f * 1_000_000;
            let mut blocks = Vec::new();
            // Поток 2 — освобождающий: адреса потока 1, выделенные чуть
            // раньше (0x1000 — дважды: адрес переиспользован).
            begin(&mut w, 2);
            w.mem_free(t0 + 20, 0x1000, 0, 0);
            w.mem_free(t0 + 40, 0x2000, 0, 0);
            w.mem_free(t0 + 60, 0x1000, 0, 0);
            fill(&mut w, 2, t0);
            w.mem_alloc(t0 + 900_000, &alloc(0x9000));
            w.mem_free(t0 + 900_010, 0x9000, 0, 0);
            blocks.push((2, big(w.finish())));
            // Потоки 3–5: свои пары выделение/освобождение.
            for th in 3..=5u32 {
                begin(&mut w, th);
                fill(&mut w, th, t0);
                blocks.push((th, big(w.finish())));
            }
            // Поток 1 — выделяющий, последним в сливе.
            begin(&mut w, 1);
            w.mem_alloc(t0 + 10, &alloc(0x1000));
            w.mem_alloc(t0 + 30, &alloc(0x2000));
            w.mem_alloc(t0 + 50, &alloc(0x1000));
            blocks.push((1, w.finish()));
            flushes.push(flush_of(blocks));
        }
        flushes
    }

    /// Принять сообщения `DATA` через входящий слив сессии, отдавая приёму
    /// каждое **отдельно** (приём успевает между сообщениями одного слива —
    /// худший случай нарезки). `honor_flag == false` — вьюер, считающий
    /// целым сливом любую выдачу (без `FLAG_FLUSH_END`).
    fn ingest_messages(payloads: &[(u8, Vec<u8>)], honor_flag: bool) -> prof_core::Capture {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let mut source = InboxSource(Arc::clone(&inbox));
        let mut stats = CollectorStats::default();
        let mut snap = Snapshot::new();
        let mut capture = prof_core::Capture::new();
        lock(&inbox).info = Some(Arc::new(StreamInfo::default()));
        for (flags, payload) in payloads {
            let (dropped, _) = receive_blocks(&mut lock(&inbox), proto::DATA, *flags, payload);
            assert_eq!(dropped, 0);
            source.take(&mut snap, &mut stats);
            if !honor_flag {
                snap.whole_flush = true;
            }
            capture.ingest(&snap);
        }
        capture
    }

    /// Граница целых сливов (`FLAG_FLUSH_END`) в сквозном пути
    /// «продюсер → сообщения → входящий слив → приём»: слив, разбитый на
    /// несколько сообщений, освобождение блока потока A потоком B в
    /// сообщении **раньше** выделения, переиспользование адресов, выдачи
    /// режутся между сообщениями одного слива. С флагом — ни сирот, ни
    /// потерянных освобождений, ни ложных утечек. Вьюер, считающий целым
    /// сливом любую выдачу, на том же входе ошибается (проверка, что
    /// сценарий ловит ошибку, ради которой флаг сделан).
    #[test]
    fn flush_split_across_messages_is_whole_only_at_flush_end() {
        let payloads = data_payloads(&cross_thread_flushes());
        let ends = payloads
            .iter()
            .filter(|(f, _)| f & proto::FLAG_FLUSH_END != 0)
            .count();
        assert_eq!(ends, 3, "флаг — на последнем сообщении каждого слива");
        assert_eq!(payloads.len(), 12, "слив — 4 сообщения");

        let summary = |c: &prof_core::Capture| {
            let m = c.mem();
            let i = m.integrity();
            (
                i.unknown_frees + i.pre_start_frees,
                i.missed_frees,
                m.live_len(),
                m.totals().allocs,
                m.totals().frees,
            )
        };
        let pairs = 3 * (3 + 4 * PAIRS + 1);
        let good = ingest_messages(&payloads, true);
        assert_eq!(good.mem().pending_len(), 0, "граница целого слива");
        assert_eq!(
            summary(&good),
            (0, 0, 0, pairs, pairs),
            "{:?}",
            good.mem().integrity()
        );

        let bad = ingest_messages(&payloads, false);
        let (orphans, missed, live, ..) = summary(&bad);
        assert!(
            orphans > 0 && live > 0,
            "без флага: сироты {orphans}, потерянные {missed}, живые {live} — \
             сценарий должен ловить неверную границу слива"
        );
    }
}
