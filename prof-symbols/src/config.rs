//! Где искать символы. По умолчанию — только локальные файлы: путь PDB из
//! модуля, каталог модуля, каталоги конфигурации, локальный кэш. Сеть —
//! только явным списком [`SymbolConfig::servers`] и фичей `symbol-server`.

use std::path::{Path, PathBuf};

/// Размер кэша кадров по умолчанию, байт.
pub const DEFAULT_CACHE_BYTES: usize = 64 << 20;

/// Настройки поиска символов и кэша.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SymbolConfig {
    /// Каталоги символов (как локальная часть `_NT_SYMBOL_PATH`): в каждом
    /// ищется `name.pdb`, раскладка symbol store `name.pdb/GUIDAGE/name.pdb`,
    /// а также сам модуль по имени файла (если по записанному пути его нет —
    /// запись с другой машины). Для ELF — `.build-id/xx/rest.debug` и имя
    /// из `.gnu_debuglink`.
    pub search_paths: Vec<PathBuf>,
    /// Локальный кэш символов (раскладка symbol store): ищется после
    /// каталогов; сюда же сохраняются загрузки с серверов.
    pub cache_dir: Option<PathBuf>,
    /// Искать PDB по пути из CodeView модуля (путь машины сборки).
    pub use_pdb_path: bool,
    /// Искать PDB и отладочные файлы рядом с модулем.
    pub search_module_dir: bool,
    /// Без отладочной информации — таблица экспорта PE / таблица символов
    /// (кадр с пометкой [`crate::Precision::Export`] /
    /// [`crate::Precision::Function`]).
    pub use_exports: bool,
    /// Лимит памяти кэша кадров, байт (LRU).
    pub cache_bytes: usize,
    /// Symbol server-ы (`https://msdl.microsoft.com/download/symbols`):
    /// **пусто по умолчанию**; работают только с фичей `symbol-server` и
    /// заданным [`SymbolConfig::cache_dir`].
    pub servers: Vec<String>,
}

impl Default for SymbolConfig {
    fn default() -> Self {
        Self {
            search_paths: Vec::new(),
            cache_dir: None,
            use_pdb_path: true,
            search_module_dir: true,
            use_exports: true,
            cache_bytes: DEFAULT_CACHE_BYTES,
            servers: Vec::new(),
        }
    }
}

impl SymbolConfig {
    /// Настройки по умолчанию (локально, без сети).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Добавить каталог символов.
    #[must_use]
    pub fn with_search_path(mut self, dir: impl Into<PathBuf>) -> Self {
        self.search_paths.push(dir.into());
        self
    }

    /// Локальный кэш символов.
    #[must_use]
    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    /// Лимит памяти кэша кадров.
    #[must_use]
    pub const fn with_cache_bytes(mut self, bytes: usize) -> Self {
        self.cache_bytes = bytes;
        self
    }

    /// Без запасного пути через экспорт / таблицу символов.
    #[must_use]
    pub const fn without_exports(mut self) -> Self {
        self.use_exports = false;
        self
    }

    /// Symbol server (нужна фича `symbol-server` и кэш).
    #[must_use]
    pub fn with_server(mut self, url: impl Into<String>) -> Self {
        self.servers.push(url.into());
        self
    }

    /// Добавить строку в формате `_NT_SYMBOL_PATH` (`;`-список): обычные
    /// элементы — каталоги; `srv*кэш*url`, `symsrv*dll*кэш*url`,
    /// `cache*кэш` — локальный кэш. URL серверов берутся, только если
    /// `allow_network`, иначе отбрасываются (сеть — только явно).
    #[must_use]
    pub fn with_symbol_path(mut self, spec: &str, allow_network: bool) -> Self {
        for item in spec.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let parts: Vec<&str> = item.split('*').map(str::trim).collect();
            let head = parts[0].to_ascii_lowercase();
            let rest: &[&str] = match head.as_str() {
                "srv" => &parts[1..],
                "symsrv" => parts.get(2..).unwrap_or(&[]),
                "cache" => {
                    if let Some(dir) = parts.get(1).filter(|d| !d.is_empty()) {
                        self.cache_dir.get_or_insert_with(|| PathBuf::from(dir));
                    }
                    continue;
                }
                _ => {
                    self.search_paths.push(PathBuf::from(item));
                    continue;
                }
            };
            for p in rest.iter().filter(|p| !p.is_empty()) {
                if is_url(p) {
                    if allow_network && !self.servers.iter().any(|s| s == p) {
                        self.servers.push((*p).to_owned());
                    }
                } else if self.cache_dir.is_none() {
                    self.cache_dir = Some(PathBuf::from(p));
                } else if !self.search_paths.iter().any(|s| s == Path::new(p)) {
                    self.search_paths.push(PathBuf::from(p));
                }
            }
        }
        self
    }

    /// Добавить локальные каталоги из переменной `_NT_SYMBOL_PATH` (URL
    /// серверов отбрасываются: сеть — только явно,
    /// [`SymbolConfig::with_symbol_path`] с `allow_network`).
    #[must_use]
    pub fn with_env(self) -> Self {
        match std::env::var("_NT_SYMBOL_PATH") {
            Ok(v) => self.with_symbol_path(&v, false),
            Err(_) => self,
        }
    }
}

fn is_url(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_symbol_path_local_only_by_default() {
        let spec = r"C:\syms; srv*C:\symcache*https://msdl.microsoft.com/download/symbols;D:\more";
        let c = SymbolConfig::new().with_symbol_path(spec, false);
        assert_eq!(
            c.search_paths,
            vec![PathBuf::from(r"C:\syms"), PathBuf::from(r"D:\more")]
        );
        assert_eq!(c.cache_dir, Some(PathBuf::from(r"C:\symcache")));
        assert!(c.servers.is_empty(), "сеть — только явно");

        let c = SymbolConfig::new().with_symbol_path(spec, true);
        assert_eq!(
            c.servers,
            vec!["https://msdl.microsoft.com/download/symbols"]
        );

        let c = SymbolConfig::new()
            .with_symbol_path(r"cache*E:\c;symsrv*symsrv.dll*F:\s*http://x", false);
        assert_eq!(c.cache_dir, Some(PathBuf::from(r"E:\c")));
        assert_eq!(c.search_paths, vec![PathBuf::from(r"F:\s")]);
        assert!(c.servers.is_empty());
    }

    #[test]
    fn defaults_are_local() {
        let c = SymbolConfig::default();
        assert!(c.servers.is_empty() && c.use_pdb_path && c.search_module_dir && c.use_exports);
        assert_eq!(c.cache_bytes, DEFAULT_CACHE_BYTES);
    }
}
