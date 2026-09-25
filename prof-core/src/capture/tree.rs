//! Дерево вызовов: зоны, слитые по стеку колсайтов.
//!
//! Одно дерево обслуживает флейм-граф (сверху вниз), дерево вызовов,
//! обратное дерево (снизу вверх: «кто вызывает горячую функцию») и граф
//! вызовов ([`CallTree::edges`]).

use std::collections::HashMap;

use foldhash::fast::FixedState;

use crate::location::LocationId;

use super::chunked::ChunkedVec;
use super::{Capture, TimeRange, clip};

type FastMap<K, V> = HashMap<K, V, FixedState>;

/// Нет узла.
pub const NO_NODE: u32 = u32::MAX;

/// Узел дерева вызовов.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CallNode {
    /// Колсайт.
    pub location: LocationId,
    /// Родитель, [`NO_NODE`] у корней.
    pub parent: u32,
    /// Глубина (корни — 0).
    pub depth: u16,
    /// Вхождений.
    pub count: u64,
    /// Время внутри окна, с детьми.
    pub total_ns: u64,
    /// Собственное время внутри окна.
    pub self_ns: u64,
    children: (u32, u32),
}

/// Что включать в дерево.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TreeQuery {
    /// Окно.
    pub range: TimeRange,
    /// Только этот поток; `None` — все.
    pub thread: Option<u32>,
    /// Открытые зоны тянутся до `now_ns`.
    pub include_open: bool,
    /// «Сейчас» для открытых зон.
    pub now_ns: u64,
}

impl TreeQuery {
    /// Всё окно, все потоки, открытые зоны до `now_ns`.
    #[must_use]
    pub const fn new(range: TimeRange, now_ns: u64) -> Self {
        Self {
            range,
            thread: None,
            include_open: true,
            now_ns,
        }
    }
}

/// Дерево вызовов.
#[derive(Clone, Debug, Default)]
pub struct CallTree {
    nodes: Vec<CallNode>,
    children: Vec<u32>,
    roots: Vec<u32>,
    lookup: FastMap<(u32, u32), u32>,
    /// Сколько времени покрыто корнями (знаменатель процентов).
    total_ns: u64,
    // Рабочие буферы построения.
    prev: Vec<Slot>,
    cur: Vec<Slot>,
}

#[derive(Copy, Clone, Debug)]
struct Slot {
    node: u32,
    start: u64,
    end: u64,
    clipped: u64,
    child_clip: u64,
}

impl CallTree {
    /// Пустое.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Узлы; индексы стабильны до следующей перестройки.
    #[inline]
    #[must_use]
    pub fn nodes(&self) -> &[CallNode] {
        &self.nodes
    }

    /// Узел.
    #[inline]
    #[must_use]
    pub fn node(&self, index: u32) -> Option<&CallNode> {
        self.nodes.get(index as usize)
    }

    /// Корни по убыванию `total_ns`.
    #[inline]
    #[must_use]
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// Дети узла по убыванию `total_ns`.
    #[must_use]
    pub fn children(&self, index: u32) -> &[u32] {
        self.nodes.get(index as usize).map_or(&[], |n| {
            let (from, len) = n.children;
            &self.children[from as usize..(from + len) as usize]
        })
    }

    /// Сумма `total_ns` корней.
    #[inline]
    #[must_use]
    pub fn total_ns(&self) -> u64 {
        self.total_ns
    }

    /// Путь от корня до узла (колсайты).
    #[must_use]
    pub fn path(&self, mut index: u32) -> Vec<LocationId> {
        let mut out = Vec::new();
        while let Some(node) = self.node(index) {
            out.push(node.location);
            index = node.parent;
        }
        out.reverse();
        out
    }

    /// Рёбра графа вызовов `(вызывающий, вызываемый, total_ns, count)`,
    /// слитые по паре колсайтов.
    #[must_use]
    pub fn edges(&self) -> Vec<(LocationId, LocationId, u64, u64)> {
        let mut map: FastMap<(u32, u32), (u64, u64)> = FastMap::default();
        for node in &self.nodes {
            if let Some(parent) = self.node(node.parent) {
                let e = map
                    .entry((parent.location.raw(), node.location.raw()))
                    .or_default();
                e.0 += node.total_ns;
                e.1 += node.count;
            }
        }
        let mut out: Vec<_> = map
            .into_iter()
            .map(|((a, b), (t, c))| (LocationId::from_raw(a), LocationId::from_raw(b), t, c))
            .collect();
        out.sort_unstable_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        out
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.children.clear();
        self.roots.clear();
        self.lookup.clear();
        self.total_ns = 0;
    }

    fn child(&mut self, parent: u32, location: LocationId, depth: u16) -> u32 {
        let key = (parent, location.raw());
        if let Some(&node) = self.lookup.get(&key) {
            return node;
        }
        let index = u32::try_from(self.nodes.len()).unwrap_or(NO_NODE);
        self.nodes.push(CallNode {
            location,
            parent,
            depth,
            count: 0,
            total_ns: 0,
            self_ns: 0,
            children: (0, 0),
        });
        self.lookup.insert(key, index);
        index
    }

    /// Построить дерево «сверху вниз» по зонам окна.
    pub fn build_top_down(&mut self, capture: &Capture, query: &TreeQuery) {
        self.clear();
        let range = query.range;
        if range.is_empty() {
            self.finish();
            return;
        }
        let mut prev = std::mem::take(&mut self.prev);
        let mut cur = std::mem::take(&mut self.cur);
        for lane in capture.lanes() {
            if query.thread.is_some_and(|t| t != lane.thread_id()) {
                continue;
            }
            prev.clear();
            for depth in 0..lane.depth_count() {
                cur.clear();
                let mut parent = 0usize;
                for zone in lane.zones_in(depth, range) {
                    if zone.is_open() && !query.include_open {
                        continue;
                    }
                    let end = zone.end_or(query.now_ns);
                    let Some(clipped) = clip(zone.start_ns, end, range) else {
                        continue;
                    };
                    // Родитель — зона предыдущей глубины, содержащая начало.
                    while parent < prev.len()
                        && (prev[parent].end < zone.start_ns
                            || (prev[parent].end == zone.start_ns
                                && prev[parent].start < prev[parent].end))
                    {
                        parent += 1;
                    }
                    let parent_node = match prev.get_mut(parent) {
                        Some(p) if p.start <= zone.start_ns => {
                            p.child_clip += clipped;
                            p.node
                        }
                        _ => NO_NODE,
                    };
                    let node = self.child(parent_node, zone.location, depth as u16);
                    let n = &mut self.nodes[node as usize];
                    n.count += 1;
                    n.total_ns += clipped;
                    cur.push(Slot {
                        node,
                        start: zone.start_ns,
                        end,
                        clipped,
                        child_clip: 0,
                    });
                }
                self.settle(&prev);
                std::mem::swap(&mut prev, &mut cur);
                if prev.is_empty() {
                    break;
                }
            }
            self.settle(&prev);
            prev.clear();
        }
        self.prev = prev;
        self.cur = cur;
        self.finish();
    }

    /// Дописать self-время зон уровня, у которых посчитаны дети.
    fn settle(&mut self, level: &[Slot]) {
        for slot in level {
            let n = &mut self.nodes[slot.node as usize];
            n.self_ns += slot.clipped.saturating_sub(slot.child_clip);
        }
    }

    /// Построить обратное дерево («снизу вверх») из дерева `top_down`:
    /// корни — колсайты с собственным временем, дети — их вызывающие.
    pub fn build_bottom_up(&mut self, top_down: &CallTree) {
        self.clear();
        for index in 0..top_down.nodes.len() {
            let leaf = top_down.nodes[index];
            if leaf.self_ns == 0 && leaf.count == 0 {
                continue;
            }
            let mut parent = NO_NODE;
            let mut depth = 0u16;
            let mut at = index as u32;
            while let Some(node) = top_down.node(at) {
                let inv = self.child(parent, node.location, depth);
                let n = &mut self.nodes[inv as usize];
                n.total_ns += leaf.self_ns;
                n.count += leaf.count;
                if parent == NO_NODE {
                    n.self_ns += leaf.self_ns;
                }
                parent = inv;
                depth = depth.saturating_add(1);
                at = node.parent;
            }
        }
        self.finish();
    }

    /// Разложить детей по родителям и отсортировать по `total_ns`.
    fn finish(&mut self) {
        let n = self.nodes.len();
        let mut counts = vec![0u32; n + 1];
        for node in &self.nodes {
            if node.parent != NO_NODE {
                counts[node.parent as usize] += 1;
            }
        }
        let mut offset = 0u32;
        for (i, c) in counts.iter().take(n).enumerate() {
            self.nodes[i].children = (offset, 0);
            offset += c;
        }
        self.children.clear();
        self.children.resize(offset as usize, NO_NODE);
        self.roots.clear();
        for i in 0..n {
            let parent = self.nodes[i].parent;
            if parent == NO_NODE {
                self.roots.push(i as u32);
                continue;
            }
            let p = &mut self.nodes[parent as usize];
            let slot = p.children.0 + p.children.1;
            p.children.1 += 1;
            self.children[slot as usize] = i as u32;
        }
        let nodes = &self.nodes;
        let by_total = |a: &u32, b: &u32| {
            let (x, y) = (&nodes[*a as usize], &nodes[*b as usize]);
            y.total_ns
                .cmp(&x.total_ns)
                .then(x.location.cmp(&y.location))
        };
        for node in nodes {
            let (from, len) = node.children;
            self.children[from as usize..(from + len) as usize].sort_unstable_by(by_total);
        }
        self.roots.sort_unstable_by(by_total);
        self.total_ns = self.roots.iter().map(|&r| nodes[r as usize].total_ns).sum();
    }
}

/// Дерево вызовов всей истории, которое [`Capture`] ведёт при приёме:
/// закрытие зоны добавляет её в узел её стека, удаление старой истории —
/// вычитает. Материализация в [`CallTree`] — `O(узлов)`, без прохода по
/// зонам ([`Capture::history_tree_into`]).
///
/// Клон (снимок истории) — `O(1)`: узлы — в кусочном хранилище с общими
/// кусками (изменение счётчиков после снимка копирует только кусок
/// затронутых узлов), а поисковую таблицу `(родитель, колсайт) → узел`
/// клон не получает вовсе — снимки её не читают. Если в клон всё же
/// принимают данные, таблица один раз пересобирается по узлам.
#[derive(Debug, Default)]
pub(crate) struct HistoryTree {
    nodes: ChunkedVec<CallNode>,
    lookup: FastMap<(u32, u32), u32>,
    /// `lookup` не собран (клон): собрать при первом новом узле.
    lookup_stale: bool,
}

impl Clone for HistoryTree {
    fn clone(&self) -> Self {
        Self {
            nodes: self.nodes.clone(),
            lookup: FastMap::default(),
            lookup_stale: !self.nodes.is_empty(),
        }
    }
}

impl HistoryTree {
    /// Оценка занятой кучи, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.nodes.heap_bytes()
            + self.lookup.capacity() * (std::mem::size_of::<((u32, u32), u32)>() + 1)
    }

    /// Пересобрать поисковую таблицу по узлам (клон, в который принимают).
    #[cold]
    #[inline(never)]
    fn rebuild_lookup(&mut self) {
        self.lookup.clear();
        for (i, n) in self.nodes.view().iter().enumerate() {
            if let Ok(i) = u32::try_from(i) {
                self.lookup.insert((n.parent, n.location.raw()), i);
            }
        }
        self.lookup_stale = false;
    }

    /// Узел колсайта `location` под `parent` (создаётся по требованию).
    pub(crate) fn child(&mut self, parent: u32, location: LocationId, depth: usize) -> u32 {
        if self.lookup_stale {
            self.rebuild_lookup();
        }
        let key = (parent, location.raw());
        if let Some(&node) = self.lookup.get(&key) {
            return node;
        }
        let Ok(index) = u32::try_from(self.nodes.len()) else {
            return NO_NODE;
        };
        if index == NO_NODE {
            return NO_NODE;
        }
        self.nodes.push(CallNode {
            location,
            parent,
            depth: u16::try_from(depth).unwrap_or(u16::MAX),
            count: 0,
            total_ns: 0,
            self_ns: 0,
            children: (0, 0),
        });
        self.lookup.insert(key, index);
        index
    }

    /// Зона узла закрылась.
    pub(crate) fn add(&mut self, node: u32, duration: u64, self_ns: u64) {
        if let Some(n) = self.nodes.get_mut(node as usize) {
            n.count += 1;
            n.total_ns = n.total_ns.saturating_add(duration);
            n.self_ns = n.self_ns.saturating_add(self_ns);
        }
    }

    /// Закрытая зона узла удалена из истории.
    pub(crate) fn remove(&mut self, node: u32, duration: u64, self_ns: u64) {
        if let Some(n) = self.nodes.get_mut(node as usize) {
            n.count = n.count.saturating_sub(1);
            n.total_ns = n.total_ns.saturating_sub(duration);
            n.self_ns = n.self_ns.saturating_sub(self_ns);
        }
    }

    /// Материализовать в `tree`: узлы с вхождениями и их предки.
    pub(crate) fn export(&self, tree: &mut CallTree) {
        tree.clear();
        let n = self.nodes.len();
        // Дети создаются после родителей: обратный проход поднимает
        // «живость» к корням.
        let nodes = self.nodes.view();
        let mut keep = vec![false; n];
        for (i, node) in nodes.iter().enumerate().rev() {
            if node.count > 0 {
                keep[i] = true;
            }
            if keep[i]
                && let Some(p) = keep.get_mut(node.parent as usize)
            {
                *p = true;
            }
        }
        let mut remap = vec![NO_NODE; n];
        for (i, &node) in nodes.iter().enumerate() {
            if !keep[i] {
                continue;
            }
            let mut node = node;
            node.parent = remap.get(node.parent as usize).copied().unwrap_or(NO_NODE);
            node.children = (0, 0);
            remap[i] = u32::try_from(tree.nodes.len()).unwrap_or(NO_NODE);
            tree.nodes.push(node);
        }
        tree.finish();
    }
}
