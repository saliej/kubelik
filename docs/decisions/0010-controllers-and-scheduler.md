# ADR 0010: Controllers and scheduler

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Deployments, ReplicaSets, and Pods need controllers and a scheduler. Upstream runs these as separate
processes with caches, work queues, and leader election, because clusters are large and have several
control plane nodes. kubelik has one server and at most a few hundred objects.

## Decision

- **Passes.** The controllers and the scheduler run in the server, one after the other. Each pass
  lists the current objects from the datastore and changes what differs from the desired state. A
  change of a Pod, Node, Namespace, or object with a controller starts the next pass, until a pass
  has nothing to do. There are no caches, so that decisions are never based on outdated data.
- **Time.** A pass reports when time alone requires another one, for example for `minReadySeconds`.
  An idle server does not poll. Failed operations are repeated after five seconds.
- **Isolation.** A failure for one object is logged and does not stop the work for others.
- **Garbage collection.** Dependents are deleted when none of their owners exist. Background,
  foreground, and orphan deletion are supported. Owners of unknown types count as existing.
- **Rollouts** follow the upstream rules for `RollingUpdate` and `Recreate`, and use the same
  labels, annotations, conditions, and events, so that `kubectl rollout` works.
- **Scheduling.** A node is suitable if it is ready and schedulable, and if taints, node selector,
  required node affinity, host ports, and resource requests fit. The node with the fewest Pods wins.
- **Events.** The same event for the same object increases a counter instead of creating more
  events.

## Consequences

- The cost of a pass grows with the number of objects. A release build created and scheduled 500
  Pods in 1.8 seconds, used 28 MB, and needed no measurable CPU time afterwards. Clusters with
  thousands of Pods need another measurement.
- Pod affinity and topology spread constraints are ignored. A Pod that relies on them is scheduled
  anyway. Priorities and preferred node affinity followed later (ADR 0022).
- If the size of a Deployment changes during a rollout, all versions get their share, as in upstream.
