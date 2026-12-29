# Konex Implementation Plan

**Status:** Planning · **Version:** 0.1 · **Date:** 2026-12-29

Konex (stylized "Konex"), named after **CONEX** — *Container Express*, the U.S. Army's standardized steel container introduced around 1950 and the direct forerunner of the intermodal shipping container — is a lightweight, single-binary Kubernetes distribution for a personal machine. It aims to be fast, robust, and performant while covering most major K3s features, and to fix the operational pain points K3s users commonly report.

The CLI binary is `konex`.

## 1. Goals and non-goals

### Goals

- One static binary (`konex`) that bundles the control plane, node agent, runtime payload, networking, DNS, ingress, storage provisioner, and system add-ons.
- Kubernetes-compatible API: `kubectl`, Helm charts, operators, and CRDs work unmodified.
- Single-node operation as the primary, first-class mode; multi-node remains a possible extension behind the same API.
- Fast and lean: low idle memory, quick startup, small install footprint, offline-capable.
- Operationally safe: durable embedded datastore, atomic upgrades with rollback, automatic certificate renewal, clean reset/uninstall, integrated diagnostics, and disk/image lifecycle management.
- Rootless-first, systemd cgroup v2, Linux amd64 and arm64.

### Non-goals (v1)

- High-availability control plane and embedded etcd (the datastore interface stays pluggable).
- Cloud-provider integrations and a cloud controller manager.
- Windows nodes; macOS/Windows host support (a Linux VM containment path may be revisited later).
- CSI/CNI plugin authoring; eBPF dataplane (nftables is the v1 dataplane).
- Bundled monitoring/logging stacks (a lightweight metrics surface only; the rest is opt-in add-ons).
- Multi-tenant isolation beyond standard Kubernetes RBAC, Pod Security, secrets encryption at rest, and optional audit logging.

## 2. Key design decisions

- **D1 — Reuse upstream Kubernetes components.** Embed and wrap the upstream API server, scheduler, controller manager, and kubelet rather than reimplementing them; K3s follows the same approach. The core Kubernetes semantics, `kubectl` compatibility, and CRD/webhook behavior come from upstream, and Konex stays a thin integration layer plus differentiators (storage, lifecycle, UX). Reimplementing core Kubernetes is the largest correctness and schedule risk and would undermine compatibility promises.
- **D2 — Embedded SQLite datastore.** The default datastore is SQLite in WAL mode behind Kubernetes' storage/KV interface via a kine-style adapter. Use a pure-Go SQLite driver (`modernc.org/sqlite`) for cgo-free static builds; benchmark write throughput and concurrency in Phase 1 and fall back to a statically linked cgo SQLite build if needed. Keep the interface open to an etcd adapter for future HA.
- **D3 — containerd as the runtime.** Integrate through CRI. Bundle containerd, runc, and CNI plugins in the binary payload (extracted on first start) so a fresh install needs no host dependencies beyond the kernel and systemd. Support rootless containerd.
- **D4 — Networking defaults.** Embedded CNI configuration, nftables-based service proxy, CoreDNS, Traefik ingress, and a ServiceLB implementation. NetworkPolicy support depends on the chosen CNI and is decided in Phase 3. eBPF is deferred.
- **D5 — Single binary, multiple entry points.** `konex server`, `konex agent`, and internal components run under one supervisor as supervised subprocesses/goroutines. Embedding containerd/runc binaries keeps "one artifact" while preserving process isolation between crash domains.
- **D6 — Configuration and precedence.** `konex.yaml`, built-in profiles (`dev`, `home`, `edge`), environment variables with the `KONEX_*` prefix, and flags. Precedence: explicit flags > environment > config file > profile defaults. Configuration is validated fail-fast; `konex config show` prints the effective configuration and the source of each value.
- **D7 — Compatibility baseline.** Pin the latest stable upstream Kubernetes release at project start (recorded in an ADR), track the previous minor (N-1), and run the upstream Kubernetes conformance suite on single-node configurations. Document unsupported APIs and features explicitly.
- **D8 — Packaging and trust.** Release artifacts: static binaries for linux/amd64 and linux/arm64, an installer that records checksums, an optional systemd unit, and a container image for CI/dev. No unverified `curl | sh` default. Tokens and private keys are stored `0600`.
- **D9 — Ownership visibility.** Everything Konex manages is labeled `app.kubernetes.io/managed-by=konex`. System add-ons are visible as managed, and user edits that would be reverted appear as drift in `konex status` instead of being silently overwritten.

## 3. Repository layout (target)

```text
konex/
├── cmd/konex/              # main binary and subcommands
├── pkg/
│   ├── api/                # API server integration, authn/authz, TLS
│   ├── datastore/          # SQLite/KV adapter, snapshots, integrity, restore
│   ├── scheduler/          # upstream scheduler integration
│   ├── controllers/        # upstream controller subset + bootstrap/system controllers
│   ├── agent/              # kubelet integration, CRI, volumes, probes, eviction
│   ├── net/                # CNI, service proxy, DNS, ingress, ServiceLB
│   ├── storage/            # local-path provisioner
│   ├── addons/             # embedded charts/manifests, Helm controller, drift
│   ├── lifecycle/          # install, upgrade, rollback, backup, restore, reset, certs
│   ├── diagnostics/        # status, doctor, debug bundle
│   ├── config/             # schema, profiles, validation, precedence
│   ├── runtime/            # containerd payload extraction and management
│   └── version/
├── embed/                  # embedded charts, manifests, runtime payload
├── docs/                   # this plan, ADRs, runbooks, compatibility notes
├── tests/                  # e2e, conformance, chaos, performance
└── scripts/                # build, install, release
```

Exact package boundaries will follow the upstream integration points and may shift during Phase 1; this tree communicates intent.

## 4. Component plan

| Component | Approach | Notes |
| --- | --- | --- |
| API server | Embed upstream, trimmed | SQLite storage backend; mTLS component certs + bootstrap tokens; RBAC. |
| Datastore | Build adapter + lifecycle | WAL, integrity check, verified snapshots, auto-restore, backup/restore CLI. |
| Scheduler | Embed upstream subset | Resource fit, affinity/anti-affinity, taints/tolerations, priorities; explain pending reasons. |
| Controller manager | Embed upstream subset | Node lifecycle, Deployment/ReplicaSet, Jobs/CronJobs, Endpoints/Slices, ServiceAccounts, ConfigMaps/Secrets, namespaces, quotas; plus Konex bootstrap controllers. |
| Agent (kubelet) | Embed upstream kubelet | CRI via containerd, pod sandbox lifecycle, probes, resource limits, volume mounts, eviction, graceful shutdown. |
| Runtime | Bundle containerd, runc, CNI plugins | Extract on first start; rootless mode; registry/mirror configuration. |
| CNI | Embedded configuration + plugin | Choice recorded in ADR; pod-to-pod and pod-to-service connectivity. |
| Service proxy | Build/configure nftables dataplane | ClusterIP, NodePort, LoadBalancer; EndpointSlice. |
| DNS | CoreDNS as managed add-on | Ready-gated startup; headless services; NodeLocal DNS cache optional. |
| Ingress | Traefik as managed add-on | Ingress/IngressClass; Gateway API out of scope for v1. |
| ServiceLB | Build/adapt | Bind LoadBalancer IPs on the host (LAN/loopback). |
| Storage | Local-path provisioner | Default StorageClass, PV/PVC lifecycle, reclaim policies; document node-local backup limits. |
| Helm/add-ons | Build controller + embedded charts | Managed labels, ownership visibility, drift reporting. |
| Metrics | metrics-server add-on | `kubectl top` and basic HPA. |
| Observability surface | Build | `/healthz`, `/readyz`, `/metrics`, structured logs, event aggregation, debug bundle. |
| Security | Build/integrate | Bootstrap CA, cert auto-renew, secrets encryption at rest (AES-GCM envelope), Pod Security admission, seccomp/AppArmor pass-through, optional audit logging. |
| CLI | Build | `server`, `agent`, `status`, `doctor`, `backup`, `restore`, `reset`, `upgrade`, `rollback`, `registry add`, `config show/validate`, `cert rotate`. |
| Compatibility | Upstream | CRDs, admission/conversion webhooks, operators. |

## 5. Phased roadmap

Durations are indicative for one full-time engineer; phases 5–8 can partially overlap. Estimates will be revised after Phase 1.

### Phase 0 — Foundations (1–2 weeks)

- Initialize Go module and pin toolchain; select and pin the upstream Kubernetes baseline and dependencies.
- CI: build, unit tests, lint/vet, vulnerability scan, static binaries for amd64/arm64.
- Dev harness: Linux VM images (rootless and rootful) with QEMU/cloud-init and a smoke test.
- Write ADRs: upstream reuse, SQLite driver, CNI choice, packaging/signing.

**Exit criteria:** CI produces a static `konex` binary that reports its version; VM harness boots and is reachable; ADRs merged.

### Phase 1 — Vertical slice: run a Pod (3–5 weeks)

- Bootstrap: generate CA, component certs, kubeconfig, and 0600 token files. State directories: `/var/lib/konex` (root) and `~/.local/share/konex` (rootless).
- API server + SQLite datastore + scheduler + minimal controller manager + agent + containerd integration.
- `konex server` readiness; `kubectl get nodes/pods`; create and delete a bare Pod and a Deployment.
- Install/uninstall scripts and systemd unit. Rootless spike and automatic cgroup-driver detection.
- Record baseline startup time and idle memory.
- Build the durable-datastore foundation early: WAL, integrity check on startup, and the snapshot/restore primitives (used by later phases).

**Exit criteria:** On a clean VM: install → `kubectl apply` a 2-replica Deployment → both replicas Running → uninstall. Baselines recorded.

### Phase 2 — Core workloads (3–5 weeks)

- Services/Endpoints/EndpointSlices (objects; dataplane lands in Phase 3), ConfigMaps and Secrets (env and volumes), probes, resource requests/limits, restart policy/backoff, Jobs/CronJobs, StatefulSets, namespaces, ServiceAccounts, basic RBAC, priority classes.
- Scheduling subset: resource fit, node affinity, taints/tolerations, priorities; pod pending reasons surfaced.
- Events and status explanations; graceful node drain/shutdown.
- Testing harness for realistic manifest sets.

**Exit criteria:** A web Deployment, a Postgres StatefulSet, and a CronJob run; integration tests pass; the Kubernetes conformance subset result is tracked.

### Phase 3 — Networking (3–4 weeks)

- CNI integration; pod-to-pod and pod-to-service connectivity.
- CoreDNS as a managed add-on with ready gating; nftables service proxy; ServiceLB; Traefik ingress.
- Decide on NetworkPolicy scope for v1 and implement/test if included.
- Network resilience tests (pod restarts, DNS restarts, node-local routing changes).

**Exit criteria:** A workload is reachable from the host and LAN via NodePort, LoadBalancer, and Ingress; DNS resolution works; network e2e suite passes in CI.

### Phase 4 — Storage (2–3 weeks)

- Local-path provisioner and default StorageClass; PV/PVC binding and reclaim policies; StatefulSet persistence across pod restarts.
- Document local-volume backup semantics; add an optional volume snapshot/backup hook if feasible.

**Exit criteria:** Postgres data survives pod deletion and recreation; volume lifecycle tests pass; disk-usage accounting is visible in status.

### Phase 5 — Add-ons, Helm, metrics (3–4 weeks)

- Embedded add-on charts; Helm controller; managed labels, ownership visibility, drift reporting.
- metrics-server and `kubectl top`; basic HPA.
- `konex status` with component and add-on health; `/metrics`, event aggregation, structured logs.

**Exit criteria:** A fresh install provides DNS, ingress, metrics, and storage with no manual steps; `konex status` reports health and add-on drift.

### Phase 6 — Operational safety (4–6 weeks)

- Self-healing datastore: verified rolling snapshots, integrity check on boot, automatic restore with quarantine, `konex backup` and `konex restore`.
- Automatic certificate renewal and expiry warnings surfaced in health output.
- `konex doctor` (certs, cgroup driver, disk, CNI/DNS, ServiceLB, port conflicts, recent warning events) and `konex debug` bundle.
- `konex reset`; uninstall `--verify` checking nftables/iptables rules, CNI configs, containerd state, mounts, systemd units, and directories for residue.
- Disk/image lifecycle: image GC, container log rotation/caps, ephemeral-storage accounting, eviction thresholds.
- Secure defaults: 0600 tokens, optional token rotation, checksum-verified installs.

**Exit criteria:** Fault injection passes — kill -9 during a datastore write, corrupted database auto-restore, disk full triggers eviction, certificate renewal does not disrupt workloads, uninstall verify reports zero residue.

### Phase 7 — Upgrades and releases (3–4 weeks)

- Release channels (`edge`, `stable`, `LTS`), version-skew checks, pre-upgrade snapshot, A/B slots, health gate, automatic rollback, resumable interrupted upgrades.
- Built-in upgrade controller and `konex upgrade` / `konex rollback`.
- Add-on upgrades governed by ownership rules.

**Exit criteria:** N-1 → N and N → N-1 upgrade/rollback pass on VMs; interrupted upgrades recover; failed health checks trigger automatic rollback.

### Phase 8 — Extensibility and compatibility (3–5 weeks)

- CRDs; admission and conversion webhooks; secrets encryption at rest by default; Pod Security admission; seccomp/AppArmor pass-through; optional audit logging.
- Smoke-test a real operator (for example cert-manager) and a set of Helm charts.
- Rootless hardening across supported distributions; multi-node spike (agent join, token, API load balancing) — include only if it stays lightweight.

**Exit criteria:** An operator with CRDs runs; chart suite passes; conformance results with known gaps are published.

### Phase 9 — Hardening, performance, release (3–4 weeks)

- Performance benchmarks against budgets; soak/chaos; fuzzing of config and datastore edge cases; security review.
- Documentation: architecture, install, configuration profiles, troubleshooting, runbooks, compatibility and known gaps.
- Reproducible release builds with checksums/signatures; installer; container image.
- Tag v0.1 (single-node, rootless-first, documented limits).

**Exit criteria:** Release pipeline works; budgets are met or deviations documented; install/upgrade/rollback/e2e/chaos suites are green; security and correctness reviews complete.

## 6. Non-functional targets

Provisional targets; baseline in Phase 1 and ratchet each phase.

- **Footprint:** distribution archive under ~150 MB; installed disk under ~300 MB excluding container images and volumes.
- **Startup:** fresh install to ready node under 30 s on a modern machine with warm page cache; control plane ready under 15 s after host reboot.
- **Memory:** control plane plus agent idle RSS under 350 MB (measure, publish, and track regressions).
- **API latency:** local read p99 under 20 ms; watch propagation p99 under 1 s.
- **Workload start:** P50 under 2 s and P95 under 5 s, excluding image pull.
- **Datastore:** committed writes survive `kill -9` (WAL + fsync); default hourly verified snapshots plus snapshots before upgrades/resets (retention configurable); RPO ≤ 1 hour by default; automatic restore RTO under 60 s from the latest good snapshot.
- **Scale:** 100 pods, 1,000 API objects, and 50 services on a modest single node without destabilizing the control plane.
- **Security:** authenticated API by default; secrets encrypted at rest with a local key; 0600 key/token files; signed and checksummed artifacts; dependency scanning free of known criticals at release.

## 7. Testing strategy

- **Unit:** config validation and precedence, datastore adapter, snapshot/restore, version logic.
- **Integration:** component wiring; SQLite fault injection (corrupt pages, disk full, `kill -9`); upgrade state machine.
- **E2E on VMs:** Linux amd64 and arm64 (emulated), rootless and rootful; install, apply workloads, host reboot, uninstall `--verify`; network and storage suites.
- **Kubernetes conformance:** single-node via sonobuoy; results and known gaps published per release.
- **Chaos:** power-loss simulation (dm-flakey), network partitions, disk fill, certificate expiry via clock manipulation, corrupted datastore, interrupted upgrade.
- **Performance:** startup, idle RSS, pod density (e.g., 100 pods), API throughput/latency; trended per release.
- **Security:** dependency/container scans, secret-leakage tests, permission audits, fuzzing of config and API-facing parsers.
- **Upgrade matrix:** N-1 → N and rollback, add-on upgrades, resume after interruption.

## 8. Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Kubernetes scope explosion | Stay thin over upstream; reject implementations of upstream components unless required for a differentiator. |
| SQLite write contention/scale | Benchmark early in Phase 1; WAL; kine-style adapter; keep etcd adapter path open. |
| Upstream churn and version drift | Pin baseline, isolate upstream in wrappers, automated upstream-upgrade CI, maintain N-1. |
| Rootless kernel/distro limitations | Test matrix across distros; documented rootful fallback; `konex doctor` detects problems. |
| CNI/kernel variance | Explicit compatibility matrix, feature detection, diagnostics; defer NetworkPolicy if it destabilizes. |
| Size/startup/memory regressions | CI budgets, per-phase measurement, trimming. |
| Upgrade breakage | Pre-upgrade snapshot, health gate, rollback, interrupted-upgrade tests. |
| Scope creep toward multi-node/HA | Explicit non-goals; revisit only after v1.0. |
| Name collisions (Conex/Connex brands) | "Konex" styling; trademark and domain checks before public release. |

## 9. Compatibility and supported platforms

- **Nodes:** Linux amd64 and arm64 (armv7 optional later); kernel 5.15+ recommended, 5.10 best-effort; nftables, cgroup v2, and unprivileged user namespaces for rootless.
- **Host OS:** systemd-based distributions (Ubuntu 22.04+, Debian 12+, current Fedora, others validated in the CI VM matrix).
- **Bundled runtime payload:** containerd 2.x (pin in ADR), runc, CNI plugins.
- **Kubernetes compatibility:** latest stable upstream at project start, N-1 tracked; `kubectl`, Helm, CRDs, admission webhooks. Cloud-provider APIs and Windows are out of scope.
- **Host dependencies:** none beyond the kernel and systemd; rootless additionally requires user namespaces. Whether to bundle a `kubectl` binary or shim is an open question (below).

## 10. Open questions

- Exact Kubernetes baseline version and support window.
- CNI choice (Flannel versus a simpler single-node default) and NetworkPolicy commitment.
- SQLite driver: pure-Go versus statically linked cgo (resolved by Phase 1 benchmarks).
- Multi-node support: v0.1 or a later minor?
- Bundle a `kubectl` binary or rely on the user's upstream `kubectl`?
- License (Apache-2.0 proposed; decide before first public release).
- Volume backup/snapshot semantics for local-path volumes.
- Support for armv7 and other architectures.
- Default for audit logging (off by default proposed).

## 11. v1.0 definition of done

- [ ] Static `konex` binary (linux/amd64, linux/arm64) installs, starts, and runs rootless by default with no host dependencies beyond kernel and systemd.
- [ ] Core Kubernetes APIs work with upstream `kubectl`; Helm, CRDs, and at least one real operator work.
- [ ] Workloads: Pods, Deployments, StatefulSets, DaemonSets, Jobs/CronJobs, Services (ClusterIP/NodePort/LoadBalancer), Ingress, ConfigMaps, Secrets, PV/PVC, HPA, RBAC, namespaces.
- [ ] System add-ons: CoreDNS, ingress, ServiceLB, local-path storage, metrics-server; managed labels and drift visibility.
- [ ] Operational safety: verified snapshots and auto-restore, backup/restore, certificate auto-renewal, atomic upgrade with rollback, `doctor`, `reset`, uninstall verification, image GC, log rotation, eviction.
- [ ] Security baseline: authentication required, secrets encrypted at rest, Pod Security, 0600 tokens, signed/checksummed artifacts, clean critical-dependency scans.
- [ ] Conformance results and known gaps published; architecture, install, troubleshooting, and runbook docs complete.
- [ ] Reproducible release pipeline; install/upgrade/rollback/e2e/chaos suites green.
- [ ] Startup, memory, footprint, and API-latency budgets met or deviations documented.

## 12. Immediate next steps

1. Write the ADRs from Section 2 and pick the Kubernetes baseline.
2. Stand up the VM harness and CI skeleton.
3. Start Phase 1's bootstrap + API server + SQLite + agent path, with datastore durability primitives included from the start.
