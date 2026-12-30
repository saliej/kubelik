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
# Holds the namespaces of a Pod. The agent needs the same version, see src/agent/containerd.rs.
pause=3.10.1
nftables=1.1.7
libnftnl=1.3.2
libmnl=1.0.5
jansson=2.15.1
slirp4netns=1.3.8
helm=4.3.3
# The version in the upstream binaries of slirp4netns.
libslirp=4.9.8
github=https://github.com
netfilter=https://www.netfilter.org/pub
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

# The source of nft, which upstream does not provide as a static program.
nft_sources=(
    "nftables-$nftables.tar.xz" "libnftnl-$libnftnl.tar.xz"
    "libmnl-$libmnl.tar.bz2" "jansson-$jansson.tar.bz2"
)
fetch "${nft_sources[0]}" a6fbf060d8d4fff001517a2b94f356bb4366bfbf0ba366366f9d27cc38caa58f \
    "$netfilter/nftables/${nft_sources[0]}"
fetch "${nft_sources[1]}" c97abc3409f8fa396b4462b2bb7f147a3a47a4ddc97cfa0b2f18890c9cfde8b0 \
    "$netfilter/libnftnl/${nft_sources[1]}"
fetch "${nft_sources[2]}" 274b9b919ef3152bfb3da3a13c950dd60d6e2bcd54230ffeca298d03b40d0525 \
    "$netfilter/libmnl/${nft_sources[2]}"
fetch "${nft_sources[3]}" f9aa4b3ec8496fee69db94f06f3d76fd4a26b012ee9bf1e917078c2cd2841881 \
    "$github/akheron/jansson/releases/download/v$jansson/${nft_sources[3]}"

fetch "slirp4netns-$slirp4netns.tar.gz" \
    f08d0ba25c93778b851fa846f9a452216dae094f5137b64dd5ab36c809f703d5 \
    "$github/rootless-containers/slirp4netns/archive/refs/tags/v$slirp4netns.tar.gz"
fetch "libslirp-v$libslirp.tar.gz" \
    8e6419aba575d9b35a188ae3c1f2c4ba5140469100823561122bd890e5b94bae \
    "https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v$libslirp/libslirp-v$libslirp.tar.gz"

stage=$(mktemp -d "${TMPDIR:-/tmp}/kubelik-payload.XXXXXX")
trap 'rm -rf "$stage"' EXIT

# Build nft again only if its sources or the way to build it change.
mkdir "$stage/sources"
for file in "${nft_sources[@]}"; do
    cp "$downloads/$file" "$stage/sources/"
done
nft_key=$(cat scripts/build-nft.sh scripts/zig.sh "$stage"/sources/* | sha256sum | cut -c 1-16)

# build ARCH: create the archive for one architecture.
build() {
    local arch=$1
    local containerd_sha256 runc_sha256 cni_sha256 slirp_sha256 helm_sha256 machine pause_digest containerd_archive cni_archive tree component archive
    case $arch in
        amd64)
            machine=x86_64
            containerd_sha256=5524fcfb7c16530df6f1301a721dad58755c1bde9101a636bfa2faaab4ecc7cc
            runc_sha256=6365b6142b042ad76e8bee7e9d2e55713f6ff67e7a764590257fc70b1a63fac8
            pause_digest=sha256:e5b941ef8f71de54dc3a13398226c269ba217d06650a21bd3afcf9d890cf1f41
            slirp_sha256=ceb1be636223078d3f7bac59ac65dc316b4d8b04291ba2781553c52b8199309a
            cni_sha256=ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853
            helm_sha256=6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656
            ;;
        arm64)
            machine=aarch64
            containerd_sha256=be896bc722befedcc2bf825680611aebc9ba4624830652965cc391b4b3fb2f9e
            runc_sha256=ee5749fa3e7478e8579c4c74db8d83f1a3636ce89f9527a83b573b468ab6eca5
            pause_digest=sha256:e9c466420bcaeede00f46ecfa0ca8cd854c549f2f13330e2723173d88f2de70f
            slirp_sha256=10e7e8e39dd0a88b6d867b3167a98b5fb84209ba5262ad4e33ba49a389ae8d05
            cni_sha256=4f25d7f136be368746185fba6557d799cf3e1890f7556d450744ea20d300d68c
            helm_sha256=4df87b2eb63600185b960efb3eb16524e4cc50a0165555943639fae4ca462637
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

    fetch "slirp4netns-$slirp4netns-$arch" "$slirp_sha256" \
        "$github/rootless-containers/slirp4netns/releases/download/v$slirp4netns/slirp4netns-$machine"
    fetch "helm-$helm-$arch.tar.gz" "$helm_sha256" \
        "https://get.helm.sh/helm-v$helm-linux-$arch.tar.gz"

    # Only the programs that kubelik uses, which keeps the binary small.
    tree=$stage/$arch
    mkdir -p "$tree/bin" "$tree/images" "$tree/licenses"
    if [ ! -f "$downloads/pause-$pause-$arch.tar" ]; then
        scripts/fetch-image.sh "registry.k8s.io/pause:$pause" "$pause_digest" "$downloads/pause-$pause-$arch.tar"
    fi
    cp "$downloads/pause-$pause-$arch.tar" "$tree/images/pause.tar"
    tar --extract --gzip --file "$downloads/$containerd_archive" --directory "$tree" \
        bin/containerd bin/containerd-shim-runc-v2 bin/ctr
    tar --extract --gzip --file "$downloads/$cni_archive" --directory "$tree/bin" \
        ./host-local ./loopback ./portmap ./ptp
    tar --extract --gzip --file "$downloads/helm-$helm-$arch.tar.gz" --directory "$tree/bin" \
        --strip-components=1 "linux-$arch/helm" "linux-$arch/LICENSE"
    mv "$tree/bin/LICENSE" "$tree/licenses/helm-$helm-LICENSE"
    cp "$downloads/runc-$runc-$arch" "$tree/bin/runc"
    cp "$downloads/slirp4netns-$slirp4netns-$arch" "$tree/bin/slirp4netns"
    for component in "containerd-$containerd" "runc-$runc" "cni-plugins-$cni"; do
        cp "$downloads/$component-LICENSE" "$tree/licenses/"
        if [ -f "$downloads/$component-NOTICE" ]; then
            cp "$downloads/$component-NOTICE" "$tree/licenses/"
        fi
    done
    if [ ! -f "$downloads/nft-$nft_key-$arch" ]; then
        echo "Building nft for $arch"
        : >"$stage/nft-$arch"
        scripts/build-nft.sh "$arch" "$stage/sources" "$stage/nft-$arch"
        cp "$stage/nft-$arch" "$downloads/nft-$nft_key-$arch.part"
        mv "$downloads/nft-$nft_key-$arch.part" "$downloads/nft-$nft_key-$arch"
    fi
    cp "$downloads/nft-$nft_key-$arch" "$tree/bin/nft"
    for component in nftables libnftnl libmnl jansson slirp4netns libslirp; do
        cp "$stage/$component-LICENSE" "$tree/licenses/$component-LICENSE"
    done
    chmod 0755 "$tree"/bin/*
    chmod 0644 "$tree"/images/* "$tree"/licenses/*

    # The same input always results in the same archive.
    archive=$payload/runtime-$arch.tar.gz
    tar --create --directory "$tree" --sort=name --owner=0 --group=0 --numeric-owner \
        --mtime=@0 bin images licenses | gzip --no-name --best >"$archive.part"
    sha256sum "$archive.part" | cut -d ' ' -f 1 >"$archive.sha256"
    mv "$archive.part" "$archive"
    echo "$(cat "$archive.sha256")  $(basename "$archive")"
}

for file in "${nft_sources[@]}" "slirp4netns-$slirp4netns.tar.gz" "libslirp-v$libslirp.tar.gz"; do
    # The license has another name in some of the archives.
    component=${file%%-*}
    directory=${file%.tar.*}
    license=COPYING
    if [ "$component" = jansson ]; then
        license=LICENSE
    elif [ "$component" = libslirp ]; then
        license=COPYRIGHT
    fi
    tar --extract --to-stdout --file "$downloads/$file" "$directory/$license" \
        >"$stage/$component-LICENSE"
done

# The source of programs whose license requires it, and the scripts that build nft.
cp scripts/build-nft.sh scripts/zig.sh "$downloads/slirp4netns-$slirp4netns.tar.gz" \
    "$downloads/libslirp-v$libslirp.tar.gz" "$stage/sources/"
tar --create --directory "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mode=a=rX,u+w \
    --mtime=@0 --file "$payload/sources.tar" sources

jobs=()
for arch in "$@"; do
    build "$arch" &
    jobs+=("$!")
done
for job in "${jobs[@]}"; do
    wait "$job"
done
