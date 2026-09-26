//! Загруженные символы модуля: PDB (`pdb-addr2line`), DWARF
//! (`addr2line::Loader`), экспорт PE. Модуль открывается один раз; модульные
//! потоки PDB и единицы DWARF разбираются по требованию (первым адресом,
//! попавшим в них) и кэшируются внутри контекстов.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use pdb_addr2line::{ContextPdbData, TypeFormatterFlags};

use crate::config::SymbolConfig;
use crate::demangle::demangle;
use crate::error::SymbolError;
use crate::frame::{Frame, InlineFrame, ModuleInfo, Precision};
use crate::locate::{self, Image, ImageKind, Pdb};

type PdbData = ContextPdbData<'static, 'static, std::fs::File>;
type PdbContext<'a> = pdb_addr2line::Context<'a, 'static>;

self_cell::self_cell!(
    /// Данные PDB и контекст поиска над ними (контекст заимствует данные).
    struct PdbCell {
        owner: PdbData,
        #[not_covariant]
        dependent: PdbContext,
    }
);

/// Откуда символы модуля.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SymbolSource {
    /// PDB (путь найденного файла).
    Pdb(Arc<str>),
    /// DWARF (путь файла с отладочной информацией).
    Dwarf(Arc<str>),
    /// Только экспорт PE (точность [`Precision::Export`]).
    Exports,
    /// Только таблица символов образа (точность [`Precision::Function`]).
    SymbolTable(Arc<str>),
}

enum Primary {
    Pdb(Mutex<PdbCell>),
    Dwarf {
        loader: Box<Mutex<addr2line::Loader>>,
        /// SVMA = база + смещение.
        svma_base: u64,
    },
    None,
}

/// Символы одного модуля (разделяются всеми потоками).
pub(crate) struct Loaded {
    primary: Primary,
    /// Экспорт PE — запасной путь (смещение, имя).
    exports: Vec<(u64, Arc<str>)>,
    /// Имя файла модуля (для кадров).
    module: Arc<str>,
    /// Источник символов.
    pub source: SymbolSource,
    /// Почему источник хуже ожидаемого (например, «PDB не найден» при
    /// экспорте).
    pub note: Option<SymbolError>,
    /// Интернирование имён функций и файлов: одна копия строки на модуль.
    strings: Mutex<HashSet<Arc<str>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Loaded {
    /// Открыть символы модуля.
    pub(crate) fn open(cfg: &SymbolConfig, module: &ModuleInfo) -> Result<Self, SymbolError> {
        let image = locate::find_module(cfg, module)?;
        let module_name: Arc<str> = module.file_name().into();
        let exports = if cfg.use_exports {
            image.exports.clone()
        } else {
            Vec::new()
        };
        let (primary, source, note) = match &image.kind {
            ImageKind::Pe {
                image_base,
                codeview,
                dwarf,
            } => open_pe(
                cfg,
                &image,
                *image_base,
                codeview.as_ref(),
                *dwarf,
                &exports,
            )?,
            ImageKind::Other {
                svma_base,
                dwarf,
                build_id,
                debuglink,
            } => open_other(
                cfg,
                &image,
                *svma_base,
                *dwarf,
                build_id.as_deref(),
                debuglink.as_deref(),
            )?,
        };
        Ok(Self {
            primary,
            exports,
            module: module_name,
            source,
            note,
            strings: Mutex::new(HashSet::new()),
        })
    }

    /// Символизировать смещение от базы модуля.
    pub(crate) fn lookup(&self, offset: u64) -> Result<Frame, SymbolError> {
        let found = match &self.primary {
            Primary::Pdb(cell) => self.lookup_pdb(cell, offset)?,
            Primary::Dwarf { loader, svma_base } => {
                self.lookup_dwarf(loader, svma_base.wrapping_add(offset), offset)
            }
            Primary::None => None,
        };
        if let Some(f) = found {
            return Ok(f);
        }
        self.lookup_export(offset).ok_or(SymbolError::NoSymbol)
    }

    fn intern(&self, s: &str) -> Arc<str> {
        let mut set = lock(&self.strings);
        if let Some(a) = set.get(s) {
            return a.clone();
        }
        let a: Arc<str> = s.into();
        set.insert(a.clone());
        a
    }

    /// Строк в таблице интернирования и их байт (для статистики).
    pub(crate) fn interned(&self) -> (usize, usize) {
        let set = lock(&self.strings);
        (set.len(), set.iter().map(|s| s.len() + 16).sum())
    }

    fn name(&self, raw: Option<&str>) -> Arc<str> {
        match raw {
            Some(n) if !n.is_empty() => self.intern(&demangle(n)),
            _ => self.intern("<unknown>"),
        }
    }

    fn lookup_pdb(&self, cell: &Mutex<PdbCell>, offset: u64) -> Result<Option<Frame>, SymbolError> {
        let Ok(rva) = u32::try_from(offset) else {
            return Ok(None);
        };
        let cell = lock(cell);
        cell.with_dependent(|_, ctx| {
            let frames = match ctx.find_frames(rva) {
                Ok(Some(f)) => f,
                // Ошибка разбора одного модульного потока — адрес без
                // символа (остальные адреса модуля работают).
                Ok(None) | Err(_) => return Ok(None),
            };
            let Some((physical, inner)) = frames.frames.split_last() else {
                return Ok(None);
            };
            let inlined = inner
                .iter()
                .map(|f| InlineFrame {
                    function: self.name(f.function.as_deref()),
                    file: f.file.as_deref().map(|s| self.intern(s)),
                    line: f.line,
                    column: None,
                })
                .collect();
            let file = physical.file.as_deref().map(|s| self.intern(s));
            let precision = if file.is_some() || physical.line.is_some() {
                Precision::Lines
            } else {
                Precision::Function
            };
            Ok(Some(Frame::new(
                self.name(physical.function.as_deref()),
                self.module.clone(),
                offset,
                Some(u64::from(rva - frames.start_rva.min(rva))),
                file,
                physical.line,
                None,
                inlined,
                precision,
            )))
        })
    }

    fn lookup_dwarf(
        &self,
        loader: &Mutex<addr2line::Loader>,
        probe: u64,
        offset: u64,
    ) -> Option<Frame> {
        let loader = lock(loader);
        let symbol = loader
            .find_symbol_info(probe)
            .map(|s| (s.name().to_owned(), probe.saturating_sub(s.address())));
        let mut chain: Vec<InlineFrame> = Vec::new();
        // DWARF может прийти и из соседнего dSYM / split DWARF (их находит
        // `Loader`), поэтому строки ищутся всегда.
        {
            if let Ok(mut iter) = loader.find_frames(probe) {
                while let Ok(Some(f)) = iter.next() {
                    let function = match &f.function {
                        Some(n) => match n.demangle() {
                            Ok(d) => self.intern(&d),
                            Err(_) => self.name(None),
                        },
                        None => match &symbol {
                            Some((s, _)) => self.name(Some(s)),
                            None => self.name(None),
                        },
                    };
                    let (file, line, column) = match &f.location {
                        Some(l) => (l.file.map(|s| self.intern(s)), l.line, l.column),
                        None => (None, None, None),
                    };
                    chain.push(InlineFrame {
                        function,
                        file,
                        line,
                        column,
                    });
                }
            }
        }
        drop(loader);
        if let Some(physical) = chain.pop() {
            let precision = if physical.file.is_some() || physical.line.is_some() {
                Precision::Lines
            } else {
                Precision::Function
            };
            return Some(Frame::new(
                physical.function,
                self.module.clone(),
                offset,
                symbol.map(|s| s.1),
                physical.file,
                physical.line,
                physical.column,
                chain,
                precision,
            ));
        }
        let (name, off) = symbol?;
        Some(Frame::new(
            self.name(Some(&name)),
            self.module.clone(),
            offset,
            Some(off),
            None,
            None,
            None,
            Vec::new(),
            Precision::Function,
        ))
    }

    fn lookup_export(&self, offset: u64) -> Option<Frame> {
        let i = self
            .exports
            .partition_point(|e| e.0 <= offset)
            .checked_sub(1)?;
        let (start, name) = &self.exports[i];
        Some(Frame::new(
            name.clone(),
            self.module.clone(),
            offset,
            Some(offset - start),
            None,
            None,
            None,
            Vec::new(),
            Precision::Export,
        ))
    }
}

type Opened = (Primary, SymbolSource, Option<SymbolError>);

fn path_str(p: &Path) -> Arc<str> {
    p.display().to_string().into()
}

fn open_pe(
    cfg: &SymbolConfig,
    image: &Image,
    image_base: u64,
    codeview: Option<&locate::CodeView>,
    dwarf: bool,
    exports: &[(u64, Arc<str>)],
) -> Result<Opened, SymbolError> {
    let mut note = None;
    if let Some(cv) = codeview {
        match locate::find_pdb(cfg, &image.path, cv) {
            Ok((path, pdb)) => {
                let cell = pdb_cell(&path, pdb)?;
                return Ok((
                    Primary::Pdb(Mutex::new(cell)),
                    SymbolSource::Pdb(path_str(&path)),
                    None,
                ));
            }
            Err(e) => note = Some(e),
        }
    }
    if dwarf && let Ok(loader) = addr2line::Loader::new(&image.path) {
        return Ok((
            Primary::Dwarf {
                loader: Box::new(Mutex::new(loader)),
                svma_base: image_base,
            },
            SymbolSource::Dwarf(path_str(&image.path)),
            None,
        ));
    }
    if !exports.is_empty() {
        return Ok((
            Primary::None,
            SymbolSource::Exports,
            Some(note.unwrap_or(SymbolError::NoDebugInfo)),
        ));
    }
    Err(note.unwrap_or(SymbolError::NoDebugInfo))
}

fn pdb_cell(path: &Path, pdb: Pdb) -> Result<PdbCell, SymbolError> {
    let data = ContextPdbData::try_from_pdb(pdb).map_err(|e| SymbolError::format(path, e))?;
    // Имена без списка аргументов (как у DWARF и в Tracy).
    let flags = TypeFormatterFlags::default() | TypeFormatterFlags::NO_ARGUMENTS;
    PdbCell::try_new(data, |d| d.make_context_with_formatter_flags(flags))
        .map_err(|e| SymbolError::format(path, e))
}

fn open_other(
    cfg: &SymbolConfig,
    image: &Image,
    svma_base: u64,
    dwarf: bool,
    build_id: Option<&[u8]>,
    debuglink: Option<&str>,
) -> Result<Opened, SymbolError> {
    let (path, lines) = if dwarf {
        (image.path.clone(), true)
    } else if let Some(p) = locate::find_debug_file(cfg, &image.path, build_id, debuglink) {
        (p, true)
    } else {
        (image.path.clone(), false)
    };
    let loader = addr2line::Loader::new(&path).map_err(|e| SymbolError::format(&path, e))?;
    let source = if lines {
        SymbolSource::Dwarf(path_str(&path))
    } else {
        SymbolSource::SymbolTable(path_str(&path))
    };
    let note = (!lines).then_some(SymbolError::NoDebugInfo);
    Ok((
        Primary::Dwarf {
            loader: Box::new(Mutex::new(loader)),
            svma_base,
        },
        source,
        note,
    ))
}
