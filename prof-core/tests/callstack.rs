//! Стеки вызовов зон, сообщений и ожиданий блокировок (фаза 5b, фича
//! `callstack`): первый кадр — функция с макросом (сверка с маркером той
//! же функции, границы функции по таблицам раскрутки, `fn as usize`,
//! модуль и смещение), глубина, дедупликация, выключенные стеки не пишут
//! ничего, быстрый путь (`--features fast`), безопасный путь
//! (неустановленный профайлер), сохранение истории, горячие стеки.
//! Отдельный бинарь: `install` — один на процесс.

#![cfg(all(
    feature = "callstack",
    windows,
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use prof_core::analysis::{lock_wait_stacks, message_stacks, zone_stacks};
use prof_core::callstack::{self, function_start};
use prof_core::export::{load_capture, save_capture};
use prof_core::sync::Mutex;
use prof_core::{
    CallsiteStack, CallsiteState, CallstackConfig, CallstackId, Capture, Level, Location,
    LocationId, Profiler, TimeRange, install, intern, profile_message, profile_scope,
    set_callsite_stack, set_callsite_stack_by_name, set_callsite_state_by_name,
};

/// Настройки стеков тестов: сообщения от `Warn`, ожидания блокировок.
fn config() -> CallstackConfig {
    CallstackConfig {
        messages: Some(Level::Warn),
        lock_waits: true,
        ..CallstackConfig::DEFAULT
    }
}

/// Профайлер процесса и эксклюзивный доступ: тесты забирают события всех
/// потоков.
fn profiler() -> (&'static Profiler, MutexGuard<'static, ()>) {
    static P: OnceLock<Profiler> = OnceLock::new();
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let p = P.get_or_init(|| {
        let p = Profiler::builder()
            .enabled(true)
            .callstacks(config())
            .build();
        install(p).expect("install")
    });
    p.set_callstacks(config());
    (p, serial)
}

/// История установленного профайлера за весь прогон бинаря: определения
/// (модули, стеки) приходят один раз — в слив, где появились, поэтому
/// история накапливается, а не заводится на каждый тест. Имена колсайтов
/// у тестов разные.
fn history(p: &Profiler) -> MutexGuard<'static, Capture> {
    static C: LazyLock<std::sync::Mutex<Capture>> =
        LazyLock::new(|| std::sync::Mutex::new(Capture::new()));
    let mut c = C.lock().unwrap_or_else(PoisonError::into_inner);
    c.ingest(&p.sync());
    c
}

/// История отдельного (неустановленного) профайлера: первый слив несёт
/// весь журнал определений.
fn capture_of(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

/// Колсайт по имени.
fn site(c: &Capture, name: &str) -> LocationId {
    let i = c
        .locations()
        .iter()
        .position(|l| l.name == name)
        .unwrap_or_else(|| panic!("нет колсайта {name}"));
    LocationId::from_raw(u32::try_from(i + 1).unwrap())
}

/// Стек первой зоны колсайта `name`.
fn zone_stack<'c>(c: &'c Capture, name: &str) -> (CallstackId, &'c [u64]) {
    let callsite = site(c, name);
    for lane in c.lanes() {
        for depth in 0..lane.depth_count() {
            for z in lane.zones(depth).iter() {
                if z.location == callsite {
                    let id = lane
                        .zone_callstack(z)
                        .unwrap_or_else(|| panic!("зона {name} без стека"));
                    let frames = c.callstack(id).expect("определение стека");
                    return (id, frames);
                }
            }
        }
    }
    panic!("нет зоны {name}");
}

/// Маркер: стек, первый кадр которого — в функции, где стоит `marker()`.
#[inline(always)]
fn marker() -> CallstackId {
    callstack::capture(62)
}

/// Кадры стека и маркера — из одной функции, а кадры выше неё совпадают
/// (обе записи сделаны из неё, возврат наружу один); модуль — тестовый
/// exe, смещение — внутри образа.
fn assert_same_function(c: &Capture, what: &str, frames: &[u64], mark: CallstackId) {
    let mark = c.callstack(mark).expect("маркер");
    let f0 = function_start(frames[0]).expect("кадр 0 в образе с таблицами");
    assert_eq!(
        Some(f0),
        function_start(mark[0]),
        "{what}: первый кадр — не в функции с макросом\n{frames:x?}\n{mark:x?}"
    );
    assert_ne!(frames[0], mark[0], "{what}: разные места одной функции");
    let n = frames.len().min(mark.len());
    assert_eq!(frames[1..n], mark[1..n], "{what}: кадры выше функции");
    let (module, offset) = c.module_of(frames[0]).expect("модуль кадра");
    let exe = std::env::current_exe().unwrap();
    let exe = exe.file_name().unwrap().to_string_lossy().to_lowercase();
    assert_eq!(module.file_name().to_lowercase(), exe, "{what}");
    assert!(
        offset < module.size,
        "{what}: смещение {offset:#x} в образе"
    );
    assert_eq!(module.base + offset, frames[0]);
    // Идентичность сборки дошла до истории (хвост `DefModule`): у
    // тестового exe есть PDB.
    assert!(
        matches!(module.identity, prof_core::ModuleIdentity::Pdb { .. }),
        "{what}: {:?}",
        module.identity
    );
}

/// Вызвать `f` на глубине `n` собственных кадров (стек заведомо глубже
/// проверяемой глубины).
#[inline(never)]
fn deep<R>(n: u32, f: &mut dyn FnMut() -> R) -> R {
    let r = if n == 0 {
        f()
    } else {
        deep(black_box(n - 1), f)
    };
    black_box(n);
    r
}

#[inline(never)]
fn macro_zone() -> CallstackId {
    let _z = profile_scope!("cs_macro", callstack);
    black_box(marker())
}

#[test]
fn macro_zone_stack_starts_in_the_function_with_the_macro() {
    let (p, _s) = profiler();
    assert_eq!(p.uses_fast_path(), prof_core::FAST_PATH);
    let mark = deep(20, &mut macro_zone);
    let c = history(p);
    let (_, frames) = zone_stack(&c, "cs_macro");
    assert_same_function(&c, "profile_scope!", frames, mark);
    assert_eq!(frames.len(), 12, "глубина профайлера по умолчанию");
    // Адрес функции — начало функции кадра 0.
    let f = macro_zone as fn() -> CallstackId as usize as u64;
    assert_eq!(function_start(frames[0]), Some(f));
}

#[test]
fn explicit_and_configured_depths() {
    let (p, _s) = profiler();
    deep(40, &mut || {
        let _z = profile_scope!("cs_depth3", callstack = 3);
    });
    p.set_callstacks(CallstackConfig {
        depth: 30,
        ..config()
    });
    deep(40, &mut || {
        let _z = profile_scope!("cs_depth_cfg", callstack);
    });
    p.set_callstacks(CallstackConfig {
        depth: 200,
        ..config()
    });
    deep(80, &mut || {
        let _z = profile_scope!("cs_depth_max", category = "deep", callstack);
    });
    let c = history(p);
    assert_eq!(zone_stack(&c, "cs_depth3").1.len(), 3);
    assert_eq!(zone_stack(&c, "cs_depth_cfg").1.len(), 30);
    assert_eq!(
        zone_stack(&c, "cs_depth_max").1.len(),
        usize::from(callstack::MAX_DEPTH),
        "глубина ограничена"
    );
}

/// Один и тот же стек дважды: захват глубины 1 из одного замыкания через
/// одну функцию — кадр из одного места, как бы ни были развёрнуты циклы
/// и встроены замыкания у вызывающего.
#[inline(never)]
fn at_same_place(f: &dyn Fn() -> CallstackId) -> CallstackId {
    black_box(f())
}

fn twice_same_place() -> [CallstackId; 2] {
    let f = || callstack::capture(1);
    [at_same_place(&f), at_same_place(&f)]
}

#[inline(never)]
fn dedup_leaf() {
    let _z = profile_scope!("cs_dedup", callstack);
}

#[inline(never)]
fn dedup_from_a() {
    dedup_leaf();
    black_box(1);
}

#[inline(never)]
fn dedup_from_b() {
    dedup_leaf();
    black_box(2);
}

#[test]
fn stacks_are_deduplicated_per_place() {
    let (p, _s) = profiler();
    let [a, b] = twice_same_place();
    assert_ne!(a, CallstackId::NONE);
    assert_eq!(a, b, "одно место — один id");
    assert_ne!(a, callstack::capture(8), "другое место — другой стек");
    // Зоны одного места — один стек; другого родителя — другой. Повторы
    // не заводят стеков.
    let mut before = 0;
    for i in 0..104 {
        if i == 3 {
            dedup_from_b();
        } else {
            dedup_from_a();
        }
        if i == 4 {
            before = callstack::stats().stacks;
        }
    }
    assert_eq!(
        callstack::stats().stacks,
        before,
        "повтор не заводит стеков"
    );
    let c = history(p);
    let hot = zone_stacks(&c, site(&c, "cs_dedup"), TimeRange::all());
    assert_eq!(hot.total, 104);
    assert_eq!(hot.without_stack, 0);
    assert_eq!(
        hot.rows.len(),
        2,
        "два родителя — два стека: {:?}",
        hot.rows
    );
    assert_eq!((hot.rows[0].count, hot.rows[1].count), (103, 1));
    assert_eq!(hot.rows[0].threads, 1);
    assert!((hot.coverage() - 1.0).abs() < 1e-9);
}

#[inline(never)]
fn safe_path_zone(p: &Profiler, id: LocationId) -> CallstackId {
    let _z = p.zone_id(id);
    black_box(marker())
}

#[test]
fn safe_path_of_a_non_installed_profiler_and_runtime_setting() {
    let _s = profiler();
    // Неустановленный профайлер пишет безопасным путём (и с фичей `fast`).
    let p = Profiler::builder().enabled(true).build();
    assert!(!p.uses_fast_path());
    let id = intern(Location::new("cs_safe", file!(), line!(), "cs"));
    set_callsite_stack(id, CallsiteStack::Depth(6));
    assert_eq!(prof_core::callsite_stack(id), CallsiteStack::Depth(6));
    let mark = deep(10, &mut || safe_path_zone(&p, id));
    let c = capture_of(&p);
    let (_, frames) = zone_stack(&c, "cs_safe");
    assert_eq!(frames.len(), 6);
    assert_same_function(&c, "zone_id", frames, mark);
    // Стек выключен на ходу — зона без стека.
    set_callsite_stack(id, CallsiteStack::Off);
    {
        let _z = p.zone_id(id);
    }
    let c = capture_of(&p);
    let lane = c.lanes().next().unwrap();
    let z = lane.zones(0).iter().next_back().copied().unwrap();
    assert_eq!(lane.zone_callstack(&z), None);
}

#[inline(never)]
fn arg_zone(n: u32) -> CallstackId {
    let _z = profile_scope!("cs_arg", "row {}", n);
    black_box(marker())
}

#[test]
fn text_zone_gets_the_stack_by_name_rule() {
    let (p, _s) = profiler();
    // Правило раньше первого выполнения колсайта.
    assert_eq!(
        set_callsite_stack_by_name("cs_arg", CallsiteStack::Depth(5)),
        0
    );
    let mark = deep(10, &mut || arg_zone(7));
    let c = history(p);
    let (_, frames) = zone_stack(&c, "cs_arg");
    assert_eq!(frames.len(), 5);
    assert_same_function(&c, "profile_scope! с текстом", frames, mark);
    let callsite = site(&c, "cs_arg");
    let (lane, z) = c
        .lanes()
        .flat_map(|l| {
            (0..l.depth_count()).flat_map(move |d| l.zones(d).iter().map(move |z| (l, *z)))
        })
        .find(|(_, z)| z.location == callsite)
        .unwrap();
    assert_eq!(lane.arg(&z), Some("row 7"), "текст сохранён");
    prof_core::clear_callsite_rules();
}

#[prof_core::profile(name = "cs_attr", callstack = 4)]
#[inline(never)]
fn attributed() -> CallstackId {
    black_box(marker())
}

#[test]
fn attribute_zone_has_the_stack_of_the_function() {
    let (p, _s) = profiler();
    let mark = deep(10, &mut attributed);
    let c = history(p);
    let (_, frames) = zone_stack(&c, "cs_attr");
    assert_eq!(frames.len(), 4);
    assert_same_function(&c, "#[profile]", frames, mark);
}

#[inline(never)]
fn messages(tag: &str) -> CallstackId {
    profile_message!(warn: "cs warn {}", tag);
    profile_message!(info: "cs info {}", tag);
    black_box(marker())
}

#[test]
fn messages_from_the_configured_level_have_stacks() {
    let (p, _s) = profiler();
    let mark = deep(10, &mut || messages("m"));
    let c = history(p);
    let lane = c
        .lanes()
        .find(|l| {
            l.messages()
                .iter()
                .any(|m| l.message_text(m) == "cs warn m")
        })
        .unwrap();
    let find = |text: &str| {
        lane.messages()
            .iter()
            .find(|m| lane.message_text(m) == text)
            .copied()
            .unwrap()
    };
    let (warn, info) = (find("cs warn m"), find("cs info m"));
    assert_eq!(info.callstack, CallstackId::NONE, "Info ниже порога");
    let frames = c.callstack(warn.callstack).expect("стек предупреждения");
    assert_same_function(&c, "profile_message!", frames, mark);
    let at = TimeRange::new(warn.time_ns, warn.time_ns + 1);
    let hot = message_stacks(&c, at, Level::Warn, Some(warn.location));
    assert_eq!((hot.total, hot.without_stack, hot.rows.len()), (1, 0, 1));
    assert_eq!(hot.rows[0].stack, warn.callstack);
}

#[inline(never)]
fn wait_for(m: &Mutex<u32>) -> CallstackId {
    let mut g = m.lock().unwrap();
    *g += 1;
    drop(g);
    black_box(marker())
}

#[test]
fn lock_wait_has_the_stack_of_the_waiting_place() {
    let (p, _s) = profiler();
    let m = Arc::new(Mutex::named("cs_lock", 0u32));
    let held = Arc::new(AtomicBool::new(false));
    let waiting = Arc::new(AtomicBool::new(false));
    let holder = {
        let (m, held, waiting) = (Arc::clone(&m), Arc::clone(&held), Arc::clone(&waiting));
        std::thread::spawn(move || {
            let _g = m.lock().unwrap();
            held.store(true, Ordering::Release);
            // Держать, пока ждущий не подошёл к `lock`, и ещё немного.
            while !waiting.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(50));
        })
    };
    while !held.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let mark = deep(10, &mut || {
        waiting.store(true, Ordering::Release);
        wait_for(&m)
    });
    holder.join().unwrap();
    let c = history(p);
    let track = c
        .locks()
        .iter()
        .find(|t| {
            c.location(t.key().lock)
                .is_some_and(|l| l.name == "cs_lock")
        })
        .unwrap();
    let w = track.waits()[0];
    let frames = c.callstack(w.callstack).expect("стек ожидания");
    assert_same_function(&c, "Mutex::lock", frames, mark);
    let hot = lock_wait_stacks(&c, Some(track.key()), TimeRange::all());
    assert_eq!((hot.total, hot.rows.len()), (1, 1));
    assert!(hot.rows[0].total_ns >= 10_000_000);
}

#[test]
fn switched_off_stacks_write_plain_zones_and_no_stacks() {
    let (p, _s) = profiler();
    p.set_callstacks(CallstackConfig {
        enabled: false,
        ..config()
    });
    let before = callstack::stats();
    for i in 0..10 {
        deep(5, &mut || {
            let _z = profile_scope!("cs_off", callstack);
            let _plain = profile_scope!("cs_plain");
            profile_message!(error: "cs off error {}", i);
        });
    }
    assert_eq!(callstack::stats(), before, "ни одного захвата");
    let c = history(p);
    let (off, plain) = (site(&c, "cs_off"), site(&c, "cs_plain"));
    let mut zones = 0;
    for lane in c.lanes() {
        for depth in 0..lane.depth_count() {
            for z in lane.zones(depth).iter() {
                if z.location == off || z.location == plain {
                    zones += 1;
                    assert_eq!(lane.zone_callstack(z), None, "стеки выключены");
                }
            }
        }
        for m in lane.messages().iter() {
            if lane.message_text(m).starts_with("cs off error") {
                assert_eq!(m.callstack, CallstackId::NONE);
            }
        }
    }
    assert_eq!(zones, 20);
}

#[inline(never)]
fn saved_zone() -> CallstackId {
    let _z = profile_scope!("cs_saved", callstack);
    black_box(marker())
}

#[test]
fn stacks_survive_save_and_load() {
    let (p, _s) = profiler();
    let mark = deep(10, &mut saved_zone);
    let _ = deep(10, &mut || messages("saved"));
    let c = history(p);
    let (id, frames) = zone_stack(&c, "cs_saved");
    let frames = frames.to_vec();
    let mut bytes = Vec::new();
    save_capture(&c, &mut bytes).unwrap();
    drop(c);
    let back = load_capture(&bytes).unwrap();
    let (id2, frames2) = zone_stack(&back, "cs_saved");
    assert_eq!((id2, frames2), (id, &frames[..]));
    assert_same_function(&back, "после загрузки", frames2, mark);
    let lane = back
        .lanes()
        .find(|l| {
            l.messages()
                .iter()
                .any(|m| l.message_text(m) == "cs warn saved")
        })
        .unwrap();
    let warn = lane
        .messages()
        .iter()
        .find(|m| lane.message_text(m) == "cs warn saved")
        .unwrap();
    assert_ne!(warn.callstack, CallstackId::NONE, "стек сообщения сохранён");
    // Ожидания блокировок со стеком — тоже (если тест ожиданий уже шёл).
    for t in back.locks() {
        for w in t.waits().iter() {
            if w.callstack != CallstackId::NONE {
                assert!(back.callstack(w.callstack).is_some());
            }
        }
    }
}

/// Зоны колсайтов `names` в истории: (всего, со стеком).
fn zones_of(c: &Capture, names: &[&str]) -> (usize, usize) {
    let sites: Vec<LocationId> = names.iter().map(|n| site(c, n)).collect();
    let (mut total, mut stacked) = (0, 0);
    for lane in c.lanes() {
        for depth in 0..lane.depth_count() {
            for z in lane.zones(depth).iter() {
                if sites.contains(&z.location) {
                    total += 1;
                    stacked += usize::from(lane.zone_callstack(z).is_some());
                }
            }
        }
    }
    (total, stacked)
}

#[test]
fn sampled_callsite_captures_stacks_only_for_sampled_zones() {
    let (p, _s) = profiler();
    // Правила раньше первого выполнения: выборка 1/4 и стек у зоны с
    // текстом; простая зона объявляет стек макросом.
    set_callsite_state_by_name("cs_sampled*", CallsiteState::Sampled(4));
    set_callsite_stack_by_name("cs_sampled_text", CallsiteStack::Default);
    const N: usize = 2000;
    let before = callstack::stats().captures;
    deep(5, &mut || {
        for i in 0..N {
            let _z = profile_scope!("cs_sampled", callstack);
            let _t = profile_scope!("cs_sampled_text", "row {}", i);
        }
    });
    let captures = callstack::stats().captures - before;
    let c = history(p);
    let (total, stacked) = zones_of(&c, &["cs_sampled", "cs_sampled_text"]);
    assert_eq!(total, stacked, "записанные зоны — со стеком");
    assert!(
        (700..1300).contains(&total),
        "выборка 1/4 из {N} × 2 (≈ 1000): записано {total}"
    );
    assert_eq!(
        captures, total as u64,
        "стек захвачен только у попавших в выборку зон"
    );
    prof_core::clear_callsite_rules();
}
