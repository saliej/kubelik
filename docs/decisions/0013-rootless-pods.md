# ADR 0013: Rootless Pods

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Rootless mode is the default of kubelik. A regular user can only run containers in a user namespace, and
needs help for several user IDs, a network, and control groups. Containers must continue while the
server restarts, as in rootful mode.

## Decision

- **Namespaces.** A holder process has its own namespaces for users, mounts, the network, control
  groups, the host name, and shared memory. Root in there is the user on the host, other IDs come
  from `/etc/subuid` and `/etc/subgid`. containerd enters the namespaces when it starts, and
  otherwise works as in rootful mode.
- **Lifetime.** The holder and the network run in the scope `kubelik-pods.scope` of the systemd user
  manager, together with all containers. They are independent of the server, which finds them with
  `$XDG_RUNTIME_DIR/kubelik/namespace.json`. If they end, the server creates new ones and starts all
  Pods again.
- **Control groups.** systemd delegates the scope to the user, so that resource limits work.
- **Network.** slirp4netns connects the namespace to the host without privileges. It uses
  10.41.0.0/24, because its default is also the network of virtual machines in QEMU and VirtualBox.
  It also answers DNS requests with the resolver of the host.
- **Host ports** are forwarded by slirp4netns. Its loopback access to the host is disabled, so that
  Pods cannot reach services that only listen on 127.0.0.1.
- **Files.** Containers can create files that belong to other IDs. Steps that need access to them run
  in the namespaces, with hidden subcommands of `kbk`.

## Requirements

- `newuidmap` and `newgidmap` (package `uidmap` or `shadow`). They need special permissions, so that
  kubelik cannot bring them along.
- Entries for the user in `/etc/subuid` and `/etc/subgid`, which most distributions create.
- systemd with a user session, control groups version 2, and Linux 5.11 or later.
- The kernel must allow unprivileged user namespaces. Ubuntu 24.04 and later restrict them with
  AppArmor, and need a profile for `kbk`.

If something is missing, the API works and `kubectl describe node` shows the reason.

## Consequences

- Pod addresses are not reachable from the host. Host ports are.
- Host ports below 1024 fail unless the administrator allows them for regular users.
- `hostNetwork` and `hostIPC` mean the namespaces of the holder, not those of the host. Pods with
  `hostNetwork` have the address of that namespace. Pods with `hostPID` do not start.
- Pods see the address of the gateway instead of that of clients.
- Without lingering, everything ends when the user logs out.

## Alternatives considered

- **RootlessKit.** Does the same and is well tested, but is another program of about 10 MB.
- **pasta.** Faster than slirp4netns, but upstream has no static release for both architectures that
  can be verified like the other components.
- **Only one user ID.** Works without `newuidmap`, but most images need more.
