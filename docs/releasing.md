# Building a Release

Background: [ADR 0005](decisions/0005-release-artifacts-and-signing.md).

## Requirements

- `rustup`, which installs the pinned Rust version and both musl targets
- `git`, `curl`, GNU `tar`, `gzip`, `xz`, `sha256sum`, and `readelf` (binutils)
- Internet access on the first run: the script downloads a pinned Zig, which compiles the C code of
  SQLite, to `target/tools/`
- `minisign`, only for signing

## Build

```sh
scripts/build-release.sh          # both architectures
scripts/build-release.sh amd64    # one architecture
```

The archives and `SHA256SUMS` are written to `dist/`. The script fails if a binary is dynamically
linked or contains paths from the builder's home directory. Commit all changes first: the archive
timestamps come from the latest commit.

## Sign

Compare `SHA256SUMS` with the one built by CI for the same commit, then:

```sh
MINISIGN_SECRET_KEY=/path/to/konex.key scripts/build-release.sh
```

This rebuilds the archives and writes `dist/SHA256SUMS.minisig`.

## Verify

```sh
minisign -V -p konex.pub -m SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```
