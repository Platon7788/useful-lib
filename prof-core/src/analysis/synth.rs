//! Детерминированные синтетические захваты для тестов, бенчей и примеров.
//!
//! Генератор пишет **настоящий** поток формата §3 (`BlockWriter`: заголовок,
//! определения, блоки потоков) и читает его обратно, поэтому анализ
//! проверяется на том же пути, что и живые данные. Одинаковая
//! [`SynthConfig`] даёт побайтно одинаковый поток.
//!
//! Модель — игровой цикл: главный поток пишет кадры набора `frame`
//! (`update` → `physics` → `broadphase`, `narrowphase` ×4; `ai`; `tiny` —
//! крошечные зоны, кандидаты «инструментация дороже работы»; `render` →
//! `cull`, `draw` × N, `submit`), рабочие потоки — `worker_job` →
//! `decode` в каждом кадре. Фризы, замедление колсайта (регрессия) и
//! потеря событий включаются настройками.
//!
//! Учёт памяти ([`SynthConfig::memory`]): в `physics` — короткоживущие
//! выделения (churn), в `ai` — утечка 1 КиБ на кадр со своим стеком, в
//! `decode` первого рабочего — текстура пула `textures`, освобождаемая в
//! следующем кадре; модуль образа и стеки — в системном потоке.

use std::borrow::Cow;

use crate::capture::Capture;
use crate::format::{
    AllocRecord, BlockWriter, ClockKind, Level, PlotDef, PlotFormat, Role, StreamInfo,
    put_block_frame, put_index_and_footer,
};
use crate::location::{Location, LocationId};

use super::SplitMix;

/// Настройки синтетического захвата.
#[derive(Clone, Debug, PartialEq)]
pub struct SynthConfig {
    /// Зерно генератора.
    pub seed: u64,
    /// Кадров главного набора.
    pub frames: u32,
    /// Номинальная длительность кадра, нс.
    pub frame_ns: u64,
    /// Рабочих потоков.
    pub workers: u32,
    /// Зон `draw` на кадр (основной регулятор объёма: ≈ `draws + 13` зон
    /// на кадр главного потока).
    pub draws_per_frame: u32,
    /// Крошечных зон `tiny` (≈ 30 нс) на кадр.
    pub tiny_per_frame: u32,
    /// Каждый `hitch_every`-й кадр — фриз (`narrowphase` дольше в
    /// `hitch_factor` раз); 0 — без фризов.
    pub hitch_every: u32,
    /// Во сколько раз `narrowphase` дольше во фризовом кадре.
    pub hitch_factor: f64,
    /// Замедлить колсайты: `(имя, множитель длительности)`.
    pub slow: Vec<(String, f64)>,
    /// В этом кадре первый рабочий поток теряет события (запись `Gap`,
    /// `dropped_before` блока).
    pub drop_at_frame: Option<u32>,
    /// Разброс длительностей, доля (0.05 = ±5 %).
    pub jitter: f64,
    /// Цена пары begin/end в заголовке, нс.
    pub zone_pair_ns: f64,
    /// Писать учёт памяти (см. модуль); выключено — поток без записей
    /// памяти, как до фазы 6.
    pub memory: bool,
}

impl Default for SynthConfig {
    /// 600 кадров по 16.67 мс (±0.5 %; работа ≈ 9 мс, остальное — простой
    /// главного потока), 2 рабочих, 20 `draw` и 200 `tiny` на кадр, фриз
    /// каждые 97 кадров (`narrowphase` ×25, кадр ≈ 47 мс), без потерь,
    /// ±5 %, пара 20 нс.
    fn default() -> Self {
        Self {
            seed: 0x5EED,
            frames: 600,
            frame_ns: 16_666_667,
            workers: 2,
            draws_per_frame: 20,
            tiny_per_frame: 200,
            hitch_every: 97,
            hitch_factor: 25.0,
            slow: Vec::new(),
            drop_at_frame: None,
            jitter: 0.05,
            zone_pair_ns: 20.0,
            memory: false,
        }
    }
}

impl SynthConfig {
    /// Конфигурация на `zones` зон примерно (регулирует `frames` и
    /// `draws_per_frame`) — для бенчей на миллионы зон.
    #[must_use]
    pub fn with_zone_count(zones: u64) -> Self {
        let mut cfg = Self {
            tiny_per_frame: 20,
            ..Self::default()
        };
        // Зон на кадр: главный ≈ draws + tiny + 13, рабочие по 2.
        let per_frame = 1_000u64;
        cfg.draws_per_frame = u32::try_from(
            per_frame - u64::from(cfg.tiny_per_frame) - 13 - 2 * u64::from(cfg.workers),
        )
        .unwrap_or(900);
        cfg.frames = u32::try_from((zones / per_frame).max(2)).unwrap_or(u32::MAX);
        cfg
    }
}

/// Колсайты генератора (id = номер + 1).
const NAMES: [(&str, &str, Role); 15] = [
    ("frame", "game::main_loop", Role::Frame),
    ("update", "game::update", Role::Zone),
    ("physics", "game::physics::step", Role::Zone),
    ("broadphase", "game::physics::broadphase", Role::Zone),
    ("narrowphase", "game::physics::narrowphase", Role::Zone),
    ("ai", "game::ai::think", Role::Zone),
    ("tiny", "game::ecs::touch", Role::Zone),
    ("render", "game::render::frame", Role::Zone),
    ("cull", "game::render::cull", Role::Zone),
    ("draw", "game::render::draw", Role::Zone),
    ("submit", "game::render::submit", Role::Zone),
    ("worker_job", "game::jobs::run", Role::Zone),
    ("decode", "game::assets::decode", Role::Zone),
    ("entities", "game::main_loop", Role::Plot),
    ("checkpoint", "game::main_loop", Role::Message),
];

fn id(name: &str) -> LocationId {
    let i = NAMES.iter().position(|(n, ..)| *n == name).unwrap_or(0);
    LocationId::from_raw(u32::try_from(i + 1).unwrap_or(1))
}

/// Пул `textures` синтетики (колсайт после [`NAMES`]).
fn pool_id() -> LocationId {
    LocationId::from_raw(NAMES.len() as u32 + 1)
}

/// Адрес загрузки синтетического образа.
const SYNTH_BASE: u64 = 0x7FF6_0000_0000;

/// Стеки синтетики: 1 — утечка (`ai`), 2 — churn (`physics`), 3 — текстура.
const SYNTH_STACKS: [[u64; 4]; 3] = [
    [
        SYNTH_BASE + 0x1_2340,
        SYNTH_BASE + 0x2_0010,
        SYNTH_BASE + 0x3_0100,
        SYNTH_BASE + 0x100_0000 + 0x5_1234,
    ],
    [
        SYNTH_BASE + 0x4_0200,
        SYNTH_BASE + 0x2_0010,
        SYNTH_BASE + 0x3_0100,
        SYNTH_BASE + 0x100_0000 + 0x5_1234,
    ],
    [
        SYNTH_BASE + 0x5_0300,
        SYNTH_BASE + 0x6_0040,
        SYNTH_BASE + 0x3_0100,
        SYNTH_BASE + 0x100_0000 + 0x5_1234,
    ],
];

fn synth_alloc(ptr: u64, size: u64, stack: u32, pool: u32) -> AllocRecord {
    AllocRecord {
        ptr,
        size,
        align: 16,
        pool,
        callstack: stack,
        ..AllocRecord::default()
    }
}

/// Поток одного потока ОС: блоки по ~32 КиБ.
struct Stream {
    stream_id: u32,
    seq: u64,
    writer: BlockWriter,
    pending_drop: u64,
}

impl Stream {
    fn new(stream_id: u32) -> Self {
        let mut writer = BlockWriter::new();
        writer.begin(Vec::new(), stream_id, 0, 0);
        Self {
            stream_id,
            seq: 0,
            writer,
            pending_drop: 0,
        }
    }

    fn maybe_flush(&mut self, out: &mut Vec<u8>) {
        if self.writer.len() > 32 * 1024 {
            self.flush(out);
        }
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.writer.is_empty() && self.pending_drop == 0 {
            return;
        }
        // Блок без записей (только заголовок) не пишем, а начинаем заново.
        let had_records = !self.writer.is_empty();
        let block = self.writer.finish();
        if had_records {
            put_block_frame(out, &block);
            self.seq += 1;
        }
        let dropped = std::mem::take(&mut self.pending_drop);
        self.writer.begin(block, self.stream_id, self.seq, dropped);
    }
}

struct Gen<'a> {
    cfg: &'a SynthConfig,
    rng: SplitMix,
}

impl Gen<'_> {
    /// Длительность с разбросом и замедлением колсайта.
    fn dur(&mut self, name: &str, base: u64) -> u64 {
        let slow = self
            .cfg
            .slow
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, f)| *f)
            .product::<f64>();
        let j = (self.rng.unit() * 2.0 - 1.0) * self.cfg.jitter;
        ((base as f64 * slow * (1.0 + j)).round() as u64).max(1)
    }
}

/// Поток байт захвата (заголовок, определения, блоки, индекс, футер) —
/// то же, что пишет `FileSink`.
#[must_use]
pub fn synth_stream(cfg: &SynthConfig) -> Vec<u8> {
    let info = StreamInfo {
        clock: ClockKind::Manual,
        ns_per_tick: 1.0,
        zone_pair_ns: cfg.zone_pair_ns,
        pid: 4242,
        app_name: Cow::Borrowed("synth"),
        app_version: Cow::Borrowed("1.0"),
        os: Cow::Borrowed("synthetic"),
        logical_cores: 8,
        ..StreamInfo::default()
    };
    let mut out = Vec::with_capacity(1 << 20);
    info.encode(&mut out);

    // Определения — в системном потоке 0.
    let mut sys = BlockWriter::new();
    sys.begin(Vec::new(), 0, 0, 0);
    for (i, (name, function, role)) in NAMES.iter().enumerate() {
        let loc = Location::new(name, "src/game.rs", 10 + i as u32 * 10, function).with_role(*role);
        sys.def_callsite(LocationId::from_raw(i as u32 + 1), &loc);
    }
    sys.def_thread(1, 1001, "main");
    for w in 0..cfg.workers {
        sys.def_thread(2 + w, 2001 + u64::from(w), &format!("worker {w}"));
    }
    sys.def_plot(id("entities"), &PlotDef::new(PlotFormat::Number));
    if cfg.memory {
        sys.def_callsite(
            pool_id(),
            &Location::new("textures", "src/assets.rs", 5, "game::assets").with_role(Role::Pool),
        );
        sys.def_module(1, SYNTH_BASE, 0x40_0000, r"C:\games\synth.exe");
        sys.def_module(
            2,
            SYNTH_BASE + 0x100_0000,
            0x10_0000,
            r"C:\Windows\System32\ntdll.dll",
        );
        for (stack, frames) in SYNTH_STACKS.iter().enumerate() {
            sys.def_callstack(stack as u32 + 1, frames);
        }
    }
    put_block_frame(&mut out, &sys.finish());

    let mut g = Gen {
        cfg,
        rng: SplitMix(cfg.seed),
    };
    let mut main = Stream::new(1);
    let mut workers: Vec<Stream> = (0..cfg.workers).map(|w| Stream::new(2 + w)).collect();
    let draw_base = (3_000_000 / u64::from(cfg.draws_per_frame.max(1))).max(50);
    let mut t = 1_000_000u64;
    for f in 0..cfg.frames {
        let frame_start = t;
        let hitch = cfg.hitch_every > 0 && f % cfg.hitch_every == cfg.hitch_every - 1;
        let w = &mut main.writer;
        w.frame_mark(t, id("frame"));
        // update
        w.zone_begin(t, id("update"));
        t += g.dur("update", 50_000);
        w.zone_begin(t, id("physics"));
        t += g.dur("physics", 100_000);
        w.zone_begin(t, id("broadphase"));
        t += g.dur("broadphase", 800_000);
        w.zone_end(t, false);
        if cfg.memory {
            // Churn: короткоживущие выделения внутри `physics`.
            for k in 0..24u64 {
                let ptr = 0x10_0000 + k * 0x400;
                let size = 32 << (k % 4);
                w.mem_alloc(t + k * 20, &synth_alloc(ptr, size, 2, 0));
                w.mem_free(t + k * 20 + 10, ptr, 0, 0);
            }
            t += 24 * 20;
        }
        for _ in 0..4 {
            w.zone_begin(t, id("narrowphase"));
            let base = if hitch {
                (400_000.0 * cfg.hitch_factor) as u64
            } else {
                400_000
            };
            t += g.dur("narrowphase", base);
            w.zone_end(t, false);
        }
        t += g.dur("physics", 100_000);
        w.zone_end(t, false); // physics
        w.zone_begin(t, id("ai"));
        if cfg.memory {
            // Утечка: 1 КиБ на кадр, никогда не освобождается.
            w.mem_alloc(
                t + 100,
                &synth_alloc(0x4000_0000 + u64::from(f) * 0x1000, 1024, 1, 0),
            );
        }
        t += g.dur("ai", 1_500_000);
        w.zone_end(t, false);
        for _ in 0..cfg.tiny_per_frame {
            w.zone_begin(t, id("tiny"));
            t += g.dur("tiny", 30);
            w.zone_end(t, false);
            t += 10;
        }
        t += g.dur("update", 50_000);
        w.zone_end(t, false); // update
        // render
        w.zone_begin(t, id("render"));
        t += g.dur("render", 75_000);
        w.zone_begin(t, id("cull"));
        t += g.dur("cull", 700_000);
        w.zone_end(t, false);
        for d in 0..cfg.draws_per_frame {
            if d % 7 == 0 {
                w.zone_begin_text(t, id("draw"), if d % 2 == 0 { "opaque" } else { "alpha" });
            } else {
                w.zone_begin(t, id("draw"));
            }
            t += g.dur("draw", draw_base);
            w.zone_end(t, false);
        }
        w.zone_begin(t, id("submit"));
        t += g.dur("submit", 1_000_000);
        w.zone_end(t, false);
        t += g.dur("render", 75_000);
        w.zone_end(t, false); // render
        w.plot(t, id("entities"), f64::from(1000 + f % 50), false);
        if f % 100 == 0 {
            w.message(
                t,
                Level::Info,
                None,
                id("checkpoint"),
                &format!("frame {f}"),
            );
        }
        // Простой до конца кадра (ожидание vsync, без зоны).
        let nominal = cfg.frame_ns as f64 * (1.0 + (g.rng.unit() * 2.0 - 1.0) * cfg.jitter * 0.1);
        let next = (frame_start + nominal.round() as u64).max(t + 100_000);
        main.maybe_flush(&mut out);

        // Рабочие потоки.
        for (wi, ws) in workers.iter_mut().enumerate() {
            let start = frame_start + 500_000 + wi as u64 * 200_000;
            if wi == 0 && cfg.drop_at_frame == Some(f) {
                // Потеря: кольцо было полно весь кадр.
                ws.pending_drop += 2_000;
                ws.flush(&mut out);
                ws.writer
                    .gap(ws.stream_id, start, start + 3_000_000, 2_000, 0);
                continue;
            }
            let w = &mut ws.writer;
            w.zone_begin(start, id("worker_job"));
            let mut tt = start + g.dur("worker_job", 200_000);
            w.zone_begin(tt, id("decode"));
            if cfg.memory && wi == 0 {
                // Текстура пула: освобождается в следующем кадре.
                let texture = |f: u32| 0x8000_0000 + u64::from(f % 2) * 0x10_0000;
                if f > 0 {
                    w.mem_free(tt + 50, texture(f - 1), 0, 0);
                }
                w.mem_alloc(
                    tt + 100,
                    &synth_alloc(texture(f), 256 << 10, 3, pool_id().raw()),
                );
            }
            tt += g.dur("decode", 2_000_000);
            w.zone_end(tt, false);
            tt += g.dur("worker_job", 300_000);
            w.zone_end(tt, false);
            ws.maybe_flush(&mut out);
        }
        t = next;
    }
    main.writer.frame_mark(t, id("frame"));
    main.flush(&mut out);
    for mut ws in workers {
        ws.writer.thread_exit(ws.stream_id);
        ws.flush(&mut out);
    }
    // Индекс и футер (как у `StreamRecorder::close`).
    if let Ok(index) = crate::export::file_index(&out) {
        let at = out.len() as u64;
        put_index_and_footer(&mut out, at, &index.encode(), 0);
    }
    out
}

/// Синтетический захват (поток [`synth_stream`], принятый в [`Capture`]).
#[must_use]
pub fn synth_capture(cfg: &SynthConfig) -> Capture {
    let mut capture = Capture::new();
    // Поток сгенерирован здесь же и корректен: ошибки быть не может, а
    // принятое до неё всё равно в захвате.
    let _ = capture.ingest_stream(&synth_stream(cfg));
    capture
}
