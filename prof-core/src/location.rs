//! Колсайты: глобальный интернер [`Location`] → [`LocationId`].
//!
//! Таблица одна на процесс и не зависит от [`crate::Profiler`]: один и тот
//! же `static` [`LocationSlot`] в макросе даёт один и тот же id для любого
//! профайлера (раньше таблица жила в профайлере, и второй экземпляр видел
//! чужие id). Таблица только растёт; id плотные, с единицы.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::format::{PlotDef, Role};

/// Идентификатор интернированного [`Location`]. Ноль — «нет колсайта».
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct LocationId(u32);

impl LocationId {
    /// Id событий без колсайта.
    pub const NONE: Self = Self(0);

    /// Сырой номер. `0` — [`Self::NONE`].
    #[inline]
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Id из сырого номера (например, прочитанного из файла).
    #[inline]
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    /// `true`, если id не называет колсайт.
    #[inline]
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    /// Индекс в таблице колсайтов (`raw - 1`), `None` для [`Self::NONE`].
    #[inline]
    #[must_use]
    pub const fn index(self) -> Option<usize> {
        if self.0 == 0 {
            None
        } else {
            Some((self.0 - 1) as usize)
        }
    }
}

/// Где записано событие: зона, кадр, график, счётчик или сообщение.
///
/// Строки — `Cow`: у колсайтов из макросов они `'static` и не копируются,
/// у загруженных из файла — владеющие. Динамический аргумент зоны живёт в
/// событии, а не здесь, поэтому статистика группируется по колсайту.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    /// Подпись во вьюере. Для [`crate::profile_function`] — путь функции.
    pub name: Cow<'static, str>,
    /// `file!()` колсайта.
    pub file: Cow<'static, str>,
    /// `line!()` колсайта.
    pub line: u32,
    /// Путь функции, внутри которой колсайт.
    pub function: Cow<'static, str>,
    /// Категория (`"io"`, `"parse"`…). Пустая строка — без категории.
    /// Вьюер красит зоны одной категории в один тон.
    pub category: Cow<'static, str>,
    /// Явный цвет `0xRRGGBB`. `None` — цвет выбирает вьюер (по имени или
    /// категории).
    pub color: Option<u32>,
    /// Роль колсайта (зона, кадр, график, сообщение…) — поле `role`
    /// записи `DefCallsite`.
    pub role: Role,
}

impl Location {
    /// Колсайт со статическими строками (`const`, годится для `static`).
    #[inline]
    #[must_use]
    pub const fn new(
        name: &'static str,
        file: &'static str,
        line: u32,
        function: &'static str,
    ) -> Self {
        Self {
            name: Cow::Borrowed(name),
            file: Cow::Borrowed(file),
            line,
            function: Cow::Borrowed(function),
            category: Cow::Borrowed(""),
            color: None,
            role: Role::Zone,
        }
    }

    /// С категорией.
    #[inline]
    #[must_use]
    pub fn with_category(mut self, category: &'static str) -> Self {
        self.category = Cow::Borrowed(category);
        self
    }

    /// С явным цветом `0xRRGGBB` (старший байт игнорируется).
    #[inline]
    #[must_use]
    pub fn with_color(mut self, rgb: u32) -> Self {
        self.color = Some(rgb & 0x00FF_FFFF);
        self
    }

    /// С ролью (макросы кадров, графиков и сообщений ставят свою).
    #[inline]
    #[must_use]
    pub const fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }
}

/// Одноразовая ячейка с [`LocationId`] колсайта.
///
/// Лежит в `static` у места раскрытия макроса. Первый включённый проход
/// интернирует [`Location`]; дальше — одна `Acquire`-загрузка.
#[derive(Debug)]
pub struct LocationSlot {
    id: AtomicU32,
}

impl LocationSlot {
    /// Пустая ячейка. `const`, чтобы жить в `static`.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            id: AtomicU32::new(0),
        }
    }

    /// Id, если колсайт уже интернирован.
    #[inline]
    #[must_use]
    pub fn get(&self) -> Option<LocationId> {
        match self.id.load(Ordering::Acquire) {
            0 => None,
            raw => Some(LocationId(raw)),
        }
    }

    /// `true` после первой регистрации.
    #[inline]
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.id.load(Ordering::Acquire) != 0
    }

    /// Id колсайта; при первом вызове регистрирует `make()`.
    ///
    /// `make` вызывается не более одного раза на ячейку (под блокировкой
    /// реестра), поэтому гонка двух потоков не плодит дубликаты.
    #[inline]
    pub fn get_or_intern(&self, make: impl FnOnce() -> Location) -> LocationId {
        match self.get() {
            Some(id) => id,
            None => self.intern_cold(make),
        }
    }

    #[cold]
    #[inline(never)]
    fn intern_cold(&self, make: impl FnOnce() -> Location) -> LocationId {
        // Таблица колсайтов — память профайлера, не программы: без этого
        // первое выполнение каждого колсайта оставляло бы в учёте памяти
        // «живое» выделение (таблица не освобождается) в зоне программы.
        let _quiet = crate::mem::quiet();
        let mut reg = registry();
        // Повторная проверка под блокировкой: соперник мог успеть.
        if let Some(id) = self.get() {
            return id;
        }
        let id = reg.push(make());
        self.id.store(id.0, Ordering::Release);
        id
    }
}

impl Default for LocationSlot {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Зарегистрировать колсайт без ячейки (адаптеры, загрузка файла).
///
/// Каждый вызов даёт новый id — дедупликация на стороне вызывающего.
#[must_use]
pub fn intern(location: Location) -> LocationId {
    let _quiet = crate::mem::quiet();
    registry().push(location)
}

/// Колсайт по id из глобальной таблицы (клон строк `Cow::Borrowed` дешёв).
#[must_use]
pub fn location(id: LocationId) -> Option<Location> {
    let index = id.index()?;
    registry().list.get(index).cloned()
}

/// Число интернированных колсайтов.
#[inline]
#[must_use]
pub fn location_count() -> usize {
    REGISTRY_LEN.load(Ordering::Acquire) as usize
}

/// Снимок таблицы колсайтов. Пересобирается только при росте таблицы,
/// иначе возвращается тот же `Arc` — без аллокации на каждый `sync`.
#[must_use]
pub fn locations() -> Arc<[Location]> {
    locations_with_origins().0
}

/// Пара одной версии реестра; provenance только локальный, в wire не передаётся.
pub(crate) fn locations_with_origins() -> (Arc<[Location]>, Arc<[u32]>) {
    let mut reg = registry();
    if reg
        .cached
        .as_ref()
        .is_none_or(|v| v.len() != reg.list.len())
    {
        reg.cached = Some(Arc::from(reg.list.as_slice()));
        reg.cached_origins = Some(Arc::from(reg.origins.as_slice()));
    }
    (
        Arc::clone(reg.cached.as_ref().expect("cached locations")),
        Arc::clone(reg.cached_origins.as_ref().expect("cached origins")),
    )
}

/// Задать оформление графика колсайта `id` (`DefPlot`). Повторный вызов с
/// другим оформлением добавляет новую запись (действует последняя).
pub fn define_plot(id: LocationId, def: PlotDef) {
    if id.is_none() {
        return;
    }
    let mut plots = PLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let last = plots.list.iter().rev().find(|(i, _)| *i == id);
    if last.is_some_and(|(_, d)| *d == def) {
        return;
    }
    plots.list.push((id, def));
    plots.cached = None;
}

/// Оформления графиков по порядку определения (для id действует
/// последнее). Пересобирается только при изменении таблицы.
#[must_use]
pub fn plot_defs() -> Arc<[(LocationId, PlotDef)]> {
    let mut plots = PLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = &plots.cached {
        return Arc::clone(cached);
    }
    let fresh: Arc<[(LocationId, PlotDef)]> = Arc::from(plots.list.as_slice());
    plots.cached = Some(Arc::clone(&fresh));
    fresh
}

struct Plots {
    list: Vec<(LocationId, PlotDef)>,
    cached: Option<Arc<[(LocationId, PlotDef)]>>,
}

static PLOTS: Mutex<Plots> = Mutex::new(Plots {
    list: Vec::new(),
    cached: None,
});

struct Registry {
    list: Vec<Location>,
    origins: Vec<u32>,
    cached_origins: Option<Arc<[u32]>>,
    cached: Option<Arc<[Location]>>,
}

impl Registry {
    fn push(&mut self, location: Location) -> LocationId {
        // u32::MAX колсайтов не бывает; при переполнении отдаём последний id,
        // чтобы не паниковать на горячем пути.
        let Ok(raw) = u32::try_from(self.list.len() + 1) else {
            return LocationId(u32::MAX);
        };
        // Правила по имени (SPEC §4.6) — до публикации id: первая же запись
        // колсайта видит его состояние. Порядок блокировок: реестр → правила.
        crate::control::on_intern(LocationId(raw), &location);
        self.list.push(location);
        self.origins.push(crate::current_thread_id());
        REGISTRY_LEN.store(raw, Ordering::Release);
        LocationId(raw)
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    list: Vec::new(),
    origins: Vec::new(),
    cached_origins: None,
    cached: None,
});
static REGISTRY_LEN: AtomicU32 = AtomicU32::new(0);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Отрезать служебные хвосты [`crate::function_name`]: `::__prof_core_fn` и
/// `::{{closure}}` (колсайт внутри замыкания называется по функции).
#[must_use]
pub fn trim_function_name(name: &'static str) -> &'static str {
    let mut name = name.strip_suffix("::__prof_core_fn").unwrap_or(name);
    while let Some(stripped) = name.strip_suffix("::{{closure}}") {
        name = stripped;
    }
    name
}

/// Короткое имя функции: последний сегмент пути (`crate::m::f` → `f`),
/// но с именем типа для методов (`crate::m::Type::f` → `Type::f`).
#[must_use]
pub fn short_function_name(path: &str) -> &str {
    let mut parts = path.rsplitn(3, "::");
    let last = parts.next().unwrap_or(path);
    match parts.next() {
        Some(prev)
            if prev.starts_with(|c: char| c.is_ascii_uppercase()) || prev.starts_with('<') =>
        {
            let len = prev.len() + 2 + last.len();
            &path[path.len() - len..]
        }
        _ => last,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_helper_and_closure_suffixes() {
        assert_eq!(
            trim_function_name("a::b::{{closure}}::{{closure}}::__prof_core_fn"),
            "a::b"
        );
        assert_eq!(trim_function_name("a::b"), "a::b");
    }

    #[test]
    fn short_names_keep_type_of_method() {
        assert_eq!(short_function_name("krate::m::Type::run"), "Type::run");
        assert_eq!(short_function_name("krate::m::run"), "run");
        assert_eq!(short_function_name("run"), "run");
    }

    #[test]
    fn slot_interns_once() {
        let slot = LocationSlot::new();
        let mut calls = 0;
        let a = slot.get_or_intern(|| {
            calls += 1;
            Location::new("x", file!(), line!(), "t")
        });
        let b = slot.get_or_intern(|| {
            calls += 1;
            Location::new("y", file!(), line!(), "t")
        });
        assert_eq!(a, b);
        assert_eq!(calls, 1);
        assert_eq!(location(a).map(|l| l.name), Some(Cow::Borrowed("x")));
        assert!(locations().len() >= a.raw() as usize);
    }
}
