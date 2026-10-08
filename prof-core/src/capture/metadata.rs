//! Точный ключ таблицы определений и независимое владение её снимком.
use super::{Capture, Location};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
pub(super) fn new_revision() -> (u64, u64) {
    (NEXT_EPOCH.fetch_add(1, Ordering::Relaxed), 0)
}
/// Снимок только определений: не удерживает зоны, сообщения или память.
/// Следующее изменение таблицы при живом снимке может скопировать все строки.
#[derive(Clone, Debug)]
pub struct LocationSnapshot {
    locations: Arc<Vec<Location>>,
    revision: (u64, u64),
    last_replacement: u64,
}
impl LocationSnapshot {
    /// Определения в исходном порядке id.
    #[must_use]
    pub fn locations(&self) -> &[Location] {
        &self.locations
    }
    /// Ключ содержимого в одной линии истории; изменяемым ветвям нужен отдельный source id.
    #[must_use]
    pub fn revision(&self) -> (u64, u64) {
        self.revision
    }
    /// Старый префикс не изменён; достаточно обработать новые элементы.
    #[must_use]
    pub fn can_extend_from(&self, previous: (u64, u64)) -> bool {
        can_extend(self.revision, self.last_replacement, previous)
    }
}
fn can_extend(current: (u64, u64), replacement: u64, previous: (u64, u64)) -> bool {
    current.0 == previous.0 && previous.1 <= current.1 && previous.1 >= replacement
}
impl Capture {
    /// Точный ключ таблицы; duplicate Def и зонные события его не меняют.
    /// Clone сохраняет ключ; независимым изменяемым ветвям нужен отдельный source id.
    #[must_use]
    pub fn locations_revision(&self) -> (u64, u64) {
        self.locations_revision
    }
    /// Сохранённый префикс неизменен: допустим инкрементальный append UI-кэша.
    #[must_use]
    pub fn can_extend_locations_from(&self, previous: (u64, u64)) -> bool {
        can_extend(
            self.locations_revision,
            self.last_location_replacement,
            previous,
        )
    }
    /// O(1) снимок Arc таблицы без владения прочими данными захвата.
    #[must_use]
    pub fn locations_snapshot(&self) -> LocationSnapshot {
        LocationSnapshot {
            locations: self.locations.clone(),
            revision: self.locations_revision,
            last_replacement: self.last_location_replacement,
        }
    }
    pub(super) fn touch_locations(&mut self, replaced: bool) {
        if let Some(next) = self.locations_revision.1.checked_add(1) {
            self.locations_revision.1 = next;
        } else {
            self.locations_revision = new_revision();
            self.last_location_replacement = 0;
        }
        if replaced {
            self.last_location_replacement = self.locations_revision.1;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocationId, format::BlockWriter};
    fn define(c: &mut Capture, id: u32, name: &'static str) {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.def_callsite(LocationId::from_raw(id), &Location::new(name, "", 0, ""));
        c.ingest_block(&w.finish());
    }
    #[test]
    fn location_revision_tracks_equal_length_replacement_and_append_fast_path() {
        let mut c = Capture::new();
        let initial = c.locations_revision();
        define(&mut c, 3, "third");
        let appended = c.locations_revision();
        assert_ne!(initial, appended);
        assert!(c.can_extend_locations_from(initial));
        let snapshot = c.locations_snapshot();
        define(&mut c, 1, "first");
        let replaced = c.locations_revision();
        assert_ne!(appended, replaced);
        assert_eq!(c.locations().len(), 3);
        assert!(!c.can_extend_locations_from(appended));
        assert_eq!(snapshot.locations()[0].name, "?");
        define(&mut c, 1, "first");
        assert_eq!(c.locations_revision(), replaced);
        define(&mut c, 4, "fourth");
        assert!(c.can_extend_locations_from(replaced));
        let key = c.locations_revision();
        c.clear();
        assert_eq!(key, c.locations_revision());
        assert_eq!(c.locations().len(), 4);
    }
    #[test]
    fn location_revision_ignores_events_and_rejects_foreign_or_future_keys() {
        let mut c = Capture::new();
        define(&mut c, 1, "known");
        let key = c.locations_revision();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.zone_begin(1, LocationId::from_raw(1));
        w.zone_end(2, false);
        c.ingest_block(&w.finish());
        assert_eq!(key, c.locations_revision());
        assert!(!c.can_extend_locations_from((key.0, key.1 + 1)));
        assert!(!c.can_extend_locations_from(Capture::new().locations_revision()));
        assert_eq!(c.clone().locations_revision(), key);
    }
}
