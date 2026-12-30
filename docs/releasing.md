# Building a Release

Background: [ADR 0005](decisions/0005-release-artifacts-and-signing.md).

## Requirements

- `rustup`, which installs the pinned Rust version and both musl targets
- `git`, `curl`, `make`, GNU `tar`, `gzip`, `bzip2`, `xz`, `sha256sum`, and `readelf` (binutils)
- Internet access on the first run: the script downloads a pinned Zig, which compiles the C code, to
  `target/tools/`, and the [container runtime](decisions/0011-container-runtime.md) to
  `target/payload/`
- `minisign`, only for signing

## Build

```sh
scripts/build-release.sh          # both architectures
scripts/build-release.sh amd64    # one architecture
```

The archives, `SHA256SUMS`, and the source of bundled programs are written to `dist/`. The script
fails if a binary is dynamically linked or contains paths from the builder's home directory. Commit all changes first: the archive
timestamps come from the latest commit.

## Sign

Compare `SHA256SUMS` with the one built by CI for the same commit, then:

```sh
MINISIGN_SECRET_KEY=/path/to/konex.key scripts/build-release.sh
```

The public key belongs in `packaging/konex.pub`. The build adds it to the programs, which then only accept
upgrades with a signature of this key. Without the file, users have to set `updates.publicKey`.

This rebuilds the archives and writes `dist/SHA256SUMS.minisig`. Publish all files in `dist/`: the
license of nftables requires that `knx-VERSION-sources.tar` is available with the archives.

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
  the way from an earlier release, pass its archive: `tests/vm/run.sh knx-0.1.0-linux-amd64.tar.gz`.

## Verify

```sh
minisign -V -p konex.pub -m SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```
