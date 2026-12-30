# ADR 0030: NetworkPolicy

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The plan left open whether NetworkPolicy is part of v1. A cluster that stores policies without
enforcing them is dangerous, because users believe that their Pods are protected. The usual
implementations are additional agents, or network plugins that contain their own data plane.

## Decision

- **NetworkPolicy is part of v1**, in the form of the API `networking.k8s.io/v1`. All packets of Pods
  already pass through the firewall of the node (ADR 0027), so that no other component is necessary.
- **Rules.** The agent translates policies to chains in its table `ip kubelik`: one for each policy and
  direction, and one for each group of Pods with the same policies. The addresses of selected Pods
  are in a map, so that other Pods lose no time. The table is replaced at once if a policy, a Pod, or
  a namespace changes.
- **Services.** The rules see packets after the address of a Service was translated. A policy therefore
  always applies to Pods, no matter how a client reaches them.
- **New Pods** are protected from their first packet. If there are policies, containers only start after
  the firewall knows the address of their Pod.
- **Refused packets are dropped** without an answer. The firewall learns the address of a new client a
  moment after it starts, and the kernel of the client then tries again by itself.
- **The node** can always connect to its Pods, as upstream demands, because probes need this. The rules
  for outgoing connections also apply to connections from Pods to the node, for example to the API.

## Consequences

- Connections that exist when a policy changes continue.
- Pods with `hostNetwork` are part of the node: policies neither select them nor find them as peers.
- For a regular user, clients outside of the cluster have the address 10.41.0.2, so that an `ipBlock`
  can only allow all of them or none.
- If the firewall cannot be changed while policies exist, new containers do not start. The log says
  why.

## Alternatives considered

- **Store policies without an effect.** Would be easy to misunderstand.
- **The controller of kube-router, as in k3s.** Is another program with its own copy of the state, and
  uses iptables and ipset.
- **Refuse packets with an answer.** Shows mistakes faster, but new Pods would fail in the moment
  before the firewall knows them.
