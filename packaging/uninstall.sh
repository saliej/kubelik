#!/usr/bin/env bash
# Remove kubelik with all containers and data, for the user that runs this script.
#
# Usage: ./uninstall.sh --yes [--delete-volumes]
#        ./uninstall.sh --verify
#
# With --verify, it deletes nothing, and only looks for what an earlier uninstallation left. If the
# service had another data directory, set KBK_DATA_DIR to it.
# Configuration files stay, and the files of persistent volumes unless --delete-volumes is given.
set -euo pipefail

volumes=()
verify=false
if [ "$*" = --verify ]; then
    verify=true
elif [ "$*" = "--yes --delete-volumes" ]; then
    volumes=(--delete-volumes)
elif [ "$*" != --yes ]; then
    echo "This deletes kubelik with all its containers and their data." >&2
    echo "The files of persistent volumes only disappear with --delete-volumes." >&2
    echo "usage: $0 --yes [--delete-volumes], or $0 --verify" >&2
    exit 2
fi

if [ "$(id -u)" -eq 0 ]; then
    systemctl=(systemctl)
    binary=/usr/local/bin/kbk
    unit=/etc/systemd/system/kubelik.service
    reset=(--mode rootful)
    config=/etc/kubelik
    if [ -e "$config/config.json" ] || [ -e "$config/config.yaml" ] || [ -e "$config/config.yml" ]; then
        reset+=(--config "$config")
    fi
else
    systemctl=(systemctl --user)
    binary=$HOME/.local/bin/kbk
    unit=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/kubelik.service
    reset=(--mode rootless)
    config=${XDG_CONFIG_HOME:-$HOME/.config}/kubelik
fi

# check PROGRAM: look for everything that kubelik can create.
check() {
    local file found=0
    "$1" reset --verify "${reset[@]}" || found=1
    for file in "$unit" "$binary" "$binary".{previous,next} /etc/systemd/system/kubepods*/kubelik.conf; do
        if [ -e "$file" ]; then
            echo "still exists: $file"
            found=1
        fi
    done
    return "$found"
}

if [ -f "$unit" ]; then
    # The data is where the service had it, which can differ from the environment of this script.
    unset "${!KBK_@}" XDG_DATA_HOME
    while IFS= read -r entry; do
        case $entry in
        KBK_*=* | XDG_DATA_HOME=*) export "${entry?}" ;;
        esac
    done < <(
        [ "$(id -u)" -eq 0 ] || "${systemctl[@]}" show-environment
        "${systemctl[@]}" show --property Environment --value kubelik.service |
            xargs --no-run-if-empty --max-args 1 printf '%s\n'
    )
fi

if "$verify"; then
    program=$(dirname "${BASH_SOURCE[0]}")/kbk
    [ -x "$program" ] || program=$binary
    check "$program"
    exit
fi

if [ -f "$unit" ]; then
    "${systemctl[@]}" --quiet disable --now kubelik.service
fi
# If this fails, the program is still there to try again.
"$binary" reset --yes "${volumes[@]}" "${reset[@]}"
if [ "$(id -u)" -eq 0 ]; then
    for slice in kubepods.slice kubepods-.slice; do
        rm -f "/etc/systemd/system/$slice.d/kubelik.conf"
        rmdir --ignore-fail-on-non-empty "/etc/systemd/system/$slice.d" 2>/dev/null || true
    done
fi
rm -f "$unit" "$binary".{previous,next}
"${systemctl[@]}" daemon-reload
"${systemctl[@]}" reset-failed kubelik.service 2>/dev/null || true
# The last check needs the program. Until here, this script can be repeated.
checker=$binary.removed
trap 'rm -f "$checker"' EXIT
mv "$binary" "$checker"
if ! check "$checker"; then
    echo "kubelik is removed, but something is left or could not be checked." >&2
    exit 1
fi
echo "kubelik is removed."
if [ -e "$config" ]; then
    echo "The configuration is still in $config."
fi
