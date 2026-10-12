//! Слив профайлера: wire-блоки (SPEC §3) всех потоков и таблицы
//! определений для получателей, подключившихся позже.

use std::sync::Arc;

use crate::format::{BlockMeta, BlockReader, PlotDef, StreamInfo, put_block_frame};
use crate::location::{Location, LocationId};
use crate::raw::BlockSink;

/// Один wire-блок.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WireBlock {
    /// Поток: 0 — системный (определения), иначе id потока ОС.
    pub stream_id: u32,
    /// Тело блока (заголовок + записи), ≤ 60 КиБ.
    pub bytes: Vec<u8>,
    /// Диапазон тиков, число записей, события кадров (для индекса файла).
    pub meta: BlockMeta,
}

impl WireBlock {
    /// Читатель записей блока.
    ///
    /// # Errors
    ///
    /// Оборванный заголовок блока.
    pub fn reader(&self) -> Result<BlockReader<'_>, crate::format::FormatError> {
        BlockReader::new(&self.bytes)
    }
}

/// Поток ОС, известный профайлеру.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadDef {
    /// Процессный id потока (`stream_id`).
    pub stream_id: u32,
    /// Id потока ОС.
    pub os_tid: u64,
    /// Имя.
    pub name: Arc<str>,
}

/// Слив профайлера.
///
/// Блоки идут в порядке: системный (новые определения колсайтов, графиков
/// и потоков), затем блоки потоков, затем — если слив не пуст и пора —
/// системный блок калибровки часов. Каждый блок —
/// готовое сообщение транспорта или кадр файла. Таблицы определений
/// ([`Snapshot::locations`], [`Snapshot::plots`], [`Snapshot::threads`])
/// полные — получатель, пропустивший ранние сливы, не теряет имён.
/// Переиспользуйте один `Snapshot` через [`crate::Profiler::sync_into`]:
/// буферы блоков сохраняют ёмкость.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Заголовок потока (часы, калибровка, процесс).
    pub info: Arc<StreamInfo>,
    /// Вся глобальная таблица колсайтов на момент слива.
    pub locations: Arc<[Location]>,
    /// Локальная provenance первой регистрации; unknown/transport — пусто.
    pub(crate) location_origins: Arc<[u32]>,
    pub(crate) location_origins_key: Option<std::sync::Weak<[Location]>>,
    /// Все оформления графиков на момент слива.
    pub plots: Arc<[(LocationId, PlotDef)]>,
    /// Живые потоки профайлера на момент слива.
    pub threads: Arc<[ThreadDef]>,
    /// Блоки.
    pub blocks: Vec<WireBlock>,
    /// Потеряно событий за этот слив (сумма по потокам).
    pub dropped_events: u64,
    /// Конец — граница **целых сливов** продюсера (по умолчанию `true`:
    /// слив профайлера — все кольца на один момент). Транспорт, отдающий
    /// приёму произвольные части потока (пакеты по мере прихода), ставит
    /// `false` — кроме части, кончающейся концом слива продюсера (флаг
    /// сообщения «конец слива»): с `true` [`crate::Capture::ingest`]
    /// применяет все отложенные события памяти и двигает рубеж по целым
    /// сливам ([`crate::Capture::begin_batch`]), с `false` — ждёт
    /// отстающие потоки ([`crate::Capture::settle_ns`]). [`Snapshot::clear`]
    /// флаг не трогает.
    pub whole_flush: bool,
    /// Повреждённых framed-блоков, замеченных транспортом до разбора
    /// Capture. Учитываются даже при отсутствии целых wire-блоков.
    pub malformed_blocks: u64,
    /// Валидных блоков, отброшенных перегрузкой транспорта.
    pub transport_dropped_blocks: u64,
    spare: Vec<Vec<u8>>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            info: Arc::default(),
            locations: Arc::from([]),
            location_origins: Arc::from([]),
            location_origins_key: None,
            plots: Arc::from([]),
            threads: Arc::from([]),
            blocks: Vec::new(),
            dropped_events: 0,
            whole_flush: true,
            malformed_blocks: 0,
            transport_dropped_blocks: 0,
            spare: Vec::new(),
        }
    }
}

impl Snapshot {
    /// Пустой.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Provenance действует только для неизменённой пары одной версии таблицы.
    pub(crate) fn location_origin(&self, index: usize) -> Option<u32> {
        if self.location_origins.len() != self.locations.len()
            || !self
                .location_origins_key
                .as_ref()
                .is_some_and(|key| std::ptr::eq(key.as_ptr(), Arc::as_ptr(&self.locations)))
        {
            return None;
        }
        self.location_origins
            .get(index)
            .copied()
            .filter(|&id| id != 0)
    }

    /// Колсайт по id.
    #[inline]
    #[must_use]
    pub fn location(&self, id: LocationId) -> Option<&Location> {
        self.locations.get(id.index()?)
    }

    /// Байт во всех блоках.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.blocks.iter().map(|b| b.bytes.len()).sum()
    }

    /// Записей во всех блоках.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.blocks.iter().map(|b| b.meta.records as usize).sum()
    }

    /// Нет блоков и сообщений о повреждении транспорта.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.malformed_blocks == 0 && self.transport_dropped_blocks == 0
    }

    /// Дописать блоки кадрами `BLOCK` (формат файла после заголовка, без
    /// сжатия).
    pub fn write_frames(&self, out: &mut Vec<u8>) {
        for block in &self.blocks {
            put_block_frame(out, &block.bytes);
        }
    }

    /// Очистить блоки (буферы уходят в запас) и обновить таблицы.
    pub(crate) fn reset_tables(
        &mut self,
        info: &Arc<StreamInfo>,
        locations: Arc<[Location]>,
        plots: Arc<[(LocationId, PlotDef)]>,
        threads: Arc<[ThreadDef]>,
    ) {
        if !Arc::ptr_eq(&self.info, info) {
            self.info = Arc::clone(info);
        }
        self.locations = locations;
        self.location_origins = Arc::from([]);
        self.location_origins_key = None;
        self.plots = plots;
        self.threads = threads;
        self.clear();
    }

    /// Забыть блоки и потери (буферы блоков уходят в запас, таблицы
    /// остаются).
    pub fn clear(&mut self) {
        self.dropped_events = 0;
        self.malformed_blocks = 0;
        self.transport_dropped_blocks = 0;
        for mut block in self.blocks.drain(..) {
            block.bytes.clear();
            self.spare.push(block.bytes);
        }
    }

    /// Взять буфер блока из запаса (слив раздаёт их кольцам).
    pub(crate) fn take_spare(&mut self) -> Option<Vec<u8>> {
        self.spare.pop()
    }

    /// Вернуть буфер блока в запас.
    pub(crate) fn put_spare(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        self.spare.push(buf);
    }

    /// Дописать копию блоков и таблиц `other` без записей учёта памяти
    /// ([`crate::format::strip_memory_records`]; блоки без них — как есть).
    /// Возвращает число убранных записей.
    pub fn append_copy_thin(&mut self, other: &Self) -> u64 {
        // Таблицы и счётчики — как у обычной копии, блоки — ниже.
        self.append_copy(&other.clone_tables());
        let mut removed = 0;
        for block in &other.blocks {
            let mut bytes = self.spare.pop().unwrap_or_default();
            let mut meta = block.meta.clone();
            let stripped = if block.stream_id == 0 {
                None
            } else {
                crate::format::strip_memory_records(&block.bytes, &mut bytes)
            };
            if let Some(n) = stripped {
                removed += n;
                meta = crate::format::BlockMeta::scan(&bytes);
            } else {
                bytes.clear();
                bytes.extend_from_slice(&block.bytes);
            }
            self.blocks.push(WireBlock {
                stream_id: block.stream_id,
                bytes,
                meta,
            });
        }
        removed
    }

    /// Копия таблиц и счётчиков без блоков.
    fn clone_tables(&self) -> Self {
        Self {
            info: Arc::clone(&self.info),
            locations: Arc::clone(&self.locations),
            location_origins: Arc::clone(&self.location_origins),
            location_origins_key: self.location_origins_key.clone(),
            plots: Arc::clone(&self.plots),
            threads: Arc::clone(&self.threads),
            blocks: Vec::new(),
            dropped_events: self.dropped_events,
            whole_flush: self.whole_flush,
            malformed_blocks: self.malformed_blocks,
            transport_dropped_blocks: self.transport_dropped_blocks,
            spare: Vec::new(),
        }
    }

    /// Дописать копию блоков и таблиц `other` (бэклог синка).
    pub fn append_copy(&mut self, other: &Self) {
        if !Arc::ptr_eq(&self.info, &other.info) {
            self.info = Arc::clone(&other.info);
            self.location_origins = Arc::from([]);
            self.location_origins_key = None;
        }
        if other.locations.len() >= self.locations.len() {
            self.locations = Arc::clone(&other.locations);
            self.location_origins = Arc::clone(&other.location_origins);
            self.location_origins_key = other.location_origins_key.clone();
        }
        if other.plots.len() >= self.plots.len() {
            self.plots = Arc::clone(&other.plots);
        }
        self.threads = Arc::clone(&other.threads);
        self.dropped_events += other.dropped_events;
        self.malformed_blocks = self.malformed_blocks.saturating_add(other.malformed_blocks);
        self.transport_dropped_blocks = self
            .transport_dropped_blocks
            .saturating_add(other.transport_dropped_blocks);
        for block in &other.blocks {
            let mut bytes = self.spare.pop().unwrap_or_default();
            bytes.clear();
            bytes.extend_from_slice(&block.bytes);
            self.blocks.push(WireBlock {
                stream_id: block.stream_id,
                bytes,
                meta: block.meta.clone(),
            });
        }
    }
}

impl BlockSink for Snapshot {
    fn buffer(&mut self) -> Vec<u8> {
        self.spare.pop().unwrap_or_default()
    }

    fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: BlockMeta) {
        self.blocks.push(WireBlock {
            stream_id,
            bytes,
            meta,
        });
    }
}
