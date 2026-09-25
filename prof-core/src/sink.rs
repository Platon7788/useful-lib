//! Синки: получатели сливов профайлера (SPEC §4.2).
//!
//! Коллектор (фоновый поток `prof-collector` или [`crate::Profiler::drain_now`])
//! перекодирует кольца потоков в wire-блоки и раздаёт один и тот же
//! [`Snapshot`] всем синкам по очереди. Из коробки:
//!
//! * [`crate::Collector`] — живой [`crate::Capture`] для панели в процессе;
//! * [`crate::export::StreamRecorder`] — файл `.prof` (lz4, индекс, футер);
//! * [`ChannelSink`] — копии сливов в канал (тесты, свои потребители);
//! * транспорт xshm (`prof-shm`, Фаза 4) — тот же трейт.
//!
//! Синк, добавленный позже старта, первым получает **преамбулу** —
//! системные блоки со всеми определениями (колсайты, графики, потоки,
//! сведения о приложении), — поэтому поток синка самодостаточен.

use std::sync::mpsc;

use crate::snapshot::Snapshot;

/// Получатель сливов. Вызывается на потоке коллектора (или на потоке,
/// позвавшем [`crate::Profiler::drain_now`]), по одному вызову за раз.
pub trait Sink: Send {
    /// Очередной слив: блоки системного потока и потоков ОС. Пустых
    /// сливов (ни блоков, ни потерь) профайлер не отдаёт — кроме
    /// преамбулы нового синка.
    fn on_snapshot(&mut self, snapshot: &Snapshot);

    /// Слив оказался пустым (данные кончились; коллектор делает ещё один
    /// контрольный слив и засыпает). Для работы по времени без своих
    /// таймеров — например, сброс файла по интервалу. По умолчанию ничего;
    /// не будите здесь потребителей — простой должен оставаться простоем.
    fn on_idle(&mut self) {}

    /// Коллектор засыпает без таймера: до новых данных синк больше не
    /// позовут. Дописать буферы (файл — сбросить хвост на диск). Зовётся
    /// один раз на переход в сон. По умолчанию ничего.
    fn on_sleep(&mut self) {}

    /// Синк отключается ([`crate::Profiler::remove_sink`],
    /// [`crate::Profiler::shutdown`]): дописать хвосты (индекс файла).
    fn on_close(&mut self) {}
}

/// Номер синка в профайлере.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SinkId(pub(crate) u64);

/// Копии сливов в канал `std::sync::mpsc`. Пустые сливы не шлются.
#[derive(Debug)]
pub struct ChannelSink {
    tx: mpsc::Sender<Snapshot>,
}

impl ChannelSink {
    /// Синк и приёмник его сливов.
    #[must_use]
    pub fn new() -> (Self, mpsc::Receiver<Snapshot>) {
        let (tx, rx) = mpsc::channel();
        (Self { tx }, rx)
    }
}

impl Sink for ChannelSink {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        if snapshot.is_empty() && snapshot.dropped_events == 0 {
            return;
        }
        let mut copy = Snapshot::new();
        copy.append_copy(snapshot);
        // Приёмник ушёл — сливы просто некому отдавать.
        let _ = self.tx.send(copy);
    }
}
