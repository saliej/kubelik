# Building a Release

Background: [ADR 0005](decisions/0005-release-artifacts-and-signing.md).

## Requirements

- `rustup`, which installs the pinned Rust version and both musl targets
- `git`, `curl`, `make`, GNU `tar`, `gzip`, `bzip2`, `xz`, `sha256sum`, and `readelf` (binutils)
- `python3`, which collects the licenses of dependencies
- Internet access on the first run: the script downloads a pinned Zig, which compiles the C code, to
  `target/tools/`, and the [container runtime](decisions/0011-container-runtime.md) to
  `target/payload/`
- `minisign` 2, only for signing

## Build

```sh
scripts/build-release.sh          # both architectures
scripts/build-release.sh amd64    # one architecture
```

The archives, [container images](container.md), `SHA256SUMS`, and the source of bundled programs are written to
`dist/`. The script fails if a binary is dynamically linked or contains paths from the builder's home directory.
Commit all changes first: the timestamps in the archives come from the latest commit.

The same commit always gives the same files. `scripts/check-reproducible.sh` builds twice, in different directories,
and compares the results.

## Check

Before a release:

```sh
cargo deny check                          # known vulnerabilities and licenses of dependencies
KUBELIK_FUZZ_ROUNDS=50 KUBELIK_FUZZ_SEED=$RANDOM cargo test --lib fuzz
scripts/check-reproducible.sh
VM_TESTS=chaos tests/vm/run.sh
VM_TESTS=benchmark tests/vm/run.sh
```

CI looks for known vulnerabilities every day, and runs `tests/vm/run.sh` for each change. See also the
[conformance tests](conformance.md) and [ADR 0051](decisions/0051-testing.md).

## Create the key

This is necessary once, before the first release:

```sh
minisign -G -p packaging/kubelik.pub -s ~/.minisign/kubelik.key
```

It asks for a password, which encrypts the secret key. Signatures of such a key are also safe from quantum computers,
but only version 2 of `minisign` can check them. `kbk` can as well. Commit `packaging/kubelik.pub`. The secret key and its password
must never be in the repository or in CI. Keep a copy of both in different places, one of them offline.

Programs accept upgrades from one key only. If the key is lost or stolen, create another one, and publish it through a
channel that users trust. They have to pass it once with `--update-public-key`, or install the new version by hand.

## Sign

Compare `SHA256SUMS` with the one built by CI for the same commit, then:

```sh
MINISIGN_SECRET_KEY=~/.minisign/kubelik.key scripts/build-release.sh
```

The public key belongs in `packaging/kubelik.pub`. The build adds it to the programs, which then only accept
upgrades with a signature of this key. Without the file, users have to set `updates.publicKey`.

This rebuilds the archives, asks for the password at the end, writes `dist/SHA256SUMS.minisig`, and checks it with
`packaging/kubelik.pub`. Publish all files in `dist/`: the
license of nftables requires that `kbk-VERSION-sources.tar` is available with the archives.

## Publish

An [update source](operations.md#look-for-new-versions) is a directory, or a website with the same files:

```text
channels/edge       the latest version of this channel, for example 0.2.0
channels/stable
channels/lts
0.2.0/              everything from dist/
```

Upload the directory of a version first, and change the channels at the end.

An upgrade can only follow the version before it if:

- it increases the minor version of Kubernetes by one at most;
- it can read `upgrade.json` of the previous version, which only gets new fields; and
- `tests/vm/run.sh` passes, which upgrades the archive to one from `tests/vm/build-next.sh` and back. To test
  the way from an earlier release, pass its archive: `tests/vm/run.sh kbk-0.1.0-linux-amd64.tar.gz`.

For the container images, `docker load` and `docker push` publish them at a registry.

## Verify

```sh
minisign -V -p kubelik.pub -m SHA256SUMS -x SHA256SUMS.minisig    # needs minisign 2
sha256sum --check --ignore-missing SHA256SUMS
```
