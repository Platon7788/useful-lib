//! Сырые записи, которые пишет быстрый путь.
//!
//! Раскладка — та же, что `prof_core::raw` (внутренняя для процесса, не
//! wire-формат): слово 0 = `kind:8 | len:8 | aux:16 | id:32`, слово 1 —
//! тик, дальше payload. Крейт-лист не зависит от prof-core, поэтому
//! константы продублированы; prof-core при фиче `fast` сверяет их на этапе
//! компиляции (`const _: () = assert!(...)`), расхождение не соберётся.

/// Начало зоны: `aux` — глубина, `id` — колсайт.
pub const BEGIN: u8 = 1;
/// Конец зоны: `aux` — глубина, `id` — флаги ([`END_UNTERMINATED`]).
pub const END: u8 = 3;
/// Потеря событий: `aux` — открытых зон, payload — событий, тик первой
/// потери.
pub const GAP: u8 = 8;
/// Флаг `END`: конец синтезирован (внутренний гард забыт).
pub const END_UNTERMINATED: u32 = 1;
/// Слов в записи `GAP` (заголовок, тик, событий, тик первой потери).
pub const GAP_WORDS: usize = 4;

/// Заголовок записи.
#[inline(always)]
#[must_use]
pub const fn header(kind: u8, len: u8, aux: u16, id: u32) -> u64 {
    (kind as u64) | ((len as u64) << 8) | ((aux as u64) << 16) | ((id as u64) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_packs_fields() {
        let h = header(END, 1, 0xBEEF, 0xDEAD_0001);
        assert_eq!(h & 0xFF, u64::from(END));
        assert_eq!((h >> 8) & 0xFF, 1);
        assert_eq!((h >> 16) & 0xFFFF, 0xBEEF);
        assert_eq!(h >> 32, 0xDEAD_0001);
    }
}
