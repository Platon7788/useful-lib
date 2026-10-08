//! Запись файла с сохранением прежней версии при ошибке.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        // Только свой create_new-файл; успешный rename уже убрал его.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Записать файл через отдельный временный файл в той же директории.
/// Успешная операция заменяет прежний файл; при конкурентных операциях
/// побеждает последнее успешное переименование. Это не блокировка пути.
/// Атомарность переименования зависит от файловой системы; гарантия
/// восстановления при потере питания не обещается.
///
/// # Errors
///
/// Ошибка создания, записи, синхронизации или переименования.
pub fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ожидается путь файла",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut created = None;
    for _ in 0..256 {
        let temporary = parent.join(format!(
            ".prof-write-{}-{}.part",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => {
                created = Some((Cleanup(temporary), file));
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let (temporary, mut file) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "не удалось создать уникальный временный файл",
        )
    })?;
    write(&mut file)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary.0, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn failed_write_preserves_previous_file() {
        let dir = std::env::temp_dir().join(format!(
            "prof-atomic-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("capture.json");
        std::fs::write(&path, b"previous complete capture").unwrap();
        let result = write_atomic(&path, |file| {
            file.write_all(b"partial replacement")?;
            Err(io::Error::other("injected writer failure"))
        });
        assert!(result.is_err());
        let actual = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(actual, b"previous complete capture");
    }

    #[test]
    fn concurrent_failed_write_does_not_remove_successful_writers_file() {
        let dir = std::env::temp_dir().join(format!(
            "prof-atomic-pair-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("capture.json");
        std::fs::write(&path, b"old").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                write_atomic(&path, |file| {
                    file.write_all(b"new complete")?;
                    barrier.wait();
                    Ok(())
                })
            });
            let b = scope.spawn(|| {
                write_atomic(&path, |file| {
                    file.write_all(b"broken")?;
                    barrier.wait();
                    Err(io::Error::other("injected failure"))
                })
            });
            assert!(a.join().unwrap().is_ok());
            assert!(b.join().unwrap().is_err());
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"new complete");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
