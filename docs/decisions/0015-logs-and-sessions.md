# ADR 0015: Logs, commands, and port forwarding

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

`kubectl logs`, `exec`, `attach`, `cp`, and `port-forward` need a direct way to containers. Upstream
passes these requests from the API server to the kubelet, and from there to containerd.

## Decision

- **Sessions.** containerd has a streaming server that speaks the protocols of kubectl, both WebSocket
  and the older SPDY. The API server checks the request, asks containerd for a URL, and connects both
  sides without looking at the data. kubelik implements none of the protocols, except for logs, which
  clients can also read over a WebSocket.
- **Proxy.** The `proxy` subresource of Pods and Services passes requests on to a server in a Pod,
  without the credentials of the client. Addresses that only the host should reach are refused, and
  so are endpoints of a Service that do not belong to a Pod. Absolute links in HTML pages are changed
  so that they lead through the proxy again. For this, servers are asked not to compress anything.
- **Regular users.** The streaming server only listens in the namespace of the containers. A helper
  process, `kbk internal connect`, connects from there. There is one per session.
- **Logs** are read from the files that containerd writes. Unlike upstream, the output includes
  rotated files, and following continues after a rotation.
- **Rotation.** Files are moved when they reach 10 MiB, and the last five are kept, as in upstream.
  This is checked every 60 seconds and whenever something happens to the Pod. A container that
  writes very quickly can exceed the limit in the meantime.
- **Permissions.** These requests need the same administrator certificate as all others. RBAC will
  treat them as separate resources, such as `pods/exec`.

## Consequences

- Sessions end when the server stops. The containers continue.
- Logs are deleted together with the Pod. Of earlier containers, only the last one keeps its logs.
- The limits for log files cannot be configured yet.
