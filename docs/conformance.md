# Conformance results

The upstream conformance tests of Kubernetes 1.37.4 run against a rootless development server. Only
tests of areas that Konex already covers are listed. The other areas follow with their phase.

| Area | Date | Passed |
| --- | --- | --- |
| Workloads (`sig-apps`), without StatefulSets | 2026-12-29 | 42 of 42 |
| Nodes and Pods (`sig-node`) | 2026-12-29 | 92 of 101 |
| Authentication (`sig-auth`) | 2026-12-29 | 9 of 27 |
| Volumes and storage (`sig-storage`) | 2026-12-29 | 81 of 90 |
| Quotas (part of `sig-api-machinery`) | 2026-12-29 | 12 of 12 |
| Scheduling (`sig-scheduling`) | 2026-12-29 | 2 of 2 |
| Events (`sig-instrumentation`) | 2026-12-29 | 4 of 4 |
| Architecture (`sig-architecture`) | 2026-12-29 | 0 of 1 |
| Network (`sig-network`) | 2026-12-29 | 46 of 47 |
| NetworkPolicy (`sig-network`, not part of conformance) | 2026-12-29 | 51 of 51 |

Tests that must run alone (`Serial`, `Disruptive`) are not included. The area
`sig-cli` and the rest of `sig-api-machinery` have not been examined yet.

## Known gaps

One network test cannot pass in rootless mode: "HostPort validates that there is no conflict between
pods with same hostPort but different hostIP and protocol". It connects from the address of the host,
which does not exist in the namespace of a regular user. The VM test checks the same ports from the
host in both modes.

All other failures come from features that do not exist yet:

- API objects: certificate requests and trust bundles (`certificates.k8s.io`), and devices
  (`resource.k8s.io`). Lists ignore `limit` and always return everything.
- Pods: changing resources in place, and images as volumes.
- Storage (Phase 4): PersistentVolumes, claims, StorageClasses, and objects for CSI drivers. The tests
  of StatefulSets complete their steps, but fail while they clean up, because they list claims.
- The test of the architecture needs two nodes, which Konex does not support.

## Running the tests

```sh
ginkgo --procs=10 --focus='\[sig-apps\].*\[Conformance\]' --skip='Serial|Disruptive|StatefulSet' e2e.test -- \
  --kubeconfig="$dataDir/admin.kubeconfig" --provider=skeleton \
  --allowed-not-ready-nodes=0
```

Stop only when all tests have ended. A test that is interrupted can be one that waits for something
that never happens.
