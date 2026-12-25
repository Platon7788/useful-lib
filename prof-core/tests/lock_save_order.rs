//! Сохранение и загрузка не меняют блокировки, даже когда несколько
//! событий потока пришлись на один момент (шаг часов).

use std::sync::Arc;

use prof_core::format::{BlockWriter, LockOp, StreamInfo};
use prof_core::{Capture, LocationId, Snapshot, WireBlock, export};

#[derive(Copy, Clone, Debug)]
enum E {
    /// «Ждёт».
    W,
    /// «Захвачена».
    O,
    /// «Захвачена» разделяемо.
    S,
    /// «Отпущена».
    R,
}
use E::{O, R, S, W};

/// История по событиям потоков: `(момент, экземпляр, событие)`.
fn capture(threads: &[&[(u64, u32, E)]]) -> Capture {
    let lock = LocationId::from_raw(1);
    let mut s = Snapshot::new();
    s.info = Arc::new(StreamInfo {
        ns_per_tick: 1.0,
        epoch_ticks: 0,
        ..StreamInfo::default()
    });
    for (i, events) in threads.iter().enumerate() {
        let stream_id = i as u32 + 1;
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), stream_id, 0, 0);
        for &(t, instance, e) in *events {
            match e {
                W => {
                    w.lock_wait(t, lock, instance, 0);
                    let site = LocationId::from_raw(10 + instance);
                    w.lock(LockOp::Mark { site }, t, lock, instance);
                }
                O => w.lock(LockOp::Obtain { shared: false }, t, lock, instance),
                S => w.lock(LockOp::Obtain { shared: true }, t, lock, instance),
                R => w.lock(LockOp::Release, t, lock, instance),
            }
        }
        s.blocks.push(WireBlock {
            stream_id,
            bytes: w.finish(),
            ..WireBlock::default()
        });
    }
    let mut c = Capture::new();
    c.ingest(&s);
    c
}

/// Всё о блокировках: удержания и ожидания экземпляров по порядку.
fn locks(c: &Capture) -> Vec<String> {
    let mut out: Vec<String> = c
        .locks()
        .iter()
        .map(|t| {
            let mut holds = t.holds().to_vec();
            holds.sort_by_key(|h| (h.start_ns, h.end_ns, h.thread_id));
            let mut waits: Vec<_> = t.waits().iter().copied().collect();
            waits.sort_by_key(|w| (w.start_ns, w.end_ns, w.thread_id));
            let ongoing = t.ongoing_waits();
            format!("{:?}: {holds:?} {waits:?} {ongoing:?}", t.key())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn events_of_one_instant_survive_save_and_load() {
    /// Имя и блоки слива.
    type Case<'a> = (&'a str, &'a [&'a [(u64, u32, E)]]);
    let cases: [Case<'_>; 8] = [
        (
            "нулевое удержание, затем ожидание",
            &[
                &[
                    (100, 1, O),
                    (100, 1, R),
                    (100, 1, W),
                    (250, 1, O),
                    (260, 1, R),
                ],
                &[(90, 1, O), (90, 1, R), (100, 1, O), (240, 1, R)],
            ],
        ),
        (
            "отпущена и сразу ждёт",
            &[
                &[
                    (50, 1, O),
                    (100, 1, R),
                    (100, 1, W),
                    (200, 1, O),
                    (210, 1, R),
                ],
                &[(100, 1, O), (200, 1, R)],
            ],
        ),
        (
            "дождался, отпустил и снова ждёт — всё в одном тике",
            &[
                &[
                    (50, 1, W),
                    (100, 1, O),
                    (100, 1, R),
                    (100, 1, W),
                    (300, 1, O),
                    (310, 1, R),
                ],
                &[(40, 1, O), (100, 1, R), (100, 1, O), (300, 1, R)],
            ],
        ),
        (
            // «Отпущена» раньше «захвачена» отменила бы ожидание.
            "повторный читатель дождался и отпустил оба захвата в одном тике",
            &[
                &[
                    (50, 1, S),
                    (60, 1, W),
                    (100, 1, S),
                    (100, 1, R),
                    (100, 1, R),
                ],
                &[(55, 1, W), (300, 1, O), (310, 1, R)],
            ],
        ),
        (
            "нулевые ожидания двух блокировок",
            &[&[
                (100, 1, W),
                (100, 1, O),
                (100, 1, R),
                (100, 2, W),
                (100, 2, O),
                (100, 2, R),
                (100, 1, W),
                (150, 1, O),
                (160, 1, R),
            ]],
        ),
        (
            "два нулевых ожидания одной блокировки",
            &[&[
                (100, 1, W),
                (100, 1, O),
                (100, 1, R),
                (100, 1, W),
                (100, 1, O),
                (170, 1, R),
            ]],
        ),
        (
            "ожидание идёт",
            &[
                &[(100, 1, O), (100, 1, R), (100, 1, W)],
                &[(100, 1, O), (500, 1, R)],
            ],
        ),
        (
            "удержание открыто",
            &[&[(100, 1, W), (100, 1, O), (100, 2, O), (100, 2, R)]],
        ),
    ];
    for (name, threads) in cases {
        let c = capture(threads);
        let mut file = Vec::new();
        export::save_capture(&c, &mut file).unwrap();
        let loaded = export::load_capture(&file).unwrap();
        assert_eq!(locks(&loaded), locks(&c), "{name}");
    }
}
