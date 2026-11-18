use crate::*;
use std::{
    collections::HashSet,
    ffi::c_void,
    ptr::{self, NonNull},
    sync::Arc,
};
use syscalls::*;

fn nt(operation: &'static str, status: i32) -> Error {
    Error {
        operation,
        kind: ErrorKind::Nt {
            status,
            create_state: None,
        },
    }
}
fn success(operation: &'static str, status: i32) -> Result<()> {
    if NT_SUCCESS(status) {
        Ok(())
    } else {
        Err(nt(operation, status))
    }
}
fn current() -> HANDLE {
    usize::MAX as HANDLE
}

#[derive(Debug)]
struct Owned(NonNull<c_void>, bool);
// SAFETY: kernel handles are process-wide values, not Rust memory pointers.
// Ownership is shared only by Arc and the final owner closes exactly once.
unsafe impl Send for Owned {}
// SAFETY: operations use independent syscall output buffers and do not mutate
// the handle value. Concurrent process observation is supported by NT.
unsafe impl Sync for Owned {}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: only an owned, successful kernel handle is wrapped here.
        unsafe {
            nt_close(self.0.as_ptr());
        }
    }
}

/// An owned kernel handle; cloning shares ownership, duplicating creates a new
/// kernel handle. The destructor calls NtClose, never a target operation.
#[derive(Clone, Debug)]
pub struct Handle(Arc<Owned>);
impl Handle {
    /// Take ownership of a real kernel handle, excluding pseudo-handles.
    ///
    /// # Safety
    /// The handle must be valid, exclusively owned by the caller, and must
    /// not be closed or transferred elsewhere after this call succeeds.
    pub unsafe fn from_raw_owned(raw: usize) -> Result<Self> {
        if raw == 0 || raw >= usize::MAX - 15 {
            return Err(Error::input("invalid owned handle"));
        }
        Ok(Self(Arc::new(Owned(
            NonNull::new(raw as HANDLE).unwrap(),
            false,
        ))))
    }
    pub fn as_raw(&self) -> usize {
        self.raw() as usize
    }
    fn raw(&self) -> HANDLE {
        self.0.0.as_ptr()
    }
    pub fn try_duplicate(&self) -> Result<Self> {
        self.duplicate(false)
    }
    pub fn inheritable_duplicate(&self) -> Result<Self> {
        self.duplicate(true)
    }
    fn duplicate(&self, inheritable: bool) -> Result<Self> {
        let mut handle = ptr::null_mut();
        // SAFETY: source is borrowed while cloning; destination is our own
        // process and receives one separately owned handle, same access (2).
        let status = unsafe {
            nt_duplicate_object(
                current(),
                self.raw(),
                current(),
                &mut handle,
                0,
                if inheritable { OBJ_INHERIT } else { 0 },
                2,
            )
        };
        success("NtDuplicateObject", status)?;
        // SAFETY: successful duplication transfers this unique real handle.
        let pointer = NonNull::new(handle)
            .ok_or_else(|| Error::malformed("duplication returned a null handle"))?;
        Ok(Self(Arc::new(Owned(pointer, inheritable))))
    }
}

/// A stable process object, not a PID lookup. Drop closes the owned handle.
#[derive(Debug)]
pub struct Process {
    handle: Handle,
    identity: ProcessIdentity,
}

impl Process {
    pub fn spawn(options: &LaunchOptions) -> Result<Self> {
        let mut suspended = Self::spawn_suspended(options)?;
        if let Err(error) = suspended.resume() {
            // Failure before returning a runnable child rolls back our own
            // creation transaction; no already-returned process is killed.
            let _ = suspended.process.terminate(0xc0000001u32 as i32);
            return Err(error);
        }
        Ok(suspended.into_process())
    }

    pub fn spawn_suspended(options: &LaunchOptions) -> Result<SuspendedProcess> {
        let mut parameters = crate::parameters::Parameters::new(options)?;
        let mut inherited = options.inherit_handles.clone();
        if let Some(streams) = &options.standard_handles {
            inherited.extend(
                [
                    streams.stdin.as_ref(),
                    streams.stdout.as_ref(),
                    streams.stderr.as_ref(),
                ]
                .into_iter()
                .flatten()
                .cloned(),
            );
            parameters.set_standard_handles(streams);
        }
        inherited.sort_by_key(Handle::as_raw);
        inherited.dedup_by_key(|h| h.as_raw());
        if inherited.len() > 4096 {
            return Err(Error::input("handle allow-list exceeds 4096 entries"));
        }
        if inherited.iter().any(|h| !h.0.1) {
            return Err(Error::input(
                "allow-list handles must be private inheritable duplicates",
            ));
        }
        let raw_inherited: Vec<_> = inherited.iter().map(Handle::raw).collect();
        #[repr(C)]
        struct Attributes {
            length: usize,
            values: [PS_ATTRIBUTE; 3],
        }
        // SAFETY: zero is a valid starting state for the integer/pointer ABI
        // members. Size and State are set before handing it to the kernel.
        let mut info: PS_CREATE_INFO = unsafe { std::mem::zeroed() };
        info.Size = std::mem::size_of::<PS_CREATE_INFO>();
        info.State = PS_CREATE_INITIAL_STATE;
        // PHNT ntpsapi.h init-flag bits:
        //   0x01 WriteOutputOnExit · 0x02 DetectManifest
        //   0x04 IFEOSkipDebugger · 0x08 IFEODoNotPropagateKeyState
        // We only request DetectManifest so the kernel resolves a side-by-side
        // manifest and reports it in SuccessState.{ManifestAddress,ManifestSize}.
        const PS_CREATE_INIT_FLAGS_DETECT_MANIFEST: syscalls::ULONG = 0x02;
        // Write only the input member. Replacing the entire union with its
        // smaller InitState member would copy an uninitialized tail over the
        // zeroed output slots. NT can leave those optional handles untouched;
        // cleanup must not mistake stale stack bytes for owned handles.
        info.Data.InitState = PS_CREATE_INIT_STATE {
            InitFlags: PS_CREATE_INIT_FLAGS_DETECT_MANIFEST,
            AdditionalFileAccess: 0,
        };
        let mut client_id = CLIENT_ID {
            UniqueProcess: ptr::null_mut(),
            UniqueThread: ptr::null_mut(),
        };
        let image_length = (parameters.image_nt.len() - 1) * 2;
        let mut attributes = Attributes {
            length: std::mem::size_of::<usize>() + 2 * std::mem::size_of::<PS_ATTRIBUTE>(),
            values: [
                PS_ATTRIBUTE {
                    Attribute: PS_ATTRIBUTE_IMAGE_NAME,
                    Size: image_length,
                    Value: parameters.image_nt.as_ptr() as usize,
                    ReturnLength: ptr::null_mut(),
                },
                PS_ATTRIBUTE {
                    Attribute: PS_ATTRIBUTE_CLIENT_ID,
                    Size: std::mem::size_of::<CLIENT_ID>(),
                    Value: (&mut client_id as *mut CLIENT_ID) as usize,
                    ReturnLength: ptr::null_mut(),
                },
                PS_ATTRIBUTE {
                    Attribute: PS_ATTRIBUTE_HANDLE_LIST,
                    Size: raw_inherited.len() * std::mem::size_of::<HANDLE>(),
                    Value: raw_inherited.as_ptr() as usize,
                    ReturnLength: ptr::null_mut(),
                },
            ],
        };
        if !inherited.is_empty() {
            // Compute from the ABI members, not `size_of::<Attributes>()`:
            // the latter would include any trailing padding Rust decides to
            // add to the repr(C) struct, which the kernel would then read as
            // an extra bogus PS_ATTRIBUTE entry.
            attributes.length =
                std::mem::size_of::<usize>() + 3 * std::mem::size_of::<PS_ATTRIBUTE>();
        }
        let (mut process, mut thread) = (ptr::null_mut(), ptr::null_mut());
        let process_access = PROCESS_QUERY_INFORMATION
            | PROCESS_VM_READ
            | PROCESS_TERMINATE
            | PROCESS_SUSPEND_RESUME
            | SYNCHRONIZE;
        // SAFETY: all counted buffers and output locations live until the
        // syscall returns; the attribute header exposes only initialized
        // entries. Creation is always suspended until ownership is established.
        let status = unsafe {
            nt_create_user_process(
                &mut process,
                &mut thread,
                process_access,
                THREAD_SUSPEND_RESUME | THREAD_QUERY_INFORMATION | SYNCHRONIZE,
                ptr::null_mut(),
                ptr::null_mut(),
                if inherited.is_empty() {
                    0
                } else {
                    PROCESS_CREATE_FLAGS_INHERIT_HANDLES
                },
                THREAD_CREATE_FLAGS_CREATE_SUSPENDED,
                parameters.as_mut_ptr(),
                &mut info,
                (&mut attributes as *mut Attributes).cast::<PS_ATTRIBUTE_LIST>(),
            )
        };
        // Kernel creation-info output can own file/section/key handles even
        // when process creation failed. Close only the active state's fields.
        close_create_info(&info);
        if !NT_SUCCESS(status) {
            close_returned(process);
            close_returned(thread);
            return Err(Error {
                operation: "NtCreateUserProcess",
                kind: ErrorKind::Nt {
                    status,
                    create_state: Some(info.State),
                },
            });
        }
        // SAFETY: success transfers ownership of the two newly created handles.
        let process_handle = unsafe { Handle::from_raw_owned(process as usize) }?;
        // SAFETY: the primary thread is a separate exclusively owned handle.
        // On failure, the child process is already created and suspended, so
        // we must terminate it before dropping `process_handle` — otherwise
        // the Drop close only releases our reference and the suspended child
        // leaks as an orphan.
        let thread_handle = match unsafe { Handle::from_raw_owned(thread as usize) } {
            Ok(handle) => handle,
            Err(error) => {
                // SAFETY: terminates the child we just created; `process_handle`
                // still owns a valid process reference until it is dropped.
                unsafe {
                    nt_terminate_process(process_handle.raw(), 0xc0000001u32 as i32);
                }
                return Err(error);
            }
        };
        let identity = match identity(&process_handle) {
            Ok(identity) => identity,
            Err(error) => {
                // SAFETY: rollback only terminates the still-suspended child
                // created above; process_handle keeps its identity stable.
                unsafe {
                    nt_terminate_process(process_handle.raw(), 0xc0000001u32 as i32);
                }
                return Err(error);
            }
        };
        Ok(SuspendedProcess {
            process: Self {
                handle: process_handle,
                identity,
            },
            primary_thread: thread_handle,
            resumed: false,
        })
    }

    pub fn open(
        pid: u32,
        access: ProcessAccess,
        expected: Option<ProcessIdentity>,
    ) -> Result<Self> {
        if pid == 0 {
            return Err(Error::input("PID zero is not an ordinary process"));
        }
        let mut handle = ptr::null_mut();
        let mut cid = CLIENT_ID {
            UniqueProcess: pid as usize as HANDLE,
            UniqueThread: ptr::null_mut(),
        };
        let mut attributes = OBJECT_ATTRIBUTES::default();
        // SAFETY: initialized attributes/client ID and exclusive output buffer;
        // the caller explicitly selected access rights.
        success("NtOpenProcess", unsafe {
            nt_open_process(&mut handle, access.0, &mut attributes, &mut cid)
        })?;
        // SAFETY: successful open transfers one unique owned handle.
        let handle = unsafe { Handle::from_raw_owned(handle as usize) }?;
        let identity = identity(&handle)?;
        if let Some(expected) = expected.filter(|wanted| *wanted != identity) {
            return Err(Error {
                operation: "open process",
                kind: ErrorKind::IdentityMismatch {
                    expected,
                    actual: identity,
                },
            });
        }
        Ok(Self { handle, identity })
    }

    pub fn pid(&self) -> u32 {
        self.identity.pid
    }
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }
    /// Full executable path through the documented, read-only Windows API.
    /// Default query access suffices. This does not read remote memory.
    pub fn image_path(&self) -> Result<PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryFullProcessImageNameW(
                process: HANDLE,
                flags: u32,
                path: *mut u16,
                size: *mut u32,
            ) -> i32;
        }
        let mut buffer = vec![0u16; 32768];
        let mut size = buffer.len() as u32;
        // SAFETY: retained process handle and a writable UTF-16 buffer whose
        // capacity is supplied in characters; flags request a Win32 path.
        let ok = unsafe {
            QueryFullProcessImageNameW(self.handle.raw(), 0, buffer.as_mut_ptr(), &mut size)
        };
        if ok == 0 {
            return Err(Error::io(
                "QueryFullProcessImageNameW",
                std::io::Error::last_os_error(),
            ));
        }
        if size == 0 || size as usize >= buffer.len() {
            return Err(Error::input("invalid executable path length"));
        }
        Ok(PathBuf::from(OsString::from_wide(&buffer[..size as usize])))
    }
    pub fn handle(&self) -> &Handle {
        &self.handle
    }
    pub fn try_duplicate(&self) -> Result<Self> {
        Ok(Self {
            handle: self.handle.try_duplicate()?,
            identity: self.identity,
        })
    }
    pub fn architecture(&self) -> Result<Architecture> {
        let wow: usize = query(&self.handle, PROCESS_WOW64_INFORMATION_CLASS)?;
        if wow != 0 {
            return Ok(Architecture::X86);
        }
        #[cfg(target_arch = "x86_64")]
        {
            Ok(Architecture::X64)
        }
        #[cfg(target_arch = "x86")]
        {
            let own = query_raw::<usize>(current(), PROCESS_WOW64_INFORMATION_CLASS)?;
            Ok(if own != 0 {
                Architecture::X64
            } else {
                Architecture::X86
            })
        }
    }
    pub fn try_wait(&self) -> Result<Option<ExitStatus>> {
        self.wait_slice(Duration::ZERO)
    }
    pub fn wait(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<WaitOutcome<ExitStatus>> {
        wait_loop(timeout, cancel, |slice| self.wait_slice(slice))
    }
    fn wait_slice(&self, timeout: Duration) -> Result<Option<ExitStatus>> {
        let nanos = timeout.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
        let mut relative = -nanos;
        // SAFETY: self owns the process handle and relative is a live signed
        // NT relative timeout; a zero timeout is a nonblocking observation.
        let status = unsafe { nt_wait_for_single_object(self.handle.raw(), 0, &mut relative) };
        match status {
            STATUS_TIMEOUT => Ok(None),
            STATUS_SUCCESS => {
                let basic: PROCESS_BASIC_INFORMATION =
                    query(&self.handle, PROCESS_BASIC_INFORMATION_CLASS)?;
                Ok(Some(ExitStatus(basic.ExitStatus)))
            }
            other => Err(nt("NtWaitForSingleObject", other)),
        }
    }
    pub fn terminate(&self, status: i32) -> Result<()> {
        // SAFETY: operation targets the retained process object, never a PID
        // reopened after an asynchronous wait.
        success("NtTerminateProcess", unsafe {
            nt_terminate_process(self.handle.raw(), status)
        })
    }
    pub fn suspend(&self) -> Result<()> {
        // SAFETY: self owns a process handle; access is enforced by NT.
        success("NtSuspendProcess", unsafe {
            nt_suspend_process(self.handle.raw())
        })
    }
    pub fn resume(&self) -> Result<()> {
        // SAFETY: self owns a process handle; access is enforced by NT.
        success("NtResumeProcess", unsafe {
            nt_resume_process(self.handle.raw())
        })
    }
    /// Read exactly the requested bytes, returning an error on a partial read.
    pub fn read_memory(&self, address: u64, output: &mut [u8]) -> Result<()> {
        if output.is_empty() {
            return Ok(());
        }
        let address = usize::try_from(address)
            .map_err(|_| Error::input("address does not fit this host architecture"))?;
        address
            .checked_add(output.len())
            .ok_or_else(|| Error::input("read range overflows address space"))?;
        let mut count = 0;
        // SAFETY: the target address is not dereferenced by Rust; NT validates
        // it and writes only to the borrowed output slice of the supplied size.
        success("NtReadVirtualMemory", unsafe {
            nt_read_virtual_memory(
                self.handle.raw(),
                address as *mut c_void,
                output.as_mut_ptr().cast(),
                output.len(),
                &mut count,
            )
        })?;
        if count != output.len() {
            return Err(Error {
                operation: "NtReadVirtualMemory",
                kind: ErrorKind::PartialRead {
                    expected: output.len(),
                    actual: count,
                },
            });
        }
        Ok(())
    }
    fn number(&self, address: u64, width: usize) -> Result<u64> {
        let mut bytes = [0; 8];
        self.read_memory(address, &mut bytes[..width])?;
        Ok(u64::from_le_bytes(bytes))
    }
    pub fn probe_startup(&self, requirements: &StartupRequirements) -> Result<StartupState> {
        requirements.validate()?;
        if let Some(status) = self.try_wait()? {
            return Ok(StartupState::Exited(status));
        }
        let arch = self.architecture()?;
        let (width, ldr_offset, list_offset, base_name_offset, buffer_offset) = match arch {
            Architecture::X86 => (4, 0x0c, 0x14, 0x24, 0x28),
            Architecture::X64 => (8, 0x18, 0x20, 0x48, 0x50),
        };
        if width > std::mem::size_of::<usize>() {
            return Err(Error {
                operation: "observe startup",
                kind: ErrorKind::NotSupported,
            });
        }
        let peb = if arch == Architecture::X86 {
            let wow: usize = query(&self.handle, PROCESS_WOW64_INFORMATION_CLASS)?;
            if wow != 0 {
                wow as u64
            } else {
                let basic: PROCESS_BASIC_INFORMATION =
                    query(&self.handle, PROCESS_BASIC_INFORMATION_CLASS)?;
                basic.PebBaseAddress as u64
            }
        } else {
            let basic: PROCESS_BASIC_INFORMATION =
                query(&self.handle, PROCESS_BASIC_INFORMATION_CLASS)?;
            basic.PebBaseAddress as u64
        };
        if peb == 0 {
            return Ok(StartupState::Pending);
        }
        let ldr = self.number(
            peb.checked_add(ldr_offset)
                .ok_or_else(|| Error::malformed("PEB address overflow"))?,
            width,
        )?;
        if ldr == 0 {
            return Ok(StartupState::Pending);
        }
        let initialized = self.number(
            ldr.checked_add(4)
                .ok_or_else(|| Error::malformed("loader address overflow"))?,
            1,
        )?;
        match initialized {
            0 => return Ok(StartupState::Pending),
            1 => {}
            _ => return Err(Error::malformed("invalid loader initialization flag")),
        }
        let mut missing: HashSet<_> = requirements
            .modules
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .collect();
        if missing.is_empty() {
            return Ok(StartupState::Ready);
        }
        let head = ldr
            .checked_add(list_offset)
            .ok_or_else(|| Error::malformed("module-list address overflow"))?;
        let mut entry = self.number(head, width)?;
        if entry == 0 {
            return Ok(StartupState::Pending);
        }
        let mut visited = HashSet::new();
        for _ in 0..requirements.max_modules {
            if entry == head {
                return Ok(StartupState::Pending);
            }
            if entry == 0 || entry % width as u64 != 0 || !visited.insert(entry) {
                return Err(Error::malformed("invalid or cyclic loader list"));
            }
            let add = |offset| {
                entry
                    .checked_add(offset)
                    .ok_or_else(|| Error::malformed("module entry address overflow"))
            };
            let length = self.number(add(base_name_offset)?, 2)? as usize;
            let pointer = self.number(add(buffer_offset)?, width)?;
            if length > 512 || !length.is_multiple_of(2) || (length != 0 && pointer == 0) {
                return Err(Error::malformed("invalid module basename"));
            }
            if length != 0 {
                let mut bytes = vec![0; length];
                self.read_memory(pointer, &mut bytes)?;
                let name: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect();
                // Requirements are ASCII. A legitimate non-ASCII basename
                // (including an unpaired UTF-16 surrogate) cannot match it.
                if name.iter().all(|&c| c < 128) {
                    let name: String = name
                        .iter()
                        .map(|&c| (c as u8 as char).to_ascii_lowercase())
                        .collect();
                    missing.remove(&name);
                    if missing.is_empty() {
                        return Ok(StartupState::Ready);
                    }
                }
            }
            entry = self.number(entry, width)?;
        }
        Err(Error::malformed("loader list exceeds its configured bound"))
    }
    pub fn wait_startup(
        &self,
        requirements: &StartupRequirements,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<WaitOutcome<StartupState>> {
        requirements.validate()?;
        wait_loop(timeout, cancel, |slice| {
            match self.probe_startup(requirements)? {
                StartupState::Pending => {
                    // NtWaitForSingleObject is both a bounded backoff and early
                    // exit notification; no busy polling or Win32 wait fallback.
                    Ok(self.wait_slice(slice)?.map(StartupState::Exited))
                }
                ready => Ok(Some(ready)),
            }
        })
    }
}

/// Explicit ownership of a newly suspended child and its primary thread.
/// Dropping it closes handles but does not kill or resume the child.
#[derive(Debug)]
pub struct SuspendedProcess {
    pub process: Process,
    primary_thread: Handle,
    resumed: bool,
}
impl SuspendedProcess {
    pub fn primary_thread_id(&self) -> Result<u32> {
        // The handle itself is the capability; a thread ID is not needed for
        // resume. Querying ThreadBasicInformation keeps diagnostics optional.
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Basic {
            exit: i32,
            teb: *mut c_void,
            cid: CLIENT_ID,
            affinity: usize,
            priority: i32,
            base_priority: i32,
        }
        // SAFETY: all members accept zero; this is writable ABI output only.
        let mut value: Basic = unsafe { std::mem::zeroed() };
        let mut length = 0;
        // SAFETY: initialized, correctly sized ThreadBasicInformation buffer.
        success("NtQueryInformationThread", unsafe {
            nt_query_information_thread(
                self.primary_thread.raw(),
                0,
                (&mut value as *mut Basic).cast(),
                std::mem::size_of::<Basic>() as u32,
                &mut length,
            )
        })?;
        u32::try_from(value.cid.UniqueThread as usize)
            .map_err(|_| Error::malformed("thread ID out of range"))
    }
    pub fn resume(&mut self) -> Result<()> {
        if self.resumed {
            return Err(Error::input(
                "primary thread was already resumed by this owner",
            ));
        }
        let mut previous = 0;
        // SAFETY: this is the retained primary-thread handle from creation.
        success("NtResumeThread", unsafe {
            nt_resume_thread(self.primary_thread.raw(), &mut previous)
        })?;
        self.resumed = true;
        Ok(())
    }
    pub fn into_process(self) -> Process {
        self.process
    }
}

fn identity(handle: &Handle) -> Result<ProcessIdentity> {
    let basic: PROCESS_BASIC_INFORMATION = query(handle, PROCESS_BASIC_INFORMATION_CLASS)?;
    let times: KERNEL_USER_TIMES = query(handle, PROCESS_TIMES_INFORMATION_CLASS)?;
    Ok(ProcessIdentity {
        pid: u32::try_from(basic.UniqueProcessId)
            .map_err(|_| Error::malformed("PID out of range"))?,
        created_at_100ns: times.CreateTime,
    })
}
// Only integer/raw-pointer ABI records are used as T. None have invalid bit
// patterns, and no reference into the kernel is returned to callers.
fn query<T: Copy>(handle: &Handle, class: u32) -> Result<T> {
    query_raw(handle.raw(), class)
}
fn query_raw<T: Copy>(handle: HANDLE, class: u32) -> Result<T> {
    // SAFETY: callers instantiate only the all-bit-pattern-valid ABI records
    // documented above; zero initialization makes short outputs detectable.
    let mut value: T = unsafe { std::mem::zeroed() };
    let mut length = 0;
    // SAFETY: output has precisely the size passed to NT and stays alive.
    success("NtQueryInformationProcess", unsafe {
        nt_query_information_process(
            handle,
            class,
            (&mut value as *mut T).cast(),
            std::mem::size_of::<T>() as u32,
            &mut length,
        )
    })?;
    if length as usize != std::mem::size_of::<T>() {
        return Err(Error::malformed(
            "unexpected process-information output size",
        ));
    }
    Ok(value)
}
fn close_returned(handle: HANDLE) {
    if !handle.is_null() && (handle as usize) < usize::MAX - 15 {
        // SAFETY: callers supply only handles transferred by a creation call.
        unsafe {
            nt_close(handle);
        }
    }
}
fn close_create_info(info: &PS_CREATE_INFO) {
    // SAFETY: State selects the active union member populated by the kernel.
    unsafe {
        match info.State {
            PS_CREATE_FAIL_ON_SECTION_CREATE => close_returned(info.Data.FailSectionFileHandle),
            PS_CREATE_FAIL_EXE_NAME => close_returned(info.Data.ExeNameIFEOKey),
            PS_CREATE_SUCCESS => {
                close_returned(info.Data.SuccessState.FileHandle);
                close_returned(info.Data.SuccessState.SectionHandle);
            }
            _ => {}
        }
    }
}
