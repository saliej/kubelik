# ADR 0024: PodDisruptionBudgets and evictions

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

`kubectl drain` and operators remove Pods with the `eviction` subresource, which respects
PodDisruptionBudgets. On a single node, a drain mostly happens before maintenance.

## Decision

- **Budgets.** A controller calculates the status as upstream does: `maxUnavailable` and percentages
  refer to the number of replicas that the owner of the Pods wants, and `minAvailable` as a number
  to the Pods that exist.
- **Evictions** use up one allowed disruption in the same write that checks it, so that two requests
  cannot both use the last one. The controller counts evicted Pods as gone for up to two minutes,
  until they really are. Refused requests get status 429, which `kubectl drain` repeats.
- **Pods that are not ready** follow `unhealthyPodEvictionPolicy`. Pods that wait or have ended can
  always be evicted.
- **Condition.** Evicted Pods get the condition `DisruptionTarget`, which failure policies of Jobs
  can refer to.

## Differences from upstream

- Preemption by the scheduler does not take budgets into account (ADR 0022). Upstream tries to
  respect them, but does not guarantee it.
- Owners other than Deployments, ReplicaSets, ReplicationControllers, and StatefulSets do not count
  for `maxUnavailable` and percentages.
