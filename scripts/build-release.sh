#!/usr/bin/env bash
# Build static release archives and checksums into dist/.
#
# Usage: scripts/build-release.sh [amd64] [arm64]    (default: both)
#
# Set MINISIGN_SECRET_KEY to a minisign secret key file to sign the checksums.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
root=$PWD
dist=$root/dist
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
export SOURCE_DATE_EPOCH

if [ "$#" -eq 0 ]; then
    set -- amd64 arm64
fi

# Zig is used only as a C compiler, because it includes the musl headers for both targets.
zig_version=0.17.1
case $(uname -m) in
    x86_64) zig_sha256=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a ;;
    aarch64) zig_sha256=a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795 ;;
    *)
        echo "error: releases can only be built on x86_64 or aarch64" >&2
        exit 2
        ;;
esac
zig_name=zig-$(uname -m)-linux-$zig_version
zig_archive=$root/target/tools/$zig_name.tar.xz
mkdir -p "$root/target/tools"
if [ ! -f "$zig_archive" ]; then
    echo "Downloading $zig_name"
    curl --fail --location --silent --show-error --output "$zig_archive.part" \
        "https://ziglang.org/download/$zig_version/$zig_name.tar.xz"
    mv "$zig_archive.part" "$zig_archive"
fi
echo "$zig_sha256  $zig_archive" | sha256sum --check --quiet

# The linker shipped with Rust links the musl binaries for both targets.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld

# Keep local paths out of the binaries so builds do not depend on who builds them or where.
# With the rust-src component installed, standard library paths point into the toolchain.
rust_source=$(rustc --print sysroot)/lib/rustlib/src/rust
rust_commit=$(rustc -vV | sed -n 's/^commit-hash: //p')
RUSTFLAGS="--remap-path-prefix=$root=/konex"
RUSTFLAGS+=" --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
RUSTFLAGS+=" --remap-path-prefix=$rust_source=/rustc/$rust_commit"
export RUSTFLAGS

stage=$(mktemp -d "${TMPDIR:-/tmp}/konex-release.XXXXXX")
trap 'rm -rf "$stage"' EXIT
tar -xJf "$zig_archive" -C "$stage"
export ZIG_GLOBAL_CACHE_DIR=$stage/zig-cache
export ZIG_LOCAL_CACHE_DIR=$stage/zig-cache

# write_cc PATH TARGET: create a C compiler command. The cc crate also passes --target, in a form
# that Zig does not accept, so that argument is dropped.
# Zig instruments unoptimized code by default, which needs a runtime that is not linked.
write_cc() {
    cat >"$1" <<WRAPPER
#!/usr/bin/env bash
args=()
for arg in "\$@"; do
    [[ \$arg == --target=* ]] || args+=("\$arg")
done
exec "$stage/$zig_name/zig" cc -target $2 -fno-sanitize=undefined "\${args[@]}"
WRAPPER
    chmod +x "$1"
}
write_cc "$stage/zig-cc-amd64" x86_64-linux-musl
write_cc "$stage/zig-cc-arm64" aarch64-linux-musl
printf '#!/bin/sh\nexec "%s/zig" ar "$@"\n' "$stage/$zig_name" >"$stage/zig-ar"
chmod +x "$stage/zig-ar"
export CC_x86_64_unknown_linux_musl=$stage/zig-cc-amd64
export CC_aarch64_unknown_linux_musl=$stage/zig-cc-arm64
export AR_x86_64_unknown_linux_musl=$stage/zig-ar
export AR_aarch64_unknown_linux_musl=$stage/zig-ar

mkdir -p "$dist"
rm -f "$dist"/SHA256SUMS "$dist"/SHA256SUMS.minisig "$dist"/knx-*.tar.gz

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
export KONEX_PAYLOAD_DIR=$root/target/payload

# One invocation builds the targets in parallel.
cargo build --release --locked --bin knx "${build_flags[@]}"

for arch in "$@"; do
    target=${targets[$arch]}
    binary=${CARGO_TARGET_DIR:-$root/target}/$target/release/knx

    headers=$(readelf --program-headers "$binary")
    if [[ $headers == *INTERP* ]]; then
        echo "error: $binary is dynamically linked" >&2
        exit 1
    fi

    if grep --quiet --text --fixed-strings "$HOME/" "$binary"; then
        echo "error: $binary contains paths from $HOME" >&2
        exit 1
    fi

    name=knx-$version-linux-$arch
    install -d -m 0755 "$stage/$name"
    install -m 0755 "$binary" "$stage/$name/knx"
    install -m 0644 README.md config.example.json "$stage/$name/"
    tar --create --directory "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
        --mtime="@$SOURCE_DATE_EPOCH" "$name" | gzip --no-name --best >"$dist/$name.tar.gz"
done

cd "$dist"
sha256sum knx-*.tar.gz >SHA256SUMS

if [ -n "${MINISIGN_SECRET_KEY:-}" ]; then
    minisign -S -s "$MINISIGN_SECRET_KEY" -m SHA256SUMS -t "konex $version"
fi

cat SHA256SUMS
