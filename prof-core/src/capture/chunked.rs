//! Кусочный вектор для истории: куски фиксированной ёмкости в очереди.
//!
//! Зачем не `Vec`: история в сотни мегабайт растёт и срезается с начала
//! каждый кадр. У `Vec` рост — перенос всего массива (фриз на время копии
//! сотен мегабайт) и до 2× запаса ёмкости, а `drain(..k)` сдвигает всё
//! оставшееся. Здесь рост — новый кусок, срез начала — сдвиг головы и
//! выброс целых кусков (`O(k / CHUNK)`), запас — не больше подкуска.
//! Цена — индекс через деление на степень двойки и вид [`ChunkSlice`]
//! вместо `&[T]`.
//!
//! # Снимки без копий
//!
//! Хранилище трёхъярусное, и всё, кроме последних < 64 элементов,
//! разделяется снимками ([`super::Capture::snapshot`], `clone`):
//!
//! * полные куски (по 1024) — `Arc<[T]>` в персистентной очереди
//!   ([`Spine`]: дерево с ветвлением 128 по номеру куска). Клон — одна
//!   ссылка на корень, `O(1)` при любой длине истории. Изменения очереди
//!   после снимка (новый кусок, срез начала удержанием, изменение давнего
//!   куска) копируют только узлы своего пути — `O(log₁₂₈ n)` узлов по
//!   128 указателей (до 16 тысяч кусков — два узла), — а не всю очередь;
//! * закрытые подкуски (по 64, меньше 16) заполняемого куска —
//!   `Arc<Vec<T>>` в списке под `Arc` (копия списка — не больше 15
//!   указателей): буфер открытой части уходит в подкусок целиком, без
//!   копии элементов; 16 подкусков сливаются в полный кусок (одна копия
//!   на элемент, как у прежнего заполняемого `Vec`), а их буферы, если
//!   снимок их не держит, служат следующим — без выделений;
//! * открытая часть (≤ 64) — обычный `Vec`: `push` и `last_mut` на
//!   горячем пути приёма стоят как у `Vec`, а клон копирует только её.
//!
//! Итого клон — `O(1)`: две ссылки и ≤ 64 элементов, независимо от длины.
//!
//! Изменения закрытых частей (закрытие давней зоны, уплотнение текста,
//! вставка в середину) — через `Arc::make_mut`: копия подкуска или куска
//! (и узлов пути очереди), только если его держит снимок. Вставка в
//! середину сдвигает хвост по частям (`memmove`, как `Vec::insert`).
//!
//! Последний элемент всегда в открытой части (подкусок закрывается перед
//! следующим `push`, а не сразу): изменение последнего — закрытие зоны,
//! `child_ns` родителя — никогда не трогает разделяемую память.

use std::ops::{Index, Range};
use std::sync::Arc;

/// Элементов в полном куске (степень двойки).
const CHUNK_BITS: u32 = 10;
const CHUNK: usize = 1 << CHUNK_BITS;
const MASK: usize = CHUNK - 1;
/// Элементов в подкуске заполняемого куска (степень двойки).
const SUB_BITS: u32 = 6;
const SUB: usize = 1 << SUB_BITS;
const SUB_MASK: usize = SUB - 1;
/// Подкусков в полном куске.
const SUBS: usize = CHUNK / SUB;

/// Ветвление дерева очереди кусков (степень двойки). 128: до 128 кусков
/// (131 тысяча элементов) — один уровень, до 16 тысяч кусков (16 млн) —
/// два; чтение по индексу — те же одна-две загрузки, что у плоской
/// очереди, а копия пути после снимка — 2 КиБ на уровень.
const FAN_BITS: u32 = 7;
const FAN: usize = 1 << FAN_BITS;
const FAN_MASK: usize = FAN - 1;

/// Лист дерева очереди: `FAN` слотов элементов (`None` — ещё не записан
/// или срезан с начала/конца).
#[derive(Debug)]
struct Leaf<E>([Option<E>; FAN]);

/// Внутренний узел: `FAN` детей.
#[derive(Debug)]
struct Inner<E>([Option<Child<E>>; FAN]);

/// Ссылка на узел вместе с его видом: вид лежит в слоте родителя рядом с
/// указателем, и спуск по дереву не читает отдельную строку кэша узла ради
/// тега — одна загрузка на уровень, как у плоской очереди.
#[derive(Debug)]
enum Child<E> {
    Inner(Arc<Inner<E>>),
    Leaf(Arc<Leaf<E>>),
}

impl<E: Clone> Clone for Leaf<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> Clone for Inner<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> Clone for Child<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Inner(n) => Self::Inner(Arc::clone(n)),
            Self::Leaf(l) => Self::Leaf(Arc::clone(l)),
        }
    }
}

impl<E> Child<E> {
    /// Пустой узел уровня `level` (лист — 1).
    fn empty(level: u32) -> Self {
        if level <= 1 {
            Self::Leaf(Arc::new(Leaf(std::array::from_fn(|_| None))))
        } else {
            Self::Inner(Arc::new(Inner(std::array::from_fn(|_| None))))
        }
    }

    /// Тот же узел (`Arc::ptr_eq`) — для тестов.
    #[cfg(test)]
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Inner(a), Self::Inner(b)) => Arc::ptr_eq(a, b),
            (Self::Leaf(a), Self::Leaf(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Персистентная очередь (дерево с ветвлением 128 по абсолютному номеру
/// элемента): клон — одна ссылка на корень (`O(1)`); `push_back`,
/// срез начала и конца, изменение элемента — копия только узлов пути
/// (`O(log₁₂₈ n)` узлов по 128 указателей), и только если их держит клон.
/// Номера растут с начала записи; срезанное начало освобождается (слоты
/// пути обнуляются), а когда все живые элементы оказываются под одним
/// ребёнком корня, он сам становится корнем: высота — `log₁₂₈` живого
/// отрезка, а не всех когда-либо добавленных (до 128 живых кусков — один
/// уровень, чтение как у плоской очереди).
#[derive(Debug)]
pub(crate) struct Spine<E> {
    root: Option<Child<E>>,
    /// Уровней (лист — 1): дерево вмещает номера `base..base + FAN^levels`.
    levels: u32,
    /// Абсолютный номер нулевого слота корня.
    base: usize,
    /// Абсолютный номер первого элемента.
    first: usize,
    /// Абсолютный номер за последним.
    end: usize,
}

impl<E> Default for Spine<E> {
    fn default() -> Self {
        Self {
            root: None,
            levels: 0,
            base: 0,
            first: 0,
            end: 0,
        }
    }
}

impl<E> Clone for Spine<E> {
    /// Одна ссылка на корень.
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            levels: self.levels,
            base: self.base,
            first: self.first,
            end: self.end,
        }
    }
}

/// Вмещает ли дерево из `levels` уровней номер `abs`.
fn fits(abs: usize, levels: u32) -> bool {
    let bits = FAN_BITS * levels;
    bits >= usize::BITS || abs >> bits == 0
}

/// Номер слота узла уровня `level` (лист — 1) для номера `abs`.
///
/// Высота дерева не больше `ceil(usize::BITS / FAN_BITS)` (рост
/// останавливается, когда `fits` верно для любого номера), поэтому сдвиг
/// всегда меньше разрядности.
#[inline(always)]
fn slot(abs: usize, level: u32) -> usize {
    let shift = FAN_BITS * (level - 1);
    debug_assert!(shift < usize::BITS);
    (abs >> shift) & FAN_MASK
}

/// Номеров под одним ребёнком узла уровня `level` (`None` — больше `usize`).
fn child_span(level: u32) -> Option<usize> {
    1usize.checked_shl(FAN_BITS * (level - 1))
}

impl<E: Clone> Spine<E> {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.end - self.first
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.first == self.end
    }

    /// Элемент `index` (от первого).
    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<&E> {
        if index >= self.len() {
            return None;
        }
        let abs = self.first + index - self.base;
        let mut child = self.root.as_ref()?;
        // Частые высоты — без цикла.
        match child {
            Child::Leaf(leaf) => return leaf.0[abs & FAN_MASK].as_ref(),
            Child::Inner(node) if self.levels == 2 => {
                return match node.0[(abs >> FAN_BITS) & FAN_MASK].as_ref()? {
                    Child::Leaf(leaf) => leaf.0[abs & FAN_MASK].as_ref(),
                    Child::Inner(_) => None,
                };
            }
            Child::Inner(_) => {}
        }
        let mut level = self.levels;
        loop {
            match child {
                Child::Inner(node) => {
                    child = node.0[slot(abs, level)].as_ref()?;
                    level -= 1;
                }
                Child::Leaf(leaf) => return leaf.0[abs & FAN_MASK].as_ref(),
            }
        }
    }

    /// Слоты листа с элементом `index` — только живые (все `Some`), — и
    /// индекс (от первого) элемента в первом из них. Для чтения подряд
    /// ([`ChunkCursor`]): соседние элементы того же листа (до 128) берутся
    /// из среза слотов без спуска от корня.
    pub(crate) fn leaf_at(&self, index: usize) -> Option<(&[Option<E>], usize)> {
        if index >= self.len() {
            return None;
        }
        let abs = self.first + index - self.base;
        let mut child = self.root.as_ref()?;
        // Частые высоты — без цикла (как в `get`).
        let leaf = match child {
            Child::Leaf(leaf) => leaf,
            Child::Inner(node) if self.levels == 2 => {
                match node.0[(abs >> FAN_BITS) & FAN_MASK].as_ref()? {
                    Child::Leaf(leaf) => leaf,
                    Child::Inner(_) => return None,
                }
            }
            Child::Inner(_) => {
                let mut level = self.levels;
                loop {
                    match child {
                        Child::Inner(node) => {
                            child = node.0[slot(abs, level)].as_ref()?;
                            level -= 1;
                        }
                        Child::Leaf(leaf) => break leaf,
                    }
                }
            }
        };
        // Номер (от `base`) нулевого слота листа и живой отрезок в нём.
        let zero = abs & !FAN_MASK;
        let lo = (self.first - self.base).max(zero) - zero;
        let hi = (self.end - self.base).min(zero.saturating_add(FAN)) - zero;
        let slots = leaf.0.get(lo..hi)?;
        Some((slots, zero + lo + self.base - self.first))
    }

    #[cfg(test)]
    pub(crate) fn back(&self) -> Option<&E> {
        self.len().checked_sub(1).and_then(|i| self.get(i))
    }

    /// Элемент `index` на запись (копия узлов пути, если их держит клон).
    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut E> {
        if index >= self.len() {
            return None;
        }
        let abs = self.first + index - self.base;
        let mut child = self.root.as_mut()?;
        let mut level = self.levels;
        loop {
            match child {
                Child::Inner(node) => {
                    child = Arc::make_mut(node).0[slot(abs, level)].as_mut()?;
                    level -= 1;
                }
                Child::Leaf(leaf) => return Arc::make_mut(leaf).0[abs & FAN_MASK].as_mut(),
            }
        }
    }

    pub(crate) fn push_back(&mut self, value: E) {
        if self.root.is_none() {
            // Пустая очередь: номера — с конца прежних.
            self.base = self.end;
            self.first = self.end;
        }
        let abs = self.end - self.base;
        if self.root.is_none() {
            self.levels = 1;
            while !fits(abs, self.levels) {
                self.levels += 1;
            }
            self.root = Some(Child::empty(self.levels));
        }
        while !fits(abs, self.levels) {
            // Рост вверх: прежний корень — первый ребёнок нового.
            let mut top = Inner(std::array::from_fn(|_| None));
            top.0[0] = self.root.take();
            self.root = Some(Child::Inner(Arc::new(top)));
            self.levels += 1;
        }
        let Some(mut child) = self.root.as_mut() else {
            return;
        };
        let mut level = self.levels;
        loop {
            match child {
                Child::Inner(node) => {
                    child = Arc::make_mut(node).0[slot(abs, level)]
                        .get_or_insert_with(|| Child::empty(level - 1));
                    level -= 1;
                }
                Child::Leaf(leaf) => {
                    Arc::make_mut(leaf).0[abs & FAN_MASK] = Some(value);
                    break;
                }
            }
        }
        self.end += 1;
    }

    /// Удалить первые `k` (`k > len` — все).
    pub(crate) fn drain_front(&mut self, k: usize) {
        let k = k.min(self.len());
        if k == 0 {
            return;
        }
        if k == self.len() {
            self.clear();
            return;
        }
        let cut = self.first + k;
        if let Some(root) = self.root.as_mut() {
            prune_front(root, self.levels, 0, cut - self.base);
        }
        self.first = cut;
        self.shrink();
    }

    /// Все живые элементы — под одним ребёнком корня: он становится
    /// корнем (высота следует за длиной живого отрезка).
    fn shrink(&mut self) {
        while self.levels > 1 && !self.is_empty() {
            let (lo, hi) = (self.first - self.base, self.end - 1 - self.base);
            let at = slot(lo, self.levels);
            if at != slot(hi, self.levels) {
                return;
            }
            // Ссылка на ребёнка (узел корня, общий со снимком, не
            // копируется).
            let Some(Child::Inner(node)) = self.root.as_ref() else {
                return;
            };
            let Some(kid) = node.0[at].clone() else {
                return;
            };
            let span = child_span(self.levels).unwrap_or(0);
            self.root = Some(kid);
            self.base += at * span;
            self.levels -= 1;
        }
    }

    /// Оставить первые `n`.
    pub(crate) fn truncate(&mut self, n: usize) {
        if n >= self.len() {
            return;
        }
        if n == 0 {
            self.clear();
            return;
        }
        let cut = self.first + n;
        if let Some(root) = self.root.as_mut() {
            prune_back(root, self.levels, 0, cut - self.base);
        }
        self.end = cut;
        self.shrink();
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Оценка кучи: указатели в узлах (по числу элементов, с округлением
    /// до листа, и путь до корня).
    pub(crate) fn heap_bytes(&self) -> usize {
        let slots = self.len().div_ceil(FAN) * FAN + self.levels as usize * FAN;
        slots * std::mem::size_of::<Option<E>>()
    }

    /// Узлов дерева `(всего, общих с other на той же позиции)` — для
    /// тестов копирования пути.
    #[cfg(test)]
    pub(crate) fn node_sharing(&self, other: &Self) -> (usize, usize) {
        fn walk<E>(a: &Child<E>, b: Option<&Child<E>>, acc: &mut (usize, usize)) {
            acc.0 += 1;
            if b.is_some_and(|b| a.same(b)) {
                acc.1 += 1;
            }
            if let Child::Inner(node) = a {
                let theirs = match b {
                    Some(Child::Inner(k)) => Some(k),
                    _ => None,
                };
                for (i, kid) in node.0.iter().enumerate() {
                    if let Some(kid) = kid {
                        let other = theirs.and_then(|t| t.0[i].as_ref());
                        walk(kid, other, acc);
                    }
                }
            }
        }
        let mut acc = (0, 0);
        if let Some(root) = &self.root {
            // Разная высота — сравниваем с поддеревом той же высоты и
            // того же начала.
            let mut theirs = other.root.as_ref();
            let (mut lv, mut base) = (other.levels, other.base);
            while lv > self.levels {
                let span = child_span(lv).unwrap_or(0);
                let at = (self.base - base) / span.max(1);
                theirs = match theirs {
                    Some(Child::Inner(k)) => k.0.get(at).and_then(Option::as_ref),
                    _ => None,
                };
                base += at * span;
                lv -= 1;
            }
            let aligned = lv == self.levels && base == self.base;
            walk(root, theirs.filter(|_| aligned), &mut acc);
        }
        acc
    }

    /// Тот же корень, что у `other` (клон ничего не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_root(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        }
    }
}

/// Обнулить слоты с номерами `< cut` в узле уровня `level` с первым
/// номером `base` (копия узлов пути, если их держит клон).
fn prune_front<E: Clone>(child: &mut Child<E>, level: u32, base: usize, cut: usize) {
    match child {
        Child::Leaf(leaf) => {
            for (i, item) in Arc::make_mut(leaf).0.iter_mut().enumerate() {
                if base + i >= cut {
                    break;
                }
                *item = None;
            }
        }
        Child::Inner(node) => {
            let kids = &mut Arc::make_mut(node).0;
            let Some(span) = child_span(level) else {
                // Ребёнок больше `usize`: срез внутри первого.
                if let Some(kid) = kids[0].as_mut() {
                    prune_front(kid, level - 1, base, cut);
                }
                return;
            };
            for (i, kid) in kids.iter_mut().enumerate() {
                let from = base.saturating_add(i.saturating_mul(span));
                if from >= cut {
                    break;
                }
                if from.saturating_add(span) <= cut {
                    *kid = None;
                } else if let Some(k) = kid.as_mut() {
                    prune_front(k, level - 1, from, cut);
                }
            }
        }
    }
}

/// Обнулить слоты с номерами `>= cut`.
fn prune_back<E: Clone>(child: &mut Child<E>, level: u32, base: usize, cut: usize) {
    match child {
        Child::Leaf(leaf) => {
            for (i, item) in Arc::make_mut(leaf).0.iter_mut().enumerate() {
                if base + i >= cut {
                    *item = None;
                }
            }
        }
        Child::Inner(node) => {
            let kids = &mut Arc::make_mut(node).0;
            let Some(span) = child_span(level) else {
                if let Some(kid) = kids[0].as_mut() {
                    prune_back(kid, level - 1, base, cut);
                }
                return;
            };
            for (i, kid) in kids.iter_mut().enumerate() {
                let from = base.saturating_add(i.saturating_mul(span));
                if from >= cut {
                    *kid = None;
                } else if from.saturating_add(span) > cut
                    && let Some(k) = kid.as_mut()
                {
                    prune_back(k, level - 1, from, cut);
                }
            }
        }
    }
}

/// Кусочный вектор: `push`, изменение последнего, срез начала; редкие
/// вставка и изменение в середине — копированием только затронутого
/// куска.
///
/// Логическая раскладка: позиция `p = head + index`; куски покрывают
/// `[0, 1024·C)`, подкуски — следующие `64·S`, открытая часть — остаток.
#[derive(Debug)]
pub(crate) struct ChunkedVec<T> {
    /// Полные куски (по `CHUNK`) в персистентной очереди: клон — одна
    /// ссылка на её корень.
    chunks: Spine<Arc<[T]>>,
    /// Закрытые подкуски заполняемого куска (по `SUB`, меньше `SUBS`).
    subs: Arc<Vec<Arc<Vec<T>>>>,
    /// Открытая часть (`1..=SUB` элементов, если хранилище не пусто).
    open: Vec<T>,
    /// Подкуски, слитые в полный кусок и никем не разделённые, — память
    /// под следующие (без выделения на каждые 64 элемента; вместе с
    /// подкусками — не больше куска, как прежний заполняемый `Vec`).
    spare: Vec<Arc<Vec<T>>>,
    /// Смещение первого элемента от начала первого куска.
    head: usize,
    len: usize,
}

impl<T> Default for ChunkedVec<T> {
    fn default() -> Self {
        Self {
            chunks: Spine::default(),
            subs: Arc::new(Vec::new()),
            open: Vec::new(),
            spare: Vec::new(),
            head: 0,
            len: 0,
        }
    }
}

impl<T: Clone> Clone for ChunkedVec<T> {
    /// Ссылки на очередь кусков и список подкусков (`O(1)`), копия
    /// открытой части (≤ 64 элементов) с той же ёмкостью — клон, в который
    /// дальше пишут (дорожка, ставшая своей после снимка), не
    /// перевыделяет её по дороге к подкуску; запасные подкуски не
    /// копируются (они — память оригинала).
    fn clone(&self) -> Self {
        let mut open = Vec::with_capacity(self.open.capacity());
        open.extend_from_slice(&self.open);
        Self {
            chunks: self.chunks.clone(),
            subs: Arc::clone(&self.subs),
            open,
            spare: Vec::new(),
            head: self.head,
            len: self.len,
        }
    }
}

impl<T> ChunkedVec<T> {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub(crate) fn push(&mut self, value: T)
    where
        T: Clone,
    {
        if self.open.len() == SUB {
            self.seal();
        }
        if self.open.len() == self.open.capacity() {
            // Сразу до полного подкуска (без удвоений `Vec`).
            self.open.reserve_exact(SUB - self.open.len());
        }
        self.open.push(value);
        self.len += 1;
    }

    /// Закрыть полную открытую часть в подкусок; 16 подкусков — в кусок.
    #[cold]
    #[inline(never)]
    fn seal(&mut self)
    where
        T: Clone,
    {
        // Буфер открытой части уходит в подкусок целиком (без копии
        // элементов); открытой частью становится пустой буфер запасного
        // подкуска (без выделения) или новый.
        let sub = match self.spare.pop() {
            Some(mut s) => match Arc::get_mut(&mut s) {
                Some(buf) => {
                    buf.clear();
                    std::mem::swap(buf, &mut self.open);
                    s
                }
                None => Arc::new(std::mem::replace(&mut self.open, Vec::with_capacity(SUB))),
            },
            None => Arc::new(std::mem::replace(&mut self.open, Vec::with_capacity(SUB))),
        };
        let subs = Arc::make_mut(&mut self.subs);
        subs.push(sub);
        if subs.len() == SUBS {
            // Полный кусок — одно выделение по итератору точной длины;
            // элементы копируются раз на 1024.
            let full: Arc<[T]> = (0..CHUNK)
                .map(|i| subs[i >> SUB_BITS][i & SUB_MASK].clone())
                .collect();
            // Неразделённые подкуски — буферы под следующие (разделённые
            // держит снимок, их не трогаем).
            for mut sub in subs.drain(..) {
                if Arc::get_mut(&mut sub).is_some() {
                    self.spare.push(sub);
                }
            }
            self.chunks.push_back(full);
        }
    }

    /// Отрезок хранилища от позиции `p` до конца её куска, подкуска или
    /// открытой части.
    #[inline]
    fn piece_at(&self, p: usize) -> &[T] {
        let chunks = &self.chunks;
        let c = p >> CHUNK_BITS;
        if let Some(chunk) = chunks.get(c) {
            return chunk.get(p & MASK..).unwrap_or(&[]);
        }
        let q = p - (chunks.len() << CHUNK_BITS);
        if let Some(sub) = self.subs.get(q >> SUB_BITS) {
            return sub.get(q & SUB_MASK..).unwrap_or(&[]);
        }
        let o = q - (self.subs.len() << SUB_BITS);
        self.open.get(o..).unwrap_or(&[])
    }

    /// Часть хранилища (кусок, подкусок или открытая часть), в которой
    /// лежит элемент `index`, без элементов до начала хранилища, и индекс её
    /// первого элемента.
    #[inline]
    fn part_at(&self, index: usize) -> (&[T], usize) {
        let p = self.head + index;
        let n_chunks = self.chunks.len();
        let c = p >> CHUNK_BITS;
        let (part, from): (&[T], usize) = if c < n_chunks {
            (self.chunks.get(c).map_or(&[], |a| &a[..]), c << CHUNK_BITS)
        } else {
            let base = n_chunks << CHUNK_BITS;
            let s = (p - base) >> SUB_BITS;
            match self.subs.get(s) {
                Some(sub) => (&sub[..], base + (s << SUB_BITS)),
                None => (&self.open[..], base + (self.subs.len() << SUB_BITS)),
            }
        };
        let skip = self.head.saturating_sub(from);
        (part.get(skip..).unwrap_or(&[]), from + skip - self.head)
    }

    /// Изменяемый отрезок от позиции `p` до конца его части (копия куска
    /// или подкуска, если его держит снимок).
    fn piece_at_mut(&mut self, p: usize) -> &mut [T]
    where
        T: Clone,
    {
        let c = p >> CHUNK_BITS;
        let n_chunks = self.chunks.len();
        if c < n_chunks {
            return match self.chunks.get_mut(c) {
                Some(chunk) => Arc::make_mut(chunk).get_mut(p & MASK..).unwrap_or(&mut []),
                None => &mut [],
            };
        }
        let q = p - (n_chunks << CHUNK_BITS);
        let s = q >> SUB_BITS;
        let n_subs = self.subs.len();
        if s < n_subs {
            let sub = &mut Arc::make_mut(&mut self.subs)[s];
            return Arc::make_mut(sub)
                .get_mut(q & SUB_MASK..)
                .unwrap_or(&mut []);
        }
        let o = q - (n_subs << SUB_BITS);
        self.open.get_mut(o..).unwrap_or(&mut [])
    }

    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<&T> {
        if index >= self.len {
            return None;
        }
        let p = self.head + index;
        let chunks = &self.chunks;
        let c = p >> CHUNK_BITS;
        if c < chunks.len() {
            return chunks.get(c)?.get(p & MASK);
        }
        let q = p - (chunks.len() << CHUNK_BITS);
        match self.subs.get(q >> SUB_BITS) {
            Some(sub) => sub.get(q & SUB_MASK),
            None => self.open.get(q - (self.subs.len() << SUB_BITS)),
        }
    }

    /// Элемент `index` на запись: копия его куска или подкуска, если его
    /// держит снимок (последние ≤ 64 элементов — без копий).
    ///
    /// Элемент открытой части — сразу, без спуска по частям (узлы
    /// дерева вызовов на каждом закрытии зоны: их обычно меньше 64).
    #[inline]
    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut T>
    where
        T: Clone,
    {
        if index >= self.len {
            return None;
        }
        let p = self.head + index;
        // Позиция начала открытой части (срез начала может оставить в ней
        // удалённые элементы — считаем по позициям, а не по длине).
        let open_from = (self.chunks.len() << CHUNK_BITS) + (self.subs.len() << SUB_BITS);
        if p >= open_from {
            return self.open.get_mut(p - open_from);
        }
        self.sealed_mut(p)
    }

    /// Элемент закрытой части на позиции `p` на запись.
    #[inline(never)]
    fn sealed_mut(&mut self, p: usize) -> Option<&mut T>
    where
        T: Clone,
    {
        self.piece_at_mut(p).first_mut()
    }

    #[inline]
    pub(crate) fn last(&self) -> Option<&T> {
        // Непустое хранилище — последний элемент в открытой части.
        self.open.last()
    }

    #[inline]
    pub(crate) fn first(&self) -> Option<&T> {
        self.get(0)
    }

    /// Последний элемент на запись: он всегда в открытой части — без
    /// копий и проверок разделения.
    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut T> {
        self.open.last_mut()
    }

    /// Удалить первые `k` элементов (`k > len` — все).
    pub(crate) fn drain_front(&mut self, k: usize) {
        let k = k.min(self.len);
        if k == 0 {
            return;
        }
        if k == self.len {
            self.clear();
            return;
        }
        self.head += k;
        self.len -= k;
        // Целиком ушедшие в прошлое куски — выбросить (копия только узлов
        // пути очереди, если их держит снимок).
        let whole = (self.head >> CHUNK_BITS).min(self.chunks.len());
        if whole > 0 {
            self.chunks.drain_front(whole);
            self.head -= whole << CHUNK_BITS;
        }
        if self.chunks.is_empty() {
            let whole = (self.head >> SUB_BITS).min(self.subs.len());
            if whole > 0 {
                Arc::make_mut(&mut self.subs).drain(..whole);
                self.head -= whole << SUB_BITS;
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        if !self.subs.is_empty() {
            self.subs = Arc::new(Vec::new());
        }
        self.spare = Vec::new();
        self.open.clear();
        self.head = 0;
        self.len = 0;
    }

    /// Оставить первые `new_len` элементов. Кусок или подкусок на границе
    /// перекладывается в подкуски и открытую часть (копия ≤ 1024
    /// элементов); целые — выбрасываются без копий.
    pub(crate) fn truncate(&mut self, new_len: usize)
    where
        T: Clone,
    {
        if new_len >= self.len {
            return;
        }
        if new_len == 0 {
            self.clear();
            return;
        }
        // Физический конец (исключительно) последнего оставленного.
        let p = self.head + new_len;
        let in_chunks = self.chunks.len() << CHUNK_BITS;
        if p <= in_chunks {
            let c = (p - 1) >> CHUNK_BITS;
            let keep = p - (c << CHUNK_BITS);
            let Some(chunk) = self.chunks.get(c).cloned() else {
                return;
            };
            self.chunks.truncate(c);
            self.subs = Arc::new(Vec::new());
            self.open.clear();
            self.relay(&chunk[..keep]);
        } else {
            let q = p - in_chunks;
            let s = (q - 1) >> SUB_BITS;
            if s < self.subs.len() {
                let keep = q - (s << SUB_BITS);
                let subs = Arc::make_mut(&mut self.subs);
                let sub = Arc::clone(&subs[s]);
                subs.truncate(s);
                self.open.clear();
                self.relay(&sub[..keep]);
            } else {
                self.open.truncate(q - (self.subs.len() << SUB_BITS));
            }
        }
        self.len = new_len;
    }

    /// Дописать `items` (`1..=CHUNK`) после кусков в пустые подкуски и
    /// открытую часть (в ней остаётся `1..=SUB`).
    fn relay(&mut self, items: &[T])
    where
        T: Clone,
    {
        let full = (items.len().saturating_sub(1)) >> SUB_BITS;
        let subs = Arc::make_mut(&mut self.subs);
        for piece in items[..full * SUB].chunks(SUB) {
            subs.push(Arc::new(piece.to_vec()));
        }
        if self.open.capacity() == 0 {
            self.open.reserve_exact(SUB);
        }
        self.open.extend_from_slice(&items[full * SUB..]);
    }

    /// Вставить `value` на место `at` (`at >= len` — в конец). Элементы
    /// после `at` сдвигаются на одно место внутри своих частей (как
    /// `memmove` у `Vec::insert`), последний элемент части переходит в
    /// начало следующей: `O(len − at)` перемещений без выделений; копия
    /// куска — только если его держит снимок. Вставка у конца (события
    /// другого потока немного в прошлом) трогает одну-две части.
    pub(crate) fn insert(&mut self, at: usize, value: T)
    where
        T: Copy,
    {
        if at >= self.len {
            self.push(value);
            return;
        }
        let pos = self.head + at;
        let mut carry = value;
        self.walk_sealed_mut(pos, |piece| match piece {
            Piece::Peek(_) => true,
            Piece::Write(s) => {
                carry = shift_in(s, carry);
                true
            }
        });
        let open_from = (self.chunks.len() << CHUNK_BITS) + (self.subs.len() << SUB_BITS);
        let o = pos.max(open_from) - open_from;
        if self.open.len() < SUB {
            self.open.insert(o, carry);
            self.len += 1;
        } else {
            // Открытая часть полна: её последний уходит в `push` (он
            // закроет подкусок).
            let last = shift_in(&mut self.open[o..], carry);
            self.push(last);
        }
    }

    /// Закрытые части (куски, затем подкуски) с позиции `p` по порядку на
    /// запись: для каждой сначала `f(Peek(первый элемент))` — чтением
    /// (`false` — обход кончен без копии части), затем `f(Write(отрезок))`
    /// (`false` — кончен). Очередь кусков и список подкусков
    /// разделяются (`make_mut`) один раз на обход; часть копируется, только
    /// если её держит снимок. Возвращает `false`, если `f` остановил обход.
    fn walk_sealed_mut(&mut self, p: usize, mut f: impl FnMut(Piece<'_, T>) -> bool) -> bool
    where
        T: Clone,
    {
        let n_chunks = self.chunks.len();
        let c0 = p >> CHUNK_BITS;
        if c0 < n_chunks {
            let mut off = p & MASK;
            for c in c0..n_chunks {
                // Чтением — до копии куска и узлов пути очереди.
                let Some(peek) = self.chunks.get(c).and_then(|chunk| chunk.get(off)) else {
                    return false;
                };
                if !f(Piece::Peek(peek)) {
                    return false;
                }
                let Some(chunk) = self.chunks.get_mut(c) else {
                    return false;
                };
                if !f(Piece::Write(&mut Arc::make_mut(chunk)[off..])) {
                    return false;
                }
                off = 0;
            }
        }
        let base = n_chunks << CHUNK_BITS;
        let q = p.max(base) - base;
        let n_subs = self.subs.len();
        let s0 = q >> SUB_BITS;
        if s0 < n_subs {
            let mut off = q & SUB_MASK;
            if !f(Piece::Peek(&self.subs[s0][off])) {
                return false;
            }
            let subs = Arc::make_mut(&mut self.subs);
            for (k, sub) in subs[s0..].iter_mut().enumerate() {
                if k > 0 && !f(Piece::Peek(&sub[0])) {
                    return false;
                }
                if !f(Piece::Write(&mut Arc::make_mut(sub)[off..])) {
                    return false;
                }
                off = 0;
            }
        }
        true
    }

    /// Пройти элементы с `from` по порядку: `step(индекс, элемент)` даёт
    /// новое значение (записывается) или `None` (обход закончен). Кусок
    /// копируется (если его держит снимок), только когда в него пишут.
    pub(crate) fn update_while(&mut self, from: usize, mut step: impl FnMut(usize, &T) -> Option<T>)
    where
        T: Clone,
    {
        if from >= self.len {
            return;
        }
        let p = self.head + from;
        let mut i = from;
        // Значение первого элемента части, найденное чтением.
        let mut first: Option<T> = None;
        let mut go = |piece: Piece<'_, T>| -> bool {
            match piece {
                Piece::Peek(v) => match step(i, v) {
                    Some(v) => {
                        first = Some(v);
                        true
                    }
                    None => false,
                },
                Piece::Write(s) => {
                    let mut slots = s.iter_mut();
                    if let (Some(slot), Some(v)) = (slots.next(), first.take()) {
                        *slot = v;
                        i += 1;
                    }
                    for slot in slots {
                        match step(i, slot) {
                            Some(v) => *slot = v,
                            None => return false,
                        }
                        i += 1;
                    }
                    true
                }
            }
        };
        if !self.walk_sealed_mut(p, &mut go) {
            return;
        }
        let open_from = (self.chunks.len() << CHUNK_BITS) + (self.subs.len() << SUB_BITS);
        let o = p.max(open_from) - open_from;
        if let Some(v) = self.open.get(o)
            && go(Piece::Peek(v))
            && let Some(s) = self.open.get_mut(o..)
        {
            go(Piece::Write(s));
        }
    }

    /// Изменить по порядку элементы, для которых `pick` истинно.
    ///
    /// Кусок или подкусок копируется (`Arc::make_mut` — если его держит
    /// снимок), только если в нём есть такие элементы: остальные остаются
    /// общими со снимками. Проверка — чтение, без записи.
    pub(crate) fn update_where(
        &mut self,
        mut pick: impl FnMut(&T) -> bool,
        mut update: impl FnMut(&mut T),
    ) where
        T: Clone,
    {
        let mut i = 0;
        while i < self.len {
            let p = self.head + i;
            let n = self.piece_at(p).len().min(self.len - i);
            if n == 0 {
                return;
            }
            if self.piece_at(p)[..n].iter().any(&mut pick) {
                for v in &mut self.piece_at_mut(p)[..n] {
                    if pick(v) {
                        update(v);
                    }
                }
            }
            i += n;
        }
    }

    /// Сколько кусков и подкусков общие с `other` (тот же `Arc`) — для
    /// тестов копирования при записи.
    #[cfg(test)]
    pub(crate) fn shared_chunks(&self, other: &Self) -> usize {
        let parts = |c: &Self| -> Vec<*const T> {
            (0..c.chunks.len())
                .filter_map(|i| c.chunks.get(i).map(|a| a.as_ptr()))
                .chain(c.subs.iter().map(|a| a.as_ptr()))
                .collect()
        };
        let theirs = parts(other);
        parts(self).iter().filter(|p| theirs.contains(p)).count()
    }

    /// Кусков и подкусков (для тестов).
    #[cfg(test)]
    pub(crate) fn full_chunks(&self) -> usize {
        self.chunks.len() + self.subs.len()
    }

    /// Та же очередь кусков и тот же список подкусков, что у `other`
    /// (клон ничего из них не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn shares_spine(&self, other: &Self) -> bool {
        self.chunks.same_root(&other.chunks) && Arc::ptr_eq(&self.subs, &other.subs)
    }

    /// Вид на все элементы.
    #[inline]
    pub(crate) fn view(&self) -> ChunkSlice<'_, T> {
        ChunkSlice {
            store: Some(self),
            start: 0,
            end: self.len,
        }
    }

    /// Занятая куча, байт (элементы кусков и подкусков, ёмкость открытой
    /// части и очередей указателей).
    pub(crate) fn heap_bytes(&self) -> usize {
        let ptr = std::mem::size_of::<Arc<[T]>>();
        let sealed = self.chunks.len() * CHUNK + (self.subs.len() + self.spare.len()) * SUB;
        self.chunks.heap_bytes()
            + (self.subs.capacity() + self.spare.capacity()) * ptr
            + (sealed + self.open.capacity()) * std::mem::size_of::<T>()
    }
}

/// Часть хранилища в обходе на запись ([`ChunkedVec::walk_sealed_mut`]).
enum Piece<'a, T> {
    /// Первый элемент — чтением, до копии части.
    Peek(&'a T),
    /// Отрезок части на запись.
    Write(&'a mut [T]),
}

/// Вдвинуть `incoming` в начало `s` со сдвигом вправо (`memmove`; у
/// `rotate_right` элементы крупнее 32 байт идут по одному); вернуть
/// выпавший последний элемент.
fn shift_in<T: Copy>(s: &mut [T], incoming: T) -> T {
    let n = s.len();
    let last = s[n - 1];
    s.copy_within(..n - 1, 1);
    s[0] = incoming;
    last
}

impl<T: Clone> FromIterator<T> for ChunkedVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut out = Self::default();
        for v in iter {
            out.push(v);
        }
        out
    }
}

/// Вид на отрезок кусочного хранилища истории (зоны глубины — [`Zones`];
/// сообщения, точки рядов, отметки кадров, удержания и ожидания
/// блокировок).
///
/// Как срез: длина, индексация, `get`, `first` / `last`, `iter`,
/// `partition_point`, `slice` — но память не сплошная: элементы лежат
/// кусками, и `as_slice` нет (нужна копия — [`ChunkSlice::to_vec`]).
/// Индексация — `O(1)`, обход — по кускам без проверки границ на элемент.
#[derive(Debug)]
pub struct ChunkSlice<'a, T> {
    store: Option<&'a ChunkedVec<T>>,
    start: usize,
    end: usize,
}

impl<T> Clone for ChunkSlice<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ChunkSlice<'_, T> {}

impl<T> Default for ChunkSlice<'_, T> {
    fn default() -> Self {
        Self {
            store: None,
            start: 0,
            end: 0,
        }
    }
}

/// Зоны одной глубины дорожки ([`crate::Lane::zones`]).
pub type Zones<'a> = ChunkSlice<'a, crate::capture::Zone>;

impl<'a, T> ChunkSlice<'a, T> {
    /// Пустой вид.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            store: None,
            start: 0,
            end: 0,
        }
    }

    /// Число элементов.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Пусто.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Элемент `index` (от начала вида).
    #[inline]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a T> {
        if index >= self.len() {
            return None;
        }
        self.store?.get(self.start + index)
    }

    /// Первый элемент.
    #[inline]
    #[must_use]
    pub fn first(&self) -> Option<&'a T> {
        self.get(0)
    }

    /// Последний элемент.
    #[inline]
    #[must_use]
    pub fn last(&self) -> Option<&'a T> {
        self.len().checked_sub(1).and_then(|i| self.get(i))
    }

    /// Под-вид `range` (индексы от начала вида).
    ///
    /// # Panics
    ///
    /// Если `range` выходит за вид или `start > end` — как у срезов.
    #[must_use]
    pub fn slice(&self, range: Range<usize>) -> Self {
        assert!(
            range.start <= range.end && range.end <= self.len(),
            "диапазон {range:?} вне вида длины {}",
            self.len()
        );
        Self {
            store: self.store,
            start: self.start + range.start,
            end: self.start + range.end,
        }
    }

    /// Под-вид с `from` до конца (`from` зажимается длиной).
    #[must_use]
    pub fn tail(&self, from: usize) -> Self {
        let from = from.min(self.len());
        self.slice(from..self.len())
    }

    /// Индекс первого элемента, для которого `pred` ложно (элементы
    /// разбиты: сначала все «истина», потом все «ложь») — как
    /// [`slice::partition_point`]. `O(log n)`.
    ///
    /// Два шага: двоичный поиск по первым элементам полных кусков (одна
    /// загрузка указателя куска из среза слотов листа очереди и одна —
    /// элемента на пробу; спуск от корня очереди — только при смене листа),
    /// затем обычный поиск внутри найденного куска (или хвоста — подкусков
    /// и открытой части) через [`ChunkCursor`]. Проб столько же, сколько у
    /// поиска по срезу, а к очереди кусков — не больше `log₂` числа кусков.
    pub fn partition_point(&self, mut pred: impl FnMut(&T) -> bool) -> usize {
        let Some(store) = self.store else { return 0 };
        let mut cur = self.cursor();
        let (mut lo, mut hi) = (0, self.len());
        if lo < hi {
            // Куски, чьё начало внутри вида (кроме, может быть, первого):
            // `(c << CHUNK_BITS) - head` — индекс хранилища начала куска.
            let head = store.head;
            let c_lo = ((head + self.start) >> CHUNK_BITS) + 1;
            let c_hi = store
                .chunks
                .len()
                .min(((head + self.end - 1) >> CHUNK_BITS) + 1);
            let (mut a, mut b) = (c_lo, c_hi.max(c_lo));
            while a < b {
                let m = a + (b - a) / 2;
                let Some(first) = cur.chunk(store, m).and_then(<[T]>::first) else {
                    break;
                };
                // Индекс начала куска `m` от начала вида.
                let at = (m << CHUNK_BITS) - head - self.start;
                if pred(first) {
                    a = m + 1;
                    lo = at + 1;
                } else {
                    b = m;
                    hi = at;
                }
            }
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match cur.get(mid) {
                Some(v) if pred(v) => lo = mid + 1,
                _ => hi = mid,
            }
        }
        lo
    }

    /// Обход по порядку: по кускам, как по срезам.
    #[must_use]
    pub fn iter(&self) -> ChunkIter<'a, T> {
        let Some(store) = self.store else {
            return ChunkIter {
                store: None,
                pos: 0,
                end: 0,
                cur: [].iter(),
            };
        };
        ChunkIter {
            store: Some(store),
            pos: self.start,
            end: self.end,
            cur: [].iter(),
        }
    }

    /// Курсор для чтения по индексам, идущим почти подряд (обход окна
    /// таймлайна, галопирующий поиск): помнит часть хранилища (кусок,
    /// подкусок или открытую часть) последнего прочитанного элемента, и
    /// чтение внутри неё — одна проверка границ, без спуска по очереди
    /// кусков. [`ChunkSlice::get`] каждый раз ищет часть заново.
    #[must_use]
    pub fn cursor(&self) -> ChunkCursor<'a, T> {
        ChunkCursor {
            view: *self,
            part: &[],
            from: 0,
            leaf: &[],
            leaf_from: 0,
        }
    }

    /// Копия элементов в `Vec`.
    #[must_use]
    pub fn to_vec(&self) -> Vec<T>
    where
        T: Clone,
    {
        self.iter().cloned().collect()
    }
}

impl<T> Index<usize> for ChunkSlice<'_, T> {
    type Output = T;

    #[inline]
    fn index(&self, index: usize) -> &T {
        match self.get(index) {
            Some(v) => v,
            None => panic!("индекс {index} вне вида длины {}", self.len()),
        }
    }
}

impl<'a, T> IntoIterator for ChunkSlice<'a, T> {
    type Item = &'a T;
    type IntoIter = ChunkIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &ChunkSlice<'a, T> {
    type Item = &'a T;
    type IntoIter = ChunkIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: PartialEq> PartialEq for ChunkSlice<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: PartialEq> PartialEq<[T]> for ChunkSlice<'_, T> {
    fn eq(&self, other: &[T]) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

/// Курсор чтения [`ChunkSlice`] по индексам ([`ChunkSlice::cursor`]).
///
/// Хранит срез текущей части хранилища: чтение в её пределах — как
/// индексация среза, за её пределами — один поиск части (как у
/// [`ChunkSlice::get`]), и курсор переходит на неё. Индексы — от начала
/// вида, в любом порядке (дёшево — рядом с прошлым): обход окна и
/// галопирующий поиск ([`crate::Lane::skip_until_with`]) одним курсором
/// ищут часть раз на кусок, а не на каждую зону.
///
/// Двоичный поиск по кускам ([`ChunkSlice::partition_point`]) держит в
/// курсоре ещё и срез слотов листа очереди кусков (до 128 кусков): пробы в
/// кусках того же листа — одна загрузка указателя куска, как у плоской
/// очереди, без спуска от корня.
#[derive(Debug)]
pub struct ChunkCursor<'a, T> {
    view: ChunkSlice<'a, T>,
    /// Текущая часть, обрезанная видом.
    part: &'a [T],
    /// Индекс (от начала вида) элемента `part[0]`.
    from: usize,
    /// Живые слоты текущего листа очереди кусков.
    leaf: &'a [Option<Arc<[T]>>],
    /// Номер куска в `leaf[0]`.
    leaf_from: usize,
}

impl<T> Clone for ChunkCursor<'_, T> {
    fn clone(&self) -> Self {
        Self {
            view: self.view,
            part: self.part,
            from: self.from,
            leaf: self.leaf,
            leaf_from: self.leaf_from,
        }
    }
}

impl<'a, T> ChunkCursor<'a, T> {
    /// Вид, по которому идёт курсор.
    #[must_use]
    pub fn view(&self) -> ChunkSlice<'a, T> {
        self.view
    }

    /// Элемент `index` (от начала вида).
    #[inline]
    pub fn get(&mut self, index: usize) -> Option<&'a T> {
        match self.part.get(index.wrapping_sub(self.from)) {
            Some(v) => Some(v),
            None => self.seek(index),
        }
    }

    /// Перейти на часть с элементом `index`.
    #[cold]
    #[inline(never)]
    fn seek(&mut self, index: usize) -> Option<&'a T> {
        let view = self.view;
        if index >= view.len() {
            return None;
        }
        let store = view.store?;
        let at = view.start + index;
        let pos = store.head + at;
        let c = pos >> CHUNK_BITS;
        // Кусок из среза слотов листа, если лист уже взят (двоичный поиск
        // по кускам); иначе — обычный поиск части: одиночный переход
        // (обход окна пересекает кусок раз на 1024 элемента) дешевле
        // спуском `Spine::get`, чем разметкой листа.
        // `part_start` — индекс хранилища элемента `part[0]`.
        let hit = self.leaf.get(c.wrapping_sub(self.leaf_from));
        let (part, part_start): (&'a [T], usize) = if let Some(Some(chunk)) = hit {
            let zero = c << CHUNK_BITS;
            let skip = store.head.saturating_sub(zero);
            (chunk.get(skip..)?, zero + skip - store.head)
        } else {
            store.part_at(at)
        };
        // Обрезать часть видом.
        let lo = view.start.saturating_sub(part_start);
        let hi = part.len().min(view.end - part_start);
        let part = part.get(lo..hi)?;
        self.part = part;
        self.from = part_start + lo - view.start;
        part.get(index - self.from)
    }

    /// Полный кусок `c` очереди `store` (хранилище вида): из среза слотов
    /// текущего листа, при смене листа — спуск от корня.
    #[inline]
    fn chunk(&mut self, store: &'a ChunkedVec<T>, c: usize) -> Option<&'a [T]> {
        if let Some(Some(chunk)) = self.leaf.get(c.wrapping_sub(self.leaf_from)) {
            return Some(chunk);
        }
        let (leaf, leaf_from) = store.chunks.leaf_at(c)?;
        self.leaf = leaf;
        self.leaf_from = leaf_from;
        leaf.get(c - leaf_from)?.as_deref()
    }
}

/// Обход [`ChunkSlice`].
#[derive(Debug)]
pub struct ChunkIter<'a, T> {
    store: Option<&'a ChunkedVec<T>>,
    /// Следующий индекс хранилища после `cur`.
    pos: usize,
    end: usize,
    cur: std::slice::Iter<'a, T>,
}

impl<T> Clone for ChunkIter<'_, T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store,
            pos: self.pos,
            end: self.end,
            cur: self.cur.clone(),
        }
    }
}

impl<'a, T> Iterator for ChunkIter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<&'a T> {
        if let Some(v) = self.cur.next() {
            return Some(v);
        }
        let store = self.store?;
        if self.pos >= self.end {
            return None;
        }
        let piece = store.piece_at(store.head + self.pos);
        let take = piece.len().min(self.end - self.pos);
        if take == 0 {
            return None;
        }
        self.cur = piece[..take].iter();
        self.pos += take;
        self.cur.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.cur.len() + (self.end - self.pos);
        (n, Some(n))
    }
}

impl<T> ExactSizeIterator for ChunkIter<'_, T> {}

impl<T> std::iter::FusedIterator for ChunkIter<'_, T> {}

impl<T> DoubleEndedIterator for ChunkIter<'_, T> {
    fn next_back(&mut self) -> Option<Self::Item> {
        // Хвост ещё не подгружен в `cur` — берём с конца хранилища.
        if self.pos < self.end {
            let store = self.store?;
            self.end -= 1;
            return store.get(self.end);
        }
        self.cur.next_back()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(c: &ChunkedVec<usize>, v: &[usize]) {
        assert_eq!(c.len(), v.len());
        let s = c.view();
        assert_eq!(s.iter().copied().collect::<Vec<_>>(), v);
        assert_eq!(
            s.iter().rev().copied().collect::<Vec<_>>(),
            v.iter().rev().copied().collect::<Vec<_>>()
        );
        assert_eq!(s.first(), v.first());
        assert_eq!(s.last(), v.last());
        assert_eq!(c.last(), v.last());
        for probe in [
            0,
            1,
            SUB - 1,
            SUB,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            v.len() / 2,
            v.len().saturating_sub(1),
        ] {
            assert_eq!(s.get(probe), v.get(probe), "get {probe}");
            let t = v.get(probe).copied().unwrap_or(usize::MAX);
            if v.is_sorted() {
                assert_eq!(s.partition_point(|&x| x < t), v.partition_point(|&x| x < t));
            }
        }
        if v.len() > 10 {
            let (a, b) = (3, v.len() - 5);
            let sub = s.slice(a..b);
            assert_eq!(sub.len(), b - a);
            assert_eq!(sub.iter().copied().collect::<Vec<_>>(), v[a..b]);
            assert_eq!(sub.iter().len(), b - a);
            let t = v[a + (b - a) / 2];
            if v.is_sorted() {
                assert_eq!(
                    sub.partition_point(|&x| x < t),
                    v[a..b].partition_point(|&x| x < t)
                );
            }
            assert_eq!(sub.tail(7).iter().copied().collect::<Vec<_>>(), v[a + 7..b]);
            check_cursor(sub, &v[a..b]);
        }
        check_cursor(s, v);
        if !v.is_empty() {
            assert!(!c.open.is_empty(), "последний — в открытой части");
            assert!(c.open.len() <= SUB && c.subs.len() < SUBS);
        }
    }

    /// Курсор: подряд вперёд и назад, скачками через части, за краями вида.
    fn check_cursor(s: ChunkSlice<'_, usize>, v: &[usize]) {
        let mut cur = s.cursor();
        for (i, want) in v.iter().enumerate() {
            assert_eq!(cur.get(i), Some(want), "вперёд {i}");
        }
        assert_eq!(cur.get(v.len()), None);
        assert_eq!(cur.get(usize::MAX), None);
        for (i, want) in v.iter().enumerate().rev() {
            assert_eq!(cur.get(i), Some(want), "назад {i}");
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..v.len().min(2_000) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let i = (x % (v.len() as u64 + 2)) as usize;
            assert_eq!(cur.get(i), v.get(i), "скачок {i}");
        }
        assert_eq!(cur.view().len(), v.len());
    }

    #[test]
    fn cursor_crosses_spine_leaves_after_front_drains() {
        // Больше двух листов очереди (128 кусков на лист), срез начала
        // посреди куска и посреди листа.
        let n = 3 * FAN * CHUNK + 777;
        let mut c: ChunkedVec<usize> = (0..n).collect();
        let mut v: Vec<usize> = (0..n).collect();
        for cut in [0, 5, FAN * CHUNK - 3, 1_000] {
            c.drain_front(cut);
            v.drain(..cut);
            let s = c.view();
            check_cursor(s, &v);
            let (a, b) = (FAN * CHUNK / 2 + 11, v.len() - CHUNK - 3);
            check_cursor(s.slice(a..b), &v[a..b]);
            for t in [0, 1, CHUNK * FAN, v.len() / 3, v[v.len() - 1] + 1] {
                assert_eq!(s.partition_point(|&x| x < t), v.partition_point(|&x| x < t));
            }
        }
    }

    #[test]
    fn behaves_like_a_vec_across_chunks_and_front_drains() {
        let mut c = ChunkedVec::default();
        let mut v = Vec::new();
        let n = CHUNK * 3 + 17;
        for i in 0..n {
            c.push(i);
            v.push(i);
        }
        check(&c, &v);
        for k in [5, SUB * 3 + 1, CHUNK - 5, 1, CHUNK * 2, 3] {
            c.drain_front(k);
            v.drain(..k);
            check(&c, &v);
            for i in 0..CHUNK / 2 + 7 {
                c.push(n + i);
                v.push(n + i);
            }
            check(&c, &v);
        }
        *c.last_mut().unwrap() = 999_999;
        *v.last_mut().unwrap() = 999_999;
        check(&c, &v);
        c.update_where(|_| true, |x| *x += 1);
        for x in &mut v {
            *x += 1;
        }
        check(&c, &v);
        // Запас ёмкости — не больше куска (запасные подкуски) и очередей.
        assert!(
            c.heap_bytes() <= (c.len() + 2 * CHUNK + 2 * SUB) * std::mem::size_of::<usize>() + 1024
        );
        c.drain_front(usize::MAX);
        v.clear();
        check(&c, &v);
        let empty: ChunkSlice<'_, usize> = ChunkSlice::empty();
        assert!(empty.is_empty() && empty.iter().next().is_none());
        assert_eq!(empty.partition_point(|_| true), 0);
    }

    #[test]
    fn drain_inside_the_filling_chunk_drops_whole_subchunks() {
        let mut c = ChunkedVec::default();
        let mut v = Vec::new();
        for i in 0..SUB * 10 + 3 {
            c.push(i);
            v.push(i);
        }
        c.drain_front(SUB * 4 + 2);
        v.drain(..SUB * 4 + 2);
        assert_eq!(c.subs.len(), 6, "целые подкуски выброшены");
        check(&c, &v);
        // Дальше растёт до полного куска и дальше — раскладка верна.
        for i in 0..CHUNK * 2 {
            c.push(10_000 + i);
            v.push(10_000 + i);
        }
        check(&c, &v);
    }

    #[test]
    fn insert_truncate_and_update_while_match_a_vec() {
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut c = ChunkedVec::default();
        let mut v: Vec<usize> = Vec::new();
        for round in 0..400 {
            let n = v.len();
            match next() % 5 {
                0 | 1 => {
                    for _ in 0..next() % 300 {
                        let x = next() as usize;
                        c.push(x);
                        v.push(x);
                    }
                }
                2 => {
                    // Вставка у конца (обычно) и где угодно (редко).
                    let at = if next() % 4 == 0 {
                        (next() as usize) % (n + 1)
                    } else {
                        n.saturating_sub((next() as usize) % 80)
                    };
                    c.insert(at, round);
                    v.insert(at, round);
                }
                3 => {
                    let keep = n.saturating_sub((next() as usize) % 200);
                    c.truncate(keep);
                    v.truncate(keep);
                }
                _ => {
                    if n > 0 {
                        let from = (next() as usize) % n;
                        let stop = from + (next() as usize) % 500;
                        c.update_while(from, |i, &x| (i < stop).then_some(x ^ 1));
                        for x in v.iter_mut().skip(from).take(stop - from) {
                            *x ^= 1;
                        }
                    }
                    if next() % 3 == 0 {
                        let k = (next() as usize) % (n / 4 + 1);
                        c.drain_front(k);
                        v.drain(..k);
                    }
                }
            }
            check(&c, &v);
            if let Some(i) = (!v.is_empty()).then(|| (next() as usize) % v.len()) {
                *c.get_mut(i).unwrap() = 7;
                v[i] = 7;
            }
        }
        check(&c, &v);
    }

    #[test]
    fn get_mut_in_open_part_after_front_drain() {
        // Срез начала оставляет удалённые элементы в открытой части:
        // быстрый путь `get_mut` считает по позициям, а не по длине.
        let mut c: ChunkedVec<usize> = (0..SUB / 2).collect();
        c.drain_front(10);
        *c.get_mut(0).unwrap() = 100;
        *c.get_mut(c.len() - 1).unwrap() = 200;
        let mut v: Vec<usize> = (10..SUB / 2).collect();
        v[0] = 100;
        *v.last_mut().unwrap() = 200;
        check(&c, &v);
        // То же, когда перед открытой частью есть куски и подкуски.
        let mut c: ChunkedVec<usize> = (0..CHUNK + SUB * 2 + 7).collect();
        c.drain_front(CHUNK + 3);
        let n = c.len();
        for i in [0, SUB, n - 7, n - 1] {
            *c.get_mut(i).unwrap() = usize::MAX - i;
        }
        let mut v: Vec<usize> = (CHUNK + 3..CHUNK + SUB * 2 + 7).collect();
        for i in [0, SUB, n - 7, n - 1] {
            v[i] = usize::MAX - i;
        }
        check(&c, &v);
        assert!(c.get_mut(n).is_none());
    }

    #[test]
    fn drop_of_front_chunks_does_not_copy_the_rest() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 4 + 1 {
            c.push(i);
        }
        let last_chunk_ptr = c.chunks.back().unwrap().as_ptr();
        let snap = c.clone();
        c.drain_front(CHUNK * 2 + 10);
        assert_eq!(c.chunks.len(), 2, "целые куски выброшены (полных было 4)");
        assert_eq!(
            c.chunks.back().unwrap().as_ptr(),
            last_chunk_ptr,
            "остальное не перенесено"
        );
        assert_eq!(c.first(), Some(&(CHUNK * 2 + 10)));
        assert_eq!(snap.len(), CHUNK * 4 + 1, "снимок не изменился");
        assert_eq!(snap.first(), Some(&0));
    }

    #[test]
    fn clone_shares_everything_but_the_open_part() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 3 + SUB * 5 + 9 {
            c.push(i);
        }
        let snap = c.clone();
        assert!(c.shares_spine(&snap), "клон не копирует очередь кусков");
        assert_eq!(snap.open.len(), 9, "клон копирует только открытую часть");
        // Дописывание после снимка: снимок не меняется, общие куски — те же.
        for i in 0..SUB * 20 {
            c.push(1_000_000 + i);
        }
        assert_eq!(snap.len(), CHUNK * 3 + SUB * 5 + 9);
        assert_eq!(snap.last(), Some(&(CHUNK * 3 + SUB * 5 + 8)));
        assert_eq!(c.shared_chunks(&snap), 3, "полные куски снимка общие");
        // Изменение давнего элемента — копия только его куска.
        *c.get_mut(5).unwrap() = usize::MAX;
        assert_eq!(snap.get(5), Some(&5), "снимок не изменился");
        assert_eq!(c.get(5), Some(&usize::MAX));
        assert_eq!(c.shared_chunks(&snap), 2);
        // Без снимка — изменение на месте.
        drop(snap);
        let p = c.chunks.get(0).unwrap().as_ptr();
        *c.get_mut(6).unwrap() = 7;
        assert_eq!(c.chunks.get(0).unwrap().as_ptr(), p);
    }

    #[test]
    fn update_where_copies_only_touched_chunks() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 4 + 5 {
            c.push(i);
        }
        c.drain_front(3);
        let snap = c.clone();
        // Меняются элементы только второго полного куска.
        let hit = CHUNK + 7;
        c.update_where(|&x| x == hit || x == hit + 1, |x| *x += 1_000_000);
        assert_eq!(
            c.shared_chunks(&snap),
            c.full_chunks() - 1,
            "скопирован один кусок"
        );
        assert_eq!(c.get(hit - 3), Some(&(hit + 1_000_000)));
        assert_eq!(c.get(hit - 2), Some(&(hit + 1 + 1_000_000)));
        assert_eq!(snap.get(hit - 3), Some(&hit), "снимок не изменился");
        // Порядок обхода — как у элементов (и в открытой части).
        let mut seen = Vec::new();
        c.update_where(|&x| x % 700 == 0, |x| seen.push(*x));
        let naive: Vec<usize> = c.view().iter().copied().filter(|x| x % 700 == 0).collect();
        assert_eq!(seen, naive);
    }

    #[test]
    fn update_while_does_not_copy_the_chunk_it_stops_at() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 2 + 3 {
            c.push(i);
        }
        let snap = c.clone();
        // Обход кончается на первом элементе второго куска.
        c.update_while(CHUNK - 2, |i, &x| (i < CHUNK).then_some(x + 1));
        assert_eq!(c.get(CHUNK - 1), Some(&CHUNK));
        assert_eq!(c.get(CHUNK), Some(&CHUNK));
        assert_eq!(c.shared_chunks(&snap), 1, "второй кусок не скопирован");
    }

    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut rng = seed;
        move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        }
    }

    /// Случайные операции, и перед каждой — снимок (клон): все живые
    /// снимки обязаны остаться такими, какими были сняты.
    #[test]
    fn random_ops_never_change_live_snapshots() {
        let mut next = xorshift(0x9E37_79B9_7F4A_7C15);
        let mut c: ChunkedVec<usize> = ChunkedVec::default();
        let mut v: Vec<usize> = Vec::new();
        // (снимок, его содержимое в момент снятия)
        let mut snaps: Vec<(ChunkedVec<usize>, Vec<usize>)> = Vec::new();
        for round in 0..1_500usize {
            snaps.push((c.clone(), v.clone()));
            if snaps.len() > 4 {
                // Держим несколько поколений; старейший уходит.
                let (old, want) = snaps.remove((next() as usize) % snaps.len());
                assert_eq!(old.view().iter().copied().collect::<Vec<_>>(), want);
            }
            let n = v.len();
            match next() % 7 {
                0 | 1 => {
                    for _ in 0..next() % 1_500 {
                        let x = next() as usize;
                        c.push(x);
                        v.push(x);
                    }
                }
                2 => {
                    let at = if next().is_multiple_of(3) {
                        (next() as usize) % (n + 1)
                    } else {
                        n.saturating_sub((next() as usize) % 100)
                    };
                    c.insert(at, round);
                    v.insert(at, round);
                }
                3 => {
                    let keep = n.saturating_sub((next() as usize) % 1_500);
                    c.truncate(keep);
                    v.truncate(keep);
                }
                4 if n > 0 => {
                    let from = (next() as usize) % n;
                    let stop = from + (next() as usize) % 3_000;
                    c.update_while(from, |i, &x| (i < stop).then_some(x.wrapping_add(3)));
                    for x in v.iter_mut().skip(from).take(stop - from) {
                        *x = x.wrapping_add(3);
                    }
                }
                5 => {
                    let k = (next() as usize) % (n / 3 + 2);
                    c.drain_front(k);
                    v.drain(..k.min(n));
                }
                _ if n > 0 => {
                    let i = (next() as usize) % n;
                    *c.get_mut(i).unwrap() = round;
                    v[i] = round;
                    c.update_where(|&x| x % 97 == 0, |x| *x += 1);
                    for x in &mut v {
                        if *x % 97 == 0 {
                            *x += 1;
                        }
                    }
                }
                _ => {}
            }
            check(&c, &v);
            for (snap, want) in &snaps {
                assert_eq!(snap.len(), want.len(), "раунд {round}: длина снимка");
                assert_eq!(snap.last(), want.last(), "раунд {round}");
                assert_eq!(snap.first(), want.first(), "раунд {round}");
            }
        }
        for (snap, want) in &snaps {
            check(snap, want);
        }
    }

    #[test]
    fn clone_is_constant_and_keeps_open_capacity() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 40 + 5 {
            c.push(i);
        }
        let snap = c.clone();
        assert!(c.shares_spine(&snap), "очередь не копируется");
        assert_eq!(
            snap.open.capacity(),
            c.open.capacity(),
            "ёмкость открытой части"
        );
        // Новый кусок после снимка: снимок не меняется, очередь копирует
        // только узлы пути (прежние куски — общие).
        for i in 0..CHUNK {
            c.push(i);
        }
        assert_eq!(c.shared_chunks(&snap), 40);
        assert!(!c.shares_spine(&snap));
        assert_eq!(snap.len(), CHUNK * 40 + 5);
        // Рост открытой части клона — без удвоений `Vec`: одна ёмкость SUB.
        let mut d: ChunkedVec<usize> = ChunkedVec::default();
        d.push(1);
        let mut e = d.clone();
        for i in 0..SUB - 1 {
            e.push(i);
        }
        assert_eq!(e.open.capacity(), SUB);
    }

    type TestSpine = Spine<Arc<[u64]>>;

    #[test]
    fn spine_matches_a_deque_through_growth_and_pruning() {
        use std::collections::VecDeque;
        let mut next = xorshift(0xD1B5_4A32_D192_ED03);
        let mut s: Spine<Arc<[u64]>> = Spine::default();
        let mut d: VecDeque<u64> = VecDeque::new();
        let mut counter = 0u64;
        let mut max_levels = 0;
        let mut snaps: Vec<(TestSpine, Vec<u64>)> = Vec::new();
        for _ in 0..3_000 {
            match next() % 6 {
                0..=2 => {
                    for _ in 0..next() % 200 {
                        s.push_back(Arc::from([counter].as_slice()));
                        d.push_back(counter);
                        counter += 1;
                    }
                }
                3 => {
                    let k = (next() as usize) % (d.len() / 2 + 2);
                    s.drain_front(k);
                    d.drain(..k.min(d.len()));
                }
                4 => {
                    let keep = d.len().saturating_sub((next() as usize) % 50);
                    s.truncate(keep);
                    d.truncate(keep);
                }
                _ if !d.is_empty() => {
                    let i = (next() as usize) % d.len();
                    *s.get_mut(i).unwrap() = Arc::from([u64::MAX - i as u64].as_slice());
                    d[i] = u64::MAX - i as u64;
                }
                _ => {}
            }
            max_levels = max_levels.max(s.levels);
            if !d.is_empty() && d.len() <= FAN {
                // Живой отрезок в пределах листа — высота не больше двух
                // (отрезок может лежать на границе листов).
                assert!(s.levels <= 2, "высота {} при {} живых", s.levels, d.len());
            }
            assert_eq!(s.len(), d.len());
            assert_eq!(s.back().map(|a| a[0]), d.back().copied());
            for i in [0, d.len() / 3, d.len() / 2, d.len().saturating_sub(1)] {
                assert_eq!(s.get(i).map(|a| a[0]), d.get(i).copied(), "get {i}");
            }
            assert!(s.get(d.len()).is_none());
            if next().is_multiple_of(50) {
                let all: Vec<u64> = (0..s.len()).map(|i| s.get(i).unwrap()[0]).collect();
                assert_eq!(all, d.iter().copied().collect::<Vec<_>>());
                snaps.push((s.clone(), all));
            }
        }
        // Снимки остались как были.
        for (snap, want) in &snaps {
            let got: Vec<u64> = (0..snap.len()).map(|i| snap.get(i).unwrap()[0]).collect();
            assert_eq!(&got, want);
        }
        assert!(max_levels >= 2, "дерево вырастало больше листа");
    }

    #[test]
    fn spine_changes_after_a_clone_copy_only_the_path() {
        let chunk = |i: u64| -> Arc<[u64]> { Arc::from([i].as_slice()) };
        let mut s: Spine<Arc<[u64]>> = Spine::default();
        // Два уровня: 128·40 кусков.
        let n = (FAN * 40) as u64;
        for i in 0..n {
            s.push_back(chunk(i));
        }
        assert_eq!(s.levels, 2);
        let snap = s.clone();
        assert!(s.same_root(&snap), "клон — одна ссылка");
        s.push_back(chunk(n));
        let (total, shared) = s.node_sharing(&snap);
        assert!(total - shared <= s.levels as usize, "{total} / {shared}");
        let snap = s.clone();
        s.drain_front(FAN * 3 + 5);
        let (total, shared) = s.node_sharing(&snap);
        assert!(
            total - shared <= s.levels as usize,
            "срез начала: {total} / {shared}"
        );
        assert_eq!(s.get(0).map(|a| a[0]), Some((FAN * 3 + 5) as u64));
        let snap = s.clone();
        *s.get_mut(FAN * 20).unwrap() = chunk(u64::MAX);
        let (total, shared) = s.node_sharing(&snap);
        assert!(
            total - shared <= s.levels as usize,
            "изменение: {total} / {shared}"
        );
        assert_eq!(
            snap.get(FAN * 20).map(|a| a[0]),
            Some((FAN * 23 + 5) as u64)
        );
        // Рост высоты после клона: старое дерево — поддерево нового.
        let snap = s.clone();
        for i in 0..(FAN * FAN) as u64 {
            s.push_back(chunk(i));
        }
        assert_eq!(s.levels, 3);
        assert_eq!(snap.len() + FAN * FAN, s.len());
        assert_eq!(snap.get(0).map(|a| a[0]), s.get(0).map(|a| a[0]));
    }
}
#[cfg(test)]
mod read_cost {
    use super::*;

    /// Замер: чтение по индексу через очередь кусков против плоской
    /// `VecDeque` (как было до персистентной очереди).
    #[test]
    #[ignore = "замер: release, --ignored --nocapture"]
    fn random_get_vs_flat_deque() {
        use std::collections::VecDeque;
        use std::time::Instant;
        for n in [30_000usize, 1_000_000, 10_000_000] {
            let c: ChunkedVec<u64> = (0..n as u64).collect();
            // Как прежний `ChunkedVec::get`: очередь под `Arc`, те же проверки.
            let flat: Arc<VecDeque<Arc<[u64]>>> = Arc::new(
                (0..c.chunks.len())
                    .map(|i| Arc::clone(c.chunks.get(i).unwrap()))
                    .collect(),
            );
            let (head, len) = (std::hint::black_box(0usize), c.len());
            let old_get = |index: usize| -> Option<&u64> {
                if index >= len {
                    return None;
                }
                let p = head + index;
                let chunks = &*flat;
                let ch = p >> CHUNK_BITS;
                if ch < chunks.len() {
                    return chunks[ch].get(p & MASK);
                }
                None
            };
            let idx: Vec<usize> = (0..1_000_000u64)
                .map(|i| {
                    (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) as usize
                        % (c.chunks.len() * CHUNK)
                })
                .collect();
            for _ in 0..3 {
                let t = Instant::now();
                let mut s = 0u64;
                for &i in &idx {
                    s = s.wrapping_add(*c.get(i).unwrap());
                }
                let a = t.elapsed();
                let t = Instant::now();
                let mut z = 0u64;
                for &i in &idx {
                    z = z.wrapping_add(*old_get(i).unwrap());
                }
                let b = t.elapsed();
                assert_eq!(s, z);
                println!(
                    "n={n} уровней={}: очередь {:.2} нс, плоская {:.2} нс",
                    c.chunks.levels,
                    a.as_nanos() as f64 / idx.len() as f64,
                    b.as_nanos() as f64 / idx.len() as f64
                );
            }
        }
    }

    /// Двоичный поиск ([`ChunkSlice::partition_point`], курсор с листом
    /// очереди) против того же поиска по плоской `VecDeque` кусков (как
    /// до персистентной очереди) — в одном процессе, вперемежку.
    #[test]
    #[ignore = "замер: release, --ignored --nocapture"]
    fn partition_point_vs_flat_deque() {
        use std::collections::VecDeque;
        use std::time::Instant;
        for n in [1_000_000usize, 10_000_000] {
            let c: ChunkedVec<[u64; 4]> = (0..n as u64).map(|i| [i * 3, 0, 0, 0]).collect();
            let flat: Arc<VecDeque<Arc<[[u64; 4]]>>> = Arc::new(
                (0..c.chunks.len())
                    .map(|i| Arc::clone(c.chunks.get(i).unwrap()))
                    .collect(),
            );
            let len = c.chunks.len() * CHUNK;
            let old_pp = |t: u64| -> usize {
                let (mut lo, mut hi) = (0usize, len);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let chunks = &*flat;
                    match chunks
                        .get(mid >> CHUNK_BITS)
                        .and_then(|ch| ch.get(mid & MASK))
                    {
                        Some(v) if v[0] < t => lo = mid + 1,
                        _ => hi = mid,
                    }
                }
                lo
            };
            let s = c.view().slice(0..len);
            let targets: Vec<u64> = (0..200_000u64)
                .map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20) % (3 * len as u64))
                .collect();
            for _ in 0..3 {
                let t0 = Instant::now();
                let a: usize = targets
                    .iter()
                    .map(|&t| s.partition_point(|v| v[0] < t))
                    .sum();
                let ta = t0.elapsed();
                let t0 = Instant::now();
                let b: usize = targets.iter().map(|&t| old_pp(t)).sum();
                let tb = t0.elapsed();
                assert_eq!(a, b);
                println!(
                    "n={n}: очередь {:.1} нс, плоская {:.1} нс",
                    ta.as_nanos() as f64 / targets.len() as f64,
                    tb.as_nanos() as f64 / targets.len() as f64
                );
            }
        }
    }
}
