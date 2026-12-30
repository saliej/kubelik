# ADR 0006: Resource store on SQLite

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Plan decision D2 chooses embedded SQLite. ADR 0004 requires objects to be stored as JSON
documents. This decision records how the store in `src/datastore/` works.

## Decision

- **Documents.** The store keeps one JSON document per object, identified by API group, resource,
  namespace, and name. It does not interpret documents. The API layer sets `resourceVersion`.
- **Revisions.** One counter covers the whole store, as in etcd. Each write increases it by one,
  in the same transaction as the change.
- **Updates.** Every update names the revision it is based on and fails with a conflict if the
  object has changed. There is no unconditional update.
- **Watches.** Each write is also recorded in an event log. Watches read from that log, so they
  have no gaps and slow readers need no buffers. Compaction removes old events; a watch that falls
  behind gets an error that maps to `410 Gone`, and the client lists again.
- **Schema changes.** Older datastores are upgraded when opened. Newer ones are refused.
- **Durability.** SQLite runs in WAL mode with `synchronous=FULL`, which syncs every commit.
- **Ownership.** One process owns the datastore through a lock file. Files are created with mode
  `0600`, and the directory with `0700` if the store creates it.
- **Reads.** Four connections only read, so that a read does not wait until a change is on the disk.
  A reader can see a change some milliseconds before the server wakes those who wait for changes, so
  the latest revision always comes from the database. SQLite cannot start its log again while somebody
  reads. If the log exceeds 16 MiB, the server stops the readers for a moment and shortens it.
- **Snapshots.** `VACUUM INTO` copies a consistent state while writes continue. The copy is checked
  and synced before it gets its final name.
- **Restore.** The snapshot is checked, copied, and put in place by a rename. If this is
  interrupted, the next open completes it. The previous files are kept as `.replaced-N`.
- **Revisions after a restore.** The counter skips ahead by 1,000,000,000 and older history is
  dropped, so a revision seen before the restore is never used for different content.

## Consequences

- SQLite is the first C code in the project. Development builds need a C compiler. Release builds
  use a pinned Zig, downloaded by `scripts/build-release.sh`, as the musl C compiler for both
  architectures.
- All calls block. The API server must run them on blocking threads.
- The event log holds each changed document before and after the change until compaction, which the
  server does regularly.
- SQLite's integrity check finds structural damage, but not every changed byte inside a document,
  because SQLite pages have no checksums.
- Only the last three `.replaced-N` files stay. ADR 0037 describes when a restore happens.

## Alternatives considered

- **One connection for everything:** used until the benchmark of ADR 0051 existed. While 100 Pods
  started on two CPUs, one of 100 reads took longer than 150 ms, because reads waited for changes and
  for each other.
- **Only sending events from memory:** rejected. A watch could not resume after a reconnect or a
  restart without listing everything again.
- **A musl cross toolchain from the distribution:** rejected. Versions differ between systems,
  which breaks reproducible builds, and arm64 is often not packaged.
