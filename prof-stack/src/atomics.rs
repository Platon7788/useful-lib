//! Атомики: `std`, под `--cfg loom` — модели loom (таблица стеков
//! проверяется моделью `loom_model` в `src/table.rs`).

#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
