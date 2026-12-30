#!/usr/bin/env bash
# Build a static nft program, which connects Pods to other networks. There is no upstream build.
#
# Usage: scripts/build-nft.sh ARCH SOURCES OUTPUT
#
# SOURCES is the directory with the source archives, see scripts/build-payload.sh.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
arch=$1
sources=$(realpath "$2")
output=$(realpath "$3")
case $arch in
    amd64) host=x86_64-linux-musl ;;
    arm64) host=aarch64-linux-musl ;;
    *)
        echo "error: unsupported architecture '$arch' (expected amd64 or arm64)" >&2
        exit 2
        ;;
esac

stage=$(mktemp -d "${TMPDIR:-/tmp}/kubelik-nft.XXXXXX")
trap 'rm -rf "$stage"' EXIT
# shellcheck source=scripts/zig.sh
. scripts/zig.sh
setup_zig "$stage"

export CC=$stage/zig-cc-$arch AR=$stage/zig-ar RANLIB=true
# The result must not depend on the time or the directory of the build.
export SOURCE_DATE_EPOCH=0
export CFLAGS="-Os -ffunction-sections -fdata-sections -ffile-prefix-map=$stage=/nft"
# Libraries are given explicitly, so that those of this machine are never used.
prefix=$stage/root/usr
export PKG_CONFIG=false
export LIBMNL_CFLAGS="-I$prefix/include" LIBMNL_LIBS="-L$prefix/lib -lmnl"
export LIBNFTNL_CFLAGS="-I$prefix/include" LIBNFTNL_LIBS="-L$prefix/lib -lnftnl -lmnl"
export CPPFLAGS="-I$prefix/include" LDFLAGS="-L$prefix/lib -Wl,--gc-sections -s"

# compile NAME OPTION...: build a component and install it below the prefix.
compile() {
    local name=$1 log=$stage/$1.log
    shift
    mkdir "$stage/$name"
    tar --extract --file "$(echo "$sources/$name"-[0-9]*.tar.*)" --directory "$stage/$name" \
        --strip-components 1
    if ! (
        cd "$stage/$name" &&
            ./configure --host="$host" --prefix=/usr --disable-shared --enable-static "$@" &&
            make -j 4 &&
            make install DESTDIR="$stage/root"
    ) >"$log" 2>&1; then
        tail -n 40 "$log" >&2
        echo "error: cannot build $name" >&2
        exit 1
    fi
    # They contain the final paths of the libraries, which libtool would use.
    rm -f "$prefix"/lib/*.la
}
compile libmnl
compile jansson
compile libnftnl
compile nftables --with-mini-gmp --with-json --without-cli --disable-debug --disable-man-doc
install -m 0755 "$prefix/sbin/nft" "$output"
