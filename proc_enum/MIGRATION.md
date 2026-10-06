# Process enumerator migration

- Crate-root imports and data fields remain unchanged. `proc_enum::core` remains
  an alias; new code can use `proc_enum::enumerator`.
- Serde is a default feature. `default-features = false` now omits serde; add
  `features = ["serde"]` if serialization is required by a minimal consumer.
- Treat `bits == 0` as unknown. A later delta can update it to 32 or 64.
- `Error` is non-exhaustive. Keep a fallback match arm. Malformed or truncated
  responses now return an error instead of silently publishing partial data.
- `*_into` clears output on error while retaining the last successful baseline.
  Do not apply a failed delta to the consumer's state.
- Creation-time ties and removal order are deterministic. Unsupported targets
  return `NotSupported` without allocating the Windows buffers.
