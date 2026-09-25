# prof-shm

Live transport of `prof-core` recordings from an application to an external
viewer over shared memory (`xshm`, SPEC §7). Windows only (like xshm); on
other targets the crate is empty.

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
a viewer; no history then). `ShmProducer::stats()`: connected, connects,
sent messages / bytes, dropped blocks, history bytes, back-pressure waits,
applied controls.

## In the viewer

```rust
let server = prof_shm::ShmServer::start("prof.lobby")?;
server.set_on_change(Some(Arc::new(move || ctx.request_repaint())));
for session in server.sessions() {
    let capture = session.live().read(); // Arc<Capture> snapshot, never waits
    // session.name(), pid(), status(): Streaming / Exited / Crashed, stats()
}
session.send_control(prof_shm::Control::CallsiteState(id, CallsiteState::Off))?;
```

Each session owns a `prof_core::LiveCapture` (ingest thread, published
snapshots, retention, pause, `set_on_change`). A session whose process
exited (`Exited`) or died (`Crashed`, noticed by xshm in 1–4 ms) keeps its
history for analysis and saving until `remove_session`.

## Protocol

Message = 8-byte header (`magic 'PF'`, type, flags, per-connection seq) +
payload. Producer → viewer: `HELLO` (stream header), `DEFS` (one system
block with every definition, from the latest drain tables), `DATA` (wire
blocks, `len u32` + block, packed up to the xshm message size; `BACKLOG`
flag for history), `BACKLOG_END`, `BYE`. Viewer → producer: `CONTROL`
(call-site state, `min_zone_ns`, enable/disable), `BYE`. See `proto`.

## Event-driven

- No viewer: the producer thread sleeps on the lobby beacon
  (`xshm::Beacon`, a named manual-reset event) and its own stop event —
  no polling, no connect attempts. The viewer raises the beacon on start,
  lowers it on a clean stop.
- Connected: the producer sleeps on a condition variable woken by the
  profiler drain; the viewer's session ingest thread is woken by channel
  messages; the UI is woken by snapshot publication.
- No heartbeat: xshm notices a dead peer by a held process handle.
- The one bounded exception: when the xshm send queue is full (slow
  viewer) the producer backs off 1 ms — the queue has no "space freed"
  event.
- A viewer that crashed with the beacon raised: a failed connect backs off
  1 s instead of spinning.

## Loss

Lossless within a connection: only `try_send` (xshm never overwrites
unread messages). The producer's own queue is bounded (`backlog_bytes`);
overflow drops the oldest blocks — the viewer's `Capture` sees the block
`seq` gap and closes the cut zones as unterminated. A reconnect starts
again with the header, all definitions and the history.

## Tests

`cargo test -p prof-shm`: protocol round trips; producer and server in one
process — producer waits for the viewer, history and live data arrive,
viewer control is applied, clean stop → `Exited`, reconnect to a new viewer
with history. Crash detection is covered by xshm's own tests.
