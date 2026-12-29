# shellcheck shell=bash
# Sourced by other scripts, which must have $PWD at the root of the repository.
#
# Zig is used only as a C compiler, because it includes the musl headers for both targets.

# setup_zig DIRECTORY: provide the C compilers DIRECTORY/zig-cc-{amd64,arm64} and DIRECTORY/zig-ar.
setup_zig() {
    local directory=$1 version=0.17.1 sha256 name archive
    case $(uname -m) in
        x86_64) sha256=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a ;;
        aarch64) sha256=a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795 ;;
        *)
            echo "error: releases can only be built on x86_64 or aarch64" >&2
            return 2
            ;;
    esac
    name=zig-$(uname -m)-linux-$version
    archive=$PWD/target/tools/$name.tar.xz
    mkdir -p "$PWD/target/tools"
    if [ ! -f "$archive" ]; then
        echo "Downloading $name"
        curl --fail --location --silent --show-error --output "$archive.part" \
            "https://ziglang.org/download/$version/$name.tar.xz"
        mv "$archive.part" "$archive"
    fi
    echo "$sha256  $archive" | sha256sum --check --quiet
    tar -xJf "$archive" -C "$directory"
    export ZIG_GLOBAL_CACHE_DIR=$directory/zig-cache
    export ZIG_LOCAL_CACHE_DIR=$directory/zig-cache
    write_cc "$directory/zig-cc-amd64" "$directory/$name/zig" x86_64-linux-musl
    write_cc "$directory/zig-cc-arm64" "$directory/$name/zig" aarch64-linux-musl
    printf '#!/bin/sh\nexec "%s/zig" ar "$@"\n' "$directory/$name" >"$directory/zig-ar"
    chmod +x "$directory/zig-ar"
}

# write_cc PATH ZIG TARGET: create a C compiler command. The cc crate also passes --target, in a
# form that Zig does not accept, so that argument is dropped.
# Zig instruments unoptimized code by default, which needs a runtime that is not linked.
write_cc() {
    cat >"$1" <<WRAPPER
#!/usr/bin/env bash
args=()
for arg in "\$@"; do
    [[ \$arg == --target=* ]] || args+=("\$arg")
done
exec "$2" cc -target $3 -fno-sanitize=undefined "\${args[@]}"
WRAPPER
    chmod +x "$1"
}
