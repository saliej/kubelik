# Conformance results

The upstream conformance tests of Kubernetes 1.37.4 run against a rootless development server. Only
tests of areas that Konex already covers are listed. The other areas follow with their phase.

| Area | Date | Passed | Failing, and why |
| --- | --- | --- | --- |
| ConfigMaps, Secrets, downward API, projected and `emptyDir` volumes, sub paths, variables, commands | 2026-12-29 | 109 of 109 | None |
| Workloads (`sig-apps`) | 2026-12-29 | in progress | See below |

## Known gaps in the workload tests

- ReplicationController, PodDisruptionBudget, the `eviction` subresource of Pods, and ResourceQuota
  do not exist yet.
- Jobs refuse `backoffLimitPerIndex`, `maxFailedIndexes`, `successPolicy`, and `FailIndex`.
- The `proxy` subresource of Pods does not exist yet.
- The tests of StatefulSets complete their steps, but fail while they clean up, because
  PersistentVolumeClaims do not exist before Phase 4.

## Running the tests

The suite needs a Service with the name `kubernetes`, which Konex does not create before Phase 3, and
clients that send JSON:

```sh
kubectl apply -f - <<<'{apiVersion: v1, kind: Service, metadata: {name: kubernetes}, spec: {ports: [{port: 443}]}}'
ginkgo --procs=10 --focus='\[sig-apps\].*\[Conformance\]' --skip='Serial|Disruptive' e2e.test -- \
  --kubeconfig="$dataDir/admin.kubeconfig" --provider=skeleton \
  --kube-api-content-type=application/json --allowed-not-ready-nodes=0
```

Stop only when all tests have ended. A test that is interrupted can be one that waits for something
that never happens.
