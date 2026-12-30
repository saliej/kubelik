# ADR 0034: Status and observability

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Users need to know whether the server and its add-ons work, and what they changed. Other programs need the
same as numbers. kubelik is one process, so that the usual ways to look at each component do not exist.

## Decision

- **`kbk status` asks the running server** at `/kubelik/v1/status`, with the administrator credentials in the
  data directory. The server knows more than the files show, for example whether the last pass of the
  controllers succeeded.
- **Parts report their own result.** The controllers and the network tell a shared record whether their last
  pass worked. The node uses its condition `Ready`, and the add-ons their Deployments. The datastore counts as
  failed after a write that the disk refused, until one succeeds.
- **Drift is a comparison of each object with its definition,** after the same defaults. Fields that the
  server assigns, and additional labels and annotations, do not count. Drift is reported, but it is neither
  an error nor corrected, because ADR 0028 allows changes.
- **`/metrics` uses the names of upstream** where the same number exists there, including those of the kubelet
  for containers. Labels only have values from fixed lists, whatever clients send, so that nobody can use up
  the memory with them. Requests without valid credentials are counted together.
- **Similar events are combined** with the limits of upstream: after 10 events within 10 minutes that only
  differ in their message. The stored events are counted, so that there is no other state.
- **Log messages can be JSON** (`logFormat`). Text remains the default.
- Only administrators can read the status. The ClusterRole `system:monitoring` can read `/metrics`.

## Consequences

- `kbk status` does not work if the server does not run, but says so. `kbk doctor` (Phase 6) will look at
  the machine itself.
- A disabled add-on is not compared, because its objects are deleted.
- There are no histograms for watches and sessions, because their duration says nothing about the server.

## Alternatives considered

- **ComponentStatus of Kubernetes.** Is deprecated, and knows no add-ons.
- **Correcting drift.** Would surprise users who tried something. A deleted object already returns.
- **A library for metrics.** The format is simple, and the values are few.
