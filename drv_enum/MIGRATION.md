# Driver enumerator migration

- Crate-root imports and data fields remain unchanged. `drv_enum::core` remains
  an alias; new code can use `drv_enum::enumerator`.
- Serde is a default feature. `default-features = false` omits serde. The optional
  `service_name` still accepts older serialized values where it is missing.
- Deltas now include changes to every public field. Do not assume only address
  or state changes cause upserts. Removal names are canonical and sorted.
- Check `last_scm_error()` to distinguish a failed enrichment attempt from a
  successful snapshot without a matching service. Transient errors retain known
  metadata for unchanged modules. Matching remains a basename heuristic.
- `Error` remains non-exhaustive. Invalid offsets, truncated buffers, and duplicate
  canonical names now fail instead of creating incorrect keys or partial snapshots.
- `*_into` clears output on error and retains the last successful baseline.
  Its vectors are reusable; fresh SCM data still requires allocations.
- `new()` retains its documented process-token privilege side effect. Unsupported
  targets return `NotSupported` without allocating Windows buffers.
