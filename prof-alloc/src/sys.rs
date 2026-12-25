//! Вызовы ОС пути хука: имя потока ОС без `std` и без выделений.
//!
//! Windows — прямой линковкой с `ntdll` (как `prof_fast::barrier`,
//! xshm и `prof-stack`). Стеки, модули и раскрутка — в `prof-stack`.

#[cfg(windows)]
mod imp {
    use core::ffi::c_void;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationThread(
            thread: isize,
            class: u32,
            info: *mut c_void,
            info_len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }

    /// `NtCurrentThread()` — псевдодескриптор текущего потока.
    const CURRENT_THREAD: isize = -2;
    /// `ThreadNameInformation` (Windows 10 1607+).
    const THREAD_NAME_INFORMATION: u32 = 38;

    /// Имя текущего потока ОС (`SetThreadDescription`; `std` ставит его
    /// потокам с `Builder::name`) в UTF-8 в `out`; длина (0 — нет имени,
    /// старая ОС). Без выделений и без `std::thread::current` — для пути
    /// хука аллокатора (`prof_core::mem::set_thread_name_source`).
    pub(crate) fn thread_name(out: &mut [u8]) -> usize {
        // `UNICODE_STRING` и символы за ним — до 255 символов.
        let mut buf = [0u64; 66];
        let mut ret = 0u32;
        // SAFETY: `buf` — записываемый буфер своей длины (выровнен на 8,
        // как `UNICODE_STRING`); ОС пишет в него не больше `info_len` байт
        // и длину — в `ret`. Псевдодескриптор текущего потока закрывать не
        // нужно.
        let status = unsafe {
            NtQueryInformationThread(
                CURRENT_THREAD,
                THREAD_NAME_INFORMATION,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &raw mut ret,
            )
        };
        if status < 0 {
            return 0;
        }
        // `Length u16, MaximumLength u16`, затем `Buffer` по своему
        // выравниванию: смещение 8 (заголовок 16 байт) на 64-битной цели,
        // 4 (8 байт) — на 32-битной. Символы ОС кладёт в этот же буфер
        // (`Buffer` указывает внутрь него — проверяется; иначе имени нет).
        const POINTER: usize = size_of::<usize>();
        let len_bytes = usize::from(buf[0] as u16);
        let start = buf.as_ptr() as usize;
        let buffer = (buf[POINTER / 8] >> ((POINTER % 8) * 8)) as usize;
        let Some(off) = buffer.checked_sub(start) else {
            return 0;
        };
        let total = buf.len() * 8;
        if off < 2 * POINTER || off % 2 != 0 || off.saturating_add(len_bytes) > total {
            return 0;
        }
        let unit = |i: usize| {
            let at = off + 2 * i;
            (buf[at / 8] >> ((at % 8) * 8)) as u16
        };
        let units = (0..len_bytes / 2).map(unit);
        let mut n = 0usize;
        for c in char::decode_utf16(units) {
            let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
            if n + c.len_utf8() > out.len() {
                break;
            }
            n += c.encode_utf8(&mut out[n..]).len();
        }
        n
    }
}

#[cfg(not(windows))]
mod imp {
    /// Имени потока ОС нет (не Windows).
    pub(crate) fn thread_name(_out: &mut [u8]) -> usize {
        0
    }
}

pub(crate) use imp::thread_name;
