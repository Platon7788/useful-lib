#[capture_core::profile(name = "renamed-sync", arg = format_args!("{value}"), callstack = 8)]
pub fn sync(value: u32) -> u32 {
    value + 1
}

#[capture_core::profile(name = "renamed-async", callstack)]
pub async fn asynchronous(value: u32) -> u32 {
    value + 2
}

#[test]
fn renamed_dependency_compiles_all_paths() {
    assert_eq!(sync(3), 4);
    drop(asynchronous(3));
}
