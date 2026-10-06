//! Снимок активных сервисов драйверов: постраничный SCM-запрос и
//! ограниченный текущим буфером разбор UTF-16. Сопоставление со списком
//! модулей по basename — эвристика; неоднозначные ключи не сопоставляются.

#![cfg(all(windows, any(target_arch = "x86", target_arch = "x86_64")))]

use crate::{error::Error, types::DriverState};
use std::collections::HashMap;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{ERROR_INVALID_DATA, ERROR_MORE_DATA, GetLastError};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ENUM_SERVICE_STATUS_PROCESSW, EnumServicesStatusExW, OpenSCManagerW,
    SC_ENUM_PROCESS_INFO, SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_FILE_SYSTEM_DRIVER,
    SERVICE_KERNEL_DRIVER,
};

const SCM_BUFFER_BYTES: usize = 256 * 1024;
const SCM_MAX_PAGES: usize = 64;

pub(crate) struct ScmSnapshot {
    inner: HashMap<String, Option<(Arc<str>, DriverState)>>,
}

struct ScmHandle(*mut std::ffi::c_void);
impl Drop for ScmHandle {
    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: единственный владелец ненулевого дескриптора SCM;
        // Drop закрывает его один раз, включая возврат ошибки и панику.
        unsafe { CloseServiceHandle(self.0) };
    }
}

struct Page {
    count: usize,
    more: bool,
}

impl ScmSnapshot {
    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    pub(crate) fn build() -> Result<Self, Error> {
        // SAFETY: null выбирает локальную машину и стандартную БД SCM.
        // Запрашивается только право перечисления.
        let handle = unsafe {
            OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_ENUMERATE_SERVICE,
            )
        };
        if handle.is_null() {
            // SAFETY: GetLastError читает код именно предыдущего вызова.
            let gle = unsafe { GetLastError() };
            return Err(Error::SCMOpenFailed { gle });
        }
        let handle = ScmHandle(handle);
        Self::enumerate_pages(|buffer, resume| {
            let mut needed = 0;
            let mut count = 0;
            // SAFETY: Vec<u64> выровнен для SCM-структур; 256 KiB
            // и все выходные параметры доступны для записи. Строковые
            // указатели после вызова проверяются только внутри буфера.
            let ok = unsafe {
                EnumServicesStatusExW(
                    handle.0,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_KERNEL_DRIVER | SERVICE_FILE_SYSTEM_DRIVER,
                    SERVICE_ACTIVE,
                    buffer.as_mut_ptr().cast(),
                    SCM_BUFFER_BYTES as u32,
                    &raw mut needed,
                    &raw mut count,
                    resume,
                    std::ptr::null(),
                )
            };
            let more = if ok != 0 {
                false
            } else {
                // SAFETY: код считывается до следующего вызова Win32.
                let gle = unsafe { GetLastError() };
                if gle != ERROR_MORE_DATA {
                    return Err(Error::SCMEnumFailed { gle });
                }
                true
            };
            Ok(Page {
                count: count as usize,
                more,
            })
        })
    }

    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn enumerate_pages(
        mut call: impl FnMut(&mut [u64], &mut u32) -> Result<Page, Error>,
    ) -> Result<Self, Error> {
        let mut buffer = vec![0u64; SCM_BUFFER_BYTES / 8];
        let mut resume = 0;
        let mut inner = HashMap::new();
        for _ in 0..SCM_MAX_PAGES {
            let previous_resume = resume;
            buffer.fill(0);
            let page = call(&mut buffer, &mut resume)?;
            // SAFETY: u64 имеет инициализированные байты, буфер не меняется
            // до завершения разбора; размер соответствует его длине.
            let bytes = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), SCM_BUFFER_BYTES)
            };
            Self::read_page(bytes, page.count, &mut inner)?;
            if !page.more {
                return Ok(Self { inner });
            }
            if resume == 0 || resume == previous_resume {
                return Err(Error::SCMEnumFailed {
                    gle: ERROR_INVALID_DATA,
                });
            }
        }
        Err(Error::SCMEnumFailed {
            gle: ERROR_MORE_DATA,
        })
    }

    // Локальное исключение: FFI-вызов или ограниченное чтение NT/SCM-layout.
    #[allow(unsafe_code)]
    fn read_page(
        bytes: &[u8],
        count: usize,
        inner: &mut HashMap<String, Option<(Arc<str>, DriverState)>>,
    ) -> Result<(), Error> {
        let entry_size = std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
        let records_end = count
            .checked_mul(entry_size)
            .filter(|&end| end <= bytes.len())
            .ok_or(Error::SCMEnumFailed {
                gle: ERROR_INVALID_DATA,
            })?;
        for i in 0..count {
            // SAFETY: все записи помещаются в срез; read_unaligned
            // не требует выравнивания и читает FFI-структуру без ссылок.
            let entry = unsafe {
                bytes
                    .as_ptr()
                    .add(i * entry_size)
                    .cast::<ENUM_SERVICE_STATUS_PROCESSW>()
                    .read_unaligned()
            };
            let name = bounded_wstr(bytes, records_end, entry.lpServiceName as usize)
                .filter(|name| !name.is_empty())
                .ok_or(Error::SCMEnumFailed {
                    gle: ERROR_INVALID_DATA,
                })?;
            let key = strip_sys_ext_ci(&name).to_lowercase();
            let value = (
                Arc::from(name),
                map_scm_state(entry.ServiceStatusProcess.dwCurrentState),
            );
            inner
                .entry(key)
                .and_modify(|existing| {
                    if existing.as_ref() != Some(&value) {
                        *existing = None;
                    }
                })
                .or_insert(Some(value));
        }
        Ok(())
    }

    pub(crate) fn lookup(&self, basename_lower: &str) -> Option<(&Arc<str>, DriverState)> {
        self.inner
            .get(basename_lower)?
            .as_ref()
            .map(|(name, state)| (name, *state))
    }

    #[cfg(test)]
    pub(crate) fn from_services(services: &[(&str, DriverState)]) -> Self {
        Self {
            inner: services
                .iter()
                .map(|(name, state)| {
                    (
                        strip_sys_ext_ci(name).to_lowercase(),
                        Some((Arc::from(*name), *state)),
                    )
                })
                .collect(),
        }
    }
}

fn bounded_wstr(bytes: &[u8], records_end: usize, address: usize) -> Option<String> {
    let offset = address.checked_sub(bytes.as_ptr() as usize)?;
    if offset < records_end || !offset.is_multiple_of(2) {
        return None;
    }
    let tail = bytes.get(offset..)?;
    let pairs = tail.as_chunks::<2>().0;
    let length = pairs.iter().position(|pair| *pair == [0, 0])?;
    Some(
        char::decode_utf16(pairs[..length].iter().map(|pair| u16::from_le_bytes(*pair)))
            .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

fn map_scm_state(dw: u32) -> DriverState {
    match dw {
        7 => DriverState::Paused,
        3 => DriverState::Unloading,
        _ => DriverState::Running,
    }
}

pub(crate) fn strip_sys_ext_ci(name: &str) -> &str {
    match name
        .len()
        .checked_sub(4)
        .and_then(|offset| name.get(offset..).map(|suffix| (offset, suffix)))
    {
        Some((offset, suffix)) if suffix.eq_ignore_ascii_case(".sys") => &name[..offset],
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn suffix_is_unicode_safe_and_case_insensitive() {
        for name in ["é.sys", "драйвер.Sys", "aéxxx", "😀", "a😀"] {
            let stripped = strip_sys_ext_ci(name);
            assert!(name.starts_with(stripped));
        }
        assert_eq!(strip_sys_ext_ci("NTFS.sYs"), "NTFS");
        assert_eq!(strip_sys_ext_ci("aéxxx"), "aéxxx");
    }
    #[test]
    fn strings_are_bounded_by_current_page() {
        let bytes = [0x41, 0, 0, 0, 0x42, 0];
        let base = bytes.as_ptr() as usize;
        assert_eq!(bounded_wstr(&bytes, 0, base).as_deref(), Some("A"));
        assert_eq!(bounded_wstr(&bytes, 0, base + 4), None);
        assert_eq!(bounded_wstr(&bytes, 0, base + 1), None);
        assert_eq!(bounded_wstr(&bytes, 2, base), None);
        assert_eq!(bounded_wstr(&bytes, 0, usize::MAX), None);
    }
    #[test]
    fn paging_preserves_resume_and_stops_on_success() {
        let mut calls = 0;
        let snapshot = ScmSnapshot::enumerate_pages(|_, resume| {
            calls += 1;
            assert_eq!(*resume, (calls - 1) as u32);
            *resume = calls as u32;
            Ok(Page {
                count: 0,
                more: calls < 3,
            })
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(snapshot.inner.is_empty());
    }
    #[test]
    fn paging_rejects_stalled_resume_and_invalid_count() {
        assert!(
            ScmSnapshot::enumerate_pages(|_, _| Ok(Page {
                count: 0,
                more: true
            }))
            .is_err()
        );
        assert!(
            ScmSnapshot::enumerate_pages(|_, _| Ok(Page {
                count: usize::MAX,
                more: false
            }))
            .is_err()
        );
    }
    #[test]
    fn paging_propagates_access_denied() {
        assert!(matches!(
            ScmSnapshot::enumerate_pages(|_, _| Err(Error::SCMEnumFailed { gle: 5 })),
            Err(Error::SCMEnumFailed { gle: 5 })
        ));
    }

    fn page(names: &[&str]) -> Vec<u8> {
        let entry_size = std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
        let mut bytes = vec![
            0;
            entry_size * names.len()
                + names
                    .iter()
                    .map(|name| (name.encode_utf16().count() + 1) * 2)
                    .sum::<usize>()
        ];
        let mut offset = entry_size * names.len();
        for (index, name) in names.iter().enumerate() {
            let pointer = (bytes.as_ptr() as usize + offset).to_ne_bytes();
            let field = index * entry_size
                + std::mem::offset_of!(ENUM_SERVICE_STATUS_PROCESSW, lpServiceName);
            bytes[field..field + pointer.len()].copy_from_slice(&pointer);
            for unit in name.encode_utf16().chain(std::iter::once(0)) {
                bytes[offset..offset + 2].copy_from_slice(&unit.to_ne_bytes());
                offset += 2;
            }
        }
        bytes
    }

    #[test]
    fn page_copies_unicode_names_and_rejects_ambiguous_keys() {
        let bytes = page(&["драйвер", "example", "example.Sys"]);
        let mut inner = HashMap::new();
        ScmSnapshot::read_page(&bytes, 3, &mut inner).unwrap();
        drop(bytes);
        let snapshot = ScmSnapshot { inner };
        assert_eq!(snapshot.lookup("драйвер").unwrap().0.as_ref(), "драйвер");
        assert!(snapshot.lookup("example").is_none());
    }

    #[test]
    fn page_rejects_pointer_outside_its_allocation() {
        let mut bytes = page(&["example"]);
        let field = std::mem::offset_of!(ENUM_SERVICE_STATUS_PROCESSW, lpServiceName);
        bytes[field..field + std::mem::size_of::<usize>()]
            .copy_from_slice(&usize::MAX.to_ne_bytes());
        assert!(matches!(
            ScmSnapshot::read_page(&bytes, 1, &mut HashMap::new()),
            Err(Error::SCMEnumFailed {
                gle: ERROR_INVALID_DATA
            })
        ));
    }
}
