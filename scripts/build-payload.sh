#!/usr/bin/env bash
# Collect the container runtime that release binaries contain into target/payload/.
#
# Usage: scripts/build-payload.sh [amd64] [arm64]    (default: both)
#
# To update a component, change its version and take the checksums from the upstream release.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
payload=$PWD/target/payload
downloads=$payload/downloads

containerd=2.4.4
runc=1.6.1
cni=1.10.0
github=https://github.com
raw=https://raw.githubusercontent.com

if [ "$#" -eq 0 ]; then
    set -- amd64 arm64
fi
mkdir -p "$downloads"

# fetch FILE SHA256 URL: download a file unless it is already there, and verify it.
fetch() {
    if [ ! -f "$downloads/$1" ]; then
        echo "Downloading $1"
        curl --fail --location --silent --show-error --output "$downloads/$1.part" "$3"
        mv "$downloads/$1.part" "$downloads/$1"
    fi
    echo "$2  $downloads/$1" | sha256sum --check --quiet
}

fetch "containerd-$containerd-LICENSE" \
    4bbe3b885e8cd1907ab4cf9a41e862e74e24b5422297a4f2fe524e6a30ada2b4 \
    "$raw/containerd/containerd/v$containerd/LICENSE"
fetch "containerd-$containerd-NOTICE" \
    03f0b4bcaecfdb491ef5a7d320e2c2adf886c732d34e3fff87d52dbaec64d8c3 \
    "$raw/containerd/containerd/v$containerd/NOTICE"
fetch "runc-$runc-LICENSE" \
    552a739c3b25792263f731542238b92f6f8d07e9a488eae27e6c4690038a8243 \
    "$raw/opencontainers/runc/v$runc/LICENSE"
fetch "runc-$runc-NOTICE" \
    e94a9789f41c5c3d6f74212571e6f44367de88269f1ce9c32f26c1b67eec6e7f \
    "$raw/opencontainers/runc/v$runc/NOTICE"
fetch "cni-plugins-$cni-LICENSE" \
    b40930bbcf80744c86c46a12bc9da056641d722716c378f5659b9e555ef833e1 \
    "$raw/containernetworking/plugins/v$cni/LICENSE"

stage=$(mktemp -d "${TMPDIR:-/tmp}/konex-payload.XXXXXX")
trap 'rm -rf "$stage"' EXIT

# build ARCH: create the archive for one architecture.
build() {
    local arch=$1
    local containerd_sha256 runc_sha256 cni_sha256 containerd_archive cni_archive tree component archive
    case $arch in
        amd64)
            containerd_sha256=5524fcfb7c16530df6f1301a721dad58755c1bde9101a636bfa2faaab4ecc7cc
            runc_sha256=6365b6142b042ad76e8bee7e9d2e55713f6ff67e7a764590257fc70b1a63fac8
            cni_sha256=ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853
            ;;
        arm64)
            containerd_sha256=be896bc722befedcc2bf825680611aebc9ba4624830652965cc391b4b3fb2f9e
            runc_sha256=ee5749fa3e7478e8579c4c74db8d83f1a3636ce89f9527a83b573b468ab6eca5
            cni_sha256=4f25d7f136be368746185fba6557d799cf3e1890f7556d450744ea20d300d68c
            ;;
        *)
            echo "error: unsupported architecture '$arch' (expected amd64 or arm64)" >&2
            exit 2
            ;;
    esac
    containerd_archive=containerd-static-$containerd-linux-$arch.tar.gz
    cni_archive=cni-plugins-linux-$arch-v$cni.tgz
    fetch "$containerd_archive" "$containerd_sha256" \
        "$github/containerd/containerd/releases/download/v$containerd/$containerd_archive"
    fetch "runc-$runc-$arch" "$runc_sha256" \
        "$github/opencontainers/runc/releases/download/v$runc/runc.$arch"
    fetch "$cni_archive" "$cni_sha256" \
        "$github/containernetworking/plugins/releases/download/v$cni/$cni_archive"

    # Only the programs that Konex uses, which keeps the binary small.
    tree=$stage/$arch
    mkdir -p "$tree/bin" "$tree/licenses"
    tar --extract --gzip --file "$downloads/$containerd_archive" --directory "$tree" \
        bin/containerd bin/containerd-shim-runc-v2 bin/ctr
    tar --extract --gzip --file "$downloads/$cni_archive" --directory "$tree/bin" \
        ./bridge ./host-local ./loopback ./portmap
    cp "$downloads/runc-$runc-$arch" "$tree/bin/runc"
    for component in "containerd-$containerd" "runc-$runc" "cni-plugins-$cni"; do
        cp "$downloads/$component-LICENSE" "$tree/licenses/"
        if [ -f "$downloads/$component-NOTICE" ]; then
            cp "$downloads/$component-NOTICE" "$tree/licenses/"
        fi
    done
    chmod 0755 "$tree"/bin/*
    chmod 0644 "$tree"/licenses/*

    # The same input always results in the same archive.
    archive=$payload/runtime-$arch.tar.gz
    tar --create --directory "$tree" --sort=name --owner=0 --group=0 --numeric-owner \
        --mtime=@0 bin licenses | gzip --no-name --best >"$archive.part"
    sha256sum "$archive.part" | cut -d ' ' -f 1 >"$archive.sha256"
    mv "$archive.part" "$archive"
    echo "$(cat "$archive.sha256")  $(basename "$archive")"
}

jobs=()
for arch in "$@"; do
    build "$arch" &
    jobs+=("$!")
done
for job in "${jobs[@]}"; do
    wait "$job"
done
