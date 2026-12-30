#!/usr/bin/env bash
# Faults in a running system. guest.sh uses this if VM_TESTS is chaos.
# shellcheck disable=SC2154 # Variables of guest.sh.

server=127.0.0.1:6443
# In memory, where it survives a full disk. A power failure needs it on the disk.
confirmed=/run/confirmed
soak_minutes=${soak_minutes:-10}

# web_answers: the page of the pods is there at the address of the Service.
web_answers() {
    local address
    address=$(admin get service chaos --output 'jsonpath={.spec.clusterIP}') || return 1
    for _ in $(seq 60); do
        [ "$(fetch "$address" 80 | tail -n 1)" = chaos ] && return
        sleep 0.5
    done
    return 1
}

workload_runs() {
    admin apply -f - <<'MANIFEST' &&
apiVersion: apps/v1
kind: Deployment
metadata:
  name: chaos
spec:
  replicas: 3
  selector: {matchLabels: {app: chaos}}
  template:
    metadata: {labels: {app: chaos}}
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command: [sh, -c, "mkdir /page; echo chaos >/page/index.html; exec httpd -f -p 80 -h /page"]
          readinessProbe: {httpGet: {path: /, port: 80}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata:
  name: chaos
spec:
  selector: {app: chaos}
  ports: [{port: 80}]
MANIFEST
        admin rollout status deployment/chaos --timeout 90s && web_answers
}

# all_is_well: the server, its node, and the workload work again, and no confirmed change is lost.
all_is_well() {
    systemctl reset-failed kubelik.service 2>/dev/null
    server_returns &&
        admin rollout status deployment/chaos --timeout 90s &&
        web_answers &&
        python3 -B "$seed/writer.py" check "$data_dir" "$server" "$confirmed"
}

start_writer() {
    python3 -B "$seed/writer.py" write "$data_dir" "$server" "$confirmed" >/dev/null 2>&1 &
    writer_process=$!
}

stop_writer() {
    kill "$writer_process" || { echo "the writer has ended"; return 1; }
    wait "$writer_process"
}

# server_is_killed: kill the server at any moment while it writes. Containers do not notice.
server_is_killed() {
    local running result=0
    running=$(containers) || return 1
    start_writer
    for _ in $(seq 10); do
        sleep "$((RANDOM % 4)).$((RANDOM % 10))"
        # Otherwise, systemd gives up after five times.
        systemctl reset-failed kubelik.service
        systemctl kill --kill-whom main --signal KILL kubelik.service
        for _ in $(seq 150); do
            admin get --raw /readyz >/dev/null 2>&1 && break
            sleep 0.1
        done
    done
    stop_writer && all_is_well && same_containers "$running" || result=1
    return "$result"
}

# runtime_is_killed: kill containerd. The server starts it again, and containers continue.
runtime_is_killed() {
    local running
    running=$(containers) || return 1
    for _ in 1 2 3; do
        pkill -KILL -x containerd || { echo "containerd is gone"; return 1; }
        sleep 1
        # It starts after five seconds.
        for _ in $(seq 60); do
            pgrep -x containerd && break
            sleep 0.5
        done
    done
    all_is_well && same_containers "$running"
}

# shims_are_killed: kill what watches each container. The pods get new containers.
shims_are_killed() {
    local running
    running=$(containers) || return 1
    pkill -KILL -f containerd-shim || return 1
    for _ in $(seq 60); do
        [ "$(containers)" != "$running" ] && break
        sleep 1
    done
    all_is_well
}

# containers_are_killed: end the programs in all containers.
containers_are_killed() {
    pkill -KILL -x httpd || return 1
    sleep 2
    all_is_well
}

# server_hangs: stop the server for a while, as if the machine had slept.
server_hangs() {
    local running process
    running=$(containers) || return 1
    process=$(systemctl show --property MainPID --value kubelik.service)
    kill -STOP "$process" && sleep 45 && kill -CONT "$process" || return 1
    all_is_well && same_containers "$running"
}

# network_is_lost: take away the link of the host for a while.
network_is_lost() {
    local running link
    running=$(containers) || return 1
    # The only one with a device.
    link=$(find /sys/class/net/*/ -maxdepth 1 -name device | head -n 1 | cut -d / -f 5)
    ip link set "$link" down || return 1
    sleep 15
    admin get nodes || return 1
    ip link set "$link" up
    sleep 5
    all_is_well && same_containers "$running"
}

# disk_is_full: leave no space at all while the server writes.
disk_is_full() {
    start_writer
    sleep 1
    fallocate --length "$(df --output=avail --block-size=1 "$data_dir" | tail -n 1)" /var/filler ||
        dd if=/dev/zero of=/var/filler bs=1M status=none
    sleep 1
    dd if=/dev/zero of=/var/filler2 bs=4k status=none
    sleep 20
    df -m "$data_dir"
    # It has to answer, whatever it can store.
    admin get nodes >/dev/null || { rm -f /var/filler /var/filler2; stop_writer; return 1; }
    rm -f /var/filler /var/filler2
    for _ in $(seq 100); do
        grep -q pressure <<<"$(admin get node -o jsonpath='{.items[0].spec.taints}')" || break
        sleep 1
    done
    stop_writer && all_is_well
}

# resources: what the server needs, to compare it before and after a long time.
resources() {
    local process
    process=$(systemctl show --property MainPID --value kubelik.service)
    echo "memory $(awk '/^Rss:/ { print int($2 / 1024) }' "/proc/$process/smaps_rollup") MB," \
        "files $(find "/proc/$process/fd" | wc -l), threads $(find "/proc/$process/task" -maxdepth 1 | wc -l)," \
        "mounts $(wc -l </proc/mounts), datastore $(du -m "$data_dir/kubelik.db" | cut -f 1) MB"
}

# stays_small BEFORE AFTER: compare two outputs of resources.
stays_small() {
    local before after
    read -ra before <<<"$(tr -cd '0-9 ' <<<"$1")"
    read -ra after <<<"$(tr -cd '0-9 ' <<<"$2")"
    # Memory, files, threads, and mounts.
    [ "${after[0]}" -lt "$((before[0] * 3 / 2 + 30))" ] &&
        [ "${after[1]}" -lt "$((before[1] + 20))" ] &&
        [ "${after[2]}" -lt "$((before[2] + 20))" ] &&
        [ "${after[3]}" -lt "$((before[3] + 10))" ]
}

# soak_round NAMESPACE: use the cluster as people and programs do.
soak_round() {
    local image=registry.k8s.io/e2e-test-images/busybox:1.36.1-1
    {
        admin create namespace "$1" &&
            admin create deployment web --namespace "$1" --replicas 5 --image "$image" -- sleep 1000 &&
            admin expose deployment web --namespace "$1" --port 80 &&
            admin create job once --namespace "$1" --image "$image" -- true &&
            admin rollout status deployment/web --namespace "$1" --timeout 90s &&
            admin exec deployment/web --namespace "$1" -- true &&
            admin rollout restart deployment/web --namespace "$1" &&
            admin wait --for=condition=Complete job/once --namespace "$1" --timeout 90s &&
            admin delete namespace "$1" --timeout 120s
    } >/dev/null
}

# cluster_is_busy: create, change, and delete all the time, then look for leftovers.
cluster_is_busy() {
    local end round=0 before after
    echo "before: $(resources)"
    end=$(($(date +%s) + soak_minutes * 60))
    while [ "$(date +%s)" -lt "$end" ]; do
        round=$((round + 1))
        if ! soak_round "soak-$round"; then
            echo "round $round failed"
            admin get pods --all-namespaces
            return 1
        fi
        # The first rounds fill caches.
        [ "$round" -ne 3 ] || before=$(resources)
    done
    after=$(resources)
    printf '%s rounds\nafter 3: %s\nnow:     %s\n' "$round" "$before" "$after"
    stays_small "$before" "$after" && all_is_well
}

# only_workload_remains: everything that the pods from before had is gone.
only_workload_remains() {
    local pods found
    pods=$(admin get pods --all-namespaces --no-headers | wc -l)
    for _ in $(seq 30); do
        found=$(pgrep -fc containerd-shim)
        [ "$found" = "$pods" ] && [ "$(find "$data_dir/agent/pods" -mindepth 1 -maxdepth 1 | wc -l)" = "$pods" ] && return
        sleep 1
    done
    echo "$pods pods, $found shims"
    ls "$data_dir/agent/pods"
    return 1
}

# chaos_tests: everything until the power fails.
chaos_tests() {
    echo "# chaos"
    data_dir=/var/lib/kubelik
    install -d -m 0700 "$data_dir" "$data_dir/images"
    cp "$seed"/images/*.tar "$data_dir/images/"
    check "installation as root" /tmp/kbk/install.sh
    wait_until_ready 0
    check "the workload runs" workload_runs
    check "nothing is lost when the server is killed" server_is_killed
    check "pods continue when the runtime is killed" runtime_is_killed
    check "pods return when their shims are killed" shims_are_killed
    check "pods return when their programs are killed" containers_are_killed
    check "everything continues after a pause" server_hangs
    check "everything continues without a network" network_is_lost
    check "everything returns after the disk was full" disk_is_full
    soak_output=$(cluster_is_busy 2>&1)
    soak_result=$?
    printf '%s\n' "$soak_output" | sed 's/^/# /'
    check "the cluster can be busy for $soak_minutes minutes" test "$soak_result" = 0
    check "pods that are gone leave nothing behind" only_workload_remains
    [ "$failures" -eq 0 ] || journalctl -o cat -u kubelik.service | tail -n 60
}

# power_fails: restart the machine without any warning while the server writes.
power_fails() {
    # The results of the test itself have to survive.
    confirmed=/root/confirmed
    [ ! -e /run/confirmed ] || mv /run/confirmed "$confirmed"
    sync
    start_writer
    sleep 3
    echo b >/proc/sysrq-trigger
    sleep infinity
}

# chaos_after_reboot: what has to work after each power failure.
chaos_after_reboot() {
    local round
    round=$(($(cat /root/round) + 1))
    echo "$round" >/root/round
    sync
    confirmed=/root/confirmed
    check "nothing is lost after power failure $round" all_is_well
    echo "$failures" >/root/failures
    if [ "$round" -lt 5 ]; then
        power_fails
    fi
    check "the doctor finds no failure" kbk doctor --mode rootful
    [ "$failures" -eq 0 ] || journalctl -o cat -u kubelik.service | tail -n 60
}
