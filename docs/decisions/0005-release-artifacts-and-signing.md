# ADR 0005: Release artifacts and signing

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Plan decision D8 calls for static linux/amd64 and linux/arm64 binaries with signed checksums.
Phase 0 includes a spike to show how they are built and signed.

## Decision

- Releases are built by `scripts/build-release.sh` for the `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl` targets, using the linker shipped with Rust. No C cross
  toolchain is needed while all dependencies are pure Rust.
- Each archive is `kbk-VERSION-linux-ARCH.tar.gz`. `SHA256SUMS` covers all archives.
- Builds are reproducible for a given commit and Rust version: timestamps come from the commit,
  and local paths are remapped.
- `SHA256SUMS` is signed with **minisign**. The secret key stays with the maintainer and is
  never stored in the repository or in CI. CI builds unsigned artifacts; the maintainer rebuilds
  them, confirms that the checksums match, and signs.

## Consequences

- One small public key can be embedded in the installer and in `kbk upgrade`, and signatures can
  be verified offline.
- Losing the key requires publishing a new one through a trusted channel. The key must be backed
  up before the first public release.
- Bundled SQLite (`rusqlite`, Phase 1) is C code. The build therefore needs a musl C compiler for
  both architectures (see ADR 0006).
- musl's allocator can be slow under multithreaded load. Measure this when the server exists.

## Alternatives considered

- **Sigstore keyless signing:** no key to manage, but verification needs more tooling and trust
  roots, which suits offline installs poorly. It can be added alongside minisign later.
- **GPG:** widely available, but key handling and verification are harder for users.
- **Static glibc:** rejected; name resolution still depends on the host's shared libraries.

## Follow-ups

- Done: the public half of the release key is in `packaging/kubelik.pub`. It has the format of minisign 2 (SLH-DSA).
  `kbk upgrade` checks signatures since ADR 0040.
- Done: the license is Apache-2.0, as for Kubernetes and containerd. It is part of the archives and images. Bundled
  programs keep their own licenses.
