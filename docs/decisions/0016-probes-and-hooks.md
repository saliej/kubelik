# ADR 0016: Probes, lifecycle hooks, and deadlines

- **Status:** Accepted
- **Date:** 2026-12-29

## Decision

- **Monitors.** Each running container with probes has a task that repeats them. It tells the worker
  of the Pod when something changes. The worker stops containers that failed their startup or
  liveness probe, and the restart policy decides what happens then.
- **Restarts of the server.** Readiness continues with the reported state of the same container, so
  that a restart does not make working Pods unavailable.
- **Kinds.** `exec`, `httpGet`, `tcpSocket`, and `grpc` work as in upstream. Certificates are not
  checked for HTTPS.
- **Regular users.** Pods are only reachable in their namespace. Each network probe runs the helper
  that also serves sessions (ADR 0015).
- **Hooks.** `postStart` and `preStop` support `exec`, `httpGet`, and `sleep`. A failed `postStart`
  hook stops the container. The time for `preStop` counts towards the grace period, but the container
  gets at least two seconds afterwards.
- **Sidecars.** Containers after a sidecar wait for its startup probe. At the end of a Pod, all hooks
  run at the same time. Sidecars stop after the other containers, in the opposite order of their
  start.
- **Readiness gates** are taken into account for the condition `Ready`.
- **`activeDeadlineSeconds`** ends the Pod with the reason `DeadlineExceeded`.

## Differences from upstream

- `host` in probes and hooks must be an IP address.
- Probes start without a random delay after a restart of the server.
- With `hostNetwork` and a regular user, probes use the address 127.0.0.1 of the namespace.
