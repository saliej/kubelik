# ADR 0027: Network of Pods and Services

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Services need a data plane: something has to lead connections to the addresses and ports of a Service
to its Pods. Upstream uses kube-proxy, and k3s adds a load balancer that consists of Pods. kubelik has
one node, no process for either of them, and also has to work for regular users.

## Decision

- **Pods are connected to the host one by one** with the CNI plugin `ptp`, instead of a bridge. All
  packets pass through the firewall of the host, also those between two Pods. Replies always come back
  through the same translation, Pods see the address of their client, and rules between Pods are
  possible later.
- **Rules.** The agent translates Services and EndpointSlices to one nftables table, `ip kubelik`, and
  replaces it at once when something changes. Finding the Service takes the same time for any number of
  them. The rules are written again every minute, because other software can remove them.
- **Choice of a Pod.** Each connection goes to a random ready Pod. If there is none, Pods that still
  serve while they stop are used. With session affinity, the choice follows from the client address.
- **The network of Services is local.** The address 10.43.0.1/16 on the loopback interface makes the
  kernel keep all packets to Services. Connections to unused addresses, and to Services without
  Pods, are refused at once instead of leaving the host.
- **UDP.** The kernel remembers where a client sent its packets. The agent makes it forget entries that
  lead to a Pod that is gone.
- **The API** is available for Pods at 10.43.0.1, with the Service `kubernetes` in the namespace
  `default`. The server listens there as well, so that the API can stay at 127.0.0.1 for other hosts.
  For a regular user, a process in the namespaces of the containers opens the socket and passes it to
  the server.
- **Load balancers.** The node itself is the load balancer of Services with the type `LoadBalancer`,
  without additional Pods. A Service waits, with an event that says why, if one of its ports is used by
  another Service, a Pod, or a program of the host. The oldest Service wins. Services with a
  `loadBalancerClass` are left to others.
- **Regular users.** The same rules exist in the namespaces of the containers. slirp4netns leads the
  ports of the host there. Ports that a regular user cannot use move by 10000: port 80 becomes
  10080. An event of the Service says so.
- **Environment variables** describe the Services of the namespace, as upstream, unless
  `enableServiceLinks` is false.

## Differences from upstream

- Session affinity has no timeout, and changes when the number of Pods changes.
- `externalTrafficPolicy` and `internalTrafficPolicy` have no effect, because there is only one node.
  Client addresses are always preserved in rootful mode. Nothing answers at `healthCheckNodePort`.
- Node ports also work at 127.0.0.1. Packets from other hosts and Pods to loopback addresses are dropped,
  also if a rule changed their address. Endpoints and external addresses cannot be loopback, link-local, or multicast.

## Limitations

- For a regular user, Pods see all clients outside of the cluster with the address 10.41.0.2.
  `loadBalancerSourceRanges` therefore refuses them, unless it allows all addresses.
- SCTP only works inside of the cluster for a regular user.
- Firewalls of the host that drop forwarded packets also drop those of Pods. Docker does this by
  default, and so do ufw and firewalld. Pods of regular users are not affected.
- The networks of Pods and Services cannot be configured. There is no IPv6.

## Alternatives considered

- **Embed kube-proxy.** Contradicts ADR 0001 and adds a process with its own copy of all Services.
- **A proxy in the server.** Hides client addresses, copies all data, and connections would end when
  the server restarts.
- **eBPF.** Needs a new kernel and a compiler toolchain. The plan defers it.
