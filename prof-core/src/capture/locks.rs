//! Блокировки в истории (SPEC §5.5): удержания и ожидания по экземплярам.
//!
//! Записи `LockWait` / `LockObtain` / `LockRelease` / `LockMark`
//! (`prof_core::sync`) складываются в [`LockTrack`] на пару «колсайт
//! создания + экземпляр»: удержания ([`LockHold`], с тем, сколько поток
//! перед этим ждал) и ожидания ([`LockWaitSpan`], с местом захвата и
//! потоком, из-за которого ждали). Без конкуренции ожиданий нет вовсе —
//! производитель пишет их только тогда.
//!
//! Слив приходит блоками поток за потоком, а не по времени: удержания и
//! ожидания вставляются по началу (обычно в конец), держатель ожидания
//! уточняется, когда события держателя приняты позже ожидания
//! ([`Locks::settle`] в конце каждой порции слива). Потеря событий потока
//! (разрыв `seq`, `dropped_before`, `Gap`, выход потока, пауза живой
//! истории) закрывает его открытые удержания с пометкой
//! [`LockHold::lost_end`] — «призрачных» держателей не остаётся.
//!
//! # Идущие ожидания
//!
//! Ожидание видно сразу с «ждёт», а не только после «захвачена»: пока
//! захвата нет, оно **идёт** (`end_ns` = [`OPEN`],
//! [`LockWaitSpan::is_ongoing`]) — в [`LockTrack::ongoing_waits`], в
//! индексе потока ([`ThreadWaits`]) и в отчёте. При взаимоблокировке
//! полоса ожиданий и отчёт показывают, кто кого ждёт. Отмена ожидания
//! (захват не состоялся — паника `lock`, место захвата с колсайтом 0) и
//! потеря событий потока убирают его.
//!
//! # Удержания: классы длительности
//!
//! Запросы по окну и срез истории опираются на префиксный максимум концов
//! (отсортировано по началу — первый, кто мог дожить до момента, ищется
//! двоичным поиском). Одно открытое или очень долгое удержание подняло бы
//! этот максимум до конца истории: срез перестал бы срезать, запросы —
//! искать. Поэтому:
//!
//! * открытые удержания (и закрытые потерей, ждущие продления) — в
//!   отдельном малом списке (их не больше, чем пар «поток, экземпляр»);
//! * закрытые — по классам длительности (< 128 нс, дальше — ×8 на класс):
//!   у каждого класса свой префиксный максимум, и он опережает настоящие
//!   концы не больше чем на длительность класса. Лишних элементов на
//!   запрос — `O(конкурентность × 8)` на класс, а не `O(n)`; срез
//!   отстаёт не дальше длительности класса.
//!
//! Запросы ([`LockTrack::holds_in`]) сливают классы и малый список по
//! началу.
//!
//! # Уточнение держателя без временного окна
//!
//! Держатель — вывод из принятого, а принято не всё: открытое удержание
//! могло быть давно отпущено (его «отпущена» и захват настоящего
//! держателя ещё в кольцах), первый захвативший после начала — не первым.
//! Поэтому держатель пересчитывается с каждым новым захватом, «отпущена»
//! и потерей на экземпляре, пока не случится одно из:
//!
//! * начало ожидания покрыто закрытым исключительным удержанием, и
//!   открытых среди покрывающих нет — другого держателя быть не может;
//! * рубеж приёма прошёл начало и дошёл до конца ожидания: всё, от чего
//!   зависит держатель (захваты и «отпущена» до конца ожидания), принято.
//!   Рубеж ставит [`super::Capture`]: по целым сливам, а при приёме
//!   отдельными блоками — наименьший последний момент живых потоков;
//!   молчащий поток рубеж не держит;
//! * список переполнен ([`MAX_PENDING`]): у самых старых держатель —
//!   «неизвестен».
//!
//! Ответ даёт одна функция, [`LockTrack::judge`]: назван только тот, про
//! кого показано, что за промежуток, на котором стоит ответ, ничего не
//! потеряно; иначе держатель «неизвестен». Лишнее «неизвестен» допустимо,
//! чужой поток — нет.
//!
//! Держатели идущих ожиданий пересчитываются так же.
//!
//! Загрузка файла ([`Locks::begin_bulk`]) не уточняет по блокам: файл
//! идёт поток за потоком, и рубежа нет. Все ожидания уточняются одним
//! проходом в конце загрузки ([`Locks::end_bulk`]), `O(W log n)`.
//!
//! # Снимки
//!
//! Удержания и ожидания — кусочные хранилища, экземпляр и индекс потока —
//! ячейки «своё или общее со снимком» ([`super::cow::CowCell`]):
//! [`Locks::share`] (из [`super::Capture::snapshot`]) делает их общими без
//! копии, первое изменение после — своими (копия только открытых частей
//! хранилищ), дальше приём пишет без атомарных проверок. Экземпляры без
//! новых событий снимок не копирует вовсе.

use std::collections::VecDeque;
use std::ops::Range;

use crate::callstack::CallstackId;
use crate::location::LocationId;

use super::chunked::{ChunkIter, ChunkSlice, ChunkedVec};
use super::cow::CowCell;
use super::lane::OPEN;
use super::{FastMap, TimeRange};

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
    /// Конец неизвестен: события потока потеряны (или поток вышел, не
    /// отпустив), удержание закрыто последним известным моментом.
    /// Пришедшее потом «отпущена» того же потока продлевает его.
    pub lost_end: bool,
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
    /// Захват, нс ([`OPEN`] — ожидание идёт, [`LockWaitSpan::is_ongoing`]).
    pub end_ns: u64,
    /// Место захвата (колсайт кода, который ждал).
    pub site: Option<LocationId>,
    /// Поток, из-за которого ждали: исключительный держатель в начале
    /// ожидания; если блокировку держали читатели (`RwLock::read`) — тот
    /// из них, кто отпустил последним; если в начале ожидания держателя
    /// не видно (захват держателя записан на миг позже) — первый
    /// захвативший за время ожидания. `None` — держатель неизвестен.
    ///
    /// У только что законченного ожидания имя может появиться на следующем
    /// сливе: пока «отпущена» держателя не пришла, он не назван. Опоздай
    /// она больше чем на два слива, живой приём так и оставит `None`, а
    /// файл этой истории держателя назовёт.
    pub holder: Option<u32>,
    /// Сколько удержаний (других потоков) было в начале ожидания: 1 —
    /// исключительное, больше — читатели; 0 — держатель найден после
    /// начала или неизвестен. После потерь — сколько видно по принятому.
    pub holders: u32,
    /// Стек места ожидания (`LockWait` с `callstack_id`, фаза 5b;
    /// [`CallstackId::NONE`] — без стека). Адреса —
    /// [`crate::Capture::callstack`].
    pub callstack: CallstackId,
    /// На чём держится ответ [`Self::holder`].
    pub(crate) proof: Proof,
}

/// Кем оказался держатель ожидания.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Held {
    /// Держателя не видно.
    #[default]
    Unseen,
    /// Исключительный держатель в начале ожидания.
    Writer,
    /// Читатель, отпустивший последним.
    Reader,
    /// Догадка: первый захвативший после начала.
    Next,
}

/// Основание ответа о держателе: пока за промежуток, на котором оно стоит,
/// не узнали о потерях, ответ верен — искать удержания заново не нужно, а
/// после среза истории и не по чему.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Proof {
    held: Held,
    /// Последний момент не позже начала ожидания, когда известны все
    /// держатели: исключительный захват (0 — такого не видно).
    since_ns: u64,
}

impl LockWaitSpan {
    /// Длительность ожидания, нс (у идущего — до [`OPEN`]; см.
    /// [`LockWaitSpan::duration_or`]).
    #[must_use]
    pub const fn duration(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Длительность; идущее — до `now_ns`.
    #[must_use]
    pub fn duration_or(&self, now_ns: u64) -> u64 {
        let end = if self.end_ns == OPEN {
            now_ns
        } else {
            self.end_ns
        };
        end.saturating_sub(self.start_ns)
    }

    /// Ожидание идёт: «ждёт» записано, «захвачена» — ещё нет.
    #[must_use]
    pub const fn is_ongoing(&self) -> bool {
        self.end_ns == OPEN
    }
}

/// Ожидание в индексе по потоку ([`super::Capture::thread_waits`]):
/// время и экземпляр. Устойчивая ссылка на полную запись
/// ([`LockWaitSpan`]) — `(key, поток, start_ns)`:
/// [`super::Capture::lock_track`] и [`LockTrack::find_wait`] (индексы в
/// треке сдвигаются при удержании истории и вставках); идущее —
/// [`LockTrack::find_ongoing`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ThreadWait {
    /// Начало ожидания, нс.
    pub start_ns: u64,
    /// Захват, нс ([`OPEN`] — ожидание идёт).
    pub end_ns: u64,
    /// Экземпляр блокировки.
    pub key: LockKey,
}

impl ThreadWait {
    /// Длительность ожидания, нс (у идущего — до [`OPEN`]).
    #[must_use]
    pub const fn duration(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Ожидание идёт (захвата ещё нет).
    #[must_use]
    pub const fn is_ongoing(&self) -> bool {
        self.end_ns == OPEN
    }
}

// ── Индекс «лучшего» ожидания ───────────────────────────────────────────

/// Подкусок индекса представителей, элементов (степень двойки).
const BEST_SUB_BITS: u32 = 6;
/// Кусок индекса представителей, элементов (степень двойки).
const BEST_CHUNK_BITS: u32 = 10;

/// Кандидат в представители: длительность и абсолютный номер ожидания.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct Best {
    dur: u64,
    at: u64,
}

impl Best {
    /// Лучший из двух: дольше, при равенстве — раньше.
    fn better(self, other: Self) -> Self {
        if other.dur > self.dur || (other.dur == self.dur && other.at < self.at) {
            other
        } else {
            self
        }
    }
}

fn best_of(a: Option<Best>, b: Option<Best>) -> Option<Best> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.better(y)),
        (x, y) => x.or(y),
    }
}

/// Самое долгое ожидание на любом отрезке индекса потока — точно, без
/// прохода по отрезку.
///
/// Номера — абсолютные (от первого ожидания потока за жизнь истории), так
/// что срез начала не сдвигает ни подкуски, ни куски: «лучшее» на
/// подкусок (64) и на завершённый кусок (1024) и sparse table над кусками
/// (уровень `k` — лучшее на `2^k` кусков подряд). Приём в конец — `O(1)`
/// амортизированно (завершённый кусок добавляет по записи на уровень,
/// `O(log C)`); срез начала выбрасывает записи ушедших целиком частей;
/// вставка в середину пересчитывает хвост. Запрос — ≤ 63 + 15 элементов и
/// подкусков с каждого края и две записи таблицы. Хранилища кусочные:
/// снимок делит всё, кроме открытых частей.
#[derive(Clone, Debug, Default)]
struct BestIndex {
    /// Лучшее по подкускам, начиная с подкуска `sub_base`.
    sub: ChunkedVec<Best>,
    sub_base: u64,
    /// Уровни sparse table по завершённым кускам, начиная с куска
    /// `chunk_base` (уровень 0 — сами куски).
    levels: Vec<ChunkedVec<Best>>,
    chunk_base: u64,
}

impl BestIndex {
    /// Добавить ожидание номер `a` (следующий по порядку) длительностью
    /// `dur`.
    fn push(&mut self, a: u64, dur: u64) {
        let b = Best { dur, at: a };
        let s = a >> BEST_SUB_BITS;
        let expect = self.sub_base + self.sub.len() as u64;
        if self.sub.is_empty() || s >= expect {
            if !self.sub.is_empty() && s != expect {
                // Разрыв номеров (не бывает при приёме по порядку):
                // начать заново, старые подкуски — сканированием.
                self.sub.clear();
            }
            if self.sub.is_empty() {
                self.sub_base = s;
            }
            self.sub.push(b);
        } else if let Some(last) = self.sub.last_mut() {
            *last = last.better(b);
        }
        if a & ((1 << BEST_CHUNK_BITS) - 1) == (1 << BEST_CHUNK_BITS) - 1 {
            self.close_chunk(a >> BEST_CHUNK_BITS);
        }
    }

    /// Кусок `c` завершён: его лучшее — в таблицу.
    fn close_chunk(&mut self, c: u64) {
        let per = 1u64 << (BEST_CHUNK_BITS - BEST_SUB_BITS);
        let mut best = None;
        for s in c * per..(c + 1) * per {
            best = best_of(best, self.sub_at(s));
        }
        let best = best.unwrap_or_default();
        let fresh = self.levels.first().is_none_or(ChunkedVec::is_empty);
        if fresh || c != self.chunk_base + self.levels[0].len() as u64 {
            self.levels.clear();
            self.levels.push(ChunkedVec::default());
            self.chunk_base = c;
        }
        self.levels[0].push(best);
        let n = self.levels[0].len();
        let mut k = 1;
        while (1usize << k) <= n {
            let half = 1usize << (k - 1);
            let i = n - (1usize << k);
            let (Some(&x), Some(&y)) =
                (self.levels[k - 1].get(i), self.levels[k - 1].get(i + half))
            else {
                break;
            };
            if self.levels.len() == k {
                self.levels.push(ChunkedVec::default());
            }
            self.levels[k].push(x.better(y));
            k += 1;
        }
    }

    fn sub_at(&self, s: u64) -> Option<Best> {
        s.checked_sub(self.sub_base)
            .and_then(|i| self.sub.get(usize::try_from(i).ok()?))
            .copied()
    }

    /// Лучшее на завершённых кусках `[c0, c1)`; `None` — куска нет в
    /// таблице.
    fn chunks(&self, c0: u64, c1: u64) -> Option<Best> {
        let r0 = usize::try_from(c0.checked_sub(self.chunk_base)?).ok()?;
        let r1 = usize::try_from(c1.checked_sub(self.chunk_base)?).ok()?;
        if r1 <= r0 || r1 > self.levels.first()?.len() {
            return None;
        }
        let k = (usize::BITS - 1 - (r1 - r0).leading_zeros()) as usize;
        let level = self.levels.get(k)?;
        let a = *level.get(r0)?;
        let b = *level.get(r1 - (1 << k))?;
        Some(a.better(b))
    }

    /// Срез начала: первое оставшееся ожидание теперь `new_base`.
    fn drain(&mut self, new_base: u64) {
        let s = new_base >> BEST_SUB_BITS;
        if s > self.sub_base {
            let d = usize::try_from(s - self.sub_base).unwrap_or(usize::MAX);
            self.sub.drain_front(d);
            self.sub_base = s;
        }
        let c = new_base >> BEST_CHUNK_BITS;
        if c > self.chunk_base {
            let d = usize::try_from(c - self.chunk_base).unwrap_or(usize::MAX);
            for level in &mut self.levels {
                level.drain_front(d);
            }
            self.chunk_base = c;
        }
    }

    /// Пересчитать всё с ожидания номер `from` (вставка в середину):
    /// `waits` — ожидания с номера `base`.
    fn rebuild_from(&mut self, from: u64, waits: ChunkSlice<'_, ThreadWait>, base: u64) {
        let s = from >> BEST_SUB_BITS;
        if s <= self.sub_base {
            self.sub.clear();
            self.sub_base = s;
        } else {
            self.sub
                .truncate(usize::try_from(s - self.sub_base).unwrap_or(usize::MAX));
        }
        let c = from >> BEST_CHUNK_BITS;
        if c <= self.chunk_base {
            self.levels.clear();
            self.chunk_base = c;
        } else {
            let r = usize::try_from(c - self.chunk_base).unwrap_or(usize::MAX);
            for (k, level) in self.levels.iter_mut().enumerate() {
                level.truncate((r + 1).saturating_sub(1 << k));
            }
        }
        let start = (s << BEST_SUB_BITS).max(base);
        let skip = usize::try_from(start - base).unwrap_or(usize::MAX);
        for (i, w) in waits.tail(skip).iter().enumerate() {
            self.push(start + i as u64, w.duration());
        }
    }

    /// Самое долгое среди ожиданий `[from, to)` (индексы в `waits`,
    /// первое — номер `base`). Индекс.
    fn longest(
        &self,
        waits: ChunkSlice<'_, ThreadWait>,
        base: u64,
        from: usize,
        to: usize,
    ) -> Option<usize> {
        let to = to.min(waits.len());
        if from >= to {
            return None;
        }
        let (lo, hi) = (base + from as u64, base + to as u64);
        let elem = |a: u64| {
            waits.get(usize::try_from(a - base).ok()?).map(|w| Best {
                dur: w.duration(),
                at: a,
            })
        };
        let sub_w = 1u64 << BEST_SUB_BITS;
        let chunk_mask = (1u64 << BEST_CHUNK_BITS) - 1;
        let sub_or_scan = |s: u64| {
            self.sub_at(s)
                .or_else(|| (s * sub_w..(s + 1) * sub_w).fold(None, |b, a| best_of(b, elem(a))))
        };
        let mut best = None;
        let mut a = lo;
        while a < hi && a & (sub_w - 1) != 0 {
            best = best_of(best, elem(a));
            a += 1;
        }
        while a + sub_w <= hi && a & chunk_mask != 0 {
            best = best_of(best, sub_or_scan(a >> BEST_SUB_BITS));
            a += sub_w;
        }
        let (c0, c1) = (a >> BEST_CHUNK_BITS, hi >> BEST_CHUNK_BITS);
        if c1 > c0 {
            let whole = self.chunks(c0, c1).or_else(|| {
                let per = 1u64 << (BEST_CHUNK_BITS - BEST_SUB_BITS);
                (c0 * per..c1 * per).fold(None, |b, s| best_of(b, sub_or_scan(s)))
            });
            best = best_of(best, whole);
            a = c1 << BEST_CHUNK_BITS;
        }
        while a + sub_w <= hi {
            best = best_of(best, sub_or_scan(a >> BEST_SUB_BITS));
            a += sub_w;
        }
        while a < hi {
            best = best_of(best, elem(a));
            a += 1;
        }
        best.and_then(|b| usize::try_from(b.at - base).ok())
    }

    fn heap_bytes(&self) -> usize {
        self.sub.heap_bytes()
            + self
                .levels
                .iter()
                .map(ChunkedVec::heap_bytes)
                .sum::<usize>()
            + self.levels.capacity() * std::mem::size_of::<ChunkedVec<Best>>()
    }
}

// ── Индекс ожиданий потока ──────────────────────────────────────────────

/// Ожидания одного потока по всем блокировкам, по началу (`start_ns` не
/// убывает) — вид на индекс истории ([`super::Capture::thread_waits`]).
/// Последним может идти идущее ожидание ([`ThreadWaits::ongoing`], конец
/// [`OPEN`]): поток ждёт одну блокировку за раз, и начал он его позже
/// всех законченных.
///
/// Поток ждёт одну блокировку за раз: его ожидания не пересекаются, и
/// концы тоже монотонны. На случай испорченных данных рядом хранится
/// префиксный максимум концов ([`ThreadWaits::reach`]) — поиск по окну и
/// слияние опираются на него, а не на монотонность.
#[derive(Copy, Clone, Debug, Default)]
pub struct ThreadWaits<'a> {
    waits: ChunkSlice<'a, ThreadWait>,
    reach: ChunkSlice<'a, u64>,
    best: Option<&'a BestIndex>,
    base: u64,
    ongoing: Option<ThreadWait>,
}

impl<'a> ThreadWaits<'a> {
    /// Законченные ожидания по началу (без идущего —
    /// [`ThreadWaits::ongoing`]; индексы `0..waits().len()` совпадают с
    /// индексами [`ThreadWaits::get`]).
    #[must_use]
    pub fn waits(&self) -> ChunkSlice<'a, ThreadWait> {
        self.waits
    }

    /// Идущее ожидание потока (последнее, индекс `waits().len()`).
    #[must_use]
    pub fn ongoing(&self) -> Option<ThreadWait> {
        self.ongoing
    }

    /// Ожидание `i`: законченное или, за ними, идущее.
    #[must_use]
    pub fn get(&self, i: usize) -> Option<ThreadWait> {
        let n = self.waits.len();
        if i < n {
            self.waits.get(i).copied()
        } else if i == n {
            self.ongoing
        } else {
            None
        }
    }

    /// Сколько ожиданий (с идущим).
    #[must_use]
    pub fn len(&self) -> usize {
        self.waits.len() + usize::from(self.ongoing.is_some())
    }

    /// Ожиданий нет (и идущего тоже).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Наибольший конец среди ожиданий `0..=i` (`0` — вне диапазона;
    /// идущее — [`OPEN`]).
    #[must_use]
    pub fn reach(&self, i: usize) -> u64 {
        let n = self.waits.len();
        if i < n {
            self.reach.get(i).copied().unwrap_or(0)
        } else if i == n && self.ongoing.is_some() {
            OPEN
        } else {
            0
        }
    }

    /// Первый индекс не раньше `from`, начатый позже `bound`.
    fn upper(&self, from: usize, bound: u64) -> usize {
        let n = self.waits.len();
        if from < n {
            let k = from
                + self
                    .waits
                    .tail(from)
                    .partition_point(|w| w.start_ns <= bound);
            if k < n {
                return k;
            }
        }
        let i = from.max(n);
        if i == n && self.ongoing.is_some_and(|o| o.start_ns <= bound) {
            n + 1
        } else {
            i
        }
    }

    /// Первый индекс, чей префиксный максимум концов не раньше `t`.
    fn lower(&self, t: u64) -> usize {
        // За законченными — идущее (конец `OPEN`) или конец списка.
        self.reach.partition_point(|&r| r < t)
    }

    /// Индексы ожиданий, пересекающих `range` (конец `≥ range.start_ns`,
    /// начало `≤ range.end_ns`): непрерывный диапазон, по краям возможны
    /// лишние только в испорченных данных. `O(log n)`.
    #[must_use]
    pub fn range(&self, range: TimeRange) -> Range<usize> {
        let lo = self.lower(range.start_ns);
        lo..self.upper(lo, range.end_ns).max(lo)
    }

    /// Самое долгое ожидание среди `[from, to)` (идущее — всегда
    /// представитель: оно ещё не кончилось). Точно, `O(1)` по таблице
    /// кусков и ≤ 160 элементов с краёв.
    fn longest(&self, from: usize, to: usize) -> usize {
        let n = self.waits.len();
        if to > n && self.ongoing.is_some() {
            return n;
        }
        let to = to.min(n);
        match self.best {
            Some(best) => best.longest(self.waits, self.base, from, to),
            None => (from..to).max_by_key(|&i| {
                (
                    self.waits.get(i).map_or(0, ThreadWait::duration),
                    std::cmp::Reverse(i),
                )
            }),
        }
        .unwrap_or(from)
    }

    /// Участки ожиданий в `range`: соседние ожидания, между которыми не
    /// больше `merge_ns`, слиты в один. Обход с перескоком: участок
    /// растёт двоичным поиском последнего ожидания, начатого не позже
    /// «конец участка + `merge_ns`», поэтому шагов ([`WaitRuns::steps`])
    /// порядка `длина окна / merge_ns` (`ширина / lod_px` на таймлайне),
    /// а не числа ожиданий в окне.
    #[must_use]
    pub fn runs(&self, range: TimeRange, merge_ns: u64) -> WaitRuns<'a> {
        WaitRuns {
            waits: *self,
            range,
            merge_ns,
            next: self.lower(range.start_ns),
            steps: 0,
        }
    }
}

/// Участок полосы ожиданий потока ([`ThreadWaits::runs`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WaitRun {
    /// Первое слитое ожидание (индекс в [`ThreadWaits::get`]).
    pub from: usize,
    /// За последним слитым.
    pub to: usize,
    /// Начало первого, нс.
    pub start_ns: u64,
    /// Наибольший конец, нс ([`OPEN`] — в участке идущее ожидание).
    pub end_ns: u64,
    /// Представитель — самое долгое ожидание участка (индекс в
    /// [`ThreadWaits::get`]); идущее ожидание — всегда представитель.
    /// Точно при любом размере участка.
    pub longest: usize,
}

impl WaitRun {
    /// Сколько ожиданий слито.
    #[must_use]
    pub fn count(&self) -> usize {
        self.to - self.from
    }
}

/// Обход участков ожиданий потока ([`ThreadWaits::runs`]).
#[derive(Clone, Debug)]
pub struct WaitRuns<'a> {
    waits: ThreadWaits<'a>,
    range: TimeRange,
    merge_ns: u64,
    next: usize,
    steps: usize,
}

impl WaitRuns<'_> {
    /// Шагов обхода (двоичных поисков) с начала — счётчик для проверки
    /// `O(пикселей)`.
    #[must_use]
    pub fn steps(&self) -> usize {
        self.steps
    }
}

impl Iterator for WaitRuns<'_> {
    type Item = WaitRun;

    fn next(&mut self) -> Option<WaitRun> {
        let from = self.next;
        let first = self.waits.get(from)?;
        if first.start_ns > self.range.end_ns {
            return None;
        }
        // Начатые после конца окна не сливаются в участок: обход не выходит
        // за окно.
        let limit = self.range.end_ns;
        let mut end = first.end_ns.max(self.waits.reach(from));
        let mut to = from + 1;
        loop {
            self.steps += 1;
            let bound = end.saturating_add(self.merge_ns).min(limit);
            // Последний, начатый не позже `bound` (`to - 1` уже в участке и
            // начат не позже).
            let j = self.waits.upper(to, bound) - 1;
            let grown = end.max(self.waits.reach(j));
            to = j + 1;
            if grown == end {
                break;
            }
            end = grown;
        }
        self.next = to;
        Some(WaitRun {
            from,
            to,
            start_ns: first.start_ns,
            end_ns: end,
            longest: self.waits.longest(from, to),
        })
    }
}

/// Индекс ожиданий одного потока (общий со снимками).
#[derive(Clone, Debug, Default)]
struct ThreadWaitData {
    waits: ChunkedVec<ThreadWait>,
    /// Префиксный максимум концов.
    reach: ChunkedVec<u64>,
    /// Абсолютный номер `waits[0]` (сколько срезано с начала).
    base: u64,
    best: BestIndex,
}

/// Ожидания потока в индексе истории.
#[derive(Clone, Debug)]
struct ThreadIndex {
    thread_id: u32,
    data: CowCell<ThreadWaitData>,
    /// Идущее ожидание потока.
    ongoing: Option<ThreadWait>,
}

impl ThreadIndex {
    fn view(&self) -> ThreadWaits<'_> {
        ThreadWaits {
            waits: self.data.waits.view(),
            reach: self.data.reach.view(),
            best: Some(&self.data.best),
            base: self.data.base,
            ongoing: self.ongoing,
        }
    }

    /// Вставить по началу (обычно в конец: блоки потока идут по порядку).
    fn insert(&mut self, w: ThreadWait) {
        let at = self
            .data
            .waits
            .view()
            .partition_point(|x| x.start_ns <= w.start_ns);
        let d = self.data.get_mut();
        let append = at == d.waits.len();
        d.waits.insert(at, w);
        reach_insert(&mut d.reach, at, w.end_ns);
        let abs = d.base + at as u64;
        if append {
            d.best.push(abs, w.duration());
        } else {
            d.best.rebuild_from(abs, d.waits.view(), d.base);
        }
    }

    /// Удалить префикс, заведомо кончившийся до `cut_ns`.
    fn retain_since(&mut self, cut_ns: u64) {
        let m = self.data.reach.view().partition_point(|&r| r < cut_ns);
        if m > 0 {
            let d = self.data.get_mut();
            d.waits.drain_front(m);
            d.reach.drain_front(m);
            d.base += m as u64;
            d.best.drain(d.base);
        }
    }

    fn is_empty(&self) -> bool {
        self.data.waits.is_empty() && self.ongoing.is_none()
    }

    fn heap_bytes(&self) -> usize {
        self.data.waits.heap_bytes() + self.data.reach.heap_bytes() + self.data.best.heap_bytes()
    }
}

// ── Экземпляр ───────────────────────────────────────────────────────────

/// Сколько кандидатов в держатели смотреть на класс. Удержание класса не
/// короче восьмой части его границы, а поток держит экземпляр не чаще раза
/// зараз — покрыть момент может не больше девяти удержаний на поток:
/// предел достигают сотни потоков или часы, не различающие удержания.
/// Тогда держатель неизвестен.
const HOLDER_SCAN: usize = 4_096;
/// Сколько удержаний класса смотреть в поисках последнего исключительного:
/// не нашёлся — считается, что его не видно, а открытый читатель, при
/// котором он мог быть, держателем не называется.
const WRITER_SCAN: usize = 256;

/// Граница класса 0 длительностей удержаний: `2^7` = 128 нс — столько
/// держит чтение горячего `RwLock`. С границей грубее тысячи таких чтений
/// попадали в один класс с длинным и прятали его.
const CLASS_BASE_BITS: u32 = 7;
/// Шаг классов: ×8.
const CLASS_STEP_BITS: u32 = 3;

/// Класс длительности закрытого удержания.
fn hold_class(duration: u64) -> usize {
    let bits = u64::BITS - duration.leading_zeros();
    if bits <= CLASS_BASE_BITS {
        0
    } else {
        1 + ((bits - 1 - CLASS_BASE_BITS) / CLASS_STEP_BITS) as usize
    }
}

/// Закрытые удержания одного класса длительности: по началу, с
/// префиксным максимумом концов.
#[derive(Clone, Debug, Default)]
struct HoldClass {
    holds: ChunkedVec<LockHold>,
    reach: ChunkedVec<u64>,
}

impl HoldClass {
    /// Индексы, которые могут пересекать `range`.
    fn span(&self, range: TimeRange) -> Range<usize> {
        let holds = self.holds.view();
        span_range(self.reach.view(), |i| holds[i].start_ns, holds.len(), range)
    }

    /// Начатые не позже `t` и, по префиксному максимуму, способные
    /// дожить до `t` (с конца — ближайшие к `t`).
    fn around(&self, t: u64) -> ChunkSlice<'_, LockHold> {
        let holds = self.holds.view();
        let hi = holds.partition_point(|h| h.start_ns <= t);
        let lo = self.reach.view().slice(0..hi).partition_point(|&r| r <= t);
        holds.slice(lo..hi)
    }

    /// Начатые позже `t`.
    fn after(&self, t: u64) -> ChunkSlice<'_, LockHold> {
        let holds = self.holds.view();
        holds.tail(holds.partition_point(|h| h.start_ns <= t))
    }
}

/// История одного экземпляра блокировки.
#[derive(Clone, Debug)]
pub struct LockTrack {
    key: LockKey,
    data: CowCell<TrackData>,
    /// Удержания, захват которых не принят.
    hidden: Hidden,
    /// Последний исключительный захват среди удалённых срезом.
    freed_ns: u64,
    /// Самый поздний исключительный захват из всех, хоть и удалённых.
    last_writer: u64,
    /// После среза пришли события, бывшие до него: по чему судили начатые
    /// раньше ожидания, могло измениться.
    late: bool,
    /// Пришла «отпущена» без захвата: спросить ожидания с этого момента.
    doubt: Option<u64>,
    /// Стоит в очереди на слияние ([`Locks::merge_new`]).
    queued: bool,
}

/// Удержания и ожидания экземпляра (общие со снимками).
#[derive(Clone, Debug, Default)]
struct TrackData {
    /// Закрытые удержания по классам длительности ([`hold_class`]).
    classes: Vec<HoldClass>,
    /// Открытые удержания и закрытые потерей, ждущие продления (по
    /// началу; малый список).
    side: Vec<LockHold>,
    /// Удержаний в классах.
    closed: usize,
    /// Законченные ожидания по началу.
    waits: ChunkedVec<LockWaitSpan>,
    /// Префиксный максимум концов ожиданий.
    wait_reach: ChunkedVec<u64>,
    /// Идущие ожидания (конец [`OPEN`]).
    ongoing: Vec<LockWaitSpan>,
    /// Принятые, но ещё не влитые закрытые удержания и ожидания
    /// ([`LockTrack::merge`]). Блоки слива идут поток за потоком: вставка
    /// по одному сдвигала бы весь хвост слива, `O(событий²)`.
    new_holds: Vec<LockHold>,
    new_waits: Vec<LockWaitSpan>,
}

/// Индексы элементов, отсортированных по началу, которые могут
/// пересекать окно: все пересекающие (и немного лишних по краям).
fn span_range(
    reach: ChunkSlice<'_, u64>,
    starts: impl Fn(usize) -> u64,
    len: usize,
    range: TimeRange,
) -> Range<usize> {
    let lo = reach.partition_point(|&r| r < range.start_ns);
    // Первый, кто начался не раньше конца окна (точечный на границе —
    // тоже берём: лишний допустим).
    let (mut a, mut b) = (lo, len);
    while a < b {
        let mid = a + (b - a) / 2;
        if starts(mid) <= range.end_ns {
            a = mid + 1;
        } else {
            b = mid;
        }
    }
    lo..a.max(lo)
}

/// Конец `end` в префиксный максимум на место `at` (вставка обычно в
/// конец).
fn reach_insert(reach: &mut ChunkedVec<u64>, at: usize, end: u64) {
    let prev = at
        .checked_sub(1)
        .and_then(|i| reach.get(i))
        .copied()
        .unwrap_or(0);
    reach.insert(at, prev.max(end));
    reach.update_while(at + 1, |_, &r| (r < end).then_some(end));
}

/// Влить `new` в отсортированные по началу `spans` с префиксным
/// максимумом концов `reach` (равные по началу — после прежних, в порядке
/// приёма): `O(хвост после первого из новых + n log n)`.
fn merge_spans<T: Copy>(
    spans: &mut ChunkedVec<T>,
    reach: &mut ChunkedVec<u64>,
    new: &mut Vec<T>,
    bounds: impl Fn(&T) -> (u64, u64),
) {
    let start = |x: &T| bounds(x).0;
    if !new.is_sorted_by_key(start) {
        new.sort_by_key(start);
    }
    let Some(first) = new.first().map(start) else {
        return;
    };
    let at = spans.view().partition_point(|x| start(x) <= first);
    let tail: Vec<T> = spans.view().tail(at).iter().copied().collect();
    if !tail.is_empty() {
        spans.truncate(at);
        reach.truncate(at);
    }
    let mut end = reach.last().copied().unwrap_or(0);
    let mut push = |x: T| {
        end = end.max(bounds(&x).1);
        spans.push(x);
        reach.push(end);
    };
    let mut tail = tail.into_iter().peekable();
    for x in new.drain(..) {
        while let Some(old) = tail.next_if(|old| start(old) <= start(&x)) {
            push(old);
        }
        push(x);
    }
    tail.for_each(push);
    // Слив бывает большим, а пусто здесь почти всегда.
    *new = Vec::new();
}

/// Порядок кандидатов в держатели: начатое позже — первым; от порядка
/// приёма не зависит.
fn newest_first(h: &LockHold) -> (std::cmp::Reverse<(u64, u64)>, u32) {
    (std::cmp::Reverse((h.start_ns, h.end_ns)), h.thread_id)
}

/// Удержание ещё идёт после `t`.
fn ends_after(h: &LockHold, t: u64) -> bool {
    h.end_ns == OPEN || h.end_ns > t
}

/// Удержание пересекает окно.
fn intersects(h: &LockHold, range: TimeRange) -> bool {
    h.start_ns <= range.end_ns && (h.end_ns == OPEN || h.end_ns >= range.start_ns)
}

/// Удержания экземпляра по началу: слияние классов длительности и малого
/// списка ([`LockTrack::holds`], [`LockTrack::holds_in`]).
#[derive(Clone)]
pub struct Holds<'a> {
    parts: Vec<std::iter::Peekable<ChunkIter<'a, LockHold>>>,
    side: std::iter::Peekable<std::slice::Iter<'a, LockHold>>,
    window: Option<TimeRange>,
    left: usize,
}

impl std::fmt::Debug for Holds<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a> Holds<'a> {
    /// Сколько осталось (без окна — точно; с окном — не больше).
    #[must_use]
    pub fn len(&self) -> usize {
        self.left
    }

    /// Ничего не осталось (без окна — точно).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.left == 0
    }

    /// Обход заново (копия итератора).
    #[must_use]
    pub fn iter(&self) -> Self {
        self.clone()
    }

    /// Все оставшиеся — в `Vec`.
    #[must_use]
    pub fn to_vec(&self) -> Vec<LockHold> {
        self.clone().copied().collect()
    }
}

/// `holds()[i]` — `i`-е по началу, `O(i)` (слияние идёт с начала); для
/// обхода — итератор.
impl std::ops::Index<usize> for Holds<'_> {
    type Output = LockHold;

    fn index(&self, i: usize) -> &LockHold {
        match self.clone().nth(i) {
            Some(h) => h,
            None => panic!("удержание {i} вне списка ({} осталось)", self.left),
        }
    }
}

impl<'a> Iterator for Holds<'a> {
    type Item = &'a LockHold;

    fn next(&mut self) -> Option<&'a LockHold> {
        loop {
            let mut pick: Option<(usize, u64)> = None;
            for (i, p) in self.parts.iter_mut().enumerate() {
                if let Some(h) = p.peek()
                    && pick.is_none_or(|(_, s)| h.start_ns < s)
                {
                    pick = Some((i, h.start_ns));
                }
            }
            let side_first = match (self.side.peek(), pick) {
                (Some(h), Some((_, s))) => h.start_ns < s,
                (Some(_), None) => true,
                (None, _) => false,
            };
            let h = if side_first {
                self.side.next()?
            } else {
                self.parts[pick?.0].next()?
            };
            self.left = self.left.saturating_sub(1);
            match self.window {
                Some(r) if !intersects(h, r) => {}
                _ => return Some(h),
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self.window {
            None => (self.left, Some(self.left)),
            Some(_) => (0, Some(self.left)),
        }
    }
}

impl LockTrack {
    fn new(key: LockKey) -> Self {
        Self {
            key,
            data: CowCell::default(),
            hidden: Hidden::default(),
            freed_ns: 0,
            last_writer: 0,
            late: false,
            doubt: None,
            queued: false,
        }
    }

    /// Экземпляр.
    #[must_use]
    pub fn key(&self) -> LockKey {
        self.key
    }

    /// Удержаний (открытые тоже).
    #[must_use]
    pub fn hold_count(&self) -> usize {
        self.data.closed + self.data.side.len()
    }

    /// Все удержания по времени захвата (`start_ns` не убывает): слияние
    /// классов длительности и открытых. `O(n)` на полный обход.
    #[must_use]
    pub fn holds(&self) -> Holds<'_> {
        let d = &*self.data;
        Holds {
            parts: d
                .classes
                .iter()
                .map(|c| c.holds.view().iter().peekable())
                .collect(),
            side: d.side.iter().peekable(),
            window: None,
            left: self.hold_count(),
        }
    }

    /// Удержания, пересекающие `range` (открытое тянется до
    /// бесконечности), по началу. `O(классы × log n + лишние)`: лишних не
    /// больше, чем удержаний класса, начатых за его длительность до окна.
    #[must_use]
    pub fn holds_in(&self, range: TimeRange) -> Holds<'_> {
        let d = &*self.data;
        let parts: Vec<_> = d
            .classes
            .iter()
            .map(|c| c.holds.view().slice(c.span(range)).iter().peekable())
            .collect();
        let left = parts.iter().map(ExactSizeIterator::len).sum::<usize>() + d.side.len();
        Holds {
            parts,
            side: d.side.iter().peekable(),
            window: Some(range),
            left,
        }
    }

    /// Сколько элементов смотрит запрос окна (для проверки `O(log n)`).
    #[cfg(test)]
    fn scanned(&self, range: TimeRange) -> usize {
        self.data
            .classes
            .iter()
            .map(|c| c.span(range).len())
            .sum::<usize>()
            + self.data.side.len()
    }

    /// Законченные ожидания по времени начала (`start_ns` не убывает);
    /// вид на кусочное хранилище. Идущие —
    /// [`LockTrack::ongoing_waits`].
    #[must_use]
    pub fn waits(&self) -> ChunkSlice<'_, LockWaitSpan> {
        self.data.waits.view()
    }

    /// Идущие ожидания (конец [`OPEN`]): «ждёт» записано, «захвачена» —
    /// ещё нет. При взаимоблокировке — здесь.
    #[must_use]
    pub fn ongoing_waits(&self) -> &[LockWaitSpan] {
        &self.data.ongoing
    }

    /// Индексы в [`LockTrack::waits`] — непрерывный диапазон, в котором
    /// все законченные ожидания, пересекающие `range`; по краям возможны
    /// лишние — проверяйте время. Индекс — устойчивая ссылка до следующего
    /// приёма или удержания истории. `O(log n)`.
    #[must_use]
    pub fn wait_range(&self, range: TimeRange) -> Range<usize> {
        let waits = self.waits();
        span_range(
            self.data.wait_reach.view(),
            |i| waits[i].start_ns,
            waits.len(),
            range,
        )
    }

    /// Законченные ожидания из [`LockTrack::wait_range`].
    #[must_use]
    pub fn waits_in(&self, range: TimeRange) -> ChunkSlice<'_, LockWaitSpan> {
        self.waits().slice(self.wait_range(range))
    }

    /// Индекс законченного ожидания потока `thread`, начатого в
    /// `start_ns` (по устойчивой ссылке [`ThreadWait`]). `O(log n)`.
    /// Идущее — [`LockTrack::find_ongoing`].
    #[must_use]
    pub fn find_wait(&self, thread: u32, start_ns: u64) -> Option<usize> {
        self.wait_at(thread, start_ns)
    }

    /// Идущее ожидание потока `thread`.
    #[must_use]
    pub fn find_ongoing(&self, thread: u32) -> Option<&LockWaitSpan> {
        self.data.ongoing.iter().find(|w| w.thread_id == thread)
    }

    /// Удержания, которые могут покрывать момент `t` (начаты не позже),
    /// по убыванию начала (при равных — по концу и потоку: ответ не зависит
    /// от порядка приёма) — не больше [`HOLDER_SCAN`] на класс.
    fn candidates(&self, t: u64) -> Vec<&LockHold> {
        let mut out: Vec<&LockHold> = self.covering(t).collect();
        out.sort_by_key(|h| newest_first(h));
        out
    }

    /// То же без порядка и без выделения памяти.
    fn covering(&self, t: u64) -> impl Iterator<Item = &LockHold> {
        let d = &*self.data;
        d.classes
            .iter()
            .flat_map(move |c| c.around(t).iter().rev().take(HOLDER_SCAN))
            .chain(d.side.iter().take_while(move |h| h.start_ns <= t))
            .filter(move |h| ends_after(h, t))
    }

    /// Когда до `cut_ns` блокировку захватил другой, чего при удержании
    /// потока `thread`, открытом с `start`, быть не могло.
    fn replaced(&self, thread: u32, start: u64, cut_ns: u64) -> Option<u64> {
        let mut side = self.data.side.iter();
        let shared = side
            .find(|h| h.thread_id == thread && h.start_ns == start && h.end_ns == OPEN)?
            .shared;
        // Читатель с начала записи, а писателей не было, — обычный случай.
        if shared && self.last_writer <= start {
            return None;
        }
        let last = self.before(cut_ns.checked_sub(1)?);
        if shared && last.writer <= start && !last.blind {
            return None;
        }
        let first = self.first_after(start, cut_ns, |x| {
            x.thread_id != thread && !(shared && x.shared)
        });
        // Читателя сменили, но захват глубже поиска: когда именно,
        // неизвестно; потеря в его начале не даст назвать другого.
        first
            .map(|x| x.start_ns)
            .or(shared.then(|| last.writer.max(start)))
    }

    /// Открытое удержание `h` к моменту `t` кончилось — блокировку после
    /// его начала захватил другой, — а «отпущена» не пришла. `true` и
    /// тогда, когда за [`WRITER_SCAN`] этого не разглядеть.
    fn release_missing(&self, h: &LockHold, t: u64) -> bool {
        if h.end_ns != OPEN || h.shared && self.last_writer <= h.start_ns {
            return false;
        }
        let later = self.before(t);
        if h.shared {
            later.blind || later.writer > h.start_ns
        } else {
            let newest = later.newest;
            newest.is_some_and(|n| n.0 > h.start_ns && n.1 != h.thread_id)
        }
    }

    /// Просмотрены не все удержания, способные покрывать `t`.
    fn crowded(&self, t: u64) -> bool {
        let mut classes = self.data.classes.iter();
        classes.any(|c| c.around(t).len() > HOLDER_SCAN)
    }

    /// Первое удержание, начатое в `(t, end)`, подходящее `pick`; из
    /// начатых в один момент — кончившееся раньше (нулевое удержание было
    /// первым), порядок приёма не важен.
    fn first_after(&self, t: u64, end: u64, pick: impl Fn(&LockHold) -> bool) -> Option<&LockHold> {
        let d = &*self.data;
        let order = |h: &&LockHold| (h.start_ns, h.end_ns, h.thread_id);
        d.classes
            .iter()
            .filter_map(|c| {
                let holds = c.after(t);
                let mut found = holds
                    .iter()
                    .take(HOLDER_SCAN)
                    .take_while(|h| h.start_ns < end)
                    .filter(|h| pick(h));
                let first = found.next()?;
                found
                    .take_while(|h| h.start_ns == first.start_ns)
                    .chain(std::iter::once(first))
                    .min_by_key(order)
            })
            .chain(
                d.side
                    .iter()
                    .filter(|h| h.start_ns > t && h.start_ns < end && pick(h)),
            )
            .min_by_key(order)
    }

    /// Удержание, из-за которого ждали (по [`LockWaitSpan::holder`]).
    #[must_use]
    pub fn blocking_hold(&self, wait: &LockWaitSpan) -> Option<&LockHold> {
        let holder = wait.holder?;
        self.candidates(wait.start_ns)
            .into_iter()
            .find(|h| h.thread_id == holder)
            .or_else(|| self.first_after(wait.start_ns, wait.end_ns, |h| h.thread_id == holder))
    }

    /// Держатель ожидания — единственное место, где он решается: и для
    /// идущего ожидания, и для законченного, и после поздней потери, и для
    /// начатого до среза истории. Когда спросить, решают вызывающие; ответ
    /// от повода не зависит.
    ///
    /// Назван только тот, про кого по принятому показано, что ждали его:
    ///
    /// * **исключительный** в начале ожидания — если сам он не терял
    ///   событий между захватом и началом ожидания;
    /// * **читатель**, отпустивший последним, — если с последнего
    ///   исключительного захвата (тогда других держателей не было) до его
    ///   «отпущена» событий не терял никто и ни одна «отпущена» без захвата
    ///   не пришла позже: иначе дольше мог держать невидимый;
    /// * **первый захвативший после** начала, если держателя не видно, —
    ///   если с того же момента до конца ожидания ничего не потеряно и
    ///   удержаний без захвата нет.
    ///
    /// Открытый держатель не назван, если к концу ожидания (у идущего — к
    /// этой минуте) блокировку захватил кто-то ещё, хоть сам ждавший:
    /// «отпущена» не пришла, и держатель мог смениться раньше.
    ///
    /// Удержание, после начала которого блокировку исключительно захватил
    /// другой (для исключительного — захватил кто угодно), кончилось: его
    /// «отпущена» ещё не пришла или потеряна.
    ///
    /// Начато до среза: удержания, кончившиеся до него, удалены. Доживший до
    /// среза держал дольше их, и о нём судят как обычно; если такого нет,
    /// прежний ответ остаётся, пока не узнали ни о событиях до среза, ни о
    /// потерях за промежуток основания, — иначе «неизвестен». Начатому в
    /// повреждённом файле держателя не ищут вовсе.
    ///
    /// Второе — окончательно ли (без рубежа приёма): закрытое
    /// исключительное удержание, когда среди покрывающих нет ни открытых,
    /// ни закрытых потерей.
    fn judge(&self, w: &LockWaitSpan, facts: &Facts) -> (Answer, bool) {
        let (start, end) = (w.start_ns, w.end_ns);
        let before = self.before(start);
        let mut best: Option<&LockHold> = None;
        let (mut count, mut open, mut tie) = (0u32, false, false);
        for h in self.covering(start) {
            let ended = if h.shared {
                before.writer > h.start_ns
            } else {
                before
                    .newest
                    .is_some_and(|n| n.0 > h.start_ns && n.1 != h.thread_id)
            };
            if h.thread_id == w.thread_id || ended {
                continue;
            }
            count += 1;
            // Закрытое потерей может продлиться: оно тоже не окончательно.
            open |= h.end_ns == OPEN || h.lost_end;
            let Some(b) = best else {
                best = Some(h);
                continue;
            };
            // Двое исключительных с одного момента — чей первый, не узнать.
            tie |= !h.shared && !b.shared && h.start_ns == b.start_ns;
            let better = match (h.shared, b.shared) {
                (false, true) => true,
                (true, false) => false,
                (false, false) => newest_first(h) < newest_first(b),
                (true, true) => {
                    (h.end_ns, std::cmp::Reverse(newest_first(h)))
                        > (b.end_ns, std::cmp::Reverse(newest_first(b)))
                }
            };
            if better {
                best = Some(h);
            }
        }
        let past = start < facts.cut_ns;
        if start < facts.blind_ns || past && best.is_none_or(|h| h.end_ns < facts.cut_ns) {
            let news = self.late && start >= facts.blind_ns;
            let stays = !news && self.stands(w, facts);
            let answer = Answer {
                holder: w.holder.filter(|_| stays),
                holders: w.holders,
                proof: w.proof,
                #[cfg(test)]
                doubt: Some(Doubt::Cut),
            };
            return (answer, false);
        }
        let (holder, proof, until) = match best {
            Some(h) if h.shared => (
                Some(h.thread_id),
                Proof {
                    held: Held::Reader,
                    since_ns: before.writer,
                },
                h.end_ns.min(end),
            ),
            Some(h) => (
                (!tie).then_some(h.thread_id),
                Proof {
                    held: Held::Writer,
                    since_ns: h.start_ns,
                },
                start,
            ),
            None => {
                let next = self.first_after(start, end, |h| h.thread_id != w.thread_id);
                (
                    next.map(|h| h.thread_id),
                    Proof {
                        held: Held::Next,
                        since_ns: before.writer,
                    },
                    end,
                )
            }
        };
        let doubt = holder.and_then(|holder| {
            if self.crowded(start) {
                Some(Doubt::Crowded)
            } else if best.is_some_and(|h| self.release_missing(h, end)) {
                Some(Doubt::ReleaseMissing)
            } else {
                self.refuted(holder, proof, start, until, end, &facts.losses)
            }
        });
        let holder = holder.filter(|_| doubt.is_none());
        let settled = proof.held == Held::Writer && !open;
        let answer = Answer {
            holder,
            holders: count,
            proof,
            #[cfg(test)]
            doubt,
        };
        (answer, settled)
    }

    /// Держится ли найденный ответ — без поиска удержаний. `false` — судить
    /// заново ([`LockTrack::judge`]): конец удержания здесь неизвестен, и
    /// для читателя взят весь промежуток до конца ожидания.
    fn stands(&self, w: &LockWaitSpan, facts: &Facts) -> bool {
        let hidden = w.proof.held == Held::Reader && self.hidden.within(w.start_ns, w.end_ns);
        w.holder.is_some_and(|h| {
            let (start, end) = (w.start_ns, w.end_ns);
            !hidden
                && self
                    .refuted(h, w.proof, start, end, end, &facts.losses)
                    .is_none()
        })
    }

    /// Что мешает `proof` показать, что держатель ожидания `(start, end)` —
    /// `holder`; `until` — до какого момента это решалось.
    fn refuted(
        &self,
        holder: u32,
        proof: Proof,
        start: u64,
        until: u64,
        end: u64,
        losses: &Losses,
    ) -> Option<Doubt> {
        let since = proof.since_ns;
        let (hidden, lost) = match proof.held {
            Held::Unseen => (true, false),
            Held::Writer => (false, losses.of(holder, since, start)),
            Held::Reader => (
                // Пережил ожидание — раньше других он не отпустил.
                until < end && self.hidden.outlives(start, until),
                losses.any.meets(since, until),
            ),
            Held::Next => (self.hidden.within(start, end), losses.any.meets(since, end)),
        };
        if hidden {
            Some(Doubt::Hidden)
        } else {
            lost.then_some(Doubt::Loss)
        }
    }

    /// Удержание без захвата; ожидания, которых оно касается, спросить
    /// заново.
    fn add_hidden(&mut self, h: HiddenHold) {
        if let Some(from) = self.hidden.add(h) {
            self.doubt = Some(self.doubt.map_or(from, |d| d.min(from)));
        }
    }

    /// Найти, раньше какого момента не могли начаться новые удержания без
    /// захвата. Захват ждавшего бывает в тик этой «отпущена»: он — уже
    /// после неё.
    fn place_hidden(&mut self) {
        for k in 0..self.hidden.0.len() {
            let h = self.hidden.0[k];
            if h.placed {
                continue;
            }
            let from = self.writer_before(h.end_ns).max(h.from_ns);
            self.hidden.0[k].from_ns = from;
            self.hidden.0[k].placed = true;
            self.doubt = Some(self.doubt.map_or(from, |d| d.min(from)));
        }
    }

    /// Последний видимый исключительный захват раньше `t` (0 — нет).
    fn writer_before(&self, t: u64) -> u64 {
        t.checked_sub(1).map_or(0, |t| self.before(t).writer)
    }

    /// Что было до момента `t` включительно.
    fn before(&self, t: u64) -> Before {
        let d = &*self.data;
        let mut out = Before {
            newest: None,
            writer: if self.freed_ns <= t { self.freed_ns } else { 0 },
            blind: false,
        };
        // Позже `t` писателей нет — последний известен и без поиска.
        let exact = self.last_writer <= t;
        let depth = if exact { 1 } else { WRITER_SCAN };
        let mut cut_off = false;
        let mut see = |h: &LockHold| {
            if out.newest.is_none_or(|n| n.0 < h.start_ns) {
                out.newest = Some((h.start_ns, h.thread_id));
            }
            if !h.shared {
                out.writer = out.writer.max(h.start_ns);
            }
        };
        for c in &d.classes {
            let holds = c.holds.view();
            let started = holds.slice(0..holds.partition_point(|h| h.start_ns <= t));
            // Последнее — самое новое; исключительное — почти всегда рядом, а
            // не нашлось — считается, что его не видно.
            let mut found = false;
            for (i, h) in started.iter().rev().take(depth).enumerate() {
                if i == 0 || !h.shared {
                    see(h);
                }
                if !h.shared {
                    found = true;
                    break;
                }
            }
            cut_off |= !found && started.len() > depth;
        }
        d.side
            .iter()
            .take_while(|h| h.start_ns <= t)
            .for_each(&mut see);
        if exact {
            out.writer = self.last_writer;
        }
        out.blind = cut_off && !exact;
        out
    }

    /// Открыть удержание (в малый список).
    fn open_hold(&mut self, hold: LockHold) {
        if !hold.shared {
            self.last_writer = self.last_writer.max(hold.start_ns);
        }
        let d = self.data.get_mut();
        let at = d.side.partition_point(|h| h.start_ns <= hold.start_ns);
        d.side.insert(at, hold);
    }

    /// Влить принятые закрытые удержания и ожидания.
    fn merge(&mut self) {
        if self.data.new_holds.is_empty() && self.data.new_waits.is_empty() {
            return;
        }
        let d = self.data.get_mut();
        d.closed += d.new_holds.len();
        let mut by_class: Vec<Vec<LockHold>> = Vec::new();
        for h in std::mem::take(&mut d.new_holds) {
            let class = hold_class(h.end_ns.saturating_sub(h.start_ns));
            if by_class.len() <= class {
                by_class.resize_with(class + 1, Vec::new);
            }
            by_class[class].push(h);
        }
        if d.classes.len() < by_class.len() {
            d.classes.resize_with(by_class.len(), HoldClass::default);
        }
        for (c, new) in d.classes.iter_mut().zip(&mut by_class) {
            merge_spans(&mut c.holds, &mut c.reach, new, |h| (h.start_ns, h.end_ns));
        }
        let bounds = |w: &LockWaitSpan| (w.start_ns, w.end_ns);
        merge_spans(&mut d.waits, &mut d.wait_reach, &mut d.new_waits, bounds);
    }

    /// Сколько записей переложит [`LockTrack::merge`].
    fn merge_cost(&self) -> usize {
        let d = &*self.data;
        let holds = d.new_holds.iter().map(|h| h.start_ns).min();
        let waits = d.new_waits.iter().map(|w| w.start_ns).min();
        holds.map_or(0, |from| {
            d.classes.iter().map(|c| c.after(from).len()).sum()
        }) + waits.map_or(0, |from| {
            let all = d.waits.view();
            all.len() - all.partition_point(|w| w.start_ns <= from)
        })
    }

    /// Закрыть открытое удержание потока, начатое в `start`, в `t`:
    /// настоящим концом (или концом, потерянным при сохранении, —
    /// `lost`) — окончательно, в класс.
    fn close_open(&mut self, thread: u32, start: u64, t: u64, lost: bool) {
        let d = self.data.get_mut();
        let Some(i) = d
            .side
            .iter()
            .position(|h| h.thread_id == thread && h.start_ns == start && h.end_ns == OPEN)
        else {
            return;
        };
        let mut h = d.side.remove(i);
        h.end_ns = t.max(h.start_ns);
        h.lost_end = lost;
        d.new_holds.push(h);
    }

    /// Потеря событий потока: его открытое удержание, начатое в `start`,
    /// закрыть в `t` с пометкой «конец потерян» — оно остаётся в малом
    /// списке и ждёт продления настоящим «отпущена».
    fn lose_open(&mut self, thread: u32, start: u64, t: u64) -> bool {
        let d = self.data.get_mut();
        match d
            .side
            .iter_mut()
            .find(|h| h.thread_id == thread && h.start_ns == start && h.end_ns == OPEN)
        {
            Some(h) => {
                h.end_ns = t.max(h.start_ns);
                h.lost_end = true;
                true
            }
            None => false,
        }
    }

    /// «Отпущена» без открытого захвата: продлить последнее удержание
    /// потока, закрытое потерей (окончательно, в класс).
    /// `O(малый список)`. Начало удержания и прежний его конец.
    fn extend_lost(&mut self, thread: u32, t: u64, lost: bool) -> Option<(u64, u64)> {
        let i = self
            .data
            .side
            .iter()
            .rposition(|h| h.thread_id == thread && h.end_ns != OPEN && h.lost_end)
            .filter(|&i| self.data.side[i].start_ns <= t)?;
        let d = self.data.get_mut();
        let mut h = d.side.remove(i);
        let end = h.end_ns;
        h.end_ns = t.max(h.start_ns);
        h.lost_end = lost;
        d.new_holds.push(h);
        Some((h.start_ns, end))
    }

    /// Удержания потока, закрытые потерей, — окончательны (поток вышел
    /// или снова захватил этот экземпляр): в классы. `true` — были.
    fn settle_lost(&mut self, thread: u32) -> bool {
        if !self
            .data
            .side
            .iter()
            .any(|h| h.thread_id == thread && h.end_ns != OPEN)
        {
            return false;
        }
        let d = self.data.get_mut();
        let mut i = 0;
        while i < d.side.len() {
            if d.side[i].thread_id == thread && d.side[i].end_ns != OPEN {
                let h = d.side.remove(i);
                d.new_holds.push(h);
            } else {
                i += 1;
            }
        }
        true
    }

    /// Индекс ожидания потока `thread`, начатого в `start`.
    fn wait_at(&self, thread: u32, start: u64) -> Option<usize> {
        let waits = self.waits();
        let from = waits.partition_point(|w| w.start_ns < start);
        waits
            .tail(from)
            .iter()
            .take_while(|w| w.start_ns == start)
            .position(|w| w.thread_id == thread)
            .map(|i| from + i)
    }

    /// Рассудить ожидание `p` ([`LockTrack::judge`]); `true` — окончательно.
    /// В одном тике поток может начать несколько ожиданий: нужное — по
    /// началу и концу. `keep` решает, оставить ли названного держателя.
    fn judge_wait(&mut self, p: &Pending, facts: &Facts, keep: impl Fn(bool) -> bool) -> bool {
        let mut at = self.waits().partition_point(|w| w.start_ns < p.start_ns);
        let mut done = true;
        while let Some(&w) = self.waits().get(at)
            && w.start_ns == p.start_ns
        {
            if (w.thread_id, w.end_ns) == (p.thread, p.end_ns) {
                let (mut answer, settled) = self.judge(&w, facts);
                answer.holder = answer.holder.filter(|_| keep(settled));
                self.answer(at, &w, answer);
                done = settled;
            }
            at += 1;
        }
        done
    }

    /// Записать ответ ожиданию `at` (сейчас — `w`): только если он другой.
    fn answer(&mut self, at: usize, w: &LockWaitSpan, answer: Answer) {
        if (w.holder, w.holders, w.proof) != (answer.holder, answer.holders, answer.proof)
            && let Some(w) = self.data.get_mut().waits.get_mut(at)
        {
            answer.put(w);
        }
    }

    /// Удержания, захват которых не принят.
    pub(crate) fn hidden(&self) -> &[HiddenHold] {
        &self.hidden.0
    }

    /// Убрать идущее ожидание потока.
    fn drop_ongoing(&mut self, thread: u32) {
        if self.data.ongoing.iter().any(|w| w.thread_id == thread) {
            self.data
                .get_mut()
                .ongoing
                .retain(|w| w.thread_id != thread);
        }
    }

    fn is_empty(&self) -> bool {
        let d = &*self.data;
        self.hold_count() == 0 && d.waits.is_empty() && d.ongoing.is_empty()
    }

    /// Удалить всё, что заведомо кончилось до `cut_ns`: префиксы классов
    /// и ожиданий по префиксному максимуму концов, закрытые потерей из
    /// малого списка. Возвращает число удалённых.
    fn retain_since(&mut self, cut_ns: u64) -> usize {
        self.hidden.retain_since(cut_ns);
        self.late = false;
        let cuts: Vec<usize> = self
            .data
            .classes
            .iter()
            .map(|c| c.reach.view().partition_point(|&r| r < cut_ns))
            .collect();
        let m = self.data.wait_reach.view().partition_point(|&r| r < cut_ns);
        let side = self
            .data
            .side
            .iter()
            .filter(|h| h.end_ns != OPEN && h.end_ns < cut_ns)
            .count();
        let k: usize = cuts.iter().sum();
        if k + m + side == 0 {
            return 0;
        }
        let gone = self.data.classes.iter().zip(&cuts).flat_map(|(c, &n)| {
            let gone = c.holds.view().slice(0..n);
            gone.iter().rev().take(WRITER_SCAN).find(|h| !h.shared)
        });
        let side_gone = self
            .data
            .side
            .iter()
            .filter(|h| !h.shared && h.end_ns < cut_ns);
        let last = Some(self.last_writer).filter(|&t| t < cut_ns);
        let freed = gone.chain(side_gone).map(|h| h.start_ns).chain(last).max();
        self.freed_ns = self.freed_ns.max(freed.unwrap_or(0));
        let d = self.data.get_mut();
        for (c, &n) in d.classes.iter_mut().zip(&cuts) {
            if n > 0 {
                c.holds.drain_front(n);
                c.reach.drain_front(n);
            }
        }
        d.closed -= k;
        d.waits.drain_front(m);
        d.wait_reach.drain_front(m);
        if side > 0 {
            d.side.retain(|h| h.end_ns == OPEN || h.end_ns >= cut_ns);
        }
        k + m + side
    }

    fn ending_before(&self, t: u64) -> usize {
        let d = &*self.data;
        d.classes
            .iter()
            .map(|c| c.reach.view().partition_point(|&r| r < t))
            .sum::<usize>()
            + d.side
                .iter()
                .filter(|h| h.end_ns != OPEN && h.end_ns < t)
                .count()
            + d.wait_reach.view().partition_point(|&r| r < t)
            + d.new_holds.iter().filter(|h| h.end_ns < t).count()
            + d.new_waits.iter().filter(|w| w.end_ns < t).count()
    }

    fn heap_bytes(&self) -> usize {
        let d = &*self.data;
        d.classes
            .iter()
            .map(|c| c.holds.heap_bytes() + c.reach.heap_bytes())
            .sum::<usize>()
            + d.classes.capacity() * std::mem::size_of::<HoldClass>()
            + d.side.capacity() * std::mem::size_of::<LockHold>()
            + d.waits.heap_bytes()
            + d.wait_reach.heap_bytes()
            + d.new_holds.capacity() * std::mem::size_of::<LockHold>()
            + (d.ongoing.capacity() + d.new_waits.capacity()) * std::mem::size_of::<LockWaitSpan>()
    }

    /// Те же данные, что у `other` (снимок их не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.data.same_as(&other.data)
    }
}

// ── Все блокировки истории ──────────────────────────────────────────────

/// Начала открытых удержаний потока на экземпляре (повторное чтение
/// `RwLock` — больше одного; без аллокации в обычном случае).
#[derive(Clone, Debug, Default)]
struct OpenStarts {
    last: u64,
    more: Vec<u64>,
}

/// Ожидание, держатель которого ещё может уточниться.
#[derive(Copy, Clone, Debug)]
struct Pending {
    key: LockKey,
    /// Экземпляр — номер в `Locks::tracks` (переназначается, когда
    /// удержание истории удаляет опустевшие экземпляры).
    track: usize,
    thread: u32,
    start_ns: u64,
    end_ns: u64,
}

impl Pending {
    /// Рубеж приёма, с которого держатель окончателен: удержание,
    /// покрывающее начало, начато не позже него, а всё, что решает
    /// остальное, — раньше конца.
    fn final_at(&self) -> u64 {
        self.end_ns.max(self.start_ns.saturating_add(1))
    }
}

/// Что известно о приёме после порции ([`Locks::end_part`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum AfterPart {
    /// Кончился целый слив: влить и уточнить всё.
    Boundary,
    /// Остаток порций уже на руках: можно подождать.
    More,
    /// Продолжения может не быть (транспорт оборвался): принятое должно
    /// быть видно почти сразу.
    Unknown,
}

/// Сколько записей на принятое событие можно переложить ради того, чтобы
/// оно было видно сразу ([`AfterPart::Unknown`]).
const MERGE_NOW: usize = 32;
/// Хвост, который перекладывается без оглядки на число событий.
const MERGE_SMALL: usize = 1024;

/// Предел списка ожидающих уточнения в живом приёме (40 МиБ): сверх него
/// самые старые уходят с держателем «неизвестен» — найденный к этому
/// моменту мог быть не тем. Обычно список короткий: большинство ожиданий
/// подтверждается закрытым удержанием сразу, остальные уходят через
/// два-три слива. Предел больше самого длинного слива: посреди него
/// держатели ещё не пришли. Внутри порции и при загрузке файла его нет
/// (список не больше самих ожиданий, уточнение — в конце).
pub(super) const MAX_PENDING: usize = 1 << 20;

/// Ёмкость списка уточнения, которая не возвращается (2,5 МиБ).
const PENDING_SPARE: usize = 1 << 16;

/// Предел числа удержаний без захвата на экземпляр ([`Hidden`]).
const MAX_HIDDEN: usize = 16;

/// Предел числа промежутков потерь ([`Locks::note_lost`]).
const MAX_LOST: usize = 1024;

/// Непересекающиеся промежутки времени по возрастанию.
#[derive(Clone, Debug, Default)]
struct Spans(Vec<(u64, u64)>);

impl Spans {
    /// Добавить `[from, to]`; лишние (сверх [`MAX_LOST`]) сливаются с
    /// самых старых — вместе с тем, что между ними.
    fn add(&mut self, mut from: u64, mut to: u64) {
        let a = self.0.partition_point(|s| s.1 < from);
        let b = self.0.partition_point(|s| s.0 <= to);
        if let Some(old) = self.0.get(a..b)
            && let (Some(first), Some(last)) = (old.first(), old.last())
        {
            from = from.min(first.0);
            to = to.max(last.1);
        }
        self.0.splice(a..b, std::iter::once((from, to)));
        if self.0.len() > MAX_LOST {
            let end = self.0.remove(1).1;
            self.0[0].1 = end;
        }
    }

    /// Кончившиеся до `cut_ns` слить в один.
    fn fold_before(&mut self, cut_ns: u64) {
        let old = self.0.partition_point(|s| s.1 < cut_ns);
        if old > 1 {
            self.0[0].1 = self.0[old - 1].1;
            self.0.drain(1..old);
        }
    }

    /// Есть ли промежуток, задевающий `(start, end]`. Начатый ровно в `end`
    /// задевает: терявший мог держать и после, а виден лишь до `end`.
    fn meets(&self, start: u64, end: u64) -> bool {
        let i = self.0.partition_point(|s| s.1 <= start);
        self.0.get(i).is_some_and(|s| s.0 <= end)
    }
}

/// Поток и его промежутки потерь, нс ([`Locks::lost_spans`]).
pub(crate) type ThreadLosses<'a> = (u32, &'a [(u64, u64)]);

/// Промежутки, события которых потеряны.
#[derive(Clone, Debug, Default)]
struct Losses {
    /// Любого потока: догадка о держателе ненадёжна.
    any: Spans,
    /// По потокам: удержание, внутри которого поток терял события, могло
    /// кончиться раньше и начаться снова.
    by_thread: FastMap<u32, Spans>,
}

impl Losses {
    /// Терял ли поток события за `(start, end)`.
    fn of(&self, thread: u32, start: u64, end: u64) -> bool {
        self.by_thread
            .get(&thread)
            .is_some_and(|l| l.meets(start, end))
    }

    /// Кончившиеся до `cut_ns` — в один промежуток: где именно теряли, уже
    /// не нужно, а что теряли — нужно ожиданиям после среза.
    fn retain_since(&mut self, cut_ns: u64) {
        self.any.fold_before(cut_ns);
        for l in self.by_thread.values_mut() {
            l.fold_before(cut_ns);
        }
    }

    fn heap_bytes(&self) -> usize {
        let spans = |s: &Spans| s.0.capacity() * size_of::<(u64, u64)>();
        spans(&self.any)
            + self.by_thread.capacity() * (size_of::<(u32, Spans)>() + 8)
            + self.by_thread.values().map(spans).sum::<usize>()
    }
}

/// По чему судят держателя, кроме удержаний экземпляра.
#[derive(Clone, Debug, Default)]
struct Facts {
    losses: Losses,
    /// Последний срез истории.
    cut_ns: u64,
    /// Ожидания, начатые раньше, загружены из повреждённого файла: событий
    /// целых потоков в нём нет, и живые удержания к ним не относятся.
    blind_ns: u64,
}

/// Ответ о держателе ([`LockTrack::judge`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Answer {
    holder: Option<u32>,
    holders: u32,
    proof: Proof,
    /// Чем снято имя (эталон считает причины).
    #[cfg(test)]
    doubt: Option<Doubt>,
}

/// Почему найденный держатель не назван.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Doubt {
    /// Удержаний больше, чем просмотрено ([`HOLDER_SCAN`]).
    Crowded,
    /// Он отпустил, а «отпущена» не пришла.
    ReleaseMissing,
    /// События, от которых зависит ответ, потеряны.
    Loss,
    /// Дольше мог держать тот, чей захват не принят.
    Hidden,
    /// Удержаний у начала ожидания уже нет.
    #[cfg(test)]
    Cut,
}

impl Answer {
    fn put(self, w: &mut LockWaitSpan) {
        w.holder = self.holder;
        w.holders = self.holders;
        w.proof = self.proof;
    }
}

/// Удержания, начатые не позже момента ([`LockTrack::before`]).
struct Before {
    /// Начало и поток последнего.
    newest: Option<(u64, u32)>,
    /// Начало последнего исключительного (0 — не видно).
    writer: u64,
    /// Мог быть и более поздний, глубже [`WRITER_SCAN`].
    blind: bool,
}

/// Удержание, захват которого не принят: потерян или был до начала
/// истории.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct HiddenHold {
    /// Раньше захвата быть не могло: блокировку исключительно держал другой
    /// (0 — такого не видно).
    from_ns: u64,
    /// Момент «отпущена».
    pub(crate) end_ns: u64,
    pub(crate) thread_id: u32,
    /// Слито из нескольких: промежуток между ними — тоже неизвестность.
    joined: bool,
    /// `from_ns` найден ([`LockTrack::place_hidden`]).
    placed: bool,
}

/// Удержания без захвата одного экземпляра, по концу; не больше
/// [`MAX_HIDDEN`] — лишние сливаются с самых старых.
#[derive(Clone, Debug, Default)]
struct Hidden(Vec<HiddenHold>);

impl Hidden {
    /// Возвращает начало слитого, если пришлось сливать: промежуток между
    /// слитыми стал неизвестен, и ожидания в нём судят заново.
    fn add(&mut self, h: HiddenHold) -> Option<u64> {
        let at = self.0.partition_point(|x| x.end_ns <= h.end_ns);
        self.0.insert(at, h);
        if self.0.len() <= MAX_HIDDEN {
            return None;
        }
        let old = self.0.remove(0);
        let next = &mut self.0[0];
        next.from_ns = next.from_ns.min(old.from_ns);
        next.joined = true;
        next.placed = true;
        Some(next.from_ns)
    }

    /// Шло ли какое-нибудь где-то в `(start, end)`.
    fn within(&self, start: u64, end: u64) -> bool {
        self.0.iter().any(|h| h.from_ns < end && start < h.end_ns)
    }

    /// Могло ли какое-нибудь идти в `start` и кончиться позже `until`.
    fn outlives(&self, start: u64, until: u64) -> bool {
        self.0
            .iter()
            .any(|h| h.from_ns <= start && h.end_ns > until)
    }

    fn retain_since(&mut self, cut_ns: u64) {
        self.0.retain(|h| h.end_ns >= cut_ns);
    }
}

/// Блокировки истории.
#[derive(Clone, Debug, Default)]
pub(super) struct Locks {
    tracks: Vec<LockTrack>,
    index: FastMap<LockKey, usize>,
    /// Начатые ожидания: `(поток, экземпляр)` → (начало, место).
    waiting: FastMap<(u32, LockKey), (u64, Option<LocationId>, CallstackId)>,
    /// Открытые удержания: `(поток, экземпляр)` → начала.
    open: FastMap<(u32, LockKey), OpenStarts>,
    /// Ожидания, держатель которых ещё не окончателен, в порядке приёма. Общий со снимками без копии, пока уточнять
    /// нечего.
    pending: CowCell<VecDeque<Pending>>,
    /// Наименьший [`Pending::final_at`] в `pending` (`u64::MAX` — пусто).
    pending_min_final: u64,
    /// Захватов, «отпущена» и начатых ожиданий с последнего уточнения: ими
    /// оплачено следующее ([`Locks::end_part`]).
    since_settle: usize,
    /// То же с последнего слияния ([`Locks::merge_new`]).
    since_merge: usize,
    /// Длина `pending` в начале порции: дальше — ожидания самой порции.
    part_from: usize,
    /// Принятое с `part_from` ещё не влито.
    unseen: bool,
    /// Ожидания, начатые в этой порции: `(экземпляр, поток)`.
    asked: Vec<(usize, u32)>,
    /// Раньше стольких — цену слияния не считать заново.
    next_check: usize,
    /// Экземпляры, где принятое, возможно, ещё не влито.
    unmerged: Vec<usize>,
    /// Поисков держателя всего (тест линейности).
    #[cfg(test)]
    lookups: usize,
    /// Просмотрено ожиданий в [`Locks::review_found`] (тест линейности).
    #[cfg(test)]
    reviewed: usize,
    /// Обойдено им экземпляров (тест линейности).
    #[cfg(test)]
    review_visits: usize,
    /// Ожидающих уточнения по экземплярам (параллельно `tracks`).
    pending_of: Vec<u32>,
    /// Самое раннее начало удержаний, принятых, отпущенных или закрытых
    /// потерей с прошлого уточнения, по экземплярам (`u64::MAX` — не было;
    /// параллельно `tracks`).
    fresh_from: Vec<u64>,
    /// Экземпляры с такими удержаниями с прошлого уточнения.
    fresh: Vec<usize>,
    /// Индекс ожиданий по потокам (в порядке появления потоков).
    by_thread: Vec<ThreadIndex>,
    /// Поток → номер в `by_thread`.
    thread_of: FastMap<u32, usize>,
    /// Удержаний и законченных ожиданий всего.
    len: usize,
    /// Идёт загрузка файла: уточнение — в конце ([`Locks::end_bulk`]).
    bulk: bool,
    /// Идёт приём порции слива: уточнение — в её конце.
    part: bool,
    /// Потери, срез и повреждённая загрузка — всё, чем [`LockTrack::judge`]
    /// проверяет держателя, кроме самих удержаний.
    facts: Facts,
    /// Начало самого раннего промежутка, добавленного с прошлого
    /// уточнения.
    lost_from: Option<u64>,
    /// То же с последнего пересмотра окончательных держателей
    /// ([`Locks::review_found`]).
    review_from: Option<u64>,
    /// Принятых событий с того же пересмотра: ими оплачен следующий.
    since_review: usize,
    /// Сколько удержаний открыто выброшенными за эту паузу событиями
    /// ([`Locks::skip`]; нулей нет).
    skipped: FastMap<(u32, LockKey), u32>,
    /// Загружается сохранённая история ([`Locks::load_saved`]).
    saved: bool,
    /// В загружаемом файле есть места потерь ([`Locks::load_lost`]).
    losses_loaded: bool,
    /// Удержания без захвата на блокировках, у которых ещё нет экземпляра
    /// в истории (пустой он читателям не нужен).
    hidden: FastMap<LockKey, Hidden>,
}

impl Locks {
    fn track(&mut self, key: LockKey) -> usize {
        *self.index.entry(key).or_insert_with(|| {
            let mut track = LockTrack::new(key);
            track.hidden = self.hidden.remove(&key).unwrap_or_default();
            self.tracks.push(track);
            self.pending_of.push(0);
            self.fresh_from.push(u64::MAX);
            self.tracks.len() - 1
        })
    }

    /// Удержание экземпляра `i`, начатое в `start`, принято, отпущено или
    /// закрыто потерей: держатели ожиданий, кончившихся позже `start`,
    /// могли измениться.
    fn touch(&mut self, i: usize, start: u64) {
        self.since_settle += 1;
        self.since_merge += 1;
        self.since_review += 1;
        if !self.tracks[i].queued {
            self.tracks[i].queued = true;
            self.unmerged.push(i);
        }
        if self.fresh_from[i] == u64::MAX {
            self.fresh.push(i);
        }
        self.fresh_from[i] = self.fresh_from[i].min(start);
    }

    /// Вне порции слива и загрузки файла принятое видно сразу.
    fn merge_now(&mut self, i: usize) {
        if !self.part && !self.bulk {
            self.tracks[i].merge();
            self.tracks[i].place_hidden();
        }
    }

    /// Сделать экземпляры, индекс потоков и список уточнения общими со
    /// снимком без копии (перед `clone` в [`super::Capture::snapshot`]).
    pub(super) fn share(&mut self) {
        for t in &mut self.tracks {
            t.data.share();
        }
        for t in &mut self.by_thread {
            t.data.share();
        }
        self.pending.share();
    }

    /// Начало порции слива: записи вливаются и держатели ищутся в её
    /// конце ([`Locks::end_part`]), а не после каждого события.
    pub(super) fn begin_part(&mut self) {
        self.part = true;
        self.skipped.clear();
        if !self.unseen {
            self.part_from = self.pending.len();
            self.asked.clear();
            self.unseen = true;
        }
    }

    /// Конец порции слива; `frontier` — см. [`Locks::settle`]. Прежние
    /// ожидания пересматриваются, когда событий накопилось не меньше, чем
    /// пересматривать: работа линейна по событиям, на сколько бы порций ни
    /// был порезан слив.
    pub(super) fn end_part(&mut self, frontier: u64, next: AfterPart) {
        self.part = false;
        // Сама порция — тоже работа: рубеж мог уйти.
        self.since_settle += 1;
        let reviewed = self.since_settle >= self.pending.len() + self.waiting.len();
        match next {
            AfterPart::Boundary => self.settle(frontier),
            AfterPart::More => {
                if reviewed && self.merge_paid(1) {
                    self.settle_pending(frontier);
                    self.review_found(true);
                }
            }
            AfterPart::Unknown => {
                if self.merge_paid(MERGE_NOW) {
                    if reviewed {
                        self.settle_pending(frontier);
                        self.review_found(true);
                    } else {
                        self.catch_up();
                    }
                }
            }
        }
        while self.pending.len() > MAX_PENDING {
            self.drop_oldest_pending();
        }
    }

    /// Оплачено ли слияние принятым с прошлого: не больше `per_event`
    /// переложенных записей на событие (или хвост мал сам по себе). Нет —
    /// следующий раз цена считается, когда событий станет вдвое больше.
    fn merge_paid(&mut self, per_event: usize) -> bool {
        self.since_merge += 1;
        if self.since_merge < self.next_check {
            return false;
        }
        let new = self.unmerged.iter();
        let cost: usize = new.map(|&i| self.tracks[i].merge_cost()).sum();
        let paid = cost <= self.since_merge.saturating_mul(per_event).max(MERGE_SMALL);
        if !paid {
            self.next_check = self.since_merge.saturating_mul(2);
        }
        paid
    }

    /// Есть принятое, которого читатели ещё не видят.
    pub(super) fn behind(&self) -> bool {
        !self.unmerged.is_empty()
    }

    /// Показать читателям всё принятое (полный пересмотр держателей
    /// прежних ожиданий — по-прежнему в [`Locks::settle`]).
    pub(super) fn catch_up(&mut self) {
        self.merge_new();
        if self.unseen {
            self.settle_part();
        }
    }

    /// Держатели ожиданий самой порции — по принятому к этому моменту.
    fn settle_part(&mut self) {
        self.unseen = false;
        let from = self.part_from.min(self.pending.len());
        let mut pending = std::mem::take(self.pending.get_mut());
        for p in pending.split_off(from) {
            if !self.find_holder(&p) {
                pending.push_back(p);
            } else if let Some(n) = self.pending_of.get_mut(p.track) {
                *n = n.saturating_sub(1);
            }
        }
        *self.pending.get_mut() = pending;
        for (i, thread) in std::mem::take(&mut self.asked) {
            self.refresh_ongoing(i, Some(thread));
        }
    }

    /// Влить принятое во все экземпляры, где оно есть.
    fn merge_new(&mut self) {
        self.since_merge = 0;
        self.next_check = 0;
        for i in std::mem::take(&mut self.unmerged) {
            if let Some(track) = self.tracks.get_mut(i) {
                track.queued = false;
                track.merge();
                if !self.bulk {
                    track.place_hidden();
                }
            }
        }
    }

    /// Начало загрузки файла: блоки идут поток за потоком, рубежа нет —
    /// уточнение держателей откладывается до [`Locks::end_bulk`].
    pub(super) fn begin_bulk(&mut self) {
        self.bulk = true;
        self.saved = false;
        self.losses_loaded = false;
    }

    /// Конец загрузки: все ожидания уточняются одним проходом по полной
    /// истории, `O(W log n)`; держатели идущих ожиданий — тоже.
    ///
    /// `broken` — файл оборван или испорчен, и событий целых потоков может
    /// не быть; значение — конец истории. Верен тогда лишь тот держатель,
    /// которого не меняет ничего непринятое: закрытый исключительный, когда
    /// открытых рядом нет. Остальные неизвестны и такими останутся, а
    /// удержания, открытые в файле, закрываются потерей: для дальнейшего
    /// живого приёма это не держатели.
    pub(super) fn end_bulk(&mut self, broken: Option<u64>) {
        if !self.bulk {
            return;
        }
        self.bulk = false;
        self.merge_new();
        // Сохранённая история пишет каждую «отпущена» без захвата; прежние
        // версии — одну на все, и начало первого удержания неизвестно.
        for track in &mut self.tracks {
            if !self.saved {
                for h in track.hidden.0.iter_mut().filter(|h| !h.placed) {
                    h.placed = true;
                    track.doubt = Some(0);
                }
            }
            track.place_hidden();
        }
        let pending = std::mem::take(self.pending.get_mut());
        for p in &pending {
            if let Some(track) = self.tracks.get_mut(p.track) {
                track.judge_wait(p, &self.facts, |settled| settled || broken.is_none());
            }
        }
        self.pending_of.iter_mut().for_each(|n| *n = 0);
        self.pending_min_final = u64::MAX;
        self.since_settle = 0;
        for i in 0..self.tracks.len() {
            self.refresh_ongoing(i, None);
            if broken.is_some() {
                self.forget_ongoing(i);
            }
        }
        if let Some(end) = broken {
            self.close_all(end);
            self.facts.blind_ns = self.facts.blind_ns.max(end.saturating_add(1));
        }
        self.fresh_from.iter_mut().for_each(|f| *f = u64::MAX);
        self.fresh.clear();
        self.lost_from = None;
        self.losses_loaded = false;
        // Файл принят поверх истории: его потери — и о её ожиданиях.
        self.review_found(false);
    }

    /// Пересчитать держателей идущих ожиданий экземпляра `i` (одного
    /// потока `only` или всех; пишет,
    /// только если они изменились).
    fn refresh_ongoing(&mut self, i: usize, only: Option<u32>) {
        let track = &mut self.tracks[i];
        for k in 0..track.data.ongoing.len() {
            let w = track.data.ongoing[k];
            if only.is_some_and(|t| t != w.thread_id) {
                continue;
            }
            #[cfg(test)]
            {
                self.lookups += 1;
            }
            let (answer, _) = track.judge(&w, &self.facts);
            if (w.holder, w.holders, w.proof) != (answer.holder, answer.holders, answer.proof)
                && let Some(w) = track.data.get_mut().ongoing.get_mut(k)
            {
                answer.put(w);
            }
        }
    }

    /// Закрыть потерей все открытые удержания в момент `end`.
    fn close_all(&mut self, end: u64) {
        for ((thread, key), o) in std::mem::take(&mut self.open) {
            let Some(&i) = self.index.get(&key) else {
                continue;
            };
            for start in o.more.iter().copied().chain(std::iter::once(o.last)) {
                self.tracks[i].lose_open(thread, start, end);
            }
        }
        self.facts.losses.any.add(0, end);
    }

    /// Файл оборван: кончилось ли ожидание и кто держал, неизвестно.
    fn forget_ongoing(&mut self, i: usize) {
        let track = &mut self.tracks[i];
        if track.data.ongoing.iter().any(|w| w.holder.is_some()) {
            for w in &mut track.data.get_mut().ongoing {
                w.holder = None;
            }
        }
    }

    /// Убрать идущее ожидание потока `thread` на `key` (трек и индекс
    /// потока).
    fn clear_ongoing(&mut self, thread: u32, key: LockKey) {
        if let Some(&i) = self.index.get(&key) {
            self.tracks[i].drop_ongoing(thread);
        }
        if let Some(&i) = self.thread_of.get(&thread)
            && self.by_thread[i].ongoing.is_some_and(|w| w.key == key)
        {
            self.by_thread[i].ongoing = None;
        }
    }

    /// Индекс потока (создать при первом ожидании).
    fn thread_index(&mut self, thread: u32) -> usize {
        let by_thread = &mut self.by_thread;
        *self.thread_of.entry(thread).or_insert_with(|| {
            by_thread.push(ThreadIndex {
                thread_id: thread,
                data: CowCell::default(),
                ongoing: None,
            });
            by_thread.len() - 1
        })
    }

    #[cfg(test)]
    pub(super) fn wait(&mut self, thread: u32, key: LockKey, t: u64) {
        self.wait_stacked(thread, key, t, CallstackId::NONE);
    }

    /// Поток `thread` ждёт блокировку `key` с момента `t`; `callstack` —
    /// стек места ожидания.
    pub(super) fn wait_stacked(
        &mut self,
        thread: u32,
        key: LockKey,
        t: u64,
        callstack: CallstackId,
    ) {
        // Поток ждёт одну блокировку за раз: прежние незавершённые
        // ожидания потока (их «захвачена» потеряна) — забыть.
        let stale: Vec<LockKey> = self
            .waiting
            .keys()
            .filter(|&&(th, _)| th == thread)
            .map(|&(_, k)| k)
            .collect();
        for k in stale {
            self.waiting.remove(&(thread, k));
            self.clear_ongoing(thread, k);
        }
        self.waiting.insert((thread, key), (t, None, callstack));
        let i = self.track(key);
        self.touch(i, t);
        self.tracks[i].data.get_mut().ongoing.push(LockWaitSpan {
            thread_id: thread,
            start_ns: t,
            end_ns: OPEN,
            site: None,
            holder: None,
            holders: 0,
            callstack,
            proof: Proof::default(),
        });
        // Порция слива и загрузка файла ищут держателя в конце.
        if self.part {
            self.asked.push((i, thread));
        } else if !self.bulk {
            self.refresh_ongoing(i, Some(thread));
        }
        let ti = self.thread_index(thread);
        self.by_thread[ti].ongoing = Some(ThreadWait {
            start_ns: t,
            end_ns: OPEN,
            key,
        });
    }

    /// Место захвата ждущего потока; колсайт 0 ([`LocationId::NONE`]) —
    /// ожидание отменено (захват не состоялся).
    pub(super) fn mark(&mut self, thread: u32, key: LockKey, site: LocationId) {
        if site == LocationId::NONE {
            if self.waiting.remove(&(thread, key)).is_some() {
                self.clear_ongoing(thread, key);
            }
            return;
        }
        if let Some(w) = self.waiting.get_mut(&(thread, key)) {
            w.1 = Some(site);
            if let Some(&i) = self.index.get(&key)
                && self.tracks[i].find_ongoing(thread).is_some()
            {
                for w in &mut self.tracks[i].data.get_mut().ongoing {
                    if w.thread_id == thread {
                        w.site = Some(site);
                    }
                }
            }
        }
    }

    pub(super) fn obtain(&mut self, thread: u32, key: LockKey, t: u64, shared: bool) {
        let waited = self.waiting.remove(&(thread, key));
        // Что было найдено, пока ожидание шло: начатому до среза истории
        // искать заново бывает не по чему.
        let mut found = Answer {
            holder: None,
            holders: 0,
            proof: Proof::default(),
            #[cfg(test)]
            doubt: None,
        };
        if waited.is_some() {
            if let Some(w) = self.track_of(key).and_then(|t| t.find_ongoing(thread)) {
                found = Answer {
                    holder: w.holder,
                    holders: w.holders,
                    proof: w.proof,
                    #[cfg(test)]
                    doubt: None,
                };
            }
            self.clear_ongoing(thread, key);
        }
        // Ожидание позже захвата — не этого захвата (испорченный поток).
        let waited = waited.filter(|&(start, _, _)| start <= t);
        let i = self.track(key);
        // Прежнее удержание этого потока, закрытое потерей, продлить уже
        // некому — окончательно.
        if self.tracks[i].settle_lost(thread) {
            self.touch(i, 0);
        }
        let mut waited_ns = 0;
        if let Some((start, site, callstack)) = waited {
            waited_ns = t - start;
            let track = &mut self.tracks[i];
            let mut wait = LockWaitSpan {
                thread_id: thread,
                start_ns: start,
                end_ns: t,
                site,
                holder: found.holder,
                holders: found.holders,
                callstack,
                proof: found.proof,
            };
            // Порция слива и загрузка файла ищут держателя в конце.
            let mut settled = false;
            if !(self.part || self.bulk) {
                let (answer, last) = track.judge(&wait, &self.facts);
                answer.put(&mut wait);
                settled = last;
            }
            track.data.get_mut().new_waits.push(wait);
            self.len += 1;
            let ti = self.thread_index(thread);
            self.by_thread[ti].insert(ThreadWait {
                start_ns: start,
                end_ns: t,
                key,
            });
            if !settled {
                self.add_pending(Pending {
                    key,
                    track: i,
                    thread,
                    start_ns: start,
                    end_ns: t,
                });
            }
        }
        self.tracks[i].late |= t < self.facts.cut_ns;
        self.tracks[i].open_hold(LockHold {
            thread_id: thread,
            start_ns: t,
            end_ns: OPEN,
            shared,
            waited_ns,
            lost_end: false,
        });
        self.touch(i, t);
        self.merge_now(i);
        self.len += 1;
        match self.open.entry((thread, key)) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let o = e.get_mut();
                let prev = std::mem::replace(&mut o.last, t);
                o.more.push(prev);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(OpenStarts {
                    last: t,
                    more: Vec::new(),
                });
            }
        }
    }

    /// Ожидания потока (пусто — не ждал или всё ушло из истории).
    pub(super) fn thread_waits(&self, thread: u32) -> ThreadWaits<'_> {
        self.thread_of
            .get(&thread)
            .map(|&i| self.by_thread[i].view())
            .unwrap_or_default()
    }

    /// Экземпляр по ключу.
    pub(super) fn track_of(&self, key: LockKey) -> Option<&LockTrack> {
        self.index.get(&key).map(|&i| &self.tracks[i])
    }

    fn add_pending(&mut self, p: Pending) {
        if !self.bulk && !self.part && self.pending.len() >= MAX_PENDING {
            self.drop_oldest_pending();
        }
        self.pending.get_mut().push_back(p);
        self.pending_of[p.track] += 1;
        self.pending_min_final = self.pending_min_final.min(p.final_at());
    }

    /// Самое старое ожидание больше не уточняется: держатель неизвестен
    /// (у ещё не влитого он не искался вовсе).
    fn drop_oldest_pending(&mut self) {
        let Some(old) = self.pending.get_mut().pop_front() else {
            return;
        };
        self.part_from = self.part_from.saturating_sub(1);
        if let Some(n) = self.pending_of.get_mut(old.track) {
            *n = n.saturating_sub(1);
        }
        if let Some(track) = self.tracks.get_mut(old.track) {
            track.judge_wait(&old, &self.facts, |_| false);
        }
    }

    #[cfg(test)]
    pub(super) fn release(&mut self, thread: u32, key: LockKey, t: u64) {
        self.release_as(thread, key, t, false);
    }

    /// «Отпущена»; `lost` — с флагом формата «конец потерян»
    /// (перечитанная история, [`LockHold::lost_end`]): удержание
    /// закрывается с той же пометкой — окончательно.
    pub(super) fn release_as(&mut self, thread: u32, key: LockKey, t: u64, lost: bool) {
        // Незавершённое ожидание раньше «отпущена» — его «захвачена»
        // потеряна (начатое в тот же момент — уже следующее, не трогаем).
        if self
            .waiting
            .get(&(thread, key))
            .is_some_and(|&(start, _, _)| start < t)
        {
            self.waiting.remove(&(thread, key));
            self.clear_ongoing(thread, key);
        }
        let hidden = HiddenHold {
            from_ns: 0,
            end_ns: t,
            thread_id: thread,
            joined: false,
            placed: false,
        };
        let Some(&i) = self.index.get(&key) else {
            self.hidden.entry(key).or_default().add(hidden);
            return;
        };
        let start = match self.open.get_mut(&(thread, key)) {
            Some(o) => {
                let start = o.last;
                match o.more.pop() {
                    Some(prev) => o.last = prev,
                    None => {
                        self.open.remove(&(thread, key));
                    }
                }
                Some(start)
            }
            None => None,
        };
        let track = &mut self.tracks[i];
        track.late |= t < self.facts.cut_ns;
        let changed = match start {
            Some(start) => {
                track.close_open(thread, start, t, lost);
                Some(start)
            }
            // Захват не открыт: удержание могло быть закрыто потерей — его
            // настоящий конец пришёл теперь.
            None => {
                let found = track.extend_lost(thread, t, lost);
                if let Some((_, end)) = found {
                    // Держал и после потери: за это время о нём не известно
                    // ничего, даже если о самой потере ещё не сообщили.
                    if end < t && !self.facts.losses.of(thread, end, t) {
                        self.note_lost(thread, end, t);
                    }
                } else {
                    // Где началось, найдётся после слияния: захваты этой
                    // порции ещё не на месте.
                    track.add_hidden(hidden);
                    self.review_from.get_or_insert(u64::MAX);
                }
                Some(found.map_or(0, |f| f.0))
            }
        };
        if let Some(start) = changed {
            self.touch(i, start);
        }
        self.merge_now(i);
    }

    /// Захват или «отпущена», выброшенные паузой. Начатое за паузу скрывает
    /// сам промежуток потери, а «отпущена» сверх захватов паузы говорит об
    /// удержании, начатом до неё: если его не видели, это удержание без
    /// захвата.
    pub(super) fn skip(&mut self, thread: u32, key: LockKey, t: u64, released: bool) {
        if !released {
            *self.skipped.entry((thread, key)).or_default() += 1;
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.skipped.entry((thread, key))
        {
            *e.get_mut() -= 1;
            if *e.get() == 0 {
                e.remove();
            }
            return;
        }
        let hidden = HiddenHold {
            from_ns: 0,
            end_ns: t,
            thread_id: thread,
            joined: false,
            placed: false,
        };
        let Some(&i) = self.index.get(&key) else {
            self.hidden.entry(key).or_default().add(hidden);
            return;
        };
        let mut side = self.tracks[i].data.side.iter();
        if !side.any(|h| h.thread_id == thread && h.lost_end) {
            self.tracks[i].add_hidden(hidden);
            self.review_from.get_or_insert(u64::MAX);
            self.touch(i, 0);
        }
    }

    /// Потеря событий потока `thread` в момент `t` (разрыв `seq`, `Gap`,
    /// пауза): открытые удержания закрыть с пометкой «конец потерян» (их
    /// может продлить пришедшее потом «отпущена»), начатые ожидания
    /// забыть. `true` — что-то изменилось.
    pub(super) fn on_loss(&mut self, thread: u32, t: u64) -> bool {
        let stale: Vec<LockKey> = self
            .waiting
            .keys()
            .filter(|&&(th, _)| th == thread)
            .map(|&(_, k)| k)
            .collect();
        let mut changed = !stale.is_empty();
        for k in stale {
            self.waiting.remove(&(thread, k));
            self.clear_ongoing(thread, k);
        }
        if self.open.is_empty() {
            return changed;
        }
        let keys: Vec<LockKey> = self
            .open
            .keys()
            .filter(|&&(th, _)| th == thread)
            .map(|&(_, key)| key)
            .collect();
        for key in keys {
            let Some(o) = self.open.remove(&(thread, key)) else {
                continue;
            };
            let Some(&i) = self.index.get(&key) else {
                continue;
            };
            for start in o.more.iter().copied().chain(std::iter::once(o.last)) {
                changed |= self.tracks[i].lose_open(thread, start, t);
                self.touch(i, start);
            }
        }
        changed
    }

    /// События потока `thread` между `from` и `to` потеряны: держатель,
    /// угаданный по принятому, за это время ненадёжен. Отдельно от
    /// [`Locks::on_loss`]: конец потери бывает известен позже начала.
    pub(super) fn note_lost(&mut self, thread: u32, from: u64, to: u64) {
        let from = from.min(to);
        self.facts.losses.any.add(from, to);
        self.facts
            .losses
            .by_thread
            .entry(thread)
            .or_default()
            .add(from, to);
        self.lost_since(from);
    }

    /// Конец последней известной потери потока.
    pub(super) fn lost_until(&self, thread: u32) -> Option<u64> {
        let spans = self.facts.losses.by_thread.get(&thread)?;
        spans.0.last().map(|s| s.1)
    }

    /// Стала известна потеря, начавшаяся в `from`.
    fn lost_since(&mut self, from: u64) {
        for since in [&mut self.lost_from, &mut self.review_from] {
            *since = Some(since.map_or(from, |s| s.min(from)));
        }
    }

    /// Места потерь для файла: `(поток, промежутки)`, первым — поток 0
    /// (любой). `None` — потерь не было.
    /// Промежутки слитых удержаний без захвата файл иначе не покажет — они
    /// среди потерь ([`Locks::joined_spans`]).
    pub(crate) fn lost_spans(&self) -> Option<Vec<ThreadLosses<'_>>> {
        if self.facts.losses.any.0.is_empty() {
            return None;
        }
        let threads = self.facts.losses.by_thread.iter();
        let mut out: Vec<_> = threads.map(|(&t, s)| (t, &*s.0)).collect();
        out.push((0, &*self.facts.losses.any.0));
        out.sort_unstable_by_key(|s| s.0);
        Some(out)
    }

    /// Удержания без захвата, слитые сверх [`MAX_HIDDEN`]: в файле от них
    /// остаётся одна «отпущена», и промежуток сохраняется как потеря.
    pub(crate) fn joined_spans(&self) -> Vec<(u64, u64)> {
        let hidden = self.tracks.iter().flat_map(|t| &t.hidden.0);
        let joined = hidden.filter(|h| h.joined);
        joined.map(|h| (h.from_ns, h.end_ns)).collect()
    }

    /// Места потерь из файла (они — до событий) — все, какие знала
    /// сохранённая история; прежние потери этой истории остаются.
    pub(super) fn load_lost(&mut self, thread: u32, spans: impl Iterator<Item = (u64, u64)>) {
        self.losses_loaded = true;
        for (from, to) in spans {
            if thread == 0 {
                self.facts.losses.any.add(from.min(to), to);
                self.lost_since(from.min(to));
            } else {
                self.note_lost(thread, from, to);
            }
        }
    }

    /// В файле — сохранённая история, срезанная в `cut_ns` (0 — нет):
    /// удержаний, кончившихся раньше, в ней нет.
    pub(super) fn load_saved(&mut self, cut_ns: u64) {
        self.saved = true;
        self.facts.cut_ns = self.facts.cut_ns.max(cut_ns);
    }

    /// Последний срез истории (0 — не срезалась).
    pub(crate) fn cut_ns(&self) -> u64 {
        self.facts.cut_ns
    }

    /// Загружены ли места потерь: что потеряно до первого блока потока,
    /// файл уже сказал точнее.
    pub(super) fn losses_loaded(&self) -> bool {
        self.losses_loaded
    }

    /// Файл сохранён из истории с потерями. Где они были, старый файл не
    /// хранит: ненадёжна вся история до `end`. В новом места уже загружены
    /// ([`Locks::load_lost`]).
    pub(super) fn note_lost_somewhere(&mut self, end: u64) {
        if self.losses_loaded {
            return;
        }
        self.facts.losses.any.add(0, end);
        self.lost_since(0);
    }

    /// Выход потока `thread` (последний известный момент `t`): как потеря,
    /// но продлевать больше нечему — удержания, закрытые потерей,
    /// окончательны.
    pub(super) fn on_exit(&mut self, thread: u32, t: u64) {
        self.on_loss(thread, t);
        for i in 0..self.tracks.len() {
            if self.tracks[i].settle_lost(thread) {
                self.touch(i, 0);
                self.merge_now(i);
            }
        }
    }

    /// Есть ожидания, ждущие уточнения держателя (тогда [`Locks::settle`]
    /// нужен рубеж потоков).
    #[inline]
    pub(super) fn has_pending(&self) -> bool {
        !self.bulk && !self.pending.is_empty()
    }

    /// Уточнить держателей ожиданий (см. модуль). `frontier` — момент, до
    /// которого всё принято: события раньше него уже не придут.
    ///
    /// Пересматриваются ожидания и идущие ожидания экземпляров, на
    /// которых с прошлого раза что-то захвачено, отпущено или закрыто
    /// потерей раньше конца ожидания; потеря пересматривает и
    /// окончательные ([`Locks::review_found`]). На загрузке файла — ничего
    /// ([`Locks::end_bulk`]).
    pub(super) fn settle(&mut self, frontier: u64) {
        self.settle_pending(frontier);
        self.review_found(false);
    }

    /// Потерянный блок виден только по номеру следующего блока потока, а
    /// тот может прийти через много сливов: держатели ожиданий за это время
    /// уже окончательны. То же — «отпущена» без захвата. Здесь решается
    /// только, какие ожидания спросить: чьё основание ([`Proof`]) узнанное
    /// задело. Остальные просматриваются без поиска удержаний, и
    /// «неизвестные» такими и остаются: молчавший поток ставит под сомнение
    /// всю историю, и таких потоков бывает много.
    /// `paid` — только если событий с прошлого пересмотра не меньше, чем
    /// экземпляров и ожиданий в нём: посреди слива работа остаётся линейной.
    fn review_found(&mut self, paid: bool) {
        let Some(from) = self.review_from.filter(|_| !self.bulk && !self.part) else {
            return;
        };
        let since = |t: &LockTrack| TimeRange::new(t.doubt.map_or(from, |d| d.min(from)), u64::MAX);
        if paid {
            if self.tracks.len() > self.since_review {
                return;
            }
            #[cfg(test)]
            {
                self.review_visits += self.tracks.len();
            }
            let tracks = self.tracks.iter();
            let cost: usize = tracks.map(|t| t.wait_range(since(t)).len()).sum();
            if cost > self.since_review {
                return;
            }
        }
        for track in &mut self.tracks {
            let range = since(track);
            track.doubt = None;
            let last = track.data.wait_reach.last();
            if last.is_none_or(|&end| end < range.start_ns) {
                continue;
            }
            for at in track.wait_range(range) {
                let Some(&w) = track.waits().get(at) else {
                    break;
                };
                #[cfg(test)]
                {
                    self.reviewed += 1;
                }
                if w.holder.is_none() || track.stands(&w, &self.facts) {
                    continue;
                }
                #[cfg(test)]
                {
                    self.lookups += 1;
                }
                let (answer, _) = track.judge(&w, &self.facts);
                track.answer(at, &w, answer);
            }
        }
        self.review_from = None;
        self.since_review = 0;
    }

    /// Пересмотр ожиданий, чей держатель не окончателен, и идущих.
    fn settle_pending(&mut self, frontier: u64) {
        if self.bulk || self.part {
            return;
        }
        self.since_settle = 0;
        self.unseen = false;
        self.merge_new();
        let touched = self
            .fresh
            .iter()
            .any(|&i| self.pending_of.get(i).is_some_and(|&n| n > 0));
        let lost_from = self.lost_from.take();
        let lost = lost_from.is_some();
        if touched || lost || frontier >= self.pending_min_final {
            let mut min_final = u64::MAX;
            let mut pending = std::mem::take(self.pending.get_mut());
            pending.retain(|p| {
                let mut keep = true;
                // Равенство — собственный захват ожидавшего: держателя
                // ожидания этой порции ещё не искали.
                let fresh = self.fresh_from.get(p.track).is_some_and(|&f| f <= p.end_ns);
                if fresh || lost_from.is_some_and(|f| f <= p.end_ns) {
                    keep = !self.find_holder(p);
                }
                // Рубеж дошёл до конца ожидания: нового уже не придёт.
                keep &= frontier < p.final_at();
                if keep {
                    min_final = min_final.min(p.final_at());
                } else if let Some(n) = self.pending_of.get_mut(p.track) {
                    *n = n.saturating_sub(1);
                }
                keep
            });
            // Посреди долгого слива список дорастает до десятков МиБ; после
            // него он снова короткий, и память возвращается.
            if pending.capacity() > PENDING_SPARE.max(pending.len().saturating_mul(4)) {
                pending.shrink_to(pending.len().saturating_mul(2));
            }
            *self.pending.get_mut() = pending;
            self.pending_min_final = min_final;
        }
        for i in std::mem::take(&mut self.fresh) {
            if let Some(f) = self.fresh_from.get_mut(i) {
                *f = u64::MAX;
                if !lost {
                    self.refresh_ongoing(i, None);
                }
            }
        }
        if lost {
            for i in 0..self.tracks.len() {
                self.refresh_ongoing(i, None);
            }
        }
    }

    /// Найти держателя ожидания по принятому к этому моменту; `true` —
    /// окончательный.
    fn find_holder(&mut self, p: &Pending) -> bool {
        #[cfg(test)]
        {
            self.lookups += 1;
        }
        self.tracks
            .get_mut(p.track)
            .is_none_or(|track| track.judge_wait(p, &self.facts, |_| true))
    }

    pub(super) fn tracks(&self) -> &[LockTrack] {
        &self.tracks
    }

    /// Удержаний и законченных ожиданий всего (для предела удержания
    /// истории).
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// Ожидающих уточнения держателя (для тестов).
    #[cfg(test)]
    pub(super) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Сколько удержаний и ожиданий удалит `retain_since(t)`.
    /// `O(экземпляры × классы × log n)`.
    pub(super) fn ending_before(&self, t: u64) -> usize {
        self.tracks.iter().map(|tr| tr.ending_before(t)).sum()
    }

    /// Открытое удержание, после начала которого блокировку захватил
    /// другой, кончилось, а «отпущена» не пришла. Срез удалит тот захват, и
    /// удержание снова казалось бы идущим: закрыть его моментом захвата.
    /// Порядок приёма потоков не важен: двое исключительно не держат.
    /// Кончилось оно до среза, и тот же срез его удалит; опоздавшая
    /// «отпущена» станет удержанием без захвата.
    fn close_replaced(&mut self, cut_ns: u64) {
        self.merge_new();
        let mut ended = Vec::new();
        for (&(thread, key), o) in &self.open {
            let Some(&i) = self.index.get(&key) else {
                continue;
            };
            for &start in o.more.iter().chain(std::iter::once(&o.last)) {
                if let Some(t) = self.tracks[i].replaced(thread, start, cut_ns) {
                    ended.push((thread, key, i, start, t));
                }
            }
        }
        for (thread, key, i, start, t) in ended {
            self.tracks[i].lose_open(thread, start, t);
            self.touch(i, start);
            // Когда из этого промежутка отпустил на самом деле, неизвестно.
            self.note_lost(thread, start, t);
            if let std::collections::hash_map::Entry::Occupied(mut e) =
                self.open.entry((thread, key))
            {
                let o = e.get_mut();
                if o.last != start {
                    o.more.retain(|&s| s != start);
                } else if let Some(prev) = o.more.pop() {
                    o.last = prev;
                } else {
                    e.remove();
                }
            }
        }
    }

    /// Удержание: удалить закончившееся до `cut_ns` (открытые и идущие
    /// остаются) и опустевшие экземпляры.
    /// `O(экземпляры × классы × log n + удалённое)`.
    pub(super) fn retain_since(&mut self, cut_ns: u64) {
        // Держатели — до среза: удержаний, по которым их ищут, после него
        // может не быть (да и номера ожиданий и экземпляров меняются).
        self.close_replaced(cut_ns);
        self.settle(0);
        self.facts.cut_ns = self.facts.cut_ns.max(cut_ns);
        self.facts.losses.retain_since(cut_ns);
        self.hidden.retain(|_, h| {
            h.retain_since(cut_ns);
            !h.0.is_empty()
        });
        let mut removed = 0;
        for t in &mut self.tracks {
            removed += t.retain_since(cut_ns);
        }
        self.len -= removed;
        // Индекс по потокам: префикс, кончившийся до среза (у потока концы
        // монотонны — ровно ожидания с концом раньше `cut_ns`; экземпляр
        // может держать такие дольше, до своего префиксного максимума).
        for t in &mut self.by_thread {
            t.retain_since(cut_ns);
        }
        if self.by_thread.iter().any(ThreadIndex::is_empty) {
            self.by_thread.retain(|t| !t.is_empty());
            self.thread_of.clear();
            for (i, t) in self.by_thread.iter().enumerate() {
                self.thread_of.insert(t.thread_id, i);
            }
        }
        let dead = self.tracks.iter().any(LockTrack::is_empty);
        if dead {
            // Удержание без захвата кончилось позже среза: опоздавшее
            // ожидание о нём спросит.
            for t in self.tracks.iter_mut().filter(|t| t.is_empty()) {
                if !t.hidden.0.is_empty() {
                    self.hidden.insert(t.key, std::mem::take(&mut t.hidden));
                }
            }
            self.tracks.retain(|t| !t.is_empty());
            self.index.clear();
            for (i, t) in self.tracks.iter().enumerate() {
                self.index.insert(t.key, i);
            }
            // Номера экземпляров сдвинулись: все оставшиеся — «с новыми
            // удержаниями», ожидающие пересматриваются при уточнении.
            self.fresh = (0..self.tracks.len()).collect();
            self.fresh_from = vec![0; self.tracks.len()];
        }
        // Начатые до среза и кончившиеся после — уточняются дальше: ответ
        // может стать неизвестным ([`LockTrack::judge`]).
        if dead || self.pending.iter().any(|p| p.end_ns < cut_ns) {
            let index = &self.index;
            let pending = self.pending.get_mut();
            pending.retain_mut(|p| match index.get(&p.key) {
                Some(&i) if p.end_ns >= cut_ns => {
                    p.track = i;
                    true
                }
                _ => false,
            });
            self.pending_of = vec![0; self.tracks.len()];
            self.pending_min_final = u64::MAX;
            for p in self.pending.iter() {
                self.pending_of[p.track] += 1;
                self.pending_min_final = self.pending_min_final.min(p.final_at());
            }
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let entry = |k: usize, v: usize| k + v + 8;
        self.tracks.iter().map(LockTrack::heap_bytes).sum::<usize>()
            + self.tracks.capacity() * std::mem::size_of::<LockTrack>()
            + self.index.capacity() * entry(std::mem::size_of::<LockKey>(), 8)
            + self.waiting.capacity() * entry(16, 24)
            + self.open.capacity() * entry(16, std::mem::size_of::<OpenStarts>())
            + self
                .open
                .values()
                .map(|o| o.more.capacity() * 8)
                .sum::<usize>()
            + self.pending.capacity() * std::mem::size_of::<Pending>()
            + self
                .by_thread
                .iter()
                .map(ThreadIndex::heap_bytes)
                .sum::<usize>()
            + self.by_thread.capacity() * std::mem::size_of::<ThreadIndex>()
            + self.thread_of.capacity() * entry(4, 8)
            + self.pending_of.capacity() * 4
            + self.facts.losses.heap_bytes()
            + self.hidden.capacity() * entry(size_of::<LockKey>(), size_of::<Hidden>())
            + (self.hidden.values())
                .chain(self.tracks.iter().map(|t| &t.hidden))
                .map(|h| h.0.capacity() * size_of::<HiddenHold>())
                .sum::<usize>()
            + (self.fresh_from.capacity() + self.fresh.capacity()) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(instance: u32) -> LockKey {
        LockKey {
            lock: LocationId::from_raw(1),
            instance,
        }
    }

    #[test]
    fn holder_found_when_waiter_block_comes_first() {
        let mut l = Locks::default();
        // Блок ждавшего (поток 1) — раньше блока держателя (поток 2).
        l.wait(1, key(1), 100);
        l.obtain(1, key(1), 500, false);
        l.release(1, key(1), 600);
        l.settle(0);
        l.obtain(2, key(1), 50, false);
        l.release(2, key(1), 500);
        l.settle(0);
        let t = &l.tracks()[0];
        assert_eq!(
            t.holds().to_vec()[0].thread_id,
            2,
            "по времени: {:?}",
            t.holds()
        );
        assert_eq!(t.waits()[0].holder, Some(2));
        assert_eq!(t.waits()[0].holders, 1);
        assert_eq!(t.blocking_hold(&t.waits()[0]).map(|h| h.start_ns), Some(50));
        assert_eq!(l.pending_len(), 0, "держатель подтверждён — окончательно");
    }

    #[test]
    fn pending_wait_is_final_once_every_thread_reached_its_end() {
        let mut l = Locks::default();
        l.wait(1, key(1), 100);
        l.obtain(1, key(1), 500, false);
        l.settle(50);
        assert_eq!(l.pending_len(), 1, "потоки ещё не прошли начало ожидания");
        // Удержание до начала уже не придёт, но захвативший после начала —
        // ещё может: держатель — он.
        l.settle(101);
        assert_eq!(l.pending_len(), 1, "конец ожидания ещё впереди");
        l.obtain(3, key(1), 300, false);
        l.release(3, key(1), 490);
        l.settle(499);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
        l.settle(500);
        assert_eq!(l.pending_len(), 0, "до конца ожидания всё принято");
        // Пришедшее потом удержание (испорченный порядок) не пересматривает
        // окончательное.
        l.obtain(2, key(1), 50, false);
        l.settle(500);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
    }

    #[test]
    fn open_hold_is_not_a_confirmed_holder() {
        let mut l = Locks::default();
        // Поток 1 захватил в 100; его «отпущена» (150) ещё не принята.
        l.obtain(1, key(1), 100, false);
        l.wait(2, key(1), 1_000);
        l.obtain(2, key(1), 1_100, false);
        l.settle(0);
        assert_eq!(l.pending_len(), 1, "открытое удержание не окончательно");
        l.obtain(3, key(1), 900, false);
        l.release(3, key(1), 1_090);
        l.settle(0);
        let w = l.tracks()[0].waits()[0];
        // Поток 3 захватил исключительно — поток 1 уже отпустил.
        assert_eq!((w.holder, w.holders), (Some(3), 1));
        assert_eq!(l.pending_len(), 0, "держатель подтверждён");
        l.release(1, key(1), 150);
        l.settle(0);
        let w = l.tracks()[0].waits()[0];
        assert_eq!((w.holder, w.holders), (Some(3), 1));
        assert_eq!(l.pending_len(), 0, "держатель подтверждён");
    }

    #[test]
    fn holder_search_is_linear_however_the_flush_is_cut() {
        // Слив, порезанный на порции по три события, и список ожиданий,
        // которым рубеж ещё не помог. Порции — по времени (`by_time`) или
        // поток за потоком: время каждый раз начинается заново.
        let run = |rounds: u64, threads: u32, by_time: bool, next: AfterPart| {
            let mut l = Locks::default();
            // Ещё ничего не решено: удержание открыто, «отпущена» далеко.
            l.obtain(1_000, key(1), 1, true);
            let mut events = 1;
            let threads = u64::from(threads);
            for k in 0..rounds * threads {
                let (r, th) = if by_time {
                    (k / threads, k % threads + 1)
                } else {
                    (k % rounds, k / rounds + 1)
                };
                let t = 10 + r * 10_000 + th * 10;
                let th = u32::try_from(th).unwrap();
                l.begin_part();
                l.wait(th, key(1), t);
                l.obtain(th, key(1), t + 7, true);
                l.release(th, key(1), t + 9);
                l.end_part(0, next);
                events += 3;
            }
            assert!(l.pending_len() as u64 >= rounds * threads);
            l.begin_part();
            l.release(1_000, key(1), u64::MAX / 2);
            l.end_part(u64::MAX, AfterPart::Boundary);
            assert_eq!(l.pending_len(), 0);
            (l.lookups, events)
        };
        for (rounds, threads) in [(4_000, 1), (250, 16), (16, 256), (64, 256)] {
            for next in [AfterPart::More, AfterPart::Unknown] {
                for by_time in [true, false] {
                    let (lookups, events) = run(rounds, threads, by_time, next);
                    assert!(
                        lookups <= 2 * events,
                        "{next:?}, {threads} потоков, по времени: {by_time}, \
                         событий {events}: поисков {lookups}"
                    );
                }
            }
        }
    }

    /// Предел списка: память ограничена, а у вытесненных держатель —
    /// «неизвестен», а не тот, кто числился им по неполным данным.
    #[test]
    fn evicted_wait_has_no_holder() {
        let extra = 100;
        let mut l = Locks::default();
        // «Отпущена» потока 9 далеко: до неё ничего не окончательно.
        l.obtain(9, key(1), 1, true);
        for part in 0..(MAX_PENDING + extra).div_ceil(4_096) as u64 {
            l.begin_part();
            for k in part * 4_096..(part + 1) * 4_096 {
                l.wait(1, key(1), 10 + k * 10);
                l.obtain(1, key(1), 15 + k * 10, true);
                l.release(1, key(1), 16 + k * 10);
            }
            l.end_part(0, AfterPart::Unknown);
            assert!(l.pending_len() <= MAX_PENDING);
        }
        l.settle(0);
        let waits = l.tracks()[0].waits();
        let gone = waits.len() - MAX_PENDING;
        assert!(gone >= extra);
        for (i, w) in waits.iter().enumerate() {
            assert_eq!(w.holder, (i >= gone).then_some(9), "{i} из {gone}");
        }
    }

    /// Вытеснение посреди порции: её собственные ожидания узнают
    /// держателей, хотя прежние ещё не пересматривались.
    #[test]
    fn eviction_inside_a_part_keeps_its_own_waits() {
        let mut l = Locks::default();
        l.obtain(9, key(1), 1, true);
        for k in 0..100 {
            l.wait(1, key(1), 10 + k * 10);
            l.obtain(1, key(1), 15 + k * 10, true);
            l.release(1, key(1), 16 + k * 10);
        }
        l.settle(0);
        assert_eq!(l.pending_len(), 100);
        l.begin_part();
        l.wait(2, key(1), 5_000);
        l.obtain(2, key(1), 5_100, true);
        l.drop_oldest_pending();
        l.end_part(0, AfterPart::Unknown);
        assert_eq!(l.tracks()[0].waits().last().unwrap().holder, Some(9));
    }

    /// Удержание в начале ожидания срезано с историей: найденный по нему
    /// держатель остаётся, хотя на экземпляре случилось новое.
    #[test]
    fn retention_does_not_change_a_found_holder() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 50, true);
        l.release(2, key(1), 120);
        l.wait(1, key(1), 100);
        l.obtain(1, key(1), 500, false);
        l.settle(0);
        l.retain_since(200);
        l.obtain(3, key(1), 300, true);
        l.release(3, key(1), 490);
        l.settle(0);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(2));
        // Терял кто-то после «отпущена» читателя — не важно; раньше — мог
        // держать дольше, а искать уже не по чему.
        l.note_lost(7, 600, 900);
        l.settle(0);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(2));
        l.note_lost(7, 10, 60);
        l.settle(0);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Удержание закрыто потерей раньше начала ожидания (пауза): открытым
    /// оно больше не числится, и держатель пересматривается.
    #[test]
    fn hold_closed_by_a_loss_is_no_longer_the_holder() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 50, false);
        l.wait(1, key(1), 100);
        l.settle(0);
        assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, Some(2));
        l.on_loss(2, 80);
        l.settle(0);
        assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, None);
    }

    /// Удержание, закрытое потерей, после выхода потока остаётся видимым.
    #[test]
    fn exit_in_a_later_part_keeps_the_lost_hold_visible() {
        let mut l = Locks::default();
        l.begin_part();
        l.obtain(1, key(1), 10, false);
        l.on_loss(1, 20);
        l.end_part(0, AfterPart::Boundary);
        l.begin_part();
        l.on_exit(1, 30);
        l.end_part(0, AfterPart::Boundary);
        assert_eq!(l.tracks()[0].hold_count(), 1);
    }

    #[test]
    fn first_of_equal_holds_does_not_depend_on_the_order_of_arrival() {
        for threads in [[3, 4], [4, 3]] {
            let mut l = Locks::default();
            for th in threads {
                l.obtain(th, key(1), 300, true);
                l.release(th, key(1), 300);
            }
            l.wait(1, key(1), 100);
            l.obtain(1, key(1), 500, false);
            l.settle(0);
            assert_eq!(l.tracks()[0].waits()[0].holder, Some(3), "{threads:?}");
        }
    }

    /// Потеря стала известна позже догадки о держателе: догадка снята.
    #[test]
    fn loss_reported_later_takes_the_guess_back() {
        let mut l = Locks::default();
        l.wait(1, key(1), 100);
        l.obtain(1, key(1), 500, false);
        l.obtain(3, key(1), 300, false);
        l.release(3, key(1), 490);
        l.settle(0);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
        l.note_lost(4, 90, 200);
        l.settle(0);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Потеря стала известна, когда держатель был уже окончателен: догадка
    /// снята, а подтверждённый и вытесненный («неизвестен») — как были.
    #[test]
    fn loss_reported_after_the_holder_is_final_takes_the_guess_back() {
        let mut l = Locks::default();
        // Догадка: первый захвативший.
        l.wait(1, key(1), 100);
        l.obtain(3, key(1), 300, false);
        l.release(3, key(1), 490);
        l.obtain(1, key(1), 500, false);
        l.release(1, key(1), 510);
        // Держатель виден.
        l.obtain(3, key(2), 120, false);
        l.wait(1, key(2), 520);
        l.release(3, key(2), 600);
        l.obtain(1, key(2), 610, false);
        // Вытеснено из списка уточнения.
        l.obtain(5, key(3), 100, true);
        l.wait(1, key(3), 620);
        l.obtain(1, key(3), 700, false);
        l.settle(510);
        assert_eq!(l.pending_len(), 1, "первые два окончательны");
        l.drop_oldest_pending();
        let holders = |l: &Locks| {
            let first = l.tracks().iter().map(|t| t.waits()[0].holder);
            first.collect::<Vec<_>>()
        };
        assert_eq!(holders(&l), [Some(3), Some(3), None]);
        l.note_lost(4, 90, 2_000);
        l.settle(0);
        assert_eq!(holders(&l), [None, Some(3), None]);
    }

    /// Долго молчавший поток терял события: удержание ищется заново только
    /// у него, а не у всей истории.
    #[test]
    fn late_loss_searches_only_for_the_holds_of_the_loser() {
        let mut l = Locks::default();
        for k in 0..1_000 {
            let t = 100 + k * 100;
            let holder = if k == 500 { 7 } else { 9 };
            l.obtain(holder, key(1), t, false);
            l.wait(1, key(1), t + 10);
            l.release(holder, key(1), t + 20);
            l.obtain(1, key(1), t + 30, false);
            l.release(1, key(1), t + 40);
        }
        l.settle(200_000);
        assert_eq!(l.pending_len(), 0);
        let before = l.lookups;
        // Удержание потока 7 — [50 100, 50 120], ожидание — с 50 110.
        l.note_lost(8, 5, 150_000);
        l.settle(200_000);
        assert_eq!(l.lookups, before, "терявший никого не держал");
        let unknown = |l: &Locks| {
            let waits = l.tracks()[0].waits();
            waits.iter().filter(|w| w.holder.is_none()).count()
        };
        assert_eq!(unknown(&l), 0);
        // О двух потерях стало известно сразу: важна ранняя.
        l.note_lost(7, 50_105, 50_106);
        l.note_lost(7, 90_000, 150_000);
        l.settle(200_000);
        assert_eq!((l.lookups - before, unknown(&l)), (1, 1));
        // Потерянное потоком 7 уже учтено.
        l.obtain(7, key(2), 60_000, false);
        l.wait(1, key(2), 60_010);
        l.release(7, key(2), 60_020);
        l.obtain(1, key(2), 60_030, false);
        l.settle(200_000);
        let before = l.lookups;
        l.note_lost(8, 5, 150_000);
        l.settle(200_000);
        assert_eq!(l.lookups, before);
    }

    /// Ожидание, начатое до среза и кончившееся после, поздняя потеря тоже
    /// лишает держателя: догадку — чья угодно, видимого — его собственная.
    #[test]
    fn late_loss_reaches_the_waits_across_the_cut() {
        for (covering, loser, want) in [(false, 7, None), (true, 7, Some(3)), (true, 3, None)] {
            let mut l = Locks::default();
            let from = if covering { 50 } else { 150 };
            l.obtain(3, key(1), from, false);
            l.release(3, key(1), 400);
            l.wait(1, key(1), 100);
            l.obtain(1, key(1), 500, false);
            l.release(1, key(1), 510);
            l.settle(1_000);
            l.retain_since(450);
            assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
            l.note_lost(loser, 60, 2_000);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want, "{covering} {loser}");
        }
    }

    /// Читатель терял события, пока шло ожидание: кто отпустил последним, не
    /// показать — ни его, ни другого читателя; и до среза, и после.
    #[test]
    fn late_loss_of_a_reader_leaves_no_last_reader() {
        for (lost_from, cut) in [(60, None), (150, None), (150, Some(450))] {
            let mut l = Locks::default();
            l.obtain(3, key(1), 50, true);
            l.obtain(4, key(1), 90, true);
            l.wait(1, key(1), 100);
            l.release(4, key(1), 490);
            l.release(3, key(1), 495);
            l.obtain(1, key(1), 500, false);
            l.settle(1_000);
            assert_eq!(l.pending_len(), 0);
            let w = l.tracks()[0].waits()[0];
            assert_eq!((w.holder, w.holders), (Some(3), 2));
            if let Some(cut) = cut {
                l.retain_since(cut);
            }
            l.on_loss(3, lost_from);
            l.note_lost(3, lost_from, 2_000);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, None, "{lost_from} {cut:?}");
        }
    }

    /// Потеря до последнего исключительного захвата и потеря после «отпущена»
    /// последнего читателя ответа не касаются.
    #[test]
    fn loss_outside_the_proof_keeps_the_last_reader() {
        for (from, to, want) in [
            (10, 40, Some(3)),
            (410, 600, Some(3)),
            (10, 60, None),
            (390, 600, None),
        ] {
            let mut l = Locks::default();
            l.obtain(2, key(1), 50, false);
            l.release(2, key(1), 55);
            l.obtain(3, key(1), 70, true);
            l.obtain(4, key(1), 80, true);
            l.wait(1, key(1), 100);
            l.release(4, key(1), 300);
            l.release(3, key(1), 400);
            l.obtain(1, key(1), 500, false);
            l.settle(1_000);
            l.note_lost(7, from, to);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want, "{from} {to}");
        }
    }

    /// Настоящее расписание `RwLock`: события `(время, поток, экземпляр,
    /// действие)` по времени.
    #[derive(Copy, Clone, Debug, PartialEq)]
    enum Act {
        Wait,
        Obtain(bool),
        Release,
    }

    /// Кого верно назвать держателем ожидания `(поток, начало, конец)`.
    fn truth(log: &[(u64, u32, u32, Act)], instance: u32, w: &LockWaitSpan) -> Vec<u32> {
        let mut held: Vec<(u32, bool)> = Vec::new();
        let on = log.iter().filter(|e| e.2 == instance);
        for e in on.clone().filter(|e| e.0 < w.start_ns) {
            match e.3 {
                Act::Obtain(shared) => held.push((e.1, shared)),
                Act::Release => held.retain(|h| h.0 != e.1),
                Act::Wait => {}
            }
        }
        held.retain(|h| h.0 != w.thread_id);
        let after = on.filter(|e| e.0 > w.start_ns && e.0 < w.end_ns && e.1 != w.thread_id);
        if held.is_empty() {
            let mut taken = after.filter(|e| matches!(e.3, Act::Obtain(_)));
            return taken.next().map(|e| e.1).into_iter().collect();
        }
        // Пережившие ожидание — все; иначе — отпустивший последним.
        let mut last = None;
        for e in after.filter(|e| e.3 == Act::Release) {
            if let Some(i) = held.iter().position(|h| h.0 == e.1) {
                last = Some(held.swap_remove(i).0);
            }
        }
        match last {
            Some(last) if held.is_empty() => vec![last],
            _ => held.iter().map(|h| h.0).collect(),
        }
    }

    /// Случайный эталон: два экземпляра, запись с середины, потери, приём
    /// поток за потоком с уточнением в любом месте — и между «отпущена» и
    /// «захвачена», — срез в случайный момент, ожидания идут через него.
    /// Когда о потерях известно всё, назван либо настоящий держатель, либо
    /// никто.
    #[test]
    fn named_holder_is_the_real_one_whatever_was_lost() {
        let rounds = std::env::var("PROF_HOLDER_ROUNDS").ok();
        let rounds = rounds.and_then(|r| r.parse().ok()).unwrap_or(20_000u64);
        // [без потерь, с потерями]: ожиданий, из них без держателя, неверных.
        let mut seen = [[0u32; 3]; 2];
        let mut why = std::collections::BTreeMap::<_, u32>::new();
        for round in 0..rounds {
            let mut rng = Rng((round + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let lossy = round % 4 != 0;
            // Расписание.
            let mut log = Vec::new();
            let mut held = [None::<u32>; 6];
            let mut waits = [None::<(u32, bool)>; 6];
            let mut holders: [Vec<(usize, bool)>; 2] = [Vec::new(), Vec::new()];
            let mut t = 100;
            for _ in 0..60 + rng.below(60) {
                t += 1 + rng.below(20);
                let th = 1 + rng.below(5) as usize;
                let id = th as u32;
                if let Some(i) = held[th].take() {
                    holders[i as usize].retain(|h| h.0 != th);
                    log.push((t, id, i, Act::Release));
                    continue;
                }
                let (i, shared) =
                    waits[th].unwrap_or_else(|| (rng.below(2) as u32, rng.below(2) == 0));
                let on = &mut holders[i as usize];
                if on.iter().all(|h| shared && h.1) {
                    on.push((th, shared));
                    held[th] = Some(i);
                    waits[th] = None;
                    log.push((t, id, i, Act::Obtain(shared)));
                } else if waits[th].is_none() {
                    waits[th] = Some((i, shared));
                    log.push((t, id, i, Act::Wait));
                }
            }
            // Приём: сливами, в каждом — потоки в случайном порядке.
            let begin = 100 + rng.below(100);
            let mut lost = [(0u64, 0u64); 6];
            if lossy {
                for _ in 0..1 + rng.below(3) {
                    let from = 100 + rng.below(t);
                    lost[1 + rng.below(5) as usize] = (from, from + rng.below(200));
                }
            }
            // Последняя «отпущена» потока потеряна, и сказать о том некому.
            let mute = 1 + rng.below(5) as u32;
            let end = log.iter().rfind(|e| e.1 == mute);
            let mute = end
                .filter(|e| round % 8 >= 6 && e.3 == Act::Release)
                .map(|e| (e.1, e.0));
            let mut l = Locks::default();
            let mut last = [begin; 6];
            let mut gap = [false; 6];
            let (mut from, mut settled) = (begin, 0);
            while from <= t {
                let to = from + 1 + rng.below(300);
                let first = rng.below(5) as usize;
                let part = rng.below(2) == 0;
                if part {
                    l.begin_part();
                }
                for k in 0..5 {
                    let th = 1 + (first + k) % 5;
                    let mine = log.iter().filter(|e| e.1 as usize == th);
                    for &(at, id, i, act) in mine.filter(|e| e.0 >= from && e.0 < to) {
                        if mute == Some((id, at)) {
                            continue;
                        }
                        if at >= lost[th].0 && at < lost[th].1 {
                            gap[th] = true;
                            continue;
                        }
                        if std::mem::take(&mut gap[th]) {
                            l.on_loss(id, last[th]);
                            l.note_lost(id, last[th], at);
                        }
                        last[th] = at;
                        match act {
                            Act::Wait => l.wait(id, key(i), at),
                            Act::Obtain(shared) => l.obtain(id, key(i), at, shared),
                            Act::Release => l.release(id, key(i), at),
                        }
                        if !part && rng.below(8) == 0 {
                            l.settle(settled);
                        }
                    }
                }
                if part {
                    l.end_part(settled, AfterPart::Unknown);
                }
                l.settle(settled);
                settled = to;
                from = to;
                if rng.below(4) == 0 {
                    l.retain_since(settled.saturating_sub(rng.below(400)));
                }
            }
            for th in 1..6 {
                if gap[th] {
                    l.on_loss(th as u32, last[th]);
                    l.note_lost(th as u32, last[th], t + 1);
                }
            }
            l.settle(t + 1);
            let seen = &mut seen[usize::from(lossy)];
            for track in l.tracks() {
                let instance = track.key().instance;
                for w in track.waits().iter().chain(track.ongoing_waits()) {
                    let want = truth(&log, instance, w);
                    seen[0] += 1;
                    match w.holder {
                        None => {
                            seen[1] += 1;
                            // Причину называет снявший имя; окончательное
                            // могло быть снято раньше и по другой.
                            let again = track.judge(w, &l.facts).0;
                            let reason = match again.doubt {
                                Some(doubt) => format!("{doubt:?}"),
                                None if again.holder.is_some() => "раньше".into(),
                                None if want.is_empty() => "никто не держал".into(),
                                // Никого не видно: захватил до начала записи.
                                None if want.iter().any(|&h| {
                                    let mut old = log.iter().filter(|e| e.0 < begin);
                                    old.rfind(|e| e.1 == h).is_some_and(|e| {
                                        e.2 == instance && matches!(e.3, Act::Obtain(_))
                                    })
                                }) =>
                                {
                                    "держит с до записи".into()
                                }
                                None => "прочее".into(),
                            };
                            *why.entry((lossy, mute.is_some(), reason)).or_default() += 1;
                        }
                        Some(h) if want.contains(&h) => {}
                        // Идёт, а замолчавший на вид ещё держит: отличить
                        // нечем, пока его не сменили.
                        Some(h)
                            if w.is_ongoing() && mute.is_some_and(|m| m.0 == h) && {
                                let on = |e: &&(u64, u32, u32, Act)| e.2 == instance;
                                let taken = log
                                    .iter()
                                    .filter(on)
                                    .rfind(|e| e.1 == h && matches!(e.3, Act::Obtain(_)));
                                taken.is_some_and(|&(from, _, _, mine)| {
                                    !log.iter().filter(on).any(|e| {
                                        let gone = lost[e.1 as usize];
                                        e.1 != h
                                            && e.0 > from.max(begin - 1)
                                            && !(e.0 >= gone.0 && e.0 < gone.1)
                                            && matches!(e.3, Act::Obtain(_))
                                            && (mine, e.3) != (Act::Obtain(true), Act::Obtain(true))
                                    })
                                })
                            } => {}
                        Some(_) => {
                            seen[2] += 1;
                            println!("круг {round}, экземпляр {instance}: {w:?}, на деле {want:?}");
                        }
                    }
                }
            }
        }
        println!("[ожиданий, неизвестных, неверных] без потерь и с ними: {seen:?}");
        println!("(потери, замолчавший, причина) → неизвестных: {why:?}");
        let other = |k: &&(bool, bool, String)| !k.0 && matches!(&*k.2, "прочее" | "раньше");
        assert_eq!(why.keys().find(other), None, "{why:?}");
        let [clean, lossy] = seen;
        assert_eq!((clean[2], lossy[2]), (0, 0), "назван не тот");
        assert!(u64::from(lossy[0]) > rounds, "проверено мало: {seen:?}");
        assert!(
            clean[1] * 10 < clean[0],
            "без потерь держатель известен: {seen:?}"
        );
        assert!(
            lossy[1] * 2 < lossy[0],
            "с потерями — чаще известен: {seen:?}"
        );
    }

    /// Много экземпляров и потеря в каждой порции: обход всех экземпляров
    /// тоже оплачен событиями.
    #[test]
    fn review_of_many_locks_is_paid_by_events() {
        let mut l = Locks::default();
        let locks = 2_000;
        for i in 0..locks {
            let t = 10 + u64::from(i) * 100;
            l.obtain(9, key(i), t, false);
            l.wait(1, key(i), t + 10);
            l.release(9, key(i), t + 20);
            l.obtain(1, key(i), t + 30, false);
            l.release(1, key(i), t + 40);
        }
        l.settle(u64::MAX);
        let (before, parts) = (l.review_visits, 4_000u64);
        for k in 0..parts {
            let t = 1_000_000 + k * 100;
            l.begin_part();
            l.obtain(9, key(0), t, false);
            l.release(9, key(0), t + 10);
            l.note_lost(7, t, t + 1);
            l.end_part(0, AfterPart::Unknown);
        }
        let visits = l.review_visits - before;
        assert!(
            visits as u64 <= 4 * 2 * parts,
            "обойдено экземпляров {visits}"
        );
    }

    /// Поздняя потеря меняет держателя, не дожидаясь границы слива, как
    /// только пересмотр оплачен.
    #[test]
    fn late_loss_is_reviewed_before_the_flush_ends() {
        let mut l = Locks::default();
        l.wait(1, key(1), 100);
        l.obtain(3, key(1), 200, false);
        l.release(3, key(1), 300);
        l.obtain(1, key(1), 310, false);
        l.settle(1_000);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
        l.begin_part();
        for k in 0..100 {
            l.obtain(9, key(2), 2_000 + k * 10, false);
            l.release(9, key(2), 2_005 + k * 10);
        }
        l.note_lost(7, 50, 150);
        l.end_part(0, AfterPart::Unknown);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Ожидание ещё идёт, а начало его уже за срезом: потеря, о которой
    /// узнали теперь, лишает держателя и его — иначе он остался бы и после
    /// конца ожидания.
    #[test]
    fn late_loss_reaches_the_ongoing_wait_across_the_cut() {
        // Удержание потока 3, кто терял и с какого момента, ответ.
        for (hold, loser, from, want) in [
            (150, 7, 60, None),
            (50, 7, 60, Some(3)),
            (50, 3, 60, None),
            (50, 3, 160, Some(3)),
        ] {
            let mut l = Locks::default();
            l.obtain(3, key(1), hold, false);
            l.wait(1, key(1), 100);
            l.settle(300);
            l.retain_since(250);
            let ongoing = |l: &Locks| l.tracks()[0].ongoing_waits()[0].holder;
            assert_eq!(ongoing(&l), Some(3));
            l.on_loss(loser, from);
            l.note_lost(loser, from, 400);
            l.settle(400);
            assert_eq!(ongoing(&l), want, "{hold} {loser} {from}");
            if loser != 3 {
                l.release(3, key(1), 450);
            }
            l.obtain(1, key(1), 500, false);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want);
        }
    }

    /// «Отпущена» без захвата пришла, когда догадка была уже окончательна, и
    /// ничего не потеряно: поток держал с начала записи — догадка снята.
    #[test]
    fn late_release_without_obtain_takes_the_final_guess_back() {
        let mut l = Locks::default();
        l.wait(1, key(1), 100);
        l.obtain(3, key(1), 200, true);
        l.release(3, key(1), 300);
        l.obtain(1, key(1), 310, true);
        l.settle(1_000);
        assert_eq!(l.pending_len(), 0);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
        l.release(4, key(1), 1_100);
        l.settle(1_200);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Удержание закрыла потеря, держатель без него стал окончательным, а
    /// потом пришла его «отпущена»: оно длилось и в начале ожидания — и
    /// после него мог держать кто угодно.
    #[test]
    fn late_release_of_a_lost_hold_takes_the_holder_back() {
        for noted in [false, true] {
            let mut l = Locks::default();
            l.obtain(4, key(1), 50, true);
            l.on_loss(4, 60);
            if noted {
                l.note_lost(4, 60, 70);
            }
            l.obtain(3, key(1), 80, true);
            l.wait(1, key(1), 100);
            l.release(3, key(1), 200);
            l.obtain(1, key(1), 500, false);
            l.settle(600);
            let holder = |l: &Locks| l.tracks()[0].waits()[0].holder;
            assert_eq!(holder(&l), (!noted).then_some(3));
            l.release(4, key(1), 490);
            l.settle(700);
            assert_eq!(holder(&l), None);
        }
    }

    /// Ожидание идёт через срез, а читатель 4, терявший события, отпустил
    /// позже читателя 3: назвать третьего нельзя, когда бы ни узнали о
    /// потере и на каком бы её месте ни прошёл срез.
    #[test]
    fn lost_reader_across_the_cut_never_names_the_other() {
        for (loss, wait_first) in [((110, 120), true), ((90, 95), false)] {
            for cut in [105, 150] {
                let mut l = Locks::default();
                l.obtain(4, key(1), 50, true);
                l.obtain(3, key(1), 80, true);
                if wait_first {
                    l.wait(1, key(1), 100);
                }
                l.on_loss(4, loss.0);
                l.note_lost(4, loss.0, loss.1);
                if !wait_first {
                    l.wait(1, key(1), 100);
                }
                l.release(3, key(1), 200);
                l.settle(300);
                l.retain_since(cut);
                l.release(4, key(1), 490);
                l.settle(495);
                assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, None);
                l.obtain(1, key(1), 500, false);
                l.settle(700);
                let w = l.tracks()[0].waits()[0];
                assert_eq!(w.holder, None, "{loss:?}, срез {cut}");
            }
        }
    }

    /// «Отпущена» без захвата позже видимого читателя: держал он дольше или
    /// нет, неизвестно. Раньше — видимый и был последним.
    #[test]
    fn hidden_reader_may_outlive_the_visible_one() {
        for (end, want) in [(150, Some(3)), (490, None)] {
            let mut l = Locks::default();
            l.obtain(3, key(1), 80, true);
            l.wait(1, key(1), 100);
            l.release(4, key(1), end.min(199));
            l.release(3, key(1), 200);
            if end > 200 {
                l.release(4, key(1), end);
            }
            l.obtain(1, key(1), 500, false);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want, "{end}");
        }
    }

    /// Захват просто не записан, без потери: исключительный захват раньше
    /// него ничего о нём не говорит, а позже него — был бы невозможен.
    #[test]
    fn hidden_hold_after_a_writer_still_hides_the_holder() {
        for (later_writer, want) in [(false, None), (true, Some(3))] {
            let mut l = Locks::default();
            l.obtain(2, key(1), 50, false);
            l.release(2, key(1), 55);
            l.wait(1, key(1), 100);
            l.obtain(3, key(1), 200, true);
            l.release(3, key(1), 300);
            l.obtain(1, key(1), 500, false);
            l.release(1, key(1), 510);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
            // Держал потом (после захвата в 500) — или уже тогда.
            l.release(4, key(1), if later_writer { 700 } else { 150 });
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want);
        }
    }

    /// Запись началась посреди удержания, а терял поток позже: удержание
    /// старше потери.
    #[test]
    fn hidden_hold_is_older_than_the_last_loss() {
        let mut l = Locks::default();
        l.obtain(3, key(1), 80, true);
        l.wait(1, key(1), 100);
        l.release(3, key(1), 150);
        l.obtain(1, key(1), 500, false);
        l.note_lost(4, 200, 210);
        l.release(4, key(1), 490);
        l.settle(1_000);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Короткие чтения не прячут длинного читателя, хоть их тысячи; когда
    /// их больше, чем смотрит поиск, держатель неизвестен, а не чужой.
    #[test]
    fn short_reads_do_not_hide_the_long_reader() {
        let ask = |short: u32, hold: u64, step: u64| {
            let mut l = Locks::default();
            l.begin_part();
            l.obtain(4, key(1), 10, true);
            for k in 0..short {
                let t = 20 + u64::from(k) * step;
                l.obtain(10 + k, key(1), t, true);
                l.release(10 + k, key(1), t + hold);
            }
            let s = 20 + u64::from(short) * step;
            l.obtain(3, key(1), s + 5, true);
            l.wait(1, key(1), s + 10);
            l.release(3, key(1), s + 200);
            l.release(4, key(1), s + 900);
            l.obtain(1, key(1), s + 910, false);
            l.end_part(0, AfterPart::Boundary);
            l.settle(u64::MAX);
            l.tracks()[0].waits()[0].holder
        };
        // Один поток за другим по 30 нс — класс короче, чем у длинного.
        for short in [100, 255, 256, 300, 5_000] {
            assert_eq!(ask(short, 30, 50), Some(4), "{short}");
        }
        // Все разом и одного класса с длинным.
        assert_eq!(ask(1_000, 150, 0), Some(4));
        assert_eq!(ask(5_000, 150, 0), None);
    }

    /// Подключились посреди удержания 4, а отпустил он в тот же тик, в
    /// который ждавший захватил: захват этого тика — уже после.
    #[test]
    fn hidden_release_in_the_tick_of_the_next_writer() {
        for first in [false, true] {
            for reader in [80, 150] {
                for start in [0, 500] {
                    let mut l = Locks::default();
                    l.obtain(3, key(1), reader, true);
                    l.release(3, key(1), 200);
                    if first {
                        l.release(4, key(1), 500);
                    }
                    l.wait(1, key(1), 100);
                    l.obtain(1, key(1), 500, false);
                    l.release(1, key(1), 510);
                    if !first {
                        l.release(4, key(1), 500);
                    }
                    l.settle(start + 10_000);
                    assert_eq!(l.tracks()[0].waits()[0].holder, None);
                }
            }
        }
    }

    /// Двое читали, один потерял события в тот самый момент, когда другой
    /// отпустил: он мог держать и дальше.
    #[test]
    fn loss_that_starts_when_the_last_reader_ends() {
        for (lost, other) in [(4, 3), (3, 4)] {
            let mut l = Locks::default();
            l.obtain(lost, key(1), 50, true);
            l.obtain(other, key(1), 60, true);
            l.wait(1, key(1), 100);
            l.release(other, key(1), 200);
            l.on_loss(lost, 200);
            l.note_lost(lost, 200, 490);
            l.obtain(1, key(1), 480, false);
            l.release(1, key(1), 485);
            l.settle(10_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, None, "терял {lost}");
        }
    }

    /// «Отпущена» потока 2 потеряна, и он замолчал; что он давно не держит,
    /// видно лишь по захвату потока 3, а его удаляет срез.
    #[test]
    fn cut_does_not_revive_a_replaced_hold() {
        for shared in [false, true] {
            for start in [80, 120] {
                for part in [false, true] {
                    let mut l = Locks::default();
                    if part {
                        l.begin_part();
                    }
                    l.obtain(2, key(1), 10, shared);
                    l.obtain(3, key(1), 50, false);
                    l.release(3, key(1), 60);
                    if start == 80 {
                        l.wait(1, key(1), start);
                    }
                    l.obtain(4, key(1), 90, false);
                    l.release(4, key(1), 150);
                    if part {
                        l.end_part(0, AfterPart::Boundary);
                    }
                    l.retain_since(100);
                    if part {
                        l.begin_part();
                    }
                    if start == 120 {
                        l.wait(1, key(1), start);
                    }
                    l.obtain(1, key(1), 200, false);
                    if part {
                        l.end_part(0, AfterPart::Boundary);
                    }
                    l.settle(1_000);
                    let track = &l.tracks()[0];
                    assert_eq!(track.waits()[0].holder, Some(4), "{shared} {start} {part}");
                    assert!(!track.holds().any(|h| h.thread_id == 2));
                }
            }
        }
    }

    /// Срез не закрывает того, кто ещё держит, а закрытого раньше времени
    /// уточняет опоздавшая «отпущена»; вложенное чтение закрывается само.
    #[test]
    fn cut_closes_only_what_was_replaced() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 10, true);
        l.obtain(3, key(1), 50, true);
        l.release(3, key(1), 60);
        l.retain_since(100);
        assert!(l.tracks()[0].holds().any(|h| h.end_ns == OPEN));
        l.release(2, key(1), 110);
        // Блок потока 2 с «отпущена» (190) — после блока потока 3.
        l.obtain(2, key(1), 120, true);
        l.obtain(2, key(1), 130, true);
        l.obtain(3, key(1), 195, false);
        l.release(3, key(1), 197);
        l.retain_since(198);
        assert!(l.open.is_empty());
        l.obtain(2, key(1), 199, true);
        l.retain_since(200);
        assert_eq!(l.open.len(), 1);
        let ends = |l: &Locks| l.tracks()[0].holds().map(|h| h.end_ns).collect::<Vec<_>>();
        assert_eq!(ends(&l), [OPEN]);

        let mut l = Locks::default();
        l.obtain(2, key(1), 120, false);
        l.obtain(3, key(1), 195, false);
        l.retain_since(196);
        l.release(2, key(1), 190);
        // Удержание целиком до среза; следующий срез его убирает.
        l.settle(1_000);
        l.retain_since(196);
        assert_eq!(ends(&l), [OPEN]);
        assert!(l.tracks()[0].holds().all(|h| h.thread_id == 3));
    }

    /// Писатель глубже, чем смотрит поиск, — за сотнями коротких чтений:
    /// читатель, которого он сменил, держателем не называется, а срез его
    /// закрывает.
    #[test]
    fn writer_behind_many_reads_still_ends_the_open_reader() {
        for (release, cut, want) in [
            (None, None, None),
            (Some(40), None, Some(4)),
            (None, Some(17_500), Some(4)),
        ] {
            let mut l = Locks::default();
            l.obtain(2, key(1), 10, true);
            if let Some(t) = release {
                l.release(2, key(1), t);
            }
            l.obtain(3, key(1), 50, false);
            l.release(3, key(1), 60);
            for k in 0..300 {
                l.obtain(5, key(1), 100 + k * 60, true);
                l.release(5, key(1), 130 + k * 60);
            }
            if let Some(cut) = cut {
                l.retain_since(cut);
                assert!(l.open.is_empty());
            }
            l.obtain(4, key(1), 20_000, true);
            l.wait(1, key(1), 20_100);
            l.settle(0);
            // Позже начала ожидания писателей ещё нет: последний известен.
            assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, Some(4));
            l.release(4, key(1), 21_000);
            l.obtain(1, key(1), 21_010, false);
            l.settle(30_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want, "{release:?} {cut:?}");
        }
    }

    /// Ждавший захватил, а «отпущена» держателя не пришла: кто отпустил
    /// последним, неизвестно, пока она не придёт.
    #[test]
    fn open_holder_of_a_finished_wait_is_unknown() {
        for (release, want) in [(None, None), (Some(150), Some(3)), (Some(205), Some(2))] {
            for shared in [false, true] {
                let mut l = Locks::default();
                l.obtain(2, key(1), 10, shared);
                if shared {
                    l.obtain(3, key(1), 20, true);
                }
                l.wait(1, key(1), 100);
                // Из двух открытых читателей — начавший позже.
                let first = if shared { 3 } else { 2 };
                assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, Some(first));
                if shared {
                    l.release(3, key(1), 200);
                }
                l.obtain(1, key(1), 210, false);
                l.settle(0);
                assert_eq!(l.tracks()[0].waits()[0].holder, None);
                if let Some(t) = release {
                    l.release(2, key(1), t);
                }
                l.settle(1_000);
                let want = want.map(|h| if shared { h } else { 2 });
                assert_eq!(l.tracks()[0].waits()[0].holder, want);
            }
        }
    }

    /// Срез удалил всё, кроме удержания без захвата, кончившегося позже:
    /// ожидание из опоздавшего блока о нём ещё спросит.
    #[test]
    fn hidden_hold_outlives_its_emptied_lock() {
        for (hidden, want) in [(150, None), (90, Some(4))] {
            let mut l = Locks::default();
            l.obtain(3, key(1), 10, true);
            l.release(3, key(1), 20);
            l.release(9, key(1), hidden);
            l.settle(0);
            l.retain_since(100);
            assert!(l.tracks().is_empty());
            l.wait(1, key(1), 120);
            l.obtain(4, key(1), 130, true);
            l.release(4, key(1), 140);
            l.obtain(1, key(1), 160, false);
            l.settle(1_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want);
        }
    }

    /// Читателя сменяет писатель, а не другой читатель: до его захвата
    /// неизвестно, держал ли.
    #[test]
    fn reader_is_replaced_by_a_writer_only() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 10, true);
        l.obtain(4, key(1), 20, true);
        l.release(4, key(1), 30);
        l.settle(0);
        assert_eq!(l.tracks()[0].replaced(2, 10, 100), None);
        l.obtain(3, key(1), 50, false);
        l.release(3, key(1), 60);
        l.settle(0);
        assert_eq!(l.tracks()[0].replaced(2, 10, 100), Some(50));
        assert_eq!(l.tracks()[0].replaced(2, 10, 50), None);
    }

    /// То же, когда писатель был и после ожидания: последнего уже не хватает,
    /// а до прежнего поиск не достаёт — открытый читатель не назван.
    #[test]
    fn writer_out_of_reach_leaves_the_open_reader_unknown() {
        for (writer, want) in [(true, None), (false, Some(2))] {
            let mut l = Locks::default();
            l.obtain(2, key(1), 10, true);
            if writer {
                l.obtain(3, key(1), 50, false);
                l.release(3, key(1), 60);
            }
            let reads = if writer { 300 } else { 200 };
            for k in 0..reads {
                l.obtain(5, key(1), 100 + k * 60, true);
                l.release(5, key(1), 130 + k * 60);
            }
            l.wait(1, key(1), 20_100);
            l.obtain(1, key(1), 21_010, true);
            l.release(1, key(1), 21_020);
            l.obtain(6, key(1), 30_000, false);
            l.settle(40_000);
            assert_eq!(l.tracks()[0].waits()[0].holder, want);
        }
    }

    /// Ожидание ещё идёт, а блокировку уже захватил другой: прежний держатель
    /// отпустил, но когда — до начала ожидания или после, неизвестно.
    #[test]
    fn open_holder_of_an_ongoing_wait_is_unknown_once_replaced() {
        for (release, want) in [(40, Some(4)), (120, Some(2))] {
            let mut l = Locks::default();
            l.obtain(2, key(1), 10, false);
            l.wait(1, key(1), 100);
            l.obtain(4, key(1), 130, false);
            l.settle(0);
            assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, None);
            l.release(2, key(1), release);
            l.settle(0);
            assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, want);
        }
    }

    /// Слитые удержания без захвата скрывают и промежуток между собой:
    /// ожидания в нём, уже окончательные, судят заново.
    #[test]
    fn joined_hidden_holds_review_what_is_between() {
        let mut l = Locks::default();
        l.obtain(5, key(1), 1, false);
        l.release(5, key(1), 2);
        l.release(9, key(1), 50);
        for k in 0..100 {
            let t = 1_000 + k * 1_000;
            l.obtain(3, key(1), t, true);
            l.wait(1, key(1), t + 10);
            l.release(3, key(1), t + 100);
            l.obtain(1, key(1), t + 110, false);
            l.release(1, key(1), t + 200);
        }
        l.settle(1_000_000);
        let known = |l: &Locks| {
            let waits = l.tracks()[0].waits();
            waits.iter().filter(|w| w.holder.is_some()).count()
        };
        for k in 1..=MAX_HIDDEN as u64 {
            assert_eq!(known(&l), 100, "{k}");
            l.release(9, key(1), 1_000_000 + k * 10);
            l.settle(2_000_000);
        }
        assert_eq!(known(&l), 0);
    }

    /// Две «отпущена» без захвата в начале и в конце долгой истории
    /// ничего не говорят об ожиданиях между ними.
    #[test]
    fn hidden_holds_far_apart_do_not_hide_what_is_between() {
        let mut l = Locks::default();
        l.obtain(5, key(1), 1, false);
        l.release(5, key(1), 2);
        l.release(9, key(1), 50);
        for k in 0..1_000 {
            let t = 1_000 + k * 1_000;
            l.obtain(3, key(1), t, true);
            l.wait(1, key(1), t + 10);
            l.release(3, key(1), t + 100);
            l.obtain(1, key(1), t + 110, false);
            l.release(1, key(1), t + 200);
        }
        l.settle(3_000_000);
        let known = |l: &Locks| {
            let waits = l.tracks()[0].waits();
            waits.iter().filter(|w| w.holder.is_some()).count()
        };
        assert_eq!(known(&l), 1_000);
        l.reviewed = 0;
        l.release(9, key(1), 2_000_000);
        l.settle(3_000_000);
        assert_eq!(known(&l), 1_000);
        assert!(l.reviewed <= 1, "просмотрено {}", l.reviewed);
    }

    /// Лишние удержания без захвата сливаются со старыми вместе с тем, что
    /// между ними: память ограничена, а ответ лишь осторожнее.
    #[test]
    fn hidden_holds_stay_bounded() {
        let mut h = Hidden::default();
        for k in 0..100 {
            h.add(HiddenHold {
                from_ns: k * 100 + 10,
                end_ns: k * 100 + 20,
                thread_id: 1,
                joined: false,
                placed: true,
            });
        }
        assert_eq!(h.0.len(), MAX_HIDDEN);
        assert!(h.0[0].joined && !h.0[1].joined);
        assert!(h.within(30, 40), "слитые — вместе с промежутком");
        assert!(!h.within(9_830, 9_840) && h.within(9_815, 9_816));
        assert!(h.outlives(9_915, 9_918) && !h.outlives(9_915, 9_920));
    }

    /// Блок потока до обрыва не дошёл, а живой приём его принёс: держателя
    /// начатому до обрыва не ищут — его «отпущена» могла остаться в файле.
    #[test]
    fn wait_before_the_end_of_a_broken_file_has_no_holder() {
        let mut l = Locks::default();
        l.begin_bulk();
        l.obtain(3, key(1), 50, false);
        l.end_bulk(Some(200));
        l.wait(1, key(1), 100);
        l.obtain(1, key(1), 150, false);
        l.settle(1_000);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
    }

    /// Держатель дожил до среза, а потери были до него: о них помнят, и
    /// ожидание, идущее через срез, его не назовёт.
    #[test]
    fn losses_before_the_cut_are_remembered() {
        for (losses, want) in [(true, None), (false, Some(3))] {
            let mut l = Locks::default();
            l.obtain(3, key(1), 50, true);
            l.wait(1, key(1), 100);
            if losses {
                l.note_lost(4, 10, 20);
                l.note_lost(5, 60, 65);
                l.note_lost(6, 70, 75);
            }
            l.settle(100);
            l.retain_since(150);
            l.release(3, key(1), 200);
            l.obtain(1, key(1), 300, false);
            l.settle(400);
            assert_eq!(l.tracks()[0].waits()[0].holder, want);
        }
    }

    /// Срез, известный из файла: удержаний раньше него нет, и ожидание,
    /// начатое до него, называет только дожившего держателя.
    #[test]
    fn loaded_cut_forbids_the_guess() {
        for (cut, covering, want) in [
            (0, false, Some(3)),
            (150, false, None),
            (150, true, Some(4)),
        ] {
            let mut l = Locks::default();
            l.begin_bulk();
            l.load_saved(cut);
            if covering {
                l.obtain(4, key(1), 50, false);
                l.release(4, key(1), 180);
            }
            l.wait(1, key(1), 100);
            l.obtain(1, key(1), 500, false);
            l.obtain(3, key(1), 200, false);
            l.release(3, key(1), 490);
            l.end_bulk(None);
            assert_eq!(l.tracks()[0].waits()[0].holder, want, "{cut} {covering}");
        }
    }

    /// Живой приём поверх повреждённого файла: начатому в нём ожиданию
    /// держателя не ищут, а открытые в нём удержания новым — не держатели.
    #[test]
    fn live_events_after_a_damaged_file_name_nobody_for_its_waits() {
        let mut l = Locks::default();
        l.begin_bulk();
        l.obtain(4, key(2), 50, false);
        l.wait(1, key(1), 100);
        l.end_bulk(Some(200));
        l.obtain(3, key(1), 250, false);
        l.release(3, key(1), 290);
        l.wait(5, key(2), 260);
        l.settle(300);
        assert_eq!(l.track_of(key(1)).unwrap().ongoing_waits()[0].holder, None);
        assert_eq!(l.track_of(key(2)).unwrap().ongoing_waits()[0].holder, None);
        l.obtain(1, key(1), 300, false);
        l.settle(1_000);
        assert_eq!(l.track_of(key(1)).unwrap().waits()[0].holder, None);
    }

    /// Вторая загрузка в ту же историю прежних потерь не стирает.
    #[test]
    fn second_load_keeps_the_losses_of_the_first() {
        let mut l = Locks::default();
        l.note_lost(7, 90, 200);
        l.begin_bulk();
        l.load_lost(8, [(1_000, 1_100)].into_iter());
        l.wait(1, key(1), 100);
        l.obtain(3, key(1), 200, false);
        l.release(3, key(1), 490);
        l.obtain(1, key(1), 500, false);
        l.end_bulk(None);
        assert_eq!(l.tracks()[0].waits()[0].holder, None);
        assert_eq!(l.lost_spans().unwrap().len(), 3);
    }

    /// Потеря в каждой порции: окончательные держатели пересматриваются не
    /// чаще, чем это оплачено событиями.
    #[test]
    fn review_after_losses_is_linear_inside_a_flush() {
        for next in [AfterPart::More, AfterPart::Unknown] {
            let mut l = Locks::default();
            let rounds = 4_000;
            for k in 0..rounds {
                let t = 10 + k * 100;
                l.begin_part();
                l.obtain(9, key(1), t, false);
                l.wait(1, key(1), t + 10);
                l.release(9, key(1), t + 20);
                l.obtain(1, key(1), t + 30, false);
                l.release(1, key(1), t + 40);
                l.note_lost(7, 5, t);
                l.end_part(0, next);
            }
            let events = 5 * rounds;
            assert!(
                l.lookups as u64 <= 4 * events,
                "{next:?}: событий {events}, поисков {}",
                l.lookups
            );
            assert!(
                l.reviewed as u64 <= 4 * events,
                "{next:?}: событий {events}, просмотрено {}",
                l.reviewed
            );
            l.begin_part();
            l.end_part(0, AfterPart::Boundary);
            assert!(l.review_from.is_none(), "на границе — всегда");
        }
    }

    /// После долгого слива память списка уточнения возвращается.
    #[test]
    fn pending_list_gives_its_memory_back() {
        let mut l = Locks::default();
        l.obtain(9, key(1), 1, false);
        l.begin_part();
        for k in 0..100_000 {
            l.wait(1, key(1), 10 + k * 10);
            l.obtain(1, key(1), 15 + k * 10, true);
            l.release(1, key(1), 16 + k * 10);
        }
        l.end_part(0, AfterPart::Boundary);
        assert_eq!(l.pending_len(), 100_000);
        l.release(9, key(1), 2_000_000);
        l.settle(2_000_000);
        assert_eq!(l.pending_len(), 0);
        assert!(l.pending.capacity() <= PENDING_SPARE);
    }

    #[test]
    fn waits_of_one_tick_keep_their_own_holders() {
        let mut l = Locks::default();
        l.begin_part();
        for end in [100, 170] {
            l.wait(1, key(1), 100);
            l.obtain(1, key(1), end, false);
            l.release(1, key(1), end);
        }
        l.obtain(3, key(1), 110, false);
        l.release(3, key(1), 160);
        l.end_part(0, AfterPart::Boundary);
        let holders: Vec<_> = l.tracks()[0].waits().iter().map(|w| w.holder).collect();
        assert_eq!(holders, [None, Some(3)]);
    }

    #[test]
    fn spans_join_and_stay_bounded() {
        let mut s = Spans::default();
        s.add(100, 200);
        s.add(300, 400);
        s.add(10, 20);
        s.add(150, 300);
        assert_eq!(s.0, [(10, 20), (100, 400)]);
        assert!(!s.meets(20, 99));
        assert!(s.meets(20, 100), "начатая в конце — задевает");
        assert!(s.meets(20, 101) && s.meets(399, 500) && s.meets(150, 160));
        assert!(!s.meets(400, 500), "кончившаяся в начале — нет");
        for i in 0..5_000 {
            s.add(1_000 + i * 10, 1_005 + i * 10);
        }
        assert_eq!(s.0.len(), MAX_LOST);
        assert!(s.meets(50, 60), "самые старые слиты с промежутком");
        assert!(!s.meets(50_985, 50_989), "новые — точные");
    }

    #[test]
    fn new_waits_show_their_holder_before_the_full_review_is_paid() {
        let mut l = Locks::default();
        l.begin_part();
        l.obtain(1_000, key(1), 1, true);
        for k in 0..3_000 {
            l.wait(1, key(1), 10 + k * 10);
            l.obtain(1, key(1), 15 + k * 10, true);
            l.release(1, key(1), 16 + k * 10);
        }
        l.end_part(0, AfterPart::Boundary);
        assert_eq!(l.pending_len(), 3_000);
        l.begin_part();
        l.wait(2, key(1), 50_000);
        l.obtain(2, key(1), 50_100, true);
        l.wait(3, key(1), 50_200);
        l.end_part(0, AfterPart::Unknown);
        let track = &l.tracks()[0];
        assert_eq!(track.waits().last().unwrap().holder, Some(1_000));
        assert_eq!(track.ongoing_waits()[0].holder, Some(2));
    }

    #[test]
    fn merged_spans_match_insertion_one_by_one() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let mut spans: ChunkedVec<(u64, u64, u64)> = ChunkedVec::default();
        let mut reach = ChunkedVec::default();
        let mut naive: Vec<(u64, u64, u64)> = Vec::new();
        for round in 0..300u64 {
            let mut new = Vec::new();
            for k in 0..rng.below(60) {
                let start = (round * 20).saturating_sub(rng.below(400)) / 4;
                let x = (start, start + rng.below(50), round * 1_000 + k);
                new.push(x);
                let at = naive.partition_point(|y| y.0 <= start);
                naive.insert(at, x);
            }
            merge_spans(&mut spans, &mut reach, &mut new, |x| (x.0, x.1));
            assert!(new.is_empty());
        }
        let got: Vec<_> = spans.view().iter().copied().collect();
        assert_eq!(got, naive);
        let mut end = 0;
        for (i, x) in naive.iter().enumerate() {
            end = end.max(x.1);
            assert_eq!(reach.view()[i], end);
        }
    }

    #[test]
    fn last_reader_is_final_only_at_the_end_of_the_wait() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 10, true);
        l.obtain(3, key(1), 20, true);
        l.wait(1, key(1), 30);
        l.obtain(1, key(1), 90, false);
        l.settle(80);
        // «Отпущена» читателей: последним — поток 2.
        l.release(3, key(1), 40);
        l.settle(80);
        l.release(2, key(1), 85);
        l.settle(85);
        let w = l.tracks()[0].waits()[0];
        assert_eq!((w.holder, w.holders), (Some(2), 2));
        assert_eq!(l.pending_len(), 1, "читатель мог быть ещё один");
        l.settle(89);
        assert_eq!(l.pending_len(), 1, "события самого рубежа ещё могут прийти");
        l.settle(90);
        assert_eq!(l.pending_len(), 0);
    }

    #[test]
    fn ongoing_wait_learns_its_holder_later() {
        let mut l = Locks::default();
        l.obtain(1, key(1), 10, false);
        // Блок ждущего — раньше блоков «отпущена» и настоящего держателя.
        l.wait(2, key(1), 100);
        l.settle(0);
        assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, Some(1));
        l.release(1, key(1), 20);
        l.obtain(3, key(1), 50, false);
        l.settle(0);
        let w = l.tracks()[0].ongoing_waits()[0];
        assert_eq!((w.holder, w.holders), (Some(3), 1));
        // Настоящий держатель отпустил и ушёл за срез, захватил другой:
        // идущее ожидание началось до среза — держатель прежний.
        l.release(3, key(1), 200);
        l.obtain(4, key(1), 250, false);
        l.settle(0);
        l.retain_since(240);
        l.release(4, key(1), 900);
        l.settle(0);
        assert_eq!(l.tracks()[0].ongoing_waits()[0].holder, Some(3));
        l.obtain(2, key(1), 1_000, false);
        l.settle(1_000);
        assert_eq!(l.tracks()[0].waits()[0].holder, Some(3));
        assert_eq!(l.pending_len(), 0);
    }

    #[test]
    fn writer_waiting_for_readers_is_attributed_to_last_reader() {
        let mut l = Locks::default();
        l.obtain(2, key(1), 10, true);
        l.obtain(3, key(1), 20, true);
        l.wait(1, key(1), 30);
        l.release(2, key(1), 40);
        l.release(3, key(1), 90);
        l.obtain(1, key(1), 90, false);
        let w = l.tracks()[0].waits()[0];
        assert_eq!((w.holder, w.holders), (Some(3), 2));
    }

    #[test]
    fn loss_closes_open_holds_and_late_release_extends() {
        let mut l = Locks::default();
        l.obtain(1, key(1), 10, false);
        l.wait(1, key(2), 15);
        l.on_loss(1, 20);
        let h = l.tracks()[0].holds().to_vec()[0];
        assert_eq!((h.end_ns, h.lost_end), (20, true));
        assert!(l.waiting.is_empty());
        assert!(l.tracks()[1].ongoing_waits().is_empty(), "идущее забыто");
        l.release(1, key(1), 50);
        let h = l.tracks()[0].holds().to_vec()[0];
        assert_eq!((h.end_ns, h.lost_end), (50, false));
        l.retain_since(60);
        assert!(l.tracks().is_empty(), "пустые экземпляры удалены");
        assert_eq!(l.len(), 0);
    }

    #[test]
    fn late_release_after_loss_is_found_without_a_scan_and_exit_settles() {
        let mut l = Locks::default();
        // Тысячи закрытых удержаний потока 1, потом одно — закрыто потерей.
        for i in 0..5_000u64 {
            l.obtain(1, key(1), i * 10, false);
            l.release(1, key(1), i * 10 + 5);
        }
        l.obtain(1, key(1), 100_000, false);
        l.on_loss(1, 100_010);
        assert_eq!(
            l.tracks()[0].data.side.len(),
            1,
            "ждёт продления в малом списке"
        );
        l.release(1, key(1), 100_050);
        let last = *l.tracks()[0].holds().to_vec().last().unwrap();
        assert_eq!((last.end_ns, last.lost_end), (100_050, false));
        assert!(l.tracks()[0].data.side.is_empty());
        // Выход потока: закрытое потерей окончательно.
        l.obtain(1, key(1), 200_000, false);
        l.on_exit(1, 200_010);
        assert!(l.tracks()[0].data.side.is_empty());
        let last = *l.tracks()[0].holds().to_vec().last().unwrap();
        assert_eq!((last.end_ns, last.lost_end), (200_010, true));
        assert_eq!(l.tracks()[0].hold_count(), 5_002);
    }

    #[test]
    fn stale_wait_is_not_paired_with_later_obtain() {
        let mut l = Locks::default();
        l.obtain(1, key(1), 5, false);
        l.wait(1, key(1), 10); // «захвачена» этого ожидания потеряна
        l.release(1, key(1), 20);
        l.obtain(1, key(1), 1_000, false);
        assert!(l.tracks()[0].waits().is_empty());
        assert!(l.tracks()[0].ongoing_waits().is_empty());
        assert_eq!(l.tracks()[0].holds().to_vec()[1].waited_ns, 0);
    }

    #[test]
    fn ongoing_waits_are_visible_and_cancel_removes_them() {
        let mut l = Locks::default();
        // Взаимоблокировка: 1 держит A и ждёт B, 2 держит B и ждёт A.
        let (a, b) = (key(1), key(2));
        l.obtain(1, a, 10, false);
        l.obtain(2, b, 12, false);
        l.wait(1, b, 20);
        l.mark(1, b, LocationId::from_raw(7));
        l.wait(2, a, 21);
        let ta = l.track_of(a).unwrap();
        let tb = l.track_of(b).unwrap();
        let wa = ta.find_ongoing(2).copied().unwrap();
        let wb = tb.find_ongoing(1).copied().unwrap();
        assert!(wa.is_ongoing() && wb.is_ongoing());
        assert_eq!((wa.holder, wb.holder), (Some(1), Some(2)), "кто кого ждёт");
        assert_eq!(wb.site, Some(LocationId::from_raw(7)));
        let tw = l.thread_waits(1);
        assert_eq!(tw.len(), 1);
        assert_eq!(tw.ongoing().map(|w| w.key), Some(b));
        let runs: Vec<_> = tw.runs(TimeRange::new(0, 1_000), 0).collect();
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].end_ns, runs[0].longest), (OPEN, 0));
        // Идущие не срезаются удержанием истории.
        l.retain_since(1_000);
        assert_eq!(l.thread_waits(2).len(), 1);
        assert!(l.track_of(a).unwrap().find_ongoing(2).is_some());
        // Отмена (паника `lock`) убирает идущее.
        l.mark(2, a, LocationId::NONE);
        assert!(l.track_of(a).unwrap().find_ongoing(2).is_none());
        assert!(l.thread_waits(2).is_empty());
        // Захват завершает идущее.
        l.obtain(1, b, 30, false);
        assert!(l.track_of(b).unwrap().ongoing_waits().is_empty());
        let w = l.track_of(b).unwrap().waits()[0];
        assert_eq!((w.start_ns, w.end_ns, w.holder), (20, 30, Some(2)));
        assert_eq!(l.thread_waits(1).ongoing(), None);
    }

    #[test]
    fn ranges_cover_intersecting_spans() {
        let mut l = Locks::default();
        for i in 0..100u64 {
            l.wait(1, key(1), i * 10);
            l.obtain(1, key(1), i * 10 + 5, false);
            l.release(1, key(1), i * 10 + 8);
        }
        let t = &l.tracks()[0];
        let r = TimeRange::new(503, 527);
        let got = t.waits_in(r);
        let want: Vec<_> = t
            .waits()
            .iter()
            .filter(|w| w.end_ns >= r.start_ns && w.start_ns < r.end_ns)
            .copied()
            .collect();
        for w in &want {
            assert!(got.iter().any(|g| g == w));
        }
        assert!(got.len() <= want.len() + 2);
        let hs: Vec<u64> = t.holds_in(r).map(|h| h.start_ns).collect();
        assert_eq!(hs, [505, 515, 525], "ровно пересекающие, по началу");
        assert_eq!(t.holds_in(TimeRange::new(2_000, 3_000)).count(), 0);
        assert_eq!(l.ending_before(500), 100);
    }

    #[test]
    fn out_of_order_holds_keep_reach_and_order_across_chunks() {
        // Удержания двух потоков вперемешку (блоки по потокам), тысячи —
        // через границы кусков: порядок по началу и окна — как у наивного.
        let mut l = Locks::default();
        for block in 0..40u64 {
            for th in [1u32, 2] {
                for k in 0..60u64 {
                    let t = block * 10_000 + k * 150 + u64::from(th) * 70;
                    l.obtain(th, key(1), t, false);
                    l.release(th, key(1), t + 50 + (k % 7) * 3);
                }
            }
            l.settle(0);
        }
        let t = &l.tracks()[0];
        let holds = t.holds().to_vec();
        assert!(holds.windows(2).all(|p| p[0].start_ns <= p[1].start_ns));
        for probe in [
            (0, 100),
            (15_000, 15_400),
            (123_456, 200_000),
            (399_000, 1 << 40),
        ] {
            let r = TimeRange::new(probe.0, probe.1);
            let got: Vec<_> = t.holds_in(r).copied().collect();
            let want: Vec<_> = holds.iter().filter(|h| intersects(h, r)).copied().collect();
            assert_eq!(got, want, "{probe:?}");
        }
        // Снимок: экземпляр без новых событий делится целиком.
        l.share();
        let snap = l.clone();
        assert!(l.tracks()[0].same_as(&snap.tracks()[0]));
        l.obtain(1, key(2), 1 << 41, false);
        assert!(l.tracks()[0].same_as(&snap.tracks()[0]));
    }

    #[test]
    fn open_and_very_long_holds_do_not_block_retention_or_queries() {
        // Читатель держит блокировку всю сессию, ещё один — очень долго
        // (закрыт), остальные — коротко и часто.
        let mut l = Locks::default();
        l.obtain(9, key(1), 0, true);
        l.obtain(8, key(1), 1, true);
        let n = 200_000u64;
        let mut max_len = 0;
        for i in 0..n {
            let t = 10 + i * 100;
            l.obtain(1, key(1), t, true);
            l.release(1, key(1), t + 30);
            if i == n / 2 {
                l.release(8, key(1), t);
            }
            if i % 1_000 == 999 {
                // Удержание истории: последние ~50 000 нс.
                l.retain_since(t.saturating_sub(50_000));
                max_len = max_len.max(l.tracks()[0].hold_count());
            }
        }
        assert!(max_len < 2_000, "трек ограничен удержанием: {max_len}");
        let t = &l.tracks()[0];
        assert!(t.holds().any(|h| h.thread_id == 9 && h.end_ns == OPEN));
        let end = 10 + (n - 1) * 100;
        let r = TimeRange::new(end - 1_000, end - 500);
        assert!(
            t.scanned(r) <= 20,
            "запрос окна смотрит {} элементов",
            t.scanned(r)
        );
        let got: Vec<u32> = t.holds_in(r).map(|h| h.thread_id).collect();
        assert!(got.contains(&9), "открытое удержание в любом окне");
        assert_eq!(got.iter().filter(|&&th| th == 1).count(), 6);
    }

    /// Ожидания потока в экземплярах — как в индексе: `(начало, конец,
    /// экземпляр)` по началу.
    fn from_tracks(l: &Locks, thread: u32, cut: u64) -> Vec<(u64, u64, LockKey)> {
        let mut v: Vec<_> = l
            .tracks()
            .iter()
            .flat_map(|t| t.waits().iter().map(move |w| (w, t.key())))
            .filter(|(w, _)| w.thread_id == thread && w.end_ns >= cut)
            .map(|(w, k)| (w.start_ns, w.end_ns, k))
            .collect();
        v.sort_unstable();
        v
    }

    fn from_index(l: &Locks, thread: u32) -> Vec<(u64, u64, LockKey)> {
        l.thread_waits(thread)
            .waits()
            .iter()
            .map(|w| (w.start_ns, w.end_ns, w.key))
            .collect()
    }

    /// Ожидания потоков 1..=3 на двух экземплярах, блоки по потокам не по
    /// времени (поток 3 приходит «из прошлого»).
    fn three_threads() -> Locks {
        let mut l = Locks::default();
        for block in 0..30u64 {
            for th in [1u32, 2, 3] {
                let base = if th == 3 {
                    block * 10_000
                } else {
                    block * 10_000 + 5_000
                };
                for k in 0..40u64 {
                    let t = base + k * 100 + u64::from(th) * 7;
                    let lock = key(1 + u32::try_from(k % 2).unwrap());
                    l.wait(th, lock, t);
                    l.obtain(th, lock, t + 20 + k % 5, false);
                    l.release(th, lock, t + 60);
                }
            }
            l.settle(0);
        }
        l
    }

    #[test]
    fn thread_index_matches_tracks_after_ingest_retention_and_snapshot() {
        let mut l = three_threads();
        for th in [1, 2, 3] {
            let idx = from_index(&l, th);
            assert_eq!(idx.len(), 1_200, "поток {th}");
            assert_eq!(idx, from_tracks(&l, th, 0), "поток {th}");
            // Потоки не смешиваются, концы монотонны.
            let tw = l.thread_waits(th);
            assert!(idx.windows(2).all(|p| p[0].0 <= p[1].0 && p[0].1 <= p[1].1));
            assert_eq!(tw.reach(tw.len() - 1), idx.last().unwrap().1);
            // Устойчивая ссылка: ключ + поток + начало.
            for w in tw.waits().iter().step_by(97) {
                let t = l.track_of(w.key).unwrap();
                let span = t.waits()[t.find_wait(th, w.start_ns).unwrap()];
                assert_eq!((span.thread_id, span.end_ns), (th, w.end_ns));
            }
        }
        assert!(l.thread_waits(4).is_empty());

        // Снимок делит индекс; новые ожидания одного потока не трогают
        // индексы остальных и сам снимок.
        l.share();
        let snap = l.clone();
        l.wait(2, key(1), 1 << 40);
        l.obtain(2, key(1), (1 << 40) + 5, false);
        assert_eq!(snap.thread_waits(2).len(), 1_200);
        assert_eq!(l.thread_waits(2).len(), 1_201);
        for th in [1, 3] {
            let i = l.thread_of[&th];
            assert!(l.by_thread[i].data.same_as(&snap.by_thread[i].data));
        }

        // Удержание: всё, что кончилось не раньше среза, — и там, и там.
        let cut = 150_000;
        l.retain_since(cut);
        for th in [1, 2, 3] {
            let idx = from_index(&l, th);
            assert!(idx.iter().all(|w| w.1 >= cut));
            assert_eq!(idx, from_tracks(&l, th, cut), "поток {th}");
        }
        assert_eq!(from_index(&snap, 1), from_tracks(&snap, 1, 0), "снимок цел");
        // Всё ушло — поток пропадает из индекса.
        l.retain_since(1 << 41);
        assert!(l.thread_waits(1).is_empty() && l.by_thread.is_empty());
    }

    /// Наивное слияние: пересекающие окно, соседние ближе `merge`.
    fn naive_runs(ws: &[(u64, u64)], r: TimeRange, merge: u64) -> Vec<(usize, usize, u64, u64)> {
        let mut out: Vec<(usize, usize, u64, u64)> = Vec::new();
        for (i, &(s, e)) in ws.iter().enumerate() {
            if e < r.start_ns || s > r.end_ns {
                continue;
            }
            match out.last_mut() {
                Some(last) if s <= last.3.saturating_add(merge) => {
                    last.1 = i + 1;
                    last.3 = last.3.max(e);
                }
                _ => out.push((i, i + 1, s, e)),
            }
        }
        out
    }

    /// Наивный представитель: самое долгое, при равенстве — первое.
    fn naive_longest(ws: &[(u64, u64)], from: usize, to: usize) -> usize {
        (from..to)
            .max_by_key(|&i| (ws[i].1 - ws[i].0, std::cmp::Reverse(i)))
            .unwrap()
    }

    #[test]
    fn runs_match_naive_merge_and_pick_longest_exactly() {
        let mut l = Locks::default();
        let mut t = 0u64;
        let mut ws = Vec::new();
        for i in 0..5_000u64 {
            // Паузы и длительности вразнобой: и плотные пачки, и одиночки.
            t += [3, 40, 1, 500, 9][(i % 5) as usize] + (i * 7919) % 13;
            let d = 1 + (i * 104_729) % 60;
            l.wait(1, key(1 + (i % 3) as u32), t);
            l.obtain(1, key(1 + (i % 3) as u32), t + d, false);
            l.release(1, key(1 + (i % 3) as u32), t + d);
            ws.push((t, t + d));
            t += d;
        }
        let tw = l.thread_waits(1);
        for (a, b) in [(0, u64::MAX), (1_000, 30_000), (77_777, 78_000), (t, t + 5)] {
            for merge in [0u64, 1, 10, 100, 5_000] {
                let r = TimeRange::new(a, b);
                let mut it = tw.runs(r, merge);
                let got: Vec<_> = it.by_ref().collect();
                let want = naive_runs(&ws, r, merge);
                let flat: Vec<_> = got
                    .iter()
                    .map(|g| (g.from, g.to, g.start_ns, g.end_ns))
                    .collect();
                assert_eq!(flat, want, "окно {r:?}, слияние {merge}");
                for g in &got {
                    assert_eq!(g.longest, naive_longest(&ws, g.from, g.to), "{g:?}");
                }
                assert!(
                    it.steps()
                        <= 2 * got.len() + 2 * flat.iter().map(|f| f.1 - f.0).sum::<usize>() + 1
                );
            }
        }
        assert_eq!(tw.range(TimeRange::new(1_000, 30_000)), {
            let w = naive_runs(&ws, TimeRange::new(1_000, 30_000), 0);
            w[0].0..w.last().unwrap().1
        });
    }

    /// Генератор для случайного теста (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn longest_is_exact_on_random_ranges_after_retention_and_inserts() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut idx = ThreadIndex {
            thread_id: 1,
            data: CowCell::default(),
            ongoing: None,
        };
        let mut naive: Vec<(u64, u64)> = Vec::new();
        let mut t = 0u64;
        for step in 0..40_000u64 {
            let d = match rng.below(10) {
                0 => rng.below(100_000),
                1..=3 => rng.below(1_000),
                _ => rng.below(20),
            };
            let (start, end) = if step % 997 == 0 && t > 5_000 {
                // Изредка — «из прошлого» (вставка в середину).
                let s = t - 1 - rng.below(3_000);
                (s, s + d.min(10))
            } else {
                t += 1 + rng.below(50);
                let s = t;
                t += d;
                (s, t)
            };
            idx.insert(ThreadWait {
                start_ns: start,
                end_ns: end,
                key: key(1),
            });
            let at = naive.partition_point(|w| w.0 <= start);
            naive.insert(at, (start, end));
            if step % 5_000 == 4_999 {
                // Срез начала и снимок посреди.
                let cut = naive[naive.len() / 3].1;
                idx.retain_since(cut);
                let m = idx_len_before(&naive, cut);
                naive.drain(..m);
                idx.data.share();
                let _snap = idx.clone();
            }
            if step % 1_000 == 0 && !naive.is_empty() {
                let view = idx.view();
                assert_eq!(view.len(), naive.len());
                for _ in 0..50 {
                    let a = rng.below(naive.len() as u64) as usize;
                    let b = a + 1 + rng.below((naive.len() - a) as u64) as usize;
                    let got = view.longest(a, b);
                    let want = naive_longest(&naive, a, b);
                    assert_eq!(
                        naive[got].1 - naive[got].0,
                        naive[want].1 - naive[want].0,
                        "[{a}, {b})"
                    );
                    assert_eq!(got, want, "при равенстве — первое");
                }
            }
        }
    }

    /// Сколько срежет `retain_since(cut)` у индекса с монотонным
    /// префиксным максимумом.
    fn idx_len_before(ws: &[(u64, u64)], cut: u64) -> usize {
        let mut reach = 0;
        ws.iter()
            .take_while(|w| {
                reach = reach.max(w.1);
                reach < cut
            })
            .count()
    }

    #[test]
    fn runs_steps_are_bounded_by_window_over_merge_for_1m_waits() {
        let mut l = Locks::default();
        let n = 1_000_000u64;
        for i in 0..n {
            let t = i * 100;
            l.wait(1, key(1), t);
            l.obtain(1, key(1), t + 30 + i % 7, false);
            l.release(1, key(1), t + 40);
        }
        let tw = l.thread_waits(1);
        assert_eq!(tw.len(), 1_000_000);
        let span = n * 100;
        // 1000 «пикселей», слияние — 2 пикселя.
        let px = span / 1_000;
        let mut it = tw.runs(TimeRange::new(0, span), 2 * px);
        let runs: Vec<_> = it.by_ref().collect();
        assert_eq!(runs.len(), 1, "плотная полоса — один участок");
        assert_eq!(runs[0].count(), 1_000_000);
        // Самое долгое — `30 + 6` нс, первое такое — индекс 6.
        assert_eq!(runs[0].longest, 6);
        assert!(it.steps() <= 1_000, "шагов {}", it.steps());
        // Разреженная полоса (приближение): промежутки шире слияния — каждый
        // участок из одного ожидания, шагов на участок не больше двух.
        let mut it = tw.runs(TimeRange::new(span / 2, span / 2 + 100_000), 10);
        let runs = it.by_ref().count();
        assert!((1_000..=1_001).contains(&runs), "{runs}");
        assert!(it.steps() <= 2 * runs + 2);
    }

    #[test]
    fn hold_classes_split_by_duration() {
        assert_eq!(hold_class(0), 0);
        assert_eq!(hold_class((1 << 7) - 1), 0);
        assert_eq!(hold_class(1 << 7), 1);
        assert_eq!(hold_class((1 << 10) - 1), 1);
        assert_eq!(hold_class(1 << 10), 2);
        assert_eq!(hold_class(u64::MAX), 19);
    }
}
