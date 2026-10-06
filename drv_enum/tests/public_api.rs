//! Проверка публичного API и совместимости прежних путей импорта.

use drv_enum::{DriverDelta, DriverEnumerator, DriverInfo, DriverState};

#[test]
fn original_module_path_and_root_exports_remain_compatible() {
    let mut enumerator: drv_enum::core::DriverEnumerator = DriverEnumerator::new();
    enumerator.clear_cache();
    assert_eq!(enumerator.cache_size(), 0);
    assert_eq!(enumerator.last_scm_error(), None);
    assert_eq!(
        drv_enum::core::SYS_BUF_MAX,
        drv_enum::enumerator::SYS_BUF_MAX
    );
    let _ = DriverDelta::default();
    let _ = DriverInfo {
        module_name: "example.sys".into(),
        state: DriverState::Running,
        ..DriverInfo::default()
    };
}

#[cfg(not(all(windows, any(target_arch = "x86", target_arch = "x86_64"))))]
#[test]
fn unsupported_target_is_allocation_free_and_clears_output_on_error() {
    assert_eq!(std::mem::size_of::<DriverEnumerator>(), 0);
    let mut enumerator = DriverEnumerator::new();
    let mut out = vec![DriverInfo::default()];
    assert_eq!(
        enumerator.enumerate_into(&mut out),
        Err(drv_enum::Error::NotSupported)
    );
    assert!(out.is_empty());
    let mut delta = DriverDelta {
        upsert: vec![DriverInfo::default()],
        removed: vec!["example.sys".into()],
        total: 1,
    };
    assert_eq!(
        enumerator.enumerate_delta_into(&mut delta),
        Err(drv_enum::Error::NotSupported)
    );
    assert!(delta.upsert.is_empty() && delta.removed.is_empty() && delta.total == 0);
}
