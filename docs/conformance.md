# Conformance results

The upstream conformance tests of Kubernetes 1.37.4 run against a rootless development server. The
failures are listed below.

| Area | Date | Passed |
| --- | --- | --- |
| Workloads (`sig-apps`) | 2026-12-29 | 48 of 48 |
| Nodes and Pods (`sig-node`) | 2026-12-29 | 92 of 101 |
| Authentication (`sig-auth`) | 2026-12-29 | 9 of 27 |
| Volumes and storage (`sig-storage`) | 2026-12-29 | 90 of 90 |
| API (`sig-api-machinery`) | 2026-12-30 | 35 of 90 |
| Command line (`sig-cli`) | 2026-12-30 | 17 of 17 |
| Scheduling (`sig-scheduling`) | 2026-12-29 | 2 of 2 |
| Events (`sig-instrumentation`) | 2026-12-30 | 4 of 4 |
| Architecture (`sig-architecture`) | 2026-12-30 | 0 of 1 |
| Network (`sig-network`) | 2026-12-29 | 46 of 47 |
| NetworkPolicy (`sig-network`, not part of conformance) | 2026-12-29 | 51 of 51 |

Tests that must run alone (`Serial`, `Disruptive`) are not included.

## Known gaps

One network test cannot pass in rootless mode: "HostPort validates that there is no conflict between
pods with same hostPort but different hostIP and protocol". It connects from the address of the host,
which does not exist in the namespace of a regular user. The VM test checks the same ports from the
host in both modes.

All other failures come from features that do not exist yet:

- Extending the API: CustomResourceDefinitions, webhooks, admission policies, aggregated API servers,
  migration of stored versions, and priorities of requests (`flowcontrol.apiserver.k8s.io`). These are all
  failures of `sig-api-machinery`, and most of them are planned for Phase 8.
- API objects: certificate requests and trust bundles (`certificates.k8s.io`), and devices
  (`resource.k8s.io`).
- Pods: changing resources in place, images as volumes, and user namespaces. Pods with
  `hostUsers: false` do not start, because they would have more rights than expected.
- Storage: CSI drivers, block volumes, and snapshots. The tests for them are not part of conformance.
- StatefulSets: the update strategy `Recreate`, which is not enabled by default in upstream either.
- The test of the architecture needs two nodes, which Konex does not support.

## Running the tests

```sh
ginkgo --procs=10 --focus='\[sig-apps\].*\[Conformance\]' --skip='Serial|Disruptive' e2e.test -- \
  --kubeconfig="$dataDir/admin.kubeconfig" --provider=skeleton \
  --allowed-not-ready-nodes=0
```

Stop only when all tests have ended. A test that is interrupted can be one that waits for something
that never happens.
