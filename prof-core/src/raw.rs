//! Сырые записи кольца потока и их перекодирование в wire-блоки.
//!
//! Это граница между «передним краем» записи и остальным ядром: любой
//! писатель (безопасный `Profiler` или будущий `prof-fast` с `unsafe`
//! TLS) кладёт в кольцо ([`crate::ring`]) записи этой раскладки, а
//! [`Transcoder`] превращает их в блоки формата §3 ([`crate::format`]).
//! Раскладка внутренняя для процесса и не сохраняется в файлы.
//!
//! ```text
//! слово 0 = kind:8 | len:8 | aux:16 | id:32      (len — слов после заголовка)
//! слово 1 = тик
//! дальше  = payload (значение, длина текста, текст по 8 байт LE)
//! ```
//!
//! | kind | aux | id | payload после тика |
//! |---|---|---|---|
//! | `BEGIN` | глубина | колсайт | — |
//! | `BEGIN_TEXT` | глубина | колсайт | длина, текст |
//! | `END` | глубина | флаги (`END_UNTERMINATED`) | — |
//! | `FRAME` / `FRAME_START` / `FRAME_END` | — | набор | — |
//! | `PLOT` / `COUNTER` | — | ряд | `f64` |
//! | `MESSAGE` | уровень | колсайт | цвет, длина, текст |
//! | `GAP` | открытых зон | — | событий, тик первой потери |
//! | `EXT` | wire-вид | бит 0 — «со временем» | длина, байты |
//! | `ZONE_TEXT` | глубина | — | длина, текст |
//! | `ZONE_VALUE` | глубина | тег значения | биты значения |
//! | `ZONE_COLOR` | глубина | `0xRRGGBB` | — |
//! | `ANNOTATION` | — | колсайт | тик конца, цвет, длина, текст |

use crate::format::{BlockMeta, BlockWriter, Level, MAX_BLOCK_BYTES, ZoneValue, color_of};
use crate::location::LocationId;

/// Начало зоны.
pub const BEGIN: u8 = 1;
/// Начало зоны с текстом.
pub const BEGIN_TEXT: u8 = 2;
/// Конец зоны.
pub const END: u8 = 3;
/// Отметка кадра.
pub const FRAME: u8 = 4;
/// График.
pub const PLOT: u8 = 5;
/// Прирост счётчика.
pub const COUNTER: u8 = 6;
/// Сообщение.
pub const MESSAGE: u8 = 7;
/// Потеря событий.
pub const GAP: u8 = 8;
/// Запись расширения.
pub const EXT: u8 = 9;
/// Текст к открытой зоне.
pub const ZONE_TEXT: u8 = 10;
/// Число к открытой зоне.
pub const ZONE_VALUE: u8 = 11;
/// Цвет открытой зоны.
pub const ZONE_COLOR: u8 = 12;
/// Начало разрывного кадра.
pub const FRAME_START: u8 = 13;
/// Конец разрывного кадра.
pub const FRAME_END: u8 = 14;
/// Аннотация интервала.
pub const ANNOTATION: u8 = 15;

/// Флаг `END`: конец синтезирован (внутренний гард забыт).
pub const END_UNTERMINATED: u32 = 1;

/// Самая длинная сырая запись, слов (заголовок + 255).
pub const MAX_RECORD_WORDS: usize = 256;

/// Заголовок записи.
#[inline(always)]
#[must_use]
pub const fn header(kind: u8, len: u8, aux: u16, id: u32) -> u64 {
    (kind as u64) | ((len as u64) << 8) | ((aux as u64) << 16) | ((id as u64) << 32)
}

/// Слов на текст из `bytes` байт.
#[inline]
#[must_use]
pub const fn text_words(bytes: usize) -> usize {
    bytes.div_ceil(8)
}

/// Разобранный заголовок.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Head {
    kind: u8,
    len: usize,
    aux: u16,
    id: u32,
}

#[inline]
fn head(word: u64) -> Head {
    Head {
        kind: (word & 0xFF) as u8,
        len: ((word >> 8) & 0xFF) as usize,
        aux: ((word >> 16) & 0xFFFF) as u16,
        id: (word >> 32) as u32,
    }
}

/// Источник слов: срез `u64`, срез атомиков или окно кольца.
pub trait Words {
    /// Число слов.
    fn len(&self) -> usize;
    /// Слово `i` (`i < len`).
    fn at(&self, i: usize) -> u64;
    /// Пусто.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Words for [u64] {
    #[inline]
    fn len(&self) -> usize {
        <[u64]>::len(self)
    }
    #[inline]
    fn at(&self, i: usize) -> u64 {
        self[i]
    }
}

impl Words for [std::sync::atomic::AtomicU64] {
    #[inline]
    fn len(&self) -> usize {
        <[std::sync::atomic::AtomicU64]>::len(self)
    }
    #[inline]
    fn at(&self, i: usize) -> u64 {
        self[i].load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Куда складывать готовые блоки.
pub trait BlockSink {
    /// Взять пустой буфер под блок (переиспользование памяти).
    fn buffer(&mut self) -> Vec<u8>;
    /// Готовый блок потока `stream_id` с метаданными для индекса.
    fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: BlockMeta);
}

/// Перекодировщик одного потока ОС: сырые записи → wire-блоки ≤ 60 КиБ.
#[derive(Debug)]
pub struct Transcoder {
    stream_id: u32,
    seq: u64,
    writer: BlockWriter,
    open: bool,
    text: Vec<u8>,
    dropped_before: u64,
}

/// Запас под самую длинную запись, чтобы блок не превысил лимит.
const HEADROOM: usize = MAX_RECORD_WORDS * 8 + 64;

impl Transcoder {
    /// Для потока `stream_id`, блоки с `seq` 0.
    #[must_use]
    pub fn new(stream_id: u32) -> Self {
        Self {
            stream_id,
            seq: 0,
            writer: BlockWriter::new(),
            open: false,
            text: Vec::new(),
            dropped_before: 0,
        }
    }

    /// Поток.
    #[inline]
    #[must_use]
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Номер следующего блока.
    #[inline]
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.seq
    }

    /// Учесть потери (попадут в `dropped_before` следующего блока).
    pub fn add_dropped(&mut self, events: u64) {
        self.dropped_before += events;
    }

    fn ensure(&mut self, sink: &mut dyn BlockSink) {
        if self.open && self.writer.len() + HEADROOM > MAX_BLOCK_BYTES {
            self.flush(sink);
        }
        if !self.open {
            let buf = sink.buffer();
            let dropped = std::mem::take(&mut self.dropped_before);
            self.writer.begin(buf, self.stream_id, self.seq, dropped);
            self.seq += 1;
            self.open = true;
        }
    }

    /// Закрыть текущий блок (если открыт) и отдать его.
    pub fn flush(&mut self, sink: &mut dyn BlockSink) {
        if self.open {
            self.open = false;
            let (bytes, meta) = self.writer.finish_with_meta();
            sink.block(self.stream_id, bytes, meta);
        }
    }

    /// Отметить завершение потока (запись `ThreadExit`).
    pub fn thread_exit(&mut self, sink: &mut dyn BlockSink) {
        self.ensure(sink);
        self.writer.thread_exit(self.stream_id);
    }

    /// Перекодировать сырые записи `words[from..to]`. Возвращает, сколько
    /// слов разобрано (до границы последней целой записи). Неизвестные
    /// виды пропускаются; испорченный заголовок (`len` 0) обрывает разбор —
    /// остаток считается разобранным.
    pub fn transcode<W: Words + ?Sized>(
        &mut self,
        words: &W,
        from: usize,
        to: usize,
        sink: &mut dyn BlockSink,
    ) -> usize {
        let to = to.min(words.len());
        let mut i = from;
        while i < to {
            let h = head(words.at(i));
            if h.len == 0 {
                return to - from;
            }
            let end = i + 1 + h.len;
            if end > to {
                break;
            }
            let tick = words.at(i + 1);
            self.ensure(sink);
            let id = LocationId::from_raw(h.id);
            match h.kind {
                BEGIN => self.writer.zone_begin(tick, id),
                BEGIN_TEXT => {
                    let text = read_text(&mut self.text, words, i + 2, end);
                    self.writer.zone_begin_text(tick, id, text);
                }
                END => self.writer.zone_end(tick, h.id & END_UNTERMINATED != 0),
                FRAME => self.writer.frame_mark(tick, id),
                FRAME_START => self.writer.frame_start(tick, id),
                FRAME_END => self.writer.frame_end(tick, id),
                PLOT | COUNTER if h.len >= 2 => {
                    let value = f64::from_bits(words.at(i + 2));
                    self.writer.plot(tick, id, value, h.kind == COUNTER);
                }
                MESSAGE if h.len >= 2 => {
                    let color = color_of(words.at(i + 2) as u32);
                    let text = read_text(&mut self.text, words, i + 3, end);
                    self.writer
                        .message(tick, Level::from_u8(h.aux as u8), color, id, text);
                }
                GAP if h.len >= 3 => {
                    let events = words.at(i + 2);
                    let from_tick = words.at(i + 3);
                    self.writer
                        .gap(self.stream_id, from_tick, tick, events, h.aux);
                }
                EXT => {
                    let kind = u8::try_from(h.aux).unwrap_or(0xFF);
                    let bytes = read_bytes(&mut self.text, words, i + 2, end);
                    if h.id & 1 != 0 {
                        self.writer.raw_timed(kind, tick, bytes);
                    } else {
                        self.writer.raw(kind, bytes);
                    }
                }
                ZONE_TEXT => {
                    let text = read_text(&mut self.text, words, i + 2, end);
                    self.writer.zone_text(text);
                }
                ZONE_VALUE if h.len >= 2 => {
                    if let Some(value) = ZoneValue::from_raw(h.id as u8, words.at(i + 2)) {
                        self.writer.zone_value(value);
                    }
                }
                ZONE_COLOR => self.writer.zone_color(h.id),
                ANNOTATION if h.len >= 3 => {
                    let end_tick = words.at(i + 2);
                    let color = color_of(words.at(i + 3) as u32);
                    let text = read_text(&mut self.text, words, i + 4, end);
                    self.writer.annotation(tick, end_tick, color, text);
                }
                _ => {}
            }
            i = end;
        }
        i - from
    }
}

/// Байты сырой записи: слово длины по `len_at`, дальше байты до `end`.
fn read_bytes<'t, W: Words + ?Sized>(
    buf: &'t mut Vec<u8>,
    words: &W,
    len_at: usize,
    end: usize,
) -> &'t [u8] {
    buf.clear();
    if len_at >= end {
        return buf;
    }
    let n = usize::try_from(words.at(len_at)).unwrap_or(0);
    for w in len_at + 1..end {
        buf.extend_from_slice(&words.at(w).to_le_bytes());
    }
    buf.truncate(n);
    buf
}

/// Текст сырой записи: слово длины по `len_at`, дальше байты до `end`.
fn read_text<'t, W: Words + ?Sized>(
    buf: &'t mut Vec<u8>,
    words: &W,
    len_at: usize,
    end: usize,
) -> &'t str {
    crate::format::utf8_prefix(read_bytes(buf, words, len_at, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{BlockReader, Record};

    struct Out(Vec<(u32, Vec<u8>)>);
    impl BlockSink for Out {
        fn buffer(&mut self) -> Vec<u8> {
            Vec::new()
        }
        fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: BlockMeta) {
            assert_eq!(meta, BlockMeta::scan(&bytes));
            self.0.push((stream_id, bytes));
        }
    }

    #[test]
    fn raw_records_become_wire_records() {
        let text = "hi there";
        let mut words = vec![
            header(BEGIN, 1, 0, 5),
            100,
            header(BEGIN_TEXT, 3, 1, 6),
            101,
            text.len() as u64,
            u64::from_le_bytes(text.as_bytes().try_into().unwrap()),
            header(ZONE_VALUE, 2, 2, 0),
            101,
            (-3i64) as u64,
            header(ZONE_COLOR, 1, 2, 0x00AB_CDEF),
            101,
            header(END, 1, 1, END_UNTERMINATED),
            102,
            header(END, 1, 0, 0),
            103,
            header(FRAME_START, 1, 0, 9),
            104,
        ];
        words.push(header(99, 1, 0, 0)); // неизвестный вид
        words.push(0);
        words.push(header(BEGIN, 1, 0, 5)); // оборванная запись
        let mut t = Transcoder::new(7);
        let mut out = Out(Vec::new());
        let used = t.transcode(words.as_slice(), 0, words.len(), &mut out);
        assert_eq!(used, words.len() - 1, "оборванный хвост не разобран");
        t.flush(&mut out);
        assert_eq!(out.0.len(), 1);
        let recs: Vec<_> = BlockReader::new(&out.0[0].1)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(recs.len(), 7);
        assert_eq!(
            recs[1],
            Record::ZoneBegin {
                tick: 101,
                callsite: LocationId::from_raw(6),
                text: Some("hi there"),
                value: None,
                color: None,
            }
        );
        assert_eq!(
            recs[2],
            Record::ZoneValue {
                value: ZoneValue::I64(-3)
            }
        );
        assert_eq!(recs[3], Record::ZoneColor { color: 0xABCDEF });
        assert_eq!(
            recs[4],
            Record::ZoneEnd {
                tick: 102,
                unterminated: true
            }
        );
    }
}
