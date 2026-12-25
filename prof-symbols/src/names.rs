//! Подключение к анализу `prof-core`: реализации
//! [`prof_core::analysis::FrameNames`] — `write_frame_label`, `StackTree`,
//! `callstack_text_with` подписывают кадры `функция (файл:строка)`; кадры
//! без символов остаются `модуль+0xсмещение`. `prof-core` от этого крейта
//! не зависит.

use std::sync::Arc;

use prof_core::analysis::FrameNames;
use prof_core::{Capture, Module};

use crate::cache::Resolution;
use crate::frame::{LabelStyle, ModuleInfo};
use crate::service::{AddressKind, Lookup, Priority, SymbolService};
use crate::symbolizer::Symbolizer;

/// Модуль адреса в списке модулей захвата (по возрастанию базы).
fn module_of(modules: &[Module], addr: u64) -> Option<&Module> {
    let i = modules.partition_point(|m| m.base <= addr).checked_sub(1)?;
    let m = &modules[i];
    m.contains(addr).then_some(m)
}

fn label(r: &Resolution, style: LabelStyle) -> Option<Arc<str>> {
    let f = r.as_ref().ok()?;
    if style == LabelStyle::default() {
        return Some(f.label());
    }
    let mut s = String::new();
    f.write_label(&mut s, style);
    Some(s.into())
}

/// Синхронные имена кадров захвата (CLI, экспорт, тесты): символизирует
/// на месте, блокируя на загрузку модуля при первом адресе в нём. Адреса
/// — адреса возврата (`DefCallstack`).
#[derive(Clone, Copy, Debug)]
pub struct CaptureSymbols<'a> {
    modules: &'a [Module],
    symbolizer: &'a Symbolizer,
    style: LabelStyle,
}

impl<'a> CaptureSymbols<'a> {
    /// Имена по модулям захвата.
    #[must_use]
    pub fn new(capture: &'a Capture, symbolizer: &'a Symbolizer) -> Self {
        Self::with_modules(capture.mem().modules(), symbolizer)
    }

    /// Имена по списку модулей (по возрастанию базы, как
    /// `Capture::mem().modules()`).
    #[must_use]
    pub const fn with_modules(modules: &'a [Module], symbolizer: &'a Symbolizer) -> Self {
        Self {
            modules,
            symbolizer,
            style: LabelStyle::DEFAULT,
        }
    }

    /// Стиль подписей.
    #[must_use]
    pub const fn style(mut self, style: LabelStyle) -> Self {
        self.style = style;
        self
    }

    /// Кадр адреса возврата: модуль и результат; `None` — адрес вне
    /// модулей захвата.
    #[must_use]
    pub fn resolve(&self, addr: u64) -> Option<(ModuleInfo, Resolution)> {
        let m = ModuleInfo::from(module_of(self.modules, addr)?);
        let r = self.symbolizer.resolve_return(&m, addr);
        Some((m, r))
    }
}

impl FrameNames for CaptureSymbols<'_> {
    fn name(&self, addr: u64) -> Option<Arc<str>> {
        let m = ModuleInfo::from(module_of(self.modules, addr)?);
        label(&self.symbolizer.resolve_return(&m, addr), self.style)
    }
}

/// Имена кадров для UI: из кэша или в очередь [`SymbolService`] — кадр UI
/// не ждёт символизации; пока символа нет, подпись — `модуль+0xсмещение`,
/// по событию [`crate::ReadyEvent`] UI перерисовывается и видит имя.
#[derive(Clone, Copy, Debug)]
pub struct ServiceNames<'a> {
    modules: &'a [Module],
    service: &'a SymbolService,
    priority: Priority,
    style: LabelStyle,
}

impl<'a> ServiceNames<'a> {
    /// Имена по модулям захвата; запросы — с приоритетом «видимые».
    #[must_use]
    pub fn new(capture: &'a Capture, service: &'a SymbolService) -> Self {
        Self::with_modules(capture.mem().modules(), service)
    }

    /// Имена по списку модулей.
    #[must_use]
    pub const fn with_modules(modules: &'a [Module], service: &'a SymbolService) -> Self {
        Self {
            modules,
            service,
            priority: Priority::Visible,
            style: LabelStyle::DEFAULT,
        }
    }

    /// Приоритет запросов.
    #[must_use]
    pub const fn priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    /// Стиль подписей.
    #[must_use]
    pub const fn style(mut self, style: LabelStyle) -> Self {
        self.style = style;
        self
    }

    /// Ответ без ожидания для адреса возврата; `None` — вне модулей.
    #[must_use]
    pub fn lookup(&self, addr: u64) -> Option<Lookup> {
        let m = ModuleInfo::from(module_of(self.modules, addr)?);
        Some(
            self.service
                .lookup(&m, addr, AddressKind::Return, self.priority),
        )
    }
}

impl FrameNames for ServiceNames<'_> {
    fn name(&self, addr: u64) -> Option<Arc<str>> {
        match self.lookup(addr)? {
            Lookup::Ready(f) => label(&Ok(f), self.style),
            Lookup::Failed(_) | Lookup::Pending => None,
        }
    }
}

/// Кадр стека захвата.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackEntry {
    /// Записанный адрес (адрес возврата).
    pub address: u64,
    /// Модуль адреса (`None` — вне известных модулей).
    pub module: Option<ModuleInfo>,
    /// Символ (`None` — вне модулей).
    pub symbol: Option<Resolution>,
}

/// Символизировать стек `DefCallstack` целиком (синхронно): кадры от места
/// события наружу. Неизвестный id — пустой список.
#[must_use]
pub fn resolve_callstack(
    capture: &Capture,
    symbolizer: &Symbolizer,
    stack: u32,
) -> Vec<StackEntry> {
    let names = CaptureSymbols::new(capture, symbolizer);
    capture
        .mem()
        .callstack(stack)
        .unwrap_or(&[])
        .iter()
        .map(|&address| match names.resolve(address) {
            Some((m, r)) => StackEntry {
                address,
                module: Some(m),
                symbol: Some(r),
            },
            None => StackEntry {
                address,
                module: None,
                symbol: None,
            },
        })
        .collect()
}

/// Модули захвата как [`ModuleInfo`].
#[must_use]
pub fn capture_modules(capture: &Capture) -> Vec<ModuleInfo> {
    capture
        .mem()
        .modules()
        .iter()
        .map(ModuleInfo::from)
        .collect()
}

/// Загрузить символы всех модулей захвата, на которые указывают стеки
/// (параллельно, потоков — не больше `threads`); возвращает число
/// модулей. Для CLI: загрузка больших PDB идёт одновременно, а не по
/// очереди первым адресом.
pub fn preload_capture(capture: &Capture, symbolizer: &Symbolizer, threads: usize) -> usize {
    let m = capture.mem();
    let mut used = vec![false; m.modules().len()];
    for id in 1..=u32::try_from(m.callstack_count()).unwrap_or(u32::MAX) {
        for &a in m.callstack(id).unwrap_or(&[]) {
            let i = m.modules().partition_point(|x| x.base <= a);
            if let Some(i) = i.checked_sub(1)
                && m.modules()[i].contains(a)
            {
                used[i] = true;
            }
        }
    }
    let list: Vec<ModuleInfo> = m
        .modules()
        .iter()
        .zip(&used)
        .filter(|(_, u)| **u)
        .map(|(x, _)| ModuleInfo::from(x))
        .collect();
    preload_modules(&list, symbolizer, threads);
    list.len()
}

fn preload_modules(list: &[ModuleInfo], symbolizer: &Symbolizer, threads: usize) {
    // Порядок `Symbolizer::modules` — по первому обращению: без этого его
    // решала бы гонка потоков.
    for module in list {
        symbolizer.register(module);
    }
    let threads = threads.clamp(1, list.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(module) = list.get(i) else { break };
                    let _ = symbolizer.preload(module);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preloaded_modules_keep_the_order_of_the_capture() {
        let list: Vec<ModuleInfo> = (0..16u64)
            .map(|i| ModuleInfo::new(format!("нет-{i}.exe"), 0x1_0000 * (i + 1), 0x1000))
            .collect();
        for _ in 0..200 {
            let sym = Symbolizer::default();
            preload_modules(&list, &sym, 8);
            let got: Vec<u64> = sym.modules().iter().map(|m| m.module.base).collect();
            let want: Vec<u64> = list.iter().map(|m| m.base).collect();
            assert_eq!(got, want);
        }
    }
}
