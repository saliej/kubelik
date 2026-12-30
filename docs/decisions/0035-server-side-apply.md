# ADR 0035: Server-side apply

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Helm 4 applies charts on the side of the server unless the user turns this off. Until now, kubelik refused
such patches (ADR 0004), so that the current version of Helm failed with its default settings. Operators
also use them more and more.

## Decision

- **kubelik tracks owners of fields** in `metadata.managedFields` for all writes, including its own
  controllers (`kube-controller-manager`) and the node (`kubelet`). Without this, an apply could silently
  reverse what an autoscaler decided. Events are the exception, because nobody applies them and the owners
  would need more space than the event. The binding of a Pod, and what the server itself writes for
  evictions and deletions, are not tracked either.
- **The rules are those of `structured-merge-diff`.** `src/api/fields.rs` has sets of fields, and compares
  and merges objects. `src/api/managed.rs` has the owners, conflicts, and the removal of fields that a
  manager no longer wants. This includes the names of entries, the limit of 10 entries for changes without
  apply, and that kubectl can take over what it applied on the side of the client.
- **How to merge a field** comes from the markers in the Go types, such as `+listType=map`. The script that
  generates `proto/kubernetes.txt` adds them to the description that already exists for Protobuf.
- **Creating an object with an apply** needs the permission to create it, and not only to patch it.
- **Bodies can be YAML,** as the media type says. `src/yaml.rs` converts them with a parser that only
  reports events, so that aliases can be refused: a short text could stand for a huge document. Clients
  usually send JSON, which is tried first. Values follow YAML 1.1 like upstream, so that `0644` is octal and
  `yes` is true.

## Consequences

- Objects become larger by the names of their fields, often by 1 to 2 KiB. `kubectl` hides them.
- The subresource `scale` and events cannot be applied, but they can be patched in the other ways.
- Quantities are compared as text. Applying `1000m` where another manager wrote `1` is a conflict.

## Alternatives considered

- **Treat an apply as a merge patch.** Works for the first installation, but fields and list items that are
  gone from the chart would stay, and conflicts would be invisible.
- **Ask users to use `--server-side=false`.** Every user of Helm 4 would run into it.
- **Track owners only after the first apply.** Upstream did this at first. The changes before it then have
  no known owner.
