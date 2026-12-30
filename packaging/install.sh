#!/usr/bin/env bash
# Install Konex from the directory of this script, or replace an existing installation. To keep a way
# back to the present version, use knx upgrade instead.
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
    echo "error: this script needs systemd; without it, run 'knx server' directly" >&2
    exit 1
fi

if [ "$(id -u)" -eq 0 ]; then
    systemctl=(systemctl)
    binary=/usr/local/bin/knx
    unit=/etc/systemd/system/konex.service
    source=systemd/system/konex.service
    config=/etc/konex/config.json
    kubeconfig=/var/lib/konex/admin.kubeconfig
    if [ ! -f "$config" ]; then
        install -d -m 0755 /etc/konex
        printf '{\n  "schemaVersion": 1\n}\n' >"$config"
    fi
else
    systemctl=(systemctl --user)
    binary=$HOME/.local/bin/knx
    unit=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/konex.service
    source=systemd/user/konex.service
    kubeconfig=${XDG_DATA_HOME:-$HOME/.local/share}/konex/admin.kubeconfig
    if [[ $binary == *[[:space:]%\\\"\'\&\|\$\`]* ]]; then
        echo "error: the path $binary contains characters that systemd units cannot use" >&2
        exit 1
    fi
    if ! command -v newuidmap >/dev/null; then
        echo "warning: newuidmap is missing, so pods cannot run; install the package uidmap or shadow" >&2
    fi
fi

# A running program cannot be overwritten, but its file can be replaced.
install -D -m 0755 knx "$binary.new"
mv "$binary.new" "$binary"
# It belongs to an earlier upgrade.
rm -f "$binary.previous" "$binary.next"
install -d "$(dirname "$unit")"
sed "s|/usr/local/bin/knx|$binary|g" "$source" >"$unit"
chmod 0644 "$unit"
if [ "$(id -u)" -eq 0 ]; then
    for slice in kubepods.slice kubepods-.slice; do
        install -D -m 0644 systemd/system/kubepods.conf "/etc/systemd/system/$slice.d/konex.conf"
    done
fi
"${systemctl[@]}" daemon-reload
echo "Installed $("$binary" version) as $binary"

if $start; then
    "${systemctl[@]}" --quiet enable konex.service
    # Several updates within a few minutes are fine.
    "${systemctl[@]}" reset-failed konex.service 2>/dev/null || true
    "${systemctl[@]}" restart konex.service
    echo "The service konex is running. Use it with:"
    echo "  kubectl --kubeconfig $kubeconfig get nodes"
else
    echo "Start it with: ${systemctl[*]} enable --now konex.service"
fi
if [ "$(id -u)" -ne 0 ] &&
    [ "$(loginctl show-user "$(id -un)" --property Linger --value 2>/dev/null)" != yes ]; then
    echo "It stops when you log out. To keep it running: loginctl enable-linger"
fi
