//! Управление объёмом записи (SPEC §4.6): состояние колсайтов (вкл /
//! выкл / выборка), правила по имени, авто-приглушение шумных колсайтов и
//! служебные записи, которые делают поток самоописывающим.
//!
//! # Состояние колсайта
//!
//! [`CallsiteState`] хранится в таблице процесса, индексированной id
//! колсайта (как интернер — одна на процесс, общая для всех профайлеров):
//! горячий путь после [`crate::is_armed`] и id колсайта делает ещё **одну**
//! `Relaxed`-загрузку `u16`. Ноль — «вкл» (по умолчанию), и запись идёт
//! прежним путём; иначе — холодная ветка: «выкл» не пишет ничего, «выборка
//! 1/N» пишет зону с вероятностью ≈ 1/N (генератор потока, без общего
//! счётчика). Выборка действует на зоны; графики, сообщения и отметки
//! кадров при «выборке» пишутся всегда (прирост счётчика и границы кадров
//! нельзя прореживать), при «выкл» — не пишутся.
//!
//! Отличие от эскиза §4.6 («`AtomicU8` в `LocationSlot`, та же кэш-линия»):
//! состояние задаётся по id и по маске имени, а ячейка колсайта может
//! быть не `static` (`Profiler::zone(&slot, …)`), поэтому ссылку на неё
//! нельзя сохранить. Таблица по id — та же одна загрузка, обычно из L1.
//! Первые 65 536 id — в статическом массиве (128 КиБ в `.bss`, страницы
//! выделяются только при записи), остальные — в холодной карте.
//!
//! # Поток
//!
//! Каждое изменение попадает в журнал процесса; коллектор каждого
//! профайлера пишет новые изменения в системный поток записью
//! [`kind::CALLSITE_STATE`], а поздний синк получает в преамбуле текущие
//! «не вкл» состояния (причина [`StateReason::Snapshot`]). Настройки
//! фильтров профайлера — запись [`kind::RECORDING_CONFIG`], отфильтрованные
//! по `min_zone_ns` зоны — агрегат [`kind::FILTERED_ZONES`] в потоке их
//! потока ОС. Разбор — [`ControlRecord::decode`] (читатели формата видят
//! эти записи как `Record::Unknown` и могут пропустить).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::format::{Cursor, put_varint};
use crate::location::{self, Location, LocationId};

/// Виды служебных записей §4.6 (диапазон служебных `0x60–0x7F`).
pub mod kind {
    /// Смена состояния колсайта (системный поток): `tick u64 LE`,
    /// `callsite varint`, `state varint` (0 вкл, 1 выкл, N ≥ 2 — выборка
    /// 1/N), `reason u8` ([`super::StateReason`]), `[rate f64 LE]` (вызовов
    /// в секунду при авто-приглушении), `[mean_ns f64 LE]`.
    pub const CALLSITE_STATE: u8 = 0x67;
    /// Зоны, выброшенные фильтром `min_zone_ns` (поток потока ОС):
    /// `callsite varint`, `count varint`, `total_ticks varint`,
    /// `max_ticks varint`.
    pub const FILTERED_ZONES: u8 = 0x68;
    /// Настройки записи профайлера (системный поток): `tick u64 LE`,
    /// `min_zone_ns varint`, `flags varint` (бит 0 — «по требованию», бит
    /// 1 — авто-приглушение), `[max_rate varint]`, `[max_mean_ns f64 LE]`,
    /// `[target_rate varint]`, `[mute_off u8]`, `[window_ms varint]`.
    pub const RECORDING_CONFIG: u8 = 0x69;
}

/// Состояние колсайта.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum CallsiteState {
    /// Пишется (по умолчанию).
    #[default]
    On,
    /// Не пишется.
    Off,
    /// Зона пишется с вероятностью ≈ 1/N (N ≥ 2; 0 и 1 — то же, что
    /// [`CallsiteState::On`]).
    Sampled(u16),
}

impl CallsiteState {
    /// Код таблицы и потока: 0 вкл, 1 выкл, N ≥ 2 — выборка 1/N.
    #[inline]
    #[must_use]
    pub const fn to_raw(self) -> u16 {
        match self {
            Self::On | Self::Sampled(0 | 1) => 0,
            Self::Off => 1,
            Self::Sampled(n) => n,
        }
    }

    /// Из кода таблицы и потока.
    #[inline]
    #[must_use]
    pub const fn from_raw(raw: u16) -> Self {
        match raw {
            0 => Self::On,
            1 => Self::Off,
            n => Self::Sampled(n),
        }
    }

    /// Выборка 1/N из желаемой частоты: `rate` вызовов/с → не больше
    /// `target` в секунду (N ограничен 65 535).
    #[must_use]
    pub fn sampled_to(rate: f64, target: f64) -> Self {
        if !(rate > target && target > 0.0) {
            return Self::On;
        }
        let n = (rate / target).ceil().clamp(2.0, f64::from(u16::MAX));
        Self::Sampled(n as u16)
    }
}

/// Кто изменил состояние колсайта.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum StateReason {
    /// Вызов API ([`set_callsite_state`], вьюер, CLI).
    Api = 0,
    /// Правило по маске имени ([`set_callsite_state_by_name`]).
    Rule = 1,
    /// Авто-приглушение коллектора ([`AutoMute`]).
    AutoMute = 2,
    /// Снимок текущего состояния в преамбуле позднего синка.
    Snapshot = 3,
}

impl StateReason {
    /// Из байта потока (неизвестное — [`StateReason::Api`]).
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Rule,
            2 => Self::AutoMute,
            3 => Self::Snapshot,
            _ => Self::Api,
        }
    }
}

/// Авто-приглушение шумных колсайтов (§4.6; по умолчанию выключено).
///
/// Коллектор считает зоны каждого колсайта за окно `window` (1 с; при
/// перекодировании, горячий путь не платит). Колсайт с частотой выше
/// `max_rate` вызовов/с **и** средней длительностью меньше `max_mean_ns`
/// переводится в выборку до `target_rate` в секунду (или выключается,
/// `off`), изменение пишется в поток ([`StateReason::AutoMute`], с
/// частотой и средней) и попадает в [`muted_callsites`] — вьюер может
/// показать «инструментация дороже работы». Колсайты с явно заданным
/// состоянием ([`set_callsite_state`]) не трогаются.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct AutoMute {
    /// Порог частоты, вызовов/с (по умолчанию 1 000 000).
    pub max_rate: u64,
    /// Порог средней длительности зоны, нс. `None` — 5 × стоимость пары
    /// begin/end (`StreamInfo::zone_pair_ns`), без калибровки — 100 нс.
    pub max_mean_ns: Option<f64>,
    /// Частота после приглушения, вызовов/с (по умолчанию 10 000).
    pub target_rate: u64,
    /// Выключать колсайт вместо выборки.
    pub off: bool,
    /// Окно переписи (по умолчанию 1 с): решение — по окончании окна.
    pub window: Duration,
}

impl Default for AutoMute {
    fn default() -> Self {
        Self {
            max_rate: 1_000_000,
            max_mean_ns: None,
            target_rate: 10_000,
            off: false,
            window: Duration::from_secs(1),
        }
    }
}

/// Приглушённый коллектором колсайт.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct MutedCallsite {
    /// Колсайт.
    pub callsite: LocationId,
    /// Новое состояние.
    pub state: CallsiteState,
    /// Частота в окне, вызовов/с.
    pub rate: f64,
    /// Средняя длительность зоны, нс.
    pub mean_ns: f64,
}

// ── Таблица ─────────────────────────────────────────────────────────────

/// Id в статической таблице.
const TABLE_LEN: usize = 1 << 16;

/// Состояния колсайтов `0..TABLE_LEN` (id 0 — «нет колсайта», не
/// используется). Ноль — «вкл».
static TABLE: [AtomicU16; TABLE_LEN] = [const { AtomicU16::new(0) }; TABLE_LEN];
/// Есть ли записи в холодной карте (id ≥ 65 536).
static OVERFLOW_USED: AtomicBool = AtomicBool::new(false);
static OVERFLOW: Mutex<Option<HashMap<u32, u16>>> = Mutex::new(None);

/// Код состояния колсайта для горячего пути: одна `Relaxed`-загрузка.
#[inline(always)]
pub(crate) fn raw_state(id: LocationId) -> u16 {
    match TABLE.get(id.raw() as usize) {
        Some(cell) => cell.load(Ordering::Relaxed),
        None => overflow_state(id),
    }
}

#[cold]
#[inline(never)]
fn overflow_state(id: LocationId) -> u16 {
    if !OVERFLOW_USED.load(Ordering::Relaxed) {
        return 0;
    }
    lock(&OVERFLOW)
        .as_ref()
        .and_then(|m| m.get(&id.raw()).copied())
        .unwrap_or(0)
}

fn store_raw(id: LocationId, raw: u16) {
    match TABLE.get(id.raw() as usize) {
        Some(cell) => cell.store(raw, Ordering::Relaxed),
        None => {
            let mut map = lock(&OVERFLOW);
            let map = map.get_or_insert_with(HashMap::new);
            if raw == 0 {
                map.remove(&id.raw());
            } else {
                map.insert(id.raw(), raw);
                OVERFLOW_USED.store(true, Ordering::Relaxed);
            }
        }
    }
}

// ── Правила, журнал ─────────────────────────────────────────────────────

/// Изменение состояния в журнале процесса.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub callsite: LocationId,
    pub state: CallsiteState,
    pub reason: StateReason,
    /// Частота и средняя (нс) — для авто-приглушения.
    pub stats: Option<(f64, f64)>,
}

/// Журнал длиннее — старшая половина выбрасывается, отставшие читатели
/// получают снимок текущего состояния.
const LOG_LIMIT: usize = 4096;

struct Control {
    rules: Vec<(String, CallsiteState)>,
    /// Колсайты с явным состоянием: авто-приглушение их не трогает.
    pinned: std::collections::BTreeSet<u32>,
    muted: Vec<MutedCallsite>,
    log: Vec<Change>,
    /// Номер первой записи `log` за жизнь процесса.
    log_base: u64,
}

static CONTROL: Mutex<Control> = Mutex::new(Control {
    rules: Vec::new(),
    pinned: std::collections::BTreeSet::new(),
    muted: Vec::new(),
    log: Vec::new(),
    log_base: 0,
});
/// Есть ли правила (быстрый выход в `on_intern`).
static HAS_RULES: AtomicBool = AtomicBool::new(false);
/// Номер следующей записи журнала (быстрый «ничего нового» для коллектора).
static LOG_END: AtomicU64 = AtomicU64::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Control {
    fn apply(&mut self, change: Change) {
        let raw = change.state.to_raw();
        if raw_state(change.callsite) == raw && change.reason != StateReason::AutoMute {
            return;
        }
        store_raw(change.callsite, raw);
        if self.log.len() >= LOG_LIMIT {
            let cut = LOG_LIMIT / 2;
            self.log.drain(..cut);
            self.log_base += cut as u64;
        }
        self.log.push(change);
        LOG_END.store(self.log_base + self.log.len() as u64, Ordering::Release);
    }
}

/// Задать состояние колсайта `id` (вызов API: вьюер, CLI, тесты).
/// Колсайт становится «закреплённым» — авто-приглушение его не трогает.
/// Действует на все профайлеры процесса (как интернер колсайтов).
pub fn set_callsite_state(id: LocationId, state: CallsiteState) {
    if id.is_none() {
        return;
    }
    let mut c = lock(&CONTROL);
    c.pinned.insert(id.raw());
    c.muted.retain(|m| m.callsite != id);
    c.apply(Change {
        callsite: id,
        state,
        reason: StateReason::Api,
        stats: None,
    });
}

/// Задать состояние всем колсайтам, чьё имя подходит под маску `pattern`
/// (`*` — любая подстрока, `?` — один символ), и запомнить правило для
/// колсайтов, которые появятся позже. Более позднее правило перекрывает
/// раннее. Возвращает, сколько уже известных колсайтов подошло.
///
/// ```
/// use prof_core::{CallsiteState, set_callsite_state_by_name};
///
/// // Выключить все зоны «alloc*», прорядить «parse::token» до 1 из 64.
/// set_callsite_state_by_name("alloc*", CallsiteState::Off);
/// set_callsite_state_by_name("parse::token", CallsiteState::Sampled(64));
/// # prof_core::clear_callsite_rules();
/// ```
#[allow(clippy::must_use_candidate)]
pub fn set_callsite_state_by_name(pattern: &str, state: CallsiteState) -> usize {
    let locations = location::locations();
    let mut c = lock(&CONTROL);
    c.rules.retain(|(p, _)| p != pattern);
    c.rules.push((pattern.to_owned(), state));
    HAS_RULES.store(true, Ordering::Release);
    let mut matched = 0;
    for (index, loc) in locations.iter().enumerate() {
        if glob_match(pattern, &loc.name) {
            matched += 1;
            let id = LocationId::from_raw(u32::try_from(index + 1).unwrap_or(u32::MAX));
            c.apply(Change {
                callsite: id,
                state,
                reason: StateReason::Rule,
                stats: None,
            });
        }
    }
    matched
}

/// Забыть правила по имени (уже применённые состояния остаются).
pub fn clear_callsite_rules() {
    let mut c = lock(&CONTROL);
    c.rules.clear();
    HAS_RULES.store(false, Ordering::Release);
}

/// Вернуть все колсайты во «вкл», снять закрепления, забыть правила и
/// список приглушённых.
pub fn reset_callsite_states() {
    let count = location::location_count();
    let mut c = lock(&CONTROL);
    c.rules.clear();
    HAS_RULES.store(false, Ordering::Release);
    c.pinned.clear();
    c.muted.clear();
    for index in 0..count {
        let id = LocationId::from_raw(u32::try_from(index + 1).unwrap_or(u32::MAX));
        if raw_state(id) != 0 {
            c.apply(Change {
                callsite: id,
                state: CallsiteState::On,
                reason: StateReason::Api,
                stats: None,
            });
        }
    }
}

/// Состояние колсайта `id`.
#[must_use]
pub fn callsite_state(id: LocationId) -> CallsiteState {
    CallsiteState::from_raw(raw_state(id))
}

/// Колсайты не во «вкл» (по возрастанию id).
#[must_use]
pub fn callsite_states() -> Vec<(LocationId, CallsiteState)> {
    let count = location::location_count();
    (1..=count)
        .filter_map(|raw| {
            let id = LocationId::from_raw(u32::try_from(raw).ok()?);
            let state = raw_state(id);
            (state != 0).then(|| (id, CallsiteState::from_raw(state)))
        })
        .collect()
}

/// Колсайты, приглушённые коллектором ([`AutoMute`]), по порядку.
#[must_use]
pub fn muted_callsites() -> Vec<MutedCallsite> {
    lock(&CONTROL).muted.clone()
}

/// Колсайт `id` только что интернирован: применить правила по имени.
pub(crate) fn on_intern(id: LocationId, loc: &Location) {
    if !HAS_RULES.load(Ordering::Acquire) {
        return;
    }
    let mut c = lock(&CONTROL);
    let state = c
        .rules
        .iter()
        .rev()
        .find(|(p, _)| glob_match(p, &loc.name))
        .map(|(_, s)| *s);
    if let Some(state) = state {
        c.apply(Change {
            callsite: id,
            state,
            reason: StateReason::Rule,
            stats: None,
        });
    }
}

/// Приглушить колсайт (коллектор). `false` — закреплён или уже не «вкл».
pub(crate) fn auto_mute(muted: MutedCallsite) -> bool {
    let mut c = lock(&CONTROL);
    if c.pinned.contains(&muted.callsite.raw()) || raw_state(muted.callsite) != 0 {
        return false;
    }
    c.muted.push(muted);
    c.apply(Change {
        callsite: muted.callsite,
        state: muted.state,
        reason: StateReason::AutoMute,
        stats: Some((muted.rate, muted.mean_ns)),
    });
    true
}

/// Номер следующей записи журнала (без блокировки).
#[inline]
pub(crate) fn log_end() -> u64 {
    LOG_END.load(Ordering::Acquire)
}

/// Изменения журнала с номера `from`. `Err(end)` — читатель отстал
/// (записи выброшены): отдать снимок текущего состояния и продолжить с
/// `end`.
pub(crate) fn changes_since(from: u64, out: &mut Vec<Change>) -> Result<u64, u64> {
    let c = lock(&CONTROL);
    let end = c.log_base + c.log.len() as u64;
    if from < c.log_base {
        return Err(end);
    }
    let skip = usize::try_from(from - c.log_base).unwrap_or(usize::MAX);
    out.extend(c.log.iter().skip(skip).copied());
    Ok(end)
}

/// Маска имени: `*` — любая подстрока, `?` — один символ, остальное —
/// буквально (с учётом регистра).
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

// ── Записи потока ───────────────────────────────────────────────────────

/// Служебная запись §4.6, разобранная из `Record::Unknown`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ControlRecord {
    /// Смена состояния колсайта.
    CallsiteState {
        /// Тик записи (для изменений — момент слива коллектора, для
        /// авто-приглушения — момент решения).
        tick: u64,
        /// Колсайт.
        callsite: LocationId,
        /// Новое состояние.
        state: CallsiteState,
        /// Причина.
        reason: StateReason,
        /// Частота, вызовов/с (авто-приглушение).
        rate: Option<f64>,
        /// Средняя длительность зоны, нс (авто-приглушение).
        mean_ns: Option<f64>,
    },
    /// Зоны колсайта, выброшенные фильтром `min_zone_ns`.
    FilteredZones {
        /// Колсайт.
        callsite: LocationId,
        /// Сколько зон.
        count: u64,
        /// Их суммарная длительность, тики.
        total_ticks: u64,
        /// Самая длинная из них, тики.
        max_ticks: u64,
    },
    /// Настройки записи профайлера.
    RecordingConfig {
        /// Тик записи.
        tick: u64,
        /// Порог `min_zone_ns` (0 — фильтра нет).
        min_zone_ns: u64,
        /// Режим «писать только при подключённом синке».
        on_demand: bool,
        /// Авто-приглушение (`None` — выключено).
        auto_mute: Option<AutoMute>,
    },
}

impl ControlRecord {
    /// Разобрать payload служебного вида `kind`. `None` — не служебная
    /// запись §4.6 или payload испорчен.
    #[must_use]
    pub fn decode(kind: u8, payload: &[u8]) -> Option<Self> {
        let mut c = Cursor::new(payload);
        match kind {
            kind::CALLSITE_STATE => {
                let tick = c.u64_le().ok()?;
                let callsite = LocationId::from_raw(c.varint_u32().ok()?);
                let state = CallsiteState::from_raw(u16::try_from(c.varint().ok()?).ok()?);
                let reason = StateReason::from_u8(c.u8().ok()?);
                let rate = c.u64_le().ok().map(f64::from_bits);
                let mean_ns = c.u64_le().ok().map(f64::from_bits);
                Some(Self::CallsiteState {
                    tick,
                    callsite,
                    state,
                    reason,
                    rate,
                    mean_ns,
                })
            }
            kind::FILTERED_ZONES => Some(Self::FilteredZones {
                callsite: LocationId::from_raw(c.varint_u32().ok()?),
                count: c.varint().ok()?,
                total_ticks: c.varint().ok()?,
                max_ticks: c.varint().ok()?,
            }),
            kind::RECORDING_CONFIG => {
                let tick = c.u64_le().ok()?;
                let min_zone_ns = c.varint().ok()?;
                let flags = c.varint().ok()?;
                let auto_mute = (flags & 2 != 0).then(|| AutoMute {
                    max_rate: c.varint().unwrap_or(0),
                    max_mean_ns: c.u64_le().ok().map(f64::from_bits).filter(|v| *v > 0.0),
                    target_rate: c.varint().unwrap_or(0),
                    off: c.u8().unwrap_or(0) != 0,
                    window: Duration::from_millis(c.varint().unwrap_or(1000)),
                });
                Some(Self::RecordingConfig {
                    tick,
                    min_zone_ns,
                    on_demand: flags & 1 != 0,
                    auto_mute,
                })
            }
            _ => None,
        }
    }

    /// Разобрать запись блока (`Record::Unknown` служебного вида).
    #[must_use]
    pub fn from_record(record: &crate::format::Record<'_>) -> Option<Self> {
        match record {
            crate::format::Record::Unknown { kind, payload } => Self::decode(*kind, payload),
            _ => None,
        }
    }

    /// Вид и payload записи.
    #[must_use]
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut out = Vec::with_capacity(32);
        match *self {
            Self::CallsiteState {
                tick,
                callsite,
                state,
                reason,
                rate,
                mean_ns,
            } => {
                out.extend_from_slice(&tick.to_le_bytes());
                put_varint(&mut out, u64::from(callsite.raw()));
                put_varint(&mut out, u64::from(state.to_raw()));
                out.push(reason as u8);
                if let (Some(rate), Some(mean)) = (rate, mean_ns) {
                    out.extend_from_slice(&rate.to_bits().to_le_bytes());
                    out.extend_from_slice(&mean.to_bits().to_le_bytes());
                }
                (kind::CALLSITE_STATE, out)
            }
            Self::FilteredZones {
                callsite,
                count,
                total_ticks,
                max_ticks,
            } => {
                put_varint(&mut out, u64::from(callsite.raw()));
                put_varint(&mut out, count);
                put_varint(&mut out, total_ticks);
                put_varint(&mut out, max_ticks);
                (kind::FILTERED_ZONES, out)
            }
            Self::RecordingConfig {
                tick,
                min_zone_ns,
                on_demand,
                auto_mute,
            } => {
                out.extend_from_slice(&tick.to_le_bytes());
                put_varint(&mut out, min_zone_ns);
                let flags = u64::from(on_demand) | (u64::from(auto_mute.is_some()) << 1);
                put_varint(&mut out, flags);
                if let Some(a) = auto_mute {
                    put_varint(&mut out, a.max_rate);
                    out.extend_from_slice(&a.max_mean_ns.unwrap_or(0.0).to_bits().to_le_bytes());
                    put_varint(&mut out, a.target_rate);
                    out.push(u8::from(a.off));
                    put_varint(
                        &mut out,
                        u64::try_from(a.window.as_millis()).unwrap_or(u64::MAX),
                    );
                }
                (kind::RECORDING_CONFIG, out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_stars_and_marks() {
        assert!(glob_match("*", ""));
        assert!(glob_match("alloc*", "alloc_small"));
        assert!(!glob_match("alloc*", "realloc"));
        assert!(glob_match("*alloc*", "realloc_big"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("parse::*::token", "parse::json::token"));
        assert!(glob_match("*.rs", "лог.rs"), "символы, не байты");
        assert!(!glob_match("x", "xy"));
    }

    #[test]
    fn raw_codes_round_trip() {
        for s in [
            CallsiteState::On,
            CallsiteState::Off,
            CallsiteState::Sampled(2),
            CallsiteState::Sampled(u16::MAX),
        ] {
            assert_eq!(CallsiteState::from_raw(s.to_raw()), s);
        }
        assert_eq!(CallsiteState::Sampled(1).to_raw(), 0);
        assert_eq!(
            CallsiteState::sampled_to(2_000_000.0, 10_000.0),
            CallsiteState::Sampled(200)
        );
        assert_eq!(CallsiteState::sampled_to(5.0, 10.0), CallsiteState::On);
    }

    #[test]
    fn records_round_trip() {
        let recs = [
            ControlRecord::CallsiteState {
                tick: 77,
                callsite: LocationId::from_raw(3),
                state: CallsiteState::Sampled(40),
                reason: StateReason::AutoMute,
                rate: Some(2.5e6),
                mean_ns: Some(12.0),
            },
            ControlRecord::CallsiteState {
                tick: 1,
                callsite: LocationId::from_raw(70_000),
                state: CallsiteState::Off,
                reason: StateReason::Rule,
                rate: None,
                mean_ns: None,
            },
            ControlRecord::FilteredZones {
                callsite: LocationId::from_raw(9),
                count: 1000,
                total_ticks: 12_345,
                max_ticks: 99,
            },
            ControlRecord::RecordingConfig {
                tick: 5,
                min_zone_ns: 250,
                on_demand: true,
                auto_mute: Some(AutoMute {
                    max_mean_ns: Some(50.0),
                    ..AutoMute::default()
                }),
            },
            ControlRecord::RecordingConfig {
                tick: 6,
                min_zone_ns: 0,
                on_demand: false,
                auto_mute: None,
            },
        ];
        for r in recs {
            let (kind, payload) = r.encode();
            assert_eq!(ControlRecord::decode(kind, &payload), Some(r));
        }
        assert_eq!(ControlRecord::decode(0x7F, &[]), None);
        assert_eq!(ControlRecord::decode(kind::FILTERED_ZONES, &[1]), None);
    }

    #[test]
    fn overflow_ids_are_stored_in_the_cold_map() {
        let id = LocationId::from_raw(TABLE_LEN as u32 + 12_345);
        assert_eq!(raw_state(id), 0);
        store_raw(id, 7);
        assert_eq!(callsite_state(id), CallsiteState::Sampled(7));
        store_raw(id, 0);
        assert_eq!(callsite_state(id), CallsiteState::On);
    }
}
