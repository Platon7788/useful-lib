//! Учёт памяти в истории (SPEC §5.6): события выделений и освобождений,
//! живое множество, ряды занятой памяти по пулам, агрегаты по колсайтам
//! зон, стеки и модули.
//!
//! # Приём
//!
//! Записи памяти приходят блоками потоков: блок потока — по порядку, но
//! потоки сливаются друг за другом, и освобождение одного потока может
//! прийти раньше выделения того же адреса другим потоком. Поэтому приём
//! в два шага:
//!
//! 1. при разборе блока событие получает поток и **колсайт самой
//!    внутренней открытой зоны** этого потока («дельта по зоне») и
//!    копится в партии;
//! 2. в конце партии (слива; у файла — всего файла) партия сортируется по
//!    времени и применяется: живое множество, события истории, ряды,
//!    агрегаты.
//!
//! Между партиями порядок почти всегда уже верный; запоздавшее событие
//! (поток вытеснен между чтением часов и публикацией) вставляется по
//! месту, а сопоставление адресов устойчиво к порядку: освобождение без
//! выделения ждёт его («сирота») до рубежа, после которого все потоки
//! заведомо слиты; повторное выделение живого адреса держит обе версии до
//! рубежа (освобождение старой могло запоздать) — дальше старая считается
//! освобождённой в момент новой (её освобождение потеряно).
//!
//! # Снимок
//!
//! Живое множество — слоты в кусочном хранилище с индексом только для
//! приёма ([`super::liveset`]), события и точки рядов — кусочные
//! хранилища, агрегаты и ряды — ячейки «своё / общее»: снимок истории
//! `O(1)`, как у остального [`super::Capture`].

use std::sync::Arc;

use super::chunked::{ChunkSlice, ChunkedVec};
use super::cow::CowCell;
use super::liveset::LiveSet;
use super::{FastMap, TimeRange};
use crate::format::{AllocRecord, ReallocRecord};
use crate::location::LocationId;

/// Вид события памяти.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MemEventKind {
    /// Выделение.
    Alloc,
    /// Освобождение.
    Free,
    /// Выделение нового блока перевыделения.
    ReallocAlloc,
    /// Освобождение прежнего блока перевыделения.
    ReallocFree,
}

impl MemEventKind {
    /// Выделение (в том числе нового блока перевыделения).
    #[inline]
    #[must_use]
    pub const fn is_alloc(self) -> bool {
        matches!(self, Self::Alloc | Self::ReallocAlloc)
    }

    /// Часть перевыделения.
    #[inline]
    #[must_use]
    pub const fn is_realloc(self) -> bool {
        matches!(self, Self::ReallocAlloc | Self::ReallocFree)
    }
}

/// Флаги [`MemEvent`].
pub mod mem_flags {
    /// Освобождение блока «неизвестной судьбы» (выделен до перезапуска
    /// учёта): живую память не уменьшает.
    pub const UNCERTAIN: u8 = 1;
    /// Освобождение не записано (потеряно): блок считается освобождённым в
    /// момент, когда его адрес выделили снова.
    pub const MISSED: u8 = 2;
    /// Блок ручного пула: адресное пространство — сам пул, а не куча.
    pub const OWN_SPACE: u8 = 4;
}

/// Событие памяти истории (по времени). У освобождения — сведения о
/// выделении освобождённого блока: время, колсайт зоны, стек, пул.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MemEvent {
    /// Момент, нс.
    pub time_ns: u64,
    /// Адрес блока.
    pub ptr: u64,
    /// Размер блока, байт.
    pub size: u64,
    /// Учётный вес, байт (= `size` без семплинга).
    pub bytes: u64,
    /// Выделение блока, нс: у выделения — `time_ns`; у нового блока
    /// перевыделения — момент освобождения прежнего.
    pub alloc_ns: u64,
    /// Поток события.
    pub thread: u32,
    /// Колсайт самой внутренней открытой зоны потока в момент события
    /// (`NONE` — вне зон).
    pub callsite: LocationId,
    /// Колсайт зоны выделения блока (у выделения — `callsite`).
    pub alloc_callsite: LocationId,
    /// Стек выделения блока (0 — нет).
    pub stack: u32,
    /// Пул блока (0 — общий).
    pub pool: u32,
    /// Вид.
    pub kind: MemEventKind,
    /// Флаги [`mem_flags`].
    pub flags: u8,
}

impl MemEvent {
    /// Адресное пространство блока (0 — куча, иначе ручной пул).
    #[inline]
    #[must_use]
    pub const fn space(&self) -> u32 {
        if self.flags & mem_flags::OWN_SPACE != 0 {
            self.pool
        } else {
            0
        }
    }

    /// Выделение.
    #[inline]
    #[must_use]
    pub const fn is_alloc(&self) -> bool {
        self.kind.is_alloc()
    }

    /// Освобождение.
    #[inline]
    #[must_use]
    pub const fn is_free(&self) -> bool {
        !self.kind.is_alloc()
    }

    /// Освобождение блока «неизвестной судьбы» (см. [`mem_flags`]).
    #[inline]
    #[must_use]
    pub const fn is_uncertain(&self) -> bool {
        self.flags & mem_flags::UNCERTAIN != 0
    }
}

/// Живое выделение.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LiveAlloc {
    /// Адрес.
    pub ptr: u64,
    /// Адресное пространство (0 — куча, иначе ручной пул).
    pub space: u32,
    /// Момент выделения, нс.
    pub time_ns: u64,
    /// Размер, байт.
    pub size: u64,
    /// Учётный вес, байт.
    pub bytes: u64,
    /// Поток выделения.
    pub thread: u32,
    /// Колсайт зоны выделения.
    pub callsite: LocationId,
    /// Стек выделения (0 — нет).
    pub stack: u32,
    /// Пул.
    pub pool: u32,
}

/// Счётчики по колсайту зоны (выделения и освобождения, **случившиеся**
/// внутри зоны).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CallsiteMem {
    /// Выделений.
    pub allocs: u64,
    /// Байт выделено (учётный вес).
    pub alloc_bytes: u64,
    /// Освобождений.
    pub frees: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
}

impl CallsiteMem {
    /// Чистый прирост: выделено − освобождено, байт.
    #[must_use]
    pub const fn net(&self) -> i64 {
        self.alloc_bytes as i64 - self.free_bytes as i64
    }

    fn add(&mut self, e: &MemEvent) {
        if e.is_alloc() {
            self.allocs += 1;
            self.alloc_bytes = self.alloc_bytes.saturating_add(e.bytes);
        } else {
            self.frees += 1;
            self.free_bytes = self.free_bytes.saturating_add(e.bytes);
        }
    }

    fn sub(&mut self, e: &MemEvent) {
        if e.is_alloc() {
            self.allocs = self.allocs.saturating_sub(1);
            self.alloc_bytes = self.alloc_bytes.saturating_sub(e.bytes);
        } else {
            self.frees = self.frees.saturating_sub(1);
            self.free_bytes = self.free_bytes.saturating_sub(e.bytes);
        }
    }

    /// Пусто.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.allocs == 0 && self.frees == 0
    }
}

/// Корзин гистограммы размеров: `0` — размер 0, `k` — `[2^(k−1), 2^k)`.
pub const SIZE_BUCKETS: usize = 65;

/// Распределение размеров выделений по степеням двойки.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SizeHistogram {
    /// Выделений в корзине.
    pub counts: [u64; SIZE_BUCKETS],
    /// Байт (учётный вес) в корзине.
    pub bytes: [u64; SIZE_BUCKETS],
}

impl Default for SizeHistogram {
    fn default() -> Self {
        Self {
            counts: [0; SIZE_BUCKETS],
            bytes: [0; SIZE_BUCKETS],
        }
    }
}

impl SizeHistogram {
    /// Корзина размера.
    #[inline]
    #[must_use]
    pub const fn bucket_of(size: u64) -> usize {
        (u64::BITS - size.leading_zeros()) as usize
    }

    /// Границы корзины `[lo, hi)` (у последней `hi` — `u64::MAX`).
    #[must_use]
    pub const fn bounds(bucket: usize) -> (u64, u64) {
        match bucket {
            0 => (0, 1),
            64.. => (1 << 63, u64::MAX),
            k => (1 << (k - 1), 1 << k),
        }
    }

    /// Учесть выделение.
    pub fn add(&mut self, size: u64, bytes: u64) {
        let b = Self::bucket_of(size);
        self.counts[b] += 1;
        self.bytes[b] = self.bytes[b].saturating_add(bytes);
    }

    fn sub(&mut self, size: u64, bytes: u64) {
        let b = Self::bucket_of(size);
        self.counts[b] = self.counts[b].saturating_sub(1);
        self.bytes[b] = self.bytes[b].saturating_sub(bytes);
    }

    /// Непустые корзины: `(lo, hi, выделений, байт)`.
    pub fn buckets(&self) -> impl Iterator<Item = (u64, u64, u64, u64)> + '_ {
        (0..SIZE_BUCKETS).filter(|&b| self.counts[b] > 0).map(|b| {
            let (lo, hi) = Self::bounds(b);
            (lo, hi, self.counts[b], self.bytes[b])
        })
    }

    /// Выделений всего.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }
}

/// Итоги по событиям хранимой истории.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemTotals {
    /// Выделений (с новыми блоками перевыделений).
    pub allocs: u64,
    /// Освобождений (с прежними блоками перевыделений).
    pub frees: u64,
    /// Перевыделений (новых блоков).
    pub reallocs: u64,
    /// Байт выделено (учётный вес).
    pub alloc_bytes: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
}

impl MemTotals {
    fn add(&mut self, e: &MemEvent) {
        if e.is_alloc() {
            self.allocs += 1;
            self.alloc_bytes = self.alloc_bytes.saturating_add(e.bytes);
            if e.kind == MemEventKind::ReallocAlloc {
                self.reallocs += 1;
            }
        } else {
            self.frees += 1;
            self.free_bytes = self.free_bytes.saturating_add(e.bytes);
        }
    }

    fn sub(&mut self, e: &MemEvent) {
        if e.is_alloc() {
            self.allocs = self.allocs.saturating_sub(1);
            self.alloc_bytes = self.alloc_bytes.saturating_sub(e.bytes);
            if e.kind == MemEventKind::ReallocAlloc {
                self.reallocs = self.reallocs.saturating_sub(1);
            }
        } else {
            self.frees = self.frees.saturating_sub(1);
            self.free_bytes = self.free_bytes.saturating_sub(e.bytes);
        }
    }
}

/// Счётчики целостности учёта памяти (за всё время приёма).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemIntegrity {
    /// Освобождений неизвестных адресов (выделены до начала учёта или
    /// выделение потеряно) — пропущены.
    pub unknown_frees: u64,
    /// Выделений, чьё освобождение потеряно: адрес выделен снова, блок
    /// считается освобождённым в момент нового выделения.
    pub missed_frees: u64,
    /// Событий, пришедших позже уже принятых более поздних (вставлены по
    /// месту).
    pub late_events: u64,
}

/// Модуль образа процесса (`DefModule`): для «модуль + смещение» адресов
/// стеков; символизация — вьюер (фаза 5b).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    /// Id модуля.
    pub id: u32,
    /// Адрес загрузки.
    pub base: u64,
    /// Размер образа, байт.
    pub size: u64,
    /// Путь.
    pub path: Arc<str>,
}

impl Module {
    /// Содержит ли адрес.
    #[must_use]
    pub const fn contains(&self, addr: u64) -> bool {
        addr >= self.base && addr - self.base < self.size
    }

    /// Имя файла модуля (последний компонент пути).
    #[must_use]
    pub fn file_name(&self) -> &str {
        self.path.rsplit(['\\', '/']).next().unwrap_or(&self.path)
    }
}

/// Корзина огибающей ряда ([`MemSeries::envelope`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MemBucket {
    /// Начало, нс.
    pub start_ns: u64,
    /// Конец, нс (исключительно).
    pub end_ns: u64,
    /// Наименьшее значение в корзине (с уровнем на её начало), байт.
    pub min: u64,
    /// Наибольшее, байт.
    pub max: u64,
    /// Значение на конец корзины, байт.
    pub last: u64,
}

// ── Ряд занятой памяти ──────────────────────────────────────────────────

/// Ветвление пирамиды ряда.
const FAN: u64 = 64;
/// Уровней пирамиды: блоки по 64, 4096, 262 144, 16 777 216 точек.
const LEVELS: usize = 4;

/// Сводка блока точек: минимум, максимум и момент максимума.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Agg {
    min: u64,
    max: u64,
    max_t: u64,
}

impl Agg {
    #[inline]
    const fn point(t: u64, v: u64) -> Self {
        Self {
            min: v,
            max: v,
            max_t: t,
        }
    }

    #[inline]
    fn merge(&mut self, o: &Self) {
        self.min = self.min.min(o.min);
        if o.max > self.max {
            self.max = o.max;
            self.max_t = o.max_t;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SeriesData {
    /// Точки `(время, значение)` по времени.
    points: ChunkedVec<(u64, u64)>,
    /// Абсолютный номер точки `points[0]` (удержание срезает начало).
    first_abs: u64,
    /// Значение до первой хранимой точки.
    base: u64,
    /// Уровни пирамиды: уровень `k` — блоки по `FAN^(k+1)` точек
    /// (абсолютные номера блоков с `level_first[k]`).
    levels: [ChunkedVec<Agg>; LEVELS],
    level_first: [u64; LEVELS],
    /// Пик среди срезанных удержанием точек: `(значение, момент)`.
    peak_before: Option<(u64, u64)>,
}

/// Ряд занятой памяти (байт во времени; учётный вес живых выделений
/// известной судьбы). Точка — на каждое событие; чтение окна — огибающая
/// по корзинам ([`MemSeries::envelope`]) через пирамиду минимумов и
/// максимумов (`O(корзин × log n)`, не `O(точек)`).
#[derive(Clone, Debug, Default)]
pub struct MemSeries {
    data: CowCell<SeriesData>,
}

/// Двоичный логарифм [`FAN`].
const FAN_SHIFT: u32 = FAN.trailing_zeros();

/// Сдвиг номера точки в номер блока уровня `level` (деление — сдвигом:
/// на горячем пути приёма).
#[inline]
const fn block_shift(level: usize) -> u32 {
    FAN_SHIFT * (level as u32 + 1)
}

#[inline]
const fn block_size(level: usize) -> u64 {
    1 << block_shift(level)
}

impl SeriesData {
    fn len(&self) -> usize {
        self.points.len()
    }

    fn value_before(&self, i: usize) -> u64 {
        match i.checked_sub(1) {
            Some(j) => self.points.get(j).map_or(self.base, |p| p.1),
            None => self.base,
        }
    }

    /// Точку `(t, прирост delta)` — в конец или по месту (запоздавшее
    /// событие: значения после неё сдвигаются, пирамида пересчитывается
    /// с её блока).
    fn add(&mut self, t: u64, delta: i64) {
        let at = match self.points.last() {
            Some(&(last, _)) if t < last => self.points.view().partition_point(|p| p.0 <= t),
            _ => self.points.len(),
        };
        let v = self.value_before(at).saturating_add_signed(delta);
        if at == self.points.len() {
            let abs = self.first_abs + at as u64;
            self.points.push((t, v));
            self.extend_levels(abs, Agg::point(t, v));
            return;
        }
        self.points.insert(at, (t, v));
        self.points.update_while(at + 1, |_, &(pt, pv)| {
            Some((pt, pv.saturating_add_signed(delta)))
        });
        self.rebuild_from(self.first_abs + at as u64);
    }

    /// Учесть новую последнюю точку `abs` во всех уровнях.
    fn extend_levels(&mut self, abs: u64, a: Agg) {
        for k in 0..LEVELS {
            let block = abs >> block_shift(k);
            let level = &mut self.levels[k];
            if level.is_empty() {
                self.level_first[k] = block;
                level.push(a);
            } else if self.level_first[k] + level.len() as u64 - 1 < block {
                level.push(a);
            } else if let Some(last) = level.last_mut() {
                last.merge(&a);
            }
        }
    }

    /// Пересчитать пирамиду с блоков, содержащих точку `abs`: уровень 0 —
    /// из точек, выше — из уровня ниже (`O(точек после abs + 64 ×
    /// уровней)`; запоздавшая точка обычно у конца).
    ///
    /// Блок в начале, частично срезанный удержанием, целиком в запросы не
    /// попадает (запрос выравнивается по хранимым точкам), поэтому его
    /// сводка может включать срезанные точки.
    fn rebuild_from(&mut self, abs: u64) {
        let end = self.first_abs + self.points.len() as u64;
        for k in 0..LEVELS {
            let size = block_size(k);
            let b0 = (abs >> block_shift(k)).max(self.level_first[k]);
            let keep = usize::try_from(b0 - self.level_first[k]).unwrap_or(usize::MAX);
            self.levels[k].truncate(keep.min(self.levels[k].len()));
            if self.levels[k].is_empty() {
                self.level_first[k] = b0;
            }
            let mut b = b0;
            while b * size < end {
                let lo = (b * size).max(self.first_abs);
                let hi = ((b + 1) * size).min(end);
                let mut agg: Option<Agg> = None;
                let mut take = |x: Agg| match &mut agg {
                    Some(s) => s.merge(&x),
                    None => agg = Some(x),
                };
                if k == 0 {
                    for p in lo..hi {
                        if let Some(&(t, v)) = self.points.get((p - self.first_abs) as usize) {
                            take(Agg::point(t, v));
                        }
                    }
                } else {
                    let sub_shift = block_shift(k - 1);
                    for sb in lo >> sub_shift..=(hi - 1) >> sub_shift {
                        let i = sb.saturating_sub(self.level_first[k - 1]);
                        if sb >= self.level_first[k - 1]
                            && let Some(&x) = self.levels[k - 1].get(i as usize)
                        {
                            take(x);
                        }
                    }
                }
                if let Some(a) = agg {
                    self.levels[k].push(a);
                }
                b += 1;
            }
        }
    }

    /// Сводка точек с абсолютными номерами `[a, b)` (внутри хранимых).
    fn query_agg(&self, a: u64, b: u64) -> Option<Agg> {
        let (mut a, mut b) = (
            a.max(self.first_abs),
            b.min(self.first_abs + self.len() as u64),
        );
        if a >= b {
            return None;
        }
        let mut acc: Option<Agg> = None;
        let take = |x: Agg, acc: &mut Option<Agg>| match acc {
            Some(s) => s.merge(&x),
            None => *acc = Some(x),
        };
        let point = |abs: u64| {
            let (t, v) = *self.points.get((abs - self.first_abs) as usize)?;
            Some(Agg::point(t, v))
        };
        // Уровень 0: до границы блока с каждой стороны.
        let mut unit = 1u64;
        let mut level: Option<usize> = None;
        loop {
            let next = unit * FAN;
            // Край слева до кратного `next` и справа — поштучно на этом уровне.
            while a < b && a & (next - 1) != 0 {
                let x = self.agg_at(level, a, unit, &point);
                if let Some(x) = x {
                    take(x, &mut acc);
                }
                a += unit;
            }
            while a < b && b & (next - 1) != 0 {
                b -= unit;
                if let Some(x) = self.agg_at(level, b, unit, &point) {
                    take(x, &mut acc);
                }
            }
            if a >= b {
                break;
            }
            let up = level.map_or(0, |l| l + 1);
            if up >= LEVELS {
                // Верхний уровень: оставшиеся блоки поштучно.
                while a < b {
                    if let Some(x) = self.agg_at(level, a, unit, &point) {
                        take(x, &mut acc);
                    }
                    a += unit;
                }
                break;
            }
            level = Some(up);
            unit = next;
        }
        acc
    }

    /// Сводка единицы `unit` точек с началом `abs` на уровне `level`
    /// (`None` — точка).
    fn agg_at(
        &self,
        level: Option<usize>,
        abs: u64,
        unit: u64,
        point: &impl Fn(u64) -> Option<Agg>,
    ) -> Option<Agg> {
        match level {
            None => point(abs),
            Some(k) => {
                let block = abs >> unit.trailing_zeros();
                let i = block.checked_sub(self.level_first[k])?;
                self.levels[k].get(i as usize).copied()
            }
        }
    }

    /// Срезать точки до `cut` (последняя до среза остаётся — уровень на
    /// начало истории).
    fn retain_since(&mut self, cut: u64) {
        let k = self
            .points
            .view()
            .partition_point(|p| p.0 < cut)
            .saturating_sub(1);
        if k == 0 {
            return;
        }
        if let Some(a) = self.query_agg(self.first_abs, self.first_abs + k as u64) {
            let before = self.peak_before.map_or(a.max, |p| p.0);
            if a.max > before || self.peak_before.is_none() {
                self.peak_before = Some((a.max, a.max_t));
            }
        }
        self.base = self.points.get(k - 1).map_or(self.base, |p| p.1);
        self.points.drain_front(k);
        self.first_abs += k as u64;
        for lvl in 0..LEVELS {
            let first_block = self.first_abs >> block_shift(lvl);
            let drop = first_block.saturating_sub(self.level_first[lvl]) as usize;
            let drop = drop.min(self.levels[lvl].len());
            if drop > 0 {
                self.levels[lvl].drain_front(drop);
                self.level_first[lvl] += drop as u64;
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        self.points.heap_bytes()
            + self
                .levels
                .iter()
                .map(ChunkedVec::heap_bytes)
                .sum::<usize>()
    }
}

impl MemSeries {
    fn data_mut(&mut self) -> &mut SeriesData {
        self.data.get_mut()
    }

    pub(crate) fn share(&mut self) {
        self.data.share();
    }

    /// Точки `(время, байт)` по времени; вид на кусочное хранилище.
    #[must_use]
    pub fn points(&self) -> ChunkSlice<'_, (u64, u64)> {
        self.data.points.view()
    }

    /// Точки в окне плюс по одной соседней с каждой стороны.
    #[must_use]
    pub fn points_in(&self, range: TimeRange) -> ChunkSlice<'_, (u64, u64)> {
        let points = self.points();
        let from = points
            .partition_point(|p| p.0 < range.start_ns)
            .saturating_sub(1);
        let to = (points.partition_point(|p| p.0 < range.end_ns) + 1).min(points.len());
        points.slice(from..to.max(from))
    }

    /// Нет точек.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.points.is_empty()
    }

    /// Значение в момент `t` (последняя точка не позже `t`), байт.
    #[must_use]
    pub fn value_at(&self, t: u64) -> u64 {
        let i = self.points().partition_point(|p| p.0 <= t);
        self.data.value_before(i)
    }

    /// Текущее значение (последняя точка), байт.
    #[must_use]
    pub fn last(&self) -> u64 {
        self.data.points.last().map_or(self.data.base, |p| p.1)
    }

    /// Наибольшее значение в окне и его момент (уровень на начало окна —
    /// тоже кандидат, с моментом начала окна). `None` — окно пусто.
    #[must_use]
    pub fn max_in(&self, range: TimeRange) -> Option<(u64, u64)> {
        let (mn, mx) = self.min_max_in(range)?;
        let _ = mn;
        Some(mx)
    }

    /// Наименьшее значение в окне (с уровнем на его начало).
    #[must_use]
    pub fn min_in(&self, range: TimeRange) -> Option<u64> {
        self.min_max_in(range).map(|(mn, _)| mn)
    }

    /// `(минимум, (максимум, момент максимума))` окна.
    fn min_max_in(&self, range: TimeRange) -> Option<(u64, (u64, u64))> {
        if range.is_empty() {
            return None;
        }
        let d = &*self.data;
        let points = d.points.view();
        let i0 = points.partition_point(|p| p.0 < range.start_ns);
        let i1 = points.partition_point(|p| p.0 < range.end_ns);
        let carry = d.value_before(i0);
        let mut agg = Agg::point(range.start_ns, carry);
        if let Some(a) = d.query_agg(d.first_abs + i0 as u64, d.first_abs + i1 as u64) {
            agg.merge(&a);
        }
        Some((agg.min, (agg.max, agg.max_t)))
    }

    /// Пик за всё время приёма (с срезанной удержанием историей):
    /// `(байт, момент)`. `None` — точек не было.
    #[must_use]
    pub fn peak(&self) -> Option<(u64, u64)> {
        let d = &*self.data;
        let now = d.query_agg(d.first_abs, d.first_abs + d.len() as u64);
        match (now, d.peak_before) {
            (Some(a), Some(b)) if b.0 > a.max => Some(b),
            (Some(a), _) => Some((a.max, a.max_t)),
            (None, b) => b,
        }
    }

    /// Огибающая окна: `buckets` равных корзин, у каждой минимум,
    /// максимум (с уровнем на её начало) и значение на конец.
    /// `O(корзин × log n)`.
    #[must_use]
    pub fn envelope(&self, range: TimeRange, buckets: usize) -> Vec<MemBucket> {
        let mut out = Vec::new();
        self.envelope_into(range, buckets, &mut out);
        out
    }

    /// [`MemSeries::envelope`] в переданный буфер (очищается): для
    /// отрисовки на каждом кадре без аллокаций в установившемся режиме.
    pub fn envelope_into(&self, range: TimeRange, buckets: usize, out: &mut Vec<MemBucket>) {
        out.clear();
        if range.is_empty() || buckets == 0 {
            return;
        }
        out.reserve(buckets);
        let d = &*self.data;
        let points = d.points.view();
        let span = range.len();
        let mut i0 = points.partition_point(|p| p.0 < range.start_ns);
        for b in 0..buckets as u64 {
            let t0 = range.start_ns + (u128::from(span) * u128::from(b) / buckets as u128) as u64;
            let t1 =
                range.start_ns + (u128::from(span) * u128::from(b + 1) / buckets as u128) as u64;
            if t1 <= t0 {
                continue;
            }
            let i1 = i0 + points.slice(i0..points.len()).partition_point(|p| p.0 < t1);
            let carry = d.value_before(i0);
            let mut agg = Agg::point(t0, carry);
            if let Some(a) = d.query_agg(d.first_abs + i0 as u64, d.first_abs + i1 as u64) {
                agg.merge(&a);
            }
            out.push(MemBucket {
                start_ns: t0,
                end_ns: t1,
                min: agg.min,
                max: agg.max,
                last: d.value_before(i1),
            });
            i0 = i1;
        }
    }

    fn add(&mut self, t: u64, delta: i64) {
        if delta != 0 {
            self.data_mut().add(t, delta);
        }
    }

    fn retain_since(&mut self, cut: u64) {
        if self.data.points.first().is_some_and(|p| p.0 < cut) {
            self.data_mut().retain_since(cut);
        }
    }

    fn heap_bytes(&self) -> usize {
        self.data.heap_bytes()
    }
}

// ── Пулы ────────────────────────────────────────────────────────────────

/// Пул учёта: ряд занятой памяти и счётчики живого.
#[derive(Clone, Debug, Default)]
pub struct PoolTrack {
    id: u32,
    series: MemSeries,
    live_count: u64,
    live_bytes: u64,
    uncertain_count: u64,
    uncertain_bytes: u64,
}

impl PoolTrack {
    /// Id пула (колсайт с ролью `Pool`; 0 — общий пул кучи).
    #[must_use]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Ряд занятой памяти пула.
    #[must_use]
    pub const fn series(&self) -> &MemSeries {
        &self.series
    }

    /// Живых выделений известной судьбы.
    #[must_use]
    pub const fn live_count(&self) -> u64 {
        self.live_count
    }

    /// Живых байт известной судьбы (учётный вес).
    #[must_use]
    pub const fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    /// Живых выделений «неизвестной судьбы» (до перезапуска учёта):
    /// `(штук, байт)`.
    #[must_use]
    pub const fn uncertain(&self) -> (u64, u64) {
        (self.uncertain_count, self.uncertain_bytes)
    }
}

// ── Трек памяти ─────────────────────────────────────────────────────────

/// Операция партии приёма.
#[derive(Copy, Clone, Debug)]
enum Op {
    /// Выделение (`snapshot` — живое из-за пределов истории: только в
    /// живое множество и ряды, без события).
    Alloc {
        a: AllocRecord,
        realloc: bool,
        free_ns: u64,
        snapshot: bool,
    },
    /// Освобождение.
    Free { ptr: u64, space: u32, realloc: bool },
    /// Перезапуск учёта (`MemSampleMark`).
    Epoch { sample_bytes: u64 },
}

/// Событие партии: момент, поток, колсайт зоны, операция.
#[derive(Copy, Clone, Debug)]
struct Pending {
    time_ns: u64,
    thread: u32,
    callsite: LocationId,
    op: Op,
}

/// Освобождение, выделение которого ещё не пришло.
#[derive(Copy, Clone, Debug)]
struct Orphan {
    time_ns: u64,
    thread: u32,
    callsite: LocationId,
    realloc: bool,
}

/// Учёт памяти истории (см. модуль): [`super::Capture::mem`].
#[derive(Clone, Debug, Default)]
pub struct MemTrack {
    /// События истории по времени.
    events: ChunkedVec<MemEvent>,
    /// Живое множество.
    live: LiveSet,
    /// Пулы в порядке появления (общий — первым, когда он есть).
    pools: Vec<PoolTrack>,
    pool_of: FastMap<u32, usize>,
    /// Ряд занятой памяти всех пулов.
    total: MemSeries,
    /// Агрегаты хранимой истории по колсайтам зон.
    callsites: CowCell<FastMap<u32, CallsiteMem>>,
    totals: MemTotals,
    sizes: SizeHistogram,
    /// Стеки по id (`id − 1`; пустой — не определён).
    stacks: ChunkedVec<Arc<[u64]>>,
    /// Модули по адресу загрузки.
    modules: Arc<Vec<Module>>,
    /// Перезапуски учёта: `(момент, нс; шаг семплинга)`.
    epochs: Arc<Vec<(u64, u64)>>,
    last_epoch: u64,
    sample_bytes: u64,
    /// Были ли события с весом ≠ размеру (семплинг).
    weighted: bool,
    integrity: MemIntegrity,
    /// Партия приёма (см. модуль).
    pending: Vec<Pending>,
    /// Освобождения без выделения — до рубежа.
    orphans: FastMap<(u32, u64), Vec<Orphan>>,
    /// Повторные выделения живых адресов — разрешаются на рубеже:
    /// `(пространство, адрес, момент)`.
    dups: Vec<(u32, u64, u64)>,
    /// Загрузка файла: партия — весь файл, порядок после сортировки
    /// окончателен (сирот и повторов нет).
    bulk: bool,
    /// События памяти выброшены (пауза живой истории) до этого момента:
    /// перезапуск учёта перед следующей партией.
    gap_until: Option<u64>,
}

impl MemTrack {
    // ── Чтение ──────────────────────────────────────────────────────────

    /// Записей памяти не было (ни событий, ни живых, ни рядов).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.live.is_empty() && self.pools.is_empty()
    }

    /// События хранимой истории по времени.
    #[must_use]
    pub fn events(&self) -> ChunkSlice<'_, MemEvent> {
        self.events.view()
    }

    /// События в окне `[start, end)`.
    #[must_use]
    pub fn events_in(&self, range: TimeRange) -> ChunkSlice<'_, MemEvent> {
        let v = self.events.view();
        let from = v.partition_point(|e| e.time_ns < range.start_ns);
        let to = v.partition_point(|e| e.time_ns < range.end_ns).max(from);
        v.slice(from..to)
    }

    /// Живые выделения (в том числе «неизвестной судьбы» —
    /// [`MemTrack::is_uncertain`]), в произвольном порядке.
    pub fn live(&self) -> impl Iterator<Item = &LiveAlloc> {
        self.live.iter()
    }

    /// Живых выделений всего (с «неизвестной судьбы»).
    #[must_use]
    pub fn live_len(&self) -> usize {
        self.live.len()
    }

    /// Живое выделение по адресу (последняя версия).
    #[must_use]
    pub fn live_at(&self, space: u32, ptr: u64) -> Option<&LiveAlloc> {
        self.live.find_best(space, ptr, |e| Some(e.time_ns))
    }

    /// Выделение до последнего перезапуска учёта: его освобождение могло
    /// быть не записано — не утечка и не в живой памяти пула.
    #[must_use]
    pub fn is_uncertain(&self, a: &LiveAlloc) -> bool {
        a.time_ns < self.last_epoch
    }

    /// Живых байт известной судьбы (все пулы).
    #[must_use]
    pub fn live_bytes(&self) -> u64 {
        self.pools.iter().map(|p| p.live_bytes).sum()
    }

    /// Живых выделений известной судьбы (все пулы).
    #[must_use]
    pub fn live_count(&self) -> u64 {
        self.pools.iter().map(|p| p.live_count).sum()
    }

    /// Живых «неизвестной судьбы»: `(штук, байт)`.
    #[must_use]
    pub fn uncertain(&self) -> (u64, u64) {
        self.pools.iter().fold((0, 0), |acc, p| {
            (acc.0 + p.uncertain_count, acc.1 + p.uncertain_bytes)
        })
    }

    /// Пулы (в порядке появления).
    #[must_use]
    pub fn pools(&self) -> &[PoolTrack] {
        &self.pools
    }

    /// Пул по id.
    #[must_use]
    pub fn pool(&self, id: u32) -> Option<&PoolTrack> {
        self.pool_of.get(&id).map(|&i| &self.pools[i])
    }

    /// Ряд занятой памяти всех пулов (с одним пулом — его ряд: второй не
    /// ведётся).
    #[must_use]
    pub fn total(&self) -> &MemSeries {
        match self.pools.as_slice() {
            [only] => &only.series,
            _ => &self.total,
        }
    }

    /// Счётчики хранимой истории по колсайтам зон (`NONE` — вне зон), в
    /// произвольном порядке.
    pub fn callsites(&self) -> impl Iterator<Item = (LocationId, CallsiteMem)> + '_ {
        self.callsites
            .iter()
            .map(|(&id, &m)| (LocationId::from_raw(id), m))
    }

    /// Счётчики колсайта зоны за хранимую историю.
    #[must_use]
    pub fn callsite(&self, callsite: LocationId) -> Option<CallsiteMem> {
        self.callsites.get(&callsite.raw()).copied()
    }

    /// Итоги хранимой истории.
    #[must_use]
    pub const fn totals(&self) -> MemTotals {
        self.totals
    }

    /// Распределение размеров выделений хранимой истории.
    #[must_use]
    pub const fn sizes(&self) -> &SizeHistogram {
        &self.sizes
    }

    /// Стек по id (`DefCallstack`): адреса от места события наружу.
    #[must_use]
    pub fn callstack(&self, id: u32) -> Option<&[u64]> {
        let i = usize::try_from(id.checked_sub(1)?).ok()?;
        self.stacks.get(i).map(|s| &**s).filter(|s| !s.is_empty())
    }

    /// Определённых стеков (наибольший id).
    #[must_use]
    pub fn callstack_count(&self) -> usize {
        self.stacks.len()
    }

    /// Модули образа процесса по адресу загрузки.
    #[must_use]
    pub fn modules(&self) -> &[Module] {
        &self.modules
    }

    /// Модуль адреса и смещение в нём.
    #[must_use]
    pub fn module_of(&self, addr: u64) -> Option<(&Module, u64)> {
        let i = self
            .modules
            .partition_point(|m| m.base <= addr)
            .checked_sub(1)?;
        let m = &self.modules[i];
        m.contains(addr).then(|| (m, addr - m.base))
    }

    /// Перезапуски учёта (`MemSampleMark`): `(момент, нс; шаг
    /// семплинга, байт)`.
    #[must_use]
    pub fn epochs(&self) -> &[(u64, u64)] {
        &self.epochs
    }

    /// Последний перезапуск учёта, нс (0 — не было).
    #[must_use]
    pub const fn last_epoch(&self) -> u64 {
        self.last_epoch
    }

    /// Шаг семплинга по байтам последнего перезапуска (0 — каждое
    /// выделение).
    #[must_use]
    pub const fn sample_bytes(&self) -> u64 {
        self.sample_bytes
    }

    /// Семплинг: числа — оценки (веса образцов).
    #[must_use]
    pub const fn is_sampled(&self) -> bool {
        self.weighted || self.sample_bytes > 0
    }

    /// Счётчики целостности.
    #[must_use]
    pub const fn integrity(&self) -> MemIntegrity {
        self.integrity
    }

    // ── Приём ───────────────────────────────────────────────────────────

    pub(super) fn set_bulk(&mut self, bulk: bool) {
        self.bulk = bulk;
    }

    /// Выделение потока (или снимок живого из системного потока).
    pub(super) fn push_alloc(
        &mut self,
        time_ns: u64,
        thread: u32,
        callsite: LocationId,
        a: &AllocRecord,
        snapshot: bool,
    ) {
        self.weighted |= a.weight != a.size;
        self.pending.push(Pending {
            time_ns,
            thread,
            callsite,
            op: Op::Alloc {
                a: *a,
                realloc: false,
                free_ns: time_ns,
                snapshot,
            },
        });
    }

    /// Освобождение.
    pub(super) fn push_free(
        &mut self,
        time_ns: u64,
        thread: u32,
        callsite: LocationId,
        ptr: u64,
        space: u32,
    ) {
        self.pending.push(Pending {
            time_ns,
            thread,
            callsite,
            op: Op::Free {
                ptr,
                space,
                realloc: false,
            },
        });
    }

    /// Перевыделение: освобождение прежнего в `free_ns`, выделение нового
    /// в `time_ns`.
    pub(super) fn push_realloc(
        &mut self,
        time_ns: u64,
        free_ns: u64,
        thread: u32,
        callsite: LocationId,
        r: &ReallocRecord,
    ) {
        self.weighted |= r.weight != r.new_size;
        self.pending.push(Pending {
            time_ns: free_ns,
            thread,
            callsite,
            op: Op::Free {
                ptr: r.old_ptr,
                space: r.space,
                realloc: true,
            },
        });
        self.pending.push(Pending {
            time_ns,
            thread,
            callsite,
            op: Op::Alloc {
                a: AllocRecord {
                    ptr: r.new_ptr,
                    size: r.new_size,
                    align: r.align,
                    pool: r.pool,
                    callstack: r.callstack,
                    weight: r.weight,
                    space: r.space,
                    zone: r.zone,
                    thread: 0,
                },
                realloc: true,
                free_ns,
                snapshot: false,
            },
        });
    }

    /// Перезапуск учёта в `time_ns`.
    pub(super) fn push_epoch(&mut self, time_ns: u64, sample_bytes: u64) {
        self.pending.push(Pending {
            time_ns,
            thread: 0,
            callsite: LocationId::NONE,
            op: Op::Epoch { sample_bytes },
        });
    }

    /// События памяти выброшены до `time_ns` (пауза живой истории):
    /// перед следующей партией — перезапуск учёта.
    pub(super) fn note_skipped(&mut self, time_ns: u64) {
        self.gap_until = Some(self.gap_until.map_or(time_ns, |t| t.max(time_ns)));
    }

    /// Модуль (`DefModule`).
    pub(super) fn define_module(&mut self, id: u32, base: u64, size: u64, path: &str) {
        if self
            .modules
            .iter()
            .any(|m| m.id == id && m.base == base && m.size == size)
        {
            return;
        }
        let modules = Arc::make_mut(&mut self.modules);
        modules.retain(|m| m.id != id);
        let at = modules.partition_point(|m| m.base <= base);
        modules.insert(
            at,
            Module {
                id,
                base,
                size,
                path: Arc::from(path),
            },
        );
    }

    /// Стек (`DefCallstack`). Защита от мусора: id не дальше 2^20 от уже
    /// известных.
    pub(super) fn define_callstack(&mut self, id: u32, frames: impl Iterator<Item = u64>) {
        let Some(i) = id.checked_sub(1).and_then(|i| usize::try_from(i).ok()) else {
            return;
        };
        if i >= self.stacks.len() + (1 << 20) {
            return;
        }
        let frames: Arc<[u64]> = frames.collect();
        if i < self.stacks.len() {
            if self.stacks.get(i).is_some_and(|s| s.is_empty())
                && let Some(slot) = self.stacks.get_mut(i)
            {
                *slot = frames;
            }
            return;
        }
        while self.stacks.len() < i {
            self.stacks.push(Arc::from([]));
        }
        self.stacks.push(frames);
    }

    /// Применить партию (см. модуль). `frontier` — рубеж, до которого все
    /// потоки заведомо слиты (сироты и повторы старше — окончательны).
    pub(super) fn flush(&mut self, frontier: u64) {
        if let Some(t) = self.gap_until.take() {
            self.pending.push(Pending {
                time_ns: t,
                thread: 0,
                callsite: LocationId::NONE,
                op: Op::Epoch {
                    sample_bytes: self.sample_bytes,
                },
            });
        }
        if self.pending.is_empty() && self.orphans.is_empty() && self.dups.is_empty() {
            return;
        }
        let mut batch = std::mem::take(&mut self.pending);
        // Устойчиво: у одного потока порядок записей сохраняется.
        batch.sort_by_key(|p| p.time_ns);
        for p in &batch {
            match p.op {
                Op::Alloc {
                    a,
                    realloc,
                    free_ns,
                    snapshot,
                } => self.apply_alloc(p, &a, realloc, free_ns, snapshot),
                Op::Free {
                    ptr,
                    space,
                    realloc,
                } => self.apply_free(p, ptr, space, realloc),
                Op::Epoch { sample_bytes } => self.apply_epoch(p.time_ns, sample_bytes),
            }
        }
        batch.clear();
        self.pending = batch;
        let frontier = if self.bulk { u64::MAX } else { frontier };
        self.settle(frontier);
    }

    fn pool_index(&mut self, id: u32) -> usize {
        if let Some(&i) = self.pool_of.get(&id) {
            return i;
        }
        // Второй пул: общий ряд начинается с ряда первого (пока пул один,
        // общий ряд — его ряд, отдельно не ведётся).
        if let [only] = self.pools.as_slice() {
            self.total = only.series.clone();
        }
        self.pools.push(PoolTrack {
            id,
            ..PoolTrack::default()
        });
        let i = self.pools.len() - 1;
        self.pool_of.insert(id, i);
        i
    }

    /// Событие — в историю (по месту, если запоздало) и в агрегаты.
    fn insert_event(&mut self, e: MemEvent) {
        match self.events.last() {
            Some(last) if e.time_ns < last.time_ns => {
                self.integrity.late_events += 1;
                let at = self
                    .events
                    .view()
                    .partition_point(|x| x.time_ns <= e.time_ns);
                self.events.insert(at, e);
            }
            _ => self.events.push(e),
        }
        self.totals.add(&e);
        if e.is_alloc() {
            self.sizes.add(e.size, e.bytes);
        }
        self.callsites
            .get_mut()
            .entry(e.callsite.raw())
            .or_default()
            .add(&e);
    }

    /// Живая память пула `pool` и общий ряд: `delta` байт в `t`.
    fn account(&mut self, pool: u32, t: u64, count: i64, bytes: i64, uncertain: bool) {
        let i = self.pool_index(pool);
        let p = &mut self.pools[i];
        if uncertain {
            p.uncertain_count = p.uncertain_count.saturating_add_signed(count);
            p.uncertain_bytes = p.uncertain_bytes.saturating_add_signed(bytes);
            return;
        }
        p.live_count = p.live_count.saturating_add_signed(count);
        p.live_bytes = p.live_bytes.saturating_add_signed(bytes);
        p.series.add(t, bytes);
        if self.pools.len() > 1 {
            self.total.add(t, bytes);
        }
    }

    fn apply_alloc(
        &mut self,
        p: &Pending,
        a: &AllocRecord,
        realloc: bool,
        free_ns: u64,
        snapshot: bool,
    ) {
        let bytes = i64::try_from(a.weight).unwrap_or(i64::MAX);
        let kind = if realloc {
            MemEventKind::ReallocAlloc
        } else {
            MemEventKind::Alloc
        };
        let event = MemEvent {
            time_ns: p.time_ns,
            ptr: a.ptr,
            size: a.size,
            bytes: a.weight,
            alloc_ns: if realloc { free_ns } else { p.time_ns },
            thread: p.thread,
            callsite: p.callsite,
            alloc_callsite: p.callsite,
            stack: a.callstack,
            pool: a.pool,
            kind,
            flags: if a.space != 0 {
                mem_flags::OWN_SPACE
            } else {
                0
            },
        };
        let uncertain = p.time_ns < self.last_epoch;
        // Освобождение этого блока уже пришло (другой поток слит раньше).
        if !snapshot && let Some(o) = self.take_orphan(a.space, a.ptr, p.time_ns) {
            self.insert_event(event);
            self.account(a.pool, p.time_ns, 1, bytes, uncertain);
            self.free_event(
                &LiveAlloc {
                    ptr: a.ptr,
                    space: a.space,
                    time_ns: p.time_ns,
                    size: a.size,
                    bytes: a.weight,
                    thread: p.thread,
                    callsite: p.callsite,
                    stack: a.callstack,
                    pool: a.pool,
                },
                o.time_ns,
                o.thread,
                o.callsite,
                o.realloc,
                0,
            );
            return;
        }
        // Адрес уже жив (версия не новее этой): его освобождение потеряно —
        // или ещё не пришло.
        let dup = self.live.insert(LiveAlloc {
            ptr: a.ptr,
            space: a.space,
            time_ns: p.time_ns,
            size: a.size,
            bytes: a.weight,
            thread: p.thread,
            callsite: p.callsite,
            stack: a.callstack,
            pool: a.pool,
        });
        if dup {
            if self.bulk {
                self.miss_older(a.space, a.ptr, p.time_ns);
            } else {
                self.dups.push((a.space, a.ptr, p.time_ns));
            }
        }
        if !snapshot {
            self.insert_event(event);
        }
        self.account(a.pool, p.time_ns, 1, bytes, uncertain);
    }

    fn apply_free(&mut self, p: &Pending, ptr: u64, space: u32, realloc: bool) {
        let t = p.time_ns;
        let removed = self
            .live
            .remove_best(space, ptr, |e| (e.time_ns <= t).then_some(e.time_ns));
        match removed {
            Some(a) => self.free_event(&a, t, p.thread, p.callsite, realloc, 0),
            None if self.bulk => self.integrity.unknown_frees += 1,
            None => self.orphans.entry((space, ptr)).or_default().push(Orphan {
                time_ns: t,
                thread: p.thread,
                callsite: p.callsite,
                realloc,
            }),
        }
    }

    /// Событие освобождения блока `a` (уже снятого с живых) и учёт.
    fn free_event(
        &mut self,
        a: &LiveAlloc,
        t: u64,
        thread: u32,
        callsite: LocationId,
        realloc: bool,
        flags: u8,
    ) {
        let uncertain = a.time_ns < self.last_epoch;
        self.insert_event(MemEvent {
            time_ns: t,
            ptr: a.ptr,
            size: a.size,
            bytes: a.bytes,
            alloc_ns: a.time_ns,
            thread,
            callsite,
            alloc_callsite: a.callsite,
            stack: a.stack,
            pool: a.pool,
            kind: if realloc {
                MemEventKind::ReallocFree
            } else {
                MemEventKind::Free
            },
            flags: flags
                | if uncertain { mem_flags::UNCERTAIN } else { 0 }
                | if a.space != 0 {
                    mem_flags::OWN_SPACE
                } else {
                    0
                },
        });
        let bytes = i64::try_from(a.bytes).unwrap_or(i64::MAX);
        self.account(a.pool, t, -1, -bytes, uncertain);
    }

    /// Самое раннее освобождение-сирота адреса не раньше `t`.
    fn take_orphan(&mut self, space: u32, ptr: u64, t: u64) -> Option<Orphan> {
        if self.orphans.is_empty() {
            return None;
        }
        let list = self.orphans.get_mut(&(space, ptr))?;
        let (i, _) = list
            .iter()
            .enumerate()
            .filter(|(_, o)| o.time_ns >= t)
            .min_by_key(|(_, o)| o.time_ns)?;
        let o = list.swap_remove(i);
        if list.is_empty() {
            self.orphans.remove(&(space, ptr));
        }
        Some(o)
    }

    /// Версии адреса старше `t` — освобождены в `t` (их освобождение
    /// потеряно).
    fn miss_older(&mut self, space: u32, ptr: u64, t: u64) {
        while let Some(a) = self
            .live
            .remove_best(space, ptr, |e| (e.time_ns < t).then_some(e.time_ns))
        {
            self.integrity.missed_frees += 1;
            self.free_event(&a, t, a.thread, LocationId::NONE, false, mem_flags::MISSED);
        }
    }

    /// Рубеж: сироты старше — освобождения неизвестных адресов; повторы
    /// старше — потерянные освобождения.
    fn settle(&mut self, frontier: u64) {
        if !self.orphans.is_empty() {
            let mut unknown = 0u64;
            self.orphans.retain(|_, list| {
                list.retain(|o| {
                    let keep = o.time_ns >= frontier;
                    unknown += u64::from(!keep);
                    keep
                });
                !list.is_empty()
            });
            self.integrity.unknown_frees += unknown;
        }
        if !self.dups.is_empty() {
            let mut dups = std::mem::take(&mut self.dups);
            dups.retain(|&(space, ptr, t)| {
                if t < frontier {
                    self.miss_older(space, ptr, t);
                    false
                } else {
                    true
                }
            });
            self.dups = dups;
        }
    }

    /// Перезапуск учёта в `t`: живые до него — «неизвестной судьбы».
    fn apply_epoch(&mut self, t: u64, sample_bytes: u64) {
        let prev = self.last_epoch;
        self.sample_bytes = sample_bytes;
        if !self.epochs.is_empty() && t <= prev {
            return;
        }
        self.last_epoch = t;
        Arc::make_mut(&mut self.epochs).push((t, sample_bytes));
        // Живые, ставшие «неизвестной судьбы»: из живой памяти пулов.
        let mut moved: FastMap<u32, (u64, u64)> = FastMap::default();
        for a in self.live.iter() {
            if a.time_ns >= prev && a.time_ns < t {
                let m = moved.entry(a.pool).or_default();
                m.0 += 1;
                m.1 = m.1.saturating_add(a.bytes);
            }
        }
        let mut moved: Vec<_> = moved.into_iter().collect();
        moved.sort_unstable_by_key(|m| m.0);
        for (pool, (count, bytes)) in moved {
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
            self.account(pool, t, -count, -bytes, false);
            self.account(pool, t, count, bytes, true);
        }
    }

    // ── Удержание, снимок, память ──────────────────────────────────────

    /// Событий в истории (для предела удержания).
    pub(super) fn len(&self) -> usize {
        self.events.len()
    }

    /// Событий раньше `t`.
    pub(super) fn ending_before(&self, t: u64) -> usize {
        self.events.view().partition_point(|e| e.time_ns < t)
    }

    /// Срезать события раньше `cut` (агрегаты вычитают их; живое
    /// множество не трогается — живые выделения переживают удержание).
    pub(super) fn retain_since(&mut self, cut: u64) {
        let k = self.ending_before(cut);
        if k > 0 {
            let callsites = self.callsites.get_mut();
            for e in self.events.view().slice(0..k).iter() {
                self.totals.sub(e);
                if e.is_alloc() {
                    self.sizes.sub(e.size, e.bytes);
                }
                if let Some(m) = callsites.get_mut(&e.callsite.raw()) {
                    m.sub(e);
                    if m.is_empty() {
                        callsites.remove(&e.callsite.raw());
                    }
                }
            }
            self.events.drain_front(k);
        }
        for p in &mut self.pools {
            p.series.retain_since(cut);
        }
        if self.pools.len() > 1 {
            self.total.retain_since(cut);
        }
        if self.epochs.len() > 1 && self.epochs[0].0 < cut {
            let keep = self.epochs.partition_point(|e| e.0 < cut).saturating_sub(1);
            if keep > 0 {
                Arc::make_mut(&mut self.epochs).drain(..keep);
            }
        }
    }

    /// Перед снимком: части «своё/общее» — общими без копии.
    pub(super) fn share(&mut self) {
        self.callsites.share();
        self.total.share();
        for p in &mut self.pools {
            p.series.share();
        }
    }

    /// Забыть события, живое, ряды (стеки и модули — определения —
    /// остаются).
    pub(super) fn clear(&mut self) {
        let stacks = std::mem::take(&mut self.stacks);
        let modules = std::mem::take(&mut self.modules);
        *self = Self {
            stacks,
            modules,
            ..Self::default()
        };
    }

    /// Занятая куча, байт.
    pub(super) fn heap_bytes(&self) -> usize {
        self.events.heap_bytes()
            + self.live.heap_bytes()
            + self.total.heap_bytes()
            + self
                .pools
                .iter()
                .map(|p| p.series.heap_bytes())
                .sum::<usize>()
            + self.stacks.heap_bytes()
            + (0..self.stacks.len())
                .filter_map(|i| self.stacks.get(i))
                .map(|s| s.len() * 8)
                .sum::<usize>()
            + self.callsites.len() * std::mem::size_of::<(u32, CallsiteMem)>() * 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc(ptr: u64, size: u64) -> AllocRecord {
        AllocRecord {
            ptr,
            size,
            align: 8,
            pool: 0,
            callstack: 0,
            weight: size,
            space: 0,
            zone: 0,
            thread: 0,
        }
    }

    #[test]
    fn series_pyramid_matches_naive_min_max() {
        let mut s = MemSeries::default();
        let mut model: Vec<(u64, u64)> = Vec::new();
        let mut v = 0u64;
        let mut x = 0x9E37_79B9u64;
        let n = if cfg!(miri) { 300 } else { 20_000 };
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let d = (x % 1000) as i64 - 480;
            let t = i * 10;
            s.add(t, d);
            v = v.saturating_add_signed(d);
            model.push((t, v));
        }
        for (a, b) in [(0, 5), (13, 4_100), (1_000, 190_000), (0, u64::MAX)] {
            let r = TimeRange::new(a, b);
            let pts: Vec<_> = model.iter().filter(|p| r.contains(p.0)).collect();
            if pts.is_empty() {
                continue;
            }
            let carry = model
                .iter()
                .take_while(|p| p.0 < a)
                .last()
                .map_or(0, |p| p.1);
            let mx = pts.iter().map(|p| p.1).max().unwrap().max(carry);
            let mn = pts.iter().map(|p| p.1).min().unwrap().min(carry);
            assert_eq!(s.max_in(r).unwrap().0, mx, "{a}..{b}");
            assert_eq!(s.min_in(r).unwrap(), mn, "{a}..{b}");
        }
        // Запоздавшая точка в середину: все после неё сдвинуты.
        s.add(55, 1_000_000);
        let after = s.value_at(60);
        assert_eq!(after, model[6].1 + 1_000_000);
        assert_eq!(s.last(), model.last().unwrap().1 + 1_000_000);
        let (peak, _) = s.peak().unwrap();
        assert_eq!(peak, model.iter().map(|p| p.1).max().unwrap() + 1_000_000);
        // Удержание: пик помнится, уровень на начало — тоже.
        let before_cut = s.value_at(99_995);
        s.retain_since(100_000);
        assert_eq!(s.value_at(99_995), before_cut);
        assert_eq!(s.peak().unwrap().0, peak);
        let env = s.envelope(TimeRange::new(100_000, 190_000), 16);
        assert_eq!(env.len(), 16);
        for b in &env {
            let r = TimeRange::new(b.start_ns, b.end_ns);
            assert_eq!(b.max, s.max_in(r).unwrap().0);
        }
    }

    #[test]
    fn out_of_order_free_waits_for_its_alloc() {
        let mut m = MemTrack::default();
        // Партия 1: освобождение (поток 2) пришло раньше выделения.
        m.push_free(200, 2, LocationId::NONE, 0x10, 0);
        m.flush(0);
        assert_eq!(m.live_len(), 0);
        // Партия 2: выделение потока 1 в 100.
        m.push_alloc(100, 1, LocationId::from_raw(3), &alloc(0x10, 64), false);
        m.flush(0);
        assert_eq!(m.live_len(), 0, "сирота нашла выделение");
        assert_eq!(m.live_bytes(), 0);
        let ev: Vec<_> = m.events().iter().map(|e| (e.time_ns, e.kind)).collect();
        assert_eq!(ev, [(100, MemEventKind::Alloc), (200, MemEventKind::Free)]);
        assert_eq!(m.events()[1].alloc_callsite, LocationId::from_raw(3));
        assert_eq!(m.total().max_in(TimeRange::all()), Some((64, 100)));
        assert_eq!(m.integrity().unknown_frees, 0);
    }

    #[test]
    fn reused_address_with_late_free_keeps_the_right_block() {
        let mut m = MemTrack::default();
        // A выделил P в 100 (живо), C выделил P в 300 раньше, чем пришло
        // освобождение B в 200.
        m.push_alloc(100, 1, LocationId::NONE, &alloc(0x20, 10), false);
        m.flush(0);
        m.push_alloc(300, 3, LocationId::NONE, &alloc(0x20, 30), false);
        m.flush(0);
        m.push_free(200, 2, LocationId::NONE, 0x20, 0);
        m.flush(1_000);
        let live: Vec<_> = m.live().map(|a| (a.time_ns, a.size)).collect();
        assert_eq!(live, [(300, 30)], "освобождён блок A, жив блок C");
        assert_eq!(m.live_bytes(), 30);
        assert_eq!(m.integrity().missed_frees, 0);
    }

    #[test]
    fn epoch_moves_live_to_uncertain() {
        let mut m = MemTrack::default();
        m.push_alloc(10, 1, LocationId::NONE, &alloc(0x1, 100), false);
        m.push_alloc(20, 1, LocationId::NONE, &alloc(0x2, 50), false);
        m.flush(0);
        m.push_epoch(30, 0);
        m.push_alloc(40, 1, LocationId::NONE, &alloc(0x3, 7), false);
        m.push_free(50, 1, LocationId::NONE, 0x1, 0);
        m.flush(0);
        assert_eq!(m.live_bytes(), 7);
        assert_eq!(m.uncertain(), (1, 50));
        assert_eq!(m.total().value_at(35), 0);
        assert!(m.events().iter().any(|e| e.is_free() && e.is_uncertain()));
    }
}
