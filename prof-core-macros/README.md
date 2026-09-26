# prof-core-macros

The `#[profile]` attribute for [`prof-core`](../prof-core). Do not depend on
this crate directly: enable the `macros` feature of `prof-core` (on by
default) and write `#[prof_core::profile]`.

```rust,ignore
#[prof_core::profile]                                         // zone named after the function
fn parse() {}

#[prof_core::profile(name = "render", category = "gpu", color = 0x40A0FF)]
fn draw() {}

#[prof_core::profile]                                         // one zone per poll
async fn load() {}

#[prof_core::profile(callstack)]                              // zones with call stacks
fn upload() {}

#[prof_core::profile(name = "decode", callstack = 24)]        // own stack depth
fn decode() {}
```

A synchronous function gets a scope guard as the first statement of its
body. An `async fn` body is wrapped in a future that opens a zone on every
`poll`, so no guard lives across `.await` and the future stays `Send`
(the wrapper boxes the inner future once per call).

Keys: `name` (string literal), `category` (string literal), `color`
(`0xRRGGBB` expression), `callstack` (bare — the profiler's stack depth,
or `callstack = N`; needs the `callstack` feature of `prof-core`, the
first frame is the function itself). With the `enabled` feature of `prof-core` off the
generated code records nothing.
