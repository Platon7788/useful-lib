//! Быстрая раскрутка стека (кэш рецептов, `src/unwind.rs`) против
//! эталона `RtlCaptureStackBackTrace`: кадр в кадр на цепочках с разными
//! прологами — большие кадры (`__chkstk`, `UWOP_ALLOC_LARGE`), кадры с
//! регистром кадра (выровненные локальные — `UWOP_SET_FPREG`), замыкания,
//! `dyn`-вызовы, код `std` (итераторы), рекурсия до 60 кадров, потоки;
//! повторный захват (из кэша) — тот же результат.

#![cfg(all(windows, target_arch = "x86_64"))]

use std::hint::black_box;

use prof_alloc::__unwind::{capture_fast, capture_os};

/// Оба захвата из одной точки: адреса вызывающего совпадают только если
/// захваты сделаны из одной функции — поэтому один вызов делает оба
/// (адреса возврата в эту функцию различаются, дальше — общие).
#[inline(never)]
fn both() -> (Vec<u64>, Vec<u64>) {
    let mut fast = [0u64; 62];
    let mut os = [0u64; 62];
    let n_fast = capture_fast(&mut fast).expect("первый кадр раскрутился");
    let n_os = capture_os(&mut os);
    (fast[..n_fast].to_vec(), os[..n_os].to_vec())
}

/// Сверить: первые адреса — возвраты в `both` из двух разных мест
/// (разные), остальные — общие кадры выше `both`, кадр в кадр.
fn check(tag: &str) {
    let (fast, os) = both();
    assert!(fast.len() > 3, "{tag}: мало кадров {fast:x?}");
    assert_eq!(
        fast.len(),
        os.len(),
        "{tag}: глубина\nfast {fast:x?}\nos   {os:x?}"
    );
    assert_eq!(
        fast[1..],
        os[1..],
        "{tag}: кадры\nfast {fast:x?}\nos   {os:x?}"
    );
    // Повтор — из кэша рецептов, тот же результат (кадр 1 — возврат в
    // `check` из другого места вызова `both`).
    let (again, _) = both();
    assert_eq!(again[2..], fast[2..], "{tag}: повтор из кэша");
}

#[inline(never)]
fn plain(depth: u32) {
    if depth == 0 {
        check("plain");
    } else {
        plain(black_box(depth - 1));
    }
    black_box(depth);
}

#[inline(never)]
fn big_frame(depth: u32) {
    // > 4 КиБ локальных: пролог с `__chkstk`, `UWOP_ALLOC_LARGE`.
    let buf = [depth as u8; 70_000];
    black_box(&buf);
    if depth == 0 {
        check("big_frame");
    } else {
        big_frame(black_box(depth - 1));
    }
    black_box(&buf);
}

#[repr(align(128))]
struct Aligned(#[allow(dead_code)] [u8; 512]);

#[inline(never)]
fn aligned_frame(depth: u32) {
    // Выравнивание стека сверх 16: кадр с регистром кадра (`RBP`).
    let a = Aligned([depth as u8; 512]);
    black_box(&a);
    if depth == 0 {
        check("aligned_frame");
    } else if depth.is_multiple_of(2) {
        big_frame_then_aligned(black_box(depth - 1));
    } else {
        aligned_frame(black_box(depth - 1));
    }
    black_box(&a);
}

#[inline(never)]
fn big_frame_then_aligned(depth: u32) {
    let buf = [1u8; 9_000];
    black_box(&buf);
    aligned_frame(black_box(depth));
    black_box(&buf);
}

trait Step {
    fn go(&self, depth: u32);
}

struct Dyn;

impl Step for Dyn {
    #[inline(never)]
    fn go(&self, depth: u32) {
        if depth == 0 {
            check("dyn");
        } else {
            let next: &dyn Step = black_box(&Dyn);
            next.go(depth - 1);
        }
    }
}

#[test]
fn fast_unwinding_matches_rtl_capture_stack_back_trace() {
    for depth in [0, 1, 5, 20, 45] {
        plain(depth);
    }
    for depth in [0, 3, 12] {
        big_frame(depth);
    }
    for depth in [0, 1, 4, 9, 16] {
        aligned_frame(depth);
    }
    Dyn.go(10);
    // Замыкания и код std (итераторы) на стеке.
    (0..3).for_each(|i| {
        let f = |k: u32| plain(k);
        black_box(i);
        f(black_box(4));
    });
    // Другие потоки: у каждого свой кэш и свои границы стека.
    let threads: Vec<_> = (0..4)
        .map(|t| {
            std::thread::spawn(move || {
                aligned_frame(t * 3);
                big_frame(t);
                plain(10 + t);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}
