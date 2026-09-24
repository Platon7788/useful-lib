//! Текстовые таблицы и форматирование чисел.

use std::fmt::Write as _;

pub(crate) use prof_core::analysis::fmt_ns;

/// Таблица: первая колонка — по левому краю, остальные — по правому
/// (числа), кроме отмеченных текстовыми.
pub(crate) struct Table {
    headers: Vec<&'static str>,
    left: Vec<bool>,
    rows: Vec<Vec<String>>,
}

impl Table {
    /// Таблица с заголовками; колонки из `left` выравниваются влево.
    pub(crate) fn new(headers: &[&'static str], left: &[usize]) -> Self {
        let mut l = vec![false; headers.len()];
        l[0] = true;
        for &i in left {
            l[i] = true;
        }
        Self {
            headers: headers.to_vec(),
            left: l,
            rows: Vec::new(),
        }
    }

    pub(crate) fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Вывести с отступом `indent` пробелов.
    pub(crate) fn render(&self, out: &mut String, indent: usize) {
        let n = self.headers.len();
        let mut width: Vec<usize> = self.headers.iter().map(|h| h.chars().count()).collect();
        for r in &self.rows {
            for (i, c) in r.iter().enumerate().take(n) {
                width[i] = width[i].max(c.chars().count());
            }
        }
        let pad = " ".repeat(indent);
        let line = |out: &mut String, cells: &[String]| {
            out.push_str(&pad);
            let mut s = String::new();
            for (i, (&w, &left)) in width.iter().zip(&self.left).enumerate() {
                let c = cells.get(i).map_or("", String::as_str);
                if i > 0 {
                    s.push_str("  ");
                }
                let fill = w.saturating_sub(c.chars().count());
                if left {
                    s.push_str(c);
                    s.push_str(&" ".repeat(fill));
                } else {
                    s.push_str(&" ".repeat(fill));
                    s.push_str(c);
                }
            }
            out.push_str(s.trim_end());
            out.push('\n');
        };
        let headers: Vec<String> = self.headers.iter().map(|h| (*h).to_owned()).collect();
        line(out, &headers);
        for r in &self.rows {
            line(out, r);
        }
    }
}

/// Доля в процентах: `12.3 %`; малые доли — с тремя знаками (`0.029 %`).
pub(crate) fn pct(fraction: f64) -> String {
    if fraction != 0.0 && fraction.abs() < 0.01 {
        format!("{:.3} %", fraction * 100.0)
    } else {
        format!("{:.1} %", fraction * 100.0)
    }
}

/// Момент от начала захвата: `1.234 s`.
pub(crate) fn at(ns: u64, start: u64) -> String {
    format!("{:.3} s", ns.saturating_sub(start) as f64 / 1e9)
}

/// Длительность со знаком: `+1.20 ms`.
pub(crate) fn signed_ns(v: f64) -> String {
    if v > 0.0 {
        format!("+{}", fmt_ns(v))
    } else {
        fmt_ns(v)
    }
}

/// Размер для людей: `1.23 MiB`.
pub(crate) fn bytes(n: u64) -> String {
    let n = n as f64;
    if n < 1024.0 {
        format!("{n:.0} B")
    } else if n < 1024.0 * 1024.0 {
        format!("{:.1} KiB", n / 1024.0)
    } else {
        format!("{:.2} MiB", n / (1024.0 * 1024.0))
    }
}

/// Строка «ключ  значение» с выравниванием ключа.
pub(crate) fn kv(out: &mut String, key: &str, value: impl std::fmt::Display) {
    let _ = writeln!(out, "{key:<11}{value}");
}

/// Горизонтальная полоса гистограммы шириной до `max` символов.
pub(crate) fn bar(count: u64, peak: u64, max: usize) -> String {
    if peak == 0 {
        return String::new();
    }
    let n = ((count as f64 / peak as f64) * max as f64).ceil() as usize;
    "#".repeat(n.clamp(usize::from(count > 0), max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_aligns_columns() {
        let mut t = Table::new(&["name", "count"], &[]);
        t.row(vec!["a".into(), "1".into()]);
        t.row(vec!["long".into(), "1000".into()]);
        let mut s = String::new();
        t.render(&mut s, 2);
        assert_eq!(s, "  name  count\n  a         1\n  long   1000\n");
        assert!(!t.is_empty());
    }

    #[test]
    fn helpers() {
        assert_eq!(pct(0.1234), "12.3 %");
        assert_eq!(pct(0.00029), "0.029 %");
        assert_eq!(pct(0.0), "0.0 %");
        assert_eq!(at(1_500_000_000, 500_000_000), "1.000 s");
        assert_eq!(signed_ns(1500.0), "+1.50 us");
        assert_eq!(signed_ns(-1500.0), "-1.50 us");
        assert_eq!(bytes(2048), "2.0 KiB");
        assert_eq!(bar(5, 10, 10), "#####");
        assert_eq!(bar(1, 1000, 10), "#");
        assert_eq!(bar(0, 10, 10), "");
    }
}
