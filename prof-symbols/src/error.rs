//! Ошибки символизации: причина, по которой адрес или модуль остался без
//! символов (для статистики и подсказок UI).

use std::fmt;
use std::sync::Arc;

/// Почему символов нет. Дешёвое клонирование (строки — `Arc<str>`):
/// ошибка модуля кэшируется и отдаётся каждому его адресу.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SymbolError {
    /// Файл модуля не найден (ни по записанному пути, ни в каталогах
    /// символов).
    ModuleNotFound {
        /// Путь модуля из записи.
        path: Arc<str>,
    },
    /// Файл модуля найден, но это другая сборка: размер образа не совпал
    /// с записанным (`DefModule::size`).
    ModuleMismatch {
        /// Путь найденного файла.
        path: Arc<str>,
        /// Размер образа из записи.
        expected: u64,
        /// Размер образа файла.
        found: u64,
    },
    /// PDB не найден ни в одном месте поиска.
    PdbNotFound {
        /// Имя PDB из CodeView модуля.
        name: Arc<str>,
    },
    /// PDB найден, но GUID/age не совпали с модулем — символы не
    /// совпадают, файл не используется.
    PdbMismatch {
        /// Путь найденного (несовпавшего) PDB.
        path: Arc<str>,
    },
    /// Найденный файл (образ, PDB, отладочный файл) — другой сборки, чем
    /// модуль записи: GUID/age или build-id не совпали с
    /// [`crate::ModuleInfo::identity`] — символы не совпадают, файл не
    /// используется.
    BuildMismatch {
        /// Путь найденного (несовпавшего) файла.
        path: Arc<str>,
    },
    /// В модуле нет отладочной информации (нет CodeView/DWARF), и
    /// запасных источников (экспорт, таблица символов) тоже нет.
    NoDebugInfo,
    /// Модуль загружен, но адрес не покрыт ни одной известной функцией.
    NoSymbol,
    /// Адрес вне модуля.
    OutsideModule,
    /// Ошибка ввода-вывода.
    Io {
        /// Файл.
        path: Arc<str>,
        /// Сообщение ОС.
        message: Arc<str>,
    },
    /// Файл не разобран (испорчен или формат не поддержан).
    Format {
        /// Файл.
        path: Arc<str>,
        /// Сообщение разборщика.
        message: Arc<str>,
    },
    /// Сервис символизации остановлен.
    Stopped,
    /// Путь из данных записи (модуль, CodeView, `.gnu_debuglink`) отвергнут:
    /// сетевой (без [`crate::SymbolConfig::allow_network_paths`]) или путь
    /// устройства.
    PathRejected {
        /// Путь из данных.
        path: Arc<str>,
    },
}

/// Вид ошибки без подробностей — ключ статистики.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ErrorKind {
    /// [`SymbolError::ModuleNotFound`].
    ModuleNotFound,
    /// [`SymbolError::ModuleMismatch`].
    ModuleMismatch,
    /// [`SymbolError::PdbNotFound`].
    PdbNotFound,
    /// [`SymbolError::PdbMismatch`].
    PdbMismatch,
    /// [`SymbolError::BuildMismatch`].
    BuildMismatch,
    /// [`SymbolError::NoDebugInfo`].
    NoDebugInfo,
    /// [`SymbolError::NoSymbol`].
    NoSymbol,
    /// [`SymbolError::OutsideModule`].
    OutsideModule,
    /// [`SymbolError::Io`].
    Io,
    /// [`SymbolError::Format`].
    Format,
    /// [`SymbolError::Stopped`].
    Stopped,
    /// [`SymbolError::PathRejected`].
    PathRejected,
}

impl SymbolError {
    /// Вид ошибки.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::ModuleNotFound { .. } => ErrorKind::ModuleNotFound,
            Self::ModuleMismatch { .. } => ErrorKind::ModuleMismatch,
            Self::PdbNotFound { .. } => ErrorKind::PdbNotFound,
            Self::PdbMismatch { .. } => ErrorKind::PdbMismatch,
            Self::BuildMismatch { .. } => ErrorKind::BuildMismatch,
            Self::NoDebugInfo => ErrorKind::NoDebugInfo,
            Self::NoSymbol => ErrorKind::NoSymbol,
            Self::OutsideModule => ErrorKind::OutsideModule,
            Self::Io { .. } => ErrorKind::Io,
            Self::Format { .. } => ErrorKind::Format,
            Self::Stopped => ErrorKind::Stopped,
            Self::PathRejected { .. } => ErrorKind::PathRejected,
        }
    }

    pub(crate) fn io(path: &std::path::Path, e: &std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string().into(),
            message: e.to_string().into(),
        }
    }

    pub(crate) fn rejected(path: impl fmt::Display) -> Self {
        Self::PathRejected {
            path: path.to_string().into(),
        }
    }

    pub(crate) fn format(path: &std::path::Path, e: impl fmt::Display) -> Self {
        Self::Format {
            path: path.display().to_string().into(),
            message: e.to_string().into(),
        }
    }
}

impl ErrorKind {
    /// Краткое описание (английское, для CLI и подписей).
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::ModuleNotFound => "module file not found",
            Self::ModuleMismatch => "module file differs from the recorded one",
            Self::PdbNotFound => "PDB not found",
            Self::PdbMismatch => "PDB does not match the module (GUID/age)",
            Self::BuildMismatch => "file is another build than the recorded module",
            Self::NoDebugInfo => "no debug info",
            Self::NoSymbol => "no symbol at the address",
            Self::OutsideModule => "address outside the module",
            Self::Io => "I/O error",
            Self::Format => "unreadable file",
            Self::Stopped => "symbol service stopped",
            Self::PathRejected => "network or device path from the capture rejected",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.describe())
    }
}

impl fmt::Display for SymbolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModuleNotFound { path } => write!(f, "module file not found: {path}"),
            Self::ModuleMismatch {
                path,
                expected,
                found,
            } => write!(
                f,
                "module file differs from the recorded one: {path} (image size {found:#x}, recorded {expected:#x})"
            ),
            Self::PdbNotFound { name } => write!(f, "PDB not found: {name}"),
            Self::PdbMismatch { path } => {
                write!(f, "PDB does not match the module (GUID/age): {path}")
            }
            Self::BuildMismatch { path } => write!(
                f,
                "file is another build than the recorded module (GUID/age or build-id): {path}"
            ),
            Self::Io { path, message } => write!(f, "{path}: {message}"),
            Self::Format { path, message } => write!(f, "{path}: unreadable: {message}"),
            Self::PathRejected { path } => write!(
                f,
                "network or device path from the capture rejected: {path} \
                 (SymbolConfig::allow_network_paths)"
            ),
            other => f.write_str(other.kind().describe()),
        }
    }
}

impl std::error::Error for SymbolError {}
