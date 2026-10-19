#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDesktopWindow() -> *mut core::ffi::c_void;
    }
    // SAFETY: documented read-only GUI API in an ordinary child fixture.
    // A GUI-subsystem image must initialize user32 successfully after creation.
    let window = unsafe { GetDesktopWindow() };
    std::process::exit(if window.is_null() { 37 } else { 0 });
}
#[cfg(not(windows))]
fn main() {}
