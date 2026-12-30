# ADR 0039: Diagnostics

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Most problems of small clusters come from the machine: missing programs, ports in use, full disks, or
restrictions of the kernel. Users should not need to know where to look.

## Decision

- **`kbk doctor` runs without the server** and only reads. Each check has a result that says what to do. It asks
  the server for its status if it runs, and otherwise checks whether its ports are free.
- **`kbk debug` writes one archive** for others. Objects that usually contain secrets are left out entirely, and
  fields that often do are replaced. The list of objects is fixed, so that new types are not
  included by accident. Annotations are hidden unless kubelik or Kubernetes writes them, because many tools put
  copies of objects there.
- **`kbk reset --verify` looks for leftovers** in the same places that the server uses: files, processes, mounts,
  addresses, network namespaces, firewall rules, control groups, and units. `uninstall.sh` runs it at the end,
  and `uninstall.sh --verify` repeats it at any time. Things that other distributions can have as well, such as
  addresses of Pods, do not count.

## Consequences

- Checks that change something, such as starting a test Pod, are not part of `kbk doctor`.
- Nothing is sent anywhere. Users decide what to do with the archive.
