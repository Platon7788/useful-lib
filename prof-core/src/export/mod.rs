//! Сохранение, загрузка и экспорт.
//!
//! * [`save_capture`] / [`load_capture`] — файл `.prof`: тот же поток, что
//!   идёт из профайлера (SPEC §3.5): заголовок, блоки (по умолчанию в
//!   сегментах LZ4), индекс, футер. Файл без футера (крах записи)
//!   читается до последнего целого кадра.
//! * [`StreamRecorder`] — запись живого потока в файл/буфер по мере
//!   сливов (синк профайлера).
//! * [`file_index`] — индекс файла (из футера или восстановленный).
//! * `write_chrome_trace` (фича `chrome`) — JSON Chrome Trace Event
//!   (открывается в Perfetto и `chrome://tracing`).

mod atomic;
#[cfg(feature = "chrome")]
mod chrome;
mod file;
mod load;

pub use atomic::write_atomic;
pub use load::{LoadError, LoadLimits, LoadProgress, load_capture_with};

#[cfg(feature = "chrome")]
pub use chrome::write_chrome_trace;
pub use file::{
    Compression, RecorderOptions, StreamRecorder, file_index, load_capture, save_capture,
    save_capture_with,
};
