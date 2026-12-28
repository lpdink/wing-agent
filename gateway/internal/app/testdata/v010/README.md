# Wing 0.10.0 storage sample

The source was `3969411147d84ad89946a90a1cc1a3e16a94dc95` with its frozen
`uv.lock`, CPython 3.12.13 and SQLite 3.53.1. Two empty, isolated homes
produced identical bytes. All inputs are synthetic, including the image,
provider, API key and message text. The clock was fixed at
`2026-12-01T10:20:30.123456` UTC and UUIDs were seeded by record position.
The generator script had SHA-256
`d5702aacb3360e2ef4f4b17a9f124297f229bd67400fc7d6ad2f6052f3411f41`.

| Original data | 0.10.0 producer and contents |
| --- | --- |
| `config.yaml` | `prepare_settings_yaml` with a local provider and an unknown setting, read back by `load_config` |
| `v010-tools` | `TrackedList` and `FileSessionStore` wrote messages, tool use, an uploaded PNG and file, and turn events. `UsageTracker` flushed the session totals. |
| `.archive` | `session.fork` copied the first turn with new UUIDs and media. The store archived and compressed the extended branch. |
| `v010-long` | 256 user and assistant pairs plus a `ContextManager` pending summary covering pairs 1 through 255 |
| `v010-ask` | An `AskEvent` persisted before settlement. Its in-process waiter cannot survive a restart. |
| `wing.db` | Schema 8 from `Database`, populated by `AuditRecorder`, usage rollup, session catalog, `CacheLedger` and `WakeStore` |
| `memory/memory.db` | `MemoryService` and `SQLiteKernel` wrote and read back explicit, dream and trace entries. Index version 17760256, trace projection 1. |

`SHA256SUMS` lists the files under `core` after clean shutdown. For a manual
inspection, copy this `v010` directory to scratch space and run inside the copy

```sh
cd core
gzip -d wing.db.gz memory/memory.db.gz sessions/v010-long/history.jsonl.gz
sha256sum -c ../SHA256SUMS
```

The archive's `history.jsonl.gz` is already in its original form. Run
`go -C gateway test -run '^TestUpgradeV010' ./internal/app` from the repository
root. The tests verify the hashes before substituting a local test provider URL.
