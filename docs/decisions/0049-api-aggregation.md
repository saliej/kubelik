# ADR 0049: API aggregation

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Servers in Pods can add whole groups to the API, for example metrics for autoscaling (KEDA, the adapter for
Prometheus). They register with an `APIService`. Operators such as cert-manager also read APIServices, and stop if
the type does not exist.

## Decision

**The server passes requests on.** It finds out who sends a request, checks the permissions, and sends it to a ready
Pod of the Service, over the same way as webhooks (ADR 0043). This includes watches and upgraded connections.

**Identity.** The other server gets the name, groups, and UID of the user in headers (`X-Remote-User` and others), and
trusts them because of a client certificate. This certificate comes from an authority of its own (`front-proxy-ca`),
because everybody with a certificate of the cluster could otherwise act as any user. Headers of this kind from clients
are removed. The ConfigMap `extension-apiserver-authentication` publishes the authority, and libraries for such servers
read it.

**Paths** are decoded for the check of the permissions. The server refuses those that the other side could
understand differently, for example with an encoded slash or an empty part. Redirects are refused as well.

**APIServices** exist for all groups of kubelik and of custom types. A controller restores them. A server can replace
the group `metrics.k8s.io`, or the group of a custom type, but no other group of kubelik. There is no entry
for `metrics.k8s.io`, so that Helm can install one.

**Discovery.** The server asks each other server every 30 seconds, and after changes of its Service, which types it has.
This also decides about the condition `Available`. If a server does not answer, its last types stay visible and are marked as
`Stale`. Groups have the priorities of upstream. Before, a custom type could hide one of kubelik with the same name from
kubectl.

**Autoscaling** uses metrics of the types `External`, `Object`, and `Pods` from `external.metrics.k8s.io` and
`custom.metrics.k8s.io`. Controllers never wait for another server. They ask, and calculate a second later.

**FlowSchemas and PriorityLevelConfigurations** exist, because servers that are built with the libraries of Kubernetes
wait for them before they start to work. kubelik itself does not order requests in this way.

## Consequences

- Each request opens a new connection to the other server.
- The deletion of a namespace does not delete objects that another server stores.
- Services of the type `ExternalName`, and endpoints that are no Pods, cannot extend the API.
- `/openapi/v2` does not contain the types of other servers. kubectl uses version 3.

## Alternatives considered

- **Only storing APIServices.** Enough for cert-manager, but the objects would claim something that does not work.
- **The authority of the cluster for the client certificate.** Upstream warns about this as well.
