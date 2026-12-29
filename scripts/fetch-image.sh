#!/usr/bin/env bash
# Download a container image into an archive that containerd can import.
#
# Usage: scripts/fetch-image.sh NAME:TAG MANIFEST_DIGEST OUTPUT
#
# The image must be in registry.k8s.io, which needs no login. The digest is that of the manifest for
# one architecture. It covers all other files, so the result is always the same.
set -euo pipefail

image=$1
digest=$2
output=$3
repository=${image%:*}
registry=https://registry.k8s.io/v2/$repository

stage=$(mktemp -d "${TMPDIR:-/tmp}/konex-image.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/blobs/sha256"

# fetch KIND DIGEST: download a manifest or blob and verify it.
fetch() {
    local file=$stage/blobs/sha256/${2#sha256:}
    curl --fail --location --silent --show-error --output "$file" \
        --header 'Accept: application/vnd.oci.image.manifest.v1+json' \
        --header 'Accept: application/vnd.docker.distribution.manifest.v2+json' \
        "$registry/$1/$2"
    echo "${2#sha256:}  $file" | sha256sum --check --quiet
}

fetch manifests "$digest"
manifest=$stage/blobs/sha256/${digest#sha256:}
blobs=$(grep -o 'sha256:[0-9a-f]\{64\}' "$manifest" | sort -u)
for blob in $blobs; do
    fetch blobs "$blob"
done

media_type=$(grep -o 'application/vnd[a-z.]*\.manifest\.v[12]+json' "$manifest" | head -n 1)
printf '{"imageLayoutVersion":"1.0.0"}' >"$stage/oci-layout"
printf '{"schemaVersion":2,"manifests":[{"mediaType":"%s","digest":"%s","size":%d,"annotations":{"io.containerd.image.name":"registry.k8s.io/%s"}}]}' \
    "$media_type" "$digest" "$(stat --format %s "$manifest")" "$image" >"$stage/index.json"

tar --create --directory "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX \
    --mtime=@0 --file "$output.part" oci-layout index.json blobs
mv "$output.part" "$output"
