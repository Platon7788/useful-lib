//! Блокировки в истории (SPEC §5.5): удержания и ожидания по экземплярам.
//!
//! Записи `LockWait` / `LockObtain` / `LockRelease` / `LockMark`
//! (`prof_core::sync`) складываются в [`LockTrack`] на пару «колсайт
//! создания + экземпляр»: удержания ([`LockHold`], с тем, сколько поток
//! перед этим ждал) и ожидания ([`LockWaitSpan`], с местом захвата и
//! потоком, который держал блокировку, когда ожидание началось). Без
//! конкуренции ожиданий нет вовсе — производитель пишет их только тогда.

use crate::location::LocationId;

use super::FastMap;
use super::lane::OPEN;

/// Экземпляр блокировки.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LockKey {
    /// Колсайт создания (имя блокировки).
    pub lock: LocationId,
    /// Номер экземпляра (блокировки одного места различаются им).
    pub instance: u32,
}

/// Удержание блокировки.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LockHold {
    /// Поток.
    pub thread_id: u32,
    /// Захват, нс.
    pub start_ns: u64,
    /// Отпускание, нс ([`OPEN`] — ещё держит).
    pub end_ns: u64,
    /// Разделяемо (`RwLock::read`).
    pub shared: bool,
    /// Сколько поток ждал перед захватом, нс (0 — без конкуренции).
    pub waited_ns: u64,
}

impl LockHold {
    /// Длительность; открытое — до `now_ns`.
    #[must_use]
    pub fn duration_or(&self, now_ns: u64) -> u64 {
        let end = if self.end_ns == OPEN {
            now_ns
        } else {
            self.end_ns
        };
        end.saturating_sub(self.start_ns)
    }
}

/// Ожидание блокировки (конкуренция).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LockWaitSpan {
    /// Ждавший поток.
    pub thread_id: u32,
    /// Начало ожидания, нс.
    pub start_ns: u64,
    /// Захват, нс.
    pub end_ns: u64,
    /// Место захвата (колсайт кода, который ждал).
    pub site: Option<LocationId>,
    /// Поток, державший блокировку исключительно в начале ожидания.
    pub holder: Option<u32>,
}

impl LockWaitSpan {
    /// Длительность ожидания, нс.
    #[must_use]
    pub const fn duration(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }
}

/// История одного экземпляра блокировки.
#[derive(Clone, Debug)]
pub struct LockTrack {
    key: LockKey,
    holds: Vec<LockHold>,
    waits: Vec<LockWaitSpan>,
}

impl LockTrack {
    /// Экземпляр.
    #[must_use]
    pub fn key(&self) -> LockKey {
        self.key
    }

    /// Удержания по времени захвата.
    #[must_use]
    pub fn holds(&self) -> &[LockHold] {
        &self.holds
    }

    /// Ожидания по времени захвата.
    #[must_use]
    pub fn waits(&self) -> &[LockWaitSpan] {
        &self.waits
    }

    /// Исключительный держатель в момент `t` (последний захват до `t`,
    /// ещё не отпущенный к `t`).
    fn exclusive_holder(&self, t: u64) -> Option<u32> {
        self.holds
            .iter()
            .rev()
            .take(64)
            .find(|h| !h.shared && h.start_ns <= t && (h.end_ns == OPEN || h.end_ns > t))
            .map(|h| h.thread_id)
    }
}

/// Блокировки истории.
#[derive(Clone, Debug, Default)]
pub(super) struct Locks {
    tracks: Vec<LockTrack>,
    index: FastMap<LockKey, usize>,
    /// Начатые ожидания: `(поток, экземпляр)` → (начало, место).
    waiting: FastMap<(u32, LockKey), (u64, Option<LocationId>)>,
}

impl Locks {
    fn track(&mut self, key: LockKey) -> &mut LockTrack {
        let i = *self.index.entry(key).or_insert_with(|| {
            self.tracks.push(LockTrack {
                key,
                holds: Vec::new(),
                waits: Vec::new(),
            });
            self.tracks.len() - 1
        });
        &mut self.tracks[i]
    }

    pub(super) fn wait(&mut self, thread: u32, key: LockKey, t: u64) {
        self.waiting.insert((thread, key), (t, None));
    }

    pub(super) fn mark(&mut self, thread: u32, key: LockKey, site: LocationId) {
        if let Some(w) = self.waiting.get_mut(&(thread, key)) {
            w.1 = Some(site);
        }
    }

    pub(super) fn obtain(&mut self, thread: u32, key: LockKey, t: u64, shared: bool) {
        let waited = self.waiting.remove(&(thread, key));
        let track = self.track(key);
        let mut waited_ns = 0;
        if let Some((start, site)) = waited {
            let start = start.min(t);
            waited_ns = t - start;
            let holder = track.exclusive_holder(start).filter(|&h| h != thread);
            track.waits.push(LockWaitSpan {
                thread_id: thread,
                start_ns: start,
                end_ns: t,
                site,
                holder,
            });
        }
        track.holds.push(LockHold {
            thread_id: thread,
            start_ns: t,
            end_ns: OPEN,
            shared,
            waited_ns,
        });
    }

    pub(super) fn release(&mut self, thread: u32, key: LockKey, t: u64) {
        let Some(&i) = self.index.get(&key) else {
            return;
        };
        if let Some(h) = self.tracks[i]
            .holds
            .iter_mut()
            .rev()
            .find(|h| h.thread_id == thread && h.end_ns == OPEN)
        {
            h.end_ns = t.max(h.start_ns);
        }
    }

    pub(super) fn tracks(&self) -> &[LockTrack] {
        &self.tracks
    }

    /// Удержание: удалить закончившееся до `cut_ns` (открытые остаются).
    pub(super) fn retain_since(&mut self, cut_ns: u64) {
        for t in &mut self.tracks {
            t.holds.retain(|h| h.end_ns == OPEN || h.end_ns >= cut_ns);
            t.waits.retain(|w| w.end_ns >= cut_ns);
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.tracks
            .iter()
            .map(|t| {
                t.holds.capacity() * std::mem::size_of::<LockHold>()
                    + t.waits.capacity() * std::mem::size_of::<LockWaitSpan>()
            })
            .sum::<usize>()
            + self.tracks.capacity() * std::mem::size_of::<LockTrack>()
    }
}
