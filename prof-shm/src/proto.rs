//! Протокол поверх сообщений xshm (SPEC §7.3) — фактический, как его
//! реализуют [`ShmProducer`](crate::ShmProducer) и
//! [`ShmServer`](crate::ShmServer).
//!
//! Сообщение = заголовок 8 байт + payload (всё сообщение ≤
//! [`MAX_MESSAGE_SIZE`] = 65 535 байт):
//!
//! ```text
//! magic u16 LE = 0x5046 ('PF') · ty u8 · flags u8 · seq u32 LE
//! ```
//!
//! `seq` — номер сообщения в подключении, у каждой стороны свой, **первое
//! сообщение — 0**; разрыв (в том числе потеря первого сообщения) виден
//! сразу.
//!
//! Продюсер → вьюер, строго в этом порядке:
//! 1. [`HELLO`] — заголовок потока (`StreamInfo::encode`, §3.2); до него
//!    вьюер ничего не принимает, битый `HELLO` — отказ ([`Bye`] с
//!    [`ByeReason::Protocol`]);
//! 2. [`DEFS`] × N — определения (колсайты, потоки, графики) из таблиц
//!    последнего слива: по одному блоку системного потока на сообщение,
//!    блок ≤ 60 КиБ (сколько угодно колсайтов — сколько угодно сообщений);
//! 3. [`DATA`] с [`FLAG_BACKLOG`] — история до подключения;
//! 4. [`BACKLOG_END`];
//! 5. [`DATA`] — живые блоки; при потере системного блока в очереди
//!    продюсера перед следующими данными снова идут [`DEFS`];
//! 6. [`BYE`] (payload — [`Bye`], причина [`ByeReason::Normal`]) — штатная
//!    остановка приложения.
//!
//! [`DATA`] = несколько wire-блоков подряд: `len u32 LE` + байты блока,
//! сколько влезет в одно сообщение; блоки двух сливов профайлера в одно
//! сообщение не попадают, последнее сообщение слива несёт
//! [`FLAG_FLUSH_END`].
//!
//! Вьюер → продюсер: [`CONTROL`] (управление записью, [`Control`]; id
//! колсайта вне таблицы продюсера отвергается), [`BYE`] с причиной: штатный
//! выход вьюера ([`ByeReason::Normal`]) или отказ — несовместимая ревизия
//! протокола, сессию закрыли во вьюере, ошибка вьюера, нарушение протокола.
//! После отказа продюсер не переподключается к тому же вьюеру: ждёт конца
//! его поколения ([`generation_name`]) или смерти его процесса.
//!
//! Пульса нет: смерть пира xshm замечает сам (удерживаемый handle
//! процесса, 1–4 мс) — никаких периодических сообщений в простое.

use prof_core::{CallsiteStack, CallsiteState, LocationId};

/// Версия протокола (регистрация в лобби, `Registration::revision`).
pub const PROTO_REV: u16 = 2;
/// Magic заголовка.
pub const MAGIC: u16 = 0x5046;
/// Размер заголовка.
pub const HEADER: usize = 8;
/// Наибольший payload одного сообщения.
pub const MAX_PAYLOAD: usize = MAX_MESSAGE_SIZE - HEADER;
/// Верхняя граница сообщения протокола профайлера, включая заголовок.
pub const MAX_MESSAGE_SIZE: usize = 65_535;

/// Заголовок потока продюсера (payload — `StreamInfo::encode`).
pub const HELLO: u8 = 1;
/// Определения: один wire-блок системного потока.
pub const DEFS: u8 = 2;
/// Wire-блоки (`len u32 LE` + блок, подряд).
pub const DATA: u8 = 3;
/// История отправлена, дальше — живые данные.
pub const BACKLOG_END: u8 = 4;
/// Отключение с причиной (payload — [`Bye`]; пустой — `Normal`).
pub const BYE: u8 = 7;
/// Вьюер → продюсер: управление записью.
pub const CONTROL: u8 = 66;

/// Флаг [`DATA`]: блоки из истории (до подключения).
pub const FLAG_BACKLOG: u8 = 1;
/// Флаг [`DATA`]: последнее сообщение слива продюсера — всё принятое до
/// него включительно — целые сливы (граница партии приёма вьюера).
/// Необязательный: продюсер без него (до 26.09.2026) не ставит флаг,
/// вьюер тогда принимает партии как части потока (`whole_flush = false`).
pub const FLAG_FLUSH_END: u8 = 2;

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

/// Проверяемый разбор DATA: целые префиксные блоки сохраняются; битый
/// хвост выдаётся один раз как Err с числом оставшихся байт.
pub fn checked_blocks(mut payload: &[u8]) -> impl Iterator<Item = Result<&[u8], usize>> {
    std::iter::from_fn(move || {
        if payload.is_empty() {
            return None;
        }
        let remaining = payload.len();
        let parsed = payload.split_at_checked(4).and_then(|(head, rest)| {
            let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
            rest.split_at_checked(len)
        });
        match parsed {
            Some((block, rest)) => {
                payload = rest;
                Some(Ok(block))
            }
            None => {
                payload = &[];
                Some(Err(remaining))
            }
        }
    })
}

/// Причина [`BYE`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ByeReason {
    /// Штатно: приложение останавливает продюсер / вьюер закрывается.
    Normal,
    /// Вьюер: несовместимая ревизия протокола продюсера.
    Revision,
    /// Вьюер: сессию закрыли (вкладка приложения закрыта пользователем).
    Closed,
    /// Вьюер: внутренняя ошибка (не создался приём сессии).
    Error,
    /// Нарушение протокола (битый или отсутствующий `HELLO`).
    Protocol,
    /// Код, неизвестный этой версии.
    Other(u8),
}

impl ByeReason {
    /// Код на проводе.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Revision => 1,
            Self::Closed => 2,
            Self::Error => 3,
            Self::Protocol => 4,
            Self::Other(c) => c,
        }
    }

    /// Из кода на проводе.
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Normal,
            1 => Self::Revision,
            2 => Self::Closed,
            3 => Self::Error,
            4 => Self::Protocol,
            c => Self::Other(c),
        }
    }

    /// Отказ: продюсер не переподключается к этому поколению вьюера.
    #[must_use]
    pub const fn is_rejection(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Payload [`BYE`]: `reason u8` · `[generation u64 LE]` (поколение вьюера —
/// только от вьюера).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Bye {
    /// Причина.
    pub reason: ByeReason,
    /// Поколение вьюера (см. [`generation_name`]).
    pub generation: Option<u64>,
}

impl Bye {
    /// Payload.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.reason.code());
        if let Some(g) = self.generation {
            out.extend_from_slice(&g.to_le_bytes());
        }
    }

    /// Разобрать payload (пустой — `Normal` без поколения, как у продюсера
    /// первой версии).
    #[must_use]
    pub fn decode(p: &[u8]) -> Self {
        let reason = p
            .first()
            .map_or(ByeReason::Normal, |&c| ByeReason::from_code(c));
        let generation = p
            .get(1..9)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_le_bytes);
        Self { reason, generation }
    }
}

/// Имя маяка «поколение вьюера закончилось» (`xshm::Beacon`): вьюер
/// создаёт его при старте и взводит при остановке. Продюсер, получивший
/// отказ, ждёт его (и смерть процесса вьюера) — без опроса и без повторных
/// подключений к тому же вьюеру.
#[must_use]
pub fn generation_name(lobby: &str, generation: u64) -> String {
    format!("{lobby}.gen.{generation:016x}")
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
    /// Стек колсайта (`prof_core::set_callsite_stack`): зона пишется со
    /// стеком вызовов этой глубины (id — из определений этого продюсера).
    /// На проводе — байт глубины: 0 — без стека, 1..=62 — кадров (больше
    /// 62 — 62), `0xFF` — глубина профайлера (`CallsiteStack::to_raw`).
    CallsiteStack(LocationId, CallsiteStack),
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
            Self::CallsiteStack(id, stack) => {
                out.push(4);
                out.extend_from_slice(&id.raw().to_le_bytes());
                out.push(stack.to_raw());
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
            4 => {
                let id = u32::from_le_bytes(rest.get(0..4)?.try_into().ok()?);
                let depth = *rest.get(4)?;
                Some(Self::CallsiteStack(
                    LocationId::from_raw(id),
                    CallsiteStack::from_raw(depth),
                ))
            }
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
            Control::CallsiteStack(LocationId::from_raw(9), CallsiteStack::Depth(16)),
            Control::CallsiteStack(LocationId::from_raw(9), CallsiteStack::Default),
            Control::CallsiteStack(LocationId::from_raw(9), CallsiteStack::Off),
        ] {
            let mut p = Vec::new();
            c.encode(&mut p);
            assert_eq!(Control::decode(&p), Some(c));
        }
        assert_eq!(Control::decode(&[9]), None);
        assert_eq!(Control::decode(&[1, 0]), None);
        assert_eq!(Control::decode(&[4, 1, 0, 0, 0]), None, "нет байта глубины");
        // Глубина больше 62 — 62 (как `set_callsite_stack`).
        assert_eq!(
            Control::decode(&[4, 1, 0, 0, 0, 100]).map(|c| {
                let mut p = Vec::new();
                c.encode(&mut p);
                p
            }),
            Some(vec![4, 1, 0, 0, 0, 62])
        );
    }

    #[test]
    fn bye_roundtrip_and_legacy_empty_payload() {
        for bye in [
            Bye {
                reason: ByeReason::Normal,
                generation: None,
            },
            Bye {
                reason: ByeReason::Closed,
                generation: Some(0x0123_4567_89AB_CDEF),
            },
            Bye {
                reason: ByeReason::Other(200),
                generation: Some(1),
            },
        ] {
            let mut p = Vec::new();
            bye.encode(&mut p);
            assert_eq!(Bye::decode(&p), bye);
        }
        assert_eq!(
            Bye::decode(&[]),
            Bye {
                reason: ByeReason::Normal,
                generation: None
            },
            "пустой BYE — штатный"
        );
        assert!(!ByeReason::Normal.is_rejection());
        for r in [
            ByeReason::Revision,
            ByeReason::Closed,
            ByeReason::Error,
            ByeReason::Protocol,
            ByeReason::Other(9),
        ] {
            assert!(r.is_rejection());
            assert_eq!(ByeReason::from_code(r.code()), r);
        }
        assert_eq!(
            generation_name("Global\\prof.lobby", 0xAB),
            "Global\\prof.lobby.gen.00000000000000ab"
        );
    }
}
