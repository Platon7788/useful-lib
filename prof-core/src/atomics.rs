//! Атомики кольца и ворот сна: `std` в обычной сборке, `loom` под
//! `--cfg loom` (модельная проверка публикации, закрытия, бюджета и
//! пробуждения коллектора, см. `tests/loom.rs`).
//!
//! Через этот модуль идут только атомики [`crate::ring`] и
//! [`crate::gate`]; статические флаги профайлера (`const`-инициализация)
//! используют `std` напрямую — loom их не моделирует, и под `--cfg loom`
//! запускаются только loom-тесты.

#[cfg(loom)]
pub(crate) use loom::sync::Mutex;
#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

#[cfg(not(loom))]
pub(crate) use std::sync::Mutex;
#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
