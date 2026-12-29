# ADR 0019: Services and their endpoints

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Services consist of objects and of a data plane that forwards connections. This ADR is about the
objects. The data plane is part of Phase 3.

## Decision

- **Addresses.** Services have addresses from 10.43.0.0/16, next to the network 10.42.0.0/24 of the
  Pods. The API assigns them, together with ports of the node from 30000 to 32767.
- **Conflicts.** The API looks at the present Services and holds a lock until the new one is
  stored. There is no separate record of used numbers that could differ from the Services.
- **Choosing numbers.** As in upstream, the addresses up to 10.43.0.255 and the ports up to 30085
  are assigned automatically only if nothing else is free. Users who choose their own numbers
  should take them from there. 10.43.0.1 is reserved for the API server.
- **EndpointSlices** have names that follow from the Service and its ports. Pods that use different
  numbers for a named port are in different slices, and a slice has at most 100 endpoints.
- **Endpoints** are written as well, because some programs still read them. If a Service has no
  selector, its Endpoints come from users and are repeated as slices.

## Differences from upstream

- Only IPv4 is supported. Other values of `ipFamilies` are refused.
- The names of slices are not random.
- Endpoints are deleted together with their Service by garbage collection. Those that a user wrote
  stay.
- `kubectl expose` and `kubectl create service` do not work, because they send Protobuf (ADR 0009).

## Not possible yet

- Nothing answers at the addresses and ports of Services until Phase 3. Services of the type
  `LoadBalancer` stay pending.
- The Service `kubernetes` and the environment variables for Services do not exist, because
  programs would try to connect to them.
