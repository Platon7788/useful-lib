//! Ячейка «своё или общее со снимком» для частей истории, которые приём
//! меняет на каждой зоне (дорожка потока, накопитель колсайта).
//!
//! `Arc::make_mut` на каждое изменение — атомарная проверка счётчика
//! (≈ 5–10 нс) на горячем пути приёма. Здесь проверка — одна на
//! публикацию: [`CowCell::share`] (из [`super::Capture::snapshot`])
//! переводит часть в общую (`Arc`) без копии, первое изменение после —
//! обратно в свою (копия, только если снимок ещё жив), а дальше приём
//! пишет в свою часть напрямую, без атомарных операций. Часть, которую
//! приём с публикации не трогал, остаётся общей: следующий снимок её не
//! копирует вовсе.

use std::ops::Deref;
use std::sync::Arc;

/// Своя (изменяемая напрямую) или общая со снимками часть истории.
#[derive(Debug)]
pub(crate) enum CowCell<T> {
    /// Своя: приём пишет без проверок.
    Own(T),
    /// Общая со снимками: изменение сначала делает её своей.
    Shared(Arc<T>),
}

impl<T: Default> Default for CowCell<T> {
    fn default() -> Self {
        Self::Own(T::default())
    }
}

impl<T> Deref for CowCell<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        match self {
            Self::Own(t) => t,
            Self::Shared(a) => a,
        }
    }
}

impl<T: Clone> Clone for CowCell<T> {
    /// Клон своей части — копия в общую (клон клона уже бесплатен);
    /// общей — ссылка.
    fn clone(&self) -> Self {
        match self {
            Self::Own(t) => Self::Shared(Arc::new(t.clone())),
            Self::Shared(a) => Self::Shared(Arc::clone(a)),
        }
    }
}

impl<T: Clone + Default> CowCell<T> {
    /// На запись: общая часть становится своей (копия — только если её
    /// ещё держит снимок).
    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut T {
        if matches!(self, Self::Shared(_)) {
            self.unshare();
        }
        match self {
            Self::Own(t) => t,
            // Не бывает: `unshare` оставляет своей.
            Self::Shared(a) => Arc::make_mut(a),
        }
    }

    #[cold]
    #[inline(never)]
    fn unshare(&mut self) {
        if let Self::Shared(a) = std::mem::replace(self, Self::Own(T::default())) {
            *self = Self::Own(Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone()));
        }
    }

    /// Сделать общей без копии (перед снимком).
    pub(crate) fn share(&mut self) {
        if let Self::Own(t) = self {
            let t = std::mem::take(t);
            *self = Self::Shared(Arc::new(t));
        }
    }

    /// Общая с `other` (тот же `Arc`) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Shared(a), Self::Shared(b)) if Arc::ptr_eq(a, b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_then_write_copies_only_while_a_snapshot_lives() {
        let mut c = CowCell::Own(vec![1, 2, 3]);
        c.share();
        let snap = c.clone();
        assert!(c.same_as(&snap), "снимок — та же часть");
        c.get_mut().push(4);
        assert_eq!(*snap, [1, 2, 3], "снимок не изменился");
        assert!(matches!(c, CowCell::Own(_)));
        // Снимка нет — своя без копии.
        c.share();
        let p = c.as_ptr();
        c.get_mut().push(5);
        assert_eq!(c.as_ptr(), p);
        assert_eq!(*c, [1, 2, 3, 4, 5]);
    }
}
