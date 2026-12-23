# prof-shm

Live transport of `prof-core` recordings from an application to an external
viewer over shared memory (`xshm`, SPEC §7). Windows only (like xshm); on
other targets the crate is empty.

## Build

Requires xshm 1.2 and the shared xipc C core, version 2.3 or a later 2.x.
The Rust dependency is the canonical sibling `../../xshm`; C sources live
in `xhook/ipc`. Set exactly one build input:

```powershell
$env:XIPC_SOURCE_DIR = 'D:/GitHub/VsProjects/xhook/ipc'
# Or XIPC_SDK_PREFIX pointing to an installed hosted Release SDK.
cargo test -p prof-shm -- --test-threads=1
```

The SDK must match the target architecture and Rust's static/dynamic CRT
setting. CMake and MSVC are required for the source build.

`Session::send_control` returns `CommandCompletion`: queue admission and
the actual C send result are separate. Drop the receipt for asynchronous
submission, or use `wait_timeout` outside transport callbacks. A timeout
or dropping the receipt does not cancel the command. `last_error` returns
`Option<Arc<ShmError>>`, preserving the underlying error without copying it.
If the viewer's own transport fails, every streaming session ends as `Exited`,
`set_on_change` fires and `send_control` returns `WorkerFailed` with the cause;
create a new `ShmServer` to accept producers again.
Transport workers inherit the profiler's thread startup hook.
Serialized messages transfer their Vec allocation into the worker queue without
an extra payload copy. Backpressure returns the original buffer for retry;
queue byte limits include the retained Vec capacity.

## In the application

```rust
let profiler = prof_core::Profiler::new();
profiler.set_enabled(true);
let _shm = prof_shm::ShmProducer::start(&profiler, prof_shm::ShmConfig::default())?;
```

`ShmConfig`: `lobby` (`PROF_SHM_LOBBY` or `prof.lobby`; `Local\` unless a
`Global\` prefix is given), `name` in the lobby (default: app name + exe from
the stream header), `history_bytes` (32 MiB of wire blocks kept for a viewer
that attaches later), `backlog_bytes` (send queue for the connected viewer),
`on_demand` (the sink is attached only while a viewer is connected — with
`Profiler::set_on_demand(true)` the app pays only the disabled path without
a viewer; no history then), `security` (`prof_shm::ObjectSecurity` for the
objects the producer creates itself — beacons opened before the viewer, the
lobby mutex when no viewer runs; default `CurrentUser`, see
[Security model](#security-model)). `ShmProducer::stats()`: connected, connects,
sent messages / bytes, dropped blocks, history bytes, back-pressure waits,
applied / rejected controls, failures, viewer rejections, `halted`;
`ShmProducer::last_error()`.

**Memory bound of the producer**: `history_bytes` + `backlog_bytes` + ≤ 1 MiB
chunk in flight + the xshm send queue (≤ 64 messages × 64 KiB = 4 MiB) + the
channel rings (2 × 2 MiB of shared memory). A block that is both in the
history and in the send queue is stored once.

## In the viewer

```rust
let server = prof_shm::ShmServer::start("prof.lobby")?; // Err if the lobby is taken
// or with an explicit object policy (default `CurrentUser`):
// prof_shm::ShmServer::start_with("Global\\prof.lobby", &prof_shm::ObjectSecurity::Everyone)?;
server.set_on_change(Some(Arc::new(move || ctx.request_repaint())));
for session in server.sessions() {
    let capture = session.live().read(); // Arc<Capture> snapshot, never waits
    // session.name(), pid(), status(): Streaming / Exited / Crashed, stats()
}
let sent = session.send_control(prof_shm::Control::CallsiteState(id, CallsiteState::Off))?;
// Outside a transport callback: check the actual C send (not peer acknowledgement).
sent.wait_timeout(std::time::Duration::from_secs(1))?;
server.disconnect_session(session.id()); // tab closed: BYE "closed", disconnect, drop from the list
server.remove_session(session.id());     // forget a finished session
```

Each session owns a `prof_core::LiveCapture` (ingest thread, published
snapshots, retention, pause, `set_on_change`). A session whose process
exited (`Exited`) or died (`Crashed`, detected through the process exit signal) keeps its
history for analysis and saving until `remove_session`. The session inbox
is bounded (`INBOX_LIMIT`, 64 MiB between ingest wake-ups): thread blocks
beyond it are dropped and counted (`SessionStats::dropped_blocks`), the
capture sees the `seq` gap; definitions are never dropped.

## Protocol

Message = 8-byte header (`magic 'PF'`, type, flags, per-connection `seq`
starting at 0 — a lost first message is visible too) + payload, the whole
message ≤ 65 535 bytes (`prof_shm::proto::MAX_MESSAGE_SIZE`).

Producer → viewer, in this order: `HELLO` (stream header; nothing is
accepted before it, a broken `HELLO` is refused), `DEFS` × N (one
system-stream block ≤ 60 KiB per message with call sites, threads, plots and
extension definitions (modules with their build identity and call stacks
of the process stack table `prof-stack` — allocations, zones, messages,
lock waits; ≤ 255 frames, ids ≤ 2^17)
from the latest drain tables — any number of call sites fits — and, last,
the memory restart mark `MemSampleMark` if memory accounting has recorded
anything), `DATA` with the `BACKLOG` flag (history), `BACKLOG_END`, then
live `DATA` (wire blocks, `len u32` + block, packed up to the message
size; the message holding the last block of a producer drain is closed and
carries `FLAG_FLUSH_END` — the viewer hands the ingest a whole drain
(`Snapshot::whole_flush`) only at that boundary; if a system block had to
be dropped from the send queue, `DEFS` are sent again first), `BYE`
(reason `Normal`) on a clean stop. The transport threads — the producer's
own and the xshm worker threads of both sides — are internal for memory
accounting (`prof_core::mem::spawn_internal`,
`xshm::set_thread_start_hook`).

Viewer → producer: `CONTROL` (call-site state, `min_zone_ns`,
enable/disable; a call-site id outside the producer's table is rejected),
`BYE` with a reason and the viewer's generation: `Normal` (viewer exits),
`Revision` (protocol revision mismatch), `Closed` (session closed in the
viewer), `Error` (viewer could not create the ingest), `Protocol` (missing
or broken `HELLO`). See `proto`.

The normative byte-level specification (header, every message type, `BYE`
codes, limits, producer/viewer behaviour, changes since the first phase-4
version) for independent implementations is [PROTOCOL.md](PROTOCOL.md) (in
Russian); the xshm transport contract it builds on is `xshm/INTEROP.md`.

## Event-driven

- No viewer: the producer thread sleeps on the lobby beacon
  (`xshm::Beacon`, a named manual-reset event) and its own **unnamed** stop
  event — no polling, no connect attempts. The viewer raises the beacon
  only after its lobby exists and lowers it before stopping.
- Viewer crashed with the beacon raised: the producer's connect finds no
  lobby, so it clears the beacon on the dead viewer's behalf
  (`Beacon::clear_if_stale`: only when the process that raised
  it is confirmed gone; a raise by a new viewer in between is restored by
  xshm), re-checks the lobby (a viewer that came up meanwhile is found, or
  its new raise wakes the producer) and sleeps without a timeout. The
  producer never lowers or raises the lobby beacon itself. If the viewer
  that raised it is still alive but has no lobby, the producer backs off
  instead of spinning.
- Connected: the producer sleeps on a condition variable woken by the
  profiler drain; a full xshm send queue (slow viewer) is waited out on the
  "space freed" event (`DispatchClientHandler::on_space_available`), not by
  sleeping. The viewer's session ingest thread is woken by channel
  messages; the UI by snapshot publication. All xshm threads (lobby,
  channels) sleep until an event.
- Refused by the viewer (`BYE` with a rejection reason): the producer does
  not reconnect to that viewer — it sleeps until the viewer's generation
  ends (a generation beacon raised when the viewer stops) or the viewer
  process exits (`xshm::ProcessExit`). If the viewer process cannot be
  watched (no PID, no access, another session) the wait is capped at the
  maximum backoff (30 s), then the producer goes back to the lobby beacon.
  A refusal sent right after the channel handshake (from
  `on_client_connect`) always arrives (xshm handshake revision 2+).
- Any other failure (lobby busy or `AlreadyConnected`, more than 64
  concurrent registrations at the viewer, channel did not come up, send error,
  channel dropped without `BYE` while the lobby is alive): exponential
  back-off 100 ms … 30 s with jitter, interrupted by stop; never an instant
  reconnect loop.
- No heartbeat: xshm notices a dead peer by a held process handle.
- `stop`/`Drop` of the producer returns promptly in every state (the stop
  flag is written under the queue mutex; history sending checks it between
  1 MiB chunks).

## Loss

Lossless within a connection: only `try_send` (xshm never overwrites
unread messages). The producer's own queue is bounded (`backlog_bytes`);
overflow drops the oldest **thread** blocks first — the viewer's `Capture`
sees the block `seq` gap and closes the cut zones as unterminated; system
blocks (definitions) are kept, and if they alone exceed the bound, all
definitions are re-sent. A reconnect starts again with the header, all
definitions and the history.

## Security model

The lobby, its mutex, the per-client channels and the beacons are named
kernel objects created with the xshm default policy
`ObjectSecurity::CurrentUser`: the DACL grants the creating user and SYSTEM;
a process of another user gets `ShmError::AccessDenied` (up to xshm 0.9 it
was a NULL DACL — any process). The creator of an object picks the policy:
the viewer with `ShmServer::start_with(lobby, &security)`, the producer with
`ShmConfig::security`. A SYSTEM service streaming to a user's viewer over a
`Global\` lobby works with the default as long as the viewer creates the
objects; if the service may start first and create the beacon, give both
sides the same policy (`ObjectSecurity::Everyone` or your own
`Descriptor`). Sandboxed processes: `CurrentUserAllowLow` or a
`Descriptor`.

There is **no authentication within one user account**: a process of the
same user can take the lobby name first (the second viewer then fails to
start), register as a producer, or open a channel if it guesses its random
name. Do not stream secrets through `prof-shm`. The producer's stop signal
is an unnamed event and cannot be opened from outside.

## Tests

`cargo test -p prof-shm`: protocol round trips (header, blocks, control,
`BYE`); send-queue trimming keeps definitions; definitions split into
message-sized blocks. Producer and server in one process: producer waits for
the viewer, history and live data arrive, viewer control is applied and an
unknown call-site id is rejected, clean stop → `Exited`, reconnect to a new
viewer with history, 2 000 call sites in one connection, a second viewer on a
taken lobby fails and leaves the first intact, prompt stop in every state, a
stale beacon raised by a dead process (a child test process) is cleared and
the producer sleeps until a viewer appears, a live viewer's beacon is never
lowered and attempts back off, an explicit `ObjectSecurity` on both sides
connects, a
closed session is not reopened until a new viewer generation, `on_demand`
delivers the late-sink prelude, a foreign protocol revision gets `BYE` with
reason and generation, a revision refusal sent from `on_client_connect` ends
as a rejection (no re-registration until the generation ends), data before
`HELLO` is refused and a lost first message is counted, a heavy stream is
lossless under back-pressure. Memory over the transport (`tests/memory.rs`):
drains spanning many `DATA` messages, frees on another thread right after
the allocation, reused addresses — no unknown or missed frees, no false
leaks. Crash detection is covered by xshm's own tests.

## Malformed DATA

A malformed length/payload tail preserves the valid prefix, increments
session dropped block/byte counters and capture integrity, and cannot
mark the flush complete. Loss-only snapshots still publish a UI change.
Inbox capacity remains an independent transport policy, not an overall
application memory limit.

## Recording controls are persistent

Remote `CONTROL` commands intentionally change the application's runtime
recording policy. BYE, disconnect, reconnect and producer Drop do **not**
undo them. Call-site state/stack are process-wide (all profilers share
that table); enabled/min-zone settings address the selected profiler.
Viewer receiving pause is independent and does not disable application
instrumentation. The viewer owns only its own temporary recording guard.

Session-scoped remote overrides are a future opt-in contract, not a
current guarantee. See [lease design requirements](../prof-core/docs/SCOPED-CONTROL.md).
