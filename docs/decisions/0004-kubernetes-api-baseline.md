# ADR 0004: Kubernetes API baseline

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

ADR 0001 requires a pinned Kubernetes API baseline and `k8s-openapi` version before Phase 1.
Plan decision D7 says to pin the latest stable Kubernetes release at that point.

State on 2026-12-29:

| Kubernetes | Released | Latest patch | End of life | In `k8s-openapi` 0.29.0 |
| --- | --- | --- | --- | --- |
| 1.38 | 2026-12-16 | 1.38.0 | 2028-02-28 | No |
| 1.37 | 2026-08-26 | 1.37.4 | 2027-10-28 | Yes, generated from 1.37.2 |
| 1.36 | 2026-04-22 | 1.36.8 | 2027-06-28 | Yes, generated from 1.36.6 |

The latest stable release therefore has no published Rust types. The crate added 1.35, 1.36,
and 1.37 between about four and nine weeks after each upstream release.

A trial build against `k8s-openapi` 0.29.0 with the `v1_37` feature showed that the crate
provides types only:

- Unknown fields are silently dropped when an object is deserialized and serialized again.
- Invalid objects are accepted. A Pod named `BAD NAME`, a Pod without `spec`, and a Deployment
  with an empty `spec` all deserialize without error.
- Defaults are not applied. Some missing required fields become empty values instead.

This corrects ADR 0001, which expects the crate to keep defaults and validation aligned with
upstream. It keeps field names and types aligned; Konex must implement the rest.

## Decision

### Versions

- The API baseline is **Kubernetes 1.37**. Behavior and conformance are checked against the
  latest 1.37 patch release, currently 1.37.4.
- The type dependency, added when Phase 1 code first needs it, is pinned exactly:

  ```toml
  k8s-openapi = { version = "=0.29.0", features = ["v1_37"] }
  ```

- The baseline rule becomes: the newest stable Kubernetes minor supported by a published
  `k8s-openapi` release. This replaces "latest stable" in D7.
- N-1 is 1.36. It matters for upgrades from older Konex releases; one Konex build serves one
  Kubernetes minor.
- Supported `kubectl` versions are 1.36 to 1.38, following the upstream policy of one minor
  either side of the API server.

### Object handling

- The API server stores and serves objects as JSON documents. Typed structs are views used by
  validation, the scheduler, controllers, and the agent.
- Writes from typed code must not remove fields the types do not know. Controllers use patches
  or merge changes into the stored document.
- Defaulting and validation are explicit Konex code per resource, tested against the behavior
  of an upstream 1.37 API server.
- Unknown fields in requests follow the upstream `fieldValidation` modes (`Ignore`, `Warn`,
  `Strict`) and are never lost silently.
- Only JSON is served in Phase 1. Protobuf requests are refused with `415`; clients that list
  JSON as an alternative in `Accept` receive JSON.

### Phase 1 API subset

This is the smallest set expected to meet the Phase 1 exit criteria: a bare Pod and a
two-replica Deployment.

| Group and version | Resources | Purpose |
| --- | --- | --- |
| `v1` | `namespaces` | Scoping; `default` and `kube-system` are created at startup |
| `v1` | `nodes`, `nodes/status` | Agent registration and readiness |
| `v1` | `pods`, `pods/status`, `pods/binding` | Workloads, agent status, scheduling |
| `v1` | `events` | Explaining scheduling and start failures |
| `apps/v1` | `deployments`, `deployments/status` | Exit criterion |
| `apps/v1` | `replicasets`, `replicasets/status` | Required by Deployments |
| `coordination.k8s.io/v1` | `leases` | Node heartbeats |

- Verbs: `get`, `list`, `watch`, `create`, `update`, `patch`, and `delete`, where upstream
  supports them for the resource. Subresources support only the verbs their callers need.
- Patch types: JSON merge patch and strategic merge patch. Server-side apply is refused with a
  clear error until it is implemented.
- Non-resource endpoints: `/api`, `/apis`, `/version`, `/livez`, `/readyz`, and the OpenAPI
  documents `kubectl apply` needs. The exact OpenAPI requirement is to be confirmed by
  recording requests from an unmodified `kubectl`.

Deferred to later phases: Services and EndpointSlices, ConfigMaps, Secrets, ServiceAccounts,
RBAC, `pods/log`, `pods/exec`, CRDs, webhooks, and all alpha and beta APIs. Pods run without a
mounted service account token until ServiceAccounts are implemented. Unsupported resources are
absent from discovery and return `404`.

### Changing the baseline

- A minor upgrade updates the crate, its version feature, the conformance suite, and this
  decision (through a new ADR) in one change.
- Move to 1.38 once a `k8s-openapi` release supports it and the compatibility tests pass. If
  that happens before Phase 1 code depends on 1.37, adopt 1.38 directly.
- Do not release a Konex version on a baseline that is past end of life. For 1.37 that date is
  2027-10-28.

## Consequences

- Konex starts one minor behind upstream, with about ten months of upstream support left.
- Storing JSON documents preserves unknown fields but requires care in every typed write path.
- Defaulting and validation become visible work that Phase 1 estimates must include.
- The crate declares no minimum Rust version. The declared `rust-version` of 1.85 must be
  tested in CI when the dependency is added, and raised if necessary.
- Full conformance cannot pass in Phase 1. Only tests covering the subset are run, and the
  excluded areas are published.

## Alternatives considered

- **Kubernetes 1.38 with generated types:** rejected for now. It means running and maintaining
  the code generator to gain a release that is two weeks old.
- **Kubernetes 1.36:** rejected. It is fully supported by the crate but reaches end of life
  four months earlier and offers no benefit for this subset.
- **Typed structs as the storage format:** rejected because unknown fields would be lost.
- **Hand-written types:** rejected in ADR 0001.

## Follow-ups

- Record `kubectl` 1.36 to 1.38 traffic for the Phase 1 commands and use it as test fixtures.
- Pin containerd, runc, and the CNI plugins in a separate ADR.

## Sources

- [Kubernetes release schedule](https://github.com/kubernetes/website/blob/main/data/releases/schedule.yaml)
- [Kubernetes version skew policy](https://kubernetes.io/releases/version-skew-policy/)
- [k8s-openapi changelog](https://github.com/Arnavion/k8s-openapi/blob/master/CHANGELOG.md)
