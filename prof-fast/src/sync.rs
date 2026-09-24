//! Атомики кольца: `std` в обычной сборке, `loom` под `--cfg loom`
//! (модельная проверка производителя, см. `tests/loom.rs`).
//!
//! Через этот модуль идут только атомики [`crate::ring`]. Полоса потока
//! ([`crate::lane`]) атомиков не содержит, под loom не моделируется (она
//! однопоточна по построению — `thread_local!`), её проверяет miri.

#[cfg(loom)]
pub use loom::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(loom))]
pub use std::sync::atomic::{AtomicU64, Ordering};
