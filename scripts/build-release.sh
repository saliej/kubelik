#!/usr/bin/env bash
# Build static release archives, container images, and checksums into dist/.
#
# Usage: scripts/build-release.sh [amd64] [arm64]    (default: both)
#
# Set MINISIGN_SECRET_KEY to a minisign secret key file to sign the checksums. The public key in
# packaging/kubelik.pub, if it exists, becomes part of the programs, which only install signed updates.
#
# To test upgrades, set KUBELIK_VERSION to another version, and KUBELIK_DIST to another directory.
set -euo pipefail
umask 022

cd "$(dirname "${BASH_SOURCE[0]}")/.."
root=$PWD
dist=${KUBELIK_DIST:-$root/dist}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
version=${KUBELIK_VERSION:-$version}
export KUBELIK_VERSION=$version
if [ -f packaging/kubelik.pub ]; then
    KUBELIK_PUBLIC_KEY=$(sed -n 2p packaging/kubelik.pub | tr -d '\r')
    # Otherwise the mistake only shows when somebody upgrades from this release.
    # The first bytes are Ed, or SL for the keys of minisign 2 that are safe from quantum computers.
    if ! [[ $KUBELIK_PUBLIC_KEY =~ ^(RW[Q-T]|U0[w-z])[A-Za-z0-9+/]{53}$ ]]; then
        echo "error: the second line of packaging/kubelik.pub is not a public key of minisign" >&2
        exit 1
    fi
    export KUBELIK_PUBLIC_KEY
fi
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export SOURCE_DATE_EPOCH

if [ "$#" -eq 0 ]; then
    set -- amd64 arm64
fi

# The linker shipped with Rust links the musl binaries for both targets.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld

# Keep local paths out of the binaries so builds do not depend on who builds them or where.
# With the rust-src component installed, standard library paths point into the toolchain.
rust_source=$(rustc --print sysroot)/lib/rustlib/src/rust
rust_commit=$(rustc -vV | sed -n 's/^commit-hash: //p')
RUSTFLAGS="--remap-path-prefix=$root=/kubelik"
RUSTFLAGS+=" --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
RUSTFLAGS+=" --remap-path-prefix=$rust_source=/rustc/$rust_commit"
export RUSTFLAGS

stage=$(mktemp -d "${TMPDIR:-/tmp}/kubelik-release.XXXXXX")
trap 'rm -rf "$stage"' EXIT
# shellcheck source=scripts/zig.sh
. scripts/zig.sh
setup_zig "$stage"
export CC_x86_64_unknown_linux_musl=$stage/zig-cc-amd64
export CC_aarch64_unknown_linux_musl=$stage/zig-cc-arm64
export AR_x86_64_unknown_linux_musl=$stage/zig-ar
export AR_aarch64_unknown_linux_musl=$stage/zig-ar

mkdir -p "$dist"
rm -f "$dist"/SHA256SUMS "$dist"/SHA256SUMS.minisig "$dist"/kbk-*.tar.gz "$dist"/kbk-*-sources.tar \
    "$dist"/kbk-*-image-*.tar

declare -A targets=(
    [amd64]=x86_64-unknown-linux-musl
    [arm64]=aarch64-unknown-linux-musl
)
build_flags=()
for arch in "$@"; do
    if [ -z "${targets[$arch]:-}" ]; then
        echo "error: unsupported architecture '$arch' (expected amd64 or arm64)" >&2
        exit 2
    fi
    build_flags+=(--target "${targets[$arch]}")
done

# The container runtime becomes part of the binaries.
scripts/build-payload.sh "$@"
export KUBELIK_PAYLOAD_DIR=$root/target/payload

# One invocation builds the targets in parallel.
cargo build --release --locked --bin kbk "${build_flags[@]}"

for arch in "$@"; do
    target=${targets[$arch]}
    binary=${CARGO_TARGET_DIR:-$root/target}/$target/release/kbk

    headers=$(readelf --program-headers "$binary")
    if [[ $headers == *INTERP* ]]; then
        echo "error: $binary is dynamically linked" >&2
        exit 1
    fi

    if grep --quiet --text --fixed-strings "$HOME/" "$binary"; then
        echo "error: $binary contains paths from $HOME" >&2
        exit 1
    fi

    name=kbk-$version-linux-$arch
    install -d -m 0755 "$stage/$name"
    install -m 0755 "$binary" "$stage/$name/kbk"
    install -m 0644 LICENSE README.md config.example.json "$stage/$name/"
    install -m 0755 packaging/install.sh packaging/uninstall.sh "$stage/$name/"
    cp -R packaging/systemd "$stage/$name/"
    install -d -m 0755 "$stage/$name/licenses"
    # The licenses of programs in the container runtime are next to them.
    python3 -I scripts/licenses.py "$target" >"$stage/$name/licenses/crates.txt"
    install -m 0644 "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" \
        "$stage/$name/licenses/rust-library.html"
    chmod -R u=rwX,go=rX "$stage/$name/systemd" "$stage/$name/licenses"
    tar --create --directory "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
        --mtime="@$SOURCE_DATE_EPOCH" "$name" | gzip --no-name --best >"$dist/$name.tar.gz"
done

# The licenses of bundled programs require that their source is available with the binaries.
cp "$KUBELIK_PAYLOAD_DIR/sources.tar" "$dist/kbk-$version-sources.tar"

scripts/build-image.sh "$@"

cd "$dist"
sha256sum kbk-*.tar.gz kbk-*.tar >SHA256SUMS

if [ -n "${MINISIGN_SECRET_KEY:-}" ]; then
    # The name of the signature would depend on the kind of the key.
    minisign -S -s "$MINISIGN_SECRET_KEY" -m SHA256SUMS -x SHA256SUMS.minisig -t "kubelik $version"
    if [ -n "${KUBELIK_PUBLIC_KEY:-}" ]; then
        minisign -V -P "$KUBELIK_PUBLIC_KEY" -m SHA256SUMS -x SHA256SUMS.minisig
    fi
fi

cat SHA256SUMS
