# ADR 0037: Snapshots, recovery, and backups

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

A damaged database is a common reason why small clusters are lost. The plan asks for regular snapshots,
an automatic return to them, and commands for backups. The primitives exist since ADR 0006.

## Decision

- **The server makes snapshots itself,** each time that the interval has passed. The names contain the time and
  the revision. The revision decides which one is the latest, because a clock can be wrong. A failure is
  shown in the status, and earlier snapshots stay.
- **Recovery is automatic.** At the start, a datastore that is damaged, empty, or missing is replaced with the
  latest snapshot that passes the integrity check. Without a snapshot, the server refuses to start.
- **Damage at run time ends the server.** SQLite reports it when it reads a damaged page. The service manager
  starts the server again, which then recovers.
- **Nothing is deleted at once.** Replaced files stay as `.replaced-N`, for the last three times.
- **A backup is a tar archive** with a snapshot, the directory `pki`, and a description with a version of
  the format. The authority is included, because all kubeconfigs and tokens depend on it.
- **A restore checks everything first.** Then it exchanges the directory with the keys in one step, so that a
  crash cannot leave the server without an authority, and replaces the datastore.
- **The name of the node is part of the state.** The server uses the name in the datastore, and the host name
  only for a new one. Otherwise, a restore on another machine, or a new host name, would
  separate all Pods and volumes from their node.

## Consequences

- Up to one interval of changes can be lost. A backup before important changes avoids this.
- After a recovery, the agent removes containers that are not in the snapshot, as after any deletion of Pods.
- Backups are not encrypted. Other programs do this well, and can read the standard output.
- After a change of the host name, the node keeps the earlier name. To use the new one, delete the Node object
  and restart the server.

## Alternatives considered

- **Continue the log of SQLite to another place,** like litestream. Loses less, but needs a second place, which
  most personal machines do not have.
- **Ask the user before a recovery.** A server without a screen would stay down. The damaged files stay
  available for those who want to try more.
- **Encrypted backups.** Would need a password that is as important as the backup itself.
