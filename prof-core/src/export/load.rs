//! Политика загрузки захвата: бюджет входа/модели и кооперативная отмена.

use crate::{Capture, format::FormatError};

/// Пределы одной загрузки. Оценка модели не включает исходный файл,
/// строки метаданных, аллокатор, другие захваты и удерживаемые снимки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadLimits {
    /// Максимум входных байт до разбора заголовка.
    pub max_input_bytes: usize,
    /// Максимум оценки `Capture::memory().total()`; проверяется между
    /// wire-блоками и после уточнения bulk-анализа. Возможен выход на
    /// стоимость заголовка, одного блока или завершающего уточнения; это не строгий RAM cap.
    pub max_model_bytes: usize,
}

impl LoadLimits {
    /// Без прикладных ограничений; форматные пределы сохраняются.
    pub const UNLIMITED: Self = Self {
        max_input_bytes: usize::MAX,
        max_model_bytes: usize::MAX,
    };
}

impl Default for LoadLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 256 << 20,
            max_model_bytes: 512 << 20,
        }
    }
}

/// Прогресс на границе блоков; значения — оценка, не RSS процесса.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoadProgress {
    /// Обработано wire-блоков или повреждённых фрагментов.
    pub blocks: usize,
    /// Оценка памяти построенной модели.
    pub model_bytes: usize,
}

/// Причина отказа от загрузки; незавершённая модель не подменяет прежнюю.
#[derive(Debug)]
pub enum LoadError {
    /// Неподдерживаемый или повреждённый формат.
    Format(FormatError),
    /// Отмена потребителем.
    Cancelled,
    /// Вход превышает прикладной предел.
    InputLimit {
        /// Фактический размер.
        actual: usize,
        /// Предел.
        limit: usize,
    },
    /// Оценка модели превышает прикладной предел.
    ModelLimit {
        /// Фактическая оценка.
        actual: usize,
        /// Предел.
        limit: usize,
    },
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(e) => write!(f, "{e}"),
            Self::Cancelled => f.write_str("загрузка отменена"),
            Self::InputLimit { actual, limit } => {
                write!(f, "вход {actual} байт превышает предел {limit}")
            }
            Self::ModelLimit { actual, limit } => {
                write!(f, "оценка модели {actual} байт превышает предел {limit}")
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// Загрузить с бюджетами и кооперативной отменой. Callback возвращает
/// `false` для отмены; проверка выполняется до разбора и между блоками.
/// Оборванный файловый хвост восстанавливается как у `load_capture`.
///
/// # Errors
///
/// Формат, отмена, входной предел или оценочный предел модели.
pub fn load_capture_with(
    bytes: &[u8],
    limits: LoadLimits,
    mut keep_going: impl FnMut(LoadProgress) -> bool,
) -> Result<Capture, LoadError> {
    if bytes.len() > limits.max_input_bytes {
        return Err(LoadError::InputLimit {
            actual: bytes.len(),
            limit: limits.max_input_bytes,
        });
    }
    let mut progress = LoadProgress::default();
    if !keep_going(progress) {
        return Err(LoadError::Cancelled);
    }
    if !bytes.starts_with(&crate::format::STREAM_MAGIC) {
        return Err(LoadError::Format(FormatError::BadMagic));
    }
    let mut capture = Capture::new();
    let mut stop = None;
    let result = capture.ingest_stream_while(bytes, |capture| {
        progress.blocks = progress.blocks.saturating_add(1);
        progress.model_bytes = capture.memory().total();
        if progress.model_bytes > limits.max_model_bytes {
            stop = Some(LoadError::ModelLimit {
                actual: progress.model_bytes,
                limit: limits.max_model_bytes,
            });
            return false;
        }
        if !keep_going(progress) {
            stop = Some(LoadError::Cancelled);
            return false;
        }
        true
    });
    if let Some(error) = stop {
        return Err(error);
    }
    match result {
        Ok(_) => {}
        Err(FormatError::Truncated) => capture.note_malformed_block(),
        Err(error) => return Err(LoadError::Format(error)),
    }
    progress.model_bytes = capture.memory().total();
    if progress.model_bytes > limits.max_model_bytes {
        return Err(LoadError::ModelLimit {
            actual: progress.model_bytes,
            limit: limits.max_model_bytes,
        });
    }
    if !keep_going(progress) {
        return Err(LoadError::Cancelled);
    }
    Ok(capture)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_budget_is_checked_before_format() {
        let result = load_capture_with(
            &[0; 8],
            LoadLimits {
                max_input_bytes: 4,
                ..LoadLimits::UNLIMITED
            },
            |_| true,
        );
        assert!(matches!(
            result,
            Err(LoadError::InputLimit {
                actual: 8,
                limit: 4
            })
        ));
    }
    #[test]
    fn cancellation_is_checked_before_format() {
        assert!(matches!(
            load_capture_with(&[0; 8], LoadLimits::UNLIMITED, |_| false),
            Err(LoadError::Cancelled)
        ));
    }

    fn capture_file() -> Vec<u8> {
        let p = crate::Profiler::manual();
        p.set_enabled(true);
        let id = crate::intern(crate::Location::new(
            "budget zone",
            file!(),
            line!(),
            "load",
        ));
        for _ in 0..20 {
            let guard = p.zone_id(id);
            p.advance(1);
            drop(guard);
        }
        let mut capture = Capture::new();
        capture.ingest(&p.sync());
        let mut bytes = Vec::new();
        super::super::save_capture(&capture, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn model_budget_refuses_a_decoded_capture() {
        let bytes = capture_file();
        assert!(matches!(
            load_capture_with(
                &bytes,
                LoadLimits {
                    max_model_bytes: 0,
                    ..LoadLimits::UNLIMITED
                },
                |_| true
            ),
            Err(LoadError::ModelLimit { .. })
        ));
    }

    #[test]
    fn cancellation_during_decode_and_unlimited_roundtrip() {
        let bytes = capture_file();
        assert!(matches!(
            load_capture_with(&bytes, LoadLimits::UNLIMITED, |p| p.blocks == 0),
            Err(LoadError::Cancelled)
        ));
        let capture = load_capture_with(&bytes, LoadLimits::UNLIMITED, |_| true).unwrap();
        assert_eq!(capture.zone_count(), 20);
        assert!(capture.integrity().is_complete());
    }
    /// Парный диагностический замер; не performance gate и не обещание скорости.
    #[test]
    #[ignore = "ручной парный замер загрузки"]
    fn paired_load_policy_timing() {
        use std::time::{Duration, Instant};
        let capture = crate::analysis::synth::synth_capture(&crate::analysis::synth::SynthConfig {
            frames: 200,
            workers: 32,
            draws_per_frame: 20,
            tiny_per_frame: 10,
            memory: true,
            ..Default::default()
        });
        let mut bytes = Vec::new();
        super::super::save_capture(&capture, &mut bytes).unwrap();
        let mut baseline = Duration::ZERO;
        let mut bounded = Duration::ZERO;
        for i in 0..8 {
            for limited in [i % 2 == 0, i % 2 != 0] {
                let start = Instant::now();
                let loaded = if limited {
                    load_capture_with(&bytes, LoadLimits::default(), |_| true).unwrap()
                } else {
                    super::super::load_capture(&bytes).unwrap()
                };
                let elapsed = start.elapsed();
                assert_eq!(loaded.zone_count(), capture.zone_count());
                assert_eq!(loaded.lanes().count(), capture.lanes().count());
                assert!(loaded.integrity().is_complete());
                if limited {
                    bounded += elapsed;
                } else {
                    baseline += elapsed;
                }
            }
        }
        eprintln!(
            "paired load: input={} zones={} lanes={} legacy={:?} policy={:?} ratio={:.3}",
            bytes.len(),
            capture.zone_count(),
            capture.lanes().count(),
            baseline,
            bounded,
            bounded.as_secs_f64() / baseline.as_secs_f64()
        );
    }
}
