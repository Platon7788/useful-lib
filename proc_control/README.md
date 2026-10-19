# proc_control

Headless Windows x86/x64 process library. This iteration covers ordinary process
lifecycle: retained handles, explicit access rights, identity, bounded waits,
cooperative cancellation and structured diagnostics.

`Process::image_path()` obtains the executable path with the documented read-only
`QueryFullProcessImageNameW` API and the retained query handle. It preserves
UTF-16 paths, propagates OS errors and does not read remote memory.

```rust,no_run
use proc_control::{CancellationToken, Process, ProcessAccess, WaitOutcome};
use std::time::Duration;

# fn main() -> proc_control::Result<()> {
let process = Process::open(std::process::id(), ProcessAccess::default(), None)?;
match process.wait(Duration::from_millis(50), &CancellationToken::default())? {
    WaitOutcome::Ready(status) => println!("exit: {}", status.code()),
    WaitOutcome::TimedOut => println!("still running"),
    WaitOutcome::Cancelled => println!("wait cancelled"),
}
# Ok(())
# }
```

## Ownership and access

- `Process` retains the process object rather than reopening its PID for later
  operations. Pass an expected `ProcessIdentity` to `open` to reject PID reuse.
  `ErrorKind::IdentityMismatch` retains both expected and observed identities.
- Dropping a process only releases its handle. It does not terminate the process.
- Cloning `Handle` shares ownership; `try_duplicate` creates an independently
  owned kernel handle with the same permissions. Neither operation adds rights.
- Default access permits queries and waiting. Termination requires an explicit
  `ProcessAccess::default().with_terminate()` request and OS authorization.
  `requested_mask()` is diagnostic input, not a claim that access was granted.
- Cancellation is shared between token clones and is permanent. It cancels the
  wait, not the process. Use a new token for a subsequent independent wait.
- Waits observe cancellation between slices of at most 25 ms; scheduler delays
  mean this is not a hard response-time guarantee. Zero timeout performs a
  nonblocking observation unless the token was already cancelled.
- Exit codes retain all 32 bits. Exit code 259 can represent a completed process;
  liveness is determined by waiting on the handle.
- Errors retain the operation and original status. `nt_status()` and
  `is_access_denied()` support handling errors without parsing display text;
  I/O errors retain their original `source()`.

The existing backend uses the sibling `syscalls` crate. This lifecycle iteration
does not change that backend, launch mechanics, remote-memory observation, or
application integration. Those other APIs are outside this iteration's validation.
No claims are made about resistance to interception.

## Validation

Ordinary lifecycle tests use `std::process::Command` to start owned test children;
no separately built fixtures are required:

```powershell
cargo test -p proc_control --offline
cargo clippy -p proc_control --all-targets --offline -- -D warnings
cargo test -p proc_control --offline --target i686-pc-windows-msvc
```

The older creation/startup integration suite requires `--features test-fixture`.
Its cross-architecture case is explicitly ignored by default because it needs a
separately built i686 fixture. Unsupported platforms return `NotSupported`.

## Review status (2026-10-19)

Ordinary lifecycle and its diagnostics were reviewed. The unsupported backend
now prevents construction of fictitious process/handle values; its rejection
contract is tested on the Windows host as well. This does not substitute for a
build on another operating system.

The review ran against modified local sibling `syscalls-rust` ABI definitions.
Preservation commits of these working trees are WIP checkpoints and do not
establish release approval or a reproducible build from published repositories.
Creation, remote-memory/startup APIs and their dependency changes are outside
this lifecycle review. The complete crate has not received release approval.
