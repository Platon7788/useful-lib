//! Имя потока ОС для пути хука (`NtQueryInformationThread`, без `std` и
//! без выделений).

use prof_alloc::__unwind::os_thread_name;

#[test]
fn os_thread_name_is_available_without_std() {
    let name = std::thread::Builder::new()
        .name("имя-потока-ос".into())
        .spawn(os_thread_name)
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(name, "имя-потока-ос");
}
