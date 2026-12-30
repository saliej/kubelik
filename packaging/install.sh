#!/usr/bin/env bash
# Install kubelik from the directory of this script, or replace an existing installation. To keep a way
# back to the present version, use kbk upgrade instead.
#
# Usage: ./install.sh [--no-start]
#
# As root, this installs a system service that runs containers as root. As a regular user, it
# installs a service of this user, which does not need root.
set -euo pipefail

start=true
case "${1:-}" in
    "") ;;
    --no-start) start=false ;;
    *)
        echo "usage: $0 [--no-start]" >&2
        exit 2
        ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")"
if [ ! -d /run/systemd/system ]; then
    echo "error: this script needs systemd; without it, run 'kbk server' directly" >&2
    exit 1
fi

if [ "$(id -u)" -eq 0 ]; then
    systemctl=(systemctl)
    binary=/usr/local/bin/kbk
    unit=/etc/systemd/system/kubelik.service
    source=systemd/system/kubelik.service
    kubeconfig=/var/lib/kubelik/admin.kubeconfig
    # The unit reads config.json, config.yaml, or config.yml in /etc/kubelik.
    if [ ! -e /etc/kubelik/config.json ] && [ ! -e /etc/kubelik/config.yaml ] && [ ! -e /etc/kubelik/config.yml ]; then
        install -d -m 0755 /etc/kubelik
        printf '{\n  "schemaVersion": 1\n}\n' >/etc/kubelik/config.json
    fi
else
    systemctl=(systemctl --user)
    binary=$HOME/.local/bin/kbk
    unit=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/kubelik.service
    source=systemd/user/kubelik.service
    kubeconfig=${XDG_DATA_HOME:-$HOME/.local/share}/kubelik/admin.kubeconfig
    if [[ $binary == *[[:space:]%\\\"\'\&\|\$\`]* ]]; then
        echo "error: the path $binary contains characters that systemd units cannot use" >&2
        exit 1
    fi
    if ! command -v newuidmap >/dev/null; then
        echo "warning: newuidmap is missing, so pods cannot run; install the package uidmap or shadow" >&2
    fi
fi

# A running program cannot be overwritten, but its file can be replaced.
install -D -m 0755 kbk "$binary.new"
mv "$binary.new" "$binary"
# It belongs to an earlier upgrade.
rm -f "$binary.previous" "$binary.next"
install -d "$(dirname "$unit")"
sed "s|/usr/local/bin/kbk|$binary|g" "$source" >"$unit"
chmod 0644 "$unit"
if [ "$(id -u)" -eq 0 ]; then
    for slice in kubepods.slice kubepods-.slice; do
        install -D -m 0644 systemd/system/kubepods.conf "/etc/systemd/system/$slice.d/kubelik.conf"
    done
fi
"${systemctl[@]}" daemon-reload
echo "Installed $("$binary" version) as $binary"

if $start; then
    "${systemctl[@]}" --quiet enable kubelik.service
    # Several updates within a few minutes are fine.
    "${systemctl[@]}" reset-failed kubelik.service 2>/dev/null || true
    "${systemctl[@]}" restart kubelik.service
    echo "The service kubelik is running. Use it with:"
    echo "  kubectl --kubeconfig $kubeconfig get nodes"
else
    echo "Start it with: ${systemctl[*]} enable --now kubelik.service"
fi
if [ "$(id -u)" -ne 0 ] &&
    [ "$(loginctl show-user "$(id -un)" --property Linger --value 2>/dev/null)" != yes ]; then
    echo "It stops when you log out. To keep it running: loginctl enable-linger"
fi
