//! Анализ блокировок (SPEC §5.5): ожидания, удержания, держатели, горячие
//! места захвата — по экземплярам или по имени (колсайту создания).
//!
//! Определения за окно `range` (одни для всех полей):
//!
//! - **счётчики** (захваты, ожидания, места) относятся к моменту захвата:
//!   захват — удержание, начавшееся в окне; ожидание — закончившееся
//!   захватом в окне. Поэтому `contended ≤ acquisitions`;
//! - **суммы времени** — пересечение с окном (открытое удержание и идущее
//!   ожидание тянутся до конца истории): ожидания складываются по
//!   потокам, удержание экземпляра — время, когда его держал хоть кто-то
//!   (наложения читателей `RwLock` не удваиваются); при группировке по
//!   имени удержание — **сумма по экземплярам** (два экземпляра, занятые
//!   одновременно, дают вдвое);
//! - **максимумы** и «худшие» — целые интервалы, пересекающие окно;
//! - **идущие** ожидания (захвата ещё нет — например, взаимоблокировка,
//!   [`crate::capture::LockWaitSpan::is_ongoing`]) входят в суммы, потоки,
//!   держателей и места, но не в `contended` (захвата не было);
//!   [`LockSummary::ongoing_waits`] — их число;
//! - экземпляр входит в сводку, если хоть одно его удержание или
//!   ожидание пересекает окно ([`LockSummary::instances`] — только такие).

use std::collections::HashMap;

use crate::capture::{Capture, LockHold, LockKey, LockWaitSpan, OPEN, TimeRange, clip};
use crate::location::LocationId;

/// Сводка блокировки за окно (определения — в описании модуля).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockSummary {
    /// Экземпляр (при группировке по имени — `instance = 0`).
    pub key: LockKey,
    /// Экземпляров, активных в окне (1 — по экземплярам).
    pub instances: u32,
    /// Захватов (удержаний, начавшихся в окне).
    pub acquisitions: u64,
    /// Из них разделяемых (`RwLock::read`).
    pub shared_acquisitions: u64,
    /// Из них с ожиданием (ожиданий, закончившихся в окне).
    pub contended: u64,
    /// Суммарное ожидание в окне (по всем ждавшим), нс.
    pub wait_total_ns: u64,
    /// Самое долгое ожидание, пересекающее окно, нс.
    pub wait_max_ns: u64,
    /// Время в окне, когда блокировку кто-то держал, нс; по имени — сумма
    /// по экземплярам (см. модуль).
    pub hold_total_ns: u64,
    /// Самое долгое удержание, пересекающее окно, нс.
    pub hold_max_ns: u64,
    /// Самое долгое ожидание (кто ждал, где, кто держал); идущее —
    /// с концом [`OPEN`] ([`LockWaitSpan::is_ongoing`]).
    pub worst_wait: Option<LockWaitSpan>,
    /// Идущих ожиданий, пересекающих окно (поток ждёт до сих пор).
    pub ongoing_waits: u64,
    /// Самое долгое удержание.
    pub longest_hold: Option<LockHold>,
    /// Самое долгое удержание, из-за которого кто-то ждал (ожидание
    /// пересекает окно), — [`crate::capture::LockTrack::blocking_hold`].
    pub longest_blocking_hold: Option<LockHold>,
    /// Места захвата с ожиданием: `(колсайт, ожиданий, нс в окне)`, по
    /// убыванию суммы.
    pub sites: Vec<(LocationId, u64, u64)>,
    /// Ждавшие потоки: `(поток, нс в окне)`, по убыванию.
    pub waiters: Vec<(u32, u64)>,
    /// Потоки-держатели, из-за которых ждали (писатель, ждавший
    /// читателей, — из-за отпустившего последним, [`LockWaitSpan::holder`]):
    /// `(поток, нс чужого ожидания в окне)`, по убыванию.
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
            ongoing_waits: 0,
            longest_hold: None,
            longest_blocking_hold: None,
            sites: Vec::new(),
            waiters: Vec::new(),
            blockers: Vec::new(),
        }
    }

    /// Доля захватов с ожиданием (`0..=1`).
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

/// Длительность удержания с концом открытого — `now`.
fn hold_end(h: &LockHold, now: u64) -> u64 {
    if h.end_ns == OPEN {
        now.max(h.start_ns)
    } else {
        h.end_ns
    }
}

/// Сводки блокировок за окно `range` (определения — в описании модуля),
/// по убыванию суммарного ожидания. `by_name` — сложить экземпляры одного
/// колсайта. `O(удержания и ожидания в окне × log n)`.
#[must_use]
pub fn lock_report(capture: &Capture, range: TimeRange, by_name: bool) -> Vec<LockSummary> {
    let now = capture.last_event_ns();
    let mut out: Vec<LockSummary> = Vec::new();
    let mut slot: HashMap<LockKey, usize> = HashMap::new();
    for track in capture.locks() {
        let mut s = LockSummary::new(LockKey {
            instance: if by_name { 0 } else { track.key().instance },
            ..track.key()
        });
        let mut active = false;
        // Удержания: занятость — объединение пересечений с окном.
        let (mut busy_from, mut busy_to) = (0u64, 0u64);
        for h in track.holds_in(range) {
            let end = hold_end(h, now);
            if clip(h.start_ns, end, range).is_none() {
                continue;
            }
            active = true;
            if range.contains(h.start_ns) {
                s.acquisitions += 1;
                s.shared_acquisitions += u64::from(h.shared);
            }
            let whole = end - h.start_ns;
            if whole > s.hold_max_ns || s.longest_hold.is_none() {
                s.hold_max_ns = whole;
                s.longest_hold = Some(*h);
            }
            let (a, b) = (h.start_ns.max(range.start_ns), end.min(range.end_ns));
            if b > a {
                if a > busy_to {
                    s.hold_total_ns += busy_to - busy_from;
                    (busy_from, busy_to) = (a, b);
                } else {
                    busy_to = busy_to.max(b);
                }
            }
        }
        s.hold_total_ns += busy_to - busy_from;
        let mut blocking_max = 0;
        // Законченные ожидания, затем идущие (конец — конец истории).
        let ongoing = track
            .ongoing_waits()
            .iter()
            .filter(|w| w.start_ns <= range.end_ns);
        for w in track.waits_in(range).iter().chain(ongoing) {
            let end = if w.is_ongoing() {
                now.max(w.start_ns)
            } else {
                w.end_ns
            };
            let Some(waited) = clip(w.start_ns, end, range).or_else(|| {
                // Идущее, начатое в самом конце истории, — нулевой длины,
                // но оно есть (начато в окне или до него).
                (w.is_ongoing() && end >= range.start_ns).then_some(0)
            }) else {
                continue;
            };
            active = true;
            let counted = !w.is_ongoing() && range.contains(w.end_ns);
            s.contended += u64::from(counted);
            s.ongoing_waits += u64::from(w.is_ongoing());
            s.wait_total_ns += waited;
            let whole = end - w.start_ns;
            if whole > s.wait_max_ns || s.worst_wait.is_none() {
                s.wait_max_ns = whole;
                s.worst_wait = Some(*w);
            }
            add(&mut s.waiters, w.thread_id, waited);
            if let Some(h) = w.holder {
                add(&mut s.blockers, h, waited);
            }
            if let Some(site) = w.site {
                match s.sites.iter_mut().find(|e| e.0 == site) {
                    Some(e) => {
                        e.1 += u64::from(counted);
                        e.2 += waited;
                    }
                    None => s.sites.push((site, u64::from(counted), waited)),
                }
            }
            if let Some(h) = track.blocking_hold(w) {
                let whole = hold_end(h, now) - h.start_ns;
                if whole > blocking_max || s.longest_blocking_hold.is_none() {
                    blocking_max = whole;
                    s.longest_blocking_hold = Some(*h);
                }
            }
        }
        if !active {
            continue;
        }
        s.instances = 1;
        match slot.get(&s.key) {
            None => {
                slot.insert(s.key, out.len());
                out.push(s);
            }
            Some(&i) => merge(&mut out[i], s, now),
        }
    }
    for s in &mut out {
        s.sites.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        s.waiters.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        s.blockers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    }
    out.sort_by(|a, b| {
        b.wait_total_ns
            .cmp(&a.wait_total_ns)
            .then(b.hold_total_ns.cmp(&a.hold_total_ns))
            .then(a.key.cmp(&b.key))
    });
    out
}

/// Сложить сводку экземпляра `s` в сводку имени `into`.
fn merge(into: &mut LockSummary, s: LockSummary, now: u64) {
    into.instances += s.instances;
    into.acquisitions += s.acquisitions;
    into.shared_acquisitions += s.shared_acquisitions;
    into.contended += s.contended;
    into.ongoing_waits += s.ongoing_waits;
    into.wait_total_ns += s.wait_total_ns;
    into.hold_total_ns += s.hold_total_ns;
    if s.wait_max_ns > into.wait_max_ns || into.worst_wait.is_none() {
        into.wait_max_ns = s.wait_max_ns;
        into.worst_wait = s.worst_wait;
    }
    if s.hold_max_ns > into.hold_max_ns || into.longest_hold.is_none() {
        into.hold_max_ns = s.hold_max_ns;
        into.longest_hold = s.longest_hold;
    }
    let len = |h: &Option<LockHold>| h.map_or(0, |h| hold_end(&h, now) - h.start_ns);
    if s.longest_blocking_hold.is_some()
        && (into.longest_blocking_hold.is_none()
            || len(&s.longest_blocking_hold) > len(&into.longest_blocking_hold))
    {
        into.longest_blocking_hold = s.longest_blocking_hold;
    }
    for (site, n, ns) in s.sites {
        match into.sites.iter_mut().find(|e| e.0 == site) {
            Some(e) => {
                e.1 += n;
                e.2 += ns;
            }
            None => into.sites.push((site, n, ns)),
        }
    }
    for (t, ns) in s.waiters {
        add(&mut into.waiters, t, ns);
    }
    for (t, ns) in s.blockers {
        add(&mut into.blockers, t, ns);
    }
}

/// Время жизни потоков в истории: от первого известного события (зона
/// верхнего уровня, сообщение, удержание или ожидание блокировки) до
/// последнего у завершившегося потока и до конца истории у живого.
/// Знаменатель доли ожидания `lock.hotspot`.
#[must_use]
pub fn thread_lifetimes(capture: &Capture) -> HashMap<u32, TimeRange> {
    let mut first: HashMap<u32, u64> = HashMap::new();
    let mut note = |t: u32, at: u64| {
        let e = first.entry(t).or_insert(at);
        *e = (*e).min(at);
    };
    for lane in capture.lanes() {
        if let Some(z) = lane.zones(0).first() {
            note(lane.thread_id(), z.start_ns);
        }
        if let Some(m) = lane.messages().first() {
            note(lane.thread_id(), m.time_ns);
        }
    }
    for track in capture.locks() {
        for h in track.holds() {
            note(h.thread_id, h.start_ns);
        }
        for w in track.waits().iter().chain(track.ongoing_waits()) {
            note(w.thread_id, w.start_ns);
        }
    }
    first
        .into_iter()
        .map(|(thread, start)| {
            let end = match capture.lane(thread) {
                Some(l) if l.is_exited() => l.last_ns(),
                _ => capture.last_event_ns(),
            };
            (thread, TimeRange::new(start, end.max(start)))
        })
        .collect()
}
