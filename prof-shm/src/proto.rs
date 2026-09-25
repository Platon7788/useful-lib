//! Протокол поверх сообщений xshm (SPEC §7.3).
//!
//! Сообщение = заголовок 8 байт + payload:
//!
//! ```text
//! magic u16 LE = 0x5046 ('PF') · ty u8 · flags u8 · seq u32 LE
//! ```
//!
//! `seq` — номер сообщения в подключении (с 0); разрыв виден сразу.
//!
//! Продюсер → вьюер: [`HELLO`] (заголовок потока §3.2), [`DEFS`] (блок
//! системного потока с определениями), [`DATA`] (несколько wire-блоков:
//! `len u32 LE` + байты блока, [`FLAG_BACKLOG`] — история до подключения),
//! [`BACKLOG_END`], [`BYE`]. Вьюер → продюсер: [`CONTROL`] (управление
//! записью, [`Control`]), [`BYE`].
//!
//! Пульса нет: смерть пира xshm замечает сам (удерживаемый handle
//! процесса, 1–4 мс) — никаких периодических сообщений в простое.

use prof_core::{CallsiteState, LocationId};

/// Версия протокола (регистрация в лобби, `ClientRegistration::revision`).
pub const PROTO_REV: u16 = 1;
/// Magic заголовка.
pub const MAGIC: u16 = 0x5046;
/// Размер заголовка.
pub const HEADER: usize = 8;

/// Заголовок потока продюсера (payload — `StreamInfo::encode`).
pub const HELLO: u8 = 1;
/// Определения: один wire-блок системного потока.
pub const DEFS: u8 = 2;
/// Wire-блоки (`len u32 LE` + блок, подряд).
pub const DATA: u8 = 3;
/// История отправлена, дальше — живые данные.
pub const BACKLOG_END: u8 = 4;
/// Штатное отключение.
pub const BYE: u8 = 7;
/// Вьюер → продюсер: управление записью.
pub const CONTROL: u8 = 66;

/// Флаг [`DATA`]: блоки из истории (до подключения).
pub const FLAG_BACKLOG: u8 = 1;

/// Заголовок сообщения.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Тип.
    pub ty: u8,
    /// Флаги.
    pub flags: u8,
    /// Номер сообщения в подключении.
    pub seq: u32,
}

impl Header {
    /// Записать заголовок в начало `out` (очищается).
    pub fn write(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.push(self.ty);
        out.push(self.flags);
        out.extend_from_slice(&self.seq.to_le_bytes());
    }

    /// Разобрать заголовок; `None` — не наше сообщение или обрыв.
    #[must_use]
    pub fn parse(msg: &[u8]) -> Option<(Self, &[u8])> {
        let (h, payload) = msg.split_at_checked(HEADER)?;
        if u16::from_le_bytes([h[0], h[1]]) != MAGIC {
            return None;
        }
        Some((
            Self {
                ty: h[2],
                flags: h[3],
                seq: u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
            },
            payload,
        ))
    }
}

/// Дописать wire-блок в payload [`DATA`].
pub fn push_block(out: &mut Vec<u8>, block: &[u8]) {
    let len = u32::try_from(block.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(block);
}

/// Сколько байт займёт блок в [`DATA`].
#[must_use]
pub const fn framed_len(block: usize) -> usize {
    4 + block
}

/// Блоки payload [`DATA`] (испорченный хвост — конец).
pub fn blocks(mut payload: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (len, rest) = payload.split_at_checked(4)?;
        let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
        let (block, rest) = rest.split_at_checked(len)?;
        payload = rest;
        Some(block)
    })
}

/// Команда вьюера продюсеру.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// Состояние записи колсайта (id — из определений этого продюсера).
    CallsiteState(LocationId, CallsiteState),
    /// Порог фильтра коротких зон, нс (0 — выключить).
    MinZoneNs(u64),
    /// Включить / выключить запись.
    Enabled(bool),
}

impl Control {
    /// Payload [`CONTROL`].
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::CallsiteState(id, state) => {
                out.push(1);
                out.extend_from_slice(&id.raw().to_le_bytes());
                out.extend_from_slice(&state.to_raw().to_le_bytes());
            }
            Self::MinZoneNs(ns) => {
                out.push(2);
                out.extend_from_slice(&ns.to_le_bytes());
            }
            Self::Enabled(on) => {
                out.push(3);
                out.push(u8::from(on));
            }
        }
    }

    /// Разобрать payload [`CONTROL`].
    #[must_use]
    pub fn decode(p: &[u8]) -> Option<Self> {
        let (&kind, rest) = p.split_first()?;
        match kind {
            1 => {
                let id = u32::from_le_bytes(rest.get(0..4)?.try_into().ok()?);
                let st = u16::from_le_bytes(rest.get(4..6)?.try_into().ok()?);
                Some(Self::CallsiteState(
                    LocationId::from_raw(id),
                    CallsiteState::from_raw(st),
                ))
            }
            2 => Some(Self::MinZoneNs(u64::from_le_bytes(
                rest.get(0..8)?.try_into().ok()?,
            ))),
            3 => Some(Self::Enabled(*rest.first()? != 0)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_foreign_messages() {
        let mut m = Vec::new();
        Header {
            ty: DATA,
            flags: FLAG_BACKLOG,
            seq: 0xDEAD_BEEF,
        }
        .write(&mut m);
        m.extend_from_slice(b"xyz");
        let (h, p) = Header::parse(&m).unwrap();
        assert_eq!(
            (h.ty, h.flags, h.seq, p),
            (DATA, FLAG_BACKLOG, 0xDEAD_BEEF, &b"xyz"[..])
        );
        assert!(Header::parse(b"short").is_none());
        assert!(
            Header::parse(b"XX\x03\x00\x00\x00\x00\x00").is_none(),
            "чужой magic"
        );
    }

    #[test]
    fn data_blocks_and_truncated_tail() {
        let mut p = Vec::new();
        push_block(&mut p, b"abc");
        push_block(&mut p, b"");
        push_block(&mut p, b"defgh");
        assert_eq!(p.len(), framed_len(3) + framed_len(0) + framed_len(5));
        let all: Vec<&[u8]> = blocks(&p).collect();
        assert_eq!(all, [&b"abc"[..], b"", b"defgh"]);
        let cut: Vec<&[u8]> = blocks(&p[..p.len() - 2]).collect();
        assert_eq!(cut.len(), 2, "оборванный блок не выдаётся");
    }

    #[test]
    fn control_roundtrip() {
        for c in [
            Control::CallsiteState(LocationId::from_raw(42), CallsiteState::Sampled(10)),
            Control::CallsiteState(LocationId::from_raw(7), CallsiteState::Off),
            Control::MinZoneNs(250),
            Control::Enabled(false),
        ] {
            let mut p = Vec::new();
            c.encode(&mut p);
            assert_eq!(Control::decode(&p), Some(c));
        }
        assert_eq!(Control::decode(&[9]), None);
        assert_eq!(Control::decode(&[1, 0]), None);
    }
}
