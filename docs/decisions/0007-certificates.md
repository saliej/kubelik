# ADR 0007: Certificates and administrator kubeconfig

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The API server needs TLS, and clients need credentials before `kubectl` can connect. Phase 1
calls for a certificate authority, component certificates, and a kubeconfig.

## Decision

- One certificate authority per cluster signs all certificates. It is valid for ten years.
- The files are in `$dataDir/pki/`: `ca`, `apiserver`, `admin`, and `node`, each as `.crt` and
  `.key`. Keys are ECDSA P-256.

  | Certificate | Subject | Use |
  | --- | --- | --- |
  | `apiserver` | `CN=kube-apiserver` | TLS server |
  | `admin` | `CN=konex-admin, O=system:masters` | Client with full access |
  | `node` | `CN=system:node:NAME, O=system:nodes` | Client for the agent |

- The scheduler and controllers run inside the server process and need no certificates.
- These certificates are valid for one year. At startup they are issued again if they expire
  within 30 days, are damaged, or no longer match the node name or bind address.
- An existing certificate authority is never replaced automatically. If it is damaged, expired, or
  missing its key, startup fails with an explanation.
- Private keys have mode `0600`. Startup fails if a key can be accessed by other users, because it
  may already have been copied.
- The administrator kubeconfig is `$dataDir/admin.kubeconfig`. It embeds its credentials, is
  written as JSON (which is valid YAML), and is managed by Konex: manual edits are overwritten.
- `rcgen` creates certificates and `x509-parser` reads them, both using `aws-lc-rs`, like the
  TLS library (ADR 0008).

## Consequences

- The kubeconfig gives full control of the cluster and must be protected like a root password.
- Certificates are only renewed at startup. Renewal while running follows in Phase 6; until then a
  server must be restarted at least once a year.
- Certificates cannot be revoked. Replacing the authority is the only way to invalidate a leaked
  client certificate before it expires.
- With a wildcard bind address, the certificate covers only loopback addresses and the node name.
  Reaching the API through another address needs a setting for additional names.
- The certificate must also cover the `kubernetes` Service address once Services exist (Phase 3).
- Bootstrap tokens are only needed when other nodes join, so they are deferred with multi-node
  support.
