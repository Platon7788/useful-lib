//! Анализ блокировок (SPEC §5.5): ожидания, удержания, держатели, горячие
//! места захвата — по экземплярам или по имени (колсайту создания).

use crate::capture::{Capture, LockHold, LockKey, LockWaitSpan, OPEN, TimeRange};
use crate::location::LocationId;

/// Сводка блокировки за окно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockSummary {
    /// Экземпляр (при группировке по имени — `instance = 0`).
    pub key: LockKey,
    /// Экземпляров в сводке (1 — по экземплярам).
    pub instances: u32,
    /// Захватов (удержаний, начавшихся в окне).
    pub acquisitions: u64,
    /// Из них разделяемых (`RwLock::read`).
    pub shared_acquisitions: u64,
    /// Ожиданий (захватов с конкуренцией).
    pub contended: u64,
    /// Суммарное ожидание, нс.
    pub wait_total_ns: u64,
    /// Самое долгое ожидание, нс.
    pub wait_max_ns: u64,
    /// Суммарное удержание, нс.
    pub hold_total_ns: u64,
    /// Самое долгое удержание, нс.
    pub hold_max_ns: u64,
    /// Самое долгое ожидание (кто ждал, где, кто держал).
    pub worst_wait: Option<LockWaitSpan>,
    /// Самое долгое удержание.
    pub longest_hold: Option<LockHold>,
    /// Места захвата с ожиданием: `(колсайт, ожиданий, суммарно нс)`, по
    /// убыванию суммы.
    pub sites: Vec<(LocationId, u64, u64)>,
    /// Ждавшие потоки: `(поток, суммарно нс)`, по убыванию.
    pub waiters: Vec<(u32, u64)>,
    /// Потоки-держатели, из-за которых ждали: `(поток, суммарно нс
    /// чужого ожидания)`, по убыванию.
    pub blockers: Vec<(u32, u64)>,
}

impl LockSummary {
    fn new(key: LockKey) -> Self {
        Self {
            key,
            instances: 0,
            acquisitions: 0,
            shared_acquisitions: 0,
            contended: 0,
            wait_total_ns: 0,
            wait_max_ns: 0,
            hold_total_ns: 0,
            hold_max_ns: 0,
            worst_wait: None,
            longest_hold: None,
            sites: Vec::new(),
            waiters: Vec::new(),
            blockers: Vec::new(),
        }
    }

    /// Доля конкурентных захватов.
    #[must_use]
    pub fn contention_ratio(&self) -> f64 {
        if self.acquisitions == 0 {
            0.0
        } else {
            self.contended as f64 / self.acquisitions as f64
        }
    }
}

fn add<K: PartialEq>(list: &mut Vec<(K, u64)>, k: K, v: u64) {
    match list.iter_mut().find(|e| e.0 == k) {
        Some(e) => e.1 += v,
        None => list.push((k, v)),
    }
}

/// Сводки блокировок за окно `range` (ожидание и удержание — пересечение
/// с окном; открытые удержания — до конца истории), по убыванию
/// суммарного ожидания. `by_name` — сложить экземпляры одного колсайта.
#[must_use]
pub fn lock_report(capture: &Capture, range: TimeRange, by_name: bool) -> Vec<LockSummary> {
    let now = capture.end_ns();
    let clip = |a: u64, b: u64| -> u64 {
        let (a, b) = (a.max(range.start_ns), b.min(range.end_ns));
        b.saturating_sub(a)
    };
    let mut out: Vec<LockSummary> = Vec::new();
    for track in capture.locks() {
        let mut key = track.key();
        if by_name {
            key.instance = 0;
        }
        let idx = match out.iter().position(|s| s.key == key) {
            Some(i) => i,
            None => {
                out.push(LockSummary::new(key));
                out.len() - 1
            }
        };
        let s = &mut out[idx];
        s.instances += 1;
        for h in track.holds() {
            let end = if h.end_ns == OPEN { now } else { h.end_ns };
            if end < range.start_ns || h.start_ns >= range.end_ns {
                continue;
            }
            if range.contains(h.start_ns) {
                s.acquisitions += 1;
                s.shared_acquisitions += u64::from(h.shared);
            }
            let held = clip(h.start_ns, end);
            s.hold_total_ns += held;
            let whole = h.duration_or(now);
            if whole > s.hold_max_ns {
                s.hold_max_ns = whole;
                s.longest_hold = Some(*h);
            }
        }
        let mut sites: Vec<(LocationId, (u64, u64))> = Vec::new();
        for w in track.waits() {
            if w.end_ns < range.start_ns || w.start_ns >= range.end_ns {
                continue;
            }
            let waited = clip(w.start_ns, w.end_ns);
            s.contended += 1;
            s.wait_total_ns += waited;
            if w.duration() > s.wait_max_ns {
                s.wait_max_ns = w.duration();
                s.worst_wait = Some(*w);
            }
            add(&mut s.waiters, w.thread_id, waited);
            if let Some(h) = w.holder {
                add(&mut s.blockers, h, waited);
            }
            if let Some(site) = w.site {
                match sites.iter_mut().find(|e| e.0 == site) {
                    Some(e) => {
                        e.1.0 += 1;
                        e.1.1 += waited;
                    }
                    None => sites.push((site, (1, waited))),
                }
            }
        }
        for (site, (n, ns)) in sites {
            match s.sites.iter_mut().find(|e| e.0 == site) {
                Some(e) => {
                    e.1 += n;
                    e.2 += ns;
                }
                None => s.sites.push((site, n, ns)),
            }
        }
    }
    for s in &mut out {
        s.sites.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        s.waiters.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        s.blockers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    }
    out.retain(|s| s.acquisitions > 0 || s.contended > 0 || s.hold_total_ns > 0);
    out.sort_by(|a, b| {
        b.wait_total_ns
            .cmp(&a.wait_total_ns)
            .then(b.hold_total_ns.cmp(&a.hold_total_ns))
            .then(a.key.cmp(&b.key))
    });
    out
}
