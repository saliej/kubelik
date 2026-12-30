# Conformance results

The upstream conformance tests of Kubernetes 1.37.4 run against a rootless development server. The
failures are listed below.

| Area | Date | Passed |
| --- | --- | --- |
| Workloads (`sig-apps`) | 2026-12-30 | 48 of 48 |
| Nodes and Pods (`sig-node`) | 2026-12-30 | 97 of 101 |
| Authentication (`sig-auth`) | 2026-12-30 | 9 of 27 |
| Volumes and storage (`sig-storage`) | 2026-12-30 | 90 of 90 |
| API (`sig-api-machinery`) | 2026-12-30 | 87 of 90 |
| Command line (`sig-cli`) | 2026-12-30 | 17 of 17 |
| Scheduling (`sig-scheduling`) | 2026-12-30 | 2 of 2 |
| Events (`sig-instrumentation`) | 2026-12-30 | 4 of 4 |
| Architecture (`sig-architecture`) | 2026-12-30 | 0 of 1 |
| Network (`sig-network`) | 2026-12-30 | 46 of 47 |
| NetworkPolicy (`sig-network`, not part of conformance) | 2026-12-30 | 51 of 51 |

The table does not include tests that must run alone or need long (`Serial`, `Disruptive`, `Slow`). Of these, 34 of 35
passed on 2026-12-30, see below.

## Known gaps

One network test cannot pass in rootless mode: "HostPort validates that there is no conflict between
pods with same hostPort but different hostIP and protocol". It connects from the address of the host,
which does not exist in the namespace of a regular user. The VM test checks the same ports from the
host in both modes.

All other failures come from features that do not exist:

- API groups: certificate requests, trust bundles, and certificates for Pods (`certificates.k8s.io`), which are all
  failures of `sig-auth`.
- Devices (`resource.k8s.io`): the objects can be created, but kubelik has no drivers, so Pods that claim devices
  stay pending.
- The old version `autoscaling/v1`. Three tests of discovery ask for it. Use `autoscaling/v2`, as `kubectl` does.
- Pods: changing resources in place, images as volumes, and user namespaces. Pods with
  `hostUsers: false` do not start, because they would have more rights than expected.
- Storage: CSI drivers, block volumes, and snapshots. The tests for them are not part of conformance.
- Scheduling: affinity between Pods and topology spread constraints have no effect. Replicas that must not share a
  node still run on the only one.
- StatefulSets: the update strategy `Recreate`, which is not enabled by default in upstream either.
- The test of the architecture, and one for the rollback of a DaemonSet, need two nodes, which kubelik does not
  support.

"should support continue listing from the last key if the original version has been compacted away" passes if other
objects change meanwhile. If nothing changes in the cluster, the state of the first part stays the present one,
so that it never becomes too old, but the test expects this.

## Running the tests

```sh
ginkgo --procs=10 --focus='\[sig-apps\].*\[Conformance\]' --skip='Serial|Disruptive' e2e.test -- \
  --kubeconfig="$dataDir/admin.kubeconfig" --provider=skeleton \
  --allowed-not-ready-nodes=0
```

Stop only when all tests have ended. A test that is interrupted can be one that waits for something
that never happens.
