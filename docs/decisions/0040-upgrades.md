# ADR 0040: Upgrades

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

A new version can fail in many ways: it may not start on this machine, not read the state, or run without doing
its work. Nobody watches a home server at that moment, and an upgrade can be interrupted at any point. kubelik is
one file and one database, which makes a complete way back possible.

## Decision

**One program and its predecessor.** The new program is written to `kbk.next`, checked, and renamed to `kbk`. The
present one is copied to `kbk.previous` before. A rename is atomic, so that there is always a complete
program, and paths in units and scripts stay the same. The containerd in the data directory follows the version of
the program, as with every start.

**Trust.** `SHA256SUMS` must have a minisign signature (ADR 0005) from the key in the program or from
`updates.publicKey`. The program is not executable until the checksum of the archive is correct, and the checksum
covers exactly the bytes that were unpacked. Then the new program describes itself (`kbk version --json`) and
validates the present configuration.

Channels are not signed. Whoever controls the update source can hide new versions, or offer any newer release with
a valid signature. Only the channel `edge` accepts previews, and nobody can offer an older version.

**Order of versions.** A version can only follow an older one, and cannot skip a minor version of Kubernetes, as in
its version skew policy. The way back is `kbk rollback`, not an upgrade to an older version.

**A trial.** The new server has to reach the state in which everything works that worked before, for ten seconds
without interruption. Then it confirms the upgrade. Parts that did not work before do not
matter, so that an upgrade can repair them. Before the upgrade, `kbk upgrade` waits up to two minutes for parts that
are still starting, and refuses if the server runs but does not answer. The state is in `upgrade.json`. Both versions read it, so that later
versions can only add fields.

Three parts can end the trial, because each of them can be missing or broken:

| Part | Notices |
| --- | --- |
| The new server | that it does not become healthy in time, and ends |
| `kbk guard` of the previous version, which the unit runs before each start | that the new one ended three times, or gave up |
| `kbk upgrade`, while it runs | that the service does not start at all, or that nothing happens for too long |

**The datastore stays if possible.** The snapshot from before the upgrade returns only if the previous
version cannot read the present schema. It is taken again right before the new version starts for the first time. If the trial fails, this happens without a question, because the new version
did not work yet. After it was confirmed, `kbk rollback` needs `--discard-changes`.

**Automatic upgrades** are off by default. The server looks at the update source and starts `kbk upgrade` in its own
unit, `kubelik-upgrade`, because it has to survive the restart. A version that failed is not tried again.

**Add-ons** follow the program. Their objects change with the rules of ADR 0034: fields that users changed stay
until kubelik has another definition.

**A return that fails**, for example because the disk is full, does not lose the way back: the service starts again,
the status shows the problem, and each start and `kbk rollback` try it again.

## Consequences

- Containers continue during upgrades and rollbacks, because they do not depend on the server.
- `kbk upgrade` does not change the systemd unit, since users can have changed it. A release that needs another unit
  has to say so.
- A version with a new schema of the datastore must be able to migrate from the one before.
- Without systemd, nothing restarts the server, so that only `kbk rollback` leads back.
- The disk needs space for another program and a copy of the database.

## Alternatives considered

- **Two directories and a link (A/B slots):** the same guarantees with more paths to manage, and existing
  installations would have to move.
- **An upgrade controller with custom resources, as in K3s:** needs a working cluster to repair the cluster.
- **Packages for distributions:** they have no way back, and no trial. They can be added later.
