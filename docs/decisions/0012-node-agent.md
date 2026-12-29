# ADR 0012: Node agent

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Something has to run the Pods that the scheduler assigns to the node. Upstream uses the kubelet, a
large program with many features that a personal machine does not need. Konex supports a single node.

## Decision

- **One process.** The agent is a part of `knx server` and uses the resource store directly. It
  starts containerd as a child process, and starts it again if it ends. A separate `knx agent` is
  only useful with several nodes and is not planned for version 1.
- **Workers.** Each Pod has its own task. It compares the Pod with the state that containerd reports
  and does what is missing, so a slow image download does not delay other Pods. There is no state on
  disk apart from that of containerd.
- **Continuity.** Containers continue while the server or containerd restarts. Afterwards the agent
  finds them by their labels, and removes those whose Pods do not exist anymore.
- **Changes.** Workers react to changes of their Pod and to container events. A check every 60 seconds
  covers missed events.
- **Restarts** follow the restart policy as upstream: the first one is immediate, then there is a
  delay of 10 seconds that doubles up to 5 minutes. Init containers and sidecars are supported.
- **Regular users.** See [ADR 0013](0013-rootless-pods.md).
- **Control groups.** With systemd, Pods get slices below `kubepods.slice`, otherwise directories.
- **Network.** Pods are connected to the bridge `knx0` with addresses from 10.42.0.0/24. Outgoing
  connections use the address of the host. The nftables table `konex` lets Pods reach each other
  through host ports.
- **Volumes in memory.** An `emptyDir` with `medium: Memory` is a `tmpfs` with the size in
  `sizeLimit`, or else with the size of the memory of the node. Its contents count towards the memory
  limit of the container that writes them. Pods are only removed after these are unmounted, and never
  while something else is mounted in their directory.
- **Host ports.** A Pod fails with the reason `NodePorts` if another Pod already uses its port. The
  scheduler avoids this, but Pods can name their node themselves. Controllers replace failed Pods.
- **Kernel parameters.** A Pod fails with the reason `SysctlForbidden` unless all its `sysctls` are in
  the list that upstream considers safe. The list cannot be extended yet.
- **Images.** containerd downloads images, with the credentials in `imagePullSecrets` that match the
  registry. After a failure, changed credentials are tried at once. The agent also imports the archives (`*.tar`) in
  `$dataDir/images/` when it starts, for machines without a network.
- **Security.** Containers use the default seccomp profile of containerd unless the Pod says otherwise.
  Upstream does not use a profile by default.

## Limitations

- Pods need a binary that contains the runtime. Development builds only provide the API.
- An image that is already on the node can be used by Pods without credentials for its registry,
  unless they use the pull policy `Always`.
- Containers do not start if they use volumes other than `emptyDir`, `hostPath`, and those in
  [ADR 0014](0014-configmaps-and-secrets.md), which also describes `subPath`.
- Pods use the DNS servers of the host. There is no cluster DNS.
- Unused images are not removed.
- The Pod network cannot be configured. Firewall rules of the host can block it: Docker, for example,
  drops forwarded packets by default.

## Alternatives considered

- **Embed the kubelet.** Contradicts ADR 0001, and adds about 60 MB and a second process.
- **Use the API over TLS.** Adds certificates, authorization, and delays without a benefit on one
  node.
- **Stop containers with the server.** Every upgrade would interrupt all workloads.
