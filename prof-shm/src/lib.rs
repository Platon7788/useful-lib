//! # prof-shm
//!
//! Живая передача записи `prof-core` из приложения во внешний вьюер через
//! разделяемую память (`xshm`, SPEC §7). Одна строка в приложении:
//!
//! ```no_run
//! # #[cfg(windows)] {
//! let profiler = prof_core::Profiler::new();
//! profiler.set_enabled(true);
//! let _shm = prof_shm::ShmProducer::start(&profiler, prof_shm::ShmConfig::default())
//!     .expect("продюсер");
//! # }
//! ```
//!
//! Во вьюере — [`ShmServer`]: лобби, сессия на приложение
//! ([`Session`] с живой историей `prof_core::LiveCapture`), команды
//! приложению ([`Control`]).
//!
//! **Всё по событиям.** Продюсер без вьюера спит на маяке лобби
//! (`xshm::Beacon`) — ни опроса, ни попыток подключения; вьюер при старте
//! взводит маяк. Передача будится сливом профайлера, приём во вьюере —
//! сообщением канала, UI — публикацией снимка. Смерть любой стороны xshm
//! замечает сам (1–4 мс) — пульса нет. Единственное исключение — полная
//! очередь xshm при медленном вьюере: у неё нет события «место
//! освободилось», и продюсер отступает на 1 мс.
//!
//! **Без потерь в пределах подключения**: только `try_send` (xshm не
//! перезаписывает непрочитанное); своя очередь продюсера ограничена —
//! переполнение выбрасывает старейшие блоки, вьюер видит разрыв `seq`
//! блока. Переподключение начинается с заголовка, всех определений и
//! истории.
//!
//! Только Windows (как xshm); на других ОС крейт пуст.

#![forbid(unsafe_code)]

#[cfg(windows)]
mod producer;
#[cfg(windows)]
pub mod proto;
#[cfg(windows)]
mod server;

#[cfg(windows)]
pub use producer::{ShmConfig, ShmProducer, ShmStats};
#[cfg(windows)]
pub use proto::Control;
#[cfg(windows)]
pub use server::{Session, SessionStats, SessionStatus, ShmServer};
