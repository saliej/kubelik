#!/usr/bin/env bash
# Download a container image into an archive that containerd can import.
#
# Usage: scripts/fetch-image.sh REGISTRY/NAME:TAG MANIFEST_DIGEST OUTPUT
#
# The registry is registry.k8s.io or docker.io, which need no account. The digest is that of the manifest for
# one architecture. It covers all other files, so the result is always the same.
set -euo pipefail

image=$1
digest=$2
output=$3
repository=${image#*/}
repository=${repository%:*}
authorization=()
case $image in
    registry.k8s.io/*) registry=https://registry.k8s.io/v2/$repository ;;
    docker.io/*)
        registry=https://registry-1.docker.io/v2/$repository
        # Docker Hub gives everybody a token for public images.
        token=$(curl --fail --silent --show-error \
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository:$repository:pull" |
            grep -o '"token": *"[^"]*"' | cut -d '"' -f 4)
        authorization=(--header "Authorization: Bearer $token")
        ;;
    *)
        echo "error: unknown registry in $image" >&2
        exit 2
        ;;
esac

stage=$(mktemp -d "${TMPDIR:-/tmp}/kubelik-image.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/blobs/sha256"

# fetch KIND DIGEST: download a manifest or blob and verify it.
fetch() {
    local file=$stage/blobs/sha256/${2#sha256:}
    curl --fail --location --silent --show-error --output "$file" \
        ${authorization[@]+"${authorization[@]}"} \
        --header 'Accept: application/vnd.oci.image.manifest.v1+json' \
        --header 'Accept: application/vnd.docker.distribution.manifest.v2+json' \
        "$registry/$1/$2"
    echo "${2#sha256:}  $file" | sha256sum --check --quiet
}

fetch manifests "$digest"
manifest=$stage/blobs/sha256/${digest#sha256:}
# Annotations can name other images, so only the fields `digest` count.
blobs=$(grep -o '"digest": *"sha256:[0-9a-f]\{64\}' "$manifest" | grep -o 'sha256:.*' | sort -u)
for blob in $blobs; do
    fetch blobs "$blob"
done

media_type=$(grep -o 'application/vnd[a-z.]*\.manifest\.v[12]+json' "$manifest" | head -n 1)
printf '{"imageLayoutVersion":"1.0.0"}' >"$stage/oci-layout"
printf '{"schemaVersion":2,"manifests":[{"mediaType":"%s","digest":"%s","size":%d,"annotations":{"io.containerd.image.name":"%s"}}]}' \
    "$media_type" "$digest" "$(stat --format %s "$manifest")" "$image" >"$stage/index.json"

tar --create --directory "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX \
    --mtime=@0 --file "$output.part" oci-layout index.json blobs
mv "$output.part" "$output"
