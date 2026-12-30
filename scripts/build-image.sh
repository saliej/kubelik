#!/usr/bin/env bash
# Put the programs of release archives into container images: dist/kbk-VERSION-image-linux-ARCH.tar.
#
# Usage: scripts/build-image.sh [amd64] [arm64]    (default: both)
#
# scripts/build-release.sh runs this. The files are the same for the same archives. They are OCI
# layouts that `docker load` and `podman load` accept. No container engine is necessary here.
set -euo pipefail
# The modes of files in the image do not depend on who builds it.
umask 022

cd "$(dirname "${BASH_SOURCE[0]}")/.."
dist=$(realpath "${KUBELIK_DIST:-$PWD/dist}")
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
version=${KUBELIK_VERSION:-$version}
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
created=$(date --utc --date "@$SOURCE_DATE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)

# The certificate authorities that Mozilla trusts, for registries.
authorities=cacert-2026-12-03.pem
authorities_sha256=e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12

if [ "$#" -eq 0 ]; then
    set -- amd64 arm64
fi

mkdir -p target/tools
if [ ! -f "target/tools/$authorities" ]; then
    echo "Downloading $authorities"
    curl --fail --location --silent --show-error --output "target/tools/$authorities.part" \
        "https://curl.se/ca/$authorities"
    mv "target/tools/$authorities.part" "target/tools/$authorities"
fi
echo "$authorities_sha256  target/tools/$authorities" | sha256sum --check --quiet

stage=$(mktemp -d "${TMPDIR:-/tmp}/kubelik-image.XXXXXX")
trap 'rm -rf "$stage"' EXIT

# pack DIRECTORY FILE: write a tar archive that only depends on the contents.
pack() {
    (cd "$1" && tar --create --sort=name --owner=0 --group=0 --numeric-owner --format=ustar \
        --mtime="@$SOURCE_DATE_EPOCH" --file "$2" -- *)
}

# add FILE: move a file to the blobs of the image, and print its checksum.
add() {
    local sum
    sum=$(sha256sum "$1" | cut -d ' ' -f 1)
    mv "$1" "$layout/blobs/sha256/$sum"
    echo "$sum"
}

size_of() { stat -c %s "$layout/blobs/sha256/$1"; }

for arch in "$@"; do
    name=kbk-$version-linux-$arch
    archive=$dist/$name.tar.gz
    if [ ! -f "$archive" ]; then
        echo "error: $archive not found; run scripts/build-release.sh $arch first" >&2
        exit 2
    fi
    root=$stage/$arch-root
    layout=$stage/$arch-layout
    mkdir -p "$layout/blobs/sha256"
    install -d -m 0755 "$root" "$root"/{etc,etc/ssl,etc/ssl/certs,usr,usr/local,usr/local/bin,run,var,var/lib}
    install -d -m 0700 "$root/var/lib/kubelik"
    install -d -m 1777 "$root/tmp"
    tar --extract --gzip --file "$archive" --directory "$stage" "$name/kbk" "$name/LICENSE" \
        "$name/licenses"
    install -m 0755 "$stage/$name/kbk" "$root/usr/local/bin/kbk"
    cp -R "$stage/$name/licenses" "$root/licenses"
    cp "$stage/$name/LICENSE" "$root/licenses/kubelik-LICENSE"
    install -m 0644 "target/tools/$authorities" "$root/etc/ssl/certs/ca-certificates.crt"

    pack "$root" "$stage/layer.tar"
    layer_content=$(sha256sum "$stage/layer.tar" | cut -d ' ' -f 1)
    # The programs inside are compressed already.
    layer=$(add "$stage/layer.tar")
    cat >"$stage/config.json" <<CONFIG
{"architecture":"$arch","os":"linux","created":"$created","config":{
"Env":["PATH=/usr/local/bin:/usr/bin:/bin","KBK_MODE=rootful","KBK_API_BIND=0.0.0.0"],
"Entrypoint":["/usr/local/bin/kbk"],"Cmd":["server"],"Volumes":{"/var/lib/kubelik":{}},
"ExposedPorts":{"6443/tcp":{}},"StopSignal":"SIGTERM",
"Labels":{"org.opencontainers.image.title":"kubelik","org.opencontainers.image.version":"$version"}},
"rootfs":{"type":"layers","diff_ids":["sha256:$layer_content"]},
"history":[{"created":"$created","created_by":"scripts/build-image.sh"}]}
CONFIG
    config=$(add "$stage/config.json")
    cat >"$stage/manifest.json" <<MANIFEST
{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
"config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:$config","size":$(size_of "$config")},
"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:$layer","size":$(size_of "$layer")}]}
MANIFEST
    manifest=$(add "$stage/manifest.json")
    echo '{"imageLayoutVersion":"1.0.0"}' >"$layout/oci-layout"
    cat >"$layout/index.json" <<INDEX
{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{
"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:$manifest","size":$(size_of "$manifest"),
"platform":{"architecture":"$arch","os":"linux"},
"annotations":{"io.containerd.image.name":"docker.io/library/kubelik:$version","org.opencontainers.image.ref.name":"$version"}}]}
INDEX
    # Older versions of Docker only read this one.
    cat >"$layout/manifest.json" <<LEGACY
[{"Config":"blobs/sha256/$config","RepoTags":["kubelik:$version"],"Layers":["blobs/sha256/$layer"]}]
LEGACY
    chmod -R u=rwX,go=rX "$layout"
    pack "$layout" "$dist/kbk-$version-image-linux-$arch.tar"
done
