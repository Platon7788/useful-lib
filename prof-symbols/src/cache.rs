//! Кэш результатов по адресу с лимитом памяти: шарды по хешу ключа под
//! `RwLock`, вытеснение CLOCK (приближение LRU). Попадание — разделяемый
//! замок шарда и установка бита «использован» (запись только если он
//! сброшен): параллельные читатели одного адреса не толкаются
//! исключительным замком, как у точного LRU с переносом в голову списка.
//! Кэшируются и неудачи («нет символа»): повторный запрос того же адреса
//! не идёт в PDB.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, PoisonError, RwLock};

use crate::error::SymbolError;
use crate::frame::{Frame, InlineFrame};

/// Результат символизации адреса.
pub type Resolution = Result<Arc<Frame>, SymbolError>;

/// Ключ: id модуля в символизаторе и смещение искомого адреса.
pub(crate) type Key = (u32, u64);

const SHARDS: usize = 64;

type Hasher = foldhash::fast::FixedState;

struct Entry {
    key: Key,
    value: Resolution,
    bytes: usize,
    /// Бит CLOCK: читался после последнего прохода стрелки.
    used: AtomicBool,
}

#[derive(Default)]
struct Shard {
    index: HashMap<Key, u32, Hasher>,
    entries: Vec<Entry>,
    hand: usize,
    bytes: usize,
}

/// Шард и его счётчик попаданий (своя строка кэша, без ложного
/// разделения соседних шардов).
#[repr(align(128))]
#[derive(Default)]
struct Slot {
    shard: RwLock<Shard>,
    hits: AtomicU64,
}

pub(crate) struct FrameCache {
    slots: Box<[Slot]>,
    limit_per_shard: usize,
    hasher: Hasher,
}

/// Оценка памяти записи: запись, индекс, кадр, векторы встроенных. Строки
/// интернированы на модуль и здесь не считаются.
fn entry_bytes(r: &Resolution) -> usize {
    const BASE: usize = size_of::<Entry>() + size_of::<Key>() + 2 * size_of::<u64>();
    match r {
        Ok(f) => {
            BASE + size_of::<Frame>()
                + 2 * size_of::<usize>()
                + f.inlined.capacity() * size_of::<InlineFrame>()
        }
        Err(_) => BASE,
    }
}

impl FrameCache {
    pub(crate) fn new(limit_bytes: usize) -> Self {
        Self {
            slots: (0..SHARDS).map(|_| Slot::default()).collect(),
            limit_per_shard: (limit_bytes / SHARDS).max(1),
            hasher: Hasher::default(),
        }
    }

    fn slot(&self, key: &Key) -> &Slot {
        // Старшие биты: младшие у foldhash для соседних смещений похожи.
        let i = (self.hasher.hash_one(key) >> 58) as usize % SHARDS;
        &self.slots[i]
    }

    pub(crate) fn get(&self, key: &Key) -> Option<Resolution> {
        let slot = self.slot(key);
        let s = slot.shard.read().unwrap_or_else(PoisonError::into_inner);
        let e = &s.entries[*s.index.get(key)? as usize];
        if !e.used.load(Relaxed) {
            e.used.store(true, Relaxed);
        }
        slot.hits.fetch_add(1, Relaxed);
        Some(e.value.clone())
    }

    pub(crate) fn insert(&self, key: Key, value: Resolution) {
        let bytes = entry_bytes(&value);
        let slot = self.slot(&key);
        let mut guard = slot.shard.write().unwrap_or_else(PoisonError::into_inner);
        let s = &mut *guard;
        if let Some(&i) = s.index.get(&key) {
            let e = &mut s.entries[i as usize];
            s.bytes = s.bytes - e.bytes + bytes;
            e.value = value;
            e.bytes = bytes;
            e.used.store(true, Relaxed);
        } else {
            let i = u32::try_from(s.entries.len()).unwrap_or(u32::MAX);
            s.index.insert(key, i);
            s.entries.push(Entry {
                key,
                value,
                bytes,
                used: AtomicBool::new(false),
            });
            s.bytes += bytes;
        }
        while s.bytes > self.limit_per_shard && s.entries.len() > 1 {
            s.evict_one(&key);
        }
    }

    /// (записей, байт, попаданий).
    pub(crate) fn usage(&self) -> (usize, usize, u64) {
        self.slots.iter().fold((0, 0, 0), |(n, b, h), slot| {
            let s = slot.shard.read().unwrap_or_else(PoisonError::into_inner);
            (
                n + s.entries.len(),
                b + s.bytes,
                h + slot.hits.load(Relaxed),
            )
        })
    }

    pub(crate) fn clear(&self) {
        for slot in &*self.slots {
            *slot.shard.write().unwrap_or_else(PoisonError::into_inner) = Shard::default();
        }
    }
}

impl Shard {
    /// CLOCK: стрелка сбрасывает биты «использован», первая запись без
    /// бита вытесняется (не больше двух оборотов). Новая запись входит без
    /// бита (однократные адреса уходят первыми), но только что вставленная
    /// (`keep`) не вытесняется своей же вставкой.
    fn evict_one(&mut self, keep: &Key) {
        loop {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            if self.entries[self.hand].key == *keep
                || self.entries[self.hand].used.swap(false, Relaxed)
            {
                self.hand += 1;
                continue;
            }
            let e = self.entries.swap_remove(self.hand);
            self.index.remove(&e.key);
            self.bytes -= e.bytes;
            if let Some(moved) = self.entries.get(self.hand) {
                self.index
                    .insert(moved.key, u32::try_from(self.hand).unwrap_or(u32::MAX));
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_to_the_byte_limit() {
        let one = entry_bytes(&Err(SymbolError::NoSymbol));
        let c = FrameCache::new(one * SHARDS * 4);
        for i in 0..10_000u64 {
            c.insert((1, i), Err(SymbolError::NoSymbol));
        }
        let (n, bytes, _) = c.usage();
        assert!(bytes <= one * SHARDS * 4, "{bytes}");
        assert!((SHARDS..=SHARDS * 4).contains(&n), "{n}");
        // Последнее вставленное — живо.
        assert!(c.get(&(1, 9_999)).is_some());
        assert!(c.get(&(1, 0)).is_none());
        c.clear();
        assert_eq!(c.usage().0, 0);
    }

    #[test]
    fn used_entries_survive_the_clock() {
        let one = entry_bytes(&Err(SymbolError::NoSymbol));
        // Один шард на 4 записи: ключи одного шарда.
        let c = FrameCache::new(one * SHARDS * 4);
        let slot0 = |k: &Key| std::ptr::eq(c.slot(k), c.slot(&(9, 0)));
        let keys: Vec<Key> = (0..100_000u64)
            .map(|i| (9, i))
            .filter(slot0)
            .take(12)
            .collect();
        for &k in &keys[..4] {
            c.insert(k, Err(SymbolError::NoSymbol));
        }
        // Горячий ключ читается между вставками — не вытесняется.
        for &k in &keys[4..] {
            assert!(c.get(&keys[0]).is_some(), "горячий ключ вытеснен");
            c.insert(k, Err(SymbolError::NoSymbol));
        }
        assert!(c.get(&keys[0]).is_some());
        assert!(c.get(&keys[11]).is_some());
        // Индекс согласован с записями после перестановок.
        let s = c.slot(&keys[0]).shard.read().unwrap();
        for (k, &i) in &s.index {
            assert_eq!(s.entries[i as usize].key, *k);
        }
        assert_eq!(s.index.len(), s.entries.len());
    }
}
