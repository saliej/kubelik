# Konex Implementation Plan

**Status:** Phase 7 done · **Version:** 0.4 · **Date:** 2026-12-30

Konex (named after **CONEX** — *Container Express*, the U.S. Army's standardized steel container introduced around 1950 and the direct forerunner of the intermodal shipping container) is a lightweight, single-binary Kubernetes distribution for a personal machine, implemented in Rust. It aims to be fast, robust, and performant while covering the major K3s features, and to fix the operational pain points K3s users commonly report.

The CLI is **`knx`**. Configuration is **JSON** (schema version 1), not YAML.

**Implemented so far:**

- Rust package `konex` with binary `knx` (edition 2024).
- JSON configuration: file discovery, profiles (`dev`, `home`, `edge`), flag/environment/file precedence, strict validation, and source tracking.
- `knx version`, `knx config show [--sources]`, and `knx config validate`.
- 205 unit, 21 configuration resolution, 19 CLI, 20 datastore, 12 certificate, 64 API, 77 controller,
  and 33 server tests; CI workflow (format, clippy, tests).
- Reproducible static builds for linux/amd64 and linux/arm64 (`scripts/build-release.sh`).
- systemd units, and VM tests of the release archive on a clean Debian system.
- Documentation: configuration reference, ADRs, example configuration.

- Resource store library on SQLite (ADR 0006): revisions, watches, compaction, snapshots, and
  restore.
- Certificate authority, certificates, and administrator kubeconfig (ADR 0007).
- `knx server`: TLS, client certificates, health checks, version, discovery, clean shutdown, and
  systemd readiness (ADR 0008).
- API resources Namespace, Node, Pod, Event, Deployment, ReplicaSet, and Lease: reads, writes,
  patches, watches, validation, defaults, and tables for `kubectl` (ADR 0009).
- Garbage collection, ReplicaSet and Deployment controllers, and a scheduler (ADR 0010).
- Bundled container runtime (ADR 0011), and an agent that runs Pods as root (ADR 0012) and
  as a regular user (ADR 0013).
- ConfigMaps and Secrets, as environment variables and volumes (ADR 0014).
- `kubectl logs`, `exec`, `attach`, `cp`, and `port-forward`, and log rotation (ADR 0015).
- Probes, lifecycle hooks, and active deadlines (ADR 0016).
- Jobs and CronJobs (ADR 0017), StatefulSets and DaemonSets (ADR 0018).
- Services, Endpoints, and EndpointSlices as objects (ADR 0019).
- ServiceAccounts and their tokens (ADR 0020), and role-based access control (ADR 0021).
- PriorityClasses, preemption, and preferred node affinity (ADR 0022).
- Graceful shutdown of the node (ADR 0023).
- ReplicationControllers, the `scale` subresource, and PodDisruptionBudgets with evictions
  (ADR 0024).
- ResourceQuotas and LimitRanges (ADR 0025).
- Networking (ADR 0027), cluster DNS (ADR 0028), Ingresses (ADR 0029), and NetworkPolicies (ADR 0030).
- PersistentVolumes, and a provisioner for local directories (ADR 0031, [storage](storage.md)).
- Usage of nodes and Pods for `kubectl top` (ADR 0032), and HorizontalPodAutoscalers (ADR 0033).
- [Status, metrics, and logs](monitoring.md) of the server and its add-ons (ADR 0034).
- Server-side apply with the owners of fields (ADR 0035), and [Helm charts](helm.md) (ADR 0036).
- [Snapshots, recovery, and backups](operations.md) (ADR 0037), and renewal of certificates while the server
  runs (ADR 0007).
- Protection against full disks and memory (ADR 0038), and `knx doctor` and `knx debug` (ADR 0039).
- [Upgrades](operations.md#upgrades) with a trial and a rollback (ADR 0040).
- `knx reset`, and scripts that install and uninstall Konex ([installation](installation.md)).

- Custom resources (ADR 0041) with rules in CEL (ADR 0042), webhooks for admission and conversion (ADR 0043),
  admission policies (ADR 0044), and API groups of other servers (ADR 0049).
- Encryption of Secrets (ADR 0045), Pod Security (ADR 0046), seccomp and AppArmor (ADR 0047), and an
  [audit log](operations.md#audit-log) (ADR 0048).

**Not yet implemented:** see the known gaps in the [conformance results](conformance.md).

> **Scope note.** The first draft of this plan assumed Go and reuse of upstream Kubernetes libraries. The Rust-native decision (ADR 0001) makes the control-plane work substantially larger. v1 is therefore a deliberately scoped, conformance-tested single-node Kubernetes subset; compatibility gaps are documented rather than hidden.

## 1. Goals and non-goals

### Goals

- One static Rust binary (`knx`) that bundles the control plane, node agent, networking, DNS, ingress, storage provisioner, and system add-ons, with the runtime payload (containerd, runc, CNI plugins) embedded and extracted on first start.
- Kubernetes-compatible API for the supported feature set: upstream `kubectl`, Helm charts, operators, and CRDs work.
- Single-node operation as the primary, first-class mode; multi-node remains a possible extension behind the same API.
- Fast and lean: low idle memory, quick startup, small install footprint, offline-capable.
- Operationally safe: durable embedded datastore, atomic upgrades with rollback, automatic certificate renewal, clean reset/uninstall, integrated diagnostics, and disk/image lifecycle management.
- Rootless-first, systemd cgroup v2, Linux amd64 and arm64.
- Predictable configuration: JSON, profiles, `KNX_*` environment variables, flags, documented precedence, and validation failures that explain themselves.

### Non-goals (v1)

- High-availability control plane and embedded etcd (the datastore interface stays pluggable).
- Cloud-provider integrations and a cloud controller manager.
- Windows nodes; macOS/Windows host support (a Linux VM containment path may be revisited later).
- eBPF dataplane (nftables is the v1 dataplane); CNI/CSI plugin authoring.
- Bundled monitoring/logging stacks (a lightweight metrics surface and optional add-ons only).
- The full Kubernetes API surface; unsupported APIs and features are documented explicitly.
- Multi-tenant isolation beyond standard Kubernetes RBAC, Pod Security, secrets encryption at rest, and optional audit logging.

## 2. Key design decisions

- **D1 — Rust-native core with Kubernetes-compatible API.** All Konex-owned code is Rust on tokio. Resource schemas come from `k8s-openapi` (pinned baseline) rather than hand-modeled; Konex implements discovery, REST/watch semantics, storage, admission invocation, scheduling, controllers, and the kubelet-like agent. No upstream Go Kubernetes control-plane binaries are embedded. Runtime dependencies remain bundled external programs: containerd, runc, CNI plugins, and (if a Rust renderer is not viable) the Helm CLI. Rationale: one language and toolchain, control over footprint and lifecycle, as required by ADR 0001. Consequence: larger scope, so v1 compatibility is conformance-tested and documented.
- **D2 — Embedded SQLite datastore.** SQLite (bundled with `rusqlite`) in WAL mode behind a Konex resource storage layer with resource versions, watch fan-out, verified snapshots, and automatic restore. An etcd adapter remains a future option for HA. The settings `snapshotIntervalMinutes` and `snapshotRetention` control the snapshots.
- **D3 — containerd runtime via CRI.** Integrate through a Rust gRPC client (tonic). Bundle containerd, runc, and CNI plugins in the payload so a fresh install needs no host dependencies beyond the kernel and systemd. Support rootless containerd.
- **D4 — Networking defaults.** CNI configuration managed by the agent, nftables-based service proxy, CoreDNS, Traefik ingress, and a ServiceLB implementation. NetworkPolicy support depends on the chosen CNI and is decided in Phase 3. eBPF is deferred.
- **D5 — Single binary, supervised components.** `knx server` and `knx agent` run under one supervisor; components are tokio tasks or child processes, and containerd/runc are child processes. State lives under `dataDir`. The `knx` CLI owns bootstrap and lifecycle commands.
- **D6 — JSON configuration with explicit provenance.** Config files are JSON (`schemaVersion` 1), selected through `--config`, `KNX_CONFIG`, or `$XDG_CONFIG_HOME/konex/config.json`; no implicit `/etc` lookup. Precedence: flags > `KNX_*` environment > file > profile defaults > built-in defaults. Semantic validation applies to the effective configuration; structural/type errors are always rejected. `knx config show --sources` reports the origin of every value. Details in [configuration.md](configuration.md) and ADR 0003.
- **D7 — Compatibility baseline.** Pin the newest stable Kubernetes minor supported by a published `k8s-openapi` release (Kubernetes 1.37 with `k8s-openapi` 0.29.0, see ADR 0004), track the previous minor (N-1), and run the Kubernetes conformance suite on single-node configurations. Prioritize the APIs needed for the v1 feature set; publish gaps.
- **D8 — Packaging and trust.** Release artifacts are static Rust binaries for linux/amd64 and linux/arm64, with a checksummed/signed installer and an optional systemd unit. No unverified `curl | sh` default. Tokens and private keys are stored `0600`.
- **D9 — Ownership visibility.** Everything Konex manages is labeled `app.kubernetes.io/managed-by=konex`. System add-ons are visible as managed, and user edits that would be reverted appear as drift in `knx status` rather than being silently overwritten.

## 3. Repository layout

Current layout:

```text
konex/
├── Cargo.toml
├── Cargo.lock
├── config.example.json
├── proto/                      # CRI definition
├── src/
│   ├── bin/knx.rs              # knx entry point
│   ├── agent/                  # node agent: containerd, Pods, node status
│   ├── api/                    # API objects: validation, defaults, patches, selectors, tables
│   ├── cli.rs                  # CLI parsing and config commands
│   ├── config/
│   │   ├── mod.rs              # public configuration API and constants
│   │   ├── error.rs            # ConfigError
│   │   ├── model.rs            # schema, enums, effective config, overrides
│   │   └── resolve.rs          # discovery, precedence, validation
│   ├── controllers/            # controllers, scheduler, and event recorder
│   ├── datastore/              # resource store: writes, watches, snapshots, restore
│   ├── files.rs                # durable file operations
│   ├── kubeconfig.rs           # administrator kubeconfig
│   ├── pki.rs                  # certificate authority and certificates
│   ├── server/                 # knx server: TLS, HTTP endpoints, lifecycle
│   └── lib.rs
├── tests/
│   ├── api.rs                  # API objects without HTTP
│   ├── server.rs               # compiled binary over TLS
│   ├── cli_config.rs           # compiled-binary CLI behavior
│   ├── config_resolution.rs    # resolution contract tests
│   └── vm/                     # VM harness for release archives
├── scripts/                    # release archives, container runtime, and test images
├── packaging/                  # install and uninstall scripts, systemd units
├── docs/
│   ├── implementation-plan.md
│   ├── configuration.md
│   ├── releasing.md
│   ├── systemd.md
│   └── decisions/
│       ├── 0001-implement-in-rust.md
│       ├── 0002-cli-name-knx.md
│       ├── 0003-json-configuration.md
│       ├── 0004-kubernetes-api-baseline.md
│       └── 0005-release-artifacts-and-signing.md
└── .github/workflows/          # ci, release-build, vm
```

Planned modules under `src/` as phases land: `net/`, `storage/`, `addons/`, `lifecycle/`, `diagnostics/`.
The crate can be split into a Cargo workspace (`crates/*`) when build times or boundaries
justify it.

## 4. Component plan

| Component | Rust approach | Notes |
| --- | --- | --- |
| API server | Build (tokio + axum/hyper; `k8s-openapi` types) | Discovery, REST, watch, resource versions, strategic merge/server-side apply subset; TLS via rustls; mTLS component certs + bootstrap tokens; RBAC. |
| Datastore | Build (`rusqlite`, WAL) | Resource storage layer with revisioning and watch fan-out, verified snapshots, auto-restore, backup/restore CLI. |
| Scheduler | Build | Resource fit, affinity/anti-affinity, taints/tolerations, priorities; explain pending reasons. |
| Controller manager | Build | Deployments/ReplicaSets, StatefulSets, DaemonSets, Jobs/CronJobs, Endpoints/Slices, ServiceAccounts, ConfigMaps/Secrets, namespaces, quotas; plus Konex bootstrap/upgrade controllers. |
| Agent | Build kubelet-like agent | Pod sandbox lifecycle via CRI, probes, resource limits, volume mounts, eviction, graceful shutdown/drain. |
| Runtime | Bundle containerd, runc, CNI plugins | Extract on first start; rootless mode; registry/mirror configuration. |
| CNI | Managed configuration, invoke plugins | Pod-to-pod and pod-to-service connectivity; policy decision in Phase 3. |
| Service proxy | Build (nftables) | ClusterIP, NodePort, LoadBalancer, EndpointSlices. |
| DNS | CoreDNS managed add-on | Ready-gated startup; headless services. |
| Ingress | Traefik managed add-on | Ingress/IngressClass; Gateway API out of scope for v1. |
| ServiceLB | Build | Bind LoadBalancer IPs on the host (LAN/loopback). |
| Storage | Local-path provisioner | Default StorageClass, PV/PVC lifecycle, reclaim policies; document node-local backup limits. |
| Helm/add-ons | Build controller + embedded charts | Helm rendering via bundled Helm CLI if a native renderer is not viable (ADR in Phase 5); managed labels, ownership visibility, drift reporting. |
| Metrics | Build (ADR 0032), instead of the metrics-server | `kubectl top` and basic HPA. |
| Observability surface | Build | `/healthz`, `/readyz`, `/metrics`, structured logs, event aggregation, debug bundle. |
| Security | Build/integrate | Bootstrap CA, certificate auto-renewal, secrets encryption at rest (AES-GCM envelope), Pod Security admission, seccomp/AppArmor pass-through, optional audit logging. |
| CLI | Build (`knx`) | Implemented: `version`, `config show`, `config validate`, `server`, `status`, `doctor`, `debug`, `backup`, `restore`, `cert rotate`, `reset`. Planned: `upgrade`, `rollback`, `registry add`. |
| Compatibility | Upstream | `k8s-openapi` types, conformance harness, Helm, CRDs, admission/conversion webhooks. |

## 5. Phased roadmap

The first version of this plan estimated weeks of work for one engineer per phase, for example 6 to
10 weeks for Phase 1. A coding agent does the implementation instead: the commits of Phases 0 and 1
span about three hours on 2026-12-29. The estimates are therefore removed. Phases are divided into
units that are merged one at a time, and their order matters more than dates. What does not get
faster in the same way is the work around the code: reviews and decisions by the maintainer, soak
tests, and tests on real hardware and other distributions.

### Phase 0 — Foundations (done, except for CI on GitHub)

- Done: Rust package, `knx` binary, JSON configuration with profiles/precedence/validation/source
  tracking, test suites, CI workflow, configuration reference, ADRs, example config.
- Done: Kubernetes API baseline (ADR 0004), reproducible static release builds and signing approach
  (ADR 0005), systemd unit skeletons, and an amd64 VM harness covering rootful and rootless use.
- Remaining: a first run of the CI workflows on GitHub, which needs a remote repository.

**Exit criteria:** CI runs format/clippy/tests; VM harness boots; API baseline is pinned; a static
release binary reports its version from a clean VM.

### Phase 1 — Vertical slice: run a Pod (done)

- Bootstrap: CA, component certs, and kubeconfig (done, ADR 0007). State directories:
  rootless `$XDG_DATA_HOME/konex` (or `$HOME/.local/share/konex`), rootful `/var/lib/konex`.
- Done: SQLite resource store with resource versions, watch fan-out, integrity check, snapshot and
  restore primitives (these are used by later phases).
- Done: API server subset, scheduler, and controllers (ADRs 0008 to 0010).
- Done: agent with containerd, rootful and rootless (ADRs 0012 and 0013).
- Done: install and uninstall scripts, systemd units, and `knx reset`. There is no separate
  `knx agent`, see ADR 0012.
- Done: baselines, see section 6.
- Done: VM harness covering rootless and rootful installs.

**Exit criteria:** From a clean VM: install → `knx config validate` → start → `kubectl apply` a
bare Pod and a 2-replica Deployment → Running → delete → uninstall. Baselines recorded.

### Phase 2 — Core workloads (done)

Units, in this order:

1. Done: ConfigMaps and Secrets as API objects, environment variables, and volumes (ADR 0014).
2. Done: `kubectl logs`, `exec`, `attach`, and `port-forward`, and log rotation (ADR 0015).
3. Done: probes, lifecycle hooks, and active deadlines (ADR 0016).
4. Done: image pull secrets (ADR 0012).
5. Done: Jobs and CronJobs (ADR 0017).
6. Done: StatefulSets and DaemonSets (ADR 0018). Volume claims followed in Phase 4.
7. Done: Services, Endpoints, and EndpointSlices as objects (ADR 0019). The data plane, the Service
   `kubernetes`, and the environment variables for Services are part of Phase 3.
8. Done: ServiceAccounts and tokens (ADR 0020), and RBAC (ADR 0021).
9. Done: priority classes, preemption, and preferred node affinity (ADR 0022).
10. Done: graceful shutdown of the node (ADR 0023).
11. Done: gaps that the conformance tests found: `emptyDir` in memory, sub paths in all volumes,
    deleting collections, the `scale` subresource, ReplicationControllers, PodDisruptionBudgets and
    evictions (ADR 0024), limits per index and success policies of Jobs, and the `proxy`
    subresource (ADR 0015).
12. Done: ResourceQuotas and LimitRanges (ADR 0025).
13. Done: RuntimeClasses, PodTemplates, `events.k8s.io`, ephemeral containers, dry run, and Protobuf in
    request bodies (ADR 0026).

Scope:

- Services/Endpoints/EndpointSlices objects (dataplane in Phase 3), ConfigMaps and Secrets (env and
  volumes), probes, resource requests/limits, restart policies, Jobs/CronJobs, StatefulSets,
  DaemonSets, namespaces, ServiceAccounts, basic RBAC, priority classes.
- Scheduling subset: resource fit, node affinity, taints/tolerations, priorities; pending reasons.
- Events, status explanations, graceful node drain/shutdown.
- Running realistic manifest sets in integration tests.

**Exit criteria:** A web Deployment, a Postgres StatefulSet, and a CronJob run; conformance subset
results are tracked. The first part is met. [Conformance results](conformance.md) exist for the
workload, node, authentication, and storage areas.

### Phase 3 — Networking (done)

Units, in this order:

1. Done: network of Pods and Services, load balancers, the Service `kubernetes`, and environment
   variables for Services (ADR 0027).
2. Done: CoreDNS as a managed add-on (ADR 0028).
3. Done: Ingress as API objects, and Traefik as a managed add-on (ADR 0029).
4. Done: NetworkPolicy, which is part of v1 (ADR 0030).
5. Done: discovery of the token issuer for other programs (OIDC).
6. Done: network resilience tests in the VM (replaced Pods, updates of the DNS server, removed firewall
   rules, another address of the host), and network [conformance](conformance.md).

**Exit criteria:** A workload is reachable from the host and LAN via NodePort, LoadBalancer, and
Ingress; DNS resolution works; network e2e suite passes in CI. All of this is met, except that CI needs a
remote repository, and network conformance ran by hand.

### Phase 4 — Storage (done)

- Done: local-path provisioner and default StorageClass; PV/PVC binding and reclaim policies;
  StatefulSet persistence across pod restarts (ADR 0031).
- Done: [backup semantics](storage.md#backup) of local volumes. There is no hook, because Konex cannot
  make copies consistent (ADR 0031).

**Exit criteria:** Postgres data survives pod deletion and recreation; volume lifecycle tests pass;
disk-usage accounting is visible in status. All of this is met.

### Phase 5 — Add-ons, Helm, metrics (done)

- Done: managed labels and drift reporting. Add-ons are lists of objects and not charts (ADR 0028).
- Done: [HelmCharts](helm.md), which Konex installs with the included Helm (ADR 0036).
- Done: `kubectl top`, without the metrics-server (ADR 0032).
- Done: HorizontalPodAutoscalers for CPU and memory (ADR 0033).
- Done: [`knx status`](monitoring.md) with the state of components and add-ons, and changes of their
  objects; `/metrics`, combined events, and structured logs (ADR 0034).
- Done: server-side apply, which Helm 4 needs (ADR 0035).
- Done: lists in several parts, ordered deletion of namespaces, and other gaps that the upstream
  tests of the API found (ADR 0009, [conformance results](conformance.md)).
- Decided: Helm stays a bundled program, because no Rust implementation covers its templates (ADR 0036).

**Exit criteria:** A fresh install provides DNS, ingress, metrics, and storage with no manual steps;
`knx status` reports health and add-on drift.

### Phase 6 — Operational safety (done)

- Done: self-healing datastore with verified rolling snapshots, integrity check on boot, automatic restore
  that keeps the damaged files, `knx backup` and `knx restore` (ADR 0037).
- Done: certificate renewal while the server runs, with the expiry in the status, and `knx cert rotate`
  (ADR 0007).
- Done: `knx doctor` and `knx debug` (ADR 0039).
- [Upgrades](operations.md#upgrades) with a trial and a rollback (ADR 0040).
- Done: `knx reset --verify` and `uninstall.sh --verify`, which look for leftovers (ADR 0039).
- Done: image garbage collection, limits for logs and ephemeral storage, and evictions (ADR 0038).
- Done: private files have the mode 0600, and `knx cert rotate --all` replaces the key for tokens. Verifying
  an archive before the installation is [documented](releasing.md#verify), and becomes automatic with
  `knx upgrade` in Phase 7.

**Exit criteria:** Fault injection passes — kill -9 during a datastore write, corrupted database
auto-restore, disk full triggers eviction, certificate renewal does not disrupt workloads,
uninstall verify reports zero residue. The VM test checks all of this.

### Phase 7 — Upgrades and releases

- Release channels (`edge`, `stable`, `LTS`), version-skew checks, pre-upgrade snapshot, A/B slots,
  health gate, automatic rollback, resumable interrupted upgrades.
- Built-in upgrade controller and `knx upgrade` / `knx rollback`.
- Add-on upgrades governed by ownership rules.
- All of this is done (ADR 0040), with one program and its predecessor instead of slots, and automatic upgrades
  by the server instead of a controller.

**Exit criteria:** N-1 → N and N → N-1 upgrade/rollback pass on VMs; interrupted upgrades recover;
failed health checks trigger automatic rollback.

### Phase 8 — Extensibility and compatibility (done)

- CRDs; admission and conversion webhooks; secrets encryption at rest by default; Pod Security
  admission; seccomp/AppArmor pass-through; optional audit logging.
- Smoke-test a real operator (for example cert-manager) and a set of Helm charts.
- Rootless hardening across supported distributions; multi-node spike (agent join, token, API load
  balancing) — include only if it stays lightweight.
- All of this is done (ADRs 0041 to 0049), except several nodes: version 0.1 has one node (ADR 0050). The VM test
  covers Debian, Ubuntu, and Fedora.

**Exit criteria:** An operator with CRDs runs; chart suite passes; conformance results with known
gaps are published.

### Phase 9 — Hardening, performance, release

- Performance benchmarks against budgets; soak/chaos; fuzzing of config and datastore edge cases;
  security review.
- Documentation: architecture, install, configuration, troubleshooting, runbooks, compatibility and
  known gaps.
- Reproducible release builds with checksums/signatures; installer; container image.
- Tag v0.1 (single-node, rootless-first, documented limits).

**Exit criteria:** Release pipeline works; budgets are met or deviations documented;
install/upgrade/rollback/e2e/chaos suites are green; security and correctness reviews complete.

## 6. Non-functional targets

Provisional targets; baseline in Phase 1 and ratchet each phase.

Baselines, measured in the test VM (`tests/vm`, 2 CPUs, 2 GB memory) without further Pods. Since
Phase 5, the node also runs the DNS server and the Ingress controller, whose images the installation
loads, and the runtime contains Helm.

| | Phase 1 (2026-12-29) | Phase 5 (2026-12-30) |
| --- | --- | --- |
| Installation until the node is ready | 1.6 s | 6.0 s |
| Start until the node is ready | 0.3 s | 1.6 s |
| Memory of `knx` and containerd, rootful | 66 MB | 81 MB |
| Memory of `knx`, containerd, and slirp4netns, rootless | 70 MB | 76 MB |
| Release archive | 53 MB | 76 MB |
| Unpacked runtime | 113 MB | 178 MB |

- **Footprint:** distribution archive under ~150 MB; installed disk under ~300 MB excluding container
  images and volumes.
- **Startup:** fresh install to ready node under 30 s on a modern machine with warm page cache;
  control plane ready under 15 s after host reboot.
- **Memory:** control plane plus agent idle RSS under 350 MB (measure, publish, and track
  regressions).
- **API latency:** local read p99 under 20 ms; watch propagation p99 under 1 s.
- **Workload start:** P50 under 2 s and P95 under 5 s, excluding image pull.
- **Datastore:** committed writes survive `kill -9` (WAL + fsync); default hourly verified snapshots
  plus snapshots before upgrades/resets (retention configurable); RPO ≤ 1 hour by default;
  automatic restore RTO under 60 s from the latest good snapshot.
- **Scale:** 100 pods, 1,000 API objects, and 50 services on a modest single node without
  destabilizing the control plane.
- **Security:** authenticated API by default; secrets encrypted at rest with a local key; 0600
  key/token files; signed and checksummed artifacts; dependency scanning free of known criticals at
  release.
- **Configuration:** resolution is deterministic; invalid input fails fast with an actionable error;
  `knx config show` output is valid JSON and round-trips as a configuration file.

## 7. Testing strategy

- **Configuration tests:** resolution contract tests against injected environments and temp files
  (precedence, discovery, profiles, dataDir derivation, source tracking, structural and semantic
  errors). No process-global environment mutation; parallel-safe.
- **CLI tests:** the compiled `knx` binary with `env_clear`, isolated `HOME`/`XDG_*`, temp
  config files, exact JSON/exit-code contracts. No network, sleeps, or timing assumptions.
- **Unit tests:** config validation and precedence, datastore adapter, snapshot/restore, version
  logic.
- **Component integration:** component wiring; SQLite fault injection (corrupt pages, disk full,
  `kill -9`); upgrade state machine.
- **E2E on VMs:** Linux amd64 and arm64 (emulated), rootless and rootful; install, apply workloads,
  host reboot, uninstall `--verify`; network and storage suites.
- **Kubernetes conformance:** single-node via sonobuoy; results and known gaps published per
  release.
- **Chaos:** power-loss simulation (dm-flakey), network partitions, disk fill, certificate expiry via
  clock manipulation, corrupted datastore, interrupted upgrade.
- **Performance:** startup, idle RSS, pod density (e.g., 100 pods), API throughput/latency; trended
  per release.
- **Security:** dependency/container scans, secret-leakage tests, permission audits, fuzzing of
  config and API-facing parsers.
- **Upgrade matrix:** N-1 → N and rollback, add-on upgrades, resume after interruption.

Tests must assert behavior — outputs, exit codes, state transitions, error messages — not internal
implementation details. Flaky patterns (sleep-based waits, shared global state, fixed ports,
host-dependent discovery) are disallowed.

## 8. Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Rust-native Kubernetes API/control-plane scope | Narrow v1 subset; reuse `k8s-openapi` types; conformance-first; small units that are merged one at a time. |
| API compatibility drift | Pin baseline, track N-1, automated conformance runs, document gaps. |
| SQLite write contention/scale | Benchmark early in Phase 1; WAL; resource layer; keep etcd adapter path open. |
| Helm rendering without the Go SDK | Bundle Helm CLI as an external payload or write an ADR-approved renderer in Phase 5. |
| Rootless kernel/distro limitations | Test matrix across distros; documented rootful fallback; `knx doctor` detects problems. |
| CNI/kernel variance | Explicit compatibility matrix, feature detection, diagnostics; defer NetworkPolicy if it destabilizes. |
| Size/startup/memory regressions | CI budgets, per-phase measurement, trimming. |
| Upgrade breakage | Pre-upgrade snapshot, health gate, rollback, interrupted-upgrade tests. |
| Scope creep toward multi-node/HA | Explicit non-goals; revisit only after v1.0. |
| Name collisions (Conex/Connex brands) | "Konex" styling; trademark and domain checks before public release. |

## 9. Compatibility and supported platforms

- **Nodes:** Linux amd64 and arm64 (armv7 optional later); kernel 5.15+ recommended, 5.10
  best-effort; nftables, cgroup v2, and unprivileged user namespaces for rootless.
- **Host OS:** systemd-based distributions (Ubuntu 22.04+, Debian 12+, current Fedora, others
  validated in the CI VM matrix).
- **Bundled runtime payload:** containerd 2.x (pin in ADR), runc, CNI plugins.
- **Kubernetes compatibility:** 1.37 baseline (ADR 0004), N-1 tracked;
  priority APIs for the v1 feature set; `kubectl`, Helm, CRDs, admission webhooks. Cloud-provider
  APIs and Windows are out of scope.
- **Configuration:** JSON schema version 1; CLI `knx`; environment prefix `KNX_`; user config at
  `$XDG_CONFIG_HOME/konex/config.json`; explicit system config convention `/etc/konex/config.json`.
- **Host dependencies:** none beyond the kernel and systemd; rootless additionally requires user
  namespaces. Whether to bundle a `kubectl` binary or shim is an open question (below).

## 10. Open questions

- v1 API feature subset beyond the Phase 1 subset in ADR 0004.
- Bundle a `kubectl` binary or rely on the user's upstream `kubectl`?
- License (Apache-2.0 proposed; decide before first public release).
- Support for armv7 and other architectures.
- When to split the single Rust package into a Cargo workspace.

## 11. v1.0 definition of done

- [ ] Static `knx` binary (Rust, linux/amd64, linux/arm64) installs, starts, and runs rootless by
  default with no host dependencies beyond kernel and systemd.
- [ ] Core Kubernetes APIs work with upstream `kubectl`; Helm, CRDs, and at least one real operator
  work.
- [ ] Workloads: Pods, Deployments, StatefulSets, DaemonSets, Jobs/CronJobs, Services
  (ClusterIP/NodePort/LoadBalancer), Ingress, ConfigMaps, Secrets, PV/PVC, HPA, RBAC, namespaces.
- [ ] System add-ons: CoreDNS, ingress, ServiceLB, local-path storage, metrics-server; managed
  labels and drift visibility.
- [ ] Operational safety: verified snapshots and auto-restore, backup/restore, certificate
  auto-renewal, atomic upgrade with rollback, `doctor`, `reset`, uninstall verification, image GC,
  log rotation, eviction.
- [ ] Security baseline: authentication required, secrets encrypted at rest, Pod Security, 0600
  tokens, signed/checksummed artifacts, clean critical-dependency scans.
- [ ] JSON configuration schema v1 with documented upgrade behavior for future schema versions.
- [ ] Conformance results and known gaps published; architecture, install, troubleshooting, and
  runbook docs complete.
- [ ] Reproducible release pipeline; install/upgrade/rollback/e2e/chaos suites green.
- [ ] Startup, memory, footprint, and API-latency budgets met or deviations documented.

## 12. Immediate next steps

1. Continue with Phase 8 in section 5.
2. Push to a remote repository and confirm that all CI workflows pass.
3. Choose a license and create the signing key before the first public release.
