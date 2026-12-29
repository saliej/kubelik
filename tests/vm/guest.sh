#!/usr/bin/env bash
# Runs as root inside the test VM. See run.sh.
set -uo pipefail

seed=/mnt/seed
failures=0

# check DESCRIPTION COMMAND...: report whether the command succeeds.
check() {
    local description=$1 output
    shift
    if output=$("$@" 2>&1); then
        echo "ok: $description"
    else
        echo "FAILED: $description"
        printf '%s\n' "$output" | sed 's/^/    /'
        failures=$((failures + 1))
    fi
}

as_tester() {
    runuser -u tester -- env -i HOME=/home/tester PATH=/usr/local/bin:/usr/bin:/bin \
        XDG_RUNTIME_DIR="/run/user/$(id -u tester)" "$@"
}

version_matches() {
    [ "$("$@" knx version)" = "knx $(cat "$seed/version")" ]
}

# shows MODE DATA_DIR COMMAND...: check the effective configuration.
shows() {
    local mode=$1 data_dir=$2 output
    shift 2
    output=$("$@") || return 1
    printf '%s\n' "$output"
    grep -qF "\"mode\": \"$mode\"" <<<"$output" && grep -qF "\"dataDir\": \"$data_dir\"" <<<"$output"
}

# The server does not exist yet. Replace it with a command that ends, so that everything else
# in the unit is exercised. Remove this once knx server is implemented.
write_drop_in() {
    mkdir -p "$1/konex.service.d"
    cat >"$1/konex.service.d/test.conf" <<DROPIN
[Service]
Type=oneshot
Restart=no
ExecStart=
ExecStart=/usr/local/bin/knx config show $2
DROPIN
}

system_journal() { journalctl --unit konex.service --output cat --no-pager; }
user_journal() { journalctl _SYSTEMD_USER_UNIT=konex.service --output cat --no-pager; }

mkdir /tmp/knx
tar -xzf "$seed/knx.tar.gz" -C /tmp/knx --strip-components 1
install -m 0755 /tmp/knx/knx /usr/local/bin/knx

echo "# host"
check "cgroup v2 is in use" test -f /sys/fs/cgroup/cgroup.controllers
check "unprivileged user namespaces work" as_tester unshare --user --map-root-user true

echo "# rootful"
check "knx reports its version" version_matches env
check "rootful defaults" shows rootful /var/lib/konex knx config show --mode rootful
install -D -m 0644 /tmp/knx/config.example.json /etc/konex/config.json
install -m 0644 "$seed/system.service" /etc/systemd/system/konex.service
check "system unit is valid" systemd-analyze verify /etc/systemd/system/konex.service
write_drop_in /etc/systemd/system "--config /etc/konex/config.json"
systemctl daemon-reload
check "system unit runs" systemctl start konex.service
check "system unit forces rootful mode" shows rootful /var/lib/konex system_journal
echo '{"api": {"port": 0}}' >/etc/konex/config.json
check "system unit rejects an invalid configuration" \
    bash -c '! systemctl start konex.service && journalctl -u konex.service -o cat | grep "api.port: must be at least 1"'

echo "# rootless"
check "knx reports its version" version_matches as_tester
check "rootless defaults" shows rootless /home/tester/.local/share/konex as_tester knx config show
units=/home/tester/.config/systemd/user
as_tester mkdir -p "$units"
install -o tester -m 0644 "$seed/user.service" "$units/konex.service"
check "user manager starts with lingering" loginctl enable-linger tester
for _ in $(seq 50); do
    as_tester systemctl --user show-environment >/dev/null 2>&1 && break
    sleep 0.1
done
check "user unit is valid" as_tester systemd-analyze --user verify "$units/konex.service"
write_drop_in "$units" ""
check "user manager reloads" as_tester systemctl --user daemon-reload
check "user unit runs" as_tester systemctl --user start konex.service
check "user unit forces rootless mode" \
    shows rootless /home/tester/.local/share/konex user_journal

echo "# residue"
check "config commands create no state" \
    test ! -e /var/lib/konex -a ! -e /home/tester/.local/share/konex

if [ "$failures" -eq 0 ]; then
    echo "RESULT: pass"
else
    echo "RESULT: $failures failed"
fi
