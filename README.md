# Konex

Konex is a lightweight Kubernetes distribution for your own machine. One program, `knx`, contains everything: the
API, controllers, a scheduler, a node with containerd, networking, DNS, an Ingress controller, storage, and
Helm charts. It is written in Rust.

- **No root needed.** Everything also runs as a regular user.
- **Works with your tools.** `kubectl`, Helm, operators, and most of the
  [conformance tests](docs/conformance.md) of Kubernetes 1.37 work.
- **Small.** About 90 MB of memory without Pods, and ready within seconds, also without internet access.
- **Takes care of itself.** It makes verified snapshots, repairs its database, renews certificates, keeps the disk
  from filling up, and returns to the previous version if an upgrade does not work.
- **Leaves nothing behind.** The uninstaller checks this.

The name comes from **CONEX** (Container Express), the steel container that the U.S. Army introduced around
1950, a forerunner of the shipping container.

**Status:** version 0.1, for one Linux machine (amd64 or arm64). A cluster has one node. See the
[known gaps](docs/conformance.md#known-gaps) and the [changes](CHANGELOG.md).

## Quick start

Unpack a release archive, or [build one](docs/releasing.md), and install it for your user:

```sh
./install.sh
export KUBECONFIG=~/.local/share/konex/admin.kubeconfig
kubectl get nodes
kubectl create deployment web --image nginx
```

Regular users need `newuidmap`, from the package `uidmap` or `shadow`. `knx doctor` finds this and other problems.
With `sudo ./install.sh`, Konex runs for the whole system. To try it without installing, use the
[container image](docs/container.md). More is in [installation](docs/installation.md).

```sh
knx status     # whether the server and its add-ons work
knx doctor     # what is wrong, and what to do
knx backup .   # the state of the cluster in one file
```

## Documentation

| For users | |
| --- | --- |
| [Installation](docs/installation.md) | Install, update, and uninstall |
| [Configuration](docs/configuration.md) | All settings, as JSON, variables, or options |
| [Operations](docs/operations.md) | Backups, upgrades, certificates, and the audit log |
| [Troubleshooting](docs/troubleshooting.md) | Common problems, and what to do in an emergency |
| [Storage](docs/storage.md) | PersistentVolumes |
| [Monitoring](docs/monitoring.md) | Status, metrics, and logs |
| [Helm charts](docs/helm.md) | Charts as objects of the cluster |
| [systemd](docs/systemd.md) | The service without the installer |
| [Container image](docs/container.md) | Konex in Docker or Podman |
| [Conformance](docs/conformance.md) | What works, and what does not |

| For developers | |
| --- | --- |
| [Architecture](docs/architecture.md) | How the parts work together |
| [Decisions](docs/decisions/) | Why it is like this |
| [Releases](docs/releasing.md) | Build, check, sign, and publish |
| [Plan](docs/implementation-plan.md) | Goals, targets, and what comes next |

## Development

A C compiler and `rustup` are necessary, which installs the Rust version from `rust-toolchain.toml`.

```sh
cargo test
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo fmt --check
```

`cargo build` creates a server without a container runtime, which is enough for the API: `cargo run -- server`.
`scripts/build-release.sh` builds the complete program, and [`tests/vm`](tests/vm) tests it on whole machines.

## License

Konex has the [Apache License 2.0](LICENSE). The programs that it contains, such as containerd and slirp4netns, have
their own licenses. `knx` unpacks them next to these programs, in the directory `licenses`.
