---
sia_reed_solomon: minor
---

# Add `reconstruct_into`

Rebuilds shards into buffers provided by the caller. The shards that are present
are only borrowed, so none are allocated or copied. `reconstruct` and
`reconstruct_data` are now built on it, and behave as before.
