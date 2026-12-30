# ADR 0001: Implement kubelik in Rust

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The first draft of the implementation plan assumed Go and reuse of upstream Kubernetes
components (API server, scheduler, controller manager, kubelet) as libraries or binaries.
The project direction has since been set to Rust. The CLI and configuration foundation are
already implemented in Rust.

## Decision

All kubelik-owned code is implemented in Rust:

- `kbk` CLI and configuration resolution.
- Kubernetes-compatible API server semantics (discovery, REST, watch, storage, admission
  invocation).
- Scheduler, controllers, and the kubelet-like agent.
- Add-on management, lifecycle commands, diagnostics, and upgrade logic.

Resources schemas are taken from the `k8s-openapi` crate (pinned baseline) instead of being
hand-modeled, so JSON field names and types stay aligned with upstream. The crate does not
provide defaulting or validation; kubelik implements both (see ADR 0004).

Runtime dependencies that are external programs remain bundled binaries: containerd, runc,
CNI plugins, and (if a Rust Helm renderer is not viable) the Helm CLI. These are executed as
child processes; no Go Kubernetes control-plane binaries are embedded.

## Consequences

- One language and toolchain for all kubelik code, with a smaller artifact than a combined
  Go/Rust payload.
- Full control over footprint, startup behavior, supervision, and lifecycle commands.
- The control plane is now much larger than the original upstream-reuse plan. v1 targets a
  documented, conformance-tested single-node Kubernetes subset rather than the full API
  surface, and compatibility gaps must be published.
- Kubernetes API behavior must be earned through compatibility tests; pinning the upstream
  API baseline and tracking N-1 becomes mandatory.
- The schedule was re-baselined after Phase 1, see the implementation plan.

## Alternatives reconsidered

- **Go with upstream reuse (original plan):** rejected because the project is to be
  implemented in Rust.
- **Rust supervisor around Go control-plane binaries:** rejected; it would keep Go binaries
  in the control plane and blur the implementation language.

## Follow-ups

- Pin the Kubernetes API baseline and `k8s-openapi` version (done in ADR 0004).
- Stand up the Kubernetes conformance harness as soon as the API server serves its first
  resource.
