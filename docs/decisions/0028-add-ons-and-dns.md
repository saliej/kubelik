# ADR 0028: Add-ons and cluster DNS

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Programs expect that a cluster has a DNS server for Services, and users expect an ingress controller.
Good implementations of both exist as container images. kubelik has to install and update them without
taking them away from users who want something else.

## Decision

- **Add-ons** are lists of objects in the binary (`src/addons/`). A controller creates what is missing.
  The objects have the label `app.kubernetes.io/managed-by=kubelik`, and `kubelik.dev/addon` with the name
  of the add-on.
- **Changes by users** stay until a version of kubelik has another definition of the same object. The
  annotation `kubelik.dev/version` identifies the definition. Deleted objects come back.
- **Settings.** `addons.dns` disables the add-on, which deletes its objects. Objects with the same name
  that somebody else created are never touched. A server without a container runtime leaves add-ons
  alone.
- **DNS** is CoreDNS, in the version that upstream uses for the same release. Its Service has the name
  `kube-dns` and the address 10.43.0.10, and the domain is `cluster.local`.
- **Pods** get this server if there is a Service `kube-system/kube-dns`, no matter who created it.
  Otherwise they use the resolver of the host, as before.
- **Own settings.** Files in the optional ConfigMap `kube-system/coredns-custom` extend the
  configuration: `*.override` inside of the main zone, and `*.server` for additional zones. Updates
  do not touch it.
- **Availability.** There is one replica. An update starts the new Pod before it stops the old one.

## Consequences

- The image of CoreDNS (24 MB) is downloaded when kubelik starts for the first time. Without internet
  access, it has to be in the directory `images`, like all other images.
- In rootful mode, Pods cannot reach a resolver that only listens at a loopback address of the host.
  The upstream servers of systemd-resolved are used directly. With other local resolvers, names
  outside of the cluster do not resolve, until a file in `coredns-custom` or `/etc/resolv.conf`
  names another server.

## Alternatives considered

- **A DNS server in the agent.** Would save about 60 MB of memory and the download, but has to
  repeat many details of CoreDNS, and users could not extend it.
- **Put the image into the binary.** Makes it 24 MB larger for everybody, also for updates that do not
  change CoreDNS.
- **Helm charts.** Need another program, and hide what is installed.
