#!/usr/bin/env bash
# Build the present commit twice, in different directories, and compare the releases.
#
# Usage: scripts/check-reproducible.sh [amd64] [arm64]    (default: both)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
work=$PWD/target/reproducible
rm -rf "$work"
mkdir -p "$work"

# The second build has a longer path and another umask, and starts without anything from the first one.
for copy in first second-with-another-name; do
    git clone --quiet --no-hardlinks . "$work/$copy"
    mkdir -p "$work/tmp-$copy"
    echo "Building in $work/$copy"
    (
        cd "$work/$copy"
        unset CARGO_TARGET_DIR KUBELIK_DIST KUBELIK_VERSION SOURCE_DATE_EPOCH MINISIGN_SECRET_KEY
        [ "$copy" = first ] || umask 077
        TMPDIR=$work/tmp-$copy scripts/build-release.sh "$@"
    ) >"$work/$copy.log" 2>&1 || {
        tail -n 20 "$work/$copy.log" >&2
        exit 1
    }
done

if ! diff "$work"/*/dist/SHA256SUMS; then
    echo "error: the releases differ; both are in $work" >&2
    exit 1
fi
cat "$work/first/dist/SHA256SUMS"
rm -rf "$work"
echo "Both releases are the same."
