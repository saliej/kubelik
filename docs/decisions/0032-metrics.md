# ADR 0032: Metrics of nodes and Pods

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

`kubectl top` and autoscaling need to know how much CPU time and memory Pods use. The plan names the
metrics-server as an add-on. It asks the kubelet of each node over HTTPS, and extends the API with an
APIService, which needs a server that forwards requests to other servers (API aggregation). Konex has no
kubelet API and no aggregation yet, and its one node is part of the same process.

## Decision

- **Konex serves `metrics.k8s.io/v1beta1` itself,** with the same answers as the metrics-server:
  `nodes` and `pods`, `get` and `list`, with label and field selectors. The roles `view`, `edit`, and
  `admin` can read them.
- **The agent reads counters every 15 seconds:** those of containers from containerd, and those of the
  node from `/proc`. Usage is the difference between two readings. Only the last two are kept, in memory.
- **Incomplete Pods are left out** until all of their running containers were measured twice. A part of a
  Pod would look like a sudden change to an autoscaler. Results older than 90 seconds are not used.
- **Memory is the working set,** as in the kubelet: without files that were not needed for some time.

## Consequences

- `kubectl top` works after about 30 seconds, without another image, Pod, or certificate, and offline.
- There is no history. Programs like Prometheus have to collect it.
- `watch` is not supported, as in the metrics-server.
- The API of the kubelet, for example `/stats/summary` and `/metrics/cadvisor`, does not exist.
- When API aggregation follows (Phase 8), somebody can still install another server for the same group.
  Then Konex must stop serving its own.

## Alternatives considered

- **The metrics-server.** Uses 20 to 60 MB of memory, and needs a kubelet API and aggregation only to
  move numbers from one part of Konex to another.
- **Reading control groups directly.** Would need to know how containerd names them in each mode.
- **Measuring only when somebody asks.** The first answer would have to wait for a second reading.
