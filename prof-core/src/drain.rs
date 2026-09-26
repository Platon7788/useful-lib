//! Параллельный слив (SPEC §4.2, «Параллельный слив»): пул рабочих потоков
//! коллектора, перекодирующих кольца потоков одновременно.
//!
//! Кольца потоков независимы: у каждого свой читатель и свой
//! перекодировщик, нумерация блоков (`seq`) — своя. Слив раздаёт кольца
//! пулу целиком (кольцо — неделимая единица работы, порядок блоков внутри
//! потока тот же), каждое пишет блоки в свой выход, а поток слива затем
//! собирает выходы в снимок **в прежнем порядке колец** — слив побайтно тот
//! же, что у последовательного.
//!
//! Событийно: рабочие потоки ждут работы на условной переменной без
//! таймаута; будит их только слив, в котором есть что делить (в простое
//! коллектор спит, и они тоже). Поток слива работает наравне с рабочими:
//! если те не проснулись (заняты, остановлены), он доделает всё сам —
//! правильность от них не зависит.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Пул рабочих потоков: выполняет `run` над элементами пачки.
pub(crate) struct Pool<T> {
    state: Mutex<State<T>>,
    /// Рабочие ждут работы.
    work: Condvar,
    /// Поток слива ждёт конца пачки.
    done: Condvar,
    run: fn(&mut T),
}

struct State<T> {
    /// Ещё не взятые элементы: `pop` берёт самый тяжёлый.
    queue: Vec<(usize, T)>,
    /// Готовые (с исходными номерами).
    finished: Vec<(usize, T)>,
    /// Элементов пачки не готово (в очереди и в работе).
    outstanding: usize,
    /// Рабочих, ждущих работы.
    idle: usize,
    stop: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Владелец пула: при `drop` рабочие потоки выходят (дождавшись своей
/// текущей работы).
pub(crate) struct PoolHandle<T> {
    pool: Arc<Pool<T>>,
    helpers: usize,
}

impl<T> std::fmt::Debug for PoolHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolHandle")
            .field("helpers", &self.helpers)
            .finish()
    }
}

impl<T: Send + 'static> PoolHandle<T> {
    /// Запустить `helpers` рабочих потоков (`spawn` создаёт поток с
    /// номером и телом). Потоки, которые не создались, просто не помогают.
    pub(crate) fn start(
        helpers: usize,
        run: fn(&mut T),
        mut spawn: impl FnMut(usize, Box<dyn FnOnce() + Send>) -> Option<JoinHandle<()>>,
    ) -> (Self, Vec<JoinHandle<()>>) {
        let pool = Arc::new(Pool {
            state: Mutex::new(State {
                queue: Vec::new(),
                finished: Vec::new(),
                outstanding: 0,
                idle: 0,
                stop: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            run,
        });
        let handles: Vec<_> = (0..helpers)
            .filter_map(|i| {
                let pool = Arc::clone(&pool);
                spawn(i + 1, Box::new(move || helper_loop(&pool)))
            })
            .collect();
        let helpers = handles.len();
        (Self { pool, helpers }, handles)
    }

    /// Рабочих потоков.
    pub(crate) fn helpers(&self) -> usize {
        self.helpers
    }

    /// Это пул остановки `stop`.
    pub(crate) fn is(&self, stop: &PoolStop<T>) -> bool {
        Arc::ptr_eq(&self.pool, &stop.0)
    }

    /// Остановка пула для того, кто им не владеет (поток коллектора).
    pub(crate) fn stopper(&self) -> PoolStop<T> {
        PoolStop(Arc::clone(&self.pool))
    }

    /// Выполнить `run` над каждым элементом `items`, разбудив не больше
    /// `wake` рабочих; текущий поток работает сам. Элементы возвращаются в
    /// `items` в исходном порядке. `weight` — оценка работы: тяжёлые
    /// берутся первыми (длинное кольцо не остаётся на конец пачки).
    pub(crate) fn run_all(&self, items: &mut Vec<T>, weight: impl Fn(&T) -> usize, wake: usize) {
        let pool = &*self.pool;
        let n = items.len();
        let mut queue: Vec<(usize, T)> = items.drain(..).enumerate().collect();
        // `pop` — с конца: тяжёлые в конец.
        queue.sort_by_key(|(_, item)| weight(item));
        let mut st = lock(&pool.state);
        debug_assert_eq!(st.outstanding, 0, "пачки не перекрываются");
        st.queue = queue;
        st.finished.clear();
        st.outstanding = n;
        let wake = wake.min(st.idle).min(n.saturating_sub(1));
        drop(st);
        for _ in 0..wake {
            pool.work.notify_one();
        }
        let mut st = lock(&pool.state);
        loop {
            if let Some((i, mut item)) = st.queue.pop() {
                drop(st);
                (pool.run)(&mut item);
                st = lock(&pool.state);
                st.finished.push((i, item));
                st.outstanding -= 1;
                continue;
            }
            if st.outstanding == 0 {
                break;
            }
            st = pool.done.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        let mut finished = std::mem::take(&mut st.finished);
        drop(st);
        finished.sort_unstable_by_key(|(i, _)| *i);
        items.extend(finished.into_iter().map(|(_, item)| item));
    }
}

impl<T> Drop for PoolHandle<T> {
    fn drop(&mut self) {
        stop(&self.pool);
    }
}

/// Остановка пула без владения им.
pub(crate) struct PoolStop<T>(Arc<Pool<T>>);

impl<T> PoolStop<T> {
    /// Остановить рабочих: они доделают взятое и выйдут; пачки дальше
    /// выполняет поток слива сам.
    pub(crate) fn stop(&self) {
        stop(&self.0);
    }
}

fn stop<T>(pool: &Pool<T>) {
    lock(&pool.state).stop = true;
    pool.work.notify_all();
}

/// Элемент, взятый рабочим: если `run` паникует, пачка всё равно
/// кончается (поток слива не ждёт вечно; элемент теряется — это ошибка
/// перекодировщика, а не штатный путь).
struct Taken<'p, T> {
    pool: &'p Pool<T>,
    armed: bool,
}

impl<T> Drop for Taken<'_, T> {
    fn drop(&mut self) {
        if self.armed {
            let mut st = lock(&self.pool.state);
            st.outstanding -= 1;
            if st.outstanding == 0 {
                self.pool.done.notify_all();
            }
        }
    }
}

fn helper_loop<T>(pool: &Pool<T>) {
    let mut st = lock(&pool.state);
    loop {
        if let Some((i, mut item)) = st.queue.pop() {
            drop(st);
            let mut taken = Taken { pool, armed: true };
            (pool.run)(&mut item);
            taken.armed = false;
            st = lock(&pool.state);
            st.finished.push((i, item));
            st.outstanding -= 1;
            if st.outstanding == 0 {
                pool.done.notify_all();
            }
            continue;
        }
        if st.stop {
            return;
        }
        // Работы нет — ждать без таймаута (простой — ноль пробуждений).
        st.idle += 1;
        st = pool.work.wait(st).unwrap_or_else(PoisonError::into_inner);
        st.idle -= 1;
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn spawn(_: usize, body: Box<dyn FnOnce() + Send>) -> Option<JoinHandle<()>> {
        std::thread::Builder::new().spawn(body).ok()
    }

    #[test]
    fn keeps_order_and_runs_every_item() {
        let (pool, handles) = PoolHandle::<(u64, u64)>::start(3, |x| x.1 = x.0 * 2, spawn);
        assert_eq!(pool.helpers(), 3);
        for round in 0..200u64 {
            let mut items: Vec<(u64, u64)> = (0..17).map(|i| (i + round, 0)).collect();
            pool.run_all(&mut items, |x| (x.0 % 5) as usize, 3);
            for (i, x) in items.iter().enumerate() {
                assert_eq!(x.0, i as u64 + round, "порядок");
                assert_eq!(x.1, x.0 * 2, "выполнен");
            }
        }
        drop(pool);
        for h in handles {
            h.join().expect("рабочий вышел");
        }
    }

    #[test]
    fn works_without_helpers() {
        let (pool, handles) = PoolHandle::<u32>::start(2, |x| *x += 1, spawn);
        pool.stopper().stop();
        for h in handles {
            h.join().expect("рабочий вышел");
        }
        let mut items = vec![1, 2, 3];
        pool.run_all(&mut items, |_| 0, 2);
        assert_eq!(items, [2, 3, 4]);
    }
}
