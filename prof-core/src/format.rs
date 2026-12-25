//! Wire-формат потока (SPEC §3, нормативно) — один для панели в процессе,
//! файла и транспорта через разделяемую память.
//!
//! ```text
//! поток   = заголовок, кадры*
//! заголовок = STREAM_MAGIC, major u16 LE, minor u16 LE, header_len u32 LE,
//!             TLV-поля (tag varint, len varint, value[len])
//! кадр    = type u8, len u32 LE, тело[len]
//!           type 1 BLOCK — тело = блок
//!           type 2 LZ4   — raw_len u32 LE + lz4-блок; распаковка даёт
//!                          последовательность кадров BLOCK (≤ 1 МиБ)
//!           type 3 INDEX — индекс файла (§3.5); читатель потока пропускает
//!           прочие type пропускаются по len
//! блок    = stream_id varint, seq varint, base_tick u64 LE,
//!           dropped_before varint, затем записи до конца блока
//! запись  = kind u8, len varint, payload[len]
//! ```
//!
//! Неизвестный `kind` пропускается по `len`; лишние байты в конце payload
//! игнорируются — так добавляются поля без смены major. Числа — LEB128,
//! знаковые — zigzag. Время — сырые тики часов; в блоке каждая запись со
//! временем несёт zigzag-дельту от предыдущей записи со временем (первая —
//! от `base_tick`), поэтому блок декодируется без соседей. Блок ≤ 60 КиБ —
//! одно сообщение xshm (транспорт передаёт блоки без кадров).
//!
//! `stream_id` 0 — системный поток (определения, калибровка часов),
//! остальные — потоки ОС (процессный id потока).

use std::borrow::Cow;
use std::fmt::{self, Write as _};

use crate::location::{Location, LocationId};

/// Первые 8 байт потока/файла.
pub const STREAM_MAGIC: [u8; 8] = *b"PROFSTRM";
/// Несовместимая версия формата.
pub const FORMAT_MAJOR: u16 = 1;
/// Совместимая версия (новые поля/виды). 1 — записи блокировок
/// `0x18–0x1B` и правило «неизвестный вид ядра начинается с `dt`»
/// (SPEC §3.1): читатель minor 0 пропускает записи блокировок, не сдвигая
/// время, — последующие времена блока у него смещены.
///
/// Флаг `LockRelease` «конец потерян» добавлен без смены minor: это
/// необязательное поле в конце payload (правило §3.1), читатель 1.1 без
/// его поддержки видит обычное «отпущена» в тот же момент — как и до
/// появления флага; новых видов и сдвигов времени нет.
///
/// 2 — учёт памяти (`prof-alloc`, фаза 6): записи `0x80–0x83`
/// (`MemAlloc`, `MemFree`, `MemRealloc`, `MemSampleMark`), определения
/// `DefModule` (`0x48`) и `DefCallstack` (`0x49`), роль колсайта
/// [`Role::Pool`], и нормативно — записи расширений со временем **не
/// двигают** цепочку `dt` (SPEC §3.1). Читатель 1.0/1.1 пропускает новые
/// виды без потери времён остальных записей (они для него — неизвестные
/// расширения, которые он и раньше не читал как записи со временем);
/// колсайт-пул видит обычным колсайтом зоны.
///
/// Обратно: до minor 2 виды `0x80–0x83` не были учётом памяти —
/// `Profiler::ext_record(kind, timed = true, …)` писал их как
/// пользовательские расширения (со своим `dt`, **двигавшим** цепочку у
/// писателя 1.x). Поэтому читатель этой версии в потоке minor < 2 читает
/// `0x80–0x83` как [`Record::Unknown`] ([`BlockReader::with_minor`]) — как
/// читатель 1.1: пропуск по `len`, цепочку не трогает.
///
/// Стеки зон, сообщений и ожиданий блокировок (фаза 5b) — без смены
/// minor: только необязательные поля по правилу §3.1, которые читатель
/// 1.2 уже пропускает верно. `ZoneBeginEx` с флагом `callstack` (бит 3,
/// поле `callstack_id` — последним) читатель 1.2 читает как зону без
/// стека (флаги он разбирает по битам, лишние байты — пропускает);
/// поле `callstack_id` сообщения известно с 1.0; `[callstack_id]` в конце
/// `LockWait` — лишние байты для читателя 1.2. Новых видов, сдвигов
/// времени и смены смысла прежних полей нет; `DefCallstack` /
/// `DefModule` — те же, что у памяти (minor 2).
///
/// Идентичность сборки модуля (аудит фазы 5b) — тоже без смены minor:
/// необязательный хвост `DefModule` после `path` ([`module_tag`],
/// [`ModuleIdentity`]), читатель 1.2 без его поддержки пропускает его как
/// лишние байты; модуль без идентичности пишется байт в байт как раньше.
/// Итоги сохранённого префикса (`0x6A`) — добавочный нетаймированный вид:
/// minor остаётся 2, старый читатель пропускает payload по длине. Он не
/// умеет показать эти новые сохранённые итоги; предупреждение о полноте
/// при перечитывании гарантируется только читателем с их поддержкой.
/// Места потерь (`0x6C`) — такой же добавочный вид.
pub const FORMAT_MINOR: u16 = 2;
/// Потолок тела блока.
pub const MAX_BLOCK_BYTES: usize = 60 * 1024;
/// Максимум байт текста аргумента зоны (обрезается по границе символа).
pub const MAX_ARG_BYTES: usize = 1024;
/// Максимум байт текста сообщения и аннотации.
pub const MAX_MESSAGE_BYTES: usize = 1984;
/// Целевой размер несжатого содержимого сегмента LZ4 в файле.
pub const SEGMENT_BYTES: usize = 256 * 1024;
/// Предел несжатого сегмента, который примет читатель (защита от мусора).
pub const MAX_SEGMENT_RAW: usize = 1 << 20;
/// Байт заголовка кадра (`type u8 + len u32`).
pub const FRAME_HEADER_BYTES: usize = 5;

/// Типы кадров потока.
pub mod frame_type {
    /// Несжатый блок.
    pub const BLOCK: u8 = 1;
    /// Сегмент LZ4 с кадрами `BLOCK` внутри.
    pub const LZ4: u8 = 2;
    /// Индекс файла.
    pub const INDEX: u8 = 3;
}

/// Виды записей (SPEC §3.4). Диапазоны: `0x01–0x3F` ядро, `0x40–0x5F`
/// определения, `0x60–0x7F` служебные, `0x80–0x9F` `prof-alloc`,
/// `0xA0–0xBF` `prof-sys`, `0xC0–0xDF` GPU, `0xE0–0xFE` расширения.
///
/// Все виды ядра, кроме приписок к открытой зоне (`0x04–0x06`),
/// начинаются с `dt`; неизвестный читателю вид ядра он пропускает,
/// прочитав `dt` ([`kind::is_timed_core`]), — цепочка времени не рвётся.
pub mod kind {
    /// `dt, callsite`.
    pub const ZONE_BEGIN: u8 = 0x01;
    /// `dt, [flags varint]` — бит 0: зона не завершена (конец синтезирован).
    pub const ZONE_END: u8 = 0x02;
    /// `dt, callsite, flags varint, [text], [value], [color u32], [callstack]`.
    pub const ZONE_BEGIN_EX: u8 = 0x03;
    /// `text` — дописать к тексту открытой зоны.
    pub const ZONE_TEXT: u8 = 0x04;
    /// `value` (тип u8 + значение) — к открытой зоне.
    pub const ZONE_VALUE: u8 = 0x05;
    /// `color u32 LE` — к открытой зоне.
    pub const ZONE_COLOR: u8 = 0x06;
    /// `dt, frame_set`.
    pub const FRAME_MARK: u8 = 0x08;
    /// `dt, frame_set` — начало разрывного кадра.
    pub const FRAME_START: u8 = 0x09;
    /// `dt, frame_set` — конец разрывного кадра.
    pub const FRAME_END: u8 = 0x0A;
    /// Картинка кадра (резерв).
    pub const FRAME_IMAGE: u8 = 0x0B;
    /// `dt, plot_id, f64 LE, [flags varint]` — бит 0: прирост счётчика.
    pub const PLOT: u8 = 0x10;
    /// `dt, level u8, color u32 LE, text, [callstack_id], [callsite]`.
    pub const MESSAGE: u8 = 0x11;
    /// `dt, lock callsite, instance varint, [callstack_id varint]` — поток
    /// ждёт блокировку (`prof_core::sync`; пишется только при
    /// конкуренции); `callstack_id` — стек места ожидания (0 или нет поля
    /// — без стека).
    pub const LOCK_WAIT: u8 = 0x18;
    /// `dt, lock callsite, instance varint, [flags varint]` — захвачена
    /// (бит 0 — разделяемо, `RwLock::read`; нет поля — исключительно).
    pub const LOCK_OBTAIN: u8 = 0x19;
    /// `dt, lock callsite, instance varint, [flags varint]` — отпущена
    /// (бит 0 — «конец потерян»: удержание закрыто последним известным
    /// моментом потока, `LockHold::lost_end`; пишет только сохранение
    /// истории, производитель — никогда; нет поля — настоящий конец).
    pub const LOCK_RELEASE: u8 = 0x1A;
    /// `dt, lock callsite, instance varint, site callsite` — место
    /// захвата (при конкуренции). `site` = 0 — ожидание отменено: захват
    /// не состоялся (паника `lock` внутри `std`), «захвачена» не будет.
    pub const LOCK_MARK: u8 = 0x1B;
    /// Async-задачи (резерв).
    pub const FIBER_ENTER: u8 = 0x20;
    /// Резерв.
    pub const FIBER_LEAVE: u8 = 0x21;
    /// `dt, duration varint (тики), color u32 LE, text`.
    pub const ANNOTATION: u8 = 0x28;
    /// `id, name, function, file, line, color u32 LE, role u8, [category]`.
    pub const DEF_CALLSITE: u8 = 0x40;
    /// `id, bytes` (резерв).
    pub const DEF_STRING: u8 = 0x41;
    /// `stream_id, os_tid, name, group, sort_hint (zigzag), is_fiber u8`.
    pub const DEF_THREAD: u8 = 0x42;
    /// `stream_id, name`.
    pub const THREAD_RENAME: u8 = 0x43;
    /// Набор кадров (резерв).
    pub const DEF_FRAME_SET: u8 = 0x44;
    /// `id, format u8, style u8, color u32 LE, value_type u8`.
    pub const DEF_PLOT: u8 = 0x45;
    /// `id, base u64 LE, size varint, path, [хвост]` — модуль образа
    /// процесса (исполняемый файл, DLL): стеки ([`DEF_CALLSTACK`])
    /// показываются как «модуль + смещение», символизация — на стороне
    /// вьюера (фаза 5b). Хвост — идентичность сборки
    /// ([`super::ModuleIdentity`], поля [`super::module_tag`]).
    pub const DEF_MODULE: u8 = 0x48;
    /// `id, count varint, count × адрес varint` — стек вызовов (адреса
    /// возврата, от места события наружу; абсолютные — модуль по
    /// [`DEF_MODULE`]).
    pub const DEF_CALLSTACK: u8 = 0x49;
    /// `text`.
    pub const APP_INFO: u8 = 0x4C;
    /// `tick u64 LE, os_ns u64 LE`.
    pub const CLOCK_CALIB: u8 = 0x60;
    /// `stream_id, from_tick u64 LE, to_tick u64 LE, events, bytes, reason, [open_depth]`.
    pub const GAP: u8 = 0x61;
    /// `stream_id, total_dropped`.
    pub const DROP_REPORT: u8 = 0x62;
    /// `stream_id`.
    pub const THREAD_EXIT: u8 = 0x63;
    /// Резерв (`ParamValue`).
    pub const PARAM_VALUE: u8 = 0x64;
    /// Резерв.
    pub const HEARTBEAT: u8 = 0x65;
    /// Резерв.
    pub const END_OF_STREAM: u8 = 0x66;
    /// Итоги целостности сохранённого префикса: шесть varint без `dt`.
    /// Запись идёт после событий; старый читатель пропускает её по `len`.
    pub const CAPTURE_INTEGRITY: u8 = 0x6A;
    /// `stream_id, (from u64 LE, to u64 LE)*` — промежутки (тики), за
    /// которые события блокировок потока потеряны; `stream_id` 0 — чьи,
    /// неизвестно. Пишет только сохранение истории, до событий; старый
    /// читатель пропускает её по `len`.
    /// (`0x6B` — свободный: им тесты изображают незнакомый вид.)
    pub const LOCK_LOSSES: u8 = 0x6C;
    /// `flags varint` — первая запись сохранённой истории: события идут
    /// поток за потоком, и файл без футера оборван. Бит 0 — оборван был и
    /// файл, из которого история загружена. Старый читатель пропускает
    /// запись по `len`.
    pub const SAVED_HISTORY: u8 = 0x6D;
    /// `dt, ptr, size, align, pool, callstack, [weight], [space], [zone],
    /// [thread]` — выделение памяти (`prof-alloc`, [`crate::mem`]).
    /// `zone` / `thread` пишет только сохранение истории (живые до её
    /// начала — снимком в системном потоке, без события).
    pub const MEM_ALLOC: u8 = 0x80;
    /// `dt, ptr, [space], [zone]` — освобождение.
    pub const MEM_FREE: u8 = 0x81;
    /// `dt, old_ptr, new_ptr, new_size, align, pool, callstack, free_lead,
    /// [weight], [space], [zone]` — перевыделение: освобождение старого
    /// блока за `free_lead` тиков до `dt` и выделение нового в `dt`.
    pub const MEM_REALLOC: u8 = 0x82;
    /// `dt, sample_bytes` — учёт памяти (пере)запущен (системный поток):
    /// выделения, живые до отметки, дальше не отслеживаются надёжно;
    /// `sample_bytes` — средний шаг семплинга по байтам (0 — каждое
    /// выделение).
    pub const MEM_SAMPLE_MARK: u8 = 0x83;
    /// `dt, events` — приём не успевал: из блока убраны `events` записей
    /// учёта памяти (`MemAlloc`/`MemFree`/`MemRealloc`), остальное цело.
    /// Время — конец убранного (последняя запись блока). Касается только
    /// учёта памяти: блокировок и зон не трогает. Пишет прореживание
    /// бэклога ([`super::strip_memory_records`]), не производитель;
    /// читатель, не знающий вида, пропускает запись по `len`.
    pub const MEM_LOSS: u8 = 0x84;

    /// Вид ядра со временем: `0x01–0x3F`, кроме приписок к открытой зоне
    /// (`ZoneText`, `ZoneValue`, `ZoneColor`). Правило SPEC §3.1 (minor 1):
    /// любой такой вид — и будущий — начинается с `dt`.
    #[must_use]
    pub const fn is_timed_core(kind: u8) -> bool {
        matches!(kind, 0x01..=0x3F) && !matches!(kind, ZONE_TEXT | ZONE_VALUE | ZONE_COLOR)
    }

    /// Вид расширения (`0x80–0xFE`: `prof-alloc`, `prof-sys`, GPU,
    /// пользовательские). Запись расширения со временем тоже начинается с
    /// `dt`, но **цепочку времени блока не двигает** (SPEC §3.1): `dt` —
    /// от последней записи ядра, следующая запись ядра считает свою дельту
    /// от неё же. Читатель, не знающий вида, пропускает запись целиком —
    /// времена остальных записей блока у него верны.
    #[must_use]
    pub const fn is_extension(kind: u8) -> bool {
        matches!(kind, 0x80..=0xFE)
    }

    /// Известный этой версии вид учёта памяти (`0x80–0x84`): со временем,
    /// цепочку не двигает ([`is_extension`]).
    #[must_use]
    pub const fn is_memory(kind: u8) -> bool {
        matches!(kind, MEM_ALLOC..=MEM_LOSS)
    }
}

/// Событие блокировки для [`BlockWriter::lock`] (записи `0x18–0x1B`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LockOp {
    /// `LockWait` — поток ждёт (только при конкуренции).
    Wait,
    /// `LockMark` — место захвата ждущего потока.
    Mark {
        /// Колсайт кода, который ждёт.
        site: LocationId,
    },
    /// `LockObtain` — захвачена.
    Obtain {
        /// Разделяемо (`RwLock::read`).
        shared: bool,
    },
    /// `LockRelease` — отпущена.
    Release,
}

impl LockOp {
    /// Вид записи формата.
    #[must_use]
    pub const fn kind(self) -> u8 {
        match self {
            Self::Wait => kind::LOCK_WAIT,
            Self::Mark { .. } => kind::LOCK_MARK,
            Self::Obtain { .. } => kind::LOCK_OBTAIN,
            Self::Release => kind::LOCK_RELEASE,
        }
    }
}

/// Флаги `ZoneBeginEx`.
pub mod zone_flags {
    /// Есть текст.
    pub const TEXT: u64 = 1;
    /// Есть значение.
    pub const VALUE: u64 = 2;
    /// Есть цвет.
    pub const COLOR: u64 = 4;
    /// Есть id стека вызовов.
    pub const CALLSTACK: u64 = 8;
}

/// Теги необязательных хвостовых полей `DefModule` (`0x48`, после
/// `path`): поле = `tag u8 · len varint · data[len]` (PROTOCOL §3.5).
/// Неизвестный тег читатель пропускает по `len`.
pub mod module_tag {
    /// Идентичность PDB (CodeView `RSDS` образа PE): `data` — 20 байт:
    /// GUID (16 байт, как в `RSDS`) и `age` u32 LE.
    pub const PDB: u8 = 1;
    /// ELF / Mach-O build-id: `data` — байты id (1..=[`super::MAX_BUILD_ID_BYTES`]).
    pub const BUILD_ID: u8 = 2;
}

/// Наибольшая длина build-id в `DefModule`, байт: длиннее — поле
/// пропускается (идентичность неизвестна). GNU build-id — 20 байт (SHA-1),
/// бывает 16 (MD5, UUID) и заданный вручную.
pub const MAX_BUILD_ID_BYTES: usize = 64;

/// Идентичность сборки модуля (`DefModule`, необязательный хвост;
/// PROTOCOL §3.5): по ней символизатор берёт символы **именно этой**
/// сборки (сервер символов, кэш), а не файла, лежащего по пути сейчас.
///
/// Продюсер (`prof-stack`, журнал модулей) заполняет её из загруженного
/// образа: PE — запись CodeView `RSDS` каталога отладки, ELF — заметка
/// `NT_GNU_BUILD_ID`. Нет записи (или цель без стеков) — [`Self::Unknown`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum ModuleIdentity {
    /// Не известна (старый продюсер, образ без записи отладки).
    #[default]
    Unknown,
    /// PDB образа PE (CodeView `RSDS`).
    Pdb {
        /// GUID подписи PDB — 16 байт **в порядке записи `RSDS`** (как в
        /// файле: `Data1` u32 LE, `Data2` u16 LE, `Data3` u16 LE, `Data4`
        /// 8 байт). Ключ сервера символов — [`ModuleIdentity::symbol_key`].
        guid: [u8; 16],
        /// Возраст PDB (`age` записи `RSDS`).
        age: u32,
    },
    /// Build-id ELF (`NT_GNU_BUILD_ID`) / UUID Mach-O: байты как в заметке.
    BuildId(std::sync::Arc<[u8]>),
}

impl ModuleIdentity {
    /// Идентичность известна.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown)
    }

    /// Ключ сервера символов: PDB — `GUID` (32 шестнадцатеричные цифры,
    /// `Data1`–`Data3` как числа, прописные) и `age` (шестнадцатеричное,
    /// без ведущих нулей) — каталог `имя.pdb/<ключ>/` протокола symsrv;
    /// build-id — строчные шестнадцатеричные байты (debuginfod). `None` —
    /// не известна.
    #[must_use]
    pub fn symbol_key(&self) -> Option<String> {
        match self {
            Self::Unknown => None,
            Self::Pdb { guid, age } => {
                let d1 = u32::from_le_bytes([guid[0], guid[1], guid[2], guid[3]]);
                let d2 = u16::from_le_bytes([guid[4], guid[5]]);
                let d3 = u16::from_le_bytes([guid[6], guid[7]]);
                let mut key = format!("{d1:08X}{d2:04X}{d3:04X}");
                for b in &guid[8..] {
                    let _ = write!(key, "{b:02X}");
                }
                let _ = write!(key, "{age:X}");
                Some(key)
            }
            Self::BuildId(id) => {
                let mut key = String::with_capacity(id.len() * 2);
                for b in id.iter() {
                    let _ = write!(key, "{b:02x}");
                }
                Some(key)
            }
        }
    }

    /// Дописать хвостовое поле `DefModule` (ничего — для
    /// [`Self::Unknown`] и build-id вне `1..=MAX_BUILD_ID_BYTES`).
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::Unknown => {}
            Self::Pdb { guid, age } => {
                out.push(module_tag::PDB);
                put_varint(out, 20);
                out.extend_from_slice(guid);
                out.extend_from_slice(&age.to_le_bytes());
            }
            Self::BuildId(id) => {
                if id.is_empty() || id.len() > MAX_BUILD_ID_BYTES {
                    return;
                }
                out.push(module_tag::BUILD_ID);
                put_varint(out, id.len() as u64);
                out.extend_from_slice(id);
            }
        }
    }

    /// Хвост `DefModule` после `path` (PROTOCOL §3.5): поля по порядку,
    /// первое годное поле идентичности выигрывает; неизвестный тег, PDB
    /// длиной не 20, build-id длиной 0 или больше
    /// [`MAX_BUILD_ID_BYTES`] — пропуск по `len`; оборванное поле (`len`
    /// или данные за концом payload) — конец хвоста. Хвост никогда не
    /// портит запись: модуль принимается с тем, что прочитано.
    fn read_tail(c: &mut Cursor<'_>) -> Self {
        let mut found = Self::Unknown;
        while c.has_more() {
            let Ok(tag) = c.u8() else { break };
            let Ok(len) = c.read_len() else { break };
            let Ok(data) = c.bytes(len) else { break };
            if found.is_known() {
                continue;
            }
            found = match tag {
                module_tag::PDB if len == 20 => {
                    let mut guid = [0u8; 16];
                    guid.copy_from_slice(&data[..16]);
                    let age = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
                    Self::Pdb { guid, age }
                }
                module_tag::BUILD_ID if (1..=MAX_BUILD_ID_BYTES).contains(&len) => {
                    Self::BuildId(std::sync::Arc::from(data))
                }
                _ => Self::Unknown,
            };
        }
        found
    }
}

impl fmt::Display for ModuleIdentity {
    /// `pdb:<ключ>`, `build-id:<hex>` или `unknown`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self, self.symbol_key()) {
            (Self::Pdb { .. }, Some(k)) => write!(f, "pdb:{k}"),
            (Self::BuildId(_), Some(k)) => write!(f, "build-id:{k}"),
            _ => f.write_str("unknown"),
        }
    }
}

/// Причина `Gap`.
pub mod gap_reason {
    /// Кольцо потока было полно.
    pub const BUFFER_FULL: u64 = 1;
    /// Потеряны блоки в транспорте (разрыв `seq`).
    pub const TRANSPORT: u64 = 2;
}

/// Теги TLV-полей заголовка потока (§3.2). Неизвестные теги пропускаются.
pub mod header_tag {
    /// `varint` — id процесса.
    pub const PID: u64 = 1;
    /// Байты UTF-8 — путь исполняемого файла.
    pub const EXE_PATH: u64 = 2;
    /// Байты UTF-8 — имя приложения.
    pub const APP_NAME: u64 = 3;
    /// `u64 LE` — настенное время эпохи, нс от UNIX-эпохи.
    pub const START_WALL_UTC_NS: u64 = 4;
    /// `varint` — логических ядер.
    pub const LOGICAL_CORES: u64 = 5;
    /// Байты UTF-8 — командная строка.
    pub const CMDLINE: u64 = 6;
    /// Байты UTF-8 — версия приложения.
    pub const APP_VERSION: u64 = 7;
    /// Байты UTF-8 — имя машины.
    pub const HOST: u64 = 8;
    /// Байты UTF-8 — ОС и архитектура.
    pub const OS: u64 = 9;
    /// Байты UTF-8 — марка процессора.
    pub const CPU_BRAND: u64 = 10;
    /// Байты UTF-8 — сведения о запуске (`Profiler::builder().app_info`).
    pub const APP_INFO: u64 = 11;
    /// `varint` — [`super::ClockKind`].
    pub const CLOCK_KIND: u64 = 16;
    /// `f64 LE` — тиков в секунду.
    pub const TICKS_PER_SECOND: u64 = 17;
    /// `u64 LE` — тик эпохи (ноль оси захвата).
    pub const EPOCH_TICK: u64 = 18;
    /// `u8` — TSC инвариантен (1) или нет (0).
    pub const INVARIANT_TSC: u64 = 19;
    /// `f64 LE` — калибровка: пара begin/end пустой зоны, нс.
    pub const ZONE_PAIR_NS: u64 = 24;
}

/// Роль колсайта в `DefCallsite`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum Role {
    /// Зона.
    #[default]
    Zone = 0,
    /// Набор кадров.
    Frame = 1,
    /// График/счётчик.
    Plot = 2,
    /// Сообщение.
    Message = 3,
    /// Блокировка `prof_core::sync` (колсайт создания; место захвата
    /// ждущего — тоже с этой ролью).
    Lock = 4,
    /// Аннотация.
    Annotation = 5,
    /// Пул учёта памяти ([`crate::mem::Pool`]): id колсайта — id пула в
    /// записях `MemAlloc`/`MemRealloc` (0 — общий пул кучи).
    Pool = 6,
}

impl Role {
    /// Из байта; неизвестное — [`Role::Zone`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Frame,
            2 => Self::Plot,
            3 => Self::Message,
            4 => Self::Lock,
            5 => Self::Annotation,
            6 => Self::Pool,
            _ => Self::Zone,
        }
    }

    /// Имя для дампа.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Zone => "zone",
            Self::Frame => "frame",
            Self::Plot => "plot",
            Self::Message => "message",
            Self::Lock => "lock",
            Self::Annotation => "annotation",
            Self::Pool => "pool",
        }
    }
}

/// Выделение памяти (запись [`kind::MEM_ALLOC`]).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct AllocRecord {
    /// Адрес блока.
    pub ptr: u64,
    /// Запрошенный размер, байт.
    pub size: u64,
    /// Выравнивание.
    pub align: u64,
    /// Пул учёта (колсайт с ролью [`Role::Pool`]; 0 — общий).
    pub pool: u32,
    /// Стек выделения (`DefCallstack`; 0 — нет).
    pub callstack: u32,
    /// Учётный вес, байт (семплинг: запись представляет столько байт);
    /// 0 в потоке — равен `size`. Читатель подставляет `size`.
    pub weight: u64,
    /// Адресное пространство: 0 — куча процесса, иначе id ручного пула
    /// (свой аллокатор/арена, адреса которого могут совпадать с кучей).
    pub space: u32,
    /// Колсайт зоны выделения, заданный явно (0 — самая внутренняя
    /// открытая зона потока записи). Пишет сохранение истории для живых
    /// выделений из-за её начала (запись в системном потоке).
    pub zone: u32,
    /// Поток выделения, заданный явно (0 — поток блока); как `zone`.
    pub thread: u32,
}

/// Перевыделение (запись [`kind::MEM_REALLOC`]): старый блок освобождён в
/// `free_tick`, новый выделен в тик записи.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReallocRecord {
    /// Прежний адрес.
    pub old_ptr: u64,
    /// Новый адрес (может совпасть с прежним).
    pub new_ptr: u64,
    /// Новый размер, байт.
    pub new_size: u64,
    /// Выравнивание.
    pub align: u64,
    /// Пул учёта нового блока.
    pub pool: u32,
    /// Стек перевыделения (0 — нет).
    pub callstack: u32,
    /// Тик освобождения прежнего блока (не позже тика записи).
    pub free_tick: u64,
    /// Учётный вес нового блока (как у [`AllocRecord::weight`]).
    pub weight: u64,
    /// Адресное пространство (как у [`AllocRecord::space`]).
    pub space: u32,
    /// Колсайт зоны, заданный явно (как у [`AllocRecord::zone`]).
    pub zone: u32,
}

/// Адреса стека записи `DefCallstack` (разбираются по требованию).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CallstackFrames<'a> {
    count: u32,
    bytes: &'a [u8],
}

impl<'a> CallstackFrames<'a> {
    /// Кадров.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count as usize
    }

    /// Нет кадров.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Адреса по порядку (от места события наружу).
    pub fn iter(&self) -> impl Iterator<Item = u64> + 'a {
        let mut c = Cursor::new(self.bytes);
        (0..self.count).map_while(move |_| c.varint().ok())
    }
}

/// Уровень сообщения.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum Level {
    /// Трассировка.
    Trace = 0,
    /// Отладка.
    Debug = 1,
    /// Обычное.
    #[default]
    Info = 2,
    /// Предупреждение.
    Warn = 3,
    /// Ошибка.
    Error = 4,
}

impl Level {
    /// Из байта; неизвестное — [`Level::Info`].
    #[inline]
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Trace,
            1 => Self::Debug,
            3 => Self::Warn,
            4 => Self::Error,
            _ => Self::Info,
        }
    }

    /// Короткая подпись.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Число, прикреплённое к зоне (`ZoneValue`, аналог Tracy `ZoneValue`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ZoneValue {
    /// Знаковое.
    I64(i64),
    /// Беззнаковое.
    U64(u64),
    /// Дробное.
    F64(f64),
}

impl ZoneValue {
    /// Как `f64` (для графиков и сортировки).
    #[must_use]
    pub fn as_f64(self) -> f64 {
        match self {
            Self::I64(v) => v as f64,
            Self::U64(v) => v as f64,
            Self::F64(v) => v,
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::I64(_) => 0,
            Self::U64(_) => 1,
            Self::F64(_) => 2,
        }
    }

    /// Упаковка в слово сырой записи: `(тег, биты)`.
    #[must_use]
    pub const fn to_raw(self) -> (u8, u64) {
        match self {
            Self::I64(v) => (0, v as u64),
            Self::U64(v) => (1, v),
            Self::F64(v) => (2, v.to_bits()),
        }
    }

    /// Обратное к [`ZoneValue::to_raw`]; неизвестный тег — `None`.
    #[must_use]
    pub const fn from_raw(tag: u8, bits: u64) -> Option<Self> {
        match tag {
            0 => Some(Self::I64(bits as i64)),
            1 => Some(Self::U64(bits)),
            2 => Some(Self::F64(f64::from_bits(bits))),
            _ => None,
        }
    }

    fn put(self, out: &mut Vec<u8>) {
        out.push(self.tag());
        match self {
            Self::I64(v) => put_varint(out, zigzag(v)),
            Self::U64(v) => put_varint(out, v),
            Self::F64(v) => out.extend_from_slice(&v.to_bits().to_le_bytes()),
        }
    }

    fn read(c: &mut Cursor<'_>) -> Result<Self, FormatError> {
        Ok(match c.u8()? {
            0 => Self::I64(unzigzag(c.varint()?)),
            1 => Self::U64(c.varint()?),
            2 => Self::F64(f64::from_bits(c.u64_le()?)),
            _ => return Err(FormatError::Malformed("тип значения зоны")),
        })
    }
}

impl fmt::Display for ZoneValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::I64(v) => write!(f, "{v}"),
            Self::U64(v) => write!(f, "{v}"),
            Self::F64(v) => write!(f, "{v}"),
        }
    }
}

macro_rules! zone_value_from {
    ($($t:ty => $v:ident),* $(,)?) => {$(
        impl From<$t> for ZoneValue {
            #[inline]
            fn from(v: $t) -> Self {
                Self::$v(v.into())
            }
        }
    )*};
}

zone_value_from!(i64 => I64, i32 => I64, i16 => I64, i8 => I64, u64 => U64, u32 => U64,
    u16 => U64, u8 => U64, f64 => F64, f32 => F64);

impl From<usize> for ZoneValue {
    #[inline]
    fn from(v: usize) -> Self {
        Self::U64(v as u64)
    }
}

impl From<isize> for ZoneValue {
    #[inline]
    fn from(v: isize) -> Self {
        Self::I64(v as i64)
    }
}

/// Единицы графика (`DefPlot.format`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PlotFormat {
    /// Число.
    #[default]
    Number = 0,
    /// Байты.
    Memory = 1,
    /// Проценты.
    Percent = 2,
    /// Длительность, нс.
    Duration = 3,
}

impl PlotFormat {
    /// Из байта; неизвестное — [`PlotFormat::Number`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Memory,
            2 => Self::Percent,
            3 => Self::Duration,
            _ => Self::Number,
        }
    }
}

/// Отрисовка графика (`DefPlot.style`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PlotStyle {
    /// Ломаная.
    #[default]
    Line = 0,
    /// Ступеньки.
    Step = 1,
    /// Залитая область.
    Fill = 2,
}

impl PlotStyle {
    /// Из байта; неизвестное — [`PlotStyle::Line`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Step,
            2 => Self::Fill,
            _ => Self::Line,
        }
    }
}

/// Оформление графика (`DefPlot`): единицы, стиль, цвет, целые значения.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct PlotDef {
    /// Единицы.
    pub format: PlotFormat,
    /// Стиль.
    pub style: PlotStyle,
    /// Цвет `0xRRGGBB`; `None` — выбирает вьюер.
    pub color: Option<u32>,
    /// Значения целые (подписи без дробной части).
    pub integer: bool,
}

impl PlotDef {
    /// График в единицах `format`.
    #[must_use]
    pub const fn new(format: PlotFormat) -> Self {
        Self {
            format,
            style: PlotStyle::Line,
            color: None,
            integer: false,
        }
    }

    /// Со стилем.
    #[must_use]
    pub const fn style(mut self, style: PlotStyle) -> Self {
        self.style = style;
        self
    }

    /// С цветом `0xRRGGBB`.
    #[must_use]
    pub const fn color(mut self, rgb: u32) -> Self {
        self.color = Some(rgb & 0x00FF_FFFF);
        self
    }

    /// Целые значения.
    #[must_use]
    pub const fn integer(mut self) -> Self {
        self.integer = true;
        self
    }
}

/// Цвет `0xRRGGBB` → слово формата (`0` — нет, иначе `0xFFRRGGBB`).
#[inline]
#[must_use]
pub const fn wire_color(rgb: Option<u32>) -> u32 {
    match rgb {
        Some(c) => 0xFF00_0000 | (c & 0x00FF_FFFF),
        None => 0,
    }
}

/// Слово формата → цвет `0xRRGGBB`.
#[inline]
#[must_use]
pub const fn color_of(wire: u32) -> Option<u32> {
    if wire == 0 {
        None
    } else {
        Some(wire & 0x00FF_FFFF)
    }
}

// ── varint ──────────────────────────────────────────────────────────────

/// Дописать LEB128.
#[inline]
pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// zigzag-кодирование знакового.
#[inline]
#[must_use]
pub const fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// Обратное к [`zigzag`].
#[inline]
#[must_use]
pub const fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// Байт LEB128 для значения.
#[inline]
#[must_use]
pub const fn varint_len(v: u64) -> usize {
    let bits = 64 - (v | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// Курсор чтения полей.
#[derive(Clone, Debug)]
pub struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Читать `bytes`.
    #[inline]
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Прочитано байт.
    #[inline]
    #[must_use]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// Остались байты.
    #[inline]
    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.pos < self.bytes.len()
    }

    /// LEB128.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`] / [`FormatError::Malformed`].
    #[inline]
    pub fn varint(&mut self) -> Result<u64, FormatError> {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = *self.bytes.get(self.pos).ok_or(FormatError::Truncated)?;
            self.pos += 1;
            if shift == 63 && byte > 1 {
                return Err(FormatError::Malformed("varint длиннее u64"));
            }
            v |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(FormatError::Malformed("varint длиннее u64"));
            }
        }
    }

    /// Необязательное поле: `None`, если payload кончился.
    ///
    /// # Errors
    ///
    /// Как [`Cursor::varint`].
    #[inline]
    pub fn opt_varint(&mut self) -> Result<Option<u64>, FormatError> {
        if self.has_more() {
            self.varint().map(Some)
        } else {
            Ok(None)
        }
    }

    /// `u32` из varint (с проверкой диапазона).
    ///
    /// # Errors
    ///
    /// Как [`Cursor::varint`].
    #[inline]
    pub fn varint_u32(&mut self) -> Result<u32, FormatError> {
        u32::try_from(self.varint()?).map_err(|_| FormatError::Malformed("id больше u32"))
    }

    /// Длина из varint (с проверкой, что столько байт осталось).
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn read_len(&mut self) -> Result<usize, FormatError> {
        let n = usize::try_from(self.varint()?).map_err(|_| FormatError::Truncated)?;
        if n > self.bytes.len() - self.pos {
            return Err(FormatError::Truncated);
        }
        Ok(n)
    }

    /// Байты фиксированной длины.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        let end = self.pos.checked_add(n).ok_or(FormatError::Truncated)?;
        let out = self
            .bytes
            .get(self.pos..end)
            .ok_or(FormatError::Truncated)?;
        self.pos = end;
        Ok(out)
    }

    /// `u8`.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.bytes(1)?[0])
    }

    /// `u32` LE.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn u32_le(&mut self) -> Result<u32, FormatError> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// `u64` LE.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn u64_le(&mut self) -> Result<u64, FormatError> {
        let b = self.bytes(8)?;
        let mut raw = [0u8; 8];
        raw.copy_from_slice(b);
        Ok(u64::from_le_bytes(raw))
    }

    /// Строка: varint длины + UTF-8. Испорченный UTF-8 — валидный префикс.
    ///
    /// # Errors
    ///
    /// [`FormatError::Truncated`].
    #[inline]
    pub fn str(&mut self) -> Result<&'a str, FormatError> {
        let len = self.read_len()?;
        let bytes = self.bytes(len)?;
        Ok(utf8_prefix(bytes))
    }
}

/// Валидный UTF-8-префикс байтов.
#[inline]
#[must_use]
pub fn utf8_prefix(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => std::str::from_utf8(&bytes[..err.valid_up_to()]).unwrap_or(""),
    }
}

/// Дописать строку (varint длины + байты).
#[inline]
pub fn put_str(out: &mut Vec<u8>, s: &str) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

// ── Ошибки ──────────────────────────────────────────────────────────────

/// Ошибка разбора.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// Данные оборваны.
    Truncated,
    /// Не поток prof-core.
    BadMagic,
    /// Major-версия новее поддерживаемой.
    UnsupportedVersion(u16),
    /// Испорченное поле.
    Malformed(&'static str),
    /// Возможность формата не собрана (например, lz4 без фичи `compress`).
    Unsupported(&'static str),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("поток оборван"),
            Self::BadMagic => f.write_str("это не поток prof-core"),
            Self::UnsupportedVersion(v) => write!(f, "версия формата {v} не поддерживается"),
            Self::Malformed(what) => write!(f, "испорченные данные: {what}"),
            Self::Unsupported(what) => write!(f, "не поддерживается сборкой: {what}"),
        }
    }
}

impl std::error::Error for FormatError {}

// ── Заголовок потока ────────────────────────────────────────────────────

/// Источник времени.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ClockKind {
    /// `std::time::Instant` (QPC на Windows), тик = 1 нс.
    #[default]
    Instant = 1,
    /// Ручные часы тестов, тик = 1 нс.
    Manual = 2,
    /// TSC (фича `tsc`).
    Tsc = 3,
}

impl ClockKind {
    /// Из числа; неизвестное — [`ClockKind::Instant`].
    #[must_use]
    pub const fn from_u64(v: u64) -> Self {
        match v {
            2 => Self::Manual,
            3 => Self::Tsc,
            _ => Self::Instant,
        }
    }

    /// Имя для дампа.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Instant => "instant",
            Self::Manual => "manual",
            Self::Tsc => "tsc",
        }
    }
}

/// Заголовок потока: процесс и калибровка часов (SPEC §3.2).
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    /// Major-версия писателя.
    pub major: u16,
    /// Minor-версия писателя.
    pub minor: u16,
    /// Источник времени.
    pub clock: ClockKind,
    /// Тики в момент создания профайлера — ноль оси захвата.
    pub epoch_ticks: u64,
    /// Наносекунд в тике.
    pub ns_per_tick: f64,
    /// TSC процессора инвариантен (для [`ClockKind::Tsc`] — всегда `true`;
    /// `false` при `Instant` значит «TSC был бы ненадёжен, взят откат»).
    pub invariant_tsc: bool,
    /// Калибровка накладных расходов: пара begin/end пустой зоны, нс.
    /// `0` — не измерялась.
    pub zone_pair_ns: f64,
    /// Настенное время эпохи, нс от UNIX-эпохи.
    pub wall_unix_ns: u64,
    /// Id процесса.
    pub pid: u32,
    /// Путь исполняемого файла (может быть пустым).
    pub exe_path: Cow<'static, str>,
    /// Командная строка (может быть пустой).
    pub cmdline: Cow<'static, str>,
    /// Имя приложения (может быть пустым).
    pub app_name: Cow<'static, str>,
    /// Версия приложения (может быть пустой).
    pub app_version: Cow<'static, str>,
    /// Сведения о запуске (может быть пустым).
    pub app_info: Cow<'static, str>,
    /// Имя машины (может быть пустым).
    pub host: Cow<'static, str>,
    /// ОС и архитектура (может быть пустым).
    pub os: Cow<'static, str>,
    /// Марка процессора (может быть пустой).
    pub cpu_brand: Cow<'static, str>,
    /// Логических ядер.
    pub logical_cores: u32,
}

impl Default for StreamInfo {
    fn default() -> Self {
        Self {
            major: FORMAT_MAJOR,
            minor: FORMAT_MINOR,
            clock: ClockKind::Manual,
            epoch_ticks: 0,
            ns_per_tick: 1.0,
            invariant_tsc: false,
            zone_pair_ns: 0.0,
            wall_unix_ns: 0,
            pid: 0,
            exe_path: Cow::Borrowed(""),
            cmdline: Cow::Borrowed(""),
            app_name: Cow::Borrowed(""),
            app_version: Cow::Borrowed(""),
            app_info: Cow::Borrowed(""),
            host: Cow::Borrowed(""),
            os: Cow::Borrowed(""),
            cpu_brand: Cow::Borrowed(""),
            logical_cores: 0,
        }
    }
}

impl StreamInfo {
    /// Тики → нс от эпохи (тики до эпохи дают 0).
    #[inline]
    #[must_use]
    pub fn ticks_to_ns(&self, ticks: u64) -> u64 {
        let delta = ticks.saturating_sub(self.epoch_ticks);
        self.span_to_ns(delta)
    }

    /// Длительность в тиках → нс.
    #[inline]
    #[must_use]
    pub fn span_to_ns(&self, ticks: u64) -> u64 {
        if self.ns_per_tick == 1.0 {
            ticks
        } else {
            (ticks as f64 * self.ns_per_tick) as u64
        }
    }

    /// Нс от эпохи → тики.
    #[inline]
    #[must_use]
    pub fn ns_to_ticks(&self, ns: u64) -> u64 {
        let delta =
            if self.ns_per_tick == 1.0 || self.ns_per_tick.is_nan() || self.ns_per_tick <= 0.0 {
                ns
            } else {
                // Наименьший тик не раньше `ns`: обратное к отбрасыванию
                // дроби в `span_to_ns` (округление сдвигало сохранённое
                // время на 1 нс). Соседи — на погрешность `f64`.
                let tick = (ns as f64 / self.ns_per_tick).ceil() as u64;
                if tick > 0 && self.span_to_ns(tick - 1) >= ns {
                    tick - 1
                } else if self.span_to_ns(tick) < ns {
                    tick.saturating_add(1)
                } else {
                    tick
                }
            };
        self.epoch_ticks.saturating_add(delta)
    }

    /// Тиков в секунду.
    #[must_use]
    pub fn ticks_per_second(&self) -> f64 {
        if self.ns_per_tick > 0.0 {
            1e9 / self.ns_per_tick
        } else {
            1e9
        }
    }

    /// Записать `STREAM_MAGIC` и заголовок.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&STREAM_MAGIC);
        out.extend_from_slice(&self.major.to_le_bytes());
        out.extend_from_slice(&self.minor.to_le_bytes());
        let len_at = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        let body = out.len();
        let field = |out: &mut Vec<u8>, tag: u64, value: &[u8]| {
            put_varint(out, tag);
            put_varint(out, value.len() as u64);
            out.extend_from_slice(value);
        };
        let text = |out: &mut Vec<u8>, tag: u64, value: &str| {
            if !value.is_empty() {
                field(out, tag, value.as_bytes());
            }
        };
        let var = |v: u64| {
            let mut tmp = Vec::with_capacity(10);
            put_varint(&mut tmp, v);
            tmp
        };
        field(out, header_tag::PID, &var(u64::from(self.pid)));
        text(out, header_tag::EXE_PATH, &self.exe_path);
        text(out, header_tag::APP_NAME, &self.app_name);
        field(
            out,
            header_tag::START_WALL_UTC_NS,
            &self.wall_unix_ns.to_le_bytes(),
        );
        field(
            out,
            header_tag::LOGICAL_CORES,
            &var(u64::from(self.logical_cores)),
        );
        text(out, header_tag::CMDLINE, &self.cmdline);
        text(out, header_tag::APP_VERSION, &self.app_version);
        text(out, header_tag::HOST, &self.host);
        text(out, header_tag::OS, &self.os);
        text(out, header_tag::CPU_BRAND, &self.cpu_brand);
        text(out, header_tag::APP_INFO, &self.app_info);
        field(out, header_tag::CLOCK_KIND, &var(self.clock as u64));
        field(
            out,
            header_tag::TICKS_PER_SECOND,
            &self.ticks_per_second().to_bits().to_le_bytes(),
        );
        field(out, header_tag::EPOCH_TICK, &self.epoch_ticks.to_le_bytes());
        field(
            out,
            header_tag::INVARIANT_TSC,
            &[u8::from(self.invariant_tsc)],
        );
        if self.zone_pair_ns > 0.0 {
            field(
                out,
                header_tag::ZONE_PAIR_NS,
                &self.zone_pair_ns.to_bits().to_le_bytes(),
            );
        }
        let len = u32::try_from(out.len() - body).unwrap_or(u32::MAX);
        out[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }

    /// Разобрать `STREAM_MAGIC` и заголовок; возвращает и число байт.
    ///
    /// # Errors
    ///
    /// Не тот magic, новая major-версия, обрыв.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), FormatError> {
        if bytes.len() < 16 || bytes[..8] != STREAM_MAGIC {
            return Err(FormatError::BadMagic);
        }
        let mut c = Cursor::new(&bytes[8..]);
        let major = u16::from_le_bytes([c.u8()?, c.u8()?]);
        let minor = u16::from_le_bytes([c.u8()?, c.u8()?]);
        if major > FORMAT_MAJOR {
            return Err(FormatError::UnsupportedVersion(major));
        }
        let len = c.u32_le()? as usize;
        let mut info = Self {
            major,
            minor,
            ..Self::default()
        };
        let text = |v: &[u8]| Cow::Owned(String::from_utf8_lossy(v).into_owned());
        let mut fields = Cursor::new(c.bytes(len)?);
        while fields.has_more() {
            let tag = fields.varint()?;
            let n = fields.read_len()?;
            let value = fields.bytes(n)?;
            let mut v = Cursor::new(value);
            match tag {
                header_tag::PID => info.pid = v.varint_u32().unwrap_or(0),
                header_tag::EXE_PATH => info.exe_path = text(value),
                header_tag::APP_NAME => info.app_name = text(value),
                header_tag::START_WALL_UTC_NS => info.wall_unix_ns = v.u64_le().unwrap_or(0),
                header_tag::LOGICAL_CORES => info.logical_cores = v.varint_u32().unwrap_or(0),
                header_tag::CMDLINE => info.cmdline = text(value),
                header_tag::APP_VERSION => info.app_version = text(value),
                header_tag::HOST => info.host = text(value),
                header_tag::OS => info.os = text(value),
                header_tag::CPU_BRAND => info.cpu_brand = text(value),
                header_tag::APP_INFO => info.app_info = text(value),
                header_tag::CLOCK_KIND => {
                    info.clock = ClockKind::from_u64(v.varint().unwrap_or(1));
                }
                header_tag::TICKS_PER_SECOND => {
                    let tps = f64::from_bits(v.u64_le().unwrap_or(0));
                    info.ns_per_tick = if tps.is_finite() && tps > 0.0 {
                        1e9 / tps
                    } else {
                        1.0
                    };
                }
                header_tag::EPOCH_TICK => info.epoch_ticks = v.u64_le().unwrap_or(0),
                header_tag::INVARIANT_TSC => info.invariant_tsc = v.u8().unwrap_or(0) != 0,
                header_tag::ZONE_PAIR_NS => {
                    let ns = f64::from_bits(v.u64_le().unwrap_or(0));
                    info.zone_pair_ns = if ns.is_finite() && ns > 0.0 { ns } else { 0.0 };
                }
                _ => {}
            }
        }
        // Ровно 1e9 тиков/с — точная единица без плавающей ошибки.
        if (info.ns_per_tick - 1.0).abs() < 1e-12 {
            info.ns_per_tick = 1.0;
        }
        Ok((info, 8 + c.pos()))
    }
}

// ── Блок: запись ────────────────────────────────────────────────────────

/// Вид события кадра в метаданных блока и индексе файла.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameEvent {
    /// `FrameMark`.
    Mark = 0,
    /// `FrameStart`.
    Start = 1,
    /// `FrameEnd`.
    End = 2,
}

impl FrameEvent {
    /// Из байта.
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Mark),
            1 => Some(Self::Start),
            2 => Some(Self::End),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Mark => "mark",
            Self::Start => "start",
            Self::End => "end",
        }
    }
}

/// Событие кадра внутри блока.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlockFrame {
    /// Вид.
    pub event: FrameEvent,
    /// Набор кадров (колсайт).
    pub frame_set: u32,
    /// Тик.
    pub tick: u64,
}

/// Метаданные блока для индекса файла: диапазон тиков, число записей,
/// события кадров. Ведёт [`BlockWriter`]; для чужих блоков —
/// [`BlockMeta::scan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockMeta {
    /// Тик первой записи со временем (`base_tick`).
    pub first_tick: u64,
    /// Тик последней записи ядра со временем.
    pub last_tick: u64,
    /// Записей.
    pub records: u32,
    /// События кадров.
    pub frames: Vec<BlockFrame>,
}

impl BlockMeta {
    /// Посчитать по байтам блока (испорченный хвост — сколько разобрано).
    #[must_use]
    pub fn scan(block: &[u8]) -> Self {
        let mut meta = Self::default();
        let Ok(reader) = BlockReader::new(block) else {
            return meta;
        };
        meta.first_tick = reader.header().base_tick;
        meta.last_tick = meta.first_tick;
        let mut reader = reader;
        while let Some(Ok(record)) = reader.next() {
            meta.records = meta.records.saturating_add(1);
            if let Some(tick) = record.tick() {
                meta.last_tick = tick;
            }
            let frame = match record {
                Record::FrameMark { tick, frame_set } => Some((FrameEvent::Mark, frame_set, tick)),
                Record::FrameStart { tick, frame_set } => {
                    Some((FrameEvent::Start, frame_set, tick))
                }
                Record::FrameEnd { tick, frame_set } => Some((FrameEvent::End, frame_set, tick)),
                _ => None,
            };
            if let Some((event, set, tick)) = frame {
                meta.frames.push(BlockFrame {
                    event,
                    frame_set: set.raw(),
                    tick,
                });
            }
        }
        meta
    }
}

/// Поля-varint записи памяти на стеке — не больше 12
/// ([`BlockWriter::emit_fields`]).
struct Fields {
    v: [u64; 12],
    n: usize,
}

impl Fields {
    #[inline(always)]
    fn new<const N: usize>(first: [u64; N]) -> Self {
        let mut f = Self { v: [0; 12], n: N };
        f.v[..N].copy_from_slice(&first);
        f
    }

    #[inline(always)]
    fn push(&mut self, x: u64) {
        self.v[self.n] = x;
        self.n += 1;
    }

    /// Необязательный хвост выделения: `[weight]`, затем `rest` (`space`,
    /// у `MemAlloc` ещё `zone`, `thread`) — до последнего ненулевого поля
    /// (пропущенные — нули; вес 0 — равен размеру).
    #[inline(always)]
    fn mem_tail(&mut self, weight: u64, size: u64, rest: &[u64]) {
        let weight = if weight != 0 && weight != size {
            weight
        } else {
            0
        };
        let used = rest.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
        if weight != 0 || used > 0 {
            self.push(weight);
        }
        for &v in &rest[..used] {
            self.push(v);
        }
    }
}

/// Писатель одного блока.
#[derive(Debug, Default)]
pub struct BlockWriter {
    buf: Vec<u8>,
    base_at: usize,
    has_base: bool,
    last_tick: u64,
    scratch: Vec<u8>,
    meta: BlockMeta,
}

impl BlockWriter {
    /// Пустой.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Начать блок в `buf` (очищается).
    pub fn begin(&mut self, mut buf: Vec<u8>, stream_id: u32, seq: u64, dropped_before: u64) {
        buf.clear();
        put_varint(&mut buf, u64::from(stream_id));
        put_varint(&mut buf, seq);
        self.base_at = buf.len();
        buf.extend_from_slice(&0u64.to_le_bytes());
        put_varint(&mut buf, dropped_before);
        self.buf = buf;
        self.has_base = false;
        self.last_tick = 0;
        self.meta.first_tick = 0;
        self.meta.last_tick = 0;
        self.meta.records = 0;
        self.meta.frames.clear();
    }

    /// Байт в блоке.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Записей в блоке.
    #[inline]
    #[must_use]
    pub fn records(&self) -> usize {
        self.meta.records as usize
    }

    /// В блоке нет записей.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.meta.records == 0
    }

    /// Метаданные текущего блока.
    #[inline]
    #[must_use]
    pub fn meta(&self) -> &BlockMeta {
        &self.meta
    }

    /// Закончить блок и забрать байты.
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    /// Закончить блок и забрать байты вместе с метаданными.
    pub fn finish_with_meta(&mut self) -> (Vec<u8>, BlockMeta) {
        let meta = BlockMeta {
            first_tick: self.meta.first_tick,
            last_tick: self.meta.last_tick,
            records: self.meta.records,
            frames: std::mem::take(&mut self.meta.frames),
        };
        (std::mem::take(&mut self.buf), meta)
    }

    #[inline]
    fn dt(&mut self, tick: u64) {
        let delta = self.delta(tick);
        put_varint(&mut self.scratch, delta);
    }

    /// Дельта тика (zigzag) к прошлой записи блока; первая запись задаёт
    /// базу блока.
    #[inline]
    fn delta(&mut self, tick: u64) -> u64 {
        if !self.has_base {
            self.has_base = true;
            if let Some(base) = self.buf.get_mut(self.base_at..self.base_at + 8) {
                base.copy_from_slice(&tick.to_le_bytes());
            }
            self.last_tick = tick;
            self.meta.first_tick = tick;
        }
        let delta = tick.wrapping_sub(self.last_tick) as i64;
        self.last_tick = tick;
        self.meta.last_tick = tick;
        zigzag(delta)
    }

    /// Короткая запись `kind` из полей-varint `fields` (не больше 4:
    /// первые два — любые `u64`, до 10 байт LEB128, остальные — из `u32`,
    /// до 5 байт; тело ≤ 30 байт) — мимо `scratch`: тело собирается на
    /// стеке (32 байта — копирование двумя словами SSE) и дописывается
    /// копированием постоянной длины, лишний хвост отрезается (без вызова
    /// `memcpy` на каждую запись — горячий путь перекодирования: зоны,
    /// кадры, блокировки). Байты те же, что у `emit`. Всё — в одном теле
    /// с локальными массивом и счётчиком: вынос сборки в структуру или
    /// функцию со счётчиком по ссылке замедлял перекодирование зон на
    /// четверть (`transcode_1m_records`, 150 → 117 млн записей/с).
    #[inline(always)]
    fn emit_small<const N: usize>(&mut self, kind: u8, fields: [u64; N]) {
        const { assert!(N <= 4) };
        let mut rec = [0u8; 32];
        let mut n = 2;
        for mut v in fields {
            while v >= 0x80 {
                rec[n] = (v as u8) | 0x80;
                n += 1;
                v >>= 7;
            }
            rec[n] = v as u8;
            n += 1;
        }
        rec[0] = kind;
        rec[1] = (n - 2) as u8;
        let at = self.buf.len();
        self.buf.extend_from_slice(&rec);
        self.buf.truncate(at + n);
        self.meta.records = self.meta.records.saturating_add(1);
    }

    /// Запись `kind` из полей-varint `f` (не больше 12, тело ≤ 120 байт,
    /// длина — один байт LEB128) — как [`BlockWriter::emit_small`], для
    /// записей памяти с необязательным хвостом.
    #[inline(always)]
    fn emit_fields(&mut self, kind: u8, f: &Fields) {
        let mut rec = [0u8; 128];
        let mut n = 2;
        for &field in &f.v[..f.n] {
            let mut v = field;
            while v >= 0x80 {
                rec[n] = (v as u8) | 0x80;
                n += 1;
                v >>= 7;
            }
            rec[n] = v as u8;
            n += 1;
        }
        rec[0] = kind;
        rec[1] = (n - 2) as u8;
        let at = self.buf.len();
        self.buf.extend_from_slice(&rec);
        self.buf.truncate(at + n);
        self.meta.records = self.meta.records.saturating_add(1);
    }

    #[inline]
    fn emit(&mut self, kind: u8) {
        self.buf.push(kind);
        put_varint(&mut self.buf, self.scratch.len() as u64);
        self.buf.extend_from_slice(&self.scratch);
        self.scratch.clear();
        self.meta.records = self.meta.records.saturating_add(1);
    }

    /// `ZoneBegin`.
    #[inline]
    pub fn zone_begin(&mut self, tick: u64, callsite: LocationId) {
        let delta = self.delta(tick);
        self.emit_small(kind::ZONE_BEGIN, [delta, u64::from(callsite.raw())]);
    }

    /// `ZoneBeginEx` с текстом.
    pub fn zone_begin_text(&mut self, tick: u64, callsite: LocationId, text: &str) {
        self.zone_begin_ex(tick, callsite, Some(text), None, None);
    }

    /// `ZoneBeginEx`: текст, число, цвет `0xRRGGBB` — что есть. Без всего —
    /// обычный `ZoneBegin`.
    pub fn zone_begin_ex(
        &mut self,
        tick: u64,
        callsite: LocationId,
        text: Option<&str>,
        value: Option<ZoneValue>,
        color: Option<u32>,
    ) {
        self.zone_begin_stacked(tick, callsite, text, value, color, 0);
    }

    /// `ZoneBeginEx` со стеком вызовов (`callstack` — id `DefCallstack`,
    /// 0 — без стека; флаг бит 3, поле — последним). Без всего — обычный
    /// `ZoneBegin`.
    pub fn zone_begin_stacked(
        &mut self,
        tick: u64,
        callsite: LocationId,
        text: Option<&str>,
        value: Option<ZoneValue>,
        color: Option<u32>,
        callstack: u32,
    ) {
        if text.is_none() && value.is_none() && color.is_none() && callstack == 0 {
            self.zone_begin(tick, callsite);
            return;
        }
        self.dt(tick);
        put_varint(&mut self.scratch, u64::from(callsite.raw()));
        let flags = if text.is_some() { zone_flags::TEXT } else { 0 }
            | if value.is_some() {
                zone_flags::VALUE
            } else {
                0
            }
            | if color.is_some() {
                zone_flags::COLOR
            } else {
                0
            }
            | if callstack != 0 {
                zone_flags::CALLSTACK
            } else {
                0
            };
        put_varint(&mut self.scratch, flags);
        if let Some(text) = text {
            put_str(&mut self.scratch, text);
        }
        if let Some(value) = value {
            value.put(&mut self.scratch);
        }
        if color.is_some() {
            self.scratch
                .extend_from_slice(&wire_color(color).to_le_bytes());
        }
        if callstack != 0 {
            put_varint(&mut self.scratch, u64::from(callstack));
        }
        self.emit(kind::ZONE_BEGIN_EX);
    }

    /// Native-запись со статусом аргумента; валидируется до изменения тиков/буфера.
    ///
    /// # Errors
    ///
    /// Противоречивый статус и аргумент: запись и временная цепочка не изменяются.
    #[allow(clippy::too_many_arguments)]
    pub fn zone_begin_stacked_status(
        &mut self,
        tick: u64,
        callsite: LocationId,
        text: Option<&str>,
        value: Option<ZoneValue>,
        color: Option<u32>,
        callstack: u32,
        status: TextStatus,
    ) -> Result<(), FormatError> {
        status.validate(text, false)?;
        if status == TextStatus::Available {
            self.zone_begin_stacked(tick, callsite, text, value, color, callstack);
            return Ok(());
        }
        if text.is_none()
            && value.is_none()
            && color.is_none()
            && callstack == 0
            && status == TextStatus::Available
        {
            self.zone_begin(tick, callsite);
            return Ok(());
        }
        self.dt(tick);
        put_varint(&mut self.scratch, u64::from(callsite.raw()));
        let flags = if text.is_some() { zone_flags::TEXT } else { 0 }
            | if value.is_some() {
                zone_flags::VALUE
            } else {
                0
            }
            | if color.is_some() {
                zone_flags::COLOR
            } else {
                0
            }
            | if callstack != 0 {
                zone_flags::CALLSTACK
            } else {
                0
            };
        put_varint(&mut self.scratch, flags);
        if let Some(text) = text {
            put_str(&mut self.scratch, text);
        }
        if let Some(value) = value {
            value.put(&mut self.scratch);
        }
        if color.is_some() {
            self.scratch
                .extend_from_slice(&wire_color(color).to_le_bytes());
        }
        if callstack != 0 {
            put_varint(&mut self.scratch, u64::from(callstack));
        }
        put_varint(&mut self.scratch, status as u64);
        self.emit(kind::ZONE_BEGIN_EX);
        Ok(())
    }

    /// `ZoneEnd`; `unterminated` — конец синтезирован (гард забыт).
    #[inline]
    pub fn zone_end(&mut self, tick: u64, unterminated: bool) {
        let delta = self.delta(tick);
        if unterminated {
            self.emit_small(kind::ZONE_END, [delta, 1]);
        } else {
            self.emit_small(kind::ZONE_END, [delta]);
        }
    }

    /// `ZoneText`.
    pub fn zone_text(&mut self, text: &str) {
        put_str(&mut self.scratch, text);
        self.emit(kind::ZONE_TEXT);
    }

    /// `ZoneValue`.
    pub fn zone_value(&mut self, value: ZoneValue) {
        value.put(&mut self.scratch);
        self.emit(kind::ZONE_VALUE);
    }

    /// `ZoneColor` (`0xRRGGBB`).
    pub fn zone_color(&mut self, rgb: u32) {
        self.scratch
            .extend_from_slice(&wire_color(Some(rgb)).to_le_bytes());
        self.emit(kind::ZONE_COLOR);
    }

    fn frame_event(&mut self, kind: u8, event: FrameEvent, tick: u64, frame_set: LocationId) {
        let delta = self.delta(tick);
        self.emit_small(kind, [delta, u64::from(frame_set.raw())]);
        self.meta.frames.push(BlockFrame {
            event,
            frame_set: frame_set.raw(),
            tick,
        });
    }

    /// `LockWait` / `LockObtain` / `LockRelease` / `LockMark` экземпляра
    /// `instance` блокировки `lock`.
    pub fn lock(&mut self, op: LockOp, tick: u64, lock: LocationId, instance: u32) {
        let delta = self.delta(tick);
        let (lock, instance) = (u64::from(lock.raw()), u64::from(instance));
        match op {
            LockOp::Obtain { shared: true } => {
                self.emit_small(op.kind(), [delta, lock, instance, 1]);
            }
            LockOp::Mark { site } => {
                self.emit_small(op.kind(), [delta, lock, instance, u64::from(site.raw())]);
            }
            LockOp::Wait | LockOp::Obtain { shared: false } | LockOp::Release => {
                self.emit_small(op.kind(), [delta, lock, instance]);
            }
        }
    }

    /// `LockWait` со стеком места ожидания (`callstack` — id
    /// `DefCallstack`; 0 — без стека, поле не пишется).
    pub fn lock_wait(&mut self, tick: u64, lock: LocationId, instance: u32, callstack: u32) {
        let delta = self.delta(tick);
        let (lock, instance) = (u64::from(lock.raw()), u64::from(instance));
        if callstack == 0 {
            self.emit_small(kind::LOCK_WAIT, [delta, lock, instance]);
        } else {
            self.emit_small(
                kind::LOCK_WAIT,
                [delta, lock, instance, u64::from(callstack)],
            );
        }
    }

    /// `LockRelease` с флагом «конец потерян» (бит 0): удержание закрыто
    /// не отпусканием, а потерей событий или выходом потока
    /// (`LockHold::lost_end`). Для сохранения истории; читатель без
    /// поддержки флага видит обычное «отпущена» в тот же момент.
    pub fn lock_release_lost(&mut self, tick: u64, lock: LocationId, instance: u32) {
        self.dt(tick);
        put_varint(&mut self.scratch, u64::from(lock.raw()));
        put_varint(&mut self.scratch, u64::from(instance));
        put_varint(&mut self.scratch, 1);
        self.emit(kind::LOCK_RELEASE);
    }

    /// `FrameMark`.
    pub fn frame_mark(&mut self, tick: u64, frame_set: LocationId) {
        self.frame_event(kind::FRAME_MARK, FrameEvent::Mark, tick, frame_set);
    }

    /// `FrameStart` (разрывный кадр).
    pub fn frame_start(&mut self, tick: u64, frame_set: LocationId) {
        self.frame_event(kind::FRAME_START, FrameEvent::Start, tick, frame_set);
    }

    /// `FrameEnd` (разрывный кадр).
    pub fn frame_end(&mut self, tick: u64, frame_set: LocationId) {
        self.frame_event(kind::FRAME_END, FrameEvent::End, tick, frame_set);
    }

    /// `Plot`; `counter` — значение есть прирост монотонного счётчика.
    pub fn plot(&mut self, tick: u64, plot: LocationId, value: f64, counter: bool) {
        // Поле значения — 8 байт LE, не varint: мимо `emit_small`, тем же
        // приёмом (тело ≤ 24 байт на стеке, одно копирование).
        let delta = self.delta(tick);
        let mut rec = [0u8; 32];
        let mut n = 2;
        for mut v in [delta, u64::from(plot.raw())] {
            while v >= 0x80 {
                rec[n] = (v as u8) | 0x80;
                n += 1;
                v >>= 7;
            }
            rec[n] = v as u8;
            n += 1;
        }
        rec[n..n + 8].copy_from_slice(&value.to_bits().to_le_bytes());
        n += 8;
        if counter {
            rec[n] = 1;
            n += 1;
        }
        rec[0] = kind::PLOT;
        rec[1] = (n - 2) as u8;
        let at = self.buf.len();
        self.buf.extend_from_slice(&rec);
        self.buf.truncate(at + n);
        self.meta.records = self.meta.records.saturating_add(1);
    }

    /// `Message`: уровень, цвет `0xRRGGBB`, колсайт, текст.
    pub fn message(
        &mut self,
        tick: u64,
        level: Level,
        color: Option<u32>,
        callsite: LocationId,
        text: &str,
    ) {
        self.message_stacked(tick, level, color, callsite, text, 0);
    }

    /// `Message` со стеком вызовов (`callstack` — id `DefCallstack`, 0 —
    /// без стека).
    pub fn message_stacked(
        &mut self,
        tick: u64,
        level: Level,
        color: Option<u32>,
        callsite: LocationId,
        text: &str,
        callstack: u32,
    ) {
        self.dt(tick);
        self.scratch.push(level as u8);
        self.scratch
            .extend_from_slice(&wire_color(color).to_le_bytes());
        put_str(&mut self.scratch, text);
        put_varint(&mut self.scratch, u64::from(callstack));
        put_varint(&mut self.scratch, u64::from(callsite.raw()));
        self.emit(kind::MESSAGE);
    }

    /// Native-сообщение со статусом; старые optional stack/callsite всегда перед хвостом.
    ///
    /// # Errors
    ///
    /// Противоречивый статус и аргумент: запись и временная цепочка не изменяются.
    #[allow(clippy::too_many_arguments)]
    pub fn message_stacked_status(
        &mut self,
        tick: u64,
        level: Level,
        color: Option<u32>,
        callsite: LocationId,
        text: &str,
        callstack: u32,
        status: TextStatus,
    ) -> Result<(), FormatError> {
        status.validate(Some(text), true)?;
        if status == TextStatus::Available {
            self.message_stacked(tick, level, color, callsite, text, callstack);
            return Ok(());
        }
        self.dt(tick);
        self.scratch.push(level as u8);
        self.scratch
            .extend_from_slice(&wire_color(color).to_le_bytes());
        put_str(&mut self.scratch, text);
        put_varint(&mut self.scratch, u64::from(callstack));
        put_varint(&mut self.scratch, u64::from(callsite.raw()));
        put_varint(&mut self.scratch, status as u64);
        self.emit(kind::MESSAGE);
        Ok(())
    }

    /// `Annotation`: интервал `[tick, end_tick]`, цвет, текст.
    pub fn annotation(&mut self, tick: u64, end_tick: u64, color: Option<u32>, text: &str) {
        self.dt(tick);
        put_varint(&mut self.scratch, end_tick.saturating_sub(tick));
        self.scratch
            .extend_from_slice(&wire_color(color).to_le_bytes());
        put_str(&mut self.scratch, text);
        self.emit(kind::ANNOTATION);
    }

    /// `Gap`: поток терял события `[from_tick, to_tick]`.
    pub fn gap(
        &mut self,
        stream_id: u32,
        from_tick: u64,
        to_tick: u64,
        events: u64,
        open_depth: u16,
    ) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        self.scratch.extend_from_slice(&from_tick.to_le_bytes());
        self.scratch.extend_from_slice(&to_tick.to_le_bytes());
        put_varint(&mut self.scratch, events);
        put_varint(&mut self.scratch, 0);
        put_varint(&mut self.scratch, gap_reason::BUFFER_FULL);
        put_varint(&mut self.scratch, u64::from(open_depth));
        self.emit(kind::GAP);
    }

    /// `ThreadExit`.
    pub fn thread_exit(&mut self, stream_id: u32) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        self.emit(kind::THREAD_EXIT);
    }

    /// `DropReport`.
    pub fn drop_report(&mut self, stream_id: u32, total: u64) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        put_varint(&mut self.scratch, total);
        self.emit(kind::DROP_REPORT);
    }

    /// `DefCallsite` (роль — [`Location::role`]).
    pub fn def_callsite(&mut self, id: LocationId, loc: &Location) {
        put_varint(&mut self.scratch, u64::from(id.raw()));
        put_str(&mut self.scratch, &loc.name);
        put_str(&mut self.scratch, &loc.function);
        put_str(&mut self.scratch, &loc.file);
        put_varint(&mut self.scratch, u64::from(loc.line));
        self.scratch
            .extend_from_slice(&wire_color(loc.color).to_le_bytes());
        self.scratch.push(loc.role as u8);
        put_str(&mut self.scratch, &loc.category);
        self.emit(kind::DEF_CALLSITE);
    }

    /// `DefThread`.
    pub fn def_thread(&mut self, stream_id: u32, os_tid: u64, name: &str) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        put_varint(&mut self.scratch, os_tid);
        put_str(&mut self.scratch, name);
        put_str(&mut self.scratch, ""); // group
        put_varint(&mut self.scratch, 0); // sort_hint
        self.scratch.push(0); // is_fiber
        self.emit(kind::DEF_THREAD);
    }

    /// `ThreadRename`.
    pub fn thread_rename(&mut self, stream_id: u32, name: &str) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        put_str(&mut self.scratch, name);
        self.emit(kind::THREAD_RENAME);
    }

    /// `DefPlot`.
    pub fn def_plot(&mut self, id: LocationId, def: &PlotDef) {
        put_varint(&mut self.scratch, u64::from(id.raw()));
        self.scratch.push(def.format as u8);
        self.scratch.push(def.style as u8);
        self.scratch
            .extend_from_slice(&wire_color(def.color).to_le_bytes());
        self.scratch.push(u8::from(def.integer));
        self.emit(kind::DEF_PLOT);
    }

    /// `AppInfo`.
    pub fn app_info(&mut self, text: &str) {
        put_str(&mut self.scratch, text);
        self.emit(kind::APP_INFO);
    }

    /// `CaptureIntegrity`: абсолютные итоги уже записанного префикса.
    /// Не двигает цепочку времени. Писатель файла ставит запись после событий.
    pub fn capture_integrity(&mut self, totals: SavedIntegrity) {
        for value in [
            totals.dropped_events,
            totals.orphan_zones,
            totals.unmatched_ends,
            totals.malformed_records,
            totals.lost_blocks,
            totals.transport_dropped_blocks,
            totals.text_storage_losses,
        ] {
            put_varint(&mut self.scratch, value);
        }
        self.emit(kind::CAPTURE_INTEGRITY);
    }

    /// `SavedHistory`: начало сохранённой истории. `cut` — она сама
    /// загружена из повреждённого файла; `since_tick` — кончившееся раньше
    /// из неё удалено (0 — ничего).
    pub fn saved_history(&mut self, cut: bool, since_tick: u64) {
        put_varint(&mut self.scratch, u64::from(cut));
        put_varint(&mut self.scratch, since_tick);
        self.emit(kind::SAVED_HISTORY);
    }

    /// `LockLosses`: промежутки потерь потока, тики. Больше
    /// [`LOST_SPANS_PER_RECORD`] — делить на записи.
    pub fn lock_losses(&mut self, stream_id: u32, spans: impl IntoIterator<Item = (u64, u64)>) {
        put_varint(&mut self.scratch, u64::from(stream_id));
        for (from, to) in spans {
            self.scratch.extend_from_slice(&from.to_le_bytes());
            self.scratch.extend_from_slice(&to.to_le_bytes());
        }
        self.emit(kind::LOCK_LOSSES);
    }

    /// `ClockCalib`: пара «тик часов — монотонное время ОС, нс от эпохи
    /// процесса».
    pub fn clock_calib(&mut self, tick: u64, os_ns: u64) {
        self.scratch.extend_from_slice(&tick.to_le_bytes());
        self.scratch.extend_from_slice(&os_ns.to_le_bytes());
        self.emit(kind::CLOCK_CALIB);
    }

    /// Сырая запись расширения (`kind` из диапазона расширений).
    pub fn raw(&mut self, kind: u8, payload: &[u8]) {
        self.scratch.extend_from_slice(payload);
        self.emit(kind);
    }

    /// Сырая запись со временем: `dt`, затем `payload`.
    ///
    /// Вид ядра (`0x01–0x3F`, будущий) двигает цепочку времени, как любая
    /// запись ядра. Вид расширения ([`kind::is_extension`]) — нет (SPEC
    /// §3.1): `dt` от последней записи ядра, следующая запись ядра считает
    /// дельту от неё же, так что читатель, пропускающий незнакомый вид,
    /// времён не теряет. Диапазон тиков в [`BlockMeta`] ведут записи со
    /// временем, которые знает читатель этой версии (ядро и учёт памяти);
    /// тик чужого расширения туда не попадает.
    pub fn raw_timed(&mut self, kind: u8, tick: u64, payload: &[u8]) {
        if kind::is_extension(kind) {
            self.ext_dt(tick, kind::is_memory(kind));
        } else {
            // Будущий вид ядра: читатель этой версии видит его как
            // неизвестный (без тика) — в диапазон блока тик не входит.
            let meta = (self.has_base, self.meta.last_tick);
            self.dt(tick);
            if meta.0 {
                self.meta.last_tick = meta.1;
            }
        }
        self.scratch.extend_from_slice(payload);
        self.emit(kind);
    }

    /// `dt` записи расширения: от текущего тика цепочки, цепочку не
    /// двигает (первая запись блока задаёт `base_tick`). `known` —
    /// читатель этой версии знает вид и учитывает его тик в [`BlockMeta`].
    #[inline]
    fn ext_dt(&mut self, tick: u64, known: bool) {
        let delta = self.ext_delta(tick, known);
        put_varint(&mut self.scratch, delta);
    }

    /// Дельта тика записи расширения (zigzag): база блока — как у
    /// [`BlockWriter::delta`], но тик прошлой записи ядра не сдвигается.
    #[inline]
    fn ext_delta(&mut self, tick: u64, known: bool) -> u64 {
        if !self.has_base {
            self.has_base = true;
            if let Some(base) = self.buf.get_mut(self.base_at..self.base_at + 8) {
                base.copy_from_slice(&tick.to_le_bytes());
            }
            self.last_tick = tick;
            self.meta.first_tick = tick;
            self.meta.last_tick = tick;
        }
        let delta = tick.wrapping_sub(self.last_tick) as i64;
        if known {
            self.meta.last_tick = tick;
        }
        zigzag(delta)
    }

    /// `MemAlloc` (SPEC §3.4): необязательные поля пишутся, только если
    /// отличаются от умолчаний (вес = размер, пространство — куча).
    pub fn mem_alloc(&mut self, tick: u64, a: &AllocRecord) {
        let delta = self.ext_delta(tick, true);
        // До 10 полей по 10 байт — тело ≤ 100 байт.
        let mut f = Fields::new([
            delta,
            a.ptr,
            a.size,
            a.align,
            u64::from(a.pool),
            u64::from(a.callstack),
        ]);
        f.mem_tail(
            a.weight,
            a.size,
            &[u64::from(a.space), u64::from(a.zone), u64::from(a.thread)],
        );
        self.emit_fields(kind::MEM_ALLOC, &f);
    }

    /// `MemFree` блока `ptr` пространства `space` (0 — куча); `zone` —
    /// колсайт зоны, заданный явно (0 — самая внутренняя открытая зона
    /// потока записи).
    pub fn mem_free(&mut self, tick: u64, ptr: u64, space: u32, zone: u32) {
        let delta = self.ext_delta(tick, true);
        if zone != 0 {
            self.emit_small(
                kind::MEM_FREE,
                [delta, ptr, u64::from(space), u64::from(zone)],
            );
        } else if space != 0 {
            self.emit_small(kind::MEM_FREE, [delta, ptr, u64::from(space)]);
        } else {
            self.emit_small(kind::MEM_FREE, [delta, ptr]);
        }
    }

    /// `MemRealloc`: освобождение `r.free_tick`, выделение — `tick`.
    pub fn mem_realloc(&mut self, tick: u64, rec: &ReallocRecord) {
        let delta = self.ext_delta(tick, true);
        // До 11 полей по 10 байт — тело ≤ 110 байт.
        let mut f = Fields::new([
            delta,
            rec.old_ptr,
            rec.new_ptr,
            rec.new_size,
            rec.align,
            u64::from(rec.pool),
            u64::from(rec.callstack),
            tick.saturating_sub(rec.free_tick),
        ]);
        f.mem_tail(
            rec.weight,
            rec.new_size,
            &[u64::from(rec.space), u64::from(rec.zone)],
        );
        self.emit_fields(kind::MEM_REALLOC, &f);
    }

    /// `MemSampleMark`: учёт памяти (пере)запущен в `tick` с шагом
    /// семплинга `sample_bytes` (0 — каждое выделение).
    pub fn mem_sample_mark(&mut self, tick: u64, sample_bytes: u64) {
        self.ext_dt(tick, true);
        put_varint(&mut self.scratch, sample_bytes);
        self.emit(kind::MEM_SAMPLE_MARK);
    }

    /// `MemLoss`: из блока убраны `events` записей учёта памяти; `tick` —
    /// конец убранного.
    pub fn mem_loss(&mut self, tick: u64, events: u64) {
        self.ext_dt(tick, true);
        put_varint(&mut self.scratch, events);
        self.emit(kind::MEM_LOSS);
    }

    /// `DefModule`: модуль `id` образа процесса `[base, base + size)`,
    /// идентичность сборки не известна (без хвоста — байт в байт как до
    /// поля идентичности).
    pub fn def_module(&mut self, id: u32, base: u64, size: u64, path: &str) {
        self.def_module_with(id, base, size, path, &ModuleIdentity::Unknown);
    }

    /// `DefModule` с идентичностью сборки (необязательное хвостовое поле,
    /// PROTOCOL §3.5; [`ModuleIdentity::Unknown`] — без хвоста).
    pub fn def_module_with(
        &mut self,
        id: u32,
        base: u64,
        size: u64,
        path: &str,
        identity: &ModuleIdentity,
    ) {
        put_varint(&mut self.scratch, u64::from(id));
        self.scratch.extend_from_slice(&base.to_le_bytes());
        put_varint(&mut self.scratch, size);
        put_str(&mut self.scratch, path);
        identity.put(&mut self.scratch);
        self.emit(kind::DEF_MODULE);
    }

    /// `DefCallstack`: стек `id` — адреса от места события наружу.
    pub fn def_callstack(&mut self, id: u32, frames: &[u64]) {
        put_varint(&mut self.scratch, u64::from(id));
        put_varint(&mut self.scratch, frames.len() as u64);
        for &f in frames {
            put_varint(&mut self.scratch, f);
        }
        self.emit(kind::DEF_CALLSTACK);
    }
}

// ── Блок: чтение ────────────────────────────────────────────────────────

/// `callstack_id` — последнее необязательное поле записи (`ZoneBeginEx`
/// с флагом `callstack`, `LockWait`; PROTOCOL §3.6 п. 3): нет байтов,
/// оборванный или слишком длинный varint, значение больше `u32` — 0
/// («без стека»), запись не теряется.
fn tail_callstack(c: &mut Cursor<'_>) -> u32 {
    c.opt_varint()
        .ok()
        .flatten()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

/// Необязательное поле-id в конце payload (нет — 0).
fn opt_u32(c: &mut Cursor<'_>) -> Result<u32, FormatError> {
    match c.opt_varint()? {
        Some(v) => u32::try_from(v).map_err(|_| FormatError::Malformed("id больше u32")),
        None => Ok(0),
    }
}

/// Заголовок блока.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    /// Поток: 0 — системный, иначе id потока ОС.
    pub stream_id: u32,
    /// Номер блока в потоке (без пропусков).
    pub seq: u64,
    /// Тик, от которого считаются дельты.
    pub base_tick: u64,
    /// Событий потеряно перед этим блоком.
    pub dropped_before: u64,
}

/// Доступность текста события; пустая строка Available — известный пустой текст.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TextStatus {
    /// Текст полностью доступен (у зоны None отдельно означает отсутствие аргумента).
    #[default]
    Available = 0,
    /// Непустой текст не удалось сохранить; событие и стек остаются.
    Unavailable = 1,
    /// Сохранился прежний аргумент зоны, дописывание отказано.
    Incomplete = 2,
}
impl TextStatus {
    fn read(c: &mut Cursor<'_>) -> Result<Self, FormatError> {
        match c.opt_varint()?.unwrap_or(0) {
            0 => Ok(Self::Available),
            1 => Ok(Self::Unavailable),
            2 => Ok(Self::Incomplete),
            _ => Err(FormatError::Malformed("статус текста")),
        }
    }
    fn validate(self, text: Option<&str>, message: bool) -> Result<(), FormatError> {
        if (self == Self::Unavailable && text.is_some_and(|t| !t.is_empty()))
            || (self == Self::Incomplete && (message || text.is_none()))
        {
            return Err(FormatError::Malformed("статус противоречит тексту"));
        }
        Ok(())
    }
}

/// Промежутков в одной записи [`Record::LockLosses`] (2 КиБ).
pub const LOST_SPANS_PER_RECORD: usize = 128;

/// Промежутки записи [`Record::LockLosses`], тики.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LostSpans<'a>(&'a [u8]);

impl LostSpans<'_> {
    /// `(от, до)` по порядку записи.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> {
        let (spans, _) = self.0.as_chunks::<16>();
        spans.iter().map(|b| {
            let both = u128::from_le_bytes(*b);
            (both as u64, (both >> 64) as u64)
        })
    }
}

/// Разобранная запись.
#[derive(Clone, Debug, PartialEq)]
pub enum Record<'a> {
    /// Начало зоны (`ZoneBegin` / `ZoneBeginEx`).
    ZoneBegin {
        /// Тики.
        tick: u64,
        /// Колсайт.
        callsite: LocationId,
        /// Текст.
        text: Option<&'a str>,
        /// Статус аргумента из необязательного native-хвоста.
        text_status: TextStatus,
        /// Число.
        value: Option<ZoneValue>,
        /// Цвет `0xRRGGBB`.
        color: Option<u32>,
        /// Id стека вызовов (`DefCallstack`; 0 — без стека).
        callstack: u32,
    },
    /// Конец зоны.
    ZoneEnd {
        /// Тики.
        tick: u64,
        /// Конец синтезирован (зона не завершилась сама).
        unterminated: bool,
    },
    /// Текст к открытой зоне (дописывается через перевод строки).
    ZoneText {
        /// Текст.
        text: &'a str,
    },
    /// Число к открытой зоне.
    ZoneValue {
        /// Значение.
        value: ZoneValue,
    },
    /// Цвет открытой зоны.
    ZoneColor {
        /// `0xRRGGBB`.
        color: u32,
    },
    /// Отметка кадра.
    FrameMark {
        /// Тики.
        tick: u64,
        /// Набор.
        frame_set: LocationId,
    },
    /// Поток ждёт блокировку.
    LockWait {
        /// Тики.
        tick: u64,
        /// Колсайт создания блокировки (имя).
        lock: LocationId,
        /// Экземпляр.
        instance: u32,
        /// Id стека места ожидания (`DefCallstack`; 0 — без стека).
        callstack: u32,
    },
    /// Блокировка захвачена.
    LockObtain {
        /// Тики.
        tick: u64,
        /// Колсайт создания блокировки.
        lock: LocationId,
        /// Экземпляр.
        instance: u32,
        /// Разделяемо (`RwLock::read`).
        shared: bool,
    },
    /// Блокировка отпущена.
    LockRelease {
        /// Тики.
        tick: u64,
        /// Колсайт создания блокировки.
        lock: LocationId,
        /// Экземпляр.
        instance: u32,
        /// Конец потерян (флаг бит 0): удержание закрыто последним
        /// известным моментом потока, а не отпусканием.
        lost_end: bool,
    },
    /// Место захвата (при конкуренции).
    LockMark {
        /// Тики.
        tick: u64,
        /// Колсайт создания блокировки.
        lock: LocationId,
        /// Экземпляр.
        instance: u32,
        /// Колсайт места захвата.
        site: LocationId,
    },
    /// Начало разрывного кадра.
    FrameStart {
        /// Тики.
        tick: u64,
        /// Набор.
        frame_set: LocationId,
    },
    /// Конец разрывного кадра.
    FrameEnd {
        /// Тики.
        tick: u64,
        /// Набор.
        frame_set: LocationId,
    },
    /// Отсчёт графика/счётчика.
    Plot {
        /// Тики.
        tick: u64,
        /// Ряд.
        plot: LocationId,
        /// Значение.
        value: f64,
        /// Прирост монотонного счётчика.
        counter: bool,
    },
    /// Сообщение.
    Message {
        /// Тики.
        tick: u64,
        /// Уровень.
        level: Level,
        /// Цвет `0xRRGGBB`.
        color: Option<u32>,
        /// Текст.
        text: &'a str,
        /// Статус текста; Incomplete для сообщения недопустим.
        text_status: TextStatus,
        /// Id стека вызовов (0 — нет; `DefCallstack`, Фаза 5).
        callstack: u64,
        /// Колсайт.
        callsite: LocationId,
    },
    /// Программная аннотация интервала.
    Annotation {
        /// Начало, тики.
        tick: u64,
        /// Конец, тики.
        end_tick: u64,
        /// Цвет `0xRRGGBB`.
        color: Option<u32>,
        /// Текст.
        text: &'a str,
    },
    /// Определение колсайта (роль — в [`Location::role`]).
    DefCallsite {
        /// Id.
        id: LocationId,
        /// Колсайт.
        location: Location,
    },
    /// Определение потока.
    DefThread {
        /// Поток.
        stream_id: u32,
        /// Id потока ОС.
        os_tid: u64,
        /// Имя.
        name: &'a str,
        /// Группа (пусто — нет).
        group: &'a str,
        /// Подсказка порядка лейн.
        sort_hint: i64,
        /// Волокно (async-задача), а не поток ОС.
        is_fiber: bool,
    },
    /// Переименование потока.
    ThreadRename {
        /// Поток.
        stream_id: u32,
        /// Имя.
        name: &'a str,
    },
    /// Оформление графика.
    DefPlot {
        /// Ряд (колсайт).
        id: LocationId,
        /// Оформление.
        def: PlotDef,
    },
    /// Сведения о приложении.
    AppInfo {
        /// Текст.
        text: &'a str,
    },
    /// Итоги целостности сохранённого префикса (без времени).
    CaptureIntegrity {
        /// Абсолютные значения; повторное применение не удваивает их.
        totals: SavedIntegrity,
    },
    /// Дальше — сохранённая история, поток за потоком, до футера (без
    /// времени).
    SavedHistory {
        /// История сама загружена из повреждённого файла.
        cut: bool,
        /// Кончившееся раньше этого тика из истории удалено (0 — ничего).
        since_tick: u64,
    },
    /// Где потеряны события блокировок сохранённой истории (без времени).
    LockLosses {
        /// Поток; 0 — чьи, неизвестно.
        stream_id: u32,
        /// Промежутки.
        spans: LostSpans<'a>,
    },
    /// Калибровочная пара часов.
    ClockCalib {
        /// Тик часов.
        tick: u64,
        /// Монотонное время ОС, нс от эпохи процесса.
        os_ns: u64,
    },
    /// Потеря событий.
    Gap {
        /// Поток.
        stream_id: u32,
        /// Первая потеря.
        from_tick: u64,
        /// Возобновление.
        to_tick: u64,
        /// Потеряно событий.
        events: u64,
        /// Причина ([`gap_reason`]).
        reason: u64,
        /// Открытых зон у производителя при возобновлении.
        open_depth: Option<u16>,
    },
    /// Итог потерь потока.
    DropReport {
        /// Поток.
        stream_id: u32,
        /// Всего потеряно.
        total: u64,
    },
    /// Поток завершился.
    ThreadExit {
        /// Поток.
        stream_id: u32,
    },
    /// Выделение памяти (`MemAlloc`).
    MemAlloc {
        /// Тики.
        tick: u64,
        /// Поля записи (вес уже подставлен: 0 в потоке → размер).
        alloc: AllocRecord,
    },
    /// Освобождение (`MemFree`).
    MemFree {
        /// Тики.
        tick: u64,
        /// Адрес.
        ptr: u64,
        /// Адресное пространство (0 — куча).
        space: u32,
        /// Колсайт зоны, заданный явно (0 — открытая зона потока).
        zone: u32,
    },
    /// Перевыделение (`MemRealloc`): освобождение в `realloc.free_tick`,
    /// выделение — в `tick`.
    MemRealloc {
        /// Тики выделения нового блока.
        tick: u64,
        /// Поля записи (вес подставлен).
        realloc: ReallocRecord,
    },
    /// Учёт памяти (пере)запущен (`MemSampleMark`).
    MemSampleMark {
        /// Тики.
        tick: u64,
        /// Средний шаг семплинга, байт (0 — каждое выделение).
        sample_bytes: u64,
    },
    /// Из блока убраны записи учёта памяти (`MemLoss`, прореживание
    /// бэклога): касается только памяти.
    MemLoss {
        /// Тики: конец убранного.
        tick: u64,
        /// Убрано записей.
        events: u64,
    },
    /// Модуль образа процесса (`DefModule`).
    DefModule {
        /// Id модуля.
        id: u32,
        /// Адрес загрузки.
        base: u64,
        /// Размер образа, байт.
        size: u64,
        /// Путь к файлу.
        path: &'a str,
        /// Идентичность сборки (необязательный хвост; нет — `Unknown`).
        identity: ModuleIdentity,
    },
    /// Стек вызовов (`DefCallstack`).
    DefCallstack {
        /// Id стека.
        id: u32,
        /// Адреса.
        frames: CallstackFrames<'a>,
    },
    /// Неизвестный или зарезервированный вид — пропущен (вид ядра —
    /// прочитав его `dt`, [`kind::is_timed_core`]).
    Unknown {
        /// Вид.
        kind: u8,
        /// Payload.
        payload: &'a [u8],
    },
}

impl Record<'_> {
    /// Тик записи со временем.
    #[must_use]
    pub const fn tick(&self) -> Option<u64> {
        match *self {
            Self::ZoneBegin { tick, .. }
            | Self::ZoneEnd { tick, .. }
            | Self::FrameMark { tick, .. }
            | Self::LockWait { tick, .. }
            | Self::LockObtain { tick, .. }
            | Self::LockRelease { tick, .. }
            | Self::LockMark { tick, .. }
            | Self::FrameStart { tick, .. }
            | Self::FrameEnd { tick, .. }
            | Self::Plot { tick, .. }
            | Self::Message { tick, .. }
            | Self::Annotation { tick, .. }
            | Self::MemAlloc { tick, .. }
            | Self::MemFree { tick, .. }
            | Self::MemRealloc { tick, .. }
            | Self::MemSampleMark { tick, .. }
            | Self::MemLoss { tick, .. } => Some(tick),
            _ => None,
        }
    }
}

/// Абсолютные итоги целостности сохранённого префикса, не дельты.
/// Порядок полей в payload закреплён SPEC; будущий хвост пропускается.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedIntegrity {
    /// Потери событий производителя.
    pub dropped_events: u64,
    /// Зоны без собственного конца.
    pub orphan_zones: u64,
    /// Концы без начала.
    pub unmatched_ends: u64,
    /// Повреждённые записи/блоки/сегменты.
    pub malformed_records: u64,
    /// Разрывы номеров блоков.
    pub lost_blocks: u64,
    /// Явные отказы транспорта из-за перегрузки (не суммируются с seq-разрывами).
    pub transport_dropped_blocks: u64,
    /// Отказы хранения текста (не повреждение wire и не потеря producer-события).
    pub text_storage_losses: u64,
}

/// Читатель блока.
#[derive(Clone, Debug)]
pub struct BlockReader<'a> {
    header: BlockHeader,
    cur: Cursor<'a>,
    tick: u64,
    failed: bool,
    /// Поток minor < 2: виды `0x80–0x83` — чужие расширения
    /// ([`BlockReader::with_minor`]).
    legacy_ext: bool,
}

impl<'a> BlockReader<'a> {
    /// Разобрать заголовок блока.
    ///
    /// # Errors
    ///
    /// Обрыв заголовка.
    pub fn new(block: &'a [u8]) -> Result<Self, FormatError> {
        let mut cur = Cursor::new(block);
        let stream_id = cur.varint_u32()?;
        let seq = cur.varint()?;
        let base_tick = cur.u64_le()?;
        let dropped_before = cur.varint()?;
        Ok(Self {
            header: BlockHeader {
                stream_id,
                seq,
                base_tick,
                dropped_before,
            },
            cur,
            tick: base_tick,
            failed: false,
            legacy_ext: false,
        })
    }

    /// Читать блок потока версии `minor` (из [`StreamInfo`]; по умолчанию —
    /// [`FORMAT_MINOR`]). В потоке minor < 2 виды `0x80–0x83` — не учёт
    /// памяти, а пользовательские расширения
    /// (`Profiler::ext_record(kind, timed, …)` писал их и до minor 2):
    /// они читаются как [`Record::Unknown`] и пропускаются по `len`,
    /// цепочку `dt` не трогают — как читатель своей версии (правило
    /// SPEC §3.1 для расширений).
    #[must_use]
    pub const fn with_minor(mut self, minor: u16) -> Self {
        self.legacy_ext = minor < 2;
        self
    }

    /// Заголовок.
    #[inline]
    #[must_use]
    pub const fn header(&self) -> BlockHeader {
        self.header
    }

    /// Текущий тик цепочки времени (после прочитанных записей ядра).
    #[inline]
    pub(crate) const fn chain_tick(&self) -> u64 {
        self.tick
    }

    #[inline]
    fn time(&mut self, c: &mut Cursor<'_>) -> Result<u64, FormatError> {
        let dt = unzigzag(c.varint()?);
        self.tick = self.tick.wrapping_add(dt as u64);
        Ok(self.tick)
    }

    /// Время записи расширения: `dt` от текущего тика, цепочку не
    /// двигает (SPEC §3.1).
    #[inline]
    fn ext_time(&self, c: &mut Cursor<'_>) -> Result<u64, FormatError> {
        let dt = unzigzag(c.varint()?);
        Ok(self.tick.wrapping_add(dt as u64))
    }

    /// Хвост выделения `[weight], [space]` (вес 0 или нет — `size`).
    fn mem_tail(c: &mut Cursor<'_>, size: u64) -> Result<(u64, u32), FormatError> {
        let weight = match c.opt_varint()? {
            Some(w) if w != 0 => w,
            _ => size,
        };
        Ok((weight, opt_u32(c)?))
    }

    fn decode(&mut self, kind: u8, payload: &'a [u8]) -> Result<Record<'a>, FormatError> {
        if self.legacy_ext && kind::is_memory(kind) {
            return Ok(Record::Unknown { kind, payload });
        }
        let mut c = Cursor::new(payload);
        let id = |v: u64| LocationId::from_raw(u32::try_from(v).unwrap_or(0));
        Ok(match kind {
            kind::ZONE_BEGIN => Record::ZoneBegin {
                tick: self.time(&mut c)?,
                callsite: id(c.varint()?),
                text: None,
                text_status: TextStatus::Available,
                value: None,
                color: None,
                callstack: 0,
            },
            kind::ZONE_BEGIN_EX => {
                let tick = self.time(&mut c)?;
                let callsite = id(c.varint()?);
                let flags = c.varint()?;
                let text = if flags & zone_flags::TEXT != 0 {
                    Some(c.str()?)
                } else {
                    None
                };
                let value = if flags & zone_flags::VALUE != 0 {
                    Some(ZoneValue::read(&mut c)?)
                } else {
                    None
                };
                let color = if flags & zone_flags::COLOR != 0 {
                    color_of(c.u32_le()?)
                } else {
                    None
                };
                // Стек — последним полем: испорченный (нет байтов,
                // оборванный varint, больше u32) id — зона без стека, а не
                // потеря записи (PROTOCOL §3.6 п. 3).
                let (callstack, stack_tail_valid) = if flags & zone_flags::CALLSTACK != 0 {
                    match c.opt_varint() {
                        Ok(None) => (0, true),
                        Ok(Some(id)) => match u32::try_from(id) {
                            Ok(id) => (id, true),
                            Err(_) => (0, false),
                        },
                        Err(_) => (0, false),
                    }
                } else {
                    (0, true)
                };
                // Legacy-контракт: испорченный stack tail не теряет зону;
                // неоднозначный остаток тогда не интерпретируется как новый статус.
                let text_status = if stack_tail_valid {
                    TextStatus::read(&mut c)?
                } else {
                    TextStatus::Available
                };
                text_status.validate(text, false)?;
                Record::ZoneBegin {
                    tick,
                    callsite,
                    text,
                    text_status,
                    value,
                    color,
                    callstack,
                }
            }
            kind::ZONE_END => {
                let tick = self.time(&mut c)?;
                let flags = c.opt_varint()?.unwrap_or(0);
                Record::ZoneEnd {
                    tick,
                    unterminated: flags & 1 != 0,
                }
            }
            kind::ZONE_TEXT => Record::ZoneText { text: c.str()? },
            kind::ZONE_VALUE => Record::ZoneValue {
                value: ZoneValue::read(&mut c)?,
            },
            kind::ZONE_COLOR => Record::ZoneColor {
                color: c.u32_le()? & 0x00FF_FFFF,
            },
            kind::FRAME_MARK => Record::FrameMark {
                tick: self.time(&mut c)?,
                frame_set: id(c.varint()?),
            },
            kind::FRAME_START => Record::FrameStart {
                tick: self.time(&mut c)?,
                frame_set: id(c.varint()?),
            },
            kind::LOCK_WAIT => Record::LockWait {
                tick: self.time(&mut c)?,
                lock: id(c.varint()?),
                instance: c.varint_u32()?,
                callstack: tail_callstack(&mut c),
            },
            kind::LOCK_OBTAIN => Record::LockObtain {
                tick: self.time(&mut c)?,
                lock: id(c.varint()?),
                instance: c.varint_u32()?,
                shared: c.opt_varint()?.unwrap_or(0) & 1 != 0,
            },
            kind::LOCK_RELEASE => Record::LockRelease {
                tick: self.time(&mut c)?,
                lock: id(c.varint()?),
                instance: c.varint_u32()?,
                lost_end: c.opt_varint()?.unwrap_or(0) & 1 != 0,
            },
            kind::LOCK_MARK => Record::LockMark {
                tick: self.time(&mut c)?,
                lock: id(c.varint()?),
                instance: c.varint_u32()?,
                site: id(c.varint()?),
            },
            kind::FRAME_END => Record::FrameEnd {
                tick: self.time(&mut c)?,
                frame_set: id(c.varint()?),
            },
            kind::PLOT => {
                let tick = self.time(&mut c)?;
                let plot = id(c.varint()?);
                let value = f64::from_bits(c.u64_le()?);
                let counter = c.opt_varint()?.unwrap_or(0) & 1 != 0;
                Record::Plot {
                    tick,
                    plot,
                    value,
                    counter,
                }
            }
            kind::MESSAGE => {
                let tick = self.time(&mut c)?;
                let level = Level::from_u8(c.u8()?);
                let color = color_of(c.u32_le()?);
                let text = c.str()?;
                let callstack = c.opt_varint()?.unwrap_or(0);
                let callsite = id(c.opt_varint()?.unwrap_or(0));
                let text_status = TextStatus::read(&mut c)?;
                text_status.validate(Some(text), true)?;
                Record::Message {
                    tick,
                    level,
                    color,
                    text,
                    text_status,
                    callstack,
                    callsite,
                }
            }
            kind::ANNOTATION => {
                let tick = self.time(&mut c)?;
                let span = c.varint()?;
                let color = color_of(c.u32_le()?);
                let text = c.str()?;
                Record::Annotation {
                    tick,
                    end_tick: tick.saturating_add(span),
                    color,
                    text,
                }
            }
            kind::DEF_CALLSITE => {
                let lid = id(c.varint()?);
                let name = c.str()?.to_owned();
                let function = c.str()?.to_owned();
                let file = c.str()?.to_owned();
                let line = u32::try_from(c.varint()?).unwrap_or(0);
                let color = color_of(c.u32_le()?);
                let role = Role::from_u8(c.u8()?);
                let category = if c.has_more() {
                    c.str()?.to_owned()
                } else {
                    String::new()
                };
                Record::DefCallsite {
                    id: lid,
                    location: Location {
                        name: name.into(),
                        file: file.into(),
                        line,
                        function: function.into(),
                        category: category.into(),
                        color,
                        role,
                    },
                }
            }
            kind::DEF_THREAD => {
                let stream_id = c.varint_u32()?;
                let os_tid = c.varint()?;
                let name = c.str()?;
                let group = if c.has_more() { c.str()? } else { "" };
                let sort_hint = unzigzag(c.opt_varint()?.unwrap_or(0));
                let is_fiber = if c.has_more() { c.u8()? != 0 } else { false };
                Record::DefThread {
                    stream_id,
                    os_tid,
                    name,
                    group,
                    sort_hint,
                    is_fiber,
                }
            }
            kind::THREAD_RENAME => Record::ThreadRename {
                stream_id: c.varint_u32()?,
                name: c.str()?,
            },
            kind::DEF_PLOT => {
                let plot = id(c.varint()?);
                let format = PlotFormat::from_u8(c.u8()?);
                let style = PlotStyle::from_u8(c.u8()?);
                let color = color_of(c.u32_le()?);
                let integer = if c.has_more() { c.u8()? != 0 } else { false };
                Record::DefPlot {
                    id: plot,
                    def: PlotDef {
                        format,
                        style,
                        color,
                        integer,
                    },
                }
            }
            kind::APP_INFO => Record::AppInfo { text: c.str()? },
            kind::CAPTURE_INTEGRITY => Record::CaptureIntegrity {
                totals: SavedIntegrity {
                    dropped_events: c.varint()?,
                    orphan_zones: c.varint()?,
                    unmatched_ends: c.varint()?,
                    malformed_records: c.varint()?,
                    lost_blocks: c.varint()?,
                    transport_dropped_blocks: c.varint()?,
                    text_storage_losses: c.opt_varint()?.unwrap_or(0),
                },
            },
            kind::SAVED_HISTORY => Record::SavedHistory {
                cut: c.varint()? & 1 != 0,
                since_tick: c.varint()?,
            },
            kind::LOCK_LOSSES => {
                let stream_id = c.varint_u32()?;
                let spans = c.bytes(c.bytes.len() - c.pos)?;
                if !spans.len().is_multiple_of(16) {
                    return Err(FormatError::Truncated);
                }
                Record::LockLosses {
                    stream_id,
                    spans: LostSpans(spans),
                }
            }
            kind::CLOCK_CALIB => Record::ClockCalib {
                tick: c.u64_le()?,
                os_ns: c.u64_le()?,
            },
            kind::GAP => Record::Gap {
                stream_id: c.varint_u32()?,
                from_tick: c.u64_le()?,
                to_tick: c.u64_le()?,
                events: c.varint()?,
                reason: {
                    let _bytes = c.varint()?;
                    c.varint()?
                },
                open_depth: c
                    .opt_varint()?
                    .map(|d| u16::try_from(d).unwrap_or(u16::MAX)),
            },
            kind::DROP_REPORT => Record::DropReport {
                stream_id: c.varint_u32()?,
                total: c.varint()?,
            },
            kind::THREAD_EXIT => Record::ThreadExit {
                stream_id: c.varint_u32()?,
            },
            kind::MEM_ALLOC => {
                let tick = self.ext_time(&mut c)?;
                let ptr = c.varint()?;
                let size = c.varint()?;
                let align = c.varint()?;
                let pool = c.varint_u32()?;
                let callstack = c.varint_u32()?;
                let (weight, space) = Self::mem_tail(&mut c, size)?;
                let zone = opt_u32(&mut c)?;
                let thread = opt_u32(&mut c)?;
                Record::MemAlloc {
                    tick,
                    alloc: AllocRecord {
                        ptr,
                        size,
                        align,
                        pool,
                        callstack,
                        weight,
                        space,
                        zone,
                        thread,
                    },
                }
            }
            kind::MEM_FREE => {
                let tick = self.ext_time(&mut c)?;
                let ptr = c.varint()?;
                let space = opt_u32(&mut c)?;
                let zone = opt_u32(&mut c)?;
                Record::MemFree {
                    tick,
                    ptr,
                    space,
                    zone,
                }
            }
            kind::MEM_REALLOC => {
                let tick = self.ext_time(&mut c)?;
                let old_ptr = c.varint()?;
                let new_ptr = c.varint()?;
                let new_size = c.varint()?;
                let align = c.varint()?;
                let pool = c.varint_u32()?;
                let callstack = c.varint_u32()?;
                let lead = c.varint()?;
                let (weight, space) = Self::mem_tail(&mut c, new_size)?;
                let zone = opt_u32(&mut c)?;
                Record::MemRealloc {
                    tick,
                    realloc: ReallocRecord {
                        old_ptr,
                        new_ptr,
                        new_size,
                        align,
                        pool,
                        callstack,
                        free_tick: tick.saturating_sub(lead),
                        weight,
                        space,
                        zone,
                    },
                }
            }
            kind::MEM_SAMPLE_MARK => Record::MemSampleMark {
                tick: self.ext_time(&mut c)?,
                sample_bytes: c.varint()?,
            },
            kind::MEM_LOSS => Record::MemLoss {
                tick: self.ext_time(&mut c)?,
                events: c.varint()?,
            },
            kind::DEF_MODULE => Record::DefModule {
                id: c.varint_u32()?,
                base: c.u64_le()?,
                size: c.varint()?,
                path: c.str()?,
                identity: ModuleIdentity::read_tail(&mut c),
            },
            kind::DEF_CALLSTACK => {
                let id = c.varint_u32()?;
                let count = c.varint_u32()?;
                let start = c.pos();
                // Проверить рамку сразу: испорченный стек — ошибка записи,
                // а не молча короткий стек при чтении.
                for _ in 0..count {
                    c.varint()?;
                }
                Record::DefCallstack {
                    id,
                    frames: CallstackFrames {
                        count,
                        bytes: &payload[start..c.pos()],
                    },
                }
            }
            _ => {
                // Неизвестный вид ядра (SPEC §3.1): первое поле — `dt`,
                // время цепочки сдвигается, остальное пропускается.
                if kind::is_timed_core(kind)
                    && let Ok(dt) = c.varint()
                {
                    self.tick = self.tick.wrapping_add(unzigzag(dt) as u64);
                }
                Record::Unknown { kind, payload }
            }
        })
    }
}

impl<'a> Iterator for BlockReader<'a> {
    type Item = Result<Record<'a>, FormatError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || !self.cur.has_more() {
            return None;
        }
        let head = (|| {
            let kind = self.cur.u8()?;
            let len = self.cur.read_len()?;
            let payload = self.cur.bytes(len)?;
            Ok::<_, FormatError>((kind, payload))
        })();
        match head {
            Ok((kind, payload)) => Some(self.decode(kind, payload)),
            Err(err) => {
                // Рамка записи испорчена — дальше блок не читается.
                self.failed = true;
                Some(Err(err))
            }
        }
    }
}

/// В блоке есть записи учёта памяти (`MemAlloc`/`MemFree`/`MemRealloc`).
#[must_use]
pub fn has_memory_records(block: &[u8]) -> bool {
    let mut cur = Cursor::new(block);
    if cur.varint().is_err()
        || cur.varint().is_err()
        || cur.u64_le().is_err()
        || cur.varint().is_err()
    {
        return false;
    }
    while cur.has_more() {
        let (Ok(kind), Ok(len)) = (cur.u8(), cur.read_len()) else {
            return false;
        };
        if cur.bytes(len).is_err() {
            return false;
        }
        if matches!(kind, kind::MEM_ALLOC..=kind::MEM_REALLOC) {
            return true;
        }
    }
    false
}

/// Убрать из блока потока записи учёта памяти (`MemAlloc`, `MemFree`,
/// `MemRealloc`): зоны, кадры, блокировки, графики и сообщения остаются
/// байт в байт. Записи расширений не двигают цепочку `dt` (SPEC §3.1),
/// поэтому остаток читается так же, как исходный блок. Потеря помечается
/// записью [`kind::MEM_LOSS`] в конце блока (`events` — сколько убрано, время
/// — последняя запись блока): читатель относит её **только к учёту
/// памяти** (`MemIntegrity::thinned_events`), а не к блокировкам и не к
/// целостности зон. Так бэклог переполненного коллектора прореживает
/// память, а не выбрасывает блоки с зонами (SPEC §4.3).
///
/// `out` очищается и получает новый блок (ёмкость — по его длине).
/// Возвращает число убранных записей; `None` — убирать нечего или блок
/// испорчен — тогда `out` не определён, блок оставляют как есть.
#[must_use]
pub fn strip_memory_records(block: &[u8], out: &mut Vec<u8>) -> Option<u64> {
    let mut reader = BlockReader::new(block).ok()?;
    let mut cur = Cursor::new(block);
    let stream_id = cur.varint().ok()?;
    let seq = cur.varint().ok()?;
    let base_tick = cur.u64_le().ok()?;
    let dropped_before = cur.varint().ok()?;
    let body = cur.pos();
    // Первый проход: есть ли что убирать, последний тик блока (блок без
    // памяти не копируем). Читатель и рамки идут по записям синхронно.
    let mut removed = 0u64;
    let mut last = base_tick;
    while cur.has_more() {
        let kind = cur.u8().ok()?;
        let len = cur.read_len().ok()?;
        cur.bytes(len).ok()?;
        let record = reader.next()?.ok()?;
        if let Some(t) = record.tick() {
            last = last.max(t);
        }
        if matches!(kind, kind::MEM_ALLOC..=kind::MEM_REALLOC) {
            removed += 1;
        }
    }
    if removed == 0 {
        return None;
    }
    let chain = reader.chain_tick();
    out.clear();
    // Новый блок — по его размеру: большой буфер исходного блока не
    // остаётся у вызывающего.
    let mut kept = 0usize;
    {
        let mut cur = Cursor::new(&block[body..]);
        while cur.has_more() {
            let start = cur.pos();
            let kind = cur.u8().ok()?;
            let len = cur.read_len().ok()?;
            cur.bytes(len).ok()?;
            if !matches!(kind, kind::MEM_ALLOC..=kind::MEM_REALLOC) {
                kept += cur.pos() - start;
            }
        }
    }
    out.reserve_exact(body + kept + 24);
    put_varint(out, stream_id);
    put_varint(out, seq);
    out.extend_from_slice(&base_tick.to_le_bytes());
    put_varint(out, dropped_before);
    let mut cur = Cursor::new(&block[body..]);
    let mut run = 0usize;
    // Сплошные участки без записей памяти копируются целиком.
    while cur.has_more() {
        let start = cur.pos();
        let kind = cur.u8().ok()?;
        let len = cur.read_len().ok()?;
        cur.bytes(len).ok()?;
        if matches!(kind, kind::MEM_ALLOC..=kind::MEM_REALLOC) {
            out.extend_from_slice(&block[body + start - run..body + start]);
            run = 0;
        } else {
            run += cur.pos() - start;
        }
    }
    let end = cur.pos();
    out.extend_from_slice(&block[body + end - run..body + end]);
    // Запись потери: `dt` от цепочки ядра, как у любого расширения.
    let mut payload = Vec::with_capacity(12);
    put_varint(&mut payload, zigzag(last.wrapping_sub(chain) as i64));
    put_varint(&mut payload, removed);
    out.push(kind::MEM_LOSS);
    put_varint(out, payload.len() as u64);
    out.extend_from_slice(&payload);
    Some(removed)
}

// ── Кадрирование потока ─────────────────────────────────────────────────

/// Дописать кадр `ty` с телом `body`.
pub fn put_frame(out: &mut Vec<u8>, ty: u8, body: &[u8]) {
    out.push(ty);
    out.extend_from_slice(&u32::try_from(body.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(body);
}

/// Дописать кадр `BLOCK`.
#[inline]
pub fn put_block_frame(out: &mut Vec<u8>, block: &[u8]) {
    put_frame(out, frame_type::BLOCK, block);
}

/// Сжать содержимое сегмента (кадры `BLOCK` подряд) в кадр `LZ4`.
#[cfg(feature = "compress")]
pub fn put_lz4_frame(out: &mut Vec<u8>, raw: &[u8]) {
    // Сжатие прямо в хвост `out` — без промежуточного буфера на сегмент.
    let at = out.len();
    out.push(frame_type::LZ4);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&u32::try_from(raw.len()).unwrap_or(0).to_le_bytes());
    let data = out.len();
    out.resize(
        data + lz4_flex::block::get_maximum_output_size(raw.len()),
        0,
    );
    match lz4_flex::block::compress_into(raw, &mut out[data..]) {
        Ok(n) => {
            out.truncate(data + n);
            let len = u32::try_from(n + 4).unwrap_or(0);
            out[at + 1..at + 5].copy_from_slice(&len.to_le_bytes());
        }
        Err(_) => {
            // Буфер по верхней оценке — сюда не попасть; если всё же
            // попали, сегмент ложится несжатым (кадры `BLOCK` подряд).
            out.truncate(at);
            out.extend_from_slice(raw);
        }
    }
}

/// Распаковать сегмент `LZ4` в `out` (очищается).
///
/// # Errors
///
/// Испорченные данные, превышение [`MAX_SEGMENT_RAW`]; без фичи
/// `compress` — [`FormatError::Unsupported`].
pub fn decompress_segment(
    raw_len: usize,
    data: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    out.clear();
    if raw_len > MAX_SEGMENT_RAW {
        return Err(FormatError::Malformed("сегмент lz4 слишком велик"));
    }
    #[cfg(feature = "compress")]
    {
        out.resize(raw_len, 0);
        match lz4_flex::block::decompress_into(data, out) {
            Ok(n) if n == raw_len => Ok(()),
            _ => {
                out.clear();
                Err(FormatError::Malformed("сегмент lz4"))
            }
        }
    }
    #[cfg(not(feature = "compress"))]
    {
        let _ = data;
        Err(FormatError::Unsupported("lz4 (фича compress)"))
    }
}

/// Кадр потока.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// Блок.
    Block(&'a [u8]),
    /// Сжатый сегмент: несжатая длина и lz4-данные.
    Lz4 {
        /// Длина после распаковки.
        raw_len: usize,
        /// Сжатые байты.
        data: &'a [u8],
    },
    /// Индекс файла.
    Index(&'a [u8]),
    /// Неизвестный тип — пропускается.
    Unknown {
        /// Тип.
        ty: u8,
        /// Тело.
        body: &'a [u8],
    },
}

/// Итератор кадров после заголовка: `(смещение кадра, кадр)`.
#[derive(Clone, Debug)]
pub struct Frames<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Frames<'a> {
    /// Кадры `bytes` (без заголовка потока).
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            end: bytes.len(),
        }
    }

    /// Остановиться на смещении `end` (начало футера файла).
    #[must_use]
    pub fn until(mut self, end: usize) -> Self {
        self.end = end.min(self.bytes.len());
        self
    }

    /// Смещение следующего кадра.
    #[must_use]
    pub const fn pos(&self) -> usize {
        self.pos
    }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Result<(usize, Frame<'a>), FormatError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            return None;
        }
        let at = self.pos;
        let Some(head) = self.bytes.get(at..at + FRAME_HEADER_BYTES) else {
            self.pos = self.end;
            return Some(Err(FormatError::Truncated));
        };
        let ty = head[0];
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let start = at + FRAME_HEADER_BYTES;
        let Some(body) = start
            .checked_add(len)
            .filter(|&e| e <= self.end)
            .and_then(|e| self.bytes.get(start..e))
        else {
            self.pos = self.end;
            return Some(Err(FormatError::Truncated));
        };
        self.pos = start + len;
        let frame = match ty {
            frame_type::BLOCK => Frame::Block(body),
            frame_type::LZ4 => {
                if body.len() < 4 {
                    return Some(Err(FormatError::Malformed("кадр lz4")));
                }
                let raw_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
                Frame::Lz4 {
                    raw_len,
                    data: &body[4..],
                }
            }
            frame_type::INDEX => Frame::Index(body),
            ty => Frame::Unknown { ty, body },
        };
        Some(Ok((at, frame)))
    }
}

/// Что встретил [`scan_stream`].
#[derive(Debug)]
pub enum StreamItem<'a> {
    /// Блок. `frame_offset` — смещение внешнего кадра (для сегмента LZ4 —
    /// смещение сегмента) от начала переданных байт.
    Block {
        /// Смещение внешнего кадра.
        frame_offset: usize,
        /// Тело блока.
        bytes: &'a [u8],
    },
    /// Кадр индекса файла.
    Index {
        /// Смещение кадра.
        frame_offset: usize,
        /// Тело индекса.
        bytes: &'a [u8],
    },
    /// Испорченный кадр (например, сегмент lz4) — пропущен, чтение
    /// продолжается со следующего.
    Corrupt {
        /// Смещение кадра.
        frame_offset: usize,
        /// Причина.
        error: FormatError,
    },
}

/// Пройти кадры потока (после заголовка), распаковывая сегменты LZ4.
/// `scratch` — переиспользуемый буфер распаковки.
///
/// # Errors
///
/// Оборванный или испорченный внешний кадр: всё до него уже отдано `f`.
pub fn scan_stream(
    body: &[u8],
    scratch: &mut Vec<u8>,
    mut f: impl FnMut(StreamItem<'_>),
) -> Result<(), FormatError> {
    scan_stream_while(body, scratch, |item| {
        f(item);
        true
    })
    .map(|_| ())
}

/// Пройти кадры, пока потребитель возвращает true. `Ok(false)` —
/// кооперативная остановка между целыми блоками, `Ok(true)` — конец.
///
/// # Errors
///
/// Оборванный или повреждённый внешний кадр.
pub fn scan_stream_while(
    body: &[u8],
    scratch: &mut Vec<u8>,
    mut f: impl FnMut(StreamItem<'_>) -> bool,
) -> Result<bool, FormatError> {
    for frame in Frames::new(body) {
        let (at, frame) = frame?;
        match frame {
            Frame::Block(bytes) => {
                if !f(StreamItem::Block {
                    frame_offset: at,
                    bytes,
                }) {
                    return Ok(false);
                }
            }
            Frame::Index(bytes) => {
                if !f(StreamItem::Index {
                    frame_offset: at,
                    bytes,
                }) {
                    return Ok(false);
                }
            }
            Frame::Unknown { .. } => {}
            Frame::Lz4 { raw_len, data } => {
                if let Err(error) = decompress_segment(raw_len, data, scratch) {
                    if !f(StreamItem::Corrupt {
                        frame_offset: at,
                        error,
                    }) {
                        return Ok(false);
                    }
                    continue;
                }
                for inner in Frames::new(scratch) {
                    match inner {
                        Ok((_, Frame::Block(bytes))) => {
                            if !f(StreamItem::Block {
                                frame_offset: at,
                                bytes,
                            }) {
                                return Ok(false);
                            }
                        }
                        Ok((_, Frame::Unknown { .. })) => {}
                        Ok(_) => {
                            if !f(StreamItem::Corrupt {
                                frame_offset: at,
                                error: FormatError::Malformed("вложенный сегмент"),
                            }) {
                                return Ok(false);
                            }
                            break;
                        }
                        Err(error) => {
                            if !f(StreamItem::Corrupt {
                                frame_offset: at,
                                error,
                            }) {
                                return Ok(false);
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok(true)
}

// ── Файл: индекс и футер (SPEC §3.5) ────────────────────────────────────

/// Magic футера файла.
pub const FOOTER_MAGIC: [u8; 8] = *b"PROFIDX1";
/// Байт футера.
pub const FOOTER_BYTES: usize = 32;
/// Флаг футера: блоки лежат в сегментах LZ4.
pub const FOOTER_COMPRESSED: u32 = 1;

/// Секции индекса.
pub mod index_section {
    /// Блоки: `stream_id, offset, first_tick, last_tick, records`.
    pub const BLOCKS: u64 = 1;
    /// События кадров: `frame_set, event u8, tick, offset`.
    pub const FRAMES: u64 = 2;
    /// Аннотации пользователя: `start_tick, end_tick, color u32 LE, text`.
    pub const ANNOTATIONS: u64 = 3;
}

/// Блок в индексе файла.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IndexBlock {
    /// Поток.
    pub stream_id: u32,
    /// Смещение кадра (для сжатого — сегмента) от начала файла.
    pub offset: u64,
    /// Первый тик блока.
    pub first_tick: u64,
    /// Последний тик блока.
    pub last_tick: u64,
    /// Записей.
    pub records: u32,
}

/// Событие кадра в индексе файла.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IndexFrame {
    /// Набор кадров.
    pub frame_set: u32,
    /// Вид.
    pub event: FrameEvent,
    /// Тик.
    pub tick: u64,
    /// Смещение кадра потока, где лежит событие.
    pub offset: u64,
}

/// Аннотация пользователя в индексе файла (закладка вьюера).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexAnnotation {
    /// Начало, тики.
    pub start_tick: u64,
    /// Конец, тики.
    pub end_tick: u64,
    /// Цвет `0xRRGGBB`.
    pub color: Option<u32>,
    /// Текст.
    pub text: String,
}

/// Индекс файла `.prof`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileIndex {
    /// Блоки по порядку записи.
    pub blocks: Vec<IndexBlock>,
    /// События кадров по порядку записи.
    pub frames: Vec<IndexFrame>,
    /// Аннотации пользователя.
    pub annotations: Vec<IndexAnnotation>,
}

impl FileIndex {
    /// Закодировать тело индекса.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut body = Vec::new();
        put_varint(&mut body, self.blocks.len() as u64);
        for b in &self.blocks {
            put_varint(&mut body, u64::from(b.stream_id));
            put_varint(&mut body, b.offset);
            put_varint(&mut body, b.first_tick);
            put_varint(&mut body, b.last_tick);
            put_varint(&mut body, u64::from(b.records));
        }
        section(&mut out, index_section::BLOCKS, &body);
        body.clear();
        put_varint(&mut body, self.frames.len() as u64);
        for f in &self.frames {
            put_varint(&mut body, u64::from(f.frame_set));
            body.push(f.event as u8);
            put_varint(&mut body, f.tick);
            put_varint(&mut body, f.offset);
        }
        section(&mut out, index_section::FRAMES, &body);
        body.clear();
        put_varint(&mut body, self.annotations.len() as u64);
        for a in &self.annotations {
            put_varint(&mut body, a.start_tick);
            put_varint(&mut body, a.end_tick);
            body.extend_from_slice(&wire_color(a.color).to_le_bytes());
            put_str(&mut body, &a.text);
        }
        section(&mut out, index_section::ANNOTATIONS, &body);
        out
    }

    /// Разобрать тело индекса (неизвестные секции пропускаются).
    ///
    /// # Errors
    ///
    /// Испорченная секция.
    pub fn decode(bytes: &[u8]) -> Result<Self, FormatError> {
        let mut index = Self::default();
        let mut c = Cursor::new(bytes);
        while c.has_more() {
            let tag = c.varint()?;
            let n = c.read_len()?;
            let mut s = Cursor::new(c.bytes(n)?);
            match tag {
                index_section::BLOCKS => {
                    let count = s.varint()?;
                    for _ in 0..count {
                        index.blocks.push(IndexBlock {
                            stream_id: s.varint_u32()?,
                            offset: s.varint()?,
                            first_tick: s.varint()?,
                            last_tick: s.varint()?,
                            records: u32::try_from(s.varint()?).unwrap_or(u32::MAX),
                        });
                    }
                }
                index_section::FRAMES => {
                    let count = s.varint()?;
                    for _ in 0..count {
                        let frame_set = s.varint_u32()?;
                        let event = FrameEvent::from_u8(s.u8()?)
                            .ok_or(FormatError::Malformed("событие кадра в индексе"))?;
                        index.frames.push(IndexFrame {
                            frame_set,
                            event,
                            tick: s.varint()?,
                            offset: s.varint()?,
                        });
                    }
                }
                index_section::ANNOTATIONS => {
                    let count = s.varint()?;
                    for _ in 0..count {
                        let start_tick = s.varint()?;
                        let end_tick = s.varint()?;
                        let color = color_of(s.u32_le()?);
                        let text = s.str()?.to_owned();
                        index.annotations.push(IndexAnnotation {
                            start_tick,
                            end_tick,
                            color,
                            text,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(index)
    }
}

fn section(out: &mut Vec<u8>, tag: u64, body: &[u8]) {
    put_varint(out, tag);
    put_varint(out, body.len() as u64);
    out.extend_from_slice(body);
}

/// CRC-32 (IEEE), табличный.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut crc = !0u32;
    for &b in bytes {
        crc = TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Футер файла.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Footer {
    /// Смещение **кадра** индекса от начала файла.
    pub index_offset: usize,
    /// Длина тела индекса.
    pub index_len: usize,
    /// Флаги ([`FOOTER_COMPRESSED`]).
    pub flags: u32,
}

/// Футер, если он есть, цел и индекс сходится по CRC.
#[must_use]
pub fn read_footer(file: &[u8]) -> Option<Footer> {
    let at = file.len().checked_sub(FOOTER_BYTES)?;
    let footer = &file[at..];
    if footer[..8] != FOOTER_MAGIC {
        return None;
    }
    let mut c = Cursor::new(&footer[8..]);
    let index_offset = usize::try_from(c.u64_le().ok()?).ok()?;
    let index_len = usize::try_from(c.u64_le().ok()?).ok()?;
    let crc = c.u32_le().ok()?;
    let flags = c.u32_le().ok()?;
    let body_at = index_offset.checked_add(FRAME_HEADER_BYTES)?;
    let body_end = body_at.checked_add(index_len)?;
    if body_end > at || *file.get(index_offset)? != frame_type::INDEX {
        return None;
    }
    let index = file.get(body_at..body_end)?;
    (crc32(index) == crc).then_some(Footer {
        index_offset,
        index_len,
        flags,
    })
}

/// Дописать кадр индекса и футер. `file_len` — длина файла до них.
pub fn put_index_and_footer(out: &mut Vec<u8>, file_len: u64, index: &[u8], flags: u32) {
    put_frame(out, frame_type::INDEX, index);
    out.extend_from_slice(&FOOTER_MAGIC);
    out.extend_from_slice(&file_len.to_le_bytes());
    out.extend_from_slice(&(index.len() as u64).to_le_bytes());
    out.extend_from_slice(&crc32(index).to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
}

// ── Текстовый дамп (golden-тесты, отладка) ──────────────────────────────

/// Стабильный текстовый дамп потока или файла: заголовок, кадры, блоки,
/// записи с абсолютными тиками, индекс, футер. Испорченные места
/// помечаются строкой `! ошибка`, разбор не паникует.
#[must_use]
pub fn dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut body = bytes;
    let mut base = 0usize;
    let mut minor = FORMAT_MINOR;
    if bytes.starts_with(&STREAM_MAGIC) {
        match StreamInfo::decode(bytes) {
            Ok((info, used)) => {
                dump_header(&mut out, &info);
                body = &bytes[used..];
                base = used;
                minor = info.minor;
            }
            Err(err) => {
                let _ = writeln!(out, "! заголовок: {err}");
                return out;
            }
        }
    }
    let footer = read_footer(bytes);
    if let Some(f) = footer {
        body = &body[..f.index_offset.saturating_sub(base).min(body.len())];
    }
    let mut scratch = Vec::new();
    let result = scan_stream(body, &mut scratch, |item| match item {
        StreamItem::Block {
            frame_offset,
            bytes,
        } => dump_block(&mut out, base + frame_offset, bytes, minor),
        StreamItem::Index {
            frame_offset,
            bytes,
        } => {
            let _ = writeln!(out, "index @{}", base + frame_offset);
            dump_index(&mut out, bytes);
        }
        StreamItem::Corrupt {
            frame_offset,
            error,
        } => {
            let _ = writeln!(out, "! кадр @{}: {error}", base + frame_offset);
        }
    });
    if let Err(err) = result {
        let _ = writeln!(out, "! поток: {err}");
    }
    if let Some(f) = footer {
        let _ = writeln!(
            out,
            "footer index@{} len={} flags={}",
            f.index_offset, f.index_len, f.flags
        );
        let start = f.index_offset + FRAME_HEADER_BYTES;
        if let Some(index) = bytes.get(start..start + f.index_len) {
            dump_index(&mut out, index);
        }
    }
    out
}

fn dump_header(out: &mut String, info: &StreamInfo) {
    let _ = writeln!(
        out,
        "header v{}.{} clock={} tps={} epoch={} invariant_tsc={} zone_pair_ns={}",
        info.major,
        info.minor,
        info.clock.label(),
        info.ticks_per_second(),
        info.epoch_ticks,
        info.invariant_tsc,
        info.zone_pair_ns
    );
    let _ = writeln!(
        out,
        "  pid={} cores={} wall={} app={:?} version={:?} info={:?}",
        info.pid,
        info.logical_cores,
        info.wall_unix_ns,
        info.app_name,
        info.app_version,
        info.app_info
    );
    let _ = writeln!(
        out,
        "  exe={:?} cmdline={:?} host={:?} os={:?} cpu={:?}",
        info.exe_path, info.cmdline, info.host, info.os, info.cpu_brand
    );
}

fn dump_block(out: &mut String, offset: usize, bytes: &[u8], minor: u16) {
    let reader = match BlockReader::new(bytes) {
        Ok(r) => r.with_minor(minor),
        Err(err) => {
            let _ = writeln!(out, "! блок @{offset}: {err}");
            return;
        }
    };
    let h = reader.header();
    let _ = writeln!(
        out,
        "block @{offset} stream={} seq={} base={} dropped_before={} bytes={}",
        h.stream_id,
        h.seq,
        h.base_tick,
        h.dropped_before,
        bytes.len()
    );
    for record in reader {
        match record {
            Ok(r) => {
                out.push_str("  ");
                dump_record(out, &r);
                out.push('\n');
            }
            Err(err) => {
                let _ = writeln!(out, "  ! запись: {err}");
            }
        }
    }
}

fn hex(c: Option<u32>) -> String {
    c.map_or_else(|| "-".to_owned(), |c| format!("#{c:06X}"))
}

fn dump_record(out: &mut String, r: &Record<'_>) {
    let _ = match r {
        Record::ZoneBegin {
            tick,
            callsite,
            text,
            value,
            color,
            callstack,
            ..
        } => {
            let _ = write!(
                out,
                "{tick} zone_begin cs={} text={text:?} value={} color={}",
                callsite.raw(),
                value.map_or_else(|| "-".to_owned(), |v| format!("{v:?}")),
                hex(*color)
            );
            // Стек — только если есть: дампы golden прежних версий те же.
            if *callstack != 0 {
                write!(out, " callstack={callstack}")
            } else {
                Ok(())
            }
        }
        Record::ZoneEnd { tick, unterminated } => {
            write!(out, "{tick} zone_end unterminated={unterminated}")
        }
        Record::ZoneText { text } => write!(out, "zone_text {text:?}"),
        Record::ZoneValue { value } => write!(out, "zone_value {value:?}"),
        Record::ZoneColor { color } => write!(out, "zone_color {}", hex(Some(*color))),
        Record::FrameMark { tick, frame_set } => {
            write!(out, "{tick} frame_mark set={}", frame_set.raw())
        }
        Record::FrameStart { tick, frame_set } => {
            write!(out, "{tick} frame_start set={}", frame_set.raw())
        }
        Record::LockWait {
            tick,
            lock,
            instance,
            callstack,
            ..
        } => {
            let _ = write!(out, "{tick} lock_wait lock={} #{instance}", lock.raw());
            if *callstack != 0 {
                write!(out, " callstack={callstack}")
            } else {
                Ok(())
            }
        }
        Record::LockObtain {
            tick,
            lock,
            instance,
            shared,
        } => write!(
            out,
            "{tick} lock_obtain lock={} #{instance} shared={shared}",
            lock.raw()
        ),
        Record::LockRelease {
            tick,
            lock,
            instance,
            lost_end,
        } => write!(
            out,
            "{tick} lock_release lock={} #{instance}{}",
            lock.raw(),
            if *lost_end { " lost_end" } else { "" }
        ),
        Record::LockMark {
            tick,
            lock,
            instance,
            site,
        } => write!(
            out,
            "{tick} lock_mark lock={} #{instance} site={}",
            lock.raw(),
            site.raw()
        ),
        Record::FrameEnd { tick, frame_set } => {
            write!(out, "{tick} frame_end set={}", frame_set.raw())
        }
        Record::Plot {
            tick,
            plot,
            value,
            counter,
        } => write!(
            out,
            "{tick} plot id={} value={value} counter={counter}",
            plot.raw()
        ),
        Record::Message {
            tick,
            level,
            color,
            text,
            callstack,
            callsite,
            ..
        } => write!(
            out,
            "{tick} message {} color={} cs={} callstack={callstack} {text:?}",
            level.label(),
            hex(*color),
            callsite.raw()
        ),
        Record::Annotation {
            tick,
            end_tick,
            color,
            text,
        } => write!(
            out,
            "{tick} annotation end={end_tick} color={} {text:?}",
            hex(*color)
        ),
        Record::DefCallsite { id, location } => write!(
            out,
            "def_callsite id={} role={} name={:?} fn={:?} file={:?}:{} color={} cat={:?}",
            id.raw(),
            location.role.label(),
            location.name,
            location.function,
            location.file,
            location.line,
            hex(location.color),
            location.category
        ),
        Record::DefThread {
            stream_id,
            os_tid,
            name,
            group,
            sort_hint,
            is_fiber,
        } => write!(
            out,
            "def_thread stream={stream_id} os_tid={os_tid} name={name:?} group={group:?} \
             sort={sort_hint} fiber={is_fiber}"
        ),
        Record::ThreadRename { stream_id, name } => {
            write!(out, "thread_rename stream={stream_id} name={name:?}")
        }
        Record::DefPlot { id, def } => write!(
            out,
            "def_plot id={} format={:?} style={:?} color={} integer={}",
            id.raw(),
            def.format,
            def.style,
            hex(def.color),
            def.integer
        ),
        Record::AppInfo { text } => write!(out, "app_info {text:?}"),
        Record::CaptureIntegrity { totals } => write!(out, "capture_integrity {totals:?}"),
        Record::SavedHistory { cut, since_tick } => {
            write!(out, "saved_history cut={cut} since={since_tick}")
        }
        Record::LockLosses { stream_id, spans } => {
            let spans: Vec<_> = spans.iter().collect();
            write!(out, "lock_losses stream={stream_id} spans={spans:?}")
        }
        Record::ClockCalib { tick, os_ns } => write!(out, "clock_calib tick={tick} os_ns={os_ns}"),
        Record::Gap {
            stream_id,
            from_tick,
            to_tick,
            events,
            reason,
            open_depth,
        } => write!(
            out,
            "gap stream={stream_id} from={from_tick} to={to_tick} events={events} \
             reason={reason} open_depth={open_depth:?}"
        ),
        Record::DropReport { stream_id, total } => {
            write!(out, "drop_report stream={stream_id} total={total}")
        }
        Record::ThreadExit { stream_id } => write!(out, "thread_exit stream={stream_id}"),
        Record::MemAlloc { tick, alloc: a } => {
            let _ = write!(
                out,
                "{tick} mem_alloc ptr=0x{:X} size={} align={} pool={} stack={} weight={} space={}",
                a.ptr, a.size, a.align, a.pool, a.callstack, a.weight, a.space
            );
            if a.zone != 0 || a.thread != 0 {
                write!(out, " zone={} thread={}", a.zone, a.thread)
            } else {
                Ok(())
            }
        }
        Record::MemFree {
            tick,
            ptr,
            space,
            zone,
        } => {
            let _ = write!(out, "{tick} mem_free ptr=0x{ptr:X} space={space}");
            if *zone != 0 {
                write!(out, " zone={zone}")
            } else {
                Ok(())
            }
        }
        Record::MemRealloc { tick, realloc: r } => write!(
            out,
            "{tick} mem_realloc old=0x{:X} new=0x{:X} size={} align={} pool={} stack={} \
             free_tick={} weight={} space={} zone={}",
            r.old_ptr,
            r.new_ptr,
            r.new_size,
            r.align,
            r.pool,
            r.callstack,
            r.free_tick,
            r.weight,
            r.space,
            r.zone
        ),
        Record::MemSampleMark { tick, sample_bytes } => {
            write!(out, "{tick} mem_sample_mark sample_bytes={sample_bytes}")
        }
        Record::MemLoss { tick, events } => write!(out, "{tick} mem_loss events={events}"),
        Record::DefModule {
            id,
            base,
            size,
            path,
            identity,
        } => {
            let _ = write!(
                out,
                "def_module id={id} base=0x{base:X} size={size} path={path:?}"
            );
            if identity.is_known() {
                let _ = write!(out, " identity={identity}");
            }
            Ok(())
        }
        Record::DefCallstack { id, frames } => {
            let list: Vec<String> = frames.iter().map(|f| format!("0x{f:X}")).collect();
            write!(out, "def_callstack id={id} frames=[{}]", list.join(", "))
        }
        Record::Unknown { kind, payload } => {
            write!(out, "unknown kind=0x{kind:02X} len={}", payload.len())
        }
    };
}

fn dump_index(out: &mut String, bytes: &[u8]) {
    match FileIndex::decode(bytes) {
        Ok(index) => {
            for b in &index.blocks {
                let _ = writeln!(
                    out,
                    "  idx block stream={} @{} ticks={}..{} records={}",
                    b.stream_id, b.offset, b.first_tick, b.last_tick, b.records
                );
            }
            for f in &index.frames {
                let _ = writeln!(
                    out,
                    "  idx frame set={} {} tick={} @{}",
                    f.frame_set,
                    f.event.label(),
                    f.tick,
                    f.offset
                );
            }
            for a in &index.annotations {
                let _ = writeln!(
                    out,
                    "  idx annotation {}..{} color={} {:?}",
                    a.start_tick,
                    a.end_tick,
                    hex(a.color),
                    a.text
                );
            }
        }
        Err(err) => {
            let _ = writeln!(out, "  ! индекс: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_and_zigzag_round_trip() {
        for v in [0u64, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let mut out = Vec::new();
            put_varint(&mut out, v);
            assert_eq!(out.len(), varint_len(v));
            assert_eq!(Cursor::new(&out).varint().unwrap(), v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX, -300] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
    }

    #[test]
    fn time_in_ns_survives_the_trip_through_ticks() {
        // Точность `f64`: до 2^53 тиков и нс (24 дня при 4,3 ГГц).
        const EXACT: u64 = 1 << 53;
        // Герцы: QPC 10 МГц, TSC, 1 ГГц ровно и почти, Apple, 32 кГц.
        for hz in [
            32_768.0,
            10_000_000.0,
            24_000_000.0,
            999_990_000.0,
            1e9,
            1_000_010_000.0,
            2_995_200_000.0,
            3_579_545_454.0,
            4_291_866_000.0,
            6_000_000_123.0,
        ] {
            for epoch_ticks in [0, 77, 1 << 60] {
                let info = StreamInfo {
                    ns_per_tick: 1e9 / hz,
                    epoch_ticks,
                    ..StreamInfo::default()
                };
                let last = EXACT.min((EXACT as f64 / info.ns_per_tick) as u64);
                let ticks = (0..5_000)
                    .chain(last / 2 - 5_000..last / 2 + 5_000)
                    .chain(last - 5_000..=last)
                    .chain((0..last).step_by(usize::try_from(last / 9_973).unwrap_or(usize::MAX)));
                for k in ticks {
                    let ns = info.ticks_to_ns(epoch_ticks + k);
                    let back = info.ns_to_ticks(ns);
                    assert_eq!(info.ticks_to_ns(back), ns, "{hz} Гц: тик {k}");
                    assert!(back <= epoch_ticks + k, "наименьший тик этого момента");
                }
                // Дальше — без паники и не раньше последнего точного.
                for ns in [EXACT * 3, u64::MAX / 2, u64::MAX] {
                    assert!(info.ns_to_ticks(ns) >= info.ns_to_ticks(EXACT));
                }
            }
        }
    }

    #[test]
    fn overlong_varint_is_rejected() {
        let bytes = [0xFF; 11];
        assert!(Cursor::new(&bytes).varint().is_err());
    }

    #[test]
    fn header_round_trips_and_skips_unknown_tlv() {
        let info = StreamInfo {
            clock: ClockKind::Tsc,
            epoch_ticks: 77,
            ns_per_tick: 0.25,
            invariant_tsc: true,
            zone_pair_ns: 12.5,
            wall_unix_ns: 5,
            pid: 42,
            exe_path: "a.exe".into(),
            cmdline: "a.exe --x".into(),
            app_name: "app".into(),
            app_version: "1.2".into(),
            app_info: "level=forest".into(),
            host: "box".into(),
            os: "windows-x86_64".into(),
            cpu_brand: "cpu".into(),
            logical_cores: 16,
            ..StreamInfo::default()
        };
        let mut out = Vec::new();
        info.encode(&mut out);
        // Неизвестное поле в конце TLV.
        let len_at = 12;
        let len = u32::from_le_bytes(out[len_at..len_at + 4].try_into().unwrap());
        out.extend_from_slice(&[99, 2, 7, 7]);
        out[len_at..len_at + 4].copy_from_slice(&(len + 4).to_le_bytes());
        let (back, used) = StreamInfo::decode(&out).unwrap();
        assert_eq!(used, out.len());
        assert_eq!(back, info);
    }

    #[test]
    fn block_round_trips_with_deltas_and_unknown_kinds() {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 3, 9, 2);
        w.zone_begin(1000, LocationId::from_raw(5));
        w.raw(0xE5, &[1, 2, 3]);
        w.zone_begin_ex(
            1003,
            LocationId::from_raw(6),
            Some("row 4"),
            Some(ZoneValue::I64(-7)),
            Some(0x123456),
        );
        w.zone_text("more");
        w.zone_value(ZoneValue::F64(1.5));
        w.zone_color(0xABCDEF);
        w.zone_end(999, true); // время назад — zigzag
        w.plot(1010, LocationId::from_raw(7), 2.5, true);
        w.message(
            1011,
            Level::Warn,
            Some(0xFF0000),
            LocationId::from_raw(8),
            "привет",
        );
        w.frame_start(1012, LocationId::from_raw(9));
        w.frame_end(1020, LocationId::from_raw(9));
        w.annotation(1021, 1030, None, "note");
        w.gap(3, 1, 2, 10, 1);
        let meta = w.meta().clone();
        let block = w.finish();
        assert_eq!(meta, BlockMeta::scan(&block));
        assert_eq!((meta.first_tick, meta.last_tick), (1000, 1021));
        assert_eq!(meta.frames.len(), 2);
        let mut r = BlockReader::new(&block).unwrap();
        assert_eq!(
            r.header(),
            BlockHeader {
                stream_id: 3,
                seq: 9,
                base_tick: 1000,
                dropped_before: 2
            }
        );
        let recs: Vec<_> = r.by_ref().collect::<Result<_, _>>().unwrap();
        assert!(matches!(
            recs[1],
            Record::Unknown {
                kind: 0xE5,
                payload: [1, 2, 3]
            }
        ));
        assert_eq!(
            recs[2],
            Record::ZoneBegin {
                tick: 1003,
                callsite: LocationId::from_raw(6),
                text: Some("row 4"),
                text_status: TextStatus::Available,
                value: Some(ZoneValue::I64(-7)),
                color: Some(0x123456),
                callstack: 0,
            }
        );
        assert_eq!(recs[3], Record::ZoneText { text: "more" });
        assert_eq!(
            recs[4],
            Record::ZoneValue {
                value: ZoneValue::F64(1.5)
            }
        );
        assert_eq!(recs[5], Record::ZoneColor { color: 0xABCDEF });
        assert_eq!(
            recs[6],
            Record::ZoneEnd {
                tick: 999,
                unterminated: true
            }
        );
        assert!(
            matches!(recs[7], Record::Plot { tick: 1010, value, counter: true, .. } if value == 2.5)
        );
        assert!(matches!(
            recs[8],
            Record::Message {
                level: Level::Warn,
                color: Some(0xFF0000),
                text: "привет",
                ..
            }
        ));
        assert!(matches!(recs[10], Record::FrameEnd { tick: 1020, .. }));
        assert!(matches!(
            recs[11],
            Record::Annotation {
                tick: 1021,
                end_tick: 1030,
                text: "note",
                ..
            }
        ));
        assert!(matches!(
            recs[12],
            Record::Gap {
                events: 10,
                open_depth: Some(1),
                ..
            }
        ));
    }

    /// Короткие записи на стеке ([`BlockWriter::emit_small`],
    /// [`BlockWriter::emit_fields`], график) — байт в байт как прежний путь
    /// через `scratch` и `emit`, в том числе на предельных значениях полей
    /// (самые длинные varint).
    #[test]
    fn small_records_match_the_scratch_encoding() {
        const MAX: u64 = u64::MAX;
        const ID: u32 = u32::MAX;
        let id = LocationId::from_raw(ID);
        let alloc = AllocRecord {
            ptr: MAX,
            size: MAX - 1,
            align: MAX,
            pool: ID,
            callstack: ID,
            weight: MAX,
            space: ID,
            zone: ID,
            thread: ID,
        };
        let realloc = ReallocRecord {
            old_ptr: MAX,
            new_ptr: MAX,
            new_size: MAX - 1,
            align: MAX,
            pool: ID,
            callstack: ID,
            free_tick: 1,
            weight: MAX,
            space: ID,
            zone: ID,
        };
        // Новый путь.
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        for tick in [1, MAX / 2, 3] {
            w.zone_begin(tick, id);
            w.zone_end(tick, false);
            w.zone_end(tick, true);
            w.frame_mark(tick, id);
            w.lock(LockOp::Obtain { shared: true }, tick, id, ID);
            w.lock(LockOp::Mark { site: id }, tick, id, ID);
            w.lock_wait(tick, id, ID, ID);
            w.plot(tick, id, f64::MIN, true);
            w.mem_alloc(tick, &alloc);
            w.mem_free(tick, MAX, ID, ID);
            w.mem_realloc(tick, &realloc);
        }
        let (new, _) = w.finish_with_meta();
        // Прежний путь: поля в `scratch`, запись — `emit`.
        let mut r = BlockWriter::new();
        r.begin(Vec::new(), 1, 0, 0);
        let v = |r: &mut BlockWriter, x: u64| put_varint(&mut r.scratch, x);
        for tick in [1, MAX / 2, 3] {
            r.dt(tick);
            v(&mut r, u64::from(ID));
            r.emit(kind::ZONE_BEGIN);
            r.dt(tick);
            r.emit(kind::ZONE_END);
            r.dt(tick);
            v(&mut r, 1);
            r.emit(kind::ZONE_END);
            r.dt(tick);
            v(&mut r, u64::from(ID));
            r.emit(kind::FRAME_MARK);
            for (op, last) in [
                (LockOp::Obtain { shared: true }, 1),
                (LockOp::Mark { site: id }, u64::from(ID)),
            ] {
                r.dt(tick);
                v(&mut r, u64::from(ID));
                v(&mut r, u64::from(ID));
                v(&mut r, last);
                r.emit(op.kind());
            }
            r.dt(tick);
            v(&mut r, u64::from(ID));
            v(&mut r, u64::from(ID));
            v(&mut r, u64::from(ID));
            r.emit(kind::LOCK_WAIT);
            r.dt(tick);
            v(&mut r, u64::from(ID));
            r.scratch
                .extend_from_slice(&f64::MIN.to_bits().to_le_bytes());
            v(&mut r, 1);
            r.emit(kind::PLOT);
            r.ext_dt(tick, true);
            for x in [MAX, MAX - 1, MAX, u64::from(ID), u64::from(ID), MAX] {
                v(&mut r, x);
            }
            for _ in 0..3 {
                v(&mut r, u64::from(ID));
            }
            r.emit(kind::MEM_ALLOC);
            r.ext_dt(tick, true);
            for x in [MAX, u64::from(ID), u64::from(ID)] {
                v(&mut r, x);
            }
            r.emit(kind::MEM_FREE);
            r.ext_dt(tick, true);
            for x in [MAX, MAX, MAX - 1, MAX, u64::from(ID), u64::from(ID)] {
                v(&mut r, x);
            }
            v(&mut r, tick.saturating_sub(1));
            v(&mut r, MAX);
            v(&mut r, u64::from(ID));
            v(&mut r, u64::from(ID));
            r.emit(kind::MEM_REALLOC);
        }
        let (old, _) = r.finish_with_meta();
        assert_eq!(new, old);
        assert_eq!(BlockReader::new(&new).unwrap().count(), 33);
    }

    /// Прореживание памяти: записи `MemAlloc`/`MemFree`/`MemRealloc` убраны,
    /// остальное — байт в байт (те же тики, цепочка `dt` цела), потеря
    /// записана в `dropped_before`; блок без памяти не копируется.
    #[test]
    fn strip_memory_records_keeps_the_rest_of_the_block() {
        let alloc = |ptr: u64| AllocRecord {
            ptr,
            size: 32,
            align: 8,
            pool: 0,
            callstack: 0,
            weight: 32,
            space: 0,
            zone: 0,
            thread: 0,
        };
        let build = |with_memory: bool| {
            let mut w = BlockWriter::new();
            w.begin(Vec::new(), 4, 9, 3);
            if with_memory {
                w.mem_alloc(100, &alloc(0x10));
            }
            w.zone_begin(110, LocationId::from_raw(1));
            if with_memory {
                w.mem_alloc(115, &alloc(0x20));
                w.mem_free(116, 0x10, 0, 0);
            }
            w.raw_timed(0xE7, 117, &[1]); // чужое расширение: остаётся
            w.zone_begin(120, LocationId::from_raw(2));
            if with_memory {
                w.mem_free(125, 0x20, 0, 0);
            }
            w.zone_end(130, false);
            w.zone_end(140, false);
            w.finish()
        };
        let full = build(true);
        let clean = build(false);
        let mut out = Vec::new();
        let removed = strip_memory_records(&full, &mut out).expect("есть что убирать");
        assert_eq!(removed, 4);
        let kinds = |b: &[u8]| -> Vec<(Option<u64>, bool)> {
            BlockReader::new(b)
                .unwrap()
                .map(|r| {
                    let r = r.unwrap();
                    (r.tick(), matches!(r, Record::ZoneBegin { .. }))
                })
                .filter(|(t, _)| t.is_some())
                .collect()
        };
        let mut thinned = kinds(&out);
        // Последняя запись — потеря памяти в конце блока (тик 140).
        let loss = BlockReader::new(&out).unwrap().last().unwrap().unwrap();
        assert_eq!(
            loss,
            Record::MemLoss {
                tick: 140,
                events: 4
            }
        );
        thinned.pop();
        assert_eq!(
            thinned,
            kinds(&clean),
            "остались записи без памяти, с теми же тиками"
        );
        let (h_out, h_full) = (
            BlockReader::new(&out).unwrap().header(),
            BlockReader::new(&full).unwrap().header(),
        );
        // Опорный тик не меняется (его задала убранная запись памяти).
        assert_eq!(
            (h_out.stream_id, h_out.seq, h_out.base_tick),
            (h_full.stream_id, h_full.seq, h_full.base_tick)
        );
        assert_eq!(h_out.dropped_before, 3, "потери колец не тронуты");
        // Блок без записей памяти — убирать нечего.
        assert_eq!(strip_memory_records(&clean, &mut out), None);
        // Испорченный блок — как есть.
        assert_eq!(
            strip_memory_records(&full[..full.len() - 1], &mut out),
            None
        );
    }

    #[test]
    fn memory_records_round_trip_without_moving_the_chain() {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 2, 0, 0);
        // Первая запись блока — расширение: задаёт `base_tick`.
        w.mem_alloc(
            500,
            &AllocRecord {
                ptr: 0x1000,
                size: 64,
                align: 8,
                pool: 0,
                callstack: 3,
                weight: 64,
                space: 0,
                zone: 0,
                thread: 0,
            },
        );
        w.zone_begin(510, LocationId::from_raw(1));
        w.mem_alloc(
            515,
            &AllocRecord {
                ptr: 0x2000,
                size: 16,
                align: 16,
                pool: 7,
                callstack: 0,
                weight: 4096,
                space: 7,
                zone: 0,
                thread: 0,
            },
        );
        w.raw_timed(0xE7, 517, &[1]); // чужое расширение со временем
        w.mem_realloc(
            530,
            &ReallocRecord {
                old_ptr: 0x1000,
                new_ptr: 0x1000,
                new_size: 128,
                align: 8,
                pool: 0,
                callstack: 3,
                free_tick: 526,
                weight: 0,
                space: 0,
                zone: 0,
            },
        );
        w.mem_free(540, 0x2000, 7, 0);
        w.zone_end(550, false);
        w.mem_sample_mark(560, 1 << 19);
        w.def_module(1, 0x7FF6_0000_0000, 0x2_0000, r"C:\app\app.exe");
        w.def_callstack(3, &[0x7FF6_0000_1234, 0x7FF6_0000_5678]);
        let meta = w.meta().clone();
        let block = w.finish();
        assert_eq!(meta, BlockMeta::scan(&block));
        assert_eq!((meta.first_tick, meta.last_tick), (500, 560));
        let recs: Vec<_> = BlockReader::new(&block)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let ticks: Vec<Option<u64>> = recs.iter().map(Record::tick).collect();
        assert_eq!(
            ticks,
            [
                Some(500),
                Some(510),
                Some(515),
                None,
                Some(530),
                Some(540),
                Some(550),
                Some(560),
                None,
                None
            ],
            "записи расширений не сдвинули времена записей ядра"
        );
        assert!(matches!(
            recs[2],
            Record::MemAlloc {
                alloc: AllocRecord {
                    weight: 4096,
                    space: 7,
                    pool: 7,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            recs[4],
            Record::MemRealloc {
                realloc: ReallocRecord {
                    free_tick: 526,
                    weight: 128,
                    new_size: 128,
                    ..
                },
                ..
            }
        ));
        assert_eq!(
            recs[5],
            Record::MemFree {
                tick: 540,
                ptr: 0x2000,
                space: 7,
                zone: 0
            }
        );
        assert_eq!(
            recs[8],
            Record::DefModule {
                id: 1,
                base: 0x7FF6_0000_0000,
                size: 0x2_0000,
                path: r"C:\app\app.exe",
                identity: ModuleIdentity::Unknown,
            }
        );
        let Record::DefCallstack { id: 3, frames } = recs[9] else {
            panic!("{:?}", recs[9]);
        };
        assert_eq!(
            frames.iter().collect::<Vec<_>>(),
            [0x7FF6_0000_1234, 0x7FF6_0000_5678]
        );
        // Читатель без поддержки видов памяти (всё как `Unknown`)
        // пропускает их, не сдвигая времени: имитация — разбор без них.
        let core: Vec<u64> = recs
            .iter()
            .filter(|r| matches!(r, Record::ZoneBegin { .. } | Record::ZoneEnd { .. }))
            .filter_map(Record::tick)
            .collect();
        assert_eq!(core, [510, 550]);
    }

    #[test]
    fn extra_payload_bytes_are_ignored() {
        // ZoneBegin с лишним полем в конце payload (будущая minor-версия).
        let mut block = Vec::new();
        put_varint(&mut block, 1);
        put_varint(&mut block, 0);
        block.extend_from_slice(&0u64.to_le_bytes());
        put_varint(&mut block, 0);
        block.extend_from_slice(&[kind::ZONE_BEGIN, 3, 0, 4, 99]);
        let recs: Vec<_> = BlockReader::new(&block)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            recs,
            [Record::ZoneBegin {
                tick: 0,
                callsite: LocationId::from_raw(4),
                text: None,
                text_status: TextStatus::Available,
                value: None,
                color: None,
                callstack: 0,
            }]
        );
    }

    #[test]
    fn corrupt_record_stops_the_block_without_panic() {
        let mut block = Vec::new();
        put_varint(&mut block, 1);
        put_varint(&mut block, 0);
        block.extend_from_slice(&0u64.to_le_bytes());
        put_varint(&mut block, 0);
        block.extend_from_slice(&[kind::ZONE_BEGIN, 200, 1]);
        let mut r = BlockReader::new(&block).unwrap();
        assert_eq!(r.next(), Some(Err(FormatError::Truncated)));
        assert_eq!(r.next(), None);
    }

    #[test]
    fn index_round_trips() {
        let index = FileIndex {
            blocks: vec![IndexBlock {
                stream_id: 2,
                offset: 40,
                first_tick: 5,
                last_tick: 9,
                records: 3,
            }],
            frames: vec![IndexFrame {
                frame_set: 4,
                event: FrameEvent::Start,
                tick: 6,
                offset: 40,
            }],
            annotations: vec![IndexAnnotation {
                start_tick: 1,
                end_tick: 2,
                color: Some(0xFF),
                text: "закладка".into(),
            }],
        };
        assert_eq!(FileIndex::decode(&index.encode()).unwrap(), index);
    }

    #[test]
    fn crc_matches_reference() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[cfg(feature = "compress")]
    #[test]
    fn lz4_segment_round_trips_and_rejects_garbage() {
        let mut raw = Vec::new();
        for i in 0..100u8 {
            put_block_frame(&mut raw, &[i; 50]);
        }
        let mut file = Vec::new();
        put_lz4_frame(&mut file, &raw);
        assert!(file.len() < raw.len() / 4);
        let mut scratch = Vec::new();
        let mut blocks = 0;
        scan_stream(&file, &mut scratch, |item| {
            if let StreamItem::Block { bytes, .. } = item {
                assert_eq!(bytes.len(), 50);
                blocks += 1;
            }
        })
        .unwrap();
        assert_eq!(blocks, 100);
        let last = file.len() - 1;
        file[last] ^= 0xFF;
        file[20] ^= 0x55;
        let mut corrupt = 0;
        scan_stream(&file, &mut scratch, |item| {
            if matches!(item, StreamItem::Corrupt { .. }) {
                corrupt += 1;
            }
        })
        .unwrap();
        assert!(corrupt <= 1);
    }
}

/// Идентичность сборки в `DefModule` (PROTOCOL §3.5): хвост после `path`.
#[cfg(test)]
mod module_identity_tests {
    use std::sync::Arc;

    use super::*;

    /// Записи блока с одной записью `DefModule` из сырого payload.
    fn read_module(payload: &[u8]) -> Result<ModuleIdentity, FormatError> {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.raw(kind::DEF_MODULE, payload);
        let block = w.finish();
        let rec = BlockReader::new(&block)?.next().expect("запись")?;
        match rec {
            Record::DefModule { identity, .. } => Ok(identity),
            other => panic!("{other:?}"),
        }
    }

    /// Payload `DefModule` без хвоста: id 1, база, размер, путь.
    fn head() -> Vec<u8> {
        let mut p = Vec::new();
        put_varint(&mut p, 1);
        p.extend_from_slice(&0x7FF6_0000_0000u64.to_le_bytes());
        put_varint(&mut p, 0x2_0000);
        put_str(&mut p, r"C:\app\app.exe");
        p
    }

    const GUID: [u8; 16] = [
        0x78, 0x56, 0x34, 0x12, 0xBC, 0x9A, 0xF0, 0xDE, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD,
        0xEF,
    ];

    #[test]
    fn identity_round_trips_and_unknown_writes_no_tail() {
        for identity in [
            ModuleIdentity::Unknown,
            ModuleIdentity::Pdb { guid: GUID, age: 7 },
            ModuleIdentity::BuildId(Arc::from(&[0xDE, 0xAD, 0xBE, 0xEF][..])),
        ] {
            let mut w = BlockWriter::new();
            w.begin(Vec::new(), 0, 0, 0);
            w.def_module_with(3, 0x1000, 0x2000, "m.dll", &identity);
            let block = w.finish();
            let rec = BlockReader::new(&block).unwrap().next().unwrap().unwrap();
            let Record::DefModule {
                id, identity: got, ..
            } = rec
            else {
                panic!("{rec:?}");
            };
            assert_eq!((id, &got), (3, &identity));
        }
        // Без идентичности — байт в байт прежняя запись.
        let mut a = BlockWriter::new();
        a.begin(Vec::new(), 0, 0, 0);
        a.def_module(1, 0x7FF6_0000_0000, 0x2_0000, r"C:\app\app.exe");
        let mut b = BlockWriter::new();
        b.begin(Vec::new(), 0, 0, 0);
        b.raw(kind::DEF_MODULE, &head());
        assert_eq!(a.finish(), b.finish());
    }

    #[test]
    fn symbol_keys_follow_symsrv_and_debuginfod() {
        let pdb = ModuleIdentity::Pdb {
            guid: GUID,
            age: 0x1A,
        };
        assert_eq!(
            pdb.symbol_key().as_deref(),
            Some("123456789ABCDEF00123456789ABCDEF1A")
        );
        assert_eq!(pdb.to_string(), "pdb:123456789ABCDEF00123456789ABCDEF1A");
        let elf = ModuleIdentity::BuildId(Arc::from(&[0x0A, 0xFF][..]));
        assert_eq!(elf.symbol_key().as_deref(), Some("0aff"));
        assert_eq!(ModuleIdentity::Unknown.symbol_key(), None);
    }

    #[test]
    fn tail_fields_are_skipped_by_len_and_never_spoil_the_record() {
        let pdb = |p: &mut Vec<u8>| {
            p.push(module_tag::PDB);
            put_varint(p, 20);
            p.extend_from_slice(&GUID);
            p.extend_from_slice(&5u32.to_le_bytes());
        };
        let want = ModuleIdentity::Pdb { guid: GUID, age: 5 };
        // Неизвестный тег перед PDB — пропуск по `len`.
        let mut p = head();
        p.extend_from_slice(&[0x7F, 3, 1, 2, 3]);
        pdb(&mut p);
        assert_eq!(read_module(&p).unwrap(), want);
        // PDB неверной длины — пропуск; build-id после него годен.
        let mut p = head();
        p.extend_from_slice(&[module_tag::PDB, 2, 0, 0]);
        p.extend_from_slice(&[module_tag::BUILD_ID, 2, 0xAB, 0xCD]);
        assert_eq!(
            read_module(&p).unwrap(),
            ModuleIdentity::BuildId(Arc::from(&[0xAB, 0xCD][..]))
        );
        // Первое годное поле выигрывает.
        let mut p = head();
        pdb(&mut p);
        p.extend_from_slice(&[module_tag::BUILD_ID, 1, 0x11]);
        assert_eq!(read_module(&p).unwrap(), want);
        // Build-id пустой и длиннее предела — пропуск.
        let mut p = head();
        p.extend_from_slice(&[module_tag::BUILD_ID, 0]);
        p.push(module_tag::BUILD_ID);
        put_varint(&mut p, MAX_BUILD_ID_BYTES as u64 + 1);
        p.extend_from_slice(&[0; MAX_BUILD_ID_BYTES + 1]);
        assert_eq!(read_module(&p).unwrap(), ModuleIdentity::Unknown);
        // Оборванный хвост (данные за концом, `len` без байтов, один тег)
        // — модуль принят без идентичности.
        for cut in [1, 2, 10, 21] {
            let mut p = head();
            pdb(&mut p);
            p.truncate(p.len() - 22 + cut);
            assert_eq!(read_module(&p).unwrap(), ModuleIdentity::Unknown, "{cut}");
        }
        let mut p = head();
        p.extend_from_slice(&[module_tag::PDB, 0x80]);
        assert_eq!(read_module(&p).unwrap(), ModuleIdentity::Unknown);
    }
}

/// `callstack_id` последним полем (PROTOCOL §3.6 п. 3): испорченный id —
/// событие без стека, запись не теряется.
#[cfg(test)]
mod tail_callstack_tests {
    use super::*;

    /// Записи `ZoneBeginEx` (флаг `callstack`) и `LockWait` с хвостом
    /// `tail` на месте `callstack_id`: `(стек зоны, стек ожидания)`.
    fn read(tail: &[u8]) -> (u32, u32) {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        let mut zone = vec![1, zone_flags::CALLSTACK as u8];
        zone.extend_from_slice(tail);
        w.raw_timed(kind::ZONE_BEGIN_EX, 100, &zone);
        let mut wait = vec![2, 7];
        wait.extend_from_slice(tail);
        w.raw_timed(kind::LOCK_WAIT, 110, &wait);
        let block = w.finish();
        let recs: Vec<Record<'_>> = BlockReader::new(&block)
            .unwrap()
            .map(|r| r.expect("запись не теряется"))
            .collect();
        let zone = match &recs[0] {
            Record::ZoneBegin {
                tick, callstack, ..
            } => {
                assert_eq!(*tick, 100);
                *callstack
            }
            other => panic!("{other:?}"),
        };
        let wait = match &recs[1] {
            Record::LockWait {
                tick,
                instance,
                callstack,
                ..
            } => {
                assert_eq!((*tick, *instance), (110, 7), "время цепочки не сбито");
                *callstack
            }
            other => panic!("{other:?}"),
        };
        (zone, wait)
    }

    #[test]
    fn broken_callstack_id_means_no_stack_not_a_lost_record() {
        assert_eq!(read(&[5]), (5, 5));
        assert_eq!(read(&[]), (0, 0), "нет байтов");
        assert_eq!(read(&[0x85]), (0, 0), "оборванный varint");
        assert_eq!(read(&[0x80, 0x80, 0x80, 0x80, 0x10]), (0, 0), "больше u32");
        assert_eq!(read(&[0xFF; 11]), (0, 0), "varint длиннее u64");
    }
}

#[cfg(test)]
mod text_status_regressions {
    use super::*;
    #[test]
    fn unknown_message_status_tail_is_rejected_before_event_mutation() {
        let mut payload = vec![Level::Info as u8];
        payload.extend_from_slice(&wire_color(None).to_le_bytes());
        put_str(&mut payload, "");
        put_varint(&mut payload, 0);
        put_varint(&mut payload, 1);
        put_varint(&mut payload, 99);
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.raw_timed(kind::MESSAGE, 10, &payload);
        let bytes = w.finish();
        let mut reader = BlockReader::new(&bytes).unwrap();
        assert!(
            reader.next().unwrap().is_err(),
            "unknown status is not silently treated as available"
        );
    }
}

#[cfg(test)]
mod text_tail_compatibility_tests {
    use super::*;
    fn payload(status: u64, text: &str) -> Vec<u8> {
        let mut p = vec![Level::Info as u8];
        p.extend_from_slice(&wire_color(None).to_le_bytes());
        put_str(&mut p, text);
        put_varint(&mut p, 0);
        put_varint(&mut p, 1);
        put_varint(&mut p, status);
        p
    }
    #[test]
    fn invalid_status_rejects_event_but_keeps_temporal_chain_for_next_record() {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.raw_timed(kind::MESSAGE, 100, &payload(99, ""));
        w.zone_end(200, false);
        let bytes = w.finish();
        let mut r = BlockReader::new(&bytes).unwrap();
        assert!(r.next().unwrap().is_err());
        assert!(matches!(
            r.next().unwrap().unwrap(),
            Record::ZoneEnd { tick: 200, .. }
        ));
    }
    #[test]
    fn contradictory_or_message_partial_status_is_malformed() {
        for (status, text) in [(1, "nonempty"), (2, ""), (3, ""), (u64::MAX, "")] {
            let mut w = BlockWriter::new();
            w.begin(Vec::new(), 1, 0, 0);
            w.raw_timed(kind::MESSAGE, 1, &payload(status, text));
            let b = w.finish();
            assert!(BlockReader::new(&b).unwrap().next().unwrap().is_err());
        }
    }
    #[test]
    fn legacy_six_field_integrity_defaults_seventh_and_max_is_preserved() {
        let mut p = Vec::new();
        for value in [1, 2, 3, 4, 5, 6] {
            put_varint(&mut p, value);
        }
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.raw(kind::CAPTURE_INTEGRITY, &p);
        w.zone_begin(100, LocationId::from_raw(1));
        w.capture_integrity(SavedIntegrity {
            text_storage_losses: u64::MAX,
            ..Default::default()
        });
        w.zone_end(200, false);
        let b = w.finish();
        let records: Vec<_> = BlockReader::new(&b).unwrap().map(Result::unwrap).collect();
        assert!(
            matches!(records[0],Record::CaptureIntegrity {totals} if totals.text_storage_losses==0)
        );
        assert!(
            matches!(records[2],Record::CaptureIntegrity {totals} if totals.text_storage_losses==u64::MAX)
        );
        assert!(matches!(records[3], Record::ZoneEnd { tick: 200, .. }));
    }
    #[test]
    fn legacy_payload_reader_ignores_status_tail_without_losing_event_fields() {
        let p = payload(1, "");
        let mut c = Cursor::new(&p);
        assert_eq!(Level::from_u8(c.u8().unwrap()), Level::Info);
        assert_eq!(color_of(c.u32_le().unwrap()), None);
        assert_eq!(c.str().unwrap(), "");
        assert_eq!(c.opt_varint().unwrap(), Some(0));
        assert_eq!(c.opt_varint().unwrap(), Some(1));
        // Прежний MESSAGE decoder возвращался здесь: остаток framed payload игнорировался.
        assert!(c.has_more());
        assert_eq!(c.varint().unwrap(), 1);
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.zone_begin_stacked_status(
            10,
            LocationId::from_raw(1),
            Some(""),
            None,
            None,
            0,
            TextStatus::Incomplete,
        )
        .unwrap();
        w.zone_end(20, false);
        let b = w.finish();
        let records: Vec<_> = BlockReader::new(&b).unwrap().map(Result::unwrap).collect();
        assert!(matches!(
            records[0],
            Record::ZoneBegin {
                text: Some(""),
                text_status: TextStatus::Incomplete,
                ..
            }
        ));
        assert!(matches!(records[1], Record::ZoneEnd { tick: 20, .. }));
    }
}
