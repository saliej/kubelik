# ADR 0011: Bundled container runtime

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

kubelik runs containers with containerd through CRI (D3 in the implementation plan). A fresh
installation must not depend on packages of the host, and versions must fit together.

## Decision

- **Contents.** Release binaries contain `containerd`, `containerd-shim-runc-v2`, `ctr`, `runc`, and
  the CNI plugins `ptp`, `host-local`, `loopback`, and `portmap`, with their licenses. All are the
  static binaries of the upstream releases. The `pause` image is included, so that Pods with local
  images start without a network.
- **nft.** The CNI plugins need the `nft` program for outgoing connections and host ports, and not
  every distribution installs it, for example the Debian cloud images. Upstream has no static
  binaries, so `scripts/build-nft.sh` builds it from the pinned sources of nftables, libnftnl,
  libmnl, and jansson. The result does not depend on the time or place of the build.
- **slirp4netns** 1.3.8 connects rootless Pods to the network (ADR 0013). It is the static upstream
  binary.
- **Versions.** containerd 2.4.4, runc 1.6.1, and CNI plugins 1.10.0. `scripts/build-payload.sh` pins
  versions and SHA-256 checksums, which were compared with the checksum files of the releases.
- **Embedding.** `scripts/build-release.sh` packs the programs into a reproducible archive, and
  `build.rs` includes it in the binary if `KUBELIK_PAYLOAD_DIR` is set. Other builds have no runtime.
- **Installation.** The agent unpacks the archive to `$dataDir/runtime/<checksum>/` when it is
  missing, and removes other versions. The directory gets its name only after everything is on disk.

## Alternatives considered

- **Use containerd of the host.** Its version and configuration are unknown, and changes for kubelik
  could break Docker or other users.
- **Download at first start.** Fails without a network, and moves trust from build to run time.
- **Use nft of the host.** Pods would have no outgoing connections on a clean Debian system.
- **zstd instead of gzip.** Would save several megabytes, but makes the build depend on the version
  of one more tool.

## Consequences

- The binary grows from 9 MB to about 62 MB, and the unpacked runtime needs 113 MB on disk.
- kubelik has to publish a release when a component has a security problem.
- nftables, libnftnl, and slirp4netns are under the GPL, libmnl under the LGPL. They stay separate programs, but
  whoever distributes the binaries has to provide their source. `dist/` therefore contains
  `kbk-VERSION-sources.tar`, which must be published with the archives.
- The upstream binary of slirp4netns also contains parts of Ubuntu packages, such as GLib and glibc,
  under the LGPL. Their source is not in this file yet. This has to be settled before the first
  public release, for example by building slirp4netns like nft.
- The license texts are shipped inside the archive and are unpacked next to the programs.
