# ADR 0009: API resources

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

ADR 0004 defines the API subset of Phase 1 and that objects are stored as JSON documents. This ADR
describes how requests are handled.

## Decision

- **One implementation for all types.** A table describes each type: names, defaults, validation,
  and selectable fields. The rest of the code does not depend on the type, except for bindings,
  grace periods of Pods, deletion of namespaces, and addresses and ports of Services (ADR 0019).
- **Unknown fields.** The document is converted to the `k8s-openapi` type and back; fields that
  are lost are unknown. By default the client gets a warning and the field is stored. With
  `fieldValidation=Strict`, the default of kubectl, the request fails.
- **Validation.** The types are checked first, then defaults are set, then the rules are checked.
  The rules cover what the scheduler and the agent rely on, not everything that upstream checks.
- **Concurrent writes.** Every write names the revision it is based on. Patches, and updates without
  a `resourceVersion`, are repeated with the latest version after a conflict.
- **Status.** `status` changes only through the `status` subresource, and nothing else does.
- **Deletion.** Pods with a node are marked and wait for the agent, which confirms with a grace
  period of zero. Finalizers are respected. A namespace is emptied by the server itself, and an
  interrupted deletion continues at the next start. `default` and `kube-system` cannot be deleted.
- **`scale`.** Deployments, ReplicaSets, and StatefulSets have this subresource.
- **`status`.** Writes to it can also change labels and annotations, as in upstream.
- **Order of lists.** Strategic merge patches put new entries as early as possible, as in upstream. A
  new container without further instructions thus becomes the first one.
- **Collections.** One request can delete all objects in a namespace that match a selector, but not
  all namespaces, as in upstream.
- **Watches.** With a selector, an object that starts or stops matching appears as added or deleted.
  The event log contains the previous document for this purpose (ADR 0006).
- **Dry run.** The request runs completely, including all checks, but the datastore rolls the
  transaction back. The answer has the old `resourceVersion`, or none for new objects.
- **JSON patches** are supported in addition to the patch types in ADR 0004, because
  `kubectl rollout undo` uses them.
- **Events** are removed one hour after they last happened, as in upstream Kubernetes. This is
  checked every five minutes.
- **OpenAPI.** kubectl 1.37 creates objects only if the OpenAPI v3 document says that the server
  supports `fieldValidation`. The document contains just that. It has no schemas and no request
  bodies: with request bodies, kubectl looks for schemas and prints a warning.

## Consequences

These were tried with kubectl 1.37.4 and do not work yet. Each fails with a clear message, except
`kubectl explain`, which prints a template error:

- `kubectl create namespace` and similar commands that build an object themselves, because they send
  Protobuf. `kubectl apply` and `kubectl create -f` work.
- `kubectl apply --server-side`.
- `kubectl explain`, because there are no schemas.
- `kubectl scale`, because there is no `scale` subresource. Changing `spec.replicas` works.

Lists are always complete: `limit` is ignored, which the API permits.
