# ADR 0018: StatefulSets and DaemonSets

- **Status:** Accepted
- **Date:** 2026-12-29

## Decision

- **Versions.** Both keep the versions of their Pod template as ControllerRevisions in the format of
  upstream, so that `kubectl rollout history`, `undo`, `restart`, and `status` work. The label
  `controller-revision-hash` of a Pod names its version.
- **StatefulSets** support `OrderedReady` and `Parallel`, `ordinals`, and the update strategies
  `RollingUpdate` with `partition` and `maxUnavailable`, and `OnDelete`. A Pod that is lost during a
  rollout returns with the version that it had, unless it is its turn.
- **DaemonSets** support `RollingUpdate` with `maxUnavailable` or `maxSurge`, and `OnDelete`. As in
  upstream, a node affinity for the name of the node is added, and the scheduler assigns the Pod.
- **Broken Pods stop the shrinking** of a StatefulSet with the policy `OrderedReady`, as in upstream.
  Only the first Pod that is not ready can be removed in this state.
- **Orphans.** After `kubectl delete --cascade=orphan`, a new object with the same selector takes
  over Pods and versions. Pods with the same template keep running.
- **Failed Pods** of a DaemonSet are replaced when they are at least 10 seconds old, so that a Pod
  that always fails does not keep the server busy.

## Differences from upstream

- A StatefulSet with a broken version recovers when the template is corrected. Upstream waits for
  the broken Pod until somebody deletes it. Konex replaces a Pod that is not ready and belongs
  neither to the version before the rollout nor to the new one.
- The node must be ready before Pods of a DaemonSet start.
- Pods that are shutting down count for `maxSurge`.

## Not possible yet

- `volumeClaimTemplates` are accepted, and the Pods refer to the claims. They wait with an error
  until Phase 4 adds volume claims, so that nobody mistakes temporary storage for a persistent one.
- The host names of single Pods need cluster DNS (Phase 3).
