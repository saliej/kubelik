# Konex

Konex is a lightweight, single-binary Kubernetes distribution for your own machine — fast, robust, and operationally safe. It is implemented in Rust.

The name comes from **CONEX** (Container Express), the standardized steel container the U.S. Army introduced around 1950 and a direct forerunner of the modern intermodal shipping container.

The CLI is **`knx`** and configuration is **JSON** (schema version 1). See the [configuration reference](docs/configuration.md).

**Status:** Phase 8 is complete. The `knx` CLI, JSON configuration (profiles, precedence, validation, source tracking), tests, CI, and documentation are in place. `knx server` starts an API server with TLS and client certificates that stores Pods, Deployments, ConfigMaps, Secrets, and other objects. Release builds also run Pods with the bundled containerd, as root or as a regular user. Services, cluster DNS, Ingresses, NetworkPolicies, and [persistent volumes](docs/storage.md) work, and so do `kubectl top`, autoscaling, server-side apply, and [Helm charts](docs/helm.md). The server makes snapshots, repairs its datastore, renews certificates, and keeps the disk from filling up, and there are commands for backups and diagnostics, see [operations](docs/operations.md). `knx upgrade` installs signed releases, and returns to the previous version if the new one does not work. Operators can add custom resources, webhooks, policies, and API servers. Secrets are encrypted in the datastore. A cluster has one node. See the [known gaps](docs/conformance.md#known-gaps) and the [implementation plan](docs/implementation-plan.md).

## Build and test

Requires a C compiler and `rustup`, which installs the Rust version pinned in `rust-toolchain.toml`.

```sh
cargo build --release
cargo test
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo fmt --check
```

The release binary is `target/release/knx`. For static release archives, see [building a release](docs/releasing.md).

## Install

Release archives contain `install.sh` and `uninstall.sh`, see [installation](docs/installation.md).

## Quick start

```sh
knx --help
knx version
knx config show
knx config validate
```

Start the server and connect with `kubectl`. Stop it with Ctrl+C.

```sh
knx server
kubectl --kubeconfig ~/.local/share/konex/admin.kubeconfig get namespaces
```

Release builds have a node that runs Pods. A regular user needs `newuidmap`, which is part of the package `uidmap` or `shadow`. If the node is not ready, `kubectl describe node` shows the reason. As root:

```sh
sudo knx server --mode rootful
sudo kubectl --kubeconfig /var/lib/konex/admin.kubeconfig get nodes
```

`knx status` shows whether the server and its [add-ons](docs/monitoring.md) work, and `kubectl top` what Pods use. Containers continue when the server stops. See what is supported for [Pods](docs/decisions/0012-node-agent.md) and [regular users](docs/decisions/0013-rootless-pods.md).

Create `~/.config/konex/config.json`, for example:

```json
{
  "schemaVersion": 1,
  "profile": "dev",
  "api": { "port": 7443 }
}
```

Then inspect the effective configuration:

```sh
knx config show --sources
knx config show --mode rootful --log-level debug
```

Precedence is flags > `KNX_*` environment > config file > profile defaults > built-in defaults. See the [configuration reference](docs/configuration.md).

## What Konex aims to be

- **One binary (`knx`)** bundling the control plane, node agent, runtime, networking, DNS, ingress, storage provisioner, and managed add-ons.
- **Kubernetes-compatible** — works with upstream `kubectl`, Helm charts, CRDs, webhooks, and operators for the supported feature set.
- **Built for a personal machine** — rootless-first, low idle memory, fast startup, offline capability, clean reset and uninstall.
- **Reliable by design** — verified SQLite snapshots with auto-restore, atomic upgrades with rollback, automatic certificate renewal, and integrated diagnostics.
- **Honest scope** — v1 targets single-node Linux (amd64 and arm64); HA etcd, cloud-provider integrations, and Windows nodes are out of scope.

## Documentation

- [Installation](docs/installation.md)
- [Implementation plan](docs/implementation-plan.md)
- [Configuration reference](docs/configuration.md)
- [Conformance results](docs/conformance.md)
- [Running with systemd](docs/systemd.md)
- [Status, metrics, and logs](docs/monitoring.md)
- [Helm charts](docs/helm.md)
- [Architecture decision records](docs/decisions/)
- [Example configuration](config.example.json)
