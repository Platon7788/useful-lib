//! Загруженные символы модуля: PDB (`pdb-addr2line`), DWARF
//! (`addr2line::Loader`), экспорт PE. Модуль открывается один раз; модульные
//! потоки PDB и единицы DWARF разбираются по требованию (первым адресом,
//! попавшим в них) и кэшируются внутри контекстов.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use pdb_addr2line::{ContextPdbData, TypeFormatterFlags};

use crate::config::SymbolConfig;
use crate::demangle::demangle;
use crate::error::SymbolError;
use crate::frame::{Frame, InlineFrame, ModuleInfo, Precision};
use crate::locate::{self, Image, ImageKind, Pdb};
use crate::source::{LimitedSource, Meter};

type PdbData = ContextPdbData<'static, 'static, LimitedSource>;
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

/// Размер и время изменения файла, из которого взяты (или не взяты)
/// символы: пересборка при открытом вьюере — другие размер или время
/// (или файл появился / исчез), модуль перезагружается.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    path: PathBuf,
    /// `None` — файла нет.
    seen: Option<(u64, Option<SystemTime>)>,
}

impl Stamp {
    fn probe(path: &Path) -> Option<(u64, Option<SystemTime>)> {
        let m = std::fs::metadata(path).ok()?;
        Some((m.len(), m.modified().ok()))
    }

    /// Отметка файла (в том числе отсутствующего).
    pub(crate) fn of(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            seen: Self::probe(path),
        }
    }

    /// Файл изменился (появился, исчез) с момента отметки.
    pub(crate) fn changed(&self) -> bool {
        Self::probe(&self.path) != self.seen
    }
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
    /// Память контекста (прочитанные потоки PDB, строки) — для LRU.
    pub meter: Arc<Meter>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Loaded {
    /// Открыть символы модуля. В `stamps` — отметки файлов, из которых
    /// взяты символы (и при ошибке — те, что успели найтись): по ним
    /// видна пересборка.
    pub(crate) fn open(
        cfg: &SymbolConfig,
        module: &ModuleInfo,
        meter: Arc<Meter>,
        stamps: &mut Vec<Stamp>,
    ) -> Result<Self, SymbolError> {
        let image = match locate::find_module(cfg, module) {
            Ok(image) => image,
            // Образа нет (запись с другой машины) или он другой сборки, но
            // идентичность известна: PDB ищется по ней (каталоги символов,
            // кэш, сервер).
            Err(e) if module.identity.is_known() => {
                return Self::open_by_identity(cfg, module, meter, stamps, e);
            }
            Err(e) => return Err(e),
        };
        stamps.push(Stamp::of(&image.path));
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
                &meter,
                stamps,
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
                stamps,
            )?,
        };
        Ok(Self {
            primary,
            exports,
            module: module_name,
            source,
            note,
            strings: Mutex::new(HashSet::new()),
            meter,
        })
    }

    /// Символы по идентичности записи без образа: PDB с GUID/age из записи
    /// (кандидаты — как у PDB модуля, каталог модуля — из записанного
    /// пути, если он не отвергнут). `image_err` — почему образа нет.
    fn open_by_identity(
        cfg: &SymbolConfig,
        module: &ModuleInfo,
        meter: Arc<Meter>,
        stamps: &mut Vec<Stamp>,
        image_err: SymbolError,
    ) -> Result<Self, SymbolError> {
        let record = Path::new(&*module.path);
        let at = if locate::check_data_path(&module.path, cfg.allow_network_paths).is_ok() {
            record
        } else {
            Path::new("")
        };
        let mut err = None;
        for cv in locate::identity_codeviews(module) {
            match locate::find_pdb(cfg, at, &cv, &meter) {
                Ok((path, pdb)) => {
                    stamps.push(Stamp::of(&path));
                    let cell = pdb_cell(&path, pdb, &meter)?;
                    return Ok(Self {
                        primary: Primary::Pdb(Mutex::new(cell)),
                        exports: Vec::new(),
                        module: module.file_name().into(),
                        source: SymbolSource::Pdb(path_str(&path)),
                        // Без образа: экспорта нет; почему — в заметке.
                        note: Some(image_err),
                        strings: Mutex::new(HashSet::new()),
                        meter,
                    });
                }
                Err(e) => {
                    stamps.extend(
                        locate::pdb_candidates(cfg, at, &cv)
                            .0
                            .iter()
                            .map(|p| Stamp::of(p)),
                    );
                    err.get_or_insert(e);
                }
            }
        }
        // Несовпадение сборки образа важнее «PDB не найден».
        Err(match (image_err, err) {
            (e @ SymbolError::BuildMismatch { .. }, _) => e,
            (_, Some(e)) => e,
            (e, None) => e,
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
        self.meter.add(s.len() as u64 + 16);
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
            if says_nothing(physical) {
                return Ok(None);
            }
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

#[allow(clippy::too_many_arguments)]
fn open_pe(
    cfg: &SymbolConfig,
    image: &Image,
    image_base: u64,
    codeview: Option<&locate::CodeView>,
    dwarf: bool,
    exports: &[(u64, Arc<str>)],
    meter: &Arc<Meter>,
    stamps: &mut Vec<Stamp>,
) -> Result<Opened, SymbolError> {
    let mut note = None;
    if let Some(cv) = codeview {
        match locate::find_pdb(cfg, &image.path, cv, meter) {
            Ok((path, pdb)) => {
                stamps.push(Stamp::of(&path));
                let cell = pdb_cell(&path, pdb, meter)?;
                return Ok((
                    Primary::Pdb(Mutex::new(cell)),
                    SymbolSource::Pdb(path_str(&path)),
                    None,
                ));
            }
            Err(e) => {
                // PDB не подошёл (испорчен, чужой, нет): отметки кандидатов —
                // пересобранный или появившийся PDB будет замечен.
                stamps.extend(
                    locate::pdb_candidates(cfg, &image.path, cv)
                        .0
                        .iter()
                        .map(|p| Stamp::of(p)),
                );
                note = Some(e);
            }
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

/// Самая длинная допустимая цепочка областей функций (`LF_FUNC_ID` →
/// `scope` → …). Настоящие PDB (MSVC, LLVM) ставят областью строку
/// пространства имён — цепочка из одного звена.
const MAX_SCOPE_CHAIN: usize = 64;

/// Заголовок TPI/IPI объявляет записей не больше, чем помещается в
/// поток (запись — не меньше 4 байт: длина и вид): `pdb2`
/// (`ItemFinder::new`) выделяет таблицу позиций под объявленное число
/// (`maximum_index − minimum_index`) — испорченный заголовок просил сотни
/// мегабайт у PDB в 2 МБ (найдено фаззингом). `len()` при `min > max`
/// переполняется: в отладке — паника (ловится выше), в выпуске — огромное
/// число (отвергается здесь).
fn check_item_count(
    path: &Path,
    what: &str,
    declared: usize,
    stream_bytes: u64,
) -> Result<(), SymbolError> {
    if declared as u64 > stream_bytes / 4 {
        return Err(SymbolError::format(
            path,
            format!("{what} header declares {declared} records in a {stream_bytes}-byte stream"),
        ));
    }
    Ok(())
}

/// Кадр PDB без имён (символы вырезаны): ни функции, ни строки — это не
/// символ, дальше — экспорт или «модуль+смещение». Строка без имени бывает
/// (модуль с таблицей строк, но без процедур и публичного символа) и
/// остаётся: файл и номер строки полезнее смещения.
fn says_nothing(frame: &pdb_addr2line::Frame<'_>) -> bool {
    frame.function.as_deref().is_none_or(str::is_empty) && frame.file.is_none()
}

/// Проверки потоков TPI и IPI до разбора `pdb-addr2line` (размер потока —
/// по счётчику прочитанного, без обхода записей TPI):
///
/// * число записей в заголовке помещается в поток ([`check_item_count`]);
/// * области функций IPI без циклов: `pdb-addr2line` печатает имя
///   встроенной функции рекурсией по `scope` без защиты от циклов —
///   испорченный PDB с циклом областей переполнил бы стек (это не
///   паника — процесс падает, `catch_unwind` не спасает). Цикл или
///   слишком длинная цепочка — файл испорчен. Разбираются только записи
///   `LF_FUNC_ID`; у настоящих PDB область функции — строка, звеньев
///   «функция → функция» нет, и проверка цепочек пуста.
fn check_type_streams(path: &Path, pdb: &mut Pdb, meter: &Meter) -> Result<(), SymbolError> {
    use pdb_addr2line::pdb::{FallibleIterator, IdData};
    const LF_FUNC_ID: u16 = 0x1601;
    let before = meter.bytes();
    if let Ok(types) = pdb.type_information() {
        check_item_count(path, "TPI", types.len(), meter.bytes() - before)?;
    }
    let before = meter.bytes();
    let Ok(ids) = pdb.id_information() else {
        // Нет потока IPI — нет и встроенных имён из него.
        return Ok(());
    };
    check_item_count(path, "IPI", ids.len(), meter.bytes() - before)?;
    // Функции (индекс) и их области.
    let mut funcs: HashSet<u32> = HashSet::new();
    let mut edges: Vec<(u32, u32)> = Vec::new();
    let mut iter = ids.iter();
    loop {
        let item = match iter.next() {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(e) => return Err(SymbolError::format(path, e)),
        };
        if item.len() < 2 || item.raw_kind() != LF_FUNC_ID {
            continue;
        }
        funcs.insert(item.index().0);
        if let Ok(IdData::Function(f)) = item.parse()
            && let Some(scope) = f.scope
        {
            edges.push((item.index().0, scope.0));
        }
    }
    // Звенья «функция → функция»: только они продолжают рекурсию.
    let scope_of: std::collections::HashMap<u32, u32> = edges
        .into_iter()
        .filter(|(_, scope)| funcs.contains(scope))
        .collect();
    // Проверенные узлы запоминаются: всё за O(n).
    let mut ok: HashSet<u32> = HashSet::new();
    for &start in scope_of.keys() {
        let mut chain = Vec::new();
        let mut at = start;
        while let Some(&next) = scope_of.get(&at) {
            if ok.contains(&at) {
                break;
            }
            if chain.len() >= MAX_SCOPE_CHAIN || chain.contains(&at) {
                return Err(SymbolError::format(
                    path,
                    "cyclic or too deep function id scopes (IPI stream)",
                ));
            }
            chain.push(at);
            at = next;
        }
        ok.extend(chain);
    }
    Ok(())
}

fn pdb_cell(path: &Path, mut pdb: Pdb, meter: &Meter) -> Result<PdbCell, SymbolError> {
    check_type_streams(path, &mut pdb, meter)?;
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
    stamps: &mut Vec<Stamp>,
) -> Result<Opened, SymbolError> {
    let (path, lines) = if dwarf {
        (image.path.clone(), true)
    } else if let Some(p) = locate::find_debug_file(cfg, &image.path, build_id, debuglink) {
        stamps.push(Stamp::of(&p));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nameless_frame_is_a_symbol_only_with_a_line() {
        let frame = |function: Option<&str>, file: Option<&'static str>| pdb_addr2line::Frame {
            function: function.map(str::to_owned),
            file: file.map(Into::into),
            line: file.map(|_| 7),
        };
        assert!(says_nothing(&frame(None, None)));
        assert!(says_nothing(&frame(Some(""), None)));
        assert!(!says_nothing(&frame(None, Some("a.rs"))), "строка известна");
        assert!(!says_nothing(&frame(Some(""), Some("a.rs"))));
        assert!(!says_nothing(&frame(Some("f"), None)));
    }
}
