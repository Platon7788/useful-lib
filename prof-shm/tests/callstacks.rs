//! Стеки зон, сообщений и ожиданий блокировок через транспорт (фаза 5b):
//! записи со стеком идут в блоках `DATA` как есть, определения стеков и
//! модулей — сообщениями `DEFS` (тот же журнал, что у стеков выделений).
//! Вьюер, подключившийся позже, получает определения стеков, заведённых
//! до его подключения, — у каждой зоны истории стек разрешается в адреса
//! и модули. Свой процесс: макросы пишет только установленный профайлер.

#![cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]

use std::hint::black_box;
use std::time::{Duration, Instant};

use prof_core::{CallstackConfig, CallstackId, Level, Profiler, profile_message, profile_scope};
use prof_shm::{ShmConfig, ShmProducer, ShmServer};

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[inline(never)]
fn early() {
    let _z = profile_scope!("shm_early", callstack);
    black_box(1);
}

#[inline(never)]
fn late() {
    let _z = profile_scope!("shm_late", callstack = 20);
    profile_message!(warn: "shm warn");
    black_box(2);
}

#[test]
fn zone_and_message_stacks_reach_a_late_viewer() {
    let p = prof_core::install(
        Profiler::builder()
            .enabled(true)
            .callstacks(CallstackConfig {
                messages: Some(Level::Warn),
                ..CallstackConfig::DEFAULT
            })
            .build(),
    )
    .unwrap();
    // История до подключения вьюера: стек заведён и отдан журналом
    // коллектору раньше, чем появился транспорт.
    let lobby = format!("prof.shm.cs.{}", std::process::id());
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            lobby: lobby.clone(),
            name: Some("shm-cs".into()),
            ..ShmConfig::default()
        },
    )
    .unwrap();
    for _ in 0..10 {
        early();
    }
    p.drain_now();
    let server = ShmServer::start(&lobby).unwrap();
    until("сессия", || !server.sessions().is_empty());
    let session = server.sessions()[0].clone();
    until("история отправлена", || {
        session.stats().backlog_done
    });
    for _ in 0..10 {
        late();
    }

    let resolved = |cap: &prof_core::Capture, name: &str| -> Option<(CallstackId, usize)> {
        let site = cap.locations().iter().position(|l| l.name == name)?;
        let site = prof_core::LocationId::from_raw(u32::try_from(site + 1).ok()?);
        let (lane, zone) = cap
            .lanes()
            .flat_map(|l| {
                (0..l.depth_count()).flat_map(move |d| l.zones(d).iter().map(move |z| (l, *z)))
            })
            .find(|(_, z)| z.location == site)?;
        let id = lane.zone_callstack(&zone)?;
        let frames = cap.callstack(id)?;
        cap.module_of(frames[0])?;
        Some((id, frames.len()))
    };
    until("стеки зон у вьюера", || {
        let cap = session.live().read();
        resolved(&cap, "shm_early").is_some() && resolved(&cap, "shm_late").is_some()
    });
    let cap = session.live().read();
    let (early_id, early_len) = resolved(&cap, "shm_early").unwrap();
    let (late_id, late_len) = resolved(&cap, "shm_late").unwrap();
    assert_ne!(early_id, late_id);
    // Глубина профайлера — 12 (стек потока теста может быть мельче),
    // своя — 20.
    assert!(
        (4..=12).contains(&early_len),
        "глубина профайлера: {early_len}"
    );
    assert!(
        (early_len..=20).contains(&late_len),
        "своя глубина: {late_len}"
    );
    // Первый кадр — функция с макросом.
    let f = prof_core::callstack::function_start(cap.callstack(late_id).unwrap()[0]);
    assert_eq!(f, Some(late as fn() as usize as u64));
    // Сообщение со стеком.
    until("сообщение со стеком", || {
        let cap = session.live().read();
        cap.lanes().any(|l| {
            l.messages().iter().any(|m| {
                l.message_text(m) == "shm warn"
                    && m.callstack != CallstackId::NONE
                    && cap.callstack(m.callstack).is_some()
            })
        })
    });
    assert_eq!(session.stats().lost_messages, 0);

    // Стек колсайта из вьюера (`CONTROL` kind 4): id — как у kind 1.
    let site = cap
        .locations()
        .iter()
        .position(|l| l.name == "shm_early")
        .map(|i| prof_core::LocationId::from_raw(u32::try_from(i + 1).unwrap()))
        .unwrap();
    session
        .send_control(prof_shm::Control::CallsiteStack(
            site,
            prof_core::CallsiteStack::Depth(3),
        ))
        .unwrap()
        .wait(xshm::Wait::Infinite)
        .unwrap();
    until(
        "стек колсайта задан вьюером",
        || prof_core::callsite_stack(site) == prof_core::CallsiteStack::Depth(3),
    );
    session
        .send_control(prof_shm::Control::CallsiteStack(
            prof_core::LocationId::from_raw(4_000_000),
            prof_core::CallsiteStack::Default,
        ))
        .unwrap()
        .wait(xshm::Wait::Infinite)
        .unwrap();
    until(
        "неизвестный колсайт отвергнут",
        || producer.stats().rejected_controls == 1,
    );
    assert_eq!(producer.stats().controls, 1);
    drop(producer);
}
