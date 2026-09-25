//! Живое множество выделений: слоты в кусочном хранилище (общие со
//! снимками, как всё в [`super::Capture`]) и индекс «адрес → слот» только
//! для приёма.
//!
//! Живых выделений — сотни тысяч и миллионы, событий — миллионы в секунду:
//! приём сопоставляет каждое освобождение с выделением. Персистентная
//! хеш-таблица делала бы это за 4–5 промахов кэша на операцию; здесь —
//! обычная хеш-таблица (один-два промаха) над слотами, а снимку достаётся
//! только хранилище слотов (`O(1)`, [`ChunkedVec`]). Освобождение не
//! сдвигает слоты — ставит отметку «мёртв» (копия части хранилища, только
//! если её держит снимок; свежие выделения — в открытой части, без
//! копий); мёртвых больше живых — хранилище уплотняется за `O(живых)`.
//!
//! Индекс снимку не нужен: клон получает его «устаревшим» (без копии
//! таблицы) и перестраивает, только если сам начнёт принимать события.
//! Поиск по адресу в снимке без индекса — проход по слотам.

use super::FastMap;
use super::chunked::ChunkedVec;
use super::memory::LiveAlloc;

/// Слот хранилища.
#[derive(Copy, Clone, Debug)]
struct Slot {
    a: LiveAlloc,
    alive: bool,
}

/// Ключ: адресное пространство и адрес.
type Key = (u32, u64);

/// Индекс приёма: новейшая версия адреса — в `newest`, более старые (их
/// освобождения ещё не пришли) — в `older`.
#[derive(Debug, Default)]
struct Index {
    newest: FastMap<Key, u32>,
    older: FastMap<Key, Vec<u32>>,
    valid: bool,
}

impl Clone for Index {
    /// Клон — устаревший индекс (перестроится при первом изменении).
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Живое множество (см. модуль).
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveSet {
    slab: ChunkedVec<Slot>,
    alive: usize,
    index: Index,
}

/// Уплотнять не раньше, чем мёртвых слотов столько.
const COMPACT_MIN: usize = 1 << 16;

impl LiveSet {
    /// Живых.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.alive
    }

    /// Пусто.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.alive == 0
    }

    /// Живые выделения (в порядке поступления).
    pub(crate) fn iter(&self) -> impl Iterator<Item = &LiveAlloc> {
        self.slab.view().iter().filter(|s| s.alive).map(|s| &s.a)
    }

    /// Индекс верен (перестроить, если клон).
    fn ensure_index(&mut self) {
        if self.index.valid {
            return;
        }
        let mut index = Index {
            valid: true,
            ..Index::default()
        };
        for (pos, s) in self.slab.view().iter().enumerate() {
            if s.alive {
                Self::index_insert(&mut index, (s.a.space, s.a.ptr), pos as u32);
            }
        }
        self.index = index;
    }

    /// Вставить позицию; вернуть прежнюю новейшую версию адреса.
    fn index_insert(index: &mut Index, key: Key, pos: u32) -> Option<u32> {
        let prev = index.newest.insert(key, pos)?;
        index.older.entry(key).or_default().push(prev);
        Some(prev)
    }

    /// Добавить выделение (версии одного адреса допустимы); `true` — у
    /// адреса уже была живая версия не новее этой (один поиск по индексу
    /// на вставку и проверку).
    pub(crate) fn insert(&mut self, a: LiveAlloc) -> bool {
        self.ensure_index();
        let pos = u32::try_from(self.slab.len()).unwrap_or(u32::MAX);
        self.slab.push(Slot { a, alive: true });
        self.alive += 1;
        let key = (a.space, a.ptr);
        let Some(prev) = Self::index_insert(&mut self.index, key, pos) else {
            return false;
        };
        let not_newer = |p: u32| {
            self.slab
                .get(p as usize)
                .is_some_and(|s| s.a.time_ns <= a.time_ns)
        };
        // Обычно одна прежняя версия; старые — только при потерях.
        not_newer(prev)
            || self
                .index
                .older
                .get(&key)
                .is_some_and(|list| list.iter().any(|&p| p != prev && not_newer(p)))
    }

    /// Позиции версий адреса.
    fn positions(&self, key: Key) -> impl Iterator<Item = u32> + '_ {
        self.index
            .newest
            .get(&key)
            .copied()
            .into_iter()
            .chain(self.index.older.get(&key).into_iter().flatten().copied())
    }

    /// Версия адреса с наибольшим `score` (`None` — не подходит).
    pub(crate) fn find_best(
        &self,
        space: u32,
        ptr: u64,
        score: impl Fn(&LiveAlloc) -> Option<u64>,
    ) -> Option<&LiveAlloc> {
        fn best<'a>(
            score: &impl Fn(&LiveAlloc) -> Option<u64>,
            it: impl Iterator<Item = &'a LiveAlloc>,
        ) -> Option<&'a LiveAlloc> {
            let mut out: Option<(u64, &'a LiveAlloc)> = None;
            for a in it {
                if let Some(s) = score(a)
                    && out.is_none_or(|(b, _)| s > b)
                {
                    out = Some((s, a));
                }
            }
            out.map(|(_, a)| a)
        }
        if self.index.valid {
            best(
                &score,
                self.positions((space, ptr))
                    .filter_map(|p| self.slab.get(p as usize))
                    .map(|s| &s.a),
            )
        } else {
            best(
                &score,
                self.iter().filter(|a| a.space == space && a.ptr == ptr),
            )
        }
    }

    /// Удалить версию адреса с наибольшим `score`; вернуть её.
    pub(crate) fn remove_best(
        &mut self,
        space: u32,
        ptr: u64,
        score: impl Fn(&LiveAlloc) -> Option<u64>,
    ) -> Option<LiveAlloc> {
        self.ensure_index();
        let key = (space, ptr);
        let mut best: Option<(u64, u32)> = None;
        for p in self.positions(key) {
            if let Some(s) = self.slab.get(p as usize)
                && let Some(v) = score(&s.a)
                && best.is_none_or(|(b, _)| v > b)
            {
                best = Some((v, p));
            }
        }
        let (_, pos) = best?;
        let slot = self.slab.get_mut(pos as usize)?;
        slot.alive = false;
        let a = slot.a;
        self.alive -= 1;
        // Индекс: убрать позицию; новейшая ушла — на её место новейшая из
        // старых.
        let idx = &mut self.index;
        if idx.newest.get(&key) == Some(&pos) {
            match idx.older.get_mut(&key) {
                Some(list) => {
                    // Старые — в порядке поступления: новейшая — последняя.
                    let promoted = list.pop();
                    if list.is_empty() {
                        idx.older.remove(&key);
                    }
                    match promoted {
                        Some(p) => {
                            idx.newest.insert(key, p);
                        }
                        None => {
                            idx.newest.remove(&key);
                        }
                    }
                }
                None => {
                    idx.newest.remove(&key);
                }
            }
        } else if let Some(list) = idx.older.get_mut(&key) {
            list.retain(|&p| p != pos);
            if list.is_empty() {
                idx.older.remove(&key);
            }
        }
        self.maybe_compact();
        Some(a)
    }

    /// Мёртвых слотов больше живых (и не меньше `COMPACT_MIN`) —
    /// уплотнить за `O(живых)`: снимки держат прежнее хранилище.
    fn maybe_compact(&mut self) {
        let dead = self.slab.len() - self.alive;
        if dead < COMPACT_MIN || dead <= self.alive {
            return;
        }
        let slab: ChunkedVec<Slot> = self
            .slab
            .view()
            .iter()
            .filter(|s| s.alive)
            .copied()
            .collect();
        self.slab = slab;
        self.index.valid = false;
        self.ensure_index();
    }

    /// Занятая куча, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        let map = std::mem::size_of::<(Key, u32)>() + 8;
        self.slab.heap_bytes()
            + if self.index.valid {
                self.index.newest.capacity() * map
                    + self.index.older.len() * (std::mem::size_of::<(Key, Vec<u32>)>() + 16)
            } else {
                0
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::LocationId;
    use std::collections::HashMap;

    fn alloc(ptr: u64, time_ns: u64) -> LiveAlloc {
        LiveAlloc {
            ptr,
            space: 0,
            time_ns,
            size: 8,
            bytes: 8,
            thread: 1,
            callsite: LocationId::NONE,
            stack: 0,
            pool: 0,
        }
    }

    #[test]
    fn matches_a_model_with_versions_snapshots_and_compaction() {
        let mut set = LiveSet::default();
        let mut model: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut x = 0x1234_5678u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let steps = if cfg!(miri) { 600 } else { 300_000 };
        let mut snaps = Vec::new();
        for step in 0..steps {
            let ptr = next() % 256;
            if next() % 3 == 0 {
                let got = set
                    .remove_best(0, ptr, |a| Some(a.time_ns))
                    .map(|a| a.time_ns);
                let want = model.get_mut(&ptr).and_then(|v| {
                    let i = v.iter().enumerate().max_by_key(|(_, t)| **t)?.0;
                    Some(v.swap_remove(i))
                });
                assert_eq!(got, want, "шаг {step}");
            } else {
                let dup = set.insert(alloc(ptr, step));
                let want = model.get(&ptr).is_some_and(|v| !v.is_empty());
                assert_eq!(dup, want, "шаг {step}: повтор адреса");
                model.entry(ptr).or_default().push(step);
            }
            if step % if cfg!(miri) { 97 } else { 997 } == 0 {
                let n: usize = model.values().map(Vec::len).sum();
                snaps.push((set.clone(), n));
            }
        }
        let n: usize = model.values().map(Vec::len).sum();
        assert_eq!(set.len(), n);
        assert_eq!(set.iter().count(), n);
        for (snap, n) in &snaps {
            assert_eq!(snap.iter().count(), *n, "снимок цел");
        }
        // Клон принимает события: индекс перестраивается.
        let mut c = snaps.last().unwrap().0.clone();
        let before = c.len();
        let any = c.iter().next().copied().unwrap();
        assert!(
            c.find_best(0, any.ptr, |a| Some(a.time_ns)).is_some(),
            "поиск без индекса"
        );
        assert!(c.remove_best(0, any.ptr, |a| Some(a.time_ns)).is_some());
        assert_eq!(c.len(), before - 1);
    }

    #[test]
    fn compaction_keeps_the_live_set() {
        let mut set = LiveSet::default();
        let n = if cfg!(miri) { 200 } else { 200_000u64 };
        for p in 0..n {
            set.insert(alloc(p, p));
        }
        for p in 0..n - 10 {
            assert!(set.remove_best(0, p, |_| Some(0)).is_some());
        }
        assert_eq!(set.len(), 10);
        if !cfg!(miri) {
            assert!(set.slab.len() < n as usize, "уплотнено: {}", set.slab.len());
        }
        let mut left: Vec<u64> = set.iter().map(|a| a.ptr).collect();
        left.sort_unstable();
        assert_eq!(left, (n - 10..n).collect::<Vec<_>>());
    }
}
