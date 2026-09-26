//! Захват стека: своя раскрутка против `RtlCaptureStackBackTrace`, захват
//! с дедупликацией в таблице процесса (установившийся режим — стек уже в
//! таблице), глубины 12 и 32. Замер — на глубине 40 собственных кадров
//! (стек заведомо глубже захватываемого).
//!
//! ```text
//! cargo bench -p prof-stack --bench capture
//! ```

use std::hint::black_box;

use divan::Bencher;

fn main() {
    divan::main();
}

/// Вызвать `f` на глубине `n` собственных кадров.
#[inline(never)]
fn nest(n: u32, f: &mut dyn FnMut()) {
    if n == 0 {
        f();
    } else {
        nest(black_box(n - 1), f);
    }
    black_box(n);
}

/// Замер `body` на глубине 40 кадров.
fn deep(b: Bencher<'_, '_>, mut body: impl FnMut()) {
    let mut b = Some(b);
    nest(40, &mut || {
        if let Some(b) = b.take() {
            b.bench_local(&mut body);
        }
    });
}

#[divan::bench(args = [12, 32])]
fn fast_unwind(b: Bencher<'_, '_>, depth: usize) {
    let mut buf = [0u64; 64];
    deep(b, || {
        black_box(prof_stack::capture(0, black_box(&mut buf[..depth])));
    });
}

#[divan::bench(args = [12, 32])]
fn os_unwind(b: Bencher<'_, '_>, depth: usize) {
    let mut buf = [0u64; 64];
    deep(b, || {
        black_box(prof_stack::capture_os(0, black_box(&mut buf[..depth])));
    });
}

#[divan::bench(args = [12, 32])]
fn capture_and_intern(b: Bencher<'_, '_>, depth: usize) {
    let table = prof_stack::table();
    let mut buf = [0u64; 64];
    deep(b, || {
        let n = prof_stack::capture(0, &mut buf[..depth]);
        black_box(table.intern(black_box(&buf[..n])));
    });
}
