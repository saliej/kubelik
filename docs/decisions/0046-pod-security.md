# ADR 0046: Pod Security

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Pods can take over the machine if they may use its namespaces, directories, or all privileges. Kubernetes limits this
with labels of namespaces (`pod-security.kubernetes.io/enforce`, `audit`, and `warn`).

## Decision

**All checks of upstream**, for each version of the policy, with the same messages. A test compares the results with
the 2600 Pods that upstream uses for its own tests. It needs their files, so that it does not run by default.

**No limits without labels**, as in upstream. The cluster has no other default, because many charts would not work.

**Built in.** Pod Security comes before policies and webhooks. It looks at new Pods, at new images, and at new
ephemeral containers. Deployments and other objects with templates only cause warnings, because their Pods are
checked anyway. When a namespace gets a stricter level, the answer warns about present Pods that violate it.

## Consequences

- There are no exemptions for users, namespaces, or RuntimeClasses. Upstream has them in a file of the API server.
- A Pod that is allowed can still have more rights than necessary. The level `restricted` is the best choice for
  workloads that support it.
