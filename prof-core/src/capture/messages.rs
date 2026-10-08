//! Снимок журнала без владения зонной историей, графиками и событиями памяти.
use super::{Capture, ChunkSlice, FastMap, MessageEvent, chunked::ChunkedVec, lane::TextArena};
use std::sync::Arc;
/// Неизменяемая дорожка только сообщений; индексы и ревизия исходной дорожки сохранены.
#[derive(Clone, Debug)]
pub struct MessageLane {
    thread_id: u32,
    name: Arc<str>,
    revision: (u64, u64),
    identity_epoch: u64,
    base: u64,
    messages: ChunkedVec<MessageEvent>,
    text: TextArena,
}
impl MessageLane {
    /// Id потока.
    #[must_use]
    pub fn thread_id(&self) -> u32 {
        self.thread_id
    }
    /// Имя в момент снимка.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Ключ сообщений в исходной линии истории.
    #[must_use]
    pub fn messages_revision(&self) -> (u64, u64) {
        self.revision
    }
    /// Сообщения в исходном порядке индексов.
    #[must_use]
    pub fn messages(&self) -> ChunkSlice<'_, MessageEvent> {
        self.messages.view()
    }
    /// Точная ссылка на сообщение, сохраняющаяся после удаления старого префикса.
    #[must_use]
    pub fn message_ref(&self, index: usize) -> Option<super::MessageRef> {
        if index >= self.messages.len() {
            return None;
        }
        Some(super::MessageRef {
            thread_id: self.thread_id,
            epoch: self.identity_epoch,
            ordinal: self.base.checked_add(u64::try_from(index).ok()?)?,
        })
    }

    /// Доступность текста без смешения с корректным пустым сообщением.
    #[must_use]
    pub fn message_text_status(&self, m: &MessageEvent) -> crate::format::TextStatus {
        if m.text.is_missing() {
            crate::format::TextStatus::Unavailable
        } else {
            crate::format::TextStatus::Available
        }
    }
    /// Полный текст; недоступность отличают через статус сообщения.
    /// message должна происходить из этой дорожки снимка; offset не междорожечный id.
    #[must_use]
    pub fn message_text(&self, m: &MessageEvent) -> &str {
        self.text.get(m.text).unwrap_or("")
    }
}
/// Независимый COW-снимок журнала. Не удерживает Capture/Lane, зоны или память;
/// старый текст сообщений и его мёртвые страницы живут до освобождения снимка.
#[derive(Clone, Debug)]
pub struct MessageSnapshot {
    generation: u64,
    start_ns: u64,
    lanes: Vec<MessageLane>,
    lane_of: FastMap<u32, usize>,
}
impl MessageSnapshot {
    /// Версия исходного захвата.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Исходное удержанное начало для временных подписей.
    #[must_use]
    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }
    /// Дорожки, включая пустые, в исходном порядке.
    pub fn lanes(&self) -> impl ExactSizeIterator<Item = &MessageLane> {
        self.lanes.iter()
    }
    /// Дорожка по id.
    #[must_use]
    pub fn lane(&self, id: u32) -> Option<&MessageLane> {
        self.lane_of.get(&id).map(|&i| &self.lanes[i])
    }
}
impl Capture {
    /// Сообщение по точной ссылке; вытесненное сообщение возвращает None.
    #[must_use]
    pub fn find_message_ref(
        &self,
        reference: super::MessageRef,
    ) -> Option<(&super::Lane, &MessageEvent)> {
        let lane = self.lane(reference.thread_id)?;
        if lane.message_identity_epoch != reference.epoch {
            return None;
        }
        let index = usize::try_from(reference.ordinal.checked_sub(lane.message_base)?).ok()?;
        Some((lane, lane.messages.get(index)?))
    }

    /// Снимок только журнала; закрытые куски общие, открытые хвосты копируются.
    /// Проверка отмены перед каждой дорожкой и после сборки; не строгий RSS cap.
    #[must_use]
    pub fn message_snapshot_while(
        &self,
        mut current: impl FnMut() -> bool,
    ) -> Option<MessageSnapshot> {
        let mut lanes = Vec::with_capacity(self.lanes.len());
        for lane in self.lanes() {
            if !current() {
                return None;
            }
            lanes.push(MessageLane {
                thread_id: lane.thread_id(),
                name: lane.name.clone(),
                revision: lane.messages_revision(),
                identity_epoch: lane.message_identity_epoch,
                base: lane.message_base,
                messages: lane.messages.clone(),
                text: lane.message_text.clone(),
            });
        }
        if !current() {
            return None;
        }
        Some(MessageSnapshot {
            generation: self.generation,
            start_ns: self.start_ns,
            lane_of: lanes
                .iter()
                .enumerate()
                .map(|(i, l)| (l.thread_id, i))
                .collect(),
            lanes,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LocationId,
        format::{BlockWriter, Level},
    };
    #[test]
    fn message_snapshot_excludes_zone_text_and_survives_source_clear() {
        let mut cap = Capture::new();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.zone_begin(1, LocationId::from_raw(1));
        w.zone_text(&"z".repeat(32_000));
        w.zone_end(2, false);
        w.message(
            3,
            Level::Warn,
            Some(0x123456),
            LocationId::from_raw(2),
            "сообщение🌍",
        );
        cap.ingest_block(&w.finish());
        let snapshot = cap.message_snapshot_while(|| true).unwrap();
        let lane = snapshot.lane(1).unwrap();
        assert_eq!(
            lane.text.len(),
            "сообщение🌍".len(),
            "нет чужого текста зон"
        );
        let old_key = lane.messages_revision();
        let m = *lane.messages().get(0).unwrap();
        cap.clear();
        assert_eq!(lane.message_text(&m), "сообщение🌍");
        assert_eq!(lane.messages_revision(), old_key);
        assert_eq!(m.level, Level::Warn);
        assert_eq!(m.color, Some(0x123456));
    }
    #[test]
    fn message_snapshot_cancel_is_explicit_even_for_empty_capture() {
        assert!(Capture::new().message_snapshot_while(|| false).is_none());
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::{
        LocationId,
        format::{BlockWriter, Level},
    };
    fn capture() -> Capture {
        let mut c = Capture::new();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 7, 0, 0);
        for (i, text) in ["first", "second", "third"].into_iter().enumerate() {
            w.message_stacked(
                5,
                Level::Info,
                Some(i as u32),
                LocationId::NONE,
                text,
                i as u32 + 1,
            );
        }
        c.ingest_block(&w.finish());
        c
    }
    #[test]
    fn same_timestamp_retention_compaction_snapshot_and_clear_are_exact() {
        let mut c = capture();
        let first = c.lane(7).unwrap().message_ref(0).unwrap();
        let second = c.lane(7).unwrap().message_ref(1).unwrap();
        assert_ne!(first, second);
        let snap = c.message_snapshot_while(|| true).unwrap();
        assert_eq!(snap.lane(7).unwrap().message_ref(1), Some(second));
        let (l, m) = c.find_message_ref(second).unwrap();
        assert_eq!(l.message_text(m), "second");
        assert_eq!(m.callstack, crate::CallstackId(2));
        assert_eq!(m.color, Some(1));
        let lane = c.lanes[0].get_mut();
        lane.messages.drain_front(1);
        lane.advance_message_base(1);
        assert!(c.find_message_ref(first).is_none());
        assert_eq!(c.lane(7).unwrap().message_ref(0), Some(second));
        let lane = c.lanes[0].get_mut();
        lane.dead_message_text = 4096;
        lane.maybe_compact_text().unwrap();
        let (l, m) = c.find_message_ref(second).unwrap();
        assert_eq!(l.message_text(m), "second");
        let lane = c.lanes[0].get_mut();
        let count = lane.messages.len();
        lane.messages.drain_front(count);
        lane.advance_message_base(count);
        assert!(c.find_message_ref(second).is_none());
        c.clear();
        assert!(c.find_message_ref(second).is_none());
        let (old, m) = (
            snap.lane(7).unwrap(),
            snap.lane(7).unwrap().messages().get(1).copied().unwrap(),
        );
        assert_eq!(old.message_text(&m), "second");
    }
    #[test]
    fn ordinal_overflow_changes_epoch_and_never_aliases() {
        let mut c = capture();
        let lane = c.lanes[0].get_mut();
        lane.message_base = u64::MAX - 2;
        let old = lane.message_ref(0).unwrap();
        lane.prepare_message_append();
        assert_eq!(lane.message_base, 0);
        assert!(c.find_message_ref(old).is_none());
        assert_ne!(c.lane(7).unwrap().message_ref(0), Some(old));
    }
}
