// Подопытная программа фаззинга PDB (`tests/fuzz_pdb.rs`): тест собирает
// её `rustc` с отладочной информацией в свой каталог — маленький exe и PDB
// (~1 МБ) с несколькими единицами компиляции, встраиванием и замыканиями.
// Не часть крейта.

use std::collections::BTreeMap;
use std::hint::black_box;

#[inline(always)]
fn mix(a: u64, b: u64) -> u64 {
    a.rotate_left(7) ^ b.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

#[inline(never)]
fn checksum(data: &[u8]) -> u64 {
    data.iter().fold(0, |acc, &b| mix(acc, u64::from(b)))
}

trait Shape {
    fn area(&self) -> f64;
}

struct Rect(f64, f64);
struct Circle(f64);

impl Shape for Rect {
    #[inline(never)]
    fn area(&self) -> f64 {
        self.0 * self.1
    }
}

impl Shape for Circle {
    #[inline(never)]
    fn area(&self) -> f64 {
        std::f64::consts::PI * self.0 * self.0
    }
}

#[inline(never)]
fn total_area(shapes: &[Box<dyn Shape>]) -> f64 {
    shapes.iter().map(|s| s.area()).sum()
}

#[inline(never)]
fn histogram(words: &[&str]) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for w in words {
        *m.entry((*w).to_owned()).or_insert(0) += 1;
    }
    m
}

#[inline(never)]
fn generic_sum<T: Copy + Into<u64>>(v: &[T]) -> u64 {
    v.iter().map(|&x| x.into()).sum()
}

mod nested {
    pub mod deeper {
        #[inline(never)]
        pub fn fib(n: u32) -> u64 {
            if n < 2 {
                u64::from(n)
            } else {
                fib(n - 1) + fib(n - 2)
            }
        }
    }
}

fn main() {
    let data: Vec<u8> = (0..=255).collect();
    let shapes: Vec<Box<dyn Shape>> = vec![Box::new(Rect(2.0, 3.0)), Box::new(Circle(1.5))];
    let words = ["a", "b", "a", "c"];
    let h = histogram(black_box(&words));
    let s = generic_sum(black_box(&[1u8, 2, 3])) + generic_sum(black_box(&[4u32, 5]));
    let text = format!(
        "{} {} {} {} {}",
        checksum(black_box(&data)),
        total_area(black_box(&shapes)),
        h.len(),
        s,
        nested::deeper::fib(black_box(10))
    );
    println!("{}", black_box(text).len());
}
