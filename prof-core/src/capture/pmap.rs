//! Персистентная хеш-таблица (HAMT) для живого множества выделений.
//!
//! Живых выделений — миллионы, а история публикуется снимками
//! ([`super::Capture::snapshot`]) за `O(1)`: клон таблицы — ссылка на
//! корень. Изменение после снимка копирует только узлы своего пути
//! (`Arc::make_mut`: ветвь — ≤ 32 указателя, лист — ≤ [`LEAF_CAP`]
//! записей), дальше — на месте, без атомарных операций на каждый шаг.
//!
//! Ключ — 64-битный хеш; равные хеши (одинаковые ключи — несколько
//! версий одного адреса при запоздавших событиях — или редкие коллизии)
//! лежат в одном листе на предельной глубине. Выбор записи из
//! совпадающих — за вызывающим ([`PMap::remove_best`]).

use std::sync::Arc;

/// Записей в листе до разделения (кроме предельной глубины).
const LEAF_CAP: usize = 8;
/// Бит хеша на уровень.
const BITS: u32 = 5;
/// Предельная глубина: 64 бита / 5 → 13 уровней (последний — 4 бита).
const MAX_DEPTH: u32 = 64_u32.div_ceil(BITS);

#[derive(Debug)]
enum Node<E> {
    /// Ветвь: занятые из 32 направлений (биты) и дети по порядку.
    Branch {
        bitmap: u32,
        children: Vec<Arc<Node<E>>>,
    },
    /// Лист: записи `(хеш, значение)`.
    Leaf(Vec<(u64, E)>),
}

impl<E: Clone> Clone for Node<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Branch { bitmap, children } => Self::Branch {
                bitmap: *bitmap,
                children: children.clone(),
            },
            Self::Leaf(v) => Self::Leaf(v.clone()),
        }
    }
}

/// Направление хеша `hash` на глубине `depth`.
#[inline]
fn slot(hash: u64, depth: u32) -> u32 {
    ((hash >> (depth * BITS)) & 31) as u32
}

/// Позиция ребёнка направления `bit` в сжатом списке.
#[inline]
fn pos(bitmap: u32, bit: u32) -> usize {
    (bitmap & ((1u32 << bit) - 1)).count_ones() as usize
}

/// Персистентная таблица записей `E` по 64-битному хешу (см. модуль).
#[derive(Debug)]
pub(crate) struct PMap<E> {
    root: Option<Arc<Node<E>>>,
    len: usize,
}

impl<E> Default for PMap<E> {
    fn default() -> Self {
        Self { root: None, len: 0 }
    }
}

impl<E> Clone for PMap<E> {
    /// `O(1)`: общий корень.
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            len: self.len,
        }
    }
}

impl<E: Clone> PMap<E> {
    /// Записей.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Пусто.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Добавить запись (дубликаты хеша допустимы).
    pub(crate) fn insert(&mut self, hash: u64, value: E) {
        match &mut self.root {
            None => self.root = Some(Arc::new(Node::Leaf(vec![(hash, value)]))),
            Some(root) => insert(Arc::make_mut(root), hash, value, 0),
        }
        self.len += 1;
    }

    /// Удалить из записей с хешем `hash` ту, у которой `score` наибольший
    /// (`None` — не подходит); при равенстве — первую. Возвращает её.
    pub(crate) fn remove_best(
        &mut self,
        hash: u64,
        score: impl Fn(&E) -> Option<u64>,
    ) -> Option<E> {
        // Сначала чтением: нет подходящей — ни одной копии узлов.
        self.find_best(hash, &score)?;
        let root = self.root.as_mut()?;
        let (removed, empty) = remove(Arc::make_mut(root), hash, &score, 0);
        if empty {
            self.root = None;
        }
        if removed.is_some() {
            self.len -= 1;
        }
        removed
    }

    /// Запись с хешем `hash` и наибольшим `score` (без удаления).
    pub(crate) fn find_best(&self, hash: u64, score: impl Fn(&E) -> Option<u64>) -> Option<&E> {
        let mut node = self.root.as_deref()?;
        let mut depth = 0;
        loop {
            match node {
                Node::Branch { bitmap, children } => {
                    let bit = slot(hash, depth);
                    if bitmap & (1 << bit) == 0 {
                        return None;
                    }
                    node = &children[pos(*bitmap, bit)];
                    depth += 1;
                }
                Node::Leaf(v) => {
                    let mut best: Option<(u64, &E)> = None;
                    for (h, e) in v {
                        if *h != hash {
                            continue;
                        }
                        if let Some(s) = score(e)
                            && best.is_none_or(|(b, _)| s > b)
                        {
                            best = Some((s, e));
                        }
                    }
                    return best.map(|(_, e)| e);
                }
            }
        }
    }

    /// Все записи (порядок — по хешу, не по вставке).
    pub(crate) fn iter(&self) -> PMapIter<'_, E> {
        let mut stack = Vec::new();
        if let Some(root) = self.root.as_deref() {
            stack.push(root);
        }
        PMapIter {
            stack,
            leaf: [].iter(),
        }
    }

    /// Оценка занятой кучи, байт (узлы и записи; без учёта разделения со
    /// снимками).
    pub(crate) fn heap_bytes(&self) -> usize {
        let entry = std::mem::size_of::<(u64, E)>();
        // Лист в среднем заполнен наполовину, ветвь на уровень — 32
        // указателя на ~5 записей листьев.
        self.len * (entry * 2 + std::mem::size_of::<usize>())
    }
}

fn insert<E: Clone>(node: &mut Node<E>, hash: u64, value: E, depth: u32) {
    match node {
        Node::Leaf(v) => {
            if v.len() < LEAF_CAP || depth >= MAX_DEPTH {
                v.push((hash, value));
                return;
            }
            // Разделить лист в ветвь этого уровня.
            let old = std::mem::take(v);
            *node = Node::Branch {
                bitmap: 0,
                children: Vec::new(),
            };
            for (h, e) in old {
                insert(node, h, e, depth);
            }
            insert(node, hash, value, depth);
        }
        Node::Branch { bitmap, children } => {
            let bit = slot(hash, depth);
            let at = pos(*bitmap, bit);
            if *bitmap & (1 << bit) == 0 {
                *bitmap |= 1 << bit;
                children.insert(at, Arc::new(Node::Leaf(vec![(hash, value)])));
            } else {
                insert(Arc::make_mut(&mut children[at]), hash, value, depth + 1);
            }
        }
    }
}

/// Удалить лучшую запись; второе — узел опустел (удалить у родителя).
fn remove<E: Clone>(
    node: &mut Node<E>,
    hash: u64,
    score: &impl Fn(&E) -> Option<u64>,
    depth: u32,
) -> (Option<E>, bool) {
    match node {
        Node::Leaf(v) => {
            let mut best: Option<(u64, usize)> = None;
            for (i, (h, e)) in v.iter().enumerate() {
                if *h != hash {
                    continue;
                }
                if let Some(s) = score(e)
                    && best.is_none_or(|(b, _)| s > b)
                {
                    best = Some((s, i));
                }
            }
            let removed = best.map(|(_, i)| v.swap_remove(i).1);
            (removed, v.is_empty())
        }
        Node::Branch { bitmap, children } => {
            let bit = slot(hash, depth);
            if *bitmap & (1 << bit) == 0 {
                return (None, false);
            }
            let at = pos(*bitmap, bit);
            let (removed, empty) = remove(Arc::make_mut(&mut children[at]), hash, score, depth + 1);
            if empty {
                children.remove(at);
                *bitmap &= !(1 << bit);
            }
            // Ветвь с одним листом — сам лист (дерево не держит пустых
            // цепочек после удалений).
            if children.len() == 1 && matches!(*children[0], Node::Leaf(_)) {
                let only = children
                    .pop()
                    .map(|c| Arc::try_unwrap(c).unwrap_or_else(|a| (*a).clone()));
                if let Some(leaf) = only {
                    *node = leaf;
                }
                return (removed, false);
            }
            (removed, children.is_empty())
        }
    }
}

/// Обход записей [`PMap::iter`].
pub(crate) struct PMapIter<'a, E> {
    stack: Vec<&'a Node<E>>,
    leaf: std::slice::Iter<'a, (u64, E)>,
}

impl<'a, E> Iterator for PMapIter<'a, E> {
    type Item = &'a E;

    fn next(&mut self) -> Option<&'a E> {
        loop {
            if let Some((_, e)) = self.leaf.next() {
                return Some(e);
            }
            match self.stack.pop()? {
                Node::Leaf(v) => self.leaf = v.iter(),
                Node::Branch { children, .. } => {
                    self.stack.extend(children.iter().rev().map(|c| &**c));
                }
            }
        }
    }
}

/// Хеш ключа живого выделения: адресное пространство и адрес
/// (финализатор SplitMix64 — младшие биты адреса почти всегда нули
/// выравнивания).
#[inline]
pub(crate) fn key_hash(space: u32, ptr: u64) -> u64 {
    let mut z = ptr ^ u64::from(space).rotate_left(47) ^ 0x9E37_79B9_7F4A_7C15;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn rng(mut s: u64) -> impl FnMut() -> u64 {
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    #[test]
    fn matches_a_hashmap_under_random_operations() {
        let mut next = rng(0x1234_5678);
        let mut map: PMap<(u64, u32)> = PMap::default();
        let mut model: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut snaps = Vec::new();
        for step in 0..if cfg!(miri) { 400 } else { 20_000 } {
            // Узкий набор ключей — много повторов и удалений.
            let key = next() % 512;
            let h = key_hash(0, key);
            if next().is_multiple_of(3) {
                let got = map.remove_best(h, |e| (e.0 == key).then_some(u64::from(e.1)));
                let want = model.get_mut(&key).and_then(|v| {
                    let (i, _) = v
                        .iter()
                        .enumerate()
                        .max_by_key(|(i, x)| (**x, usize::MAX - i))?;
                    Some(v.swap_remove(i))
                });
                assert_eq!(got.map(|e| e.1), want, "шаг {step}");
            } else {
                let v = u32::try_from(step).unwrap();
                map.insert(h, (key, v));
                model.entry(key).or_default().push(v);
            }
            if step % 997 == 0 {
                snaps.push((map.clone(), model.values().map(Vec::len).sum::<usize>()));
            }
        }
        assert_eq!(map.len(), model.values().map(Vec::len).sum::<usize>());
        assert_eq!(map.iter().count(), map.len());
        // Снимки не изменились после продолжения записи.
        for (snap, len) in &snaps {
            assert_eq!(snap.len(), *len);
            assert_eq!(snap.iter().count(), *len);
        }
    }

    #[test]
    fn identical_hashes_live_in_one_leaf_at_max_depth() {
        let mut map: PMap<u32> = PMap::default();
        for i in 0..100 {
            map.insert(42, i);
        }
        assert_eq!(map.len(), 100);
        assert_eq!(map.find_best(42, |e| Some(u64::from(*e))), Some(&99));
        for i in (0..100).rev() {
            assert_eq!(map.remove_best(42, |e| Some(u64::from(*e))), Some(i));
        }
        assert!(map.is_empty());
        assert!(map.root.is_none());
    }
}
