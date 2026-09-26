//! Массивы атомиков таблицы стеков, выделенные **обнулёнными у ОС**
//! (`System::alloc_zeroed`): десятки мегабайт таблицы не пишутся нулями
//! при заведении — большие блоки кучи ОС отдаёт свежими страницами,
//! которые и так нулевые, и физическая страница появляется при первом
//! обращении (таблица растёт — растёт и рабочий набор). Прежнее
//! заполнение `(0..n).map(|_| AtomicU64::new(0))` трогало все страницы:
//! ≈ 19 МиБ рабочего набора и ≈ 4 мс на первом потоке (аудит 5b).
//!
//! Выделение — у `System`, мимо глобального аллокатора программы: чужой
//! аллокатор мог бы реализовать `alloc_zeroed` записью нулей (так делает
//! реализация по умолчанию `GlobalAlloc`), а хук учёта памяти — посчитать
//! таблицу профайлера выделением программы. Под `--cfg loom` — обычный
//! `Box` (атомики модели не допускают нулевых байт как значения).

#[cfg(not(loom))]
pub(crate) use imp::Zeroed;

/// Под loom — обычный срез атомиков модели.
#[cfg(loom)]
pub(crate) type Zeroed<T> = Box<[T]>;

#[cfg(not(loom))]
mod imp {
    use std::alloc::{GlobalAlloc, Layout, System, handle_alloc_error};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU32, AtomicU64};

    /// Тип, у которого все нулевые байты — корректное значение, равное
    /// `new(0)`.
    ///
    /// # Safety
    ///
    /// Реализовать только для типов, чья раскладка — целое, и нулевые
    /// байты — значение 0.
    pub(crate) unsafe trait ZeroValid: Sized {}

    // SAFETY: `AtomicU64` — та же раскладка в памяти, что у `u64`
    // (документация `std`), нулевые байты — `AtomicU64::new(0)`.
    unsafe impl ZeroValid for AtomicU64 {}
    // SAFETY: как выше, `AtomicU32` — раскладка `u32`.
    unsafe impl ZeroValid for AtomicU32 {}

    /// Срез атомиков длины `len`, выделенный обнулённым у `System`.
    pub(crate) struct Zeroed<T: ZeroValid> {
        ptr: NonNull<T>,
        len: usize,
    }

    // SAFETY: владеет своими элементами, как `Box<[T]>`: передаётся между
    // потоками и делится ими так же, как атомики `T` (`Send + Sync`).
    unsafe impl<T: ZeroValid + Send + Sync> Send for Zeroed<T> {}
    // SAFETY: см. `Send` — общий доступ даёт только `&[T]` атомиков.
    unsafe impl<T: ZeroValid + Send + Sync> Sync for Zeroed<T> {}

    impl<T: ZeroValid> Zeroed<T> {
        /// `len` элементов со значением 0.
        ///
        /// # Panics
        ///
        /// Размер больше `isize::MAX` (не бывает: таблица — десятки МиБ).
        pub(crate) fn new(len: usize) -> Self {
            let layout = Layout::array::<T>(len).expect("размер таблицы");
            if layout.size() == 0 {
                return Self {
                    ptr: NonNull::dangling(),
                    len,
                };
            }
            // SAFETY: размер раскладки ненулевой (проверено выше).
            let raw = unsafe { System.alloc_zeroed(layout) };
            let Some(ptr) = NonNull::new(raw.cast::<T>()) else {
                handle_alloc_error(layout)
            };
            Self { ptr, len }
        }

        fn layout(&self) -> Layout {
            Layout::array::<T>(self.len).expect("размер таблицы")
        }
    }

    impl<T: ZeroValid> std::ops::Deref for Zeroed<T> {
        type Target = [T];

        fn deref(&self) -> &[T] {
            // SAFETY: `ptr` — `len` элементов, выделенных `new` (или
            // висячий корректно выровненный указатель при нулевом
            // размере); все байты нулевые или записаны через атомики —
            // корректные значения `T` (`ZeroValid`); живут, пока жив
            // `self`.
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
    }

    impl<T: ZeroValid> Drop for Zeroed<T> {
        fn drop(&mut self) {
            let layout = self.layout();
            if layout.size() == 0 {
                return;
            }
            // SAFETY: блок выделен `System.alloc_zeroed` с этой же
            // раскладкой и освобождается один раз; атомики не требуют
            // деструктора.
            unsafe { System.dealloc(self.ptr.as_ptr().cast::<u8>(), layout) };
        }
    }
}
