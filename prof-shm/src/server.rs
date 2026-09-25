//! Сервер во вьюере: лобби, сессии, живые истории (SPEC §7.2, §7.6).
//!
//! [`ShmServer::start`] поднимает лобби xshm (`DispatchServer`) и взводит
//! маяк: продюсеры, спящие на нём, просыпаются и подключаются. Каждое
//! приложение — [`Session`] со своей живой историей
//! ([`prof_core::LiveCapture`]): сообщения из канала складываются во
//! входящий слив и будят поток приёма сессии (всё по событиям; UI читает
//! опубликованные снимки и получает событие публикации). Процесс вышел
//! штатно — [`SessionStatus::Exited`], умер — [`SessionStatus::Crashed`]
//! (xshm замечает за 1–4 мс): история остаётся для анализа и сохранения.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Instant;

use prof_core::format::{BlockMeta, BlockReader, StreamInfo};
use prof_core::{CollectorStats, LiveCapture, LiveSource, LiveWaker, Snapshot, WireBlock};
use xshm::{
    Beacon, ClientRegistration, DisconnectReason, DispatchHandler, DispatchOptions, DispatchServer,
    ShmError,
};

use crate::proto::{self, Control, Header};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Состояние сессии.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SessionStatus {
    /// Канал поднят, идёт передача.
    Streaming,
    /// Приложение отключилось штатно.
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
    /// Пропущено сообщений (разрыв номера — потеря в транспорте).
    pub lost_messages: u64,
    /// История продюсера передана, дальше — живые данные.
    pub backlog_done: bool,
    /// Отправлено команд.
    pub controls: u64,
}

/// Входящий слив сессии.
#[derive(Default)]
struct Inbox {
    snapshot: Snapshot,
    info: Option<Arc<StreamInfo>>,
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
        into.info = info;
    }
}

/// Приложение, подключённое к вьюеру.
pub struct Session {
    id: u32,
    pid: u32,
    name: String,
    started: Instant,
    status: AtomicU8,
    live: LiveCapture,
    inbox: Arc<Mutex<Inbox>>,
    waker: LiveWaker,
    stats: Mutex<SessionStats>,
    expected_seq: Mutex<Option<u32>>,
    server: Weak<DispatchServer>,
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

    /// Отправить команду приложению (управление записью).
    ///
    /// # Errors
    ///
    /// Сессия уже не подключена, очередь канала полна.
    pub fn send_control(&self, control: Control) -> Result<(), ShmError> {
        let server = self.server.upgrade().ok_or(ShmError::NotConnected)?;
        if self.status() != SessionStatus::Streaming {
            return Err(ShmError::NotConnected);
        }
        let mut msg = Vec::with_capacity(proto::HEADER + 16);
        Header {
            ty: proto::CONTROL,
            flags: 0,
            seq: self.out_seq.fetch_add(1, Ordering::Relaxed),
        }
        .write(&mut msg);
        control.encode(&mut msg);
        server.try_send_to(self.id, &msg)?;
        lock(&self.stats).controls += 1;
        Ok(())
    }

    fn set_status(&self, status: SessionStatus) {
        let v = match status {
            SessionStatus::Streaming => 0,
            SessionStatus::Exited => 1,
            SessionStatus::Crashed => 2,
        };
        self.status.store(v, Ordering::Release);
    }

    /// Сообщение канала → входящий слив.
    fn receive(&self, data: &[u8]) {
        let Some((h, payload)) = Header::parse(data) else {
            return;
        };
        {
            let mut st = lock(&self.stats);
            st.messages += 1;
            st.bytes += data.len() as u64;
            let mut expected = lock(&self.expected_seq);
            if let Some(e) = *expected
                && h.seq > e
            {
                st.lost_messages += u64::from(h.seq - e);
            }
            *expected = Some(h.seq.wrapping_add(1));
        }
        let mut wake = false;
        match h.ty {
            proto::HELLO => {
                if let Ok((info, _)) = StreamInfo::decode(payload) {
                    lock(&self.inbox).info = Some(Arc::new(info));
                    wake = true;
                }
            }
            proto::DEFS => {
                push(&mut lock(&self.inbox).snapshot, payload);
                wake = true;
            }
            proto::DATA => {
                let mut inbox = lock(&self.inbox);
                for block in proto::blocks(payload) {
                    push(&mut inbox.snapshot, block);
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
    }
}

/// Блок во входящий слив.
fn push(snapshot: &mut Snapshot, block: &[u8]) {
    let Ok(reader) = BlockReader::new(block) else {
        return;
    };
    snapshot.blocks.push(WireBlock {
        stream_id: reader.header().stream_id,
        bytes: block.to_vec(),
        meta: BlockMeta::default(),
    });
}

/// Общее состояние сервера и обработчика лобби.
struct Shared {
    sessions: Mutex<Vec<Arc<Session>>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    server: OnceLock<Weak<DispatchServer>>,
}

impl Shared {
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
}

struct Handler(Arc<Shared>);

impl DispatchHandler for Handler {
    fn on_client_connect(&self, client_id: u32, info: &ClientRegistration) {
        if info.revision != proto::PROTO_REV {
            // Чужая версия протокола: не принимать.
            if let Some(server) = self.0.server.get().and_then(Weak::upgrade) {
                let _ = server.disconnect_client(client_id);
            }
            return;
        }
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let waker = LiveCapture::waker();
        let Ok(live) = LiveCapture::new(Box::new(InboxSource(Arc::clone(&inbox))), &waker) else {
            return;
        };
        let session = Arc::new(Session {
            id: client_id,
            pid: info.pid,
            name: info.name.clone(),
            started: Instant::now(),
            status: AtomicU8::new(0),
            live,
            inbox,
            waker,
            stats: Mutex::new(SessionStats::default()),
            expected_seq: Mutex::new(None),
            server: self.0.server.get().cloned().unwrap_or_default(),
            out_seq: AtomicU32::new(0),
        });
        lock(&self.0.sessions).push(session);
        self.0.changed();
    }

    fn on_client_disconnect(&self, client_id: u32) {
        self.on_client_disconnect_reason(client_id, DisconnectReason::Graceful);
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
        if let Some(s) = self.0.session(client_id) {
            s.receive(data);
        }
    }
}

/// Сервер вьюера (см. модуль).
pub struct ShmServer {
    dispatch: Arc<DispatchServer>,
    beacon: Beacon,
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
    /// Поднять лобби `lobby` и взвести маяк (ждущие продюсеры проснутся).
    ///
    /// # Errors
    ///
    /// Лобби с этим именем уже занято другим вьюером, ошибка ОС.
    pub fn start(lobby: &str) -> Result<Self, ShmError> {
        let shared = Arc::new(Shared {
            sessions: Mutex::new(Vec::new()),
            on_change: Mutex::new(None),
            server: OnceLock::new(),
        });
        let dispatch = DispatchServer::start(
            lobby,
            Arc::new(Handler(Arc::clone(&shared))),
            DispatchOptions::default(),
        )?;
        let _ = shared.server.set(Arc::downgrade(&dispatch));
        let beacon = Beacon::open(lobby)?;
        beacon.raise()?;
        Ok(Self {
            dispatch,
            beacon,
            shared,
            lobby: lobby.to_owned(),
        })
    }

    /// Имя лобби.
    #[must_use]
    pub fn lobby(&self) -> &str {
        &self.lobby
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
    /// отпустят все держатели `Arc`).
    pub fn remove_session(&self, id: u32) {
        lock(&self.shared.sessions)
            .retain(|s| s.id != id || s.status() == SessionStatus::Streaming);
        self.shared.changed();
    }

    /// Событие «список сессий или их состояние изменились» (из потоков
    /// xshm; UI заказывает кадр). `None` — снять.
    pub fn set_on_change(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.on_change) = hook;
    }
}

impl Drop for ShmServer {
    fn drop(&mut self) {
        let _ = self.beacon.lower();
        self.dispatch.stop();
    }
}
