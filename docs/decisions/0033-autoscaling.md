# ADR 0033: Horizontal autoscaling

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

The plan asks for basic horizontal autoscaling. Many charts contain a HorizontalPodAutoscaler (HPA), so
the objects have to be accepted even if a single machine rarely needs them.

## Decision

- **Objects are stored in `autoscaling/v2`, and served in `autoscaling/v1` as well.** The older version
  only has a target for the usage of CPU. As upstream, it keeps the other metrics, the behavior, and the
  conditions in annotations, so that clients of either version lose nothing. It is the only type of the
  server with two versions. The subresource `scale` keeps its type `autoscaling/v1`, as upstream.
- **A controller evaluates each HPA every 15 seconds,** as often as there are new measurements
  (ADR 0032), and immediately after a change of its `spec`. It uses the calculation of upstream: the
  tolerance of 10 percent, Pods that are not ready or not measured, and limits for each direction.
- **Metrics of the types `Resource` and `ContainerResource` work,** for `cpu` and `memory`, with a share
  of the request or an average amount. The other types need another server that extends the API (ADR 0049). Without
  one, the condition `ScalingActive` says so. If other metrics of the same HPA work, it can still grow, but not
  shrink.
- **One set of rules.** Without `behavior`, upstream uses an older calculation. kubelik always uses the
  documented defaults: add up to 4 Pods or 100 percent in 15 seconds, and remove Pods only if the last
  5 minutes allow it.
- **The history is kept in memory.** After a start, the current size counts as the first
  recommendation, so that nothing shrinks in the first 5 minutes. The same happens after a pause of the
  machine or a change of its clock, because the history does not fit any more.

## Consequences

- `kubectl autoscale` and charts with an HPA work without another program.
- Manifests with `autoscaling/v1` still work. Managed fields are recorded in the version of each
  request, and are not converted. A server-side apply in one version therefore has no conflicts with
  owners in the other version, and does not take their fields away. An apply replaces the
  configuration of the same manager in the other version, so a manifest can move to `autoscaling/v2`.
  The first apply in the new version does not remove what the manager applied only in the old one.
- `minReplicas: 0` is refused, because it needs metrics from outside of the Pods.
- The status changes with each new value, which writes to the datastore up to four times per minute for
  each HPA.

## Alternatives considered

- **Accepting HPAs without acting on them.** Would look as if they worked.
- **Only `autoscaling/v2`.** Simpler, but older manifests and three tests of discovery need
  `autoscaling/v1`.
