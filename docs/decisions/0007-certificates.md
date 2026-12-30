# ADR 0007: Certificates and administrator kubeconfig

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The API server needs TLS, and clients need credentials before `kubectl` can connect. Phase 1
calls for a certificate authority, component certificates, and a kubeconfig.

## Decision

- One certificate authority per cluster signs all certificates. It is valid for ten years.
- The files are in `$dataDir/pki/`: `ca` and the ones below, each as `.crt` and `.key`. Keys are ECDSA P-256.

  | Certificate | Subject | Use |
  | --- | --- | --- |
  | `apiserver` | `CN=kube-apiserver` | TLS server |
  | `admin` | `CN=kubelik-admin, O=system:masters` | Client with full access |
  | `node` | `CN=system:node:NAME, O=system:nodes` | Client for the agent |
  | `front-proxy-client` | `CN=front-proxy-client` | Client for servers that extend the API |

- The last one comes from an authority of its own, `front-proxy-ca` (ADR 0049). This one is replaced before it
  expires, because the server tells the others about it.
- The scheduler and controllers run inside the server process and need no certificates.
- These certificates are valid for one year. At startup, and every ten seconds while the server runs,
  they are issued again if they expire within 30 days, are damaged or missing, or no longer match the
  node name or bind address. New connections use the new ones, and open connections continue.
- An existing certificate authority is never replaced automatically. If it is damaged, expired, or
  missing its key, startup fails with an explanation.
- Private keys have mode `0600`. Startup fails if a key can be accessed by other users, because it
  may already have been copied.
- The administrator kubeconfig is `$dataDir/admin.kubeconfig`. It embeds its credentials, is
  written as JSON (which is valid YAML), and is managed by kubelik: manual edits are overwritten.
- `rcgen` creates certificates and `x509-parser` reads them, both using `aws-lc-rs`, like the
  TLS library (ADR 0008).

## Consequences

- The kubeconfig gives full control of the cluster and must be protected like a root password.
- Certificates cannot be revoked. Replacing the authority is the only way to invalidate a leaked
  client certificate before it expires, which `kbk cert rotate --all` does.
- The authority itself is not renewed automatically, because all copies of the kubeconfig contain it.
  `kbk status` and `kbk doctor` fail when it expires within 60 days.
- With a wildcard bind address, the certificate covers only loopback addresses and the node name.
  Reaching the API through another address needs a setting for additional names.
- Bootstrap tokens are only needed when other nodes join, so they are deferred with multi-node
  support.
