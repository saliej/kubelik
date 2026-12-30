# ADR 0008: API server foundation

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

`kbk server` needs an HTTPS server that identifies clients and that `kubectl` accepts. RBAC and
resources follow later, but access must be restricted from the start.

## Decision

- **Stack.** tokio, hyper, axum, and rustls. HTTP/1.1 and HTTP/2 are supported.
- **Cryptography.** `aws-lc-rs` everywhere, including certificates. rustls has deprecated `ring`,
  because it lacks post-quantum key exchange.
- **State.** The datastore is `$dataDir/kubelik.db`. Its lock ensures that one server uses a data
  directory. The kubeconfig is written only after the port is bound.
- **Authentication.** Client certificates of the cluster authority: the common name is the user and
  organizations are groups. Clients without a certificate are anonymous. Certificates of other
  authorities fail the TLS handshake.
- **Authorization.** Fixed rules until RBAC exists: health checks and `/version` are public,
  discovery and the OpenAPI document need any valid certificate, and everything else needs the group `system:masters`.
- **Node name.** The host name in lower case. It must be a valid Kubernetes name.
- **Lifecycle.** The server tells systemd when it is ready. SIGTERM and SIGINT stop new
  connections and give open requests ten seconds; a second signal stops immediately.
- **Connections.** There can be 1000 at a time, or a quarter of the files that the process can open. If more
  arrive, the oldest connection without an open request ends, but not those with a client certificate. Whoever only
  opens connections therefore cannot keep others out. Connections end after 90 seconds without a request, as in
  upstream, and if an HTTP/2 client does not answer a ping.
- **History.** Watch history is compacted every five minutes and kept for five to ten minutes, as in
  upstream Kubernetes.
- **Errors.** Failures are Kubernetes `Status` objects. Internal details go only to the log.

## Consequences

- `aws-lc-rs` is a large C and assembly library. A release build of both targets takes about one
  minute, and the binary grows to about 9 MB.
- A host name such as `my_pc` is rejected until the node name can be configured.
