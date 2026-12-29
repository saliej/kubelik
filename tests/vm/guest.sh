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

# api_works DATA_DIR COMMAND...: use the server through kubectl and its administrator kubeconfig.
api_works() {
    local kubectl=(kubectl --kubeconfig "$1/admin.kubeconfig" --request-timeout 10s)
    local version
    shift
    version=$("$@" "${kubectl[@]}" version) || return 1
    printf '%s\n' "$version"
    grep -qF 'Server Version: v1.37.4+konex' <<<"$version" &&
        [ "$("$@" "${kubectl[@]}" get --raw /readyz)" = ok ] &&
        "$@" "${kubectl[@]}" api-resources
}

# pods_work DATA_DIR COMMAND...: create, read and delete objects as a user would.
pods_work() {
    local kubectl=(kubectl --kubeconfig "$1/admin.kubeconfig" --request-timeout 10s)
    local pods
    shift
    "$@" "${kubectl[@]}" apply -f - <<'MANIFEST' || return 1
apiVersion: v1
kind: Namespace
metadata:
  name: demo
---
apiVersion: v1
kind: Pod
metadata:
  name: web
  namespace: demo
spec:
  containers:
    - name: main
      image: nginx:1
MANIFEST
    pods=$("$@" "${kubectl[@]}" get pods --all-namespaces) || return 1
    grep -q 'demo .*web .*Pending' <<<"$pods" &&
        "$@" "${kubectl[@]}" delete namespace demo --timeout 10s &&
        ! "$@" "${kubectl[@]}" get namespace demo
}

port_is_closed() { ! (exec 3<>/dev/tcp/127.0.0.1/6443) 2>/dev/null; }

mkdir /tmp/knx
tar -xzf "$seed/knx.tar.gz" -C /tmp/knx --strip-components 1
install -m 0755 /tmp/knx/knx "$seed/kubectl" /usr/local/bin/

echo "# host"
check "cgroup v2 is in use" test -f /sys/fs/cgroup/cgroup.controllers
check "unprivileged user namespaces work" as_tester unshare --user --map-root-user true

echo "# rootful"
check "knx reports its version" version_matches env
check "rootful defaults" shows rootful /var/lib/konex knx config show --mode rootful
check "rootless defaults" shows rootless /home/tester/.local/share/konex as_tester knx config show
check "config commands create no state" \
    test ! -e /var/lib/konex -a ! -e /home/tester/.local/share/konex

# The example configuration sets rootless mode, which the system unit must override.
install -D -m 0644 /tmp/knx/config.example.json /etc/konex/config.json
install -m 0644 "$seed/system.service" /etc/systemd/system/konex.service
check "system unit is valid" systemd-analyze verify /etc/systemd/system/konex.service
systemctl daemon-reload
check "system unit starts" systemctl start konex.service
check "kubectl can use the rootful server" api_works /var/lib/konex env
check "pods can be managed in the rootful server" pods_work /var/lib/konex env
check "system unit restarts" systemctl restart konex.service
check "kubectl can use the restarted server" api_works /var/lib/konex env
check "a regular user cannot read the rootful state" \
    bash -c '! runuser -u tester -- ls /var/lib/konex'
check "system unit stops" systemctl stop konex.service
check "the server stopped cleanly" \
    test "$(systemctl show --property Result --value konex.service)" = success
check "the port is closed" port_is_closed
echo '{"api": {"port": 0}}' >/etc/konex/config.json
check "system unit rejects an invalid configuration" \
    bash -c '! systemctl start konex.service && journalctl -u konex.service -o cat | grep "api.port: must be at least 1"'
systemctl stop konex.service

echo "# rootless"
check "knx reports its version" version_matches as_tester
units=/home/tester/.config/systemd/user
as_tester mkdir -p "$units"
install -o tester -m 0644 "$seed/user.service" "$units/konex.service"
check "user manager starts with lingering" loginctl enable-linger tester
for _ in $(seq 50); do
    as_tester systemctl --user show-environment >/dev/null 2>&1 && break
    sleep 0.1
done
check "user unit is valid" as_tester systemd-analyze --user verify "$units/konex.service"
check "user manager reloads" as_tester systemctl --user daemon-reload
check "user unit starts" as_tester systemctl --user start konex.service
check "kubectl can use the rootless server" api_works /home/tester/.local/share/konex as_tester
check "pods can be managed in the rootless server" \
    pods_work /home/tester/.local/share/konex as_tester
check "user unit stops" as_tester systemctl --user stop konex.service
check "the port is closed" port_is_closed

if [ "$failures" -eq 0 ]; then
    echo "RESULT: pass"
else
    echo "RESULT: $failures failed"
fi
