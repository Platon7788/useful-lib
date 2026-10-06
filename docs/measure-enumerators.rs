use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

struct Count;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
// SAFETY: обёртка делегирует неизменённые layout и указатели System;
// счётчик не выделяет память и не изменяет протокол выделения.
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: вызывающий код обеспечивает корректный layout; он передаётся без изменений.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: вызывающий код передаёт живой блок System и исходный layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: валидность блока, layout и нового размера обеспечивает вызывающий код.
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Count = Count;

fn measure(name: &str, mut tick: impl FnMut()) {
    for _ in 0..30 {
        tick();
    }
    let mut micros = Vec::with_capacity(120);
    let mut allocations = Vec::with_capacity(120);
    for _ in 0..120 {
        ALLOCS.store(0, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Relaxed);
        let start = Instant::now();
        tick();
        let elapsed = start.elapsed().as_micros();
        ENABLED.store(false, Ordering::Relaxed);
        micros.push(elapsed);
        allocations.push(ALLOCS.load(Ordering::Relaxed));
    }
    micros.sort_unstable();
    allocations.sort_unstable();
    println!(
        "{name}: median_us={} p95_us={} min_allocs={} median_allocs={} p95_allocs={}",
        micros[60], micros[114], allocations[0], allocations[60], allocations[114]
    );
}
fn main() {
    let mut process = proc_enum::ProcessEnumerator::new();
    let mut p = proc_enum::ProcessDelta::default();
    measure("process delta_into", || {
        process.enumerate_delta_into(&mut p).unwrap()
    });
    let mut drivers = drv_enum::DriverEnumerator::new();
    let mut d = drv_enum::DriverDelta::default();
    measure("driver delta_into", || {
        drivers.enumerate_delta_into(&mut d).unwrap()
    });
}
