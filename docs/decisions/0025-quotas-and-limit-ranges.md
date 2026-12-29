# ADR 0025: Quotas and limit ranges

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

A ResourceQuota limits everything in a namespace together. A LimitRange gives containers default
amounts, and limits single containers and Pods. Upstream checks both with admission plugins that work
on cached objects and on the status of the quota.

## Decision

- **Counting.** When something is created, the API counts what the namespace uses at this moment, and
  holds a lock until the object is stored. The status of a quota is only for users, so that it cannot
  be wrong when it matters. Namespaces without a quota are not counted.
- **Status.** A controller counts again after changes, and at least every five minutes.
- **What counts.** Pods with their requests and limits, Services with their ports and load balancers,
  and with `count/RESOURCE.GROUP` every type in a namespace. As in upstream, Pods that ended do not
  count, and neither do Pods whose time to stop is over. All scopes for Pods are supported.
- **Order.** The defaults of a LimitRange apply first. Its limits are checked next, and quotas last.
- **Messages** are those of upstream. For generated names, they only contain the prefix. Otherwise,
  every attempt of a controller would look like a new problem.

## Consequences

- Creating many objects in a namespace with a quota becomes slower with the number of objects in it.
- Events do not count.

## Not possible yet

- Limits for PersistentVolumeClaims are stored but have no effect until Phase 4.
