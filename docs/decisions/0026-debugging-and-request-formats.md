# ADR 0026: Ephemeral containers, RuntimeClasses, and request formats

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The conformance tests and the commands of kubectl need several parts of the API that do not belong to
a workload: containers for debugging, RuntimeClasses, dry runs, a second group for events, and bodies
in Protobuf.

## Decision

- **Ephemeral containers** are only added through the subresource `ephemeralcontainers`, and never
  changed or removed. The agent starts them once, also while init containers still run. They do not
  influence the phase or the readiness of their Pod.
- **RuntimeClasses.** The API copies the overhead and the scheduling rules to new Pods, and refuses Pods
  whose class does not exist. The agent passes the handler to containerd. `runc` is the only one that
  is configured. Pods with another handler wait with the event `FailedCreatePodSandBox`.
- **PodTemplates** are stored and checked, but nothing uses them, as in upstream.
- **Dry run.** The request runs completely, and the datastore rolls the transaction back at the end.
  There is no second code path that could answer differently.
- **`events.k8s.io`.** Events are stored once, in the form of the core group. The server renames the
  fields for the other group, including those in patches and field selectors.
- **Protobuf** is accepted in all bodies. A script derives a table of all messages from the Go types,
  because the `.proto` files do not say whether a zero has a meaning. One small decoder
  converts bodies to JSON with this table. Everything after it only knows JSON.
- **Empty texts** count as missing values when defaults are set, as in upstream.

## Consequences

- Answers are always JSON. Clients that accept nothing but Protobuf do not work.
- The table must be generated again for a new version of Kubernetes (`proto/README.md`).
- The roles `edit` and `admin` do not allow ephemeral containers.
