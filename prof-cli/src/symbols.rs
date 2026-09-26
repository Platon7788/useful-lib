//! `--symbols` / `--symbol-path` / `--all-frames`: символизация стеков
//! памяти (фаза 5b, `prof-symbols`). Только локальные файлы: PDB по пути
//! из модуля и рядом с ним, каталоги `--symbol-path` и локальная часть
//! `_NT_SYMBOL_PATH`; сеть не используется (сетевые пути из записи —
//! тоже: `SymbolConfig::allow_network_paths` выключен). Служебные кадры
//! профайлера (аллокатор, захват стека) по умолчанию скрыты.
//!
//! Испорченный PDB не роняет CLI: паники разборщика ловит `prof-symbols`
//! (`catch_unwind`) — поэтому бинарь собирается только с
//! `panic = "unwind"` (см. `main.rs`).

use std::ops::Deref;
use std::sync::Arc;

use prof_core::Capture;
use prof_core::analysis::{FrameNames, NoSymbols, callstack_text_with, write_frame_label};
use prof_symbols::{
    CaptureSymbols, InlineLabel, LabelStyle, ModuleState, StackEntry, SymbolConfig, SymbolSource,
    Symbolizer, preload_capture, resolve_callstack, trim_internal,
};
use serde_json::{Value, json};

/// Параметры символизации команды.
#[derive(Clone, Debug, Default)]
pub(crate) struct SymbolArgs {
    /// `--symbols` (или задан `--symbol-path`).
    pub enabled: bool,
    /// `--symbol-path` (каждый — `;`-список).
    pub paths: Vec<String>,
    /// `--all-frames`: не прятать служебные кадры.
    pub all_frames: bool,
}

/// Символизатор команды и стиль показа стеков.
pub(crate) struct CliSymbols {
    sym: Symbolizer,
    /// Прятать служебные кадры профайлера.
    pub hide_internal: bool,
}

impl Deref for CliSymbols {
    type Target = Symbolizer;

    fn deref(&self) -> &Symbolizer {
        &self.sym
    }
}

impl SymbolArgs {
    pub(crate) fn new(enabled: bool, paths: Vec<String>, all_frames: bool) -> Self {
        Self {
            enabled: enabled || !paths.is_empty(),
            paths,
            all_frames,
        }
    }

    /// Символизатор, если символизация включена; модули стеков записи
    /// загружаются параллельно.
    pub(crate) fn symbolizer(&self, c: &Capture) -> Option<CliSymbols> {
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
        Some(CliSymbols {
            sym,
            hide_internal: !self.all_frames,
        })
    }
}

/// Подписи кадров для таблиц CLI: физическая функция и строка (цепочка
/// встроенных — в `--json`).
pub(crate) enum Names<'a> {
    Plain,
    Symbols {
        names: CaptureSymbols<'a>,
        sym: &'a CliSymbols,
    },
}

impl<'a> Names<'a> {
    pub(crate) fn new(c: &'a Capture, sym: Option<&'a CliSymbols>) -> Self {
        match sym {
            Some(s) => Self::Symbols {
                names: CaptureSymbols::new(c, s).style(LabelStyle {
                    inline: InlineLabel::Physical,
                    hide_internal: s.hide_internal,
                    ..LabelStyle::default()
                }),
                sym: s,
            },
            None => Self::Plain,
        }
    }
}

impl FrameNames for Names<'_> {
    fn name(&self, addr: u64) -> Option<Arc<str>> {
        match self {
            Self::Plain => NoSymbols.name(addr),
            Self::Symbols { names, .. } => names.name(addr),
        }
    }
}

/// Кадры стека после среза служебных (для текста и `symbolized`).
fn shown(c: &Capture, sym: &CliSymbols, stack: u32) -> (Vec<StackEntry>, usize) {
    let all = resolve_callstack(c, sym, stack);
    let skip = all.len() - trim_internal(&all, sym.hide_internal).len();
    (all, skip)
}

/// Стек текстом: `a ← b ← … +N`, не больше `max` кадров; с символами —
/// без ведущих служебных кадров (если не `--all-frames`).
pub(crate) fn stack_text(c: &Capture, stack: u32, max: usize, names: &Names<'_>) -> String {
    let Names::Symbols { sym, .. } = names else {
        return callstack_text_with(c, stack, max, names);
    };
    let (all, skip) = shown(c, sym, stack);
    let frames = &all[skip..];
    let mut out = String::new();
    for (i, e) in frames.iter().take(max).enumerate() {
        if i > 0 {
            out.push_str(" ← ");
        }
        write_frame_label(&mut out, c, e.address, names);
    }
    if frames.len() > max {
        if !out.is_empty() {
            out.push_str(" ← ");
        }
        out.push_str(&format!("… +{}", frames.len() - max));
    }
    out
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

/// Строка `symbols`: модули стеков и что с их символами. В тексте — только
/// имена файлов модулей (пути машины записи длинные и не нужны в
/// таблице); полный путь — в `--json` (`symbols.modules[].path`).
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

/// `symbols` в `--json`: модули (имя файла и полный путь из записи) и
/// состояние символов.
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
/// встроенные и точность (или причина неудачи). Служебные кадры — только
/// с `--all-frames` (сырые адреса `frames` — всегда все).
pub(crate) fn symbolized_json(c: &Capture, sym: &CliSymbols, stack: u32) -> Option<Value> {
    c.mem().callstack(stack)?;
    let (all, skip) = shown(c, sym, stack);
    Some(json!(
        all[skip..]
            .iter()
            .map(|e| {
                let mut v = json!({ "address": format!("0x{:X}", e.address) });
                if let Some(m) = &e.module {
                    v["module"] = json!(m.file_name());
                    v["offset"] = json!(format!("0x{:X}", e.address - m.base));
                }
                match &e.symbol {
                    Some(Ok(f)) => {
                        let hide = if sym.hide_internal {
                            prof_symbols::internal_inline_prefix(f)
                        } else {
                            0
                        };
                        v["function"] = json!(&*f.function);
                        v["file"] = json!(f.file.as_deref());
                        v["line"] = json!(f.line);
                        v["precision"] = json!(format!("{:?}", f.precision).to_lowercase());
                        v["inlined"] = json!(
                            f.inlined[hide..]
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
