//! Чтение захватов и бюджетов.

use std::path::Path;

use prof_core::Capture;
use prof_core::insights::Budgets;

use crate::Fail;

/// Прочитать `.prof` (файл без футера и с испорченным хвостом тоже
/// читается — до последнего целого кадра).
pub(crate) fn capture(path: &Path) -> Result<(Capture, u64), Fail> {
    let bytes = std::fs::read(path).map_err(|e| Fail::input(format!("{}: {e}", path.display())))?;
    let capture = prof_core::export::load_capture(&bytes).map_err(|e| {
        Fail::input(format!(
            "{}: not a readable prof capture: {e}",
            path.display()
        ))
    })?;
    Ok((capture, bytes.len() as u64))
}

/// Прочитать бюджеты TOML (неизвестные ключи — ошибка).
pub(crate) fn budgets(path: &Path) -> Result<Budgets, Fail> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Fail::input(format!("{}: {e}", path.display())))?;
    let budgets: Budgets = toml::from_str(&text)
        .map_err(|e| Fail::input(format!("{}: invalid budgets: {e}", path.display())))?;
    budgets
        .validate()
        .map_err(|e| Fail::input(format!("{}: invalid budgets: {e}", path.display())))?;
    Ok(budgets)
}
