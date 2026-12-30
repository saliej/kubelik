#!/usr/bin/env bash
# Boot a clean VM and run tests/vm/guest.sh in it, as root and as a regular user.
#
# Usage: tests/vm/run.sh [ARCHIVE]    (default: dist/kbk-VERSION-linux-amd64.tar.gz)
#
# The tests upgrade it to the archive of version 9.0.0, which build-next.sh creates.
#
# Uses QEMU from the host if it is installed, otherwise from a Docker image.
# VM_TIMEOUT sets the time limit in seconds. VM_SYSTEM selects the distribution: debian
# (default) for all tests, or ubuntu or fedora for a short test. VM_TESTS selects other tests on debian:
# benchmark, or chaos, which need more time.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
root=$PWD
work=$root/target/vm
tests=${VM_TESTS:-all}
case $tests in
    all) timeout=900 ;;
    benchmark) timeout=1200 ;;
    chaos) timeout=2400 ;;
    *)
        echo "error: unknown VM_TESTS $tests" >&2
        exit 2
        ;;
esac
timeout=${VM_TIMEOUT:-$timeout}

system=${VM_SYSTEM:-debian}

# Rootless pods need the packages in `packages`, if they are not in the image.
packages=()
case $system in
    debian)
        image_build=20261217-2695
        image=debian-13-genericcloud-amd64-$image_build.qcow2
        image_url=https://cloud.debian.org/images/cloud/trixie/$image_build/$image
        image_sum=95353a3ba8480eb3560ccbb6cff82738d9d0fb066cc30fff9ce8d6978468f8cb82d5b935b8f150d3f481f33dba62be6b2236e7a79111e33569762269867a2e42
        packages_url=https://snapshot.debian.org/archive/debian/20261217T000000Z/pool/main/s/shadow
        packages=(
            "uidmap_4.17.4-2_amd64.deb a017182d42a32ca241cd830a59153488e1f65ae6e31a760014575878044a9d2d"
            "libsubid5_4.17.4-2_amd64.deb 4d4faef8143c117a055a9041a7e99f8ba014c420a9b6e2fef5c693482581a204"
        )
        ;;
    ubuntu)
        image=ubuntu-26.04-server-cloudimg-amd64.img
        image_url=https://cloud-images.ubuntu.com/releases/resolute/release-20261212/$image
        image_sum=3deac6366b7ab3a2f0c60e96292362ec707ea245c8a5d3cbdff02f5afaa6f1c0
        packages_url=https://snapshot.ubuntu.com/ubuntu/20261220T000000Z/pool/main/s/shadow
        packages=(
            "uidmap_4.17.4-2ubuntu3_amd64.deb b4942df2976de17739887a170d51060c30ae5433fd7123b444c9ec5cef9490ff"
            "libsubid5_4.17.4-2ubuntu3_amd64.deb d05f5f5bda0288dffa12f01f1edbc934c477e915f6cb6d85ee5f995c75947993"
        )
        ;;
    fedora)
        image=Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2
        image_url=https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/$image
        image_sum=50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0
        ;;
    *)
        echo "error: unknown VM_SYSTEM $system" >&2
        exit 2
        ;;
esac
if [ "$tests" != all ] && [ "$system" != debian ]; then
    echo "error: VM_TESTS=$tests needs VM_SYSTEM=debian" >&2
    exit 2
fi

# The kubectl release that matches the API baseline (ADR 0004).
kubectl="kubectl-1.37.4"
kubectl_url=https://dl.k8s.io/release/v1.37.4/bin/linux/amd64/kubectl
kubectl_sha256=dbb78632a3ce9f64c5dbe98bf4200d3063ef67f806745cdf95caf0e1497f4ca8

# The images that the test pods and the add-ons run: a file name, the image, and its digest. The VM
# cannot download them.
images=(
    "busybox-1.36.1-1.tar registry.k8s.io/e2e-test-images/busybox:1.36.1-1
        sha256:caec39cad3b12c26600baf6e67ba811ac15d28a9288d0ccdfffb4b318992c3bb"
    "coredns-1.14.6.tar registry.k8s.io/coredns/coredns:v1.14.6
        sha256:1ba6f47265602e2e50a9c4669e3a955e4298a0d30dc82f39293d4bf1a851e0ff"
    "traefik-3.8.3.tar docker.io/library/traefik:v3.8.3
        sha256:dcd30d229a11fabc2294845349b5a5b12b9d7a7a7fba5fde72c799394e1de56d"
)

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
archive=${1:-dist/kbk-$version-linux-amd64.tar.gz}
if [ ! -f "$archive" ]; then
    echo "error: $archive not found; run scripts/build-release.sh amd64 first" >&2
    exit 2
fi

next=$work/next/kbk-9.0.0-linux-amd64.tar.gz
if [ ! -f "$next" ]; then
    echo "error: $next not found; run tests/vm/build-next.sh first" >&2
    exit 2
fi

mkdir -p "$work/images"
# download NAME URL: fetch a file into the cache unless it is already there.
download() {
    if [ ! -f "$work/images/$1" ]; then
        echo "Downloading $1"
        curl --fail --location --silent --show-error --output "$work/images/$1.part" "$2"
        mv "$work/images/$1.part" "$work/images/$1"
    fi
}
download "$image" "$image_url"
download "$kubectl" "$kubectl_url"
for entry in "${packages[@]}"; do
    read -r file sum <<<"$entry"
    download "$file" "$packages_url/$file"
    echo "$sum  $work/images/$file" | sha256sum --check --quiet
done
archives=()
for entry in "${images[@]}"; do
    read -r file image_name digest <<<"${entry//$'\n'/}"
    if [ ! -f "$work/images/$file" ]; then
        echo "Downloading $file"
        scripts/fetch-image.sh "$image_name" "$digest" "$work/images/$file.part"
        mv "$work/images/$file.part" "$work/images/$file"
    fi
    archives+=("$work/images/$file")
done
echo "$kubectl_sha256  $work/images/$kubectl" | sha256sum --check --quiet
# Debian publishes SHA-512, and the others SHA-256.
echo "$image_sum  $work/images/$image" | "sha$((${#image_sum} * 4))sum" --check --quiet

run=$(mktemp -d "$work/run.XXXXXX")
trap 'rm -rf "$run"' EXIT

# The cloud-init seed disk also carries the files under test.
seed=$run/seed
mkdir "$seed"
cp "$archive" "$seed/kbk.tar.gz"
cp "$next" "$seed/"
cp "$work/images/$kubectl" "$seed/kubectl"
mkdir "$seed/images"
cp "${archives[@]}" "$seed/images/"
for entry in "${packages[@]}"; do
    cp "$work/images/${entry%% *}" "$seed/"
done
echo "$system" >"$seed/system"
echo "$tests" >"$seed/tests"
cp docs/installation.md "$seed/"
cp tests/vm/*.py tests/vm/guest.sh tests/vm/chaos.sh "$seed/"
# The archive can be from an earlier release.
basename "$archive" | sed 's/^kbk-\(.*\)-linux-.*/\1/' >"$seed/version"
printf 'instance-id: kubelik-test\nlocal-hostname: kubelik-test\n' >"$seed/meta-data"
cat >"$seed/user-data" <<'USERDATA'
#cloud-config
users:
  - name: tester
    shell: /bin/bash
runcmd:
  - mkdir -p /mnt/seed
  - mount -o ro /dev/disk/by-label/cidata /mnt/seed
  - bash /mnt/seed/guest.sh >/dev/ttyS1 2>&1
power_state:
  mode: poweroff
USERDATA

: >"$run/console.log"
: >"$run/result.log"

cat >"$run/boot.sh" <<'BOOT'
set -eu
cd "$1"
genisoimage -quiet -output seed.iso -volid cidata -joliet -rational-rock seed
# Writes go to a new file, so that the image stays the same. The system grows to the size of the disk.
qemu-img create -q -f qcow2 -b "$2" -F qcow2 disk.qcow2 20G
# restrict=on gives the guest a network link without access to the host or the internet.
exec timeout "$3" qemu-system-x86_64 \
    -accel kvm -accel tcg -cpu max -smp 2 -m 2048 \
    -drive file=disk.qcow2,format=qcow2,if=virtio \
    -drive file=seed.iso,format=raw,if=virtio,readonly=on \
    -nic user,model=virtio-net-pci,restrict=on \
    -display none -monitor none \
    -serial file:console.log -serial file:result.log
BOOT

status=0
if command -v qemu-system-x86_64 >/dev/null && command -v qemu-img >/dev/null &&
    command -v genisoimage >/dev/null; then
    sh "$run/boot.sh" "$run" "$work/images/$image" "$timeout" || status=$?
else
    docker build --quiet --tag kubelik-vm-test tests/vm >/dev/null
    devices=()
    if [ -e /dev/kvm ]; then
        devices=(--device /dev/kvm --group-add "$(stat -c %g /dev/kvm)")
    fi
    docker run --rm --init --network none --user "$(id -u):$(id -g)" "${devices[@]}" \
        --volume "$work:$work" kubelik-vm-test \
        sh "$run/boot.sh" "$run" "$work/images/$image" "$timeout" || status=$?
fi

tr -d '\r' <"$run/result.log"
if [ "$status" -eq 0 ] && grep --quiet '^RESULT: pass' "$run/result.log"; then
    exit 0
fi

cp "$run/console.log" "$work/console.log"
echo "error: VM test failed (QEMU exit status $status, 124 means timeout)" >&2
echo "Console log: $work/console.log" >&2
exit 1
