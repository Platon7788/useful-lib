//! Атомики кольца: `std` в обычной сборке, `loom` под `--cfg loom`
//! (модельная проверка публикации, закрытия и бюджета, см. `tests/loom.rs`).
//!
//! Через этот модуль идут только атомики [`crate::ring`]; статические флаги
//! профайлера (`const`-инициализация) используют `std` напрямую — loom их
//! не моделирует, и под `--cfg loom` запускаются только loom-тесты.

#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
