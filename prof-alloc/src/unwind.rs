//! Быстрая раскрутка стека x86-64 Windows по таблицам раскрутки образов с
//! кэшем «адрес возврата → рецепт кадра» на поток.
//!
//! `RtlCaptureStackBackTrace` на каждый кадр ищет функцию в таблице образа
//! (под общей блокировкой таблицы образов) и интерпретирует коды
//! раскрутки — ≈ 80–100 нс на кадр, глубина 12 — больше микросекунды.
//! Здесь та же семантика (коды раскрутки `UNWIND_INFO`, цепочки
//! `UNW_FLAG_CHAININFO`, кадры с регистром кадра `RBP`), но результат
//! разбора кэшируется на поток: рецепт кадра — где лежит адрес возврата
//! (от `RSP` кадра или от `RBP`) и где сохранён `RBP` вызывающего. В
//! установившемся режиме кадр — поиск в кэше и одно чтение стека.
//!
//! Корректность для адресов **возврата**: вызывающий кадр стоит на
//! инструкции после `call` — пролог выполнен целиком, эпилог не начат,
//! поэтому все коды раскрутки применимы (как у `RtlVirtualUnwind`, чья
//! эмуляция эпилога в этой точке даёт то же). Каждое чтение стека
//! проверяется по границам стека потока из TEB (`StackLimit ≤ адрес <
//! StackBase`, выравнивание 8). Всё, что вне быстрого пути (регистр
//! кадра не `RBP`, машинный кадр, смещения вне кэшируемого диапазона),
//! разбирается без кэша; не разбирается — раскрутка останавливается,
//! вызывающий откатывается на `RtlCaptureStackBackTrace`. Тест
//! `tests/unwind.rs` сверяет результат с ним кадр в кадр, а
//! `tests/unwind_images.rs` — рецепт каждой функции системных DLL
//! (`ntdll`, `kernelbase`, `kernel32`, версии `UNWIND_INFO` 1 и 2) с
//! `RtlVirtualUnwind` на подставном стеке.
//!
//! Версия 2 `UNWIND_INFO` (MSVC, `/d2epilogunwind`): в начале массива
//! кодов — описатели эпилогов `UWOP_EPILOG` (код 6), **по одному слоту**
//! (16 бит: смещение эпилога и флаги; для раскрутки из точки после `call`
//! не нужны — пропускаются). В версии 1 код 6 — `UWOP_SAVE_XMM` (2
//! слота). Рецепты всех функций версии 2 системных DLL сверены с
//! `RtlVirtualUnwind` (`tests/unwind_images.rs`, Windows 11 26200: 103
//! функции `ntdll`, расхождений нет). Оговорка: у всех них описателей
//! ровно два, а при чётном числе чтение по 1 и по 2 слота совпадает —
//! тест считает функции с нечётным числом (`version2_odd_epilogs`), и на
//! них сверка различит толкования, как только они появятся.
//!
//! Кэш рецептов сбрасывается при загрузке и выгрузке модулей (поколение
//! из `LdrRegisterDllNotification`, `crate::sys::module_generation`):
//! рецепт кода выгруженного модуля не переживает загрузку другого по тому
//! же адресу. Адреса вне загруженных образов (JIT, динамические таблицы
//! функций) не разбираются — раскрутка на них останавливается (см.
//! `crate::sys`, блокировки в пути аллокатора): перезаписанный JIT-код
//! не оставляет устаревших рецептов.

use core::arch::asm;
use core::cell::Cell;

use crate::sys;

/// Номер `RBP` в кодах раскрутки.
const RBP: u8 = 5;

/// Опора адреса в рецепте.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Base {
    /// `RSP` кадра (в точке вызова).
    Rsp,
    /// Значение `RBP` в кадре.
    Fp,
}

/// Рецепт кадра: адрес возврата — `[опора + смещение]`, `RSP`
/// вызывающего — сразу за ним; `RBP` вызывающего — из слота или тот же.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Recipe {
    ra: (Base, i64),
    rbp: Option<(Base, i64)>,
}

impl Recipe {
    /// Упаковать для кэша (`None` — смещения вне диапазона).
    fn pack(self) -> Option<u64> {
        let ra = i32::try_from(self.ra.1).ok()?;
        let (rbp_kind, rbp_off) = match self.rbp {
            None => (0u64, 0i64),
            Some((Base::Rsp, off)) => (1, off),
            Some((Base::Fp, off)) => (2, off),
        };
        // 24 бита со знаком.
        if !(-(1 << 23)..(1 << 23)).contains(&rbp_off) {
            return None;
        }
        let ra_kind = u64::from(self.ra.0 == Base::Fp);
        Some(
            (1 << 63)
                | (rbp_kind << 57)
                | (ra_kind << 56)
                | (((rbp_off as u64) & 0xFF_FFFF) << 32)
                | u64::from(ra as u32),
        )
    }

    fn unpack(v: u64) -> Self {
        let ra_off = i64::from(v as u32 as i32);
        let ra_kind = if (v >> 56) & 1 == 1 {
            Base::Fp
        } else {
            Base::Rsp
        };
        let raw = ((v >> 32) & 0xFF_FFFF) as u32;
        // Знаковое расширение 24 бит.
        let rbp_off = i64::from(((raw << 8) as i32) >> 8);
        let rbp = match (v >> 57) & 3 {
            1 => Some((Base::Rsp, rbp_off)),
            2 => Some((Base::Fp, rbp_off)),
            _ => None,
        };
        Self {
            ra: (ra_kind, ra_off),
            rbp,
        }
    }
}

/// Наборов кэша рецептов на поток; в наборе — два пути (ключ + рецепт):
/// два горячих кадра с одним набором не вытесняют друг друга на каждом
/// захвате (промах — поиск в таблицах образов, ≈ 70 нс).
const SETS: usize = 256;

/// Слов на набор: `[ключ0, рецепт0, ключ1, рецепт1]`.
const SET_WORDS: usize = 4;

thread_local! {
    /// Кэш «адрес → рецепт» потока (только `Cell`, без деструктора:
    /// доступен и в деструкторах TLS), 8 КиБ.
    static RECIPES: Cache = const { [const { Cell::new(0) }; SETS * SET_WORDS] };
    /// Поколение модулей, при котором кэш потока заполнен.
    static RECIPES_GEN: Cell<u64> = const { Cell::new(0) };
}

/// Первое слово набора адреса `pc`.
#[inline]
fn set_of(pc: u64) -> usize {
    (((pc.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize) & (SETS - 1)) * SET_WORDS
}

/// Байт образа по адресу `addr`.
///
/// Адреса — из `RtlLookupFunctionEntry` (запись функции и её
/// `UNWIND_INFO` внутри загруженного образа, содержащего код на стеке
/// текущего потока — такой образ не выгружается, пока его код на стеке).
#[inline]
fn image_u8(addr: u64) -> u8 {
    // SAFETY: см. описание функции — адрес внутри отображённого образа.
    unsafe { (addr as *const u8).read_unaligned() }
}

#[inline]
fn image_u16(addr: u64) -> u16 {
    // SAFETY: как у `image_u8`.
    unsafe { (addr as *const u16).read_unaligned() }
}

#[inline]
fn image_u32(addr: u64) -> u32 {
    // SAFETY: как у `image_u8`.
    unsafe { (addr as *const u32).read_unaligned() }
}

/// Разобрать рецепт кадра функции, содержащей `pc` (по кодам раскрутки).
/// `None` — функции в таблицах нет (лист/не образ) или коды вне быстрого
/// пути (регистр кадра не `RBP`, машинный кадр).
fn parse(pc: u64) -> Option<Recipe> {
    // Вне образов (JIT) — не спрашивать динамические таблицы (см. модуль).
    if !sys::in_image(pc) {
        return None;
    }
    let (image, entry) = sys::lookup_function(pc)?;
    parse_entry(image, entry)
}

/// Рецепт функции по её записи `RUNTIME_FUNCTION` `entry` образа `image`.
fn parse_entry(image: u64, entry: u64) -> Option<Recipe> {
    // `RUNTIME_FUNCTION` x64: `BeginAddress, EndAddress, UnwindData`.
    let mut unwind_rva = image_u32(entry + 8);
    // Текущая опора RSP и смещение от неё; опора фрейма (establisher).
    let mut rsp = (Base::Rsp, 0i64);
    let mut rbp: Option<(Base, i64)> = None;
    let mut establisher = (Base::Rsp, 0i64);
    // Цепочки: не больше 32 звеньев (защита от испорченной таблицы).
    for _ in 0..32 {
        // Младший бит RVA цепочки у старых компиляторов — флаг
        // «индирект»; выравнивание UNWIND_INFO — 4.
        let info = image + u64::from(unwind_rva & !3);
        let ver_flags = image_u8(info);
        let version = ver_flags & 7;
        if !matches!(version, 1 | 2) {
            return None;
        }
        let flags = ver_flags >> 3;
        let count = usize::from(image_u8(info + 2));
        let frame = image_u8(info + 3);
        let (frame_reg, frame_off) = (frame & 0xF, i64::from(frame >> 4) * 16);
        if frame_reg != 0 {
            // Опора фрейма — текущий регистр кадра. Он должен быть `RBP`, и
            // `RBP` ещё не восстановлен предыдущим звеном цепочки (иначе
            // опора — не значение `RBP` кадра: вне быстрого пути).
            if frame_reg != RBP || rbp.is_some() {
                return None;
            }
            establisher = (Base::Fp, -frame_off);
        }
        let codes = info + 4;
        let at = |i: usize| image_u16(codes + 2 * i as u64);
        let mut i = 0usize;
        while i < count {
            let code = at(i);
            let op = ((code >> 8) & 0xF) as u8;
            let op_info = (code >> 12) as u8;
            match op {
                // UWOP_PUSH_NONVOL
                0 => {
                    if op_info == RBP {
                        rbp = Some(rsp);
                    }
                    rsp.1 += 8;
                    i += 1;
                }
                // UWOP_ALLOC_LARGE
                1 => {
                    if op_info == 0 {
                        rsp.1 += i64::from(at(i + 1)) * 8;
                        i += 2;
                    } else {
                        rsp.1 += i64::from(u32::from(at(i + 1)) | (u32::from(at(i + 2)) << 16));
                        i += 3;
                    }
                }
                // UWOP_ALLOC_SMALL
                2 => {
                    rsp.1 += i64::from(op_info) * 8 + 8;
                    i += 1;
                }
                // UWOP_SET_FPREG: RSP = регистр кадра − смещение.
                3 => {
                    if frame_reg != RBP || rbp.is_some() {
                        return None;
                    }
                    rsp = (Base::Fp, -frame_off);
                    i += 1;
                }
                // UWOP_SAVE_NONVOL / _FAR: [establisher + смещение].
                4 | 5 => {
                    let off = if op == 4 {
                        i64::from(at(i + 1)) * 8
                    } else {
                        i64::from(u32::from(at(i + 1)) | (u32::from(at(i + 2)) << 16))
                    };
                    if op_info == RBP {
                        rbp = Some((establisher.0, establisher.1 + off));
                    }
                    i += if op == 4 { 2 } else { 3 };
                }
                // Версия 2: UWOP_EPILOG — один слот (описатель эпилога, см.
                // модуль). Версия 1: UWOP_SAVE_XMM — два.
                6 => i += if version == 2 { 1 } else { 2 },
                // UWOP_SAVE_XMM128: 2 слота; SAVE_XMM128_FAR и v1
                // SAVE_XMM_FAR: 3. XMM на адрес возврата и RBP не влияют.
                8 => i += 2,
                7 | 9 => i += 3,
                // UWOP_PUSH_MACHFRAME и неизвестные — вне быстрого пути.
                _ => return None,
            }
        }
        // UNW_FLAG_CHAININFO: за кодами (выровнено на 2 слота) —
        // RUNTIME_FUNCTION родителя.
        if flags & 4 == 0 {
            break;
        }
        let chained = codes + 2 * ((count as u64 + 1) & !1);
        unwind_rva = image_u32(chained + 8);
    }
    Some(Recipe { ra: rsp, rbp })
}

/// Кэш рецептов потока.
type Cache = [Cell<u64>; SETS * SET_WORDS];

/// Значение кэша «кадр не раскручивается» (упакованный рецепт всегда с
/// битом 63).
const NO_RECIPE: u64 = 0;

/// Рецепт кадра `pc` из кэша потока (разобрать и запомнить при
/// промахе).
#[inline(always)]
fn recipe(cache: &Cache, pc: u64) -> Option<Recipe> {
    let s = set_of(pc);
    let way = if cache[s].get() == pc {
        s
    } else if cache[s + 2].get() == pc {
        s + 2
    } else {
        return recipe_miss(cache, pc);
    };
    let v = cache[way + 1].get();
    (v != NO_RECIPE).then(|| Recipe::unpack(v))
}

/// Промах кэша: разобрать коды раскрутки и запомнить — и отказ тоже:
/// верхний кадр потока без таблиц (или с машинным кадром) иначе стоил бы
/// поиска в таблицах образов на каждом захвате.
#[cold]
#[inline(never)]
fn recipe_miss(cache: &Cache, pc: u64) -> Option<Recipe> {
    let r = parse(pc);
    let v = match r {
        Some(r) => r.pack(),
        None => Some(NO_RECIPE),
    };
    if let Some(v) = v {
        // Новый — в путь 0, прежний путь 0 — в путь 1 (вытесняется
        // давнее).
        let s = set_of(pc);
        cache[s + 2].set(cache[s].get());
        cache[s + 3].set(cache[s + 1].get());
        cache[s].set(pc);
        cache[s + 1].set(v);
    }
    r
}

/// Границы стека текущего потока из TEB: `[StackLimit, StackBase)`.
#[inline]
fn stack_bounds() -> (u64, u64) {
    let (base, limit): (u64, u64);
    // SAFETY: в пользовательском режиме x64 Windows `GS` указывает на TEB
    // текущего потока; `NT_TIB.StackBase` — `gs:[0x08]`, `StackLimit` —
    // `gs:[0x10]`. Чтение без побочных эффектов.
    unsafe {
        asm!(
            "mov {base}, gs:[0x08]",
            "mov {limit}, gs:[0x10]",
            base = out(reg) base,
            limit = out(reg) limit,
            options(nostack, readonly, preserves_flags),
        );
    }
    (limit, base)
}

/// Слово стека по адресу `addr` (проверено по границам и выравниванию).
#[inline]
fn stack_word(addr: u64, (lo, hi): (u64, u64)) -> Option<u64> {
    if addr < lo || addr.checked_add(8)? > hi || addr & 7 != 0 {
        return None;
    }
    // SAFETY: адрес — внутри зафиксированной части стека текущего потока
    // (`StackLimit ≤ addr`, `addr + 8 ≤ StackBase`), выровнен; стек своего
    // потока отображён и читаем. Чтение `volatile`: память чужих кадров
    // компилятору не известна.
    Some(unsafe { (addr as *const u64).read_volatile() })
}

/// Адреса возврата текущего потока, пропустив `skip` кадров: первый —
/// адрес возврата в функцию, вызвавшую `capture`. Возвращает
/// `Some(записано)`; `None` — первый же кадр не раскрутился (вызывающий
/// откатывается на `RtlCaptureStackBackTrace`).
#[inline(never)]
pub(crate) fn capture(skip: u32, out: &mut [u64]) -> Option<usize> {
    let (rip, rsp, rbp): (u64, u64, u64);
    // SAFETY: чтение регистров в теле этой функции (пролог выполнен): адрес
    // следующей инструкции, `RSP`, `RBP`. Ни памяти, ни стека asm не
    // трогает.
    unsafe {
        asm!(
            "lea {rip}, [rip]",
            "mov {rsp}, rsp",
            "mov {rbp}, rbp",
            rip = out(reg) rip,
            rsp = out(reg) rsp,
            rbp = out(reg) rbp,
            options(nomem, nostack, preserves_flags),
        );
    }
    let bounds = stack_bounds();
    // Модули загружались или выгружались — рецепты потока устарели.
    let generation = sys::module_generation();
    if RECIPES_GEN.try_with(Cell::get).ok() != Some(generation) {
        reset_cache(generation);
    }
    // Кэш — `Cell` без деструктора: доступ не отказывает и в деструкторах
    // TLS; один доступ на захват.
    RECIPES
        .try_with(|cache| walk(cache, (rip, rsp, rbp), bounds, skip, out))
        .ok()
        .flatten()
}

/// Сбросить кэш рецептов потока (новое поколение модулей).
#[cold]
#[inline(never)]
fn reset_cache(generation: u64) {
    let _ = RECIPES.try_with(|cache| {
        for c in cache {
            c.set(0);
        }
    });
    let _ = RECIPES_GEN.try_with(|g| g.set(generation));
}

/// Кэш рецептов потока заполнен при поколении модулей (тесты).
pub(crate) fn cache_generation() -> u64 {
    RECIPES_GEN.try_with(Cell::get).unwrap_or(0)
}

/// Итог сверки рецептов образа с `RtlVirtualUnwind` ([`check_image`]).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageCheck {
    /// Записей `RUNTIME_FUNCTION` в образе.
    pub functions: u32,
    /// Из них с `UNWIND_INFO` версии 2.
    pub version2: u32,
    /// Функций версии 2 с нечётным числом описателей `UWOP_EPILOG` (на
    /// них чтение описателя как 1 или 2 слотов даёт разные рецепты).
    pub version2_odd_epilogs: u32,
    /// Сверено (рецепт разобран, кадр в подставном стеке).
    pub compared: u32,
    /// Сверено функций версии 2.
    pub compared_v2: u32,
    /// Не разобрано быстрым путём (машинный кадр, регистр кадра не RBP).
    pub unsupported: u32,
    /// Расхождений с `RtlVirtualUnwind`.
    pub mismatched: u32,
    /// Первые расхождения: `(RVA функции, версия)`.
    pub first_mismatches: [(u32, u8); 8],
}

/// Сверить рецепт каждой функции образа `base` (таблица исключений из
/// заголовка) с `RtlVirtualUnwind`: точка — сразу после пролога,
/// подставной стек с узнаваемыми словами, `RSP` и `RBP` внутри него.
/// Совпасть должны адрес возврата, `RSP` и `RBP` вызывающего.
pub(crate) fn check_image(base: u64) -> ImageCheck {
    let mut r = ImageCheck::default();
    let Some((table, count)) = sys::exception_table(base) else {
        return r;
    };
    // Подставной стек: 4 МиБ, слово i = метка | i.
    const WORDS: usize = 1 << 19;
    let stack: Vec<u64> = (0..WORDS as u64)
        .map(|i| 0x5A5A_0000_0000_0000 | i)
        .collect();
    let lo = stack.as_ptr() as u64;
    let hi = lo + (WORDS as u64) * 8;
    for k in 0..count {
        let entry = table + u64::from(k) * 12;
        let begin = image_u32(entry);
        let end = image_u32(entry + 4);
        let unwind = image_u32(entry + 8);
        r.functions += 1;
        if unwind & 1 != 0 {
            continue;
        }
        let info = base + u64::from(unwind);
        let version = image_u8(info) & 7;
        if version == 2 {
            r.version2 += 1;
            // Описателей эпилогов в начале массива кодов: при нечётном
            // числе чтение по 1 и по 2 слота расходится — сверка различает.
            let count = u64::from(image_u8(info + 2));
            let lead = (0..count)
                .take_while(|&j| (image_u16(info + 4 + 2 * j) >> 8) & 0xF == 6)
                .count();
            if lead % 2 == 1 {
                r.version2_odd_epilogs += 1;
            }
        }
        let pc = base + u64::from(begin) + u64::from(image_u8(info + 1));
        // Точка после пролога — сам `ret` (фрагменты функций): это эпилог,
        // `RtlVirtualUnwind` считает кадр уже снятым. Адрес возврата на
        // `ret` не указывает никогда (функция с кадром снимает его до
        // `ret`), так что для раскрутки из точки после `call` сверять
        // нечего.
        if pc >= base + u64::from(end) || matches!(image_u8(pc), 0xC2 | 0xC3) {
            continue;
        }
        let Some(recipe) = parse_entry(base, entry) else {
            r.unsupported += 1;
            continue;
        };
        // Регистры внутри стека: RSP — середина, RBP — выше на 64 КиБ.
        let rsp = lo + (WORDS as u64 / 2) * 8;
        let rbp = rsp + 0x1_0000;
        let at = |(b, off): (Base, i64)| -> Option<u64> {
            let v = match b {
                Base::Rsp => rsp,
                Base::Fp => rbp,
            }
            .checked_add_signed(off)?;
            (v >= lo && v + 8 <= hi).then_some(v)
        };
        let Some(ra_slot) = at(recipe.ra) else {
            continue;
        };
        let rbp_slot = match recipe.rbp {
            Some(s) => match at(s) {
                Some(v) => Some(v),
                None => continue,
            },
            None => None,
        };
        let word = |a: u64| stack[((a - lo) / 8) as usize];
        let ours = (word(ra_slot), ra_slot + 8, rbp_slot.map_or(rbp, word));
        let Some(os) = sys::virtual_unwind(base, pc, entry, rsp, rbp, (lo, hi)) else {
            continue;
        };
        r.compared += 1;
        if version == 2 {
            r.compared_v2 += 1;
        }
        if ours != os {
            if let Some(slot) = r.first_mismatches.get_mut(r.mismatched as usize) {
                *slot = (begin, version);
            }
            r.mismatched += 1;
        }
    }
    r
}

/// Раскрутка от состояния `(pc, sp, fp)` (см. [`capture`]).
#[inline(always)]
fn walk(
    cache: &Cache,
    (pc, sp, fp): (u64, u64, u64),
    bounds: (u64, u64),
    skip: u32,
    out: &mut [u64],
) -> Option<usize> {
    let (mut pc, mut sp, mut fp) = (pc, sp, fp);
    let mut skip = skip;
    let mut n = 0usize;
    let mut first = true;
    while n < out.len() {
        let Some(r) = recipe(cache, pc) else {
            return if first { None } else { Some(n) };
        };
        let at = |(base, off): (Base, i64)| -> Option<u64> {
            let b = match base {
                Base::Rsp => sp,
                Base::Fp => fp,
            };
            b.checked_add_signed(off)
        };
        let Some(slot) = at(r.ra) else {
            return if first { None } else { Some(n) };
        };
        let Some(ra) = stack_word(slot, bounds) else {
            return if first { None } else { Some(n) };
        };
        let new_fp = match r.rbp {
            Some(s) => match at(s).and_then(|a| stack_word(a, bounds)) {
                Some(v) => v,
                None => return if first { None } else { Some(n) },
            },
            None => fp,
        };
        first = false;
        if ra == 0 {
            break;
        }
        (pc, sp, fp) = (ra, slot + 8, new_fp);
        if skip > 0 {
            skip -= 1;
            continue;
        }
        out[n] = ra;
        n += 1;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipes_pack_and_unpack() {
        for r in [
            Recipe {
                ra: (Base::Rsp, 40),
                rbp: None,
            },
            Recipe {
                ra: (Base::Fp, -16),
                rbp: Some((Base::Rsp, 32)),
            },
            Recipe {
                ra: (Base::Rsp, 0x1_0000),
                rbp: Some((Base::Fp, -(1 << 20))),
            },
        ] {
            assert_eq!(Recipe::unpack(r.pack().unwrap()), r);
        }
        assert!(
            Recipe {
                ra: (Base::Rsp, 8),
                rbp: Some((Base::Rsp, 1 << 30))
            }
            .pack()
            .is_none()
        );
    }
}
