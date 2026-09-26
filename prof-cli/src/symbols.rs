//! `--symbols` / `--symbol-path`: символизация стеков памяти (фаза 5b,
//! `prof-symbols`). Только локальные файлы: PDB по пути из модуля и рядом
//! с ним, каталоги `--symbol-path` и локальная часть `_NT_SYMBOL_PATH`;
//! сеть не используется.

use std::sync::Arc;

use prof_core::Capture;
use prof_core::analysis::{FrameNames, NoSymbols};
use prof_symbols::{
    CaptureSymbols, InlineLabel, LabelStyle, ModuleState, SymbolConfig, SymbolSource, Symbolizer,
    preload_capture, resolve_callstack,
};
use serde_json::{Value, json};

/// Параметры символизации команды.
#[derive(Clone, Debug, Default)]
pub(crate) struct SymbolArgs {
    /// `--symbols` (или задан `--symbol-path`).
    pub enabled: bool,
    /// `--symbol-path` (каждый — `;`-список).
    pub paths: Vec<String>,
}

impl SymbolArgs {
    pub(crate) fn new(enabled: bool, paths: Vec<String>) -> Self {
        Self {
            enabled: enabled || !paths.is_empty(),
            paths,
        }
    }

    /// Символизатор, если символизация включена; модули стеков записи
    /// загружаются параллельно.
    pub(crate) fn symbolizer(&self, c: &Capture) -> Option<Symbolizer> {
        if !self.enabled {
            return None;
        }
        let mut cfg = SymbolConfig::new();
        for p in &self.paths {
            cfg = cfg.with_symbol_path(p, false);
        }
        let sym = Symbolizer::new(cfg.with_env());
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        preload_capture(c, &sym, threads);
        Some(sym)
    }
}

/// Подписи кадров для таблиц CLI: физическая функция и строка (цепочка
/// встроенных — в `--json`).
pub(crate) enum Names<'a> {
    Plain,
    Symbols(CaptureSymbols<'a>),
}

impl<'a> Names<'a> {
    pub(crate) fn new(c: &'a Capture, sym: Option<&'a Symbolizer>) -> Self {
        match sym {
            Some(s) => Self::Symbols(CaptureSymbols::new(c, s).style(LabelStyle {
                inline: InlineLabel::Physical,
                ..LabelStyle::default()
            })),
            None => Self::Plain,
        }
    }
}

impl FrameNames for Names<'_> {
    fn name(&self, addr: u64) -> Option<Arc<str>> {
        match self {
            Self::Plain => NoSymbols.name(addr),
            Self::Symbols(s) => s.name(addr),
        }
    }
}

fn source_text(s: &SymbolSource) -> String {
    match s {
        SymbolSource::Pdb(_) => "pdb".into(),
        SymbolSource::Dwarf(_) => "dwarf".into(),
        SymbolSource::Exports => "exports".into(),
        SymbolSource::SymbolTable(_) => "symbol table".into(),
        _ => "other".into(),
    }
}

/// Строка `symbols`: модули стеков и что с их символами. Пути машины не
/// печатаются — только имена файлов модулей.
pub(crate) fn symbols_line(sym: &Symbolizer) -> String {
    let modules = sym.modules();
    let mut with = Vec::new();
    let mut without = Vec::new();
    for m in &modules {
        match &m.state {
            ModuleState::Loaded { source, note } => {
                let mut s = format!("{} ({})", m.module.file_name(), source_text(source));
                if let Some(n) = note {
                    s.push_str(&format!(" — {}", n.kind()));
                }
                with.push(s);
            }
            ModuleState::Failed(e) => {
                without.push(format!("{} — {}", m.module.file_name(), e.kind()));
            }
            _ => without.push(format!("{} — not loaded", m.module.file_name())),
        }
    }
    let mut line = format!(
        "{} module(s): {} with symbols, {} without",
        modules.len(),
        with.len(),
        without.len()
    );
    if !with.is_empty() {
        line.push_str("; ");
        line.push_str(&with.join(", "));
    }
    if !without.is_empty() {
        line.push_str("; ");
        line.push_str(&without.join(", "));
    }
    line
}

/// `symbols` в `--json`: модули и состояние символов.
pub(crate) fn symbols_json(sym: &Symbolizer) -> Value {
    let st = sym.stats();
    json!({
        "modules": sym.modules().iter().map(|m| {
            let (state, source, error) = match &m.state {
                ModuleState::Loaded { source, note } => (
                    "loaded",
                    Some(source_text(source)),
                    note.as_ref().map(ToString::to_string),
                ),
                ModuleState::Failed(e) => ("failed", None, Some(e.to_string())),
                _ => ("pending", None, None),
            };
            json!({
                "module": m.module.file_name(), "path": &*m.module.path,
                "base": m.module.base, "size": m.module.size,
                "state": state, "source": source, "error": error,
            })
        }).collect::<Vec<_>>(),
        "lookups": st.lookups, "resolved": st.resolved, "failed": st.failed,
    })
}

/// Символизированные кадры стека для `--json` (ключ `symbolized`, рядом с
/// прежним `frames`): адрес, модуль+смещение, функция, файл, строка,
/// встроенные и точность (или причина неудачи).
pub(crate) fn symbolized_json(c: &Capture, sym: &Symbolizer, stack: u32) -> Option<Value> {
    c.mem().callstack(stack)?;
    Some(json!(
        resolve_callstack(c, sym, stack)
            .iter()
            .map(|e| {
                let mut v = json!({ "address": format!("0x{:X}", e.address) });
                if let Some(m) = &e.module {
                    v["module"] = json!(m.file_name());
                    v["offset"] = json!(format!("0x{:X}", e.address - m.base));
                }
                match &e.symbol {
                    Some(Ok(f)) => {
                        v["function"] = json!(&*f.function);
                        v["file"] = json!(f.file.as_deref());
                        v["line"] = json!(f.line);
                        v["precision"] = json!(format!("{:?}", f.precision).to_lowercase());
                        v["inlined"] = json!(
                            f.inlined
                                .iter()
                                .map(|i| json!({
                                    "function": &*i.function, "file": i.file.as_deref(),
                                    "line": i.line,
                                }))
                                .collect::<Vec<_>>()
                        );
                    }
                    Some(Err(e)) => v["error"] = json!(e.kind().describe()),
                    None => {}
                }
                v
            })
            .collect::<Vec<_>>()
    ))
}
