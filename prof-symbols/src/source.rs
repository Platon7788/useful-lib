//! Источник байт PDB с пределами (`pdb2::Source`). Штатный источник
//! `pdb2` для `Read + Seek` выделяет буфер **объявленного** размера потока
//! до чтения: испорченный MSF в 2 МиБ объявляет потоки на гигабайты и
//! съедает память ещё до сверки GUID. Здесь каждый запрос сверяется с
//! длиной файла (кусок за пределами файла, поток больше файла — ошибка), а
//! суммарный объём прочитанного — с потолком ([`crate::SymbolConfig::pdb_read_limit`]).
//! Прочитанное считается [`Meter`]-ом: память контекста модуля для LRU
//! модулей символизатора.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use pdb_addr2line::pdb::{Source, SourceSlice, SourceView};

/// Счётчик памяти контекста модуля: байты модуля и общий счётчик
/// символизатора. После выгрузки модуля (`detach`) общий больше не
/// растёт — эти байты уже списаны.
#[derive(Debug, Default)]
pub(crate) struct Meter {
    module: AtomicU64,
    total: Arc<AtomicU64>,
    detached: AtomicBool,
}

impl Meter {
    pub(crate) fn new(total: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            module: AtomicU64::new(0),
            total,
            detached: AtomicBool::new(false),
        })
    }

    pub(crate) fn add(&self, bytes: u64) {
        self.module.fetch_add(bytes, Relaxed);
        if !self.detached.load(Relaxed) {
            self.total.fetch_add(bytes, Relaxed);
        }
    }

    /// Прочитано байт модулем (всего).
    pub(crate) fn bytes(&self) -> u64 {
        self.module.load(Relaxed)
    }

    /// Списать байты модуля с общего счётчика (модуль выгружен); повторно —
    /// ничего.
    pub(crate) fn detach(&self) {
        if !self.detached.swap(true, Relaxed) {
            let b = self.module.load(Relaxed);
            let _ = self
                .total
                .fetch_update(Relaxed, Relaxed, |t| Some(t.saturating_sub(b)));
        }
    }
}

/// Файл PDB с пределами чтения.
pub(crate) struct LimitedSource {
    file: File,
    /// Длина файла.
    len: u64,
    /// Потолок суммарного чтения.
    limit: u64,
    /// Прочитано всего.
    read: u64,
    meter: Arc<Meter>,
}

impl fmt::Debug for LimitedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LimitedSource")
            .field("len", &self.len)
            .field("limit", &self.limit)
            .field("read", &self.read)
            .finish_non_exhaustive()
    }
}

/// Автоматический потолок: 4 × файл + 64 МиБ (потоки читаются по одному
/// разу, часть — дважды: при сверке GUID/age и в контексте).
pub(crate) fn auto_limit(len: u64) -> u64 {
    len.saturating_mul(4).saturating_add(64 << 20)
}

impl LimitedSource {
    pub(crate) fn new(file: File, limit: Option<u64>, meter: Arc<Meter>) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            limit: limit.unwrap_or_else(|| auto_limit(len)),
            read: 0,
            meter,
        })
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[derive(Debug)]
struct View(Vec<u8>);

impl SourceView<'_> for View {
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl<'s> Source<'s> for LimitedSource {
    fn view(
        &mut self,
        slices: &[SourceSlice],
    ) -> Result<Box<dyn SourceView<'s> + Send + Sync>, io::Error> {
        let mut total: u64 = 0;
        for s in slices {
            let size = s.size as u64;
            let end = s
                .offset
                .checked_add(size)
                .ok_or_else(|| invalid("PDB page range overflows"))?;
            if end > self.len {
                return Err(invalid(format!(
                    "PDB page range {:#x}+{size:#x} is outside the file ({:#x} bytes)",
                    s.offset, self.len
                )));
            }
            total = total.saturating_add(size);
        }
        // Поток не может быть больше самого файла.
        if total > self.len {
            return Err(invalid(format!(
                "PDB stream of {total} bytes is larger than the file ({} bytes)",
                self.len
            )));
        }
        let read = self.read.saturating_add(total);
        if read > self.limit {
            return Err(invalid(format!(
                "PDB read limit exceeded ({read} > {} bytes)",
                self.limit
            )));
        }
        let len = usize::try_from(total).map_err(|_| invalid("PDB stream too large"))?;
        let mut buf = vec![0u8; len];
        let mut at = 0usize;
        for s in slices {
            self.file.seek(SeekFrom::Start(s.offset))?;
            self.file.read_exact(&mut buf[at..at + s.size])?;
            at += s.size;
        }
        self.read = read;
        self.meter.add(total);
        Ok(Box::new(View(buf)))
    }
}
