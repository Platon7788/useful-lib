//! Поиск файлов: модуль (по записанному пути или в каталогах символов),
//! его заголовки (CodeView, экспорт, build-id), PDB с проверкой GUID/age,
//! отдельная отладочная информация ELF.
//!
//! Файлы читаются по требованию (`object::ReadCache` поверх `File`):
//! образ в сотни МБ целиком в память не грузится.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use object::read::pe::{ImageNtHeaders, ImageOptionalHeader, PeFile};
use object::read::{ReadCache, ReadRef};
use object::{Object, ObjectSegment};

use crate::config::SymbolConfig;
use crate::demangle::demangle;
use crate::error::SymbolError;
use crate::frame::{ModuleInfo, file_name};

/// Запись CodeView (RSDS) из debug directory PE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeView {
    /// GUID как в файле (первые три поля — little-endian).
    pub guid: [u8; 16],
    /// Age.
    pub age: u32,
    /// Путь PDB на машине сборки.
    pub path: String,
}

impl CodeView {
    /// Ключ раскладки symbol store: `GUID` (32 hex, поля в естественном
    /// порядке) + `age` (hex), всё в верхнем регистре.
    pub(crate) fn symstore_key(&self) -> String {
        guid_age_key(&self.guid, self.age)
    }

    /// Имя файла PDB.
    pub(crate) fn pdb_name(&self) -> &str {
        file_name(&self.path)
    }
}

/// Ключ symbol store по GUID в порядке файла и age.
pub(crate) fn guid_age_key(g: &[u8; 16], age: u32) -> String {
    use std::fmt::Write as _;
    let d1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
    let d2 = u16::from_le_bytes([g[4], g[5]]);
    let d3 = u16::from_le_bytes([g[6], g[7]]);
    let mut s = format!("{d1:08X}{d2:04X}{d3:04X}");
    for b in &g[8..] {
        let _ = write!(s, "{b:02X}");
    }
    let _ = write!(s, "{age:X}");
    s
}

/// Формат образа и то, что нужно для символов.
#[derive(Debug)]
pub(crate) enum ImageKind {
    /// PE / COFF-образ.
    Pe {
        /// Предпочтительная база (`ImageBase`): SVMA = база + смещение.
        image_base: u64,
        /// CodeView (путь PDB, GUID, age).
        codeview: Option<CodeView>,
        /// Есть DWARF (MinGW / `-gdwarf`).
        dwarf: bool,
    },
    /// ELF / Mach-O.
    Other {
        /// Адрес первого загружаемого сегмента с нулевого смещения файла:
        /// SVMA = он + смещение от базы модуля.
        svma_base: u64,
        /// Есть DWARF в самом файле.
        dwarf: bool,
        /// Build-id (ELF `NT_GNU_BUILD_ID`, Mach-O UUID).
        build_id: Option<Vec<u8>>,
        /// Имя из `.gnu_debuglink`.
        debuglink: Option<String>,
    },
}

/// Найденный файл модуля.
#[derive(Debug)]
pub(crate) struct Image {
    /// Путь найденного файла.
    pub path: PathBuf,
    /// Вид и сведения для символов.
    pub kind: ImageKind,
    /// Экспорт PE: (смещение от базы, имя), по возрастанию смещения.
    pub exports: Vec<(u64, Arc<str>)>,
}

/// Найти файл модуля: записанный путь, затем каталоги символов (по имени
/// файла, плоско и `name/*/name` не перебирается — только плоско). PE
/// сверяется по размеру образа: другой файл с тем же именем — не тот.
pub(crate) fn find_module(cfg: &SymbolConfig, module: &ModuleInfo) -> Result<Image, SymbolError> {
    let mut candidates = vec![PathBuf::from(&*module.path)];
    let name = module.file_name();
    for dir in &cfg.search_paths {
        candidates.push(dir.join(name));
    }
    let mut first_err: Option<SymbolError> = None;
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        match inspect(&path, module.size) {
            Ok(image) => return Ok(image),
            Err(e) => {
                // Несовпадение важнее «не найдено»: его и вернём.
                if first_err.is_none()
                    || matches!(e, SymbolError::ModuleMismatch { .. })
                        && !matches!(first_err, Some(SymbolError::ModuleMismatch { .. }))
                {
                    first_err = Some(e);
                }
            }
        }
    }
    Err(first_err.unwrap_or_else(|| SymbolError::ModuleNotFound {
        path: module.path.clone(),
    }))
}

/// Разобрать заголовки файла. `expect_size` — размер образа из записи (PE;
/// 0 — не сверять).
pub(crate) fn inspect(path: &Path, expect_size: u64) -> Result<Image, SymbolError> {
    let file = File::open(path).map_err(|e| SymbolError::io(path, &e))?;
    let cache = ReadCache::new(file);
    let parsed = object::File::parse(&cache).map_err(|e| SymbolError::format(path, e))?;
    match &parsed {
        object::File::Pe64(pe) => pe_image(path, pe, expect_size),
        object::File::Pe32(pe) => pe_image(path, pe, expect_size),
        other => Ok(other_image(path, other)),
    }
}

fn pe_image<'data, Pe: ImageNtHeaders, R: ReadRef<'data>>(
    path: &Path,
    pe: &PeFile<'data, Pe, R>,
    expect_size: u64,
) -> Result<Image, SymbolError> {
    let size = u64::from(pe.nt_headers().optional_header().size_of_image());
    if expect_size != 0 && size != expect_size {
        return Err(SymbolError::ModuleMismatch {
            path: path.display().to_string().into(),
            expected: expect_size,
            found: size,
        });
    }
    let codeview = pe.pdb_info().ok().flatten().map(|cv| CodeView {
        guid: cv.guid(),
        age: cv.age(),
        path: String::from_utf8_lossy(cv.path()).into_owned(),
    });
    let dwarf = pe.section_by_name(".debug_info").is_some();
    let mut exports = Vec::new();
    if let Ok(Some(table)) = pe.export_table()
        && let Ok(list) = table.exports()
    {
        for e in list {
            let object::read::pe::ExportTarget::Address(rva) = e.target else {
                continue; // переадресация — кода в модуле нет
            };
            let name: Arc<str> = match e.name {
                Some(n) => demangle(&String::from_utf8_lossy(n)).into(),
                None => format!("#{}", e.ordinal).into(),
            };
            exports.push((u64::from(rva), name));
        }
    }
    exports.sort_by_key(|e| e.0);
    exports.dedup_by_key(|e| e.0);
    Ok(Image {
        path: path.to_owned(),
        kind: ImageKind::Pe {
            image_base: pe.relative_address_base(),
            codeview,
            dwarf,
        },
        exports,
    })
}

fn other_image<'data, R: ReadRef<'data>>(path: &Path, obj: &object::File<'data, R>) -> Image {
    // Сегмент, отображённый с начала файла (у Mach-O `__PAGEZERO` — без
    // данных, пропускается), задаёт базу: модуль загружен с него.
    let svma_base = obj
        .segments()
        .find(|s| {
            let (off, size) = s.file_range();
            off == 0 && size > 0
        })
        .map_or(0, |s| s.address());
    let dwarf = obj.section_by_name(".debug_info").is_some()
        || obj.section_by_name("__debug_info").is_some();
    let build_id = obj
        .build_id()
        .ok()
        .flatten()
        .map(<[u8]>::to_vec)
        .or_else(|| obj.mach_uuid().ok().flatten().map(|u| u.to_vec()));
    let debuglink = obj
        .gnu_debuglink()
        .ok()
        .flatten()
        .map(|(name, _crc)| String::from_utf8_lossy(name).into_owned());
    Image {
        path: path.to_owned(),
        kind: ImageKind::Other {
            svma_base,
            dwarf,
            build_id,
            debuglink,
        },
        exports: Vec::new(),
    }
}

/// Где искать PDB модуля, по порядку: путь из CodeView, каталог модуля,
/// каталоги символов (раскладка symbol store, затем плоско), кэш.
pub(crate) fn pdb_candidates(cfg: &SymbolConfig, image: &Path, cv: &CodeView) -> Vec<PathBuf> {
    let name = cv.pdb_name();
    let key = cv.symstore_key();
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    // Путь машины сборки — только абсолютный (rustc по умолчанию пишет
    // одно имя файла, `/PDBALTPATH:%_PDB%`: относительный путь значил бы
    // «от текущего каталога» — не то).
    if cfg.use_pdb_path && Path::new(&cv.path).is_absolute() {
        push(PathBuf::from(&cv.path));
    }
    if cfg.search_module_dir
        && let Some(dir) = image.parent()
    {
        push(dir.join(name));
    }
    for dir in &cfg.search_paths {
        push(dir.join(name).join(&key).join(name));
        push(dir.join(name));
    }
    if let Some(cache) = &cfg.cache_dir {
        push(cache.join(name).join(&key).join(name));
    }
    out
}

/// Открытый и проверенный PDB.
pub(crate) type Pdb = pdb_addr2line::pdb::PDB<'static, File>;

/// Открыть PDB и сверить GUID/age с CodeView. `Ok(None)` — файла нет.
pub(crate) fn open_pdb(path: &Path, cv: &CodeView) -> Result<Option<Pdb>, SymbolError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SymbolError::io(path, &e)),
    };
    let mut pdb = pdb_addr2line::pdb::PDB::open(file).map_err(|e| SymbolError::format(path, e))?;
    let info = pdb
        .pdb_information()
        .map_err(|e| SymbolError::format(path, e))?;
    // Age сверяется по DBI (его пишет компоновщик вместе с CodeView), при
    // отсутствии — по PDBI.
    let age = pdb
        .debug_information()
        .ok()
        .and_then(|d| d.age())
        .unwrap_or(info.age);
    if info.guid.to_bytes_le() != cv.guid || age != cv.age {
        return Err(SymbolError::PdbMismatch {
            path: path.display().to_string().into(),
        });
    }
    Ok(Some(pdb))
}

/// Найти PDB модуля: первый совпавший кандидат. Несовпавшие запоминаются:
/// если совпавшего нет, ошибка — «символы не совпадают», иначе «не
/// найден».
pub(crate) fn find_pdb(
    cfg: &SymbolConfig,
    image: &Path,
    cv: &CodeView,
) -> Result<(PathBuf, Pdb), SymbolError> {
    let mut mismatch: Option<SymbolError> = None;
    let mut other: Option<SymbolError> = None;
    for path in pdb_candidates(cfg, image, cv) {
        match open_pdb(&path, cv) {
            Ok(Some(pdb)) => return Ok((path, pdb)),
            Ok(None) => {}
            Err(e @ SymbolError::PdbMismatch { .. }) => {
                mismatch.get_or_insert(e);
            }
            Err(e) => {
                other.get_or_insert(e);
            }
        }
    }
    #[cfg(feature = "symbol-server")]
    if let Some(path) = crate::server::fetch_pdb(cfg, cv) {
        match open_pdb(&path, cv) {
            Ok(Some(pdb)) => return Ok((path, pdb)),
            Ok(None) => {}
            Err(e @ SymbolError::PdbMismatch { .. }) => {
                mismatch.get_or_insert(e);
            }
            Err(e) => {
                other.get_or_insert(e);
            }
        }
    }
    Err(mismatch
        .or(other)
        .unwrap_or_else(|| SymbolError::PdbNotFound {
            name: cv.pdb_name().into(),
        }))
}

/// Отдельный файл отладочной информации ELF / Mach-O: по build-id
/// (`.build-id/xx/rest.debug`) и `.gnu_debuglink` (рядом, `.debug/`,
/// каталоги символов, `/usr/lib/debug/<каталог модуля>`). Build-id
/// найденного файла сверяется (если есть у обоих).
pub(crate) fn find_debug_file(
    cfg: &SymbolConfig,
    image: &Path,
    build_id: Option<&[u8]>,
    debuglink: Option<&str>,
) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = cfg.search_paths.clone();
    if cfg!(unix) {
        dirs.push(PathBuf::from("/usr/lib/debug"));
    }
    let mut candidates = Vec::new();
    if let Some(id) = build_id.filter(|id| id.len() > 1) {
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        for d in &dirs {
            candidates.push(
                d.join(".build-id")
                    .join(&hex[..2])
                    .join(format!("{}.debug", &hex[2..])),
            );
        }
    }
    if let Some(link) = debuglink {
        let module_dir = image.parent().unwrap_or(Path::new("."));
        if cfg.search_module_dir {
            candidates.push(module_dir.join(link));
            candidates.push(module_dir.join(".debug").join(link));
        }
        for d in &dirs {
            candidates.push(d.join(link));
            let rel = module_dir.strip_prefix("/").unwrap_or(module_dir);
            candidates.push(d.join(rel).join(link));
        }
    }
    candidates.into_iter().find(|p| {
        p.as_path() != image && p.is_file() && build_id.is_none_or(|id| same_build_id(p, id))
    })
}

fn same_build_id(path: &Path, id: &[u8]) -> bool {
    match inspect(path, 0) {
        Ok(Image {
            kind: ImageKind::Other {
                build_id: Some(b), ..
            },
            ..
        }) => b == id,
        // Нет build-id у отладочного файла — не отвергаем.
        Ok(_) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symstore_key_layout() {
        // GUID {01234567-89AB-CDEF-0011-223344556677}, age 0x2A.
        let guid = [
            0x67, 0x45, 0x23, 0x01, 0xAB, 0x89, 0xEF, 0xCD, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77,
        ];
        assert_eq!(
            guid_age_key(&guid, 0x2A),
            "0123456789ABCDEF00112233445566772A"
        );
    }

    #[test]
    fn candidates_order() {
        let cfg = SymbolConfig::new()
            .with_search_path("syms")
            .with_cache_dir("cache");
        let cv = CodeView {
            guid: [0; 16],
            age: 1,
            path: r"C:\build\app.pdb".into(),
        };
        let c = pdb_candidates(&cfg, Path::new("bin/app.exe"), &cv);
        let key = "000000000000000000000000000000001";
        assert_eq!(
            c,
            vec![
                PathBuf::from(r"C:\build\app.pdb"),
                Path::new("bin").join("app.pdb"),
                Path::new("syms").join("app.pdb").join(key).join("app.pdb"),
                Path::new("syms").join("app.pdb"),
                Path::new("cache").join("app.pdb").join(key).join("app.pdb"),
            ]
        );
    }
}
