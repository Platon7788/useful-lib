//! Файл захвата `.prof` (SPEC §3.5): заголовок, кадры блоков (по
//! умолчанию — в сегментах LZ4 по ~256 КиБ), кадр индекса, футер.
//!
//! [`StreamRecorder`] пишет живой поток по мере сливов (синк профайлера
//! или ручной [`StreamRecorder::push`]); [`save_capture`] перекодирует
//! готовый [`Capture`]; [`load_capture`] читает файл — и с футером, и без
//! (крах записи: до последнего целого кадра); [`file_index`] отдаёт
//! индекс из футера или восстанавливает его сканированием.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::capture::{
    Capture, Lane, LockWaitSpan, MemEvent, MemEventKind, SeriesKind, Zone, mem_flags,
};
use crate::control::{CallsiteState, ControlRecord, StateReason};
use crate::format::{
    AllocRecord, BlockMeta, BlockWriter, FOOTER_COMPRESSED, FileIndex, FormatError, FrameEvent,
    IndexAnnotation, IndexBlock, IndexFrame, LOST_SPANS_PER_RECORD, LockOp, MAX_BLOCK_BYTES,
    ReallocRecord, STREAM_MAGIC, StreamInfo, StreamItem, put_block_frame, put_index_and_footer,
    read_footer, scan_stream,
};
use crate::location::LocationId;
use crate::sink::Sink;
use crate::snapshot::Snapshot;

/// Сжатие блоков файла.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum Compression {
    /// Кадры `BLOCK` без сжатия.
    #[cfg_attr(not(feature = "compress"), default)]
    None,
    /// Сегменты LZ4 (фича `compress`, по умолчанию).
    #[cfg(feature = "compress")]
    #[default]
    Lz4,
}

/// Настройки [`StreamRecorder`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RecorderOptions {
    /// Сжатие блоков.
    pub compression: Compression,
    /// Как часто сбрасывать накопленное на диск (сегмент LZ4 и буфер
    /// записи): столько данных теряется при `kill -9`. `Duration::MAX` —
    /// только по размеру сегмента и при закрытии.
    pub flush_interval: Duration,
}

impl Default for RecorderOptions {
    fn default() -> Self {
        Self {
            compression: Compression::default(),
            flush_interval: Duration::from_millis(100),
        }
    }
}

/// Блок, ждущий записи в сегменте.
#[derive(Debug)]
struct Pending {
    stream_id: u32,
    meta: BlockMeta,
}

/// Писатель потока в `W`: заголовок сразу, затем кадры блоков по мере
/// поступления, в конце ([`StreamRecorder::close`] / `finish`) — индекс и
/// футер. Сам по себе — синк профайлера ([`crate::Profiler::add_sink`],
/// [`crate::Profiler::record_to_file`]).
///
/// Ошибки ввода-вывода внутри синка не паникуют: запись
/// останавливается, ошибка доступна через [`StreamRecorder::error`].
#[derive(Debug)]
pub struct StreamRecorder<W: Write = Vec<u8>> {
    out: Option<W>,
    pos: u64,
    options: RecorderOptions,
    index: FileIndex,
    segment: Vec<u8>,
    pending: Vec<Pending>,
    buf: Vec<u8>,
    last_flush: Instant,
    /// Есть записанное после последнего сброса.
    unflushed: bool,
    locations_sent: usize,
    plots_sent: usize,
    threads_sent: HashMap<u32, Arc<str>>,
    writer: BlockWriter,
    closed: bool,
    error: Option<io::Error>,
}

impl StreamRecorder<Vec<u8>> {
    /// Запись в память с настройками по умолчанию.
    #[must_use]
    pub fn new(info: &StreamInfo) -> Self {
        Self::in_memory(info, RecorderOptions::default())
    }

    /// Запись в память.
    #[must_use]
    pub fn in_memory(info: &StreamInfo, options: RecorderOptions) -> Self {
        let mut out = Vec::new();
        info.encode(&mut out);
        let pos = out.len() as u64;
        Self::start(out, pos, options)
    }

    /// Записанные байты (без несброшенного сегмента) — читаются как файл
    /// без футера.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.out.as_deref().unwrap_or(&[])
    }
}

impl StreamRecorder<BufWriter<File>> {
    /// Создать файл `path` с настройками по умолчанию (lz4, сброс раз в
    /// 100 мс).
    ///
    /// # Errors
    ///
    /// Не удалось создать файл или записать заголовок.
    pub fn create(path: impl AsRef<Path>, info: &StreamInfo) -> io::Result<Self> {
        let file = File::create(path)?;
        Self::with_writer(
            BufWriter::with_capacity(1 << 18, file),
            info,
            RecorderOptions::default(),
        )
    }
}

impl<W: Write> StreamRecorder<W> {
    /// Писатель поверх `out`: сразу пишет заголовок `info`.
    ///
    /// # Errors
    ///
    /// Ошибка записи заголовка.
    pub fn with_writer(
        mut out: W,
        info: &StreamInfo,
        options: RecorderOptions,
    ) -> io::Result<Self> {
        let mut header = Vec::new();
        info.encode(&mut header);
        out.write_all(&header)?;
        Ok(Self::start(out, header.len() as u64, options))
    }

    /// `pos` — сколько уже записано в `out` (заголовок): от него считаются
    /// смещения индекса.
    fn start(out: W, pos: u64, options: RecorderOptions) -> Self {
        Self {
            out: Some(out),
            pos,
            options,
            index: FileIndex::default(),
            segment: Vec::new(),
            pending: Vec::new(),
            buf: Vec::new(),
            last_flush: Instant::now(),
            unflushed: false,
            locations_sent: 0,
            plots_sent: 0,
            threads_sent: HashMap::new(),
            writer: BlockWriter::new(),
            closed: false,
            error: None,
        }
    }

    /// Байт отдано писателю (без несброшенного сегмента).
    #[must_use]
    pub fn len(&self) -> u64 {
        self.pos
    }

    /// Ни одного блока.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.blocks.is_empty() && self.pending.is_empty()
    }

    /// Первая ошибка записи (после неё запись остановлена).
    #[must_use]
    pub fn error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }

    /// Закрыт (индекс и футер записаны).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Добавить пользовательскую аннотацию (попадёт в индекс при
    /// закрытии).
    pub fn annotate(&mut self, annotation: IndexAnnotation) {
        self.index.annotations.push(annotation);
    }

    /// Дописать слив. Определения, которых файл ещё не видел (колсайты,
    /// графики, потоки), дописываются системным блоком — файл
    /// самодостаточен при любом моменте старта записи.
    pub fn push(&mut self, snapshot: &Snapshot) {
        if self.closed || self.error.is_some() {
            return;
        }
        self.write_defs(snapshot);
        for block in &snapshot.blocks {
            let meta = if block.meta.records == 0 && !block.bytes.is_empty() {
                BlockMeta::scan(&block.bytes)
            } else {
                block.meta.clone()
            };
            self.write_block(block.stream_id, &block.bytes, meta);
        }
        self.unflushed = true;
        if self.last_flush.elapsed() >= self.options.flush_interval {
            let _ = self.flush();
        }
    }

    fn write_defs(&mut self, snapshot: &Snapshot) {
        let new_locations = snapshot.locations.len() > self.locations_sent;
        let new_plots = snapshot.plots.len() > self.plots_sent;
        let new_threads = snapshot.threads.iter().any(|t| {
            self.threads_sent
                .get(&t.stream_id)
                .is_none_or(|n| !Arc::ptr_eq(n, &t.name) && **n != *t.name)
        });
        if !(new_locations || new_plots || new_threads) {
            return;
        }
        let mut w = std::mem::take(&mut self.writer);
        let mut open = false;
        let roll = |this: &mut Self, w: &mut BlockWriter, open: &mut bool| {
            if *open && w.len() + 4096 <= MAX_BLOCK_BYTES {
                return;
            }
            if *open {
                let (bytes, meta) = w.finish_with_meta();
                this.write_block(0, &bytes, meta);
            }
            w.begin(Vec::new(), 0, 0, 0);
            *open = true;
        };
        for (i, loc) in snapshot
            .locations
            .iter()
            .enumerate()
            .skip(self.locations_sent)
        {
            roll(self, &mut w, &mut open);
            let id = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
            w.def_callsite(id, loc);
        }
        self.locations_sent = self.locations_sent.max(snapshot.locations.len());
        for (id, def) in snapshot.plots.iter().skip(self.plots_sent) {
            roll(self, &mut w, &mut open);
            w.def_plot(*id, def);
        }
        self.plots_sent = self.plots_sent.max(snapshot.plots.len());
        for t in snapshot.threads.iter() {
            let known = self.threads_sent.get(&t.stream_id);
            if known.is_some_and(|n| Arc::ptr_eq(n, &t.name) || **n == *t.name) {
                continue;
            }
            roll(self, &mut w, &mut open);
            w.def_thread(t.stream_id, t.os_tid, &t.name);
            self.threads_sent.insert(t.stream_id, Arc::clone(&t.name));
        }
        if open {
            let (bytes, meta) = w.finish_with_meta();
            self.write_block(0, &bytes, meta);
        }
        self.writer = w;
    }

    /// Записать один блок (кадр или место в сегменте).
    pub fn write_block(&mut self, stream_id: u32, bytes: &[u8], meta: BlockMeta) {
        if self.closed || self.error.is_some() {
            return;
        }
        match self.options.compression {
            Compression::None => {
                let offset = self.pos;
                self.buf.clear();
                put_block_frame(&mut self.buf, bytes);
                let buf = std::mem::take(&mut self.buf);
                self.write_raw(&buf);
                self.buf = buf;
                self.note_block(stream_id, offset, meta);
            }
            #[cfg(feature = "compress")]
            Compression::Lz4 => {
                let frame = bytes.len() + crate::format::FRAME_HEADER_BYTES;
                if !self.segment.is_empty()
                    && self.segment.len() + frame > crate::format::SEGMENT_BYTES
                {
                    self.flush_segment();
                }
                put_block_frame(&mut self.segment, bytes);
                self.pending.push(Pending { stream_id, meta });
            }
        }
    }

    fn note_block(&mut self, stream_id: u32, offset: u64, meta: BlockMeta) {
        self.index.blocks.push(IndexBlock {
            stream_id,
            offset,
            first_tick: meta.first_tick,
            last_tick: meta.last_tick,
            records: meta.records,
        });
        for f in meta.frames {
            self.index.frames.push(IndexFrame {
                frame_set: f.frame_set,
                event: f.event,
                tick: f.tick,
                offset,
            });
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if self.error.is_some() {
            return;
        }
        let Some(out) = self.out.as_mut() else { return };
        match out.write_all(bytes) {
            Ok(()) => self.pos += bytes.len() as u64,
            Err(err) => self.error = Some(err),
        }
    }

    /// Сжать и записать накопленный сегмент.
    fn flush_segment(&mut self) {
        if self.segment.is_empty() {
            return;
        }
        let offset = self.pos;
        self.buf.clear();
        #[cfg(feature = "compress")]
        crate::format::put_lz4_frame(&mut self.buf, &self.segment);
        #[cfg(not(feature = "compress"))]
        self.buf.extend_from_slice(&self.segment);
        let buf = std::mem::take(&mut self.buf);
        self.write_raw(&buf);
        self.buf = buf;
        self.segment.clear();
        for p in std::mem::take(&mut self.pending) {
            self.note_block(p.stream_id, offset, p.meta);
        }
    }

    /// Сбросить накопленный сегмент и буфер писателя.
    ///
    /// # Errors
    ///
    /// Ошибка записи (или ранее случившаяся).
    pub fn flush(&mut self) -> io::Result<()> {
        self.last_flush = Instant::now();
        self.unflushed = false;
        self.flush_segment();
        if let Some(err) = &self.error {
            return Err(io::Error::new(err.kind(), err.to_string()));
        }
        if let Some(out) = self.out.as_mut()
            && let Err(err) = out.flush()
        {
            let copy = io::Error::new(err.kind(), err.to_string());
            self.error = Some(err);
            return Err(copy);
        }
        Ok(())
    }

    /// Дописать индекс и футер и сбросить писатель. Повторный вызов —
    /// ничего не делает.
    ///
    /// # Errors
    ///
    /// Ошибка записи (или ранее случившаяся).
    pub fn close(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.flush_segment();
        let flags = if self.index.blocks.is_empty() || self.options.compression == Compression::None
        {
            0
        } else {
            FOOTER_COMPRESSED
        };
        let index = self.index.encode();
        self.buf.clear();
        put_index_and_footer(&mut self.buf, self.pos, &index, flags);
        let buf = std::mem::take(&mut self.buf);
        self.write_raw(&buf);
        self.closed = true;
        self.flush()
    }

    /// Закрыть и забрать писатель.
    ///
    /// # Errors
    ///
    /// Ошибка записи.
    pub fn finish(mut self) -> io::Result<W> {
        self.close()?;
        self.out
            .take()
            .ok_or_else(|| io::Error::other("писатель уже отдан"))
    }
}

impl<W: Write + Send> Sink for StreamRecorder<W> {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        self.push(snapshot);
    }

    fn on_idle(&mut self) {
        // Данных нет, но записанное раньше ждёт сброса по времени: без
        // этого хвост перед простоем лежал бы в памяти до следующих
        // данных (и терялся бы при `kill -9`).
        if self.unflushed
            && !self.closed
            && self.error.is_none()
            && self.last_flush.elapsed() >= self.options.flush_interval
        {
            let _ = self.flush();
        }
    }

    fn on_sleep(&mut self) {
        // Коллектор засыпает без таймера: следующего `on_idle` не будет
        // до новых данных — сбросить хвост сейчас, не дожидаясь
        // `flush_interval` (`Duration::MAX` — сброс по времени выключен
        // явно: только по размеру и при закрытии).
        if self.unflushed
            && !self.closed
            && self.error.is_none()
            && self.options.flush_interval != Duration::MAX
        {
            let _ = self.flush();
        }
    }

    fn on_close(&mut self) {
        let _ = self.close();
    }
}

// ── Сохранение готового захвата ─────────────────────────────────────────

/// Сохранить историю в формате `.prof` (сжатие по умолчанию).
///
/// Зоны перекодируются из индекса обратно в поток: начала/концы по
/// времени, текст/число/цвет — `ZoneBeginEx`; сообщения, кадры, точки
/// графиков и программные аннотации — в потоке **своего** потока ОС;
/// пользовательские аннотации — в индекс. Открытые зоны остаются
/// открытыми. Служебные записи §4.6 — в системном потоке: настройки
/// записи, состояние колсайтов на начало истории (снимками), журнал смен,
/// агрегаты фильтра `min_zone_ns`.
///
/// Учёт памяти: события — в потоках своих потоков ОС по времени, с явным
/// колсайтом зоны (приписка переживает файл точно); стеки, модули и
/// перезапуски учёта — в системном потоке; живые выделения из-за начала
/// истории (их события срезаны удержанием) — снимком `MemAlloc` в
/// системном потоке с потоком и зоной. Выравнивание блоков история не
/// хранит — в файле 0.
///
/// # Errors
///
/// Ошибка записи `w`.
pub fn save_capture(capture: &Capture, w: &mut impl Write) -> io::Result<()> {
    save_capture_with(capture, w, RecorderOptions::default())
}

/// Событие потока при сохранении (кроме зон).
#[derive(Copy, Clone)]
enum Ev {
    Message(usize),
    Frame(LocationId, FrameEvent),
    Plot(usize, usize),
    Annotation(usize),
    /// Событие блокировки: событие, блокировка, экземпляр.
    Lock(LockOp, LocationId, u32),
    /// «Ждёт» со стеком места ожидания: блокировка, экземпляр, стек.
    LockWait(LocationId, u32, u32),
    /// «Отпущена» с флагом «конец потерян» (`LockHold::lost_end`).
    LockLost(LocationId, u32),
    /// Событие памяти (номер в `Capture::mem().events()`).
    Mem(usize),
}

/// [`save_capture`] с настройками записи.
///
/// # Errors
///
/// Ошибка записи `w`.
pub fn save_capture_with(
    capture: &Capture,
    w: &mut impl Write,
    options: RecorderOptions,
) -> io::Result<()> {
    let all = capture.with_all_locks();
    let capture = all.as_ref().unwrap_or(capture);
    let info = capture.info().cloned().unwrap_or_default();
    let options = RecorderOptions {
        flush_interval: Duration::MAX,
        ..options
    };
    let mut rec = StreamRecorder::with_writer(w, &info, options)?;
    let mut writer = BlockWriter::new();

    // Первым — что это сохранённая история: оборванная, она узнаётся по
    // отсутствию футера. Места потерь — до событий, чтобы обрыв их не
    // отрезал; без них загрузка сочла бы ненадёжной всю историю. Потери
    // были, а где — неизвестно (выбросил транспорт) — пустая запись.
    let mut sys = Blocks::new(0);
    // Наименьший тик не раньше среза: начатое на самом срезе остаётся после
    // него, и повторное сохранение среза не сдвигает.
    let since = match capture.lock_cut_ns() {
        0 => 0,
        t => info.ns_to_ticks(t),
    };
    sys.writer(&mut writer, &mut rec)
        .saved_history(capture.is_cut(), since);
    let integrity = capture.integrity();
    let counted = [
        integrity.dropped_events,
        integrity.lost_blocks,
        integrity.transport_dropped_blocks,
    ] != [0; 3];
    let lost = capture
        .lost_lock_spans()
        .or_else(|| counted.then(|| vec![(0, &[][..])]));
    let joined = capture.joined_lock_spans();
    let joined = (!joined.is_empty()).then_some((0, &joined[..]));
    let ticks = |&(from, to): &(u64, u64)| (info.ns_to_ticks(from), info.ns_to_ticks(to));
    for (thread, spans) in lost.into_iter().flatten().chain(joined) {
        let empty = spans.is_empty().then_some(spans);
        for part in spans.chunks(LOST_SPANS_PER_RECORD).chain(empty) {
            sys.writer(&mut writer, &mut rec)
                .lock_losses(thread, part.iter().map(ticks));
        }
    }

    // Определения.
    for (i, loc) in capture.locations().iter().enumerate() {
        let id = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
        sys.writer(&mut writer, &mut rec).def_callsite(id, loc);
        if let Some(def) = capture.plot_def(id) {
            sys.writer(&mut writer, &mut rec).def_plot(id, &def);
        }
    }
    for lane in capture.lanes() {
        sys.writer(&mut writer, &mut rec)
            .def_thread(lane.thread_id(), lane.os_tid(), lane.name());
    }
    for text in capture.app_info() {
        sys.writer(&mut writer, &mut rec).app_info(text);
    }
    for &(tick, os_ns) in capture.clock_calibration() {
        sys.writer(&mut writer, &mut rec).clock_calib(tick, os_ns);
    }
    for record in control_records(capture, &info) {
        let (kind, payload) = record.encode();
        sys.writer(&mut writer, &mut rec).raw(kind, &payload);
    }
    let mem = capture.mem();
    for m in mem.modules() {
        sys.writer(&mut writer, &mut rec).def_module_with(
            m.id,
            m.base,
            m.size,
            &m.path,
            &m.identity,
        );
    }
    for id in 1..=u32::try_from(mem.callstack_count()).unwrap_or(u32::MAX) {
        if let Some(frames) = mem.callstack(id) {
            sys.writer(&mut writer, &mut rec).def_callstack(id, frames);
        }
    }
    for &(t, sample) in mem.epochs() {
        sys.writer(&mut writer, &mut rec)
            .mem_sample_mark(info.ns_to_ticks(t), sample);
    }
    // Живые выделения из-за начала истории: их событий в истории нет.
    let first_event = mem.events().first().map_or(u64::MAX, |e| e.time_ns);
    let mut old: Vec<_> = mem.live().filter(|a| a.time_ns < first_event).collect();
    old.sort_by_key(|a| (a.time_ns, a.ptr));
    for a in old {
        sys.writer(&mut writer, &mut rec).mem_alloc(
            info.ns_to_ticks(a.time_ns),
            &AllocRecord {
                ptr: a.ptr,
                size: a.size,
                align: 0,
                pool: a.pool,
                callstack: a.stack,
                weight: a.bytes,
                space: a.space,
                zone: a.callsite.raw(),
                thread: a.thread,
            },
        );
    }

    // События по потокам: кадры, точки, сообщения, аннотации.
    let mut events: HashMap<u32, Vec<(u64, Ev)>> = HashMap::new();
    for lane in capture.lanes() {
        let list = events.entry(lane.thread_id()).or_default();
        for (i, m) in lane.messages().iter().enumerate() {
            list.push((m.time_ns, Ev::Message(i)));
        }
    }
    for (loc, t, thread, event) in capture.frame_events() {
        events
            .entry(thread)
            .or_default()
            .push((t, Ev::Frame(loc, event)));
    }
    for (s, series) in capture.series().iter().enumerate() {
        for (i, &(t, _)) in series.points().iter().enumerate() {
            let thread = series.thread_of(i).unwrap_or(0);
            events.entry(thread).or_default().push((t, Ev::Plot(s, i)));
        }
    }
    for (thread, list) in lock_events(capture) {
        events.entry(thread).or_default().extend(list);
    }
    // События памяти — в потоке своего потока ОС. Прежний блок
    // перевыделения пишется вместе с новым (`MemRealloc`); освобождения,
    // выведенные анализом (`MISSED`), не пишутся — перечитывание выведет
    // их снова.
    let pairs = realloc_pairs(capture);
    for (i, e) in capture.mem().events().iter().enumerate() {
        let paired_free =
            e.kind == MemEventKind::ReallocFree && pairs.contains(&(e.thread, e.time_ns));
        if e.flags & mem_flags::MISSED != 0 || paired_free {
            continue;
        }
        events
            .entry(e.thread)
            .or_default()
            .push((e.time_ns, Ev::Mem(i)));
    }
    for (i, a) in capture.annotations().iter().enumerate() {
        if a.user {
            rec.annotate(IndexAnnotation {
                start_tick: info.ns_to_ticks(a.start_ns),
                end_tick: info.ns_to_ticks(a.end_ns),
                color: a.color,
                text: a.text.clone(),
            });
        } else {
            events
                .entry(a.thread_id)
                .or_default()
                .push((a.start_ns, Ev::Annotation(i)));
        }
    }
    for list in events.values_mut() {
        list.sort_by_key(|e| e.0);
    }
    // Системный поток: события без потока ОС (старые файлы).
    if let Some(list) = events.get(&0) {
        for &(t, ev) in list {
            emit_event(capture, None, t, ev, &info, &mut sys, &mut writer, &mut rec);
        }
    }
    sys.flush(&mut writer, &mut rec);

    for lane in capture.lanes() {
        let mut blocks = Blocks::new(lane.thread_id());
        blocks.dropped = lane.dropped_events();
        let list = events.get(&lane.thread_id()).map_or(&[][..], Vec::as_slice);
        encode_lane(
            capture,
            lane,
            list,
            &info,
            &mut blocks,
            &mut writer,
            &mut rec,
        );
        if lane.is_exited() {
            blocks
                .writer(&mut writer, &mut rec)
                .thread_exit(lane.thread_id());
        }
        blocks.flush(&mut writer, &mut rec);
    }
    // Потоки, у которых есть события, но нет дорожки.
    let mut orphans: Vec<u32> = events
        .keys()
        .copied()
        .filter(|&t| t != 0 && capture.lane(t).is_none())
        .collect();
    orphans.sort_unstable();
    for thread in orphans {
        let mut blocks = Blocks::new(thread);
        for &(t, ev) in &events[&thread] {
            emit_event(
                capture,
                None,
                t,
                ev,
                &info,
                &mut blocks,
                &mut writer,
                &mut rec,
            );
        }
        blocks.flush(&mut writer, &mut rec);
    }
    // Абсолютные итоги только ПОСЛЕ всех переупакованных событий: max
    // объединяет восстановленные dropped/orphan, не удваивая их. После
    // загрузки новые живые потери прибавляются к уже объединённым итогам.
    if integrity != crate::capture::Integrity::default() {
        sys.writer(&mut writer, &mut rec)
            .capture_integrity(crate::format::SavedIntegrity {
                dropped_events: integrity.dropped_events,
                orphan_zones: integrity.orphan_zones,
                unmatched_ends: integrity.unmatched_ends,
                malformed_records: integrity.malformed_records,
                lost_blocks: integrity.lost_blocks,
                transport_dropped_blocks: integrity.transport_dropped_blocks,
                text_storage_losses: integrity.text_storage_losses,
            });
    }
    sys.flush(&mut writer, &mut rec);
    rec.close()?;
    if let Some(err) = rec.error.take() {
        return Err(err);
    }
    Ok(())
}

/// Записи блокировок по потокам, по времени. Записей одного момента может
/// быть несколько (шаг часов, передача без паузы), и порядок решает, что
/// прочтёт загрузка. Внутри момента поток сначала получает то, чего ждал
/// раньше, потом отпускает взятое раньше, потом идут захваты без ожидания
/// (с нулевым ожиданием перед своим захватом и нулевым удержанием —
/// вместе с «отпущена»), последним — начало долгого ожидания.
fn lock_events(capture: &Capture) -> HashMap<u32, Vec<(u64, Ev)>> {
    const AWAITED: u8 = 0;
    const RELEASED: u8 = 1;
    const TAKEN: u8 = 2;
    const WAITING: u8 = 3;
    let mut out: HashMap<u32, Vec<(u64, u8, Ev)>> = HashMap::new();
    for track in capture.locks() {
        let key = track.key();
        let lock = |op| Ev::Lock(op, key.lock, key.instance);
        // «Ждёт» и место захвата ожидания.
        let wait_records = |w: &LockWaitSpan, rank: u8| {
            let wait = Ev::LockWait(key.lock, key.instance, w.callstack.raw());
            let mark = w.site.map(|site| lock(LockOp::Mark { site }));
            let start = w.start_ns;
            std::iter::once(wait)
                .chain(mark)
                .map(move |ev| (start, rank, ev))
        };
        // Нулевые ожидания — перед своим захватом того же момента (без него
        // не пишутся: «ждёт» без «захвачена» прочлось бы как идущее).
        let mut instant: HashMap<(u32, u64), VecDeque<&LockWaitSpan>> = HashMap::new();
        // Идущие ожидания — «ждёт» без «захвачена»: перечитанная история
        // покажет их идущими.
        for w in track.waits().iter().chain(track.ongoing_waits()) {
            if w.start_ns == w.end_ns {
                instant
                    .entry((w.thread_id, w.start_ns))
                    .or_default()
                    .push_back(w);
            } else {
                out.entry(w.thread_id)
                    .or_default()
                    .extend(wait_records(w, WAITING));
            }
        }
        // «Отпущена» без захвата: по ней загрузка, как и живой приём, не
        // станет угадывать держателя.
        for h in track.hidden() {
            let list = out.entry(h.thread_id).or_default();
            list.push((h.end_ns, RELEASED, lock(LockOp::Release)));
        }
        for h in track.holds() {
            let list = out.entry(h.thread_id).or_default();
            let taken = if h.waited_ns > 0 { AWAITED } else { TAKEN };
            if taken == TAKEN
                && let Some(waits) = instant.get_mut(&(h.thread_id, h.start_ns))
                && let Some(w) = waits.pop_front()
            {
                list.extend(wait_records(w, TAKEN));
            }
            list.push((h.start_ns, taken, lock(LockOp::Obtain { shared: h.shared })));
            if h.end_ns != crate::capture::OPEN {
                let release = if h.lost_end {
                    Ev::LockLost(key.lock, key.instance)
                } else {
                    lock(LockOp::Release)
                };
                let rank = if h.end_ns == h.start_ns {
                    taken
                } else {
                    RELEASED
                };
                list.push((h.end_ns, rank, release));
            }
        }
    }
    out.into_iter()
        .map(|(thread, mut list)| {
            list.sort_by_key(|e| (e.0, e.1));
            let list = list.into_iter().map(|(t, _, ev)| (t, ev)).collect();
            (thread, list)
        })
        .collect()
}

/// Служебные записи §4.6 истории: настройки записи, состояние колсайтов
/// на начало истории (снимками — заданы раньше), журнал смен, агрегаты
/// фильтра `min_zone_ns`. Перечитанная история знает то же, что эта.
fn control_records(capture: &Capture, info: &StreamInfo) -> Vec<ControlRecord> {
    let span = |ns: u64| info.ns_to_ticks(ns).saturating_sub(info.epoch_ticks);
    let mut out = Vec::new();
    if let Some(s) = capture.recording_settings() {
        out.push(ControlRecord::RecordingConfig {
            tick: info.ns_to_ticks(s.since_ns),
            min_zone_ns: s.min_zone_ns,
            on_demand: s.on_demand,
            auto_mute: s.auto_mute,
        });
    }
    // Состояние на начало: для колсайтов из журнала — «откуда» их первой
    // смены, для остальных — текущее.
    let changes = capture.state_changes();
    let start = info.ns_to_ticks(capture.start_ns());
    let snapshot = |callsite, state, stats: Option<(f64, f64)>| ControlRecord::CallsiteState {
        tick: start,
        callsite,
        state,
        reason: StateReason::Snapshot,
        rate: stats.map(|s| s.0),
        mean_ns: stats.map(|s| s.1),
    };
    let mut initial = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for c in changes {
        if seen.insert(c.callsite) && c.from != CallsiteState::On {
            initial.push((c.callsite, snapshot(c.callsite, c.from, None)));
        }
    }
    for (id, c) in capture.restricted_callsites() {
        if !seen.contains(&id) {
            initial.push((id, snapshot(id, c.state, c.rate.zip(c.mean_ns))));
        }
    }
    initial.sort_by_key(|x| x.0.raw());
    out.extend(initial.into_iter().map(|x| x.1));
    for c in changes {
        out.push(ControlRecord::CallsiteState {
            tick: info.ns_to_ticks(c.time_ns),
            callsite: c.callsite,
            state: c.to,
            reason: c.reason,
            rate: c.rate,
            mean_ns: c.mean_ns,
        });
    }
    let mut filtered: Vec<_> = capture.filtered_zones_all().collect();
    filtered.sort_by_key(|x| x.0.raw());
    for (callsite, f) in filtered {
        out.push(ControlRecord::FilteredZones {
            callsite,
            count: f.count,
            total_ticks: span(f.total_ns),
            max_ticks: span(f.max_ns),
        });
    }
    out
}

/// Блоки одного потока при сохранении.
struct Blocks {
    stream_id: u32,
    seq: u64,
    open: bool,
    dropped: u64,
}

impl Blocks {
    fn new(stream_id: u32) -> Self {
        Self {
            stream_id,
            seq: 0,
            open: false,
            dropped: 0,
        }
    }

    fn writer<'w, W: Write>(
        &mut self,
        w: &'w mut BlockWriter,
        rec: &mut StreamRecorder<W>,
    ) -> &'w mut BlockWriter {
        if self.open && w.len() > MAX_BLOCK_BYTES - 4096 {
            self.flush(w, rec);
        }
        if !self.open {
            w.begin(
                Vec::new(),
                self.stream_id,
                self.seq,
                std::mem::take(&mut self.dropped),
            );
            self.seq += 1;
            self.open = true;
        }
        w
    }

    fn flush<W: Write>(&mut self, w: &mut BlockWriter, rec: &mut StreamRecorder<W>) {
        if self.open {
            self.open = false;
            let (bytes, meta) = w.finish_with_meta();
            rec.write_block(self.stream_id, &bytes, meta);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_event<W: Write>(
    capture: &Capture,
    lane: Option<&Lane>,
    t: u64,
    ev: Ev,
    info: &StreamInfo,
    blocks: &mut Blocks,
    w: &mut BlockWriter,
    rec: &mut StreamRecorder<W>,
) {
    let tick = info.ns_to_ticks(t);
    match ev {
        Ev::Message(i) => {
            if let Some(lane) = lane
                && let Some(m) = lane.messages().get(i)
            {
                blocks
                    .writer(w, rec)
                    .message_stacked_status(
                        tick,
                        m.level,
                        m.color,
                        m.location,
                        lane.message_text(m),
                        m.callstack.raw(),
                        lane.message_text_status(m),
                    )
                    .expect("статус сохранённого сообщения");
            }
        }
        Ev::Frame(loc, event) => {
            let bw = blocks.writer(w, rec);
            match event {
                FrameEvent::Mark => bw.frame_mark(tick, loc),
                FrameEvent::Start => bw.frame_start(tick, loc),
                FrameEvent::End => bw.frame_end(tick, loc),
            }
        }
        Ev::Plot(s, i) => {
            let series = &capture.series()[s];
            let v = series.points()[i].1;
            // Счётчик в потоке — приросты; первая точка — абсолютное
            // значение, чтобы уровень пережил удаление старой истории.
            let counter = series.kind() == SeriesKind::Counter;
            let value = if counter && i > 0 { series.delta(i) } else { v };
            blocks
                .writer(w, rec)
                .plot(tick, series.location(), value, counter);
        }
        Ev::Lock(op, lock, instance) => {
            blocks.writer(w, rec).lock(op, tick, lock, instance);
        }
        Ev::LockWait(lock, instance, stack) => {
            blocks.writer(w, rec).lock_wait(tick, lock, instance, stack);
        }
        Ev::LockLost(lock, instance) => {
            blocks
                .writer(w, rec)
                .lock_release_lost(tick, lock, instance);
        }
        Ev::Annotation(i) => {
            if let Some(a) = capture.annotations().get(i) {
                blocks.writer(w, rec).annotation(
                    tick,
                    info.ns_to_ticks(a.end_ns),
                    a.color,
                    &a.text,
                );
            }
        }
        Ev::Mem(i) => {
            if let Some(e) = capture.mem().events().get(i) {
                emit_mem(capture, e, info, blocks.writer(w, rec));
            }
        }
    }
}

/// Прежние блоки перевыделений, у которых есть новый: `(поток, момент
/// освобождения)`.
fn realloc_pairs(capture: &Capture) -> std::collections::HashSet<(u32, u64)> {
    capture
        .mem()
        .events()
        .iter()
        .filter(|e| e.kind == MemEventKind::ReallocAlloc)
        .map(|e| (e.thread, e.alloc_ns))
        .collect()
}

/// Событие памяти истории — записью потока (с явным колсайтом зоны).
fn emit_mem(capture: &Capture, e: &MemEvent, info: &StreamInfo, w: &mut BlockWriter) {
    let tick = info.ns_to_ticks(e.time_ns);
    match e.kind {
        MemEventKind::Alloc => w.mem_alloc(
            tick,
            &AllocRecord {
                ptr: e.ptr,
                size: e.size,
                align: 0,
                pool: e.pool,
                callstack: e.stack,
                weight: e.bytes,
                space: e.space(),
                zone: e.callsite.raw(),
                thread: 0,
            },
        ),
        MemEventKind::Free | MemEventKind::ReallocFree => {
            w.mem_free(tick, e.ptr, e.space(), e.callsite.raw());
        }
        MemEventKind::ReallocAlloc => {
            // Прежний блок — событие `ReallocFree` того же потока в момент
            // освобождения; нет (адрес был неизвестен) — адрес 0.
            let events = capture.mem().events();
            let lo = events.partition_point(|x| x.time_ns < e.alloc_ns);
            let hi = events.partition_point(|x| x.time_ns <= e.alloc_ns);
            let old = events
                .slice(lo..hi.max(lo))
                .iter()
                .find(|x| x.kind == MemEventKind::ReallocFree && x.thread == e.thread)
                .map_or(0, |x| x.ptr);
            w.mem_realloc(
                tick,
                &ReallocRecord {
                    old_ptr: old,
                    new_ptr: e.ptr,
                    new_size: e.size,
                    align: 0,
                    pool: e.pool,
                    callstack: e.stack,
                    free_tick: info.ns_to_ticks(e.alloc_ns),
                    weight: e.bytes,
                    space: e.space(),
                    zone: e.callsite.raw(),
                },
            );
        }
    }
}

/// Зоны дорожки обратно в поток: обход в глубину по спискам глубин,
/// события потока — по времени между началами и концами зон.
#[allow(clippy::too_many_arguments)]
fn encode_lane<W: Write>(
    capture: &Capture,
    lane: &Lane,
    events: &[(u64, Ev)],
    info: &StreamInfo,
    blocks: &mut Blocks,
    w: &mut BlockWriter,
    rec: &mut StreamRecorder<W>,
) {
    let depths = lane.depth_count();
    let mut ptr = vec![0usize; depths];
    let mut stack: Vec<Zone> = Vec::new();
    let mut next = 0usize;
    let mut emit_until =
        |until: u64, w: &mut BlockWriter, rec: &mut StreamRecorder<W>, blocks: &mut Blocks| {
            while next < events.len() && events[next].0 <= until {
                let (t, ev) = events[next];
                emit_event(capture, Some(lane), t, ev, info, blocks, w, rec);
                next += 1;
            }
        };
    loop {
        let d = stack.len();
        let candidate = (d < depths)
            .then(|| lane.zones(d).get(ptr[d]))
            .flatten()
            .filter(|z| match stack.last() {
                None => true,
                // Ребёнок — зона следующей глубины, вложенная в родителя.
                Some(parent) => {
                    parent.is_open()
                        || (z.start_ns >= parent.start_ns
                            && !z.is_open()
                            && z.end_ns <= parent.end_ns)
                }
            });
        if let Some(zone) = candidate {
            emit_until(zone.start_ns, w, rec, blocks);
            let tick = info.ns_to_ticks(zone.start_ns);
            blocks
                .writer(w, rec)
                .zone_begin_stacked_status(
                    tick,
                    zone.location,
                    lane.arg(zone),
                    lane.zone_value(zone),
                    lane.zone_color(zone),
                    lane.zone_callstack(zone).map_or(0, |s| s.raw()),
                    lane.arg_status(zone).unwrap_or_default(),
                )
                .expect("статус сохранённого аргумента");
            ptr[d] += 1;
            stack.push(*zone);
            continue;
        }
        let Some(top) = stack.pop() else { break };
        if top.is_open() {
            // Открытая зона: её дети уже выписаны, конца нет.
            continue;
        }
        emit_until(top.end_ns, w, rec, blocks);
        blocks
            .writer(w, rec)
            .zone_end(info.ns_to_ticks(top.end_ns), top.is_orphan());
    }
    emit_until(u64::MAX, w, rec, blocks);
}

// ── Загрузка ────────────────────────────────────────────────────────────

/// Загрузить `.prof` (или поток без футера).
///
/// # Errors
///
/// Не тот формат или испорченный заголовок. Испорченный хвост не
/// ошибка: загружается всё до него, а
/// [`Integrity::is_complete`](crate::capture::Integrity::is_complete) —
/// `false`.
pub fn load_capture(bytes: &[u8]) -> Result<Capture, FormatError> {
    StreamInfo::decode(bytes)?;
    let mut capture = Capture::new();
    match capture.ingest_stream(bytes) {
        Ok(()) | Err(FormatError::Truncated) => Ok(capture),
        Err(err) => Err(err),
    }
}

/// Индекс файла: из футера, а если футера нет или он испорчен —
/// восстановленный сканированием (блоки, события кадров; аннотаций
/// пользователя без футера нет).
///
/// # Errors
///
/// Не поток prof-core.
pub fn file_index(bytes: &[u8]) -> Result<FileIndex, FormatError> {
    if !bytes.starts_with(&STREAM_MAGIC) {
        return Err(FormatError::BadMagic);
    }
    let (_, header) = StreamInfo::decode(bytes)?;
    if let Some(f) = read_footer(bytes) {
        let at = f.index_offset + crate::format::FRAME_HEADER_BYTES;
        if let Some(index) = bytes
            .get(at..at + f.index_len)
            .and_then(|b| FileIndex::decode(b).ok())
        {
            return Ok(index);
        }
    }
    let mut index = FileIndex::default();
    let mut scratch = Vec::new();
    let _ = scan_stream(&bytes[header..], &mut scratch, |item| {
        if let StreamItem::Block {
            frame_offset,
            bytes,
        } = item
        {
            let offset = (header + frame_offset) as u64;
            let meta = BlockMeta::scan(bytes);
            let stream_id = crate::format::BlockReader::new(bytes)
                .map(|r| r.header().stream_id)
                .unwrap_or(0);
            index.blocks.push(IndexBlock {
                stream_id,
                offset,
                first_tick: meta.first_tick,
                last_tick: meta.last_tick,
                records: meta.records,
            });
            for f in meta.frames {
                index.frames.push(IndexFrame {
                    frame_set: f.frame_set,
                    event: f.event,
                    tick: f.tick,
                    offset,
                });
            }
        }
    });
    Ok(index)
}
