# ADR 0050: One node

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

The plan left open whether other machines can join a cluster in version 0.1. This needs more than a second agent:

- The agent is part of the server, and uses its registry directly instead of the API. A remote agent needs watches
  over the network, an own identity, permissions that are limited to its Pods, and tokens for joining.
- Addresses of Pods are only valid on one machine. A network between machines needs a tunnel with encryption, and in
  rootless mode a way through slirp4netns.
- Volumes are directories of one machine, so that the scheduler has to respect their place.
- SQLite has one writer. More than one server needs another datastore, or a copy of its log to other machines.

## Decision

**Version 0.1 has exactly one node.** All parts above are extensions behind the same API, so that this decision does
not prevent them. Bootstrap tokens (ADR 0007) come together with them. The question comes up again after 1.0.

**What the API already does.** Objects follow the rules for several nodes where this costs nothing: Pods are bound by
a scheduler, volumes have a node affinity, and a DaemonSet has one Pod per node. Manifests do not have to change
later.

**Other nodes stay empty.** Creating a second `Node` through the API is possible, as in upstream, but nothing
runs on it: its Pods stay in the phase `Pending`.

## Consequences

- If the machine fails, the cluster fails. Backups (`kbk backup`) are the way to another machine.
- Users who need several nodes should use another distribution, such as K3s. Their manifests work on both.
