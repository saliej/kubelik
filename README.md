# Konex

Konex is a lightweight, single-binary Kubernetes distribution for your own machine — fast, robust, and operationally safe.

The name comes from **CONEX** (Container Express), the standardized steel container the U.S. Army introduced around 1950 and a direct forerunner of the modern intermodal shipping container.

**Status:** Planning — implementation has not started. The design decisions and roadmap are in [docs/implementation-plan.md](docs/implementation-plan.md).

## What Konex aims to be

- **One binary (`konex`)** bundling the control plane, node agent, runtime, networking, DNS, ingress, storage provisioner, and managed add-ons.
- **Kubernetes-compatible** — works with upstream `kubectl`, Helm charts, CRDs, webhooks, and operators.
- **Built for a personal machine** — rootless-first, low idle memory, fast startup, offline capability, clean reset and uninstall.
- **Reliable by design** — verified SQLite snapshots with auto-restore, atomic upgrades with rollback, automatic certificate renewal, and integrated diagnostics.
- **Honest scope** — v1 targets single-node Linux (amd64 and arm64); HA etcd, cloud-provider integrations, and Windows nodes are out of scope.

## Documentation

- [Implementation plan](docs/implementation-plan.md)
- ADRs and runbooks are planned under `docs/`.

## Repository layout

The target layout is described in the implementation plan. Code will arrive starting with Phase 0/1 of the roadmap.
