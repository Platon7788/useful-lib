//! Модуль, кадр и подписи кадров.

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use prof_core::ModuleIdentity;

/// Модуль образа процесса: путь, адрес загрузки, размер образа и
/// идентичность сборки (как `DefModule` записи, [`prof_core::Module`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModuleInfo {
    /// Путь файла модуля на машине записи.
    pub path: Arc<str>,
    /// Адрес загрузки.
    pub base: u64,
    /// Размер образа, байт (0 — неизвестен: размер файла не сверяется).
    pub size: u64,
    /// Идентичность сборки (PDB GUID/age, build-id) из записи. Известная —
    /// найденные PE/PDB/ELF сверяются с ней (другая сборка не
    /// используется), а PDB без самого образа ищется по ней в каталогах
    /// символов. [`ModuleIdentity::Unknown`] — сверка PDB с найденным PE.
    pub identity: ModuleIdentity,
}

impl ModuleInfo {
    /// Модуль по пути, адресу загрузки и размеру образа (идентичность
    /// неизвестна).
    #[must_use]
    pub fn new(path: impl Into<Arc<str>>, base: u64, size: u64) -> Self {
        Self {
            path: path.into(),
            base,
            size,
            identity: ModuleIdentity::Unknown,
        }
    }

    /// С идентичностью сборки.
    #[must_use]
    pub fn with_identity(mut self, identity: ModuleIdentity) -> Self {
        self.identity = identity;
        self
    }

    /// Имя файла (последний компонент пути, оба разделителя).
    #[must_use]
    pub fn file_name(&self) -> &str {
        file_name(&self.path)
    }

    /// Содержит ли адрес (при `size == 0` — любой адрес не ниже базы).
    #[must_use]
    pub const fn contains(&self, addr: u64) -> bool {
        addr >= self.base && (self.size == 0 || addr - self.base < self.size)
    }
}

impl From<&prof_core::Module> for ModuleInfo {
    fn from(m: &prof_core::Module) -> Self {
        Self {
            path: m.path.clone(),
            base: m.base,
            size: m.size,
            identity: m.identity.clone(),
        }
    }
}

/// Последний компонент пути (разделители `\` и `/`).
#[must_use]
pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Откуда имя кадра и насколько ему верить.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Precision {
    /// Отладочная информация: функция, файл и строка (PDB с модульными
    /// потоками, DWARF).
    Lines,
    /// Только имя функции: публичный символ PDB или таблица символов
    /// образа — функция верна, строк нет.
    Function,
    /// Ближайший экспорт снизу: имя может быть чужим (неэкспортируемые
    /// функции между экспортами приписываются предыдущему экспорту).
    Export,
}

/// Инлайн-кадр: функция, встроенная компилятором в вызывающую.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InlineFrame {
    /// Функция (demangled).
    pub function: Arc<str>,
    /// Файл исходника.
    pub file: Option<Arc<str>>,
    /// Строка внутри этой функции.
    pub line: Option<u32>,
    /// Столбец (DWARF; в PDB столбцов нет).
    pub column: Option<u32>,
}

/// Символизированный адрес.
///
/// `function` / `file` / `line` — **физическая** функция (содержащая
/// адрес в образе); при встраивании строка — место вызова встроенной
/// функции. [`Frame::inlined`] — встроенные функции от самой внутренней
/// (где реально инструкция) наружу, без физической.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Frame {
    /// Функция (demangled Rust / C++; без хеша Rust и списка аргументов).
    pub function: Arc<str>,
    /// Имя файла модуля.
    pub module: Arc<str>,
    /// Смещение искомого адреса от базы модуля (для адреса возврата —
    /// адрес вызова: на 1 меньше записанного).
    pub offset: u64,
    /// Смещение от начала функции (если начало известно).
    pub symbol_offset: Option<u64>,
    /// Файл исходника.
    pub file: Option<Arc<str>>,
    /// Строка.
    pub line: Option<u32>,
    /// Столбец (DWARF).
    pub column: Option<u32>,
    /// Встроенные функции, от самой внутренней наружу.
    pub inlined: Vec<InlineFrame>,
    /// Точность имени.
    pub precision: Precision,
    /// Подпись стилем по умолчанию (лениво, один раз).
    label: OnceLock<Arc<str>>,
}

impl PartialEq for Frame {
    fn eq(&self, o: &Self) -> bool {
        self.function == o.function
            && self.module == o.module
            && self.offset == o.offset
            && self.symbol_offset == o.symbol_offset
            && self.file == o.file
            && self.line == o.line
            && self.column == o.column
            && self.inlined == o.inlined
            && self.precision == o.precision
    }
}

impl Eq for Frame {}

/// Как подписывать встроенные функции.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum InlineLabel {
    /// Цепочка от самой внутренней к физической: `inner (a.rs:3) ←
    /// outer (b.rs:10)`.
    #[default]
    Chain,
    /// Только физическая функция (строка — место вызова встроенной).
    Physical,
    /// Только самая внутренняя функция (где инструкция).
    Innermost,
}

/// Стиль подписи кадра.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct LabelStyle {
    /// Встроенные функции.
    pub inline: InlineLabel,
    /// Полный путь файла исходника (иначе — имя файла).
    pub full_paths: bool,
    /// Прятать ведущие служебные встроенные кадры (код профайлера,
    /// встроенный в функцию программы: зона, захват стека, аллокатор —
    /// [`crate::is_internal_function`]). По умолчанию `true`. Целые
    /// служебные физические кадры срезает [`crate::trim_internal`]. Кадр
    /// не меняется — только подпись.
    pub hide_internal: bool,
}

impl LabelStyle {
    /// Стиль по умолчанию (для `const`): цепочка встроенных, имена
    /// файлов, служебные кадры спрятаны.
    pub const DEFAULT: Self = Self {
        inline: InlineLabel::Chain,
        full_paths: false,
        hide_internal: true,
    };
}

impl Default for LabelStyle {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Frame {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        function: Arc<str>,
        module: Arc<str>,
        offset: u64,
        symbol_offset: Option<u64>,
        file: Option<Arc<str>>,
        line: Option<u32>,
        column: Option<u32>,
        inlined: Vec<InlineFrame>,
        precision: Precision,
    ) -> Self {
        Self {
            function,
            module,
            offset,
            symbol_offset,
            file,
            line,
            column,
            inlined,
            precision,
            label: OnceLock::new(),
        }
    }

    /// Самая внутренняя функция по адресу (встроенная или физическая):
    /// `(функция, файл, строка)`.
    #[must_use]
    pub fn innermost(&self) -> (&Arc<str>, Option<&Arc<str>>, Option<u32>) {
        match self.inlined.first() {
            Some(i) => (&i.function, i.file.as_ref(), i.line),
            None => (&self.function, self.file.as_ref(), self.line),
        }
    }

    /// Функций по адресу: встроенные + физическая.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.inlined.len() + 1
    }

    /// Подпись стилем по умолчанию (кэшируется в кадре).
    #[must_use]
    pub fn label(&self) -> Arc<str> {
        self.label
            .get_or_init(|| {
                let mut s = String::new();
                self.write_label(&mut s, LabelStyle::default());
                s.into()
            })
            .clone()
    }

    /// Подпись в `out` (дописывает): `функция (файл:строка)`; без строк —
    /// `функция+0xсмещение`; экспорт — `функция+0xсмещение [export]`.
    pub fn write_label(&self, out: &mut String, style: LabelStyle) {
        let physical = |out: &mut String| {
            write_one(
                out,
                &self.function,
                self.file.as_deref(),
                self.line,
                self.column,
                style,
            );
            if self.file.is_none() {
                if let Some(off) = self.symbol_offset.filter(|&o| o > 0) {
                    let _ = write!(out, "+0x{off:X}");
                }
                if self.precision == Precision::Export {
                    out.push_str(" [export]");
                }
            }
        };
        // Ведущие служебные встроенные (от самой внутренней) — прочь.
        let skip = if style.hide_internal {
            crate::internal::internal_inline_prefix(self)
        } else {
            0
        };
        let inlined = &self.inlined[skip..];
        match style.inline {
            InlineLabel::Physical => physical(out),
            InlineLabel::Innermost => match inlined.first() {
                Some(i) => write_one(out, &i.function, i.file.as_deref(), i.line, i.column, style),
                None => physical(out),
            },
            InlineLabel::Chain => {
                for i in inlined {
                    write_one(out, &i.function, i.file.as_deref(), i.line, i.column, style);
                    out.push_str(" ← ");
                }
                physical(out);
            }
        }
    }
}

fn write_one(
    out: &mut String,
    function: &str,
    file: Option<&str>,
    line: Option<u32>,
    _column: Option<u32>,
    style: LabelStyle,
) {
    out.push_str(function);
    if let Some(file) = file {
        let file = if style.full_paths {
            file
        } else {
            file_name(file)
        };
        let _ = match line {
            Some(line) => write!(out, " ({file}:{line})"),
            None => write!(out, " ({file})"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(inlined: Vec<InlineFrame>, precision: Precision, file: bool) -> Frame {
        Frame::new(
            "app::outer".into(),
            "app.exe".into(),
            0x1234,
            Some(0x10),
            file.then(|| Arc::from(r"C:\src\app\main.rs")),
            file.then_some(42),
            None,
            inlined,
            precision,
        )
    }

    #[test]
    fn labels() {
        let f = frame(Vec::new(), Precision::Lines, true);
        assert_eq!(&*f.label(), "app::outer (main.rs:42)");
        let mut s = String::new();
        f.write_label(
            &mut s,
            LabelStyle {
                full_paths: true,
                ..LabelStyle::default()
            },
        );
        assert_eq!(s, r"app::outer (C:\src\app\main.rs:42)");

        let inner = InlineFrame {
            function: "alloc::boxed::Box<T>::new".into(),
            file: Some("/rustc/abc/library/alloc/src/boxed.rs".into()),
            line: Some(254),
            column: None,
        };
        let f = frame(vec![inner], Precision::Lines, true);
        assert_eq!(
            &*f.label(),
            "alloc::boxed::Box<T>::new (boxed.rs:254) ← app::outer (main.rs:42)"
        );
        for (inline, want) in [
            (InlineLabel::Physical, "app::outer (main.rs:42)"),
            (
                InlineLabel::Innermost,
                "alloc::boxed::Box<T>::new (boxed.rs:254)",
            ),
        ] {
            let mut s = String::new();
            f.write_label(
                &mut s,
                LabelStyle {
                    inline,
                    ..LabelStyle::default()
                },
            );
            assert_eq!(s, want);
        }
        assert_eq!(f.innermost().2, Some(254));
        assert_eq!(f.depth(), 2);

        // Служебные встроенные (зона профайлера) прячутся по умолчанию.
        let zone = InlineFrame {
            function: "prof_core::callstack::capture".into(),
            file: Some("/src/prof-core/src/callstack.rs".into()),
            line: Some(7),
            column: None,
        };
        let f = frame(vec![zone], Precision::Lines, true);
        assert_eq!(&*f.label(), "app::outer (main.rs:42)");
        let mut s = String::new();
        f.write_label(
            &mut s,
            LabelStyle {
                hide_internal: false,
                ..LabelStyle::default()
            },
        );
        assert_eq!(
            s,
            "prof_core::callstack::capture (callstack.rs:7) ← app::outer (main.rs:42)"
        );

        let f = frame(Vec::new(), Precision::Function, false);
        assert_eq!(&*f.label(), "app::outer+0x10");
        let f = frame(Vec::new(), Precision::Export, false);
        assert_eq!(&*f.label(), "app::outer+0x10 [export]");
    }

    #[test]
    fn module_info() {
        let m = ModuleInfo::new(r"C:\a\b\app.exe", 0x1000, 0x100);
        assert_eq!(m.file_name(), "app.exe");
        assert!(m.contains(0x1000) && m.contains(0x10FF) && !m.contains(0x1100));
        assert!(!m.contains(0xFFF));
        assert_eq!(file_name("/usr/lib/libc.so.6"), "libc.so.6");
    }
}
