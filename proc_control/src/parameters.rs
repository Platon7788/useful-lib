//! An owned, aligned, normalized parameter arena. No Rtl process-parameter
//! helpers are called; pointers refer to this arena or its owned environment.

use crate::{Environment, Error, LaunchOptions, Result};
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use syscalls::{RTL_USER_PROC_PARAMS_NORMALIZED, RTL_USER_PROCESS_PARAMETERS, UNICODE_STRING};

pub(crate) struct Parameters {
    arena: Box<[u64]>,
    _environment: Vec<u16>,
    pub image_nt: Vec<u16>,
}

fn wide(s: &OsStr) -> Result<Vec<u16>> {
    let text: Vec<_> = s.encode_wide().collect();
    if text.contains(&0) {
        return Err(Error::input("embedded NUL in launch string"));
    }
    if text.len() > 32766 {
        return Err(Error::input(
            "launch string exceeds UNICODE_STRING capacity",
        ));
    }
    Ok(text)
}

fn dos_path(path: &Path) -> PathBuf {
    let s = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let extended: Vec<_> = r"\\?\".encode_utf16().collect();
    let unc: Vec<_> = r"\\?\UNC\".encode_utf16().collect();
    if s.starts_with(&unc) {
        PathBuf::from(OsString::from_wide(
            &[
                r"\\".encode_utf16().collect::<Vec<_>>(),
                s[unc.len()..].to_vec(),
            ]
            .concat(),
        ))
    } else if s.starts_with(&extended) {
        PathBuf::from(OsString::from_wide(&s[extended.len()..]))
    } else {
        path.into()
    }
}

pub(crate) fn quote_argument(s: &[u16], out: &mut Vec<u16>) {
    out.push(b'"' as u16);
    let mut slashes = 0;
    for &c in s {
        if c == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        if c == b'"' as u16 {
            out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
        } else {
            out.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        }
        slashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    out.push(b'"' as u16);
}

fn environment(input: &Environment) -> Result<Vec<u16>> {
    let entries: Vec<_> = match input {
        Environment::Inherit => std::env::vars_os().collect(),
        Environment::Empty => vec![],
        Environment::Explicit(entries) => entries.clone(),
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut encoded = Vec::new();
    for (key, value) in entries {
        let name = wide(&key)?;
        let value = wide(&value)?;
        // cmd.exe also publishes hidden '=ExitCode' entries in addition to
        // per-drive '=C:' CWD entries. Preserve those on inherited snapshots.
        let hidden = matches!(input, Environment::Inherit)
            && name.len() > 1
            && name[0] == b'=' as u16
            && !name[1..].contains(&(b'=' as u16));
        if name.is_empty() || (!hidden && name.contains(&(b'=' as u16))) {
            return Err(Error::input("invalid environment key"));
        }
        let key = String::from_utf16(&name)
            .map_err(|_| Error::input("environment keys must be valid Unicode"))?
            .to_uppercase();
        if !seen.insert(key.clone()) {
            return Err(Error::input("duplicate case-insensitive environment key"));
        }
        let mut entry = name;
        entry.push(b'=' as u16);
        entry.extend(value);
        entry.push(0);
        encoded.push((key, entry));
    }
    encoded.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = Vec::new();
    for (_, entry) in encoded {
        result.extend(entry);
    }
    result.push(0);
    if result.len() == 1 {
        result.push(0);
    }
    if result.len() > 8 * 1024 * 1024 {
        return Err(Error::input("environment exceeds 16 MiB"));
    }
    Ok(result)
}

impl Parameters {
    pub fn new(options: &LaunchOptions) -> Result<Self> {
        if options.executable.as_os_str().is_empty() {
            return Err(Error::input("executable path is empty"));
        }
        let absolute = std::fs::canonicalize(&options.executable)
            .map_err(|e| Error::io("resolve executable", e))?;
        let exe = dos_path(&absolute);
        let cwd = match &options.current_directory {
            Some(path) => dos_path(
                &std::fs::canonicalize(path)
                    .map_err(|e| Error::io("resolve current directory", e))?,
            ),
            None => exe
                .parent()
                .ok_or_else(|| Error::input("executable has no parent directory"))?
                .to_path_buf(),
        };
        if !cwd.is_dir() {
            return Err(Error::input("current directory is not a directory"));
        }
        let image = wide(exe.as_os_str())?;
        let mut image_nt: Vec<u16> = if image.starts_with(&[b'\\' as u16, b'\\' as u16]) {
            r"\??\UNC\"
                .encode_utf16()
                .chain(image[2..].iter().copied())
                .collect()
        } else {
            r"\??\"
                .encode_utf16()
                .chain(image.iter().copied())
                .collect()
        };
        if image_nt.len() > 32766 {
            return Err(Error::input("NT image path is too long"));
        }
        let mut command = Vec::new();
        quote_argument(&image, &mut command);
        for argument in &options.arguments {
            command.push(b' ' as u16);
            quote_argument(&wide(argument)?, &mut command);
        }
        if command.len() > 32766 {
            return Err(Error::input("command line exceeds UNICODE_STRING capacity"));
        }
        let mut directory = wide(cwd.as_os_str())?;
        if directory.last() != Some(&(b'\\' as u16)) {
            directory.push(b'\\' as u16);
        }
        let system_root = std::env::var_os("SystemRoot")
            .ok_or_else(|| Error::input("parent environment has no SystemRoot"))?;
        let mut dlls = exe.parent().unwrap().as_os_str().to_os_string();
        dlls.push(";");
        dlls.push(Path::new(&system_root).join("System32"));
        dlls.push(";");
        dlls.push(&system_root);
        let strings = [
            directory,
            wide(&dlls)?,
            image,
            command,
            Vec::new(),
            r"WinSta0\Default".encode_utf16().collect(),
        ];
        for s in &strings {
            if s.len() > 32766 {
                return Err(Error::input("parameter string is too long"));
            }
        }
        let aligned = |n: usize| (n + 7) & !7;
        let bytes = aligned(std::mem::size_of::<RTL_USER_PROCESS_PARAMETERS>())
            + strings
                .iter()
                .map(|s| aligned((s.len() + 1) * 2))
                .sum::<usize>();
        let mut arena = vec![0u64; bytes / 8].into_boxed_slice();
        let mut env = environment(&options.environment)?;
        let base = arena.as_mut_ptr().cast::<u8>();
        // SAFETY: the u64 arena is aligned for the repr(C) parameter type,
        // large enough, zero-initialized, and exclusively owned here.
        let parameters = unsafe { &mut *base.cast::<RTL_USER_PROCESS_PARAMETERS>() };
        parameters.Length = bytes as u32;
        parameters.MaximumLength = bytes as u32;
        parameters.Flags = RTL_USER_PROC_PARAMS_NORMALIZED;
        // Detached console semantics; GUI images create their own windows.
        parameters.ConsoleHandle = usize::MAX as syscalls::HANDLE;
        parameters.Environment = env.as_mut_ptr().cast();
        parameters.EnvironmentSize = env.len() * 2;
        let mut offset = aligned(std::mem::size_of::<RTL_USER_PROCESS_PARAMETERS>());
        let mut fields = Vec::new();
        for string in &strings {
            // SAFETY: byte count and each aligned offset were included in
            // the arena allocation; these strings cannot overlap the header.
            let pointer = unsafe { base.add(offset).cast::<u16>() };
            // SAFETY: exclusive initialized destination of string.len()+1
            // u16s; the trailing NUL is already zero from arena allocation.
            unsafe {
                std::ptr::copy_nonoverlapping(string.as_ptr(), pointer, string.len());
            }
            fields.push(UNICODE_STRING {
                Length: (string.len() * 2) as u16,
                MaximumLength: ((string.len() + 1) * 2) as u16,
                Buffer: pointer,
            });
            offset += aligned((string.len() + 1) * 2);
        }
        parameters.CurrentDirectory.DosPath = fields[0];
        parameters.DllPath = fields[1];
        parameters.ImagePathName = fields[2];
        parameters.CommandLine = fields[3];
        parameters.WindowTitle = fields[4];
        parameters.DesktopInfo = fields[5];
        image_nt.push(0);
        Ok(Self {
            arena,
            _environment: env,
            image_nt,
        })
    }
    pub fn as_mut_ptr(&mut self) -> syscalls::PVOID {
        self.arena.as_mut_ptr().cast()
    }
    pub fn set_standard_handles(&mut self, streams: &crate::StandardHandles) {
        // SAFETY: the arena has the same exclusive, initialized header as at
        // construction; modifying integer/handle fields does not move buffers.
        let p = unsafe {
            &mut *self
                .arena
                .as_mut_ptr()
                .cast::<RTL_USER_PROCESS_PARAMETERS>()
        };
        p.StandardInput = streams
            .stdin
            .as_ref()
            .map_or(std::ptr::null_mut(), |h| h.as_raw() as syscalls::HANDLE);
        p.StandardOutput = streams
            .stdout
            .as_ref()
            .map_or(std::ptr::null_mut(), |h| h.as_raw() as syscalls::HANDLE);
        p.StandardError = streams
            .stderr
            .as_ref()
            .map_or(std::ptr::null_mut(), |h| h.as_raw() as syscalls::HANDLE);
        p.WindowFlags |= 0x100; // STARTF_USESTDHANDLES
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoting_preserves_empty_quotes_and_trailing_backslashes() {
        for (input, expected) in [
            ("", "\"\""),
            ("a b", "\"a b\""),
            ("a\"b", "\"a\\\"b\""),
            ("a\\", "\"a\\\\\""),
        ] {
            let mut out = vec![];
            quote_argument(&input.encode_utf16().collect::<Vec<_>>(), &mut out);
            assert_eq!(String::from_utf16(&out).unwrap(), expected);
        }
    }
    #[test]
    fn environment_rejects_nuls_duplicates_and_ambiguous_keys() {
        assert_eq!(environment(&Environment::Empty).unwrap(), [0, 0]);
        for pairs in [
            vec![("a".into(), "1".into()), ("A".into(), "2".into())],
            vec![("a=b".into(), "1".into())],
            vec![("a".into(), "x\0y".into())],
        ] {
            assert!(environment(&Environment::Explicit(pairs)).is_err());
        }
    }
}
