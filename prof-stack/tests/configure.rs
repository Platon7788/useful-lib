//! Размеры таблицы стеков процесса задаются до её заведения
//! (`prof_stack::configure`): предел адресов и стеков действует, после
//! заведения размеры не меняются. Свой процесс: таблица — одна.

use prof_stack::{AlreadyCreated, StackTableConfig};

#[test]
fn sizes_are_taken_at_first_use_and_frozen_after() {
    assert_eq!(prof_stack::config(), StackTableConfig::DEFAULT);
    let wanted = StackTableConfig {
        max_stacks: 1 << 10,
        max_frames: 1 << 10,
    };
    // Несколько вызовов до заведения — действует последний; допустимые
    // значения приводятся.
    prof_stack::configure(StackTableConfig {
        max_stacks: 5,
        max_frames: 7,
    })
    .unwrap();
    assert_eq!(prof_stack::configure(wanted), Ok(wanted));
    assert_eq!(
        prof_stack::configure(StackTableConfig {
            max_stacks: u32::MAX,
            max_frames: 0,
        })
        .unwrap()
        .max_stacks,
        prof_stack::MAX_STACKS
    );
    prof_stack::configure(wanted).unwrap();
    assert!(prof_stack::table_if_ready().is_none());

    let t = prof_stack::table();
    assert_eq!((t.max_stacks(), t.max_frames()), (1 << 10, 1 << 10));
    assert_eq!(prof_stack::config(), wanted);
    assert_eq!(
        prof_stack::configure(StackTableConfig::DEFAULT),
        Err(AlreadyCreated),
        "после заведения — поздно"
    );
    assert_eq!(prof_stack::config(), wanted);

    // Предел арены: 1024 адреса — десять стеков по сто адресов.
    let mut with_id = 0;
    for k in 0..30u64 {
        let frames: Vec<u64> = (0..100).map(|i| (k << 20) | (i + 1)).collect();
        if t.intern(&frames) != 0 {
            with_id += 1;
        }
    }
    assert_eq!(with_id, 10);
    let s = prof_stack::stats();
    // Первый не поместившийся стек получил id (запись пропущена).
    assert_eq!(s.stacks, 11);
    assert_eq!(
        s.dropped, 20,
        "остальные — без стека, счёт для предупреждения"
    );
    assert_eq!((s.max_stacks, s.max_frames), (1 << 10, 1 << 10));
}
