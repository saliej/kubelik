# ADR 0043: Webhooks

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Operators and policy engines register webhooks, which the server asks before it stores an object, and which can change
the object. They usually run in Pods of the same cluster and use the API themselves, also while they
answer.

## Decision

**The registry asks**, and not the HTTP layer, because controllers of kubelik create objects without HTTP. Pods
of a Deployment go through webhooks like the ones that users create. The parts of the server appear as the users
`system:kube-controller-manager` and `system:kubelet`.

**No lock is held during a question.** A webhook that creates an object would otherwise wait for the request that
waits for it. Checks that need locks are repeated after the answers, so that a webhook sees the values that the
object really gets, for example the address of a Service.

**Connections** go to a ready Pod of the Service, over the same way as the proxy of the API. The
certificate must come from the authority in `caBundle`. A certificate that is in the bundle itself is also
accepted, because many webhooks create one that signs itself.

**Conversion.** Webhooks can also convert custom objects between versions. The server asks once for a whole list or
a batch of changes. The controllers that delete objects read and change them as they are stored, so that a broken
webhook can neither stop the garbage collection nor keep a namespace.

**Limits.** At most 256 requests of clients wait for webhooks at the same time, and others get the code 429. A
webhook that did not answer in time does not get questions about changes by the server itself for 30 seconds, and
its `failurePolicy` decides. Otherwise, one that is gone would delay all controllers with every change.

**Safety.** Configurations of webhooks and policies are exempt from them, so that a broken one can always be removed.

## Consequences

- Deleting a namespace or a definition does not ask webhooks about each object in it, unlike upstream. A
  webhook that does not answer cannot keep a namespace forever. A webhook cannot protect single objects from the deletion of
  their namespace, but it can refuse the deletion of the namespace.
- An endpoint of the Service that is no Pod of the cluster cannot be a webhook. A webhook outside has to use a URL.
- Events are shown in the core group, also if a client uses `events.k8s.io`.
- `managedFields` name the fields as they were in the version of the request. If a webhook renames fields, server-side
  apply does not recognize the owners of the other version.

## Alternatives considered

- **Asking in the HTTP layer:** the controllers of kubelik would bypass all policies.
