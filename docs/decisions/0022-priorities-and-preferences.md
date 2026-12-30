# ADR 0022: Priorities and preferred nodes

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

A single machine is full sooner than a cluster. Important Pods must be able to run anyway.

## Decision

- **PriorityClasses** give Pods their priority when they are created. `system-cluster-critical` and
  `system-node-critical` always exist.
- **Order.** Waiting Pods with a higher priority are scheduled first, and older ones first among
  equals.
- **Preemption.** If a Pod fits nowhere, the scheduler looks for a node where it would fit without
  Pods of a lower priority. It keeps as many of them as possible, the most important ones first,
  and deletes the others with their normal time to stop. If it is enough to wait for Pods that already stop, it
  deletes none. They use no resources once their containers ended, even if a finalizer keeps the object.
- **Reservation.** Each pass of the scheduler treats a Pod that waits for others to stop as if it
  already ran on its node. Pods with a lower priority therefore do not take the room, and nothing has
  to be remembered between passes.
- **Taints.** A taint with the effect `NoExecute` deletes Pods that do not tolerate it, and others after their
  `tolerationSeconds`. The server sets `timeAdded` when it stores a new one, so that a controller without a memory
  knows when this time began. Upstream only does this for its own taints.
- **Preferences.** Among suitable nodes, the order is: fewest taints with `PreferNoSchedule`, highest
  weight of preferred node affinity, fewest Pods.

## Differences from upstream

- Preferences are compared one after the other, not added up to a score.
- If several PriorityClasses are the global default, the lowest one counts. Upstream refuses the
  second one.
- Preemption does not consider PodDisruptionBudgets.
- Pod affinity, pod anti-affinity, and topology spread constraints are ignored. Replicas that refuse to share a node
  run on the only one, instead of waiting forever.
