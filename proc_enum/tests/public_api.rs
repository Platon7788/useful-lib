//! Проверка публичного API и совместимости прежних путей импорта.

use proc_enum::{ProcStatus, ProcessDelta, ProcessEnumerator, ProcessInfo};

#[test]
fn original_module_path_and_root_exports_remain_compatible() {
    let mut enumerator: proc_enum::core::ProcessEnumerator = ProcessEnumerator::new();
    enumerator.clear_cache();
    assert_eq!(enumerator.cache_size(), 0);
    let _: ProcessDelta = proc_enum::core::ProcessEnumerator::new()
        .enumerate_delta()
        .unwrap_or_default();
    assert_eq!(
        proc_enum::core::SYS_BUF_MAX,
        proc_enum::enumerator::SYS_BUF_MAX
    );
    let _ = ProcessInfo {
        name: "example.exe".into(),
        status: ProcStatus::Running,
        ..ProcessInfo::default()
    };
}

#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
#[test]
fn unsupported_target_is_allocation_free_and_clears_output_on_error() {
    assert_eq!(std::mem::size_of::<ProcessEnumerator>(), 0);
    let mut enumerator = ProcessEnumerator::new();
    let mut out = vec![ProcessInfo::default()];
    assert_eq!(
        enumerator.enumerate_into(&mut out),
        Err(proc_enum::Error::NotSupported)
    );
    assert!(out.is_empty());
    let mut delta = ProcessDelta {
        upsert: vec![ProcessInfo::default()],
        removed: vec![42],
        total: 1,
    };
    assert_eq!(
        enumerator.enumerate_delta_into(&mut delta),
        Err(proc_enum::Error::NotSupported)
    );
    assert!(delta.upsert.is_empty() && delta.removed.is_empty() && delta.total == 0);
}
