//! A deliberately ordinary child for native integration tests. No module
//! activation or game dependency is involved.
#[cfg(windows)]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|s| s.to_str()) {
        Some("exit") => {
            let code: i32 = args[1].to_str().unwrap().parse().unwrap();
            std::process::exit(code);
        }
        Some("sleep") => std::thread::sleep(std::time::Duration::from_secs(60)),
        Some("report") => {
            use std::fmt::Write;
            use std::os::windows::ffi::OsStrExt;
            let hex = |s: &std::ffi::OsStr| {
                s.encode_wide()
                    .map(|c| format!("{c:04x}"))
                    .collect::<String>()
            };
            let mut report = String::new();
            writeln!(
                report,
                "cwd={}",
                hex(std::env::current_dir().unwrap().as_os_str())
            )
            .unwrap();
            writeln!(
                report,
                "env={}",
                hex(&std::env::var_os("PROC_CONTROL_TEST").unwrap_or_default())
            )
            .unwrap();
            for arg in &args[2..] {
                writeln!(report, "arg={}", hex(arg)).unwrap();
            }
            std::fs::write(&args[1], report).unwrap();
        }
        Some("signal") => {
            let handle = usize::from_str_radix(args[1].to_str().unwrap(), 16).unwrap();
            // SAFETY: integration test passes an explicitly inherited event
            // handle. This child only signals that event, then exits.
            let status =
                unsafe { syscalls::nt_set_event(handle as syscalls::HANDLE, std::ptr::null_mut()) };
            std::process::exit(if status >= 0 { 0 } else { 23 });
        }
        Some("stdout") => {
            use std::io::Write;
            std::io::stdout()
                .write_all(b"native standard output\n")
                .unwrap();
        }
        _ => std::process::exit(24),
    }
}
#[cfg(not(windows))]
fn main() {}
