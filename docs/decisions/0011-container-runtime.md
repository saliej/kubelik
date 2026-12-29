# ADR 0011: Bundled container runtime

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Konex runs containers with containerd through CRI (D3 in the implementation plan). A fresh
installation must not depend on packages of the host, and versions must fit together.

## Decision

- **Contents.** Release binaries contain `containerd`, `containerd-shim-runc-v2`, `ctr`, `runc`, and
  the CNI plugins `bridge`, `host-local`, `loopback`, and `portmap`, with their licenses. All are the
  static binaries of the upstream releases.
- **Versions.** containerd 2.4.4, runc 1.6.1, and CNI plugins 1.10.0. `scripts/build-payload.sh` pins
  versions and SHA-256 checksums, which were compared with the checksum files of the releases.
- **Embedding.** `scripts/build-release.sh` packs the programs into a reproducible archive, and
  `build.rs` includes it in the binary if `KONEX_PAYLOAD_DIR` is set. Other builds have no runtime.
- **Installation.** The agent unpacks the archive to `$dataDir/runtime/<checksum>/` when it is
  missing, and removes other versions. The directory gets its name only after everything is on disk.

## Alternatives considered

- **Use containerd of the host.** Its version and configuration are unknown, and changes for Konex
  could break Docker or other users.
- **Download at first start.** Fails without a network, and moves trust from build to run time.
- **zstd instead of gzip.** Would save several megabytes, but makes the build depend on the version
  of one more tool.

## Consequences

- The binary grows from 9 MB to about 54 MB, and the unpacked runtime needs 110 MB on disk.
- Konex has to publish a release when a component has a security problem.
- The license texts are shipped inside the archive and are unpacked next to the programs.
