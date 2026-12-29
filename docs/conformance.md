# Conformance results

The upstream conformance tests of Kubernetes 1.37.4 run against a rootless development server. Only
tests of areas that Konex already covers are listed. The other areas follow with their phase.

| Area | Date | Passed |
| --- | --- | --- |
| Workloads (`sig-apps`), without StatefulSets | 2026-12-29 | 42 of 42 |
| Nodes and Pods (`sig-node`) | 2026-12-29 | 90 of 101 |
| Authentication (`sig-auth`) | 2026-12-29 | 8 of 27 |
| Volumes and storage (`sig-storage`) | 2026-12-29 | 81 of 90 |
| Quotas (part of `sig-api-machinery`) | 2026-12-29 | 12 of 12 |
| Scheduling (`sig-scheduling`) | 2026-12-29 | 2 of 2 |
| Events (`sig-instrumentation`) | 2026-12-29 | 4 of 4 |
| Architecture (`sig-architecture`) | 2026-12-29 | 0 of 1 |
| Proxy to Pods and Services, status of Services (part of `sig-network`) | 2026-12-29 | 4 of 4 |

Tests that must run alone (`Serial`, `Disruptive`) are not included. The area
`sig-cli` and the rest of `sig-api-machinery` and `sig-network` have not been examined yet.

## Known gaps

All failures come from features that do not exist yet:

- API objects: certificate requests and trust bundles (`certificates.k8s.io`), and devices
  (`resource.k8s.io`). Lists ignore `limit` and always return everything.
- Pods: changing resources in place, and images as volumes.
- Networking (Phase 3): environment variables for Services, programs that find the API from inside of
  a Pod, and the discovery of the token issuer.
- Storage (Phase 4): PersistentVolumes, claims, StorageClasses, and objects for CSI drivers. The tests
  of StatefulSets complete their steps, but fail while they clean up, because they list claims.
- The test of the architecture needs two nodes, which Konex does not support.

## Running the tests

The suite needs a Service with the name `kubernetes`, which Konex does not create before Phase 3:

```sh
kubectl apply -f - <<<'{apiVersion: v1, kind: Service, metadata: {name: kubernetes}, spec: {ports: [{port: 443}]}}'
ginkgo --procs=10 --focus='\[sig-apps\].*\[Conformance\]' --skip='Serial|Disruptive|StatefulSet' e2e.test -- \
  --kubeconfig="$dataDir/admin.kubeconfig" --provider=skeleton \
  --allowed-not-ready-nodes=0
```

Stop only when all tests have ended. A test that is interrupted can be one that waits for something
that never happens.
