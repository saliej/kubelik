#!/usr/bin/env bash
# Remove Konex with all containers and data, for the user that runs this script.
#
# Usage: ./uninstall.sh --yes [--delete-volumes]
#        ./uninstall.sh --verify
#
# With --verify, it deletes nothing, and only looks for what an earlier uninstallation left.
# Configuration files stay, and the files of persistent volumes unless --delete-volumes is given.
set -euo pipefail

volumes=()
verify=false
if [ "$*" = --verify ]; then
    verify=true
elif [ "$*" = "--yes --delete-volumes" ]; then
    volumes=(--delete-volumes)
elif [ "$*" != --yes ]; then
    echo "This deletes Konex with all its containers and their data." >&2
    echo "The files of persistent volumes only disappear with --delete-volumes." >&2
    echo "usage: $0 --yes [--delete-volumes], or $0 --verify" >&2
    exit 2
fi

if [ "$(id -u)" -eq 0 ]; then
    systemctl=(systemctl)
    binary=/usr/local/bin/knx
    unit=/etc/systemd/system/konex.service
    reset=(--mode rootful --config /etc/konex/config.json)
    config=/etc/konex
else
    systemctl=(systemctl --user)
    binary=$HOME/.local/bin/knx
    unit=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/konex.service
    reset=(--mode rootless)
    config=${XDG_CONFIG_HOME:-$HOME/.config}/konex
fi

# check PROGRAM: look for everything that Konex can create.
check() {
    local file found=0
    "$1" reset --verify "${reset[@]}" || found=1
    for file in "$unit" "$binary" /etc/systemd/system/kubepods*/konex.conf; do
        if [ -e "$file" ]; then
            echo "still exists: $file"
            found=1
        fi
    done
    return "$found"
}

if "$verify"; then
    program=$(dirname "${BASH_SOURCE[0]}")/knx
    [ -x "$program" ] || program=$binary
    check "$program"
    exit
fi

if [ -f "$unit" ]; then
    # The data is where the service had it, which can differ from the environment of this script.
    unset "${!KNX_@}" XDG_DATA_HOME
    while IFS= read -r entry; do
        case $entry in
        KNX_*=* | XDG_DATA_HOME=*) export "${entry?}" ;;
        esac
    done < <(
        [ "$(id -u)" -eq 0 ] || "${systemctl[@]}" show-environment
        "${systemctl[@]}" show --property Environment --value konex.service |
            xargs --no-run-if-empty --max-args 1 printf '%s\n'
    )
    "${systemctl[@]}" --quiet disable --now konex.service
fi
# If this fails, the program is still there to try again.
"$binary" reset --yes "${volumes[@]}" "${reset[@]}"
# The last check needs the program.
checker=$(mktemp -d)
trap 'rm -rf "$checker"' EXIT
cp "$binary" "$checker/knx"
rm -f "$unit" "$binary"
if [ "$(id -u)" -eq 0 ]; then
    for slice in kubepods.slice kubepods-.slice; do
        rm -f "/etc/systemd/system/$slice.d/konex.conf"
        rmdir --ignore-fail-on-non-empty "/etc/systemd/system/$slice.d" 2>/dev/null || true
    done
fi
"${systemctl[@]}" daemon-reload
"${systemctl[@]}" reset-failed konex.service 2>/dev/null || true
if ! check "$checker/knx"; then
    echo "Konex is removed, but not completely." >&2
    exit 1
fi
echo "Konex is removed."
if [ -e "$config" ]; then
    echo "The configuration is still in $config."
fi
