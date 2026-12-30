# ADR 0047: Profiles for system calls and AppArmor

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Pods can choose profiles that limit the system calls (seccomp) and the access to files (AppArmor) of their containers.
Upstream only uses a seccomp profile if the Pod or the configuration of the kubelet asks for it.

## Decision

- **Default.** Containers have the seccomp profile of containerd unless the Pod chooses another one or none. With
  root, they also have its AppArmor profile if the kernel supports AppArmor.
- **Own seccomp profiles** (`Localhost`) are JSON files in `agent/seccomp` in the data directory. The path must be
  relative and cannot contain `..`, because everybody who can create Pods can choose it.
- **Own AppArmor profiles** must be loaded in the kernel. kubelik does not load them.
- **Nothing is ignored.** If a profile is missing, or if the Pod explicitly asks for AppArmor on a machine without it,
  the container does not start, and its status or an event of the Pod says why. Upstream refuses such Pods as well.
- `procMount: Unmasked` needs a user namespace as in upstream, which kubelik does not support yet.

## Consequences

- Without root, AppArmor is not available, because loading and choosing profiles needs privileges on the host.
- `kbk reset` deletes the seccomp profiles with everything else.
