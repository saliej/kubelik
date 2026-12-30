#!/usr/bin/env bash
# Runs as root inside the test VM. See run.sh.
set -uo pipefail

seed=/mnt/seed
units=/home/tester/.config/systemd/user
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
    runuser -u tester -- env -i HOME=/home/tester PATH=/home/tester/.local/bin:/tmp/kbk:/usr/local/bin:/usr/bin:/bin \
        XDG_RUNTIME_DIR="/run/user/$(id -u tester)" "$@"
}

version_matches() {
    [ "$("$@" kbk version)" = "kbk $(cat "$seed/version")" ]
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
    grep -qF 'Server Version: v1.37.4+kubelik' <<<"$version" &&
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

# The state directory of the server that the functions below use.
data_dir=/var/lib/kubelik

# admin ARGUMENTS...: use the server as its administrator.
admin() {
    kubectl --kubeconfig "$data_dir/admin.kubeconfig" --request-timeout 60s "$@"
}

# export_applies: the export of a cluster with add-ons has none of them, and the server accepts it.
export_applies() {
    kbk export --mode rootful --config /etc/kubelik/config.json >/tmp/export.yaml || return 1
    ! grep -q 'kubelik.dev/addon' /tmp/export.yaml &&
        ! grep -q '^  uid:' /tmp/export.yaml &&
        { ! grep -q '^kind:' /tmp/export.yaml || admin apply --dry-run=server -f /tmp/export.yaml >/dev/null; }
}

# status_is_ok COMMAND...: all parts of the server and all add-ons work without any other step.
status_is_ok() {
    for _ in $(seq 90); do
        "$@" kbk status >/dev/null 2>&1 && break
        sleep 1
    done
    "$@" kbk status
}

# changes_are_reported COMMAND...: the status names what a user changed in an add-on.
changes_are_reported() {
    local expected='  Deployment kube-system/coredns: spec.replicas'
    admin --namespace kube-system scale deployment/coredns --replicas 2 || return 1
    "$@" kbk status | tee /tmp/status
    admin --namespace kube-system scale deployment/coredns --replicas 1 &&
        grep -qxF "$expected" /tmp/status && ! "$@" kbk status | grep -F "$expected"
}

# charts_work: Helm installs, changes, and removes what a HelmChart describes.
charts_work() {
    local directory server result=1
    directory=$(mktemp -d)
    mkdir -p "$directory/demo/templates"
    cat >"$directory/demo/Chart.yaml" <<'CHART'
apiVersion: v2
name: demo
version: 1.2.3
appVersion: "4.5"
CHART
    cat >"$directory/demo/templates/all.yaml" <<'CHART'
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ .Release.Name }}
data:
  message: {{ .Values.message | quote }}
CHART
    tar --create --gzip --directory "$directory" --file "$directory/demo.tgz" demo
    python3 -m http.server --bind 127.0.0.1 --directory "$directory" 8099 >/dev/null 2>&1 &
    server=$!
    chart_is_managed && result=0
    kill "$server"
    rm -r "$directory"
    return "$result"
}

# chart_says TEXT: wait until the chart created a ConfigMap with this text.
chart_says() {
    for _ in $(seq 60); do
        if [ "$(admin get configmap demo --namespace charts -o 'jsonpath={.data.message}' 2>/dev/null)" = "$1" ]; then
            admin wait helmchart demo --for condition=Ready --timeout 30s
            return
        fi
        sleep 0.5
    done
    admin get helmcharts -o wide
    return 1
}

chart_is_managed() {
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: helm.kubelik.dev/v1
kind: HelmChart
metadata:
  name: demo
spec:
  chart: http://127.0.0.1:8099/demo.tgz
  targetNamespace: charts
  createNamespace: true
  values:
    message: one
MANIFEST
    chart_says one || return 1
    [[ $(admin get helmchart demo --no-headers) == *1.2.3*charts*True* ]] || return 1
    admin patch helmchart demo --type merge --patch '{"spec": {"values": {"message": "two"}}}' || return 1
    chart_says two || return 1
    admin delete helmchart demo --timeout 60s || return 1
    ! admin get configmap demo --namespace charts 2>/dev/null || return 1
    admin delete namespace charts --timeout 60s
}

# usage_is_measured: the usage of nodes and containers is known, also to an autoscaler.
usage_is_measured() {
    local size
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: apps/v1
kind: Deployment
metadata:
  name: busy
spec:
  selector:
    matchLabels:
      app: busy
  template:
    metadata:
      labels:
        app: busy
    spec:
      terminationGracePeriodSeconds: 0
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command: [sh, -c, "while :; do :; done"]
          resources:
            requests:
              cpu: 10m
            limits:
              cpu: 50m
MANIFEST
    admin autoscale deployment busy --min 1 --max 2 --cpu 50% || return 1
    for _ in $(seq 90); do
        size=$(admin get deployment busy --output 'jsonpath={.spec.replicas}')
        [ "$size" = 2 ] && break
        sleep 1
    done
    admin describe hpa busy
    admin top node && admin top pod --containers | tee /tmp/top
    admin get --raw /metrics | grep '^container_cpu_usage_seconds_total.*pod="busy' &&
        grep -Eq '^busy-.* main +[2-9][0-9]m +[0-9]+Mi' /tmp/top && [ "$size" = 2 ] &&
        admin delete hpa/busy deployment/busy --timeout 30s
}

# pods_run: start a pod and a deployment with two replicas.
pods_run() {
    admin wait --for=condition=Ready node --all --timeout 60s &&
        admin apply -f - <<'MANIFEST' &&
apiVersion: v1
kind: Pod
metadata:
  name: web
spec:
  terminationGracePeriodSeconds: 1
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "echo hello >/data/index.html; exec httpd -f -p 80 -h /data"]
      ports:
        - containerPort: 80
          hostPort: 8080
      volumeMounts:
        - name: data
          mountPath: /data
  volumes:
    - name: data
      emptyDir: {}
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: two
spec:
  replicas: 2
  selector:
    matchLabels:
      app: two
  template:
    metadata:
      labels:
        app: two
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command: [sleep, "3600"]
MANIFEST
        admin wait --for=condition=Ready pod/web --timeout 60s &&
        admin rollout status deployment/two --timeout 60s && return
    admin describe pods
    tail -n 20 "$data_dir/agent/containerd.log"
    return 1
}

# fetch ADDRESS PORT [HOST]: read the page of the test pod.
fetch() {
    timeout 5 bash -c 'exec 3<>"/dev/tcp/$1/$2" &&
        printf "GET / HTTP/1.0\r\nHost: %s\r\n\r\n" "$3" >&3 && cat <&3' fetch "$1" "$2" "${3:-$1}"
}

pod_answers() {
    local address page
    address=$(admin get pod web --output 'jsonpath={.status.podIP}') || return 1
    page=$(fetch "$address" 80) || return 1
    grep -q hello <<<"$page"
}

host_port_answers() {
    local address page
    address=$(admin get pod web --output 'jsonpath={.status.hostIP}') || return 1
    echo "host address: $address"
    page=$(fetch "$address" 8080) || return 1
    grep -q hello <<<"$page"
}

# pod_succeeds NAME COMMAND: run a shell command in a pod.
pod_succeeds() {
    admin apply -f - <<MANIFEST || return 1
apiVersion: v1
kind: Pod
metadata:
  name: $1
spec:
  restartPolicy: Never
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "($2) >/dev/termination-log 2>&1"]
      resources:
        limits:
          memory: 64Mi
      env:
        - name: HOST
          valueFrom:
            fieldRef:
              fieldPath: status.hostIP
MANIFEST
    if ! admin wait --for='jsonpath={.status.phase}=Succeeded' "pod/$1" --timeout 30s; then
        admin get pod "$1" --output 'jsonpath={.status}'
        return 1
    fi
    admin delete pod "$1" --timeout 30s
}

# configuration_works: start a pod before the objects that it needs, and change one while it runs.
configuration_works() {
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: v1
kind: Pod
metadata:
  name: configured
spec:
  restartPolicy: Never
  securityContext:
    runAsUser: 1000
    fsGroup: 2000
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command:
        - sh
        - -c
        - |
          {
            [ "$MODE $PASSWORD $(cat /login/password)" = "fast hunter2 hunter2" ] || exit 1
            ! touch /app/new 2>/dev/null || exit 1
            touch /part/new && [ -e /memory/parts/fast/new ] || exit 1
            [ "$(df -k /memory | awk 'END {print $2}')" = 1024 ] || exit 1
            until [ "$(cat /app/app.conf)" = new ]; do sleep 0.1; done
            cat /one/app.conf
          } >/dev/termination-log 2>&1
      envFrom:
        - configMapRef:
            name: app
      env:
        - name: PASSWORD
          valueFrom:
            secretKeyRef:
              name: login
              key: password
      volumeMounts:
        - name: app
          mountPath: /app
        - name: app
          mountPath: /one/app.conf
          subPath: app.conf
        - name: login
          mountPath: /login
        - name: memory
          mountPath: /memory
        - name: memory
          mountPath: /part
          subPathExpr: parts/$(MODE)
  volumes:
    - name: app
      configMap:
        name: app
    - name: login
      secret:
        secretName: login
        defaultMode: 0400
    - name: memory
      emptyDir:
        medium: Memory
        sizeLimit: 1Mi
MANIFEST
    local state='jsonpath={.status.containerStatuses[0].state'
    admin wait --for="$state.waiting.reason}=CreateContainerConfigError" pod/configured \
        --timeout 20s &&
        admin apply -f - <<'MANIFEST' &&
apiVersion: v1
kind: ConfigMap
metadata:
  name: app
data:
  MODE: fast
  app.conf: old
---
apiVersion: v1
kind: Secret
metadata:
  name: login
stringData:
  password: hunter2
MANIFEST
        admin wait --for=condition=Ready pod/configured --timeout 20s &&
        admin patch configmap app --type merge --patch '{"data": {"app.conf": "new"}}' &&
        admin wait --for='jsonpath={.status.phase}=Succeeded' pod/configured --timeout 20s &&
        # Files with a subPath keep their contents.
        [ "$(admin get pod configured --output "$state.terminated.message}")" = old ] &&
        admin delete pod/configured configmap/app secret/login --timeout 30s && return
    admin get pod configured --output 'jsonpath={.status}'
    return 1
}

# sessions_work: use the test pod with logs, exec, and port-forward.
sessions_work() {
    local code=0 page forward
    [ "$(echo hello | admin exec -i web -- cat)" = hello ] || return 1
    admin exec web -- sh -c 'echo to-the-log >/proc/1/fd/1; exit 7' || code=$?
    [ "$code" -eq 7 ] || return 1
    [ "$(admin logs web --tail 1)" = to-the-log ] || return 1
    # Following the logs must not delay the end of the server, which the callers restart next.
    admin logs --follow web >/dev/null 2>&1 &
    timeout 10 kubectl --kubeconfig "$data_dir/admin.kubeconfig" port-forward pod/web 18080:80 &
    forward=$!
    for _ in $(seq 50); do
        page=$(fetch 127.0.0.1 18080 2>/dev/null) && break
        sleep 0.1
    done
    kill "$forward"
    grep -q hello <<<"$page"
}

# restarts_quickly COMMAND...: check that open requests do not delay a restart.
restarts_quickly() {
    local start=$SECONDS
    "$@" && echo "$((SECONDS - start)) s" && [ $((SECONDS - start)) -lt 8 ]
}

# probes_work: a pod becomes ready, breaks, and is restarted.
probes_work() {
    local restarts='jsonpath={.status.containerStatuses[0].restartCount}'
    admin apply -f - <<'MANIFEST' &&
apiVersion: v1
kind: Pod
metadata:
  name: probed
spec:
  terminationGracePeriodSeconds: 0
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "mkdir /www; exec httpd -f -p 80 -h /www"]
      readinessProbe:
        periodSeconds: 1
        failureThreshold: 1
        httpGet:
          path: /ready
          port: 80
      livenessProbe:
        periodSeconds: 1
        failureThreshold: 1
        exec:
          command: [test, "!", -e, /www/broken]
MANIFEST
        ! admin wait --for=condition=Ready pod/probed --timeout 3s &&
        admin exec probed -- touch /www/ready &&
        admin wait --for=condition=Ready pod/probed --timeout 10s &&
        admin exec probed -- touch /www/broken &&
        admin wait --for="$restarts=1" pod/probed --timeout 20s &&
        admin wait --for=condition=Ready=false pod/probed --timeout 10s &&
        admin delete pod probed --timeout 30s && return
    admin describe pod probed
    return 1
}

# https_probes_work: use the API server, which only listens on the host, as the target.
https_probes_work() {
    admin apply -f - <<'MANIFEST' &&
apiVersion: v1
kind: Pod
metadata:
  name: https
spec:
  terminationGracePeriodSeconds: 0
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sleep, "3600"]
      readinessProbe:
        periodSeconds: 1
        httpGet:
          scheme: HTTPS
          host: 127.0.0.1
          port: 6443
          path: /livez
MANIFEST
        admin wait --for=condition=Ready pod/https --timeout 10s &&
        admin delete pod https --timeout 30s && return
    admin describe pod https
    return 1
}

# private_images_work REGISTRY: pull from a registry that needs a password, which is wrong at first.
# The image has no program, so that the container fails after the download.
private_images_work() {
    local reason='jsonpath={.status.containerStatuses[0].state.waiting.reason}'
    local config login password
    admin apply -f - <<MANIFEST || return 1
apiVersion: v1
kind: Pod
metadata:
  name: private
spec:
  terminationGracePeriodSeconds: 0
  imagePullSecrets:
    - name: registry
  containers:
    - name: main
      image: $1/private:1
MANIFEST
    admin wait --for="$reason=ErrImagePull" pod/private --timeout 20s || return 1
    for password in wrong right; do
        login=$(printf 'me:%s' "$password" | base64)
        config="{\"auths\": {\"$1\": {\"auth\": \"$login\"}}}"
        admin apply -f - <<MANIFEST || return 1
apiVersion: v1
kind: Secret
metadata:
  name: registry
type: kubernetes.io/dockerconfigjson
data:
  .dockerconfigjson: $(printf '%s' "$config" | base64 --wrap 0)
MANIFEST
        [ "$password" = right ] || sleep 1
    done
    # With the usual delay this would take longer.
    admin wait --for="$reason=RunContainerError" pod/private --timeout 5s &&
        grep -q 'Successfully pulled' <<<"$(admin get events)" &&
        admin delete pod/private secret/registry --timeout 30s && return
    admin describe pod private
    return 1
}

# jobs_work: run an indexed Job whose Pods fail once, and a CronJob.
jobs_work() {
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: batch/v1
kind: Job
metadata:
  name: work
spec:
  completions: 3
  parallelism: 3
  completionMode: Indexed
  template:
    spec:
      restartPolicy: OnFailure
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command:
            - sh
            - -c
            - |
              [ "$(hostname)" = "work-$JOB_COMPLETION_INDEX" ] || exit 1
              [ -f /tries/1 ] || { touch /tries/1; exit 1; }
          volumeMounts:
            - name: tries
              mountPath: /tries
      volumes:
        - name: tries
          emptyDir: {}
---
apiVersion: batch/v1
kind: CronJob
metadata:
  name: tick
spec:
  schedule: "* * * * *"
  timeZone: Europe/Berlin
  jobTemplate:
    spec:
      template:
        spec:
          restartPolicy: Never
          containers:
            - name: main
              image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
              command: ["true"]
MANIFEST
    admin wait --for=condition=Complete job/work --timeout 60s &&
        [ "$(admin get job work --output 'jsonpath={.status.completedIndexes}')" = 0-2 ] &&
        # Go to the end of the minute instead of waiting for it.
        date --set "@$(($(date +%s) / 60 * 60 + 58))" &&
        admin wait --for='jsonpath={.status.lastSuccessfulTime}' cronjob/tick --timeout 20s &&
        admin delete job/work cronjob/tick --timeout 30s &&
        admin wait --for=delete pod --selector job-name --timeout 30s && return
    admin get jobs,cronjobs,pods --output wide
    admin describe jobs
    return 1
}

# sets_work: update a StatefulSet and a DaemonSet, and return to the first version.
sets_work() {
    local set template='
  selector: {matchLabels: {app: numbered}}
  template:
    metadata: {labels: {app: numbered}}
    spec:
      terminationGracePeriodSeconds: 0
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command: [sleep, "1000"]'
    admin apply -f - <<MANIFEST || return 1
apiVersion: apps/v1
kind: StatefulSet
metadata: {name: numbered}
spec:
  replicas: 2
  serviceName: numbered$template
---
apiVersion: apps/v1
kind: DaemonSet
metadata: {name: everywhere}
spec:${template//numbered/everywhere}
MANIFEST
    for set in statefulset/numbered daemonset/everywhere; do
        admin rollout status "$set" --timeout 30s &&
            admin set env "$set" VERSION=2 &&
            admin rollout status "$set" --timeout 30s &&
            [ "$(admin exec "$set" -- printenv VERSION)" = 2 ] &&
            admin rollout undo "$set" &&
            admin rollout status "$set" --timeout 30s &&
            ! admin exec "$set" -- printenv VERSION || return 1
    done
    [ "$(admin exec numbered-1 -- hostname)" = numbered-1 ] &&
        admin delete statefulset/numbered daemonset/everywhere --timeout 30s &&
        admin wait --for=delete pod --selector 'app in (numbered, everywhere)' --timeout 30s
}

# keeper_runs: start a StatefulSet with a claim for the default class, and wait for it.
keeper_runs() {
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: apps/v1
kind: StatefulSet
metadata: {name: keeper}
spec:
  serviceName: keeper
  selector: {matchLabels: {app: keeper}}
  template:
    metadata: {labels: {app: keeper}}
    spec:
      terminationGracePeriodSeconds: 0
      securityContext: {runAsUser: 1000, fsGroup: 2000}
      containers:
        - name: main
          image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
          command: [sleep, "1000"]
          volumeMounts: [{name: data, mountPath: /data}]
  volumeClaimTemplates:
    - metadata: {name: data}
      spec: {accessModes: [ReadWriteOnce], resources: {requests: {storage: 1Mi}}}
MANIFEST
    admin rollout status statefulset/keeper --timeout 30s
}

# keep_file: write a file to the volume that only the user of the container can read.
keep_file() {
    admin exec keeper-0 -- sh -c 'umask 077; mkdir /data/private; echo kept >/data/private/file;
        dd if=/dev/zero of=/data/big bs=1M count=2 2>/dev/null; stat -c %g /data/private' |
        grep 2000
}

file_is_kept() { [ "$(admin exec keeper-0 -- cat /data/private/file)" = kept ]; }

# volumes_work: check that files survive their Pod, and that the claim shows their size.
volumes_work() {
    keeper_runs && keep_file && admin delete pod keeper-0 --timeout 30s && keeper_runs &&
        file_is_kept || return 1
    for _ in $(seq 60); do
        # The two megabytes of the file, and a few directories.
        admin get pvc data-keeper-0 -o jsonpath='{.metadata.annotations}' |
            grep '"kubelik.dev/used":"20[0-9][0-9]Ki"' &&
            admin get events | grep VolumeOverCapacity && return
        sleep 0.5
    done
    admin get pvc,events
    return 1
}

# volume_can_be_copied: follow the steps for a backup in the documentation.
volume_can_be_copied() {
    admin exec keeper-0 -- tar -C /data -cf - private >/tmp/backup.tar &&
        admin exec keeper-0 -- rm -r /data/private &&
        admin exec -i keeper-0 -- tar -C /data -xf - </tmp/backup.tar &&
        file_is_kept && rm /tmp/backup.tar
}

# volumes_disappear: check the volume from before a restart, and delete its claim.
volumes_disappear() {
    file_is_kept && [ -n "$(ls "$data_dir/storage")" ] &&
        admin delete statefulset/keeper pvc/data-keeper-0 --timeout 30s || return 1
    for _ in $(seq 50); do
        [ -z "$(ls "$data_dir/storage")" ] && [ -z "$(admin get pv -o name)" ] && return
        sleep 0.2
    done
    admin get pv
    ls -l "$data_dir/storage"
    return 1
}

# debugging_works: attach a container for debugging to a Pod whose image lacks the tools, and use a
# RuntimeClass, a dry run, and commands of kubectl that send Protobuf.
debugging_works() {
    local image=registry.k8s.io/e2e-test-images/busybox:1.36.1-1
    local state='jsonpath={.status.ephemeralContainerStatuses[0].state.terminated.exitCode}'
    admin create -f - <<<'{apiVersion: node.k8s.io/v1, kind: RuntimeClass, metadata: {name: plain},
        handler: runc}' &&
        admin create namespace debugging &&
        admin create -f - <<<"{apiVersion: v1, kind: Pod, metadata: {name: quiet, namespace: debugging},
            spec: {runtimeClassName: plain, terminationGracePeriodSeconds: 0,
            containers: [{name: main, image: '$image', command: [sleep, '1000']}]}}" &&
        admin wait pod/quiet --namespace debugging --for=condition=Ready --timeout 30s &&
        admin debug pod/quiet --namespace debugging --image "$image" --target main --container tools \
            --attach=false -- sh -c 'ps | grep "[s]leep 1000" && exit 3' &&
        admin wait pod/quiet --namespace debugging --for="$state=3" --timeout 20s &&
        admin logs pod/quiet --namespace debugging --container tools | grep 'sleep 1000' &&
        admin delete namespace debugging --dry-run=server &&
        admin get namespace debugging --output 'jsonpath={.status.phase}' | grep Active &&
        admin delete namespace debugging --timeout 60s &&
        admin delete runtimeclass plain && return
    admin get pods --namespace debugging --output yaml
    return 1
}

# services_work: check that a Service lists the ready Pods of the Deployment `two`.
services_work() {
    local ports='jsonpath={.items[0].ports[0].port} {.items[0].endpoints[*].conditions.ready}'
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: v1
kind: Service
metadata:
  name: two
spec:
  type: NodePort
  selector:
    app: two
  ports:
    - port: 80
      targetPort: 8080
MANIFEST
    sleep 1
    [ "$(admin get endpointslices --selector kubernetes.io/service-name=two \
        --output "$ports")" = "8080 true true" ] &&
        admin get service two --output wide &&
        admin get service two | grep -E '10\.43\.[0-9.]+ .* 80:3[0-9]{4}/TCP' &&
        admin delete service two --timeout 10s && return
    admin get services,endpoints,endpointslices --output yaml
    return 1
}

# service_answers ADDRESS PORT: read the page of the test pod through a Service.
service_answers() {
    local page
    # The load balancer and the rules follow a moment after the Service.
    for _ in $(seq 30); do
        page=$(fetch "$1" "$2" 2>/dev/null)
        grep -q hello <<<"$page" && return
        sleep 0.1
    done
    echo "no answer at $1:$2"
    return 1
}

# services_lead_to_pods: connect through a Service in all possible ways.
services_lead_to_pods() {
    local address node
    admin label pod web app=web --overwrite
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: v1
kind: Service
metadata:
  name: page
spec:
  type: LoadBalancer
  selector:
    app: web
  ports:
    - port: 8090
      targetPort: 80
      nodePort: 30090
---
apiVersion: v1
kind: Service
metadata:
  name: nobody
spec:
  selector:
    app: nobody
  ports:
    - port: 80
MANIFEST
    node=$(admin get pod web --output 'jsonpath={.status.hostIP}')
    service_answers "$node" 30090 && service_answers 127.0.0.1 30090 &&
        service_answers "$node" 8090 &&
        [ "$(admin get service page --output \
            'jsonpath={.status.loadBalancer.ingress[0].ip}')" = "$node" ] &&
        # In rootless mode, the network of Services is not on the host.
        if [ "$data_dir" = /var/lib/kubelik ]; then
            address=$(admin get service page --output 'jsonpath={.spec.clusterIP}')
            service_answers "$address" 8090
        fi &&
        pod_succeeds through-service \
            "wget -T 5 -O - http://\$PAGE_SERVICE_HOST:8090 && wget -T 5 -O - http://\$HOST:30090" &&
        pod_succeeds to-api \
            "nc -w 2 \$KUBERNETES_SERVICE_HOST \$KUBERNETES_SERVICE_PORT </dev/null" &&
        pod_succeeds to-nobody \
            "wget -T 5 -O - http://\$NOBODY_SERVICE_HOST 2>&1 | grep refused" &&
        return
    admin get services,endpointslices,events --output wide
    return 1
}

# names_resolve: look up names in a pod. The VM has no other DNS server.
names_resolve() {
    admin --namespace kube-system rollout status deployment/coredns --timeout 60s &&
        pod_succeeds lookup "wget -T 5 -O - http://page:8090 &&
            wget -T 5 -O - http://page.default.svc.cluster.local:8090 &&
            nslookup kubernetes.default.svc.cluster.local | grep 10.43.0.1" && return
    admin --namespace kube-system describe pods
    admin --namespace kube-system logs deployment/coredns
    return 1
}

# host_port_is_shared: use one port at two addresses of the host, for two Pods.
host_port_is_shared() {
    local node address name
    node=$(admin get pod web --output 'jsonpath={.status.hostIP}') || return 1
    for address in 127.0.0.1 "$node"; do
        name=at-${address//./-}
        admin apply -f - <<MANIFEST || return 1
apiVersion: v1
kind: Pod
metadata:
  name: $name
spec:
  terminationGracePeriodSeconds: 0
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "mkdir /www; hostname >/www/index.html; exec httpd -f -p 80 -h /www"]
      ports:
        - containerPort: 80
          hostPort: 8070
          hostIP: $address
      readinessProbe:
        periodSeconds: 1
        httpGet:
          port: 80
MANIFEST
        admin wait --for=condition=Ready "pod/$name" --timeout 30s || return 1
    done
    for address in 127.0.0.1 "$node"; do
        name=at-${address//./-}
        fetch "$address" 8070 | grep "$name" && admin delete pod "$name" || return 1
    done
}

# names_resolve_during_update: replace the Pod of the DNS server while a pod looks up names.
names_resolve_during_update() {
    local lookups
    admin exec web -- sh -c 'for _ in $(seq 60); do
        nslookup kubernetes.default.svc.cluster.local >/dev/null || exit 1
        sleep 0.1
    done' &
    lookups=$!
    admin --namespace kube-system rollout restart deployment/coredns &&
        admin --namespace kube-system rollout status deployment/coredns --timeout 60s &&
        wait "$lookups"
}

# rules_return NFT: wait until the server notices that other software removed its rules.
rules_return() {
    for _ in $(seq 70); do
        "$1" list table ip kubelik >/dev/null 2>&1 && return
        sleep 1
    done
    return 1
}

# node_has_address ADDRESS: wait until the node and its load balancer show this address, and connect.
node_has_address() {
    for _ in $(seq 20); do
        [ "$(admin get nodes --output 'jsonpath={.items[0].status.addresses[0].address}')" = "$1" ] &&
            admin wait --for="jsonpath={.status.loadBalancer.ingress[0].ip}=$1" service/page \
                --timeout 10s && service_answers "$1" 8090 && return
        sleep 1
    done
    admin get nodes --output "jsonpath={.items[0].status.addresses}"
    return 1
}

# address_changes: act as if the host had joined another network, and then returned.
address_changes() {
    local previous result=0
    previous=$(admin get pod web --output 'jsonpath={.status.hostIP}') || return 1
    # The agent asks for the route to this address, which is reserved for documentation.
    ip address add 198.51.100.7/32 dev lo &&
        ip route add local 192.0.2.1 dev lo src 198.51.100.7 &&
        node_has_address 198.51.100.7 || result=1
    ip route delete local 192.0.2.1 dev lo
    ip address delete 198.51.100.7/32 dev lo
    node_has_address "$previous" && return "$result"
}

# ingress_works PORT: publish the page of the test pod under a name, at this port of the node.
ingress_works() {
    local node page
    admin --namespace kube-system rollout status deployment/traefik --timeout 60s &&
        admin apply -f - <<'MANIFEST' || return 1
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: page
spec:
  rules:
    - host: page.test
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: page
                port:
                  number: 8090
MANIFEST
    node=$(admin get pod web --output 'jsonpath={.status.hostIP}')
    admin wait --for="jsonpath={.status.loadBalancer.ingress[0].ip}=$node" ingress/page \
        --timeout 30s || return 1
    for _ in $(seq 100); do
        page=$(fetch "$node" "$1" page.test 2>/dev/null)
        grep -q hello <<<"$page" && break
        sleep 0.1
    done
    grep -q hello <<<"$page" && fetch "$node" "$1" other.test | grep '404 Not Found' &&
        admin delete ingress page && return
    admin --namespace kube-system describe pods
    admin --namespace kube-system logs deployment/traefik
    return 1
}

# policies_work: isolate the test pod except from itself, and then allow all clients of its namespace.
policies_work() {
    local request='wget -T 2 -O - http://page.default.svc.cluster.local:8090'
    admin apply -f - <<'MANIFEST' &&
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: page
spec:
  podSelector:
    matchLabels:
      app: web
  ingress:
    - from:
        - podSelector:
            matchLabels:
              app: web
MANIFEST
        pod_succeeds stranger "! $request" &&
        admin exec web -- sh -c "$request" >/dev/null &&
        admin patch networkpolicy page --type merge \
            --patch '{"spec": {"ingress": [{"from": [{"podSelector": {}}]}]}}' &&
        pod_succeeds friend "$request" &&
        admin delete networkpolicy page
}

# addons_can_be_disabled CONFIG COMMAND...: disable all add-ons with a new configuration file, and
# restart the server with the command.
addons_can_be_disabled() {
    echo '{"addons": {"dns": false, "ingress": false}}' >"$1"
    shift
    "$@" && wait_until_ready 0 &&
        admin --namespace kube-system wait --for=delete deployment/coredns service/kube-dns \
            deployment/traefik service/traefik --timeout 60s &&
        admin --namespace kube-system wait --for=delete pod --all --timeout 90s
}

# services_continue: check the Service from before a restart, and delete it.
services_continue() {
    service_answers 127.0.0.1 30090 &&
        admin delete service page nobody --timeout 10s &&
        sleep 1 &&
        ! fetch 127.0.0.1 30090
}

# tokens_work: check that a token in a Pod proves the identity of the Pod.
tokens_work() {
    local directory=/var/run/secrets/kubernetes.io/serviceaccount token review
    token=$(admin exec web -- cat "$directory/token") || return 1
    admin exec web -- cat "$directory/ca.crt" | cmp - /var/lib/kubelik/pki/ca.crt || return 1
    review=$(printf '{"apiVersion": "%s", "kind": "TokenReview", "spec": {"token": "%s"}}' \
        authentication.k8s.io/v1 "$token" |
        admin create --raw /apis/authentication.k8s.io/v1/tokenreviews -f -) || return 1
    echo "$review" | grep '"username":"system:serviceaccount:default:default"' &&
        admin create token default --duration 10m >/dev/null &&
        ! admin create token missing
}

# roles_work: check that a role gives a ServiceAccount exactly its permissions.
roles_work() {
    local bot="--as=system:serviceaccount:default:bot"
    admin apply -f - <<'MANIFEST' || return 1
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: reader
rules:
  - apiGroups: [""]
    resources: [pods]
    verbs: [get, list]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: bot
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: reader
subjects:
  - kind: ServiceAccount
    name: bot
    namespace: default
MANIFEST
    admin get pods "$bot" &&
        admin auth can-i list pods "$bot" &&
        ! admin auth can-i delete pods "$bot" &&
        ! admin exec web "$bot" -- true &&
        ! admin get secrets "$bot" &&
        admin delete role/reader rolebinding/bot &&
        ! admin get pods "$bot"
}

# extensions_work: add a type with a rule for its values, and a policy.
extensions_work() {
    admin apply -f - <<'MANIFEST' &&
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: boats.example.com
spec:
  group: example.com
  scope: Namespaced
  names: {kind: Boat, plural: boats, singular: boat, shortNames: [bo]}
  versions:
    - name: v1
      served: true
      storage: true
      subresources: {status: {}, scale: {specReplicasPath: .spec.crew, statusReplicasPath: .status.crew}}
      additionalPrinterColumns: [{name: Crew, type: integer, jsonPath: .spec.crew}]
      schema:
        openAPIV3Schema:
          type: object
          properties:
            spec:
              type: object
              properties: {crew: {type: integer, default: 2}, seats: {type: integer}}
              x-kubernetes-validations: [{rule: self.crew <= self.seats, message: too few seats}]
            status:
              type: object
              properties: {crew: {type: integer}}
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata:
  name: boats
spec:
  matchConstraints:
    resourceRules:
      - {apiGroups: [example.com], apiVersions: [v1], operations: [CREATE], resources: [boats]}
  validations: [{expression: object.metadata.name != 'titanic', message: not this one}]
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata:
  name: boats
spec:
  policyName: boats
  validationActions: [Deny]
MANIFEST
        admin wait --for=condition=Established crd/boats.example.com --timeout 10s || return 1
    sleep 1
    boat small 4 && admin scale boat small --replicas 3 &&
        [ "$(admin get bo small --no-headers | awk '{print $2}')" = 3 ] &&
        refused 'too few seats' boat full 1 &&
        refused 'not this one' boat titanic 9 &&
        admin explain boat.spec.seats &&
        admin delete crd/boats.example.com validatingadmissionpolicy/boats \
            validatingadmissionpolicybinding/boats --timeout 30s &&
        ! admin get boats
}

# boat NAME SEATS: create an object of the type from extensions_work.
boat() {
    admin create -f - <<<"{apiVersion: example.com/v1, kind: Boat, metadata: {name: $1}, spec: {seats: $2}}"
}

# refused TEXT COMMAND...: check that a command fails with the text.
refused() {
    local text=$1 output
    shift
    output=$("$@" 2>&1) && return 1
    printf '%s\n' "$output"
    grep -qF "$text" <<<"$output"
}

# secrets_are_encrypted: check that the files of the datastore do not contain the value of a Secret.
secrets_are_encrypted() {
    local value=correct-horse-battery-staple encoded
    encoded=$(printf %s "$value" | base64)
    admin create secret generic hidden --from-literal "word=$value" &&
        admin create configmap visible --from-literal "word=visible-$value" &&
        [ "$(admin get secret hidden --output 'jsonpath={.data.word}')" = "$encoded" ] || return 1
    # The second search shows that the first one looks at the right files.
    ! grep -F "$encoded" "$data_dir"/kubelik.db* &&
        grep -F "visible-$value" "$data_dir"/kubelik.db* &&
        admin delete secret/hidden configmap/visible
}

# pod_security_works: check that a namespace with limits refuses Pods with privileges.
pod_security_works() {
    local image=registry.k8s.io/e2e-test-images/busybox:1.36.1-1
    admin create namespace guarded &&
        admin label namespace guarded pod-security.kubernetes.io/enforce=baseline &&
        refused 'violates PodSecurity "baseline:latest"' \
            admin run bad --namespace guarded --image "$image" --privileged &&
        admin run good --namespace guarded --image "$image" -- sleep 1000 &&
        admin delete namespace guarded --timeout 60s
}

# profiles_work: run a Pod with a profile that forbids to create directories, and one whose profile
# is missing.
profiles_work() {
    local image=registry.k8s.io/e2e-test-images/busybox:1.36.1-1 name
    install -d "$data_dir/agent/seccomp"
    echo '{"defaultAction": "SCMP_ACT_ALLOW", "syscalls":
        [{"names": ["mkdir", "mkdirat"], "action": "SCMP_ACT_ERRNO"}]}' \
        >"$data_dir/agent/seccomp/no-mkdir.json"
    chown -R --reference "$data_dir" "$data_dir/agent/seccomp"
    for name in no-mkdir missing; do
        admin create -f - <<<"{apiVersion: v1, kind: Pod, metadata: {name: $name}, spec: {
            restartPolicy: Never, containers: [{name: main, image: '$image',
            securityContext: {seccompProfile: {type: Localhost, localhostProfile: $name.json}},
            command: [sh, -c, 'touch /file && ! mkdir /directory && grep Seccomp:.*2 /proc/self/status']}]}}" ||
            return 1
    done
    admin wait pod/no-mkdir --for=jsonpath='{.status.phase}'=Succeeded --timeout 30s &&
        admin wait pod/missing --timeout 30s \
            --for=jsonpath='{.status.containerStatuses[0].state.waiting.reason}'=CreateContainerError &&
        admin delete pod no-mkdir missing --timeout 30s && return
    admin describe pod no-mkdir missing
    return 1
}

# changes_are_audited: check that the audit log has a change with its user, but no contents.
changes_are_audited() {
    local log=$data_dir/audit/audit.log event
    admin create secret generic noted --from-literal word=do-not-write-this &&
        admin get secret noted &&
        admin delete secret noted || return 1
    sleep 1
    event=$(grep '"name":"noted"' "$log" | grep '"verb":"delete"') && printf '%s\n' "$event" &&
        grep -F '"username":"kubelik-admin"' <<<"$event" &&
        ! grep '"name":"noted".*"verb":"get"\|"verb":"get".*"name":"noted"' "$log" &&
        ! grep -F "$(printf %s do-not-write-this | base64)" "$log" &&
        [ "$(stat --format %a "$log")" = 600 ]
}

# priorities_work: check that an important Pod replaces another one if the node is full.
priorities_work() {
    local class pod
    for class in low:1 high:1000; do
        pod=${class%:*}
        admin apply -f - <<MANIFEST || return 1
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata:
  name: $pod
value: ${class#*:}
---
apiVersion: v1
kind: Pod
metadata:
  name: $pod
spec:
  priorityClassName: $pod
  terminationGracePeriodSeconds: 1
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sleep, "1000"]
      resources:
        requests:
          cpu: 1500m
MANIFEST
        admin wait --for=condition=Ready "pod/$pod" --timeout 30s && continue
        admin describe nodes
        admin get pods --all-namespaces --output wide
        admin get pod "$pod" --output yaml
        admin get events --all-namespaces | tail -n 20
        journalctl --unit kubelik.service --output cat | tail -n 20
        return 1
    done
    ! admin get pod low &&
        admin get events | grep Preempted &&
        admin delete pod/high priorityclass/low priorityclass/high --timeout 30s
}

# recording_pods_run DIRECTORY: start pods, one of which records there how its container ends.
recording_pods_run() {
    admin wait --for=condition=Ready node --all --timeout 60s || return 1
    admin apply -f - <<MANIFEST || return 1
apiVersion: v1
kind: Pod
metadata:
  name: steady
spec:
  volumes:
    - name: out
      hostPath:
        path: $1
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command:
        - sh
        - -c
        - |
          trap 'sleep 1; echo end >>/out/log; exit 0' TERM
          echo start >>/out/log
          while :; do sleep 0.1; done
      volumeMounts:
        - name: out
          mountPath: /out
      lifecycle:
        preStop:
          exec:
            command: [sh, -c, echo hook >>/out/log]
---
apiVersion: v1
kind: Pod
metadata:
  name: once
spec:
  restartPolicy: Never
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "trap 'exit 0' TERM; while :; do sleep 0.1; done"]
MANIFEST
    admin wait --for=condition=Ready pod/steady pod/once --timeout 30s
}

# recorded_pods_return DIRECTORY: check how the pods ended, and that the right one runs again.
recorded_pods_return() {
    local log
    for _ in $(seq 300); do
        log=$(paste -s -d ' ' "$1/log")
        [ "$log" = "start hook end start" ] && break
        sleep 0.1
    done
    echo "log: $log"
    admin get pods --output wide
    [ "$log" = "start hook end start" ] &&
        admin wait --for=condition=Ready pod/steady --timeout 30s &&
        [ "$(admin get pod once --output 'jsonpath={.status.phase} {.status.reason}')" = \
            "Failed Terminated" ] && return
    admin get pods --output yaml
    journalctl --no-pager -o short-monotonic | grep -i 'kbk\|kubelik\|kubepods' | tail -n 40
    return 1
}

containers() {
    admin get pods --output \
        'jsonpath={range .items[*]}{.status.containerStatuses[0].containerID}{"\n"}{end}'
}

# same_containers EXPECTED: check that the same containers are still ready.
same_containers() {
    local current
    admin wait --for=condition=Ready node --all --timeout 60s || return 1
    current=$(containers) || return 1
    printf 'before:\n%s\nnow:\n%s\n' "$1" "$current"
    [ -n "$1" ] && [ "$1" = "$current" ] &&
        admin wait --for=condition=Ready pod --all --timeout 5s
}

# server_returns: wait until the restarted server and its node are ready.
server_returns() {
    wait_until_ready 0 | grep ' s' && status_is_ok env KBK_MODE=rootful
}

# backup_restores: change something after a backup, and return to the backup.
backup_restores() {
    local result=1
    admin create configmap before && kbk backup --mode rootful /root/backup.tar &&
        [ "$(stat -c %a /root/backup.tar)" = 600 ] &&
        admin create configmap after && ! kbk restore --mode rootful /root/backup.tar &&
        systemctl stop kubelik.service && kbk restore --mode rootful /root/backup.tar &&
        systemctl start kubelik.service && server_returns &&
        admin get configmap before && ! admin get configmap after && result=0
    rm -f /root/backup.tar
    return "$result"
}

# changes_survive: kill the server while it stores many objects. Each one that kubectl reported must
# still exist.
changes_survive() {
    local round number names=()
    for round in 1 2 3; do
        (
            for number in $(seq 1000); do
                admin create configmap "crash-$round-$number" >/dev/null 2>&1 || exit
                echo "crash-$round-$number"
            done
        ) >/tmp/created &
        sleep 2
        systemctl kill --kill-whom main --signal KILL kubelik.service
        wait $!
        mapfile -t -O "${#names[@]}" names </tmp/created
        # The unit restarts it after five seconds.
        for _ in $(seq 100); do
            admin get --raw /readyz >/dev/null 2>&1 && break
            sleep 0.2
        done
    done
    echo "${#names[@]} objects"
    [ "${#names[@]}" -gt 10 ] || return 1
    admin get configmaps -o name >/tmp/found
    for number in "${names[@]}"; do
        grep -qx "configmap/$number" /tmp/found || { echo "$number is lost"; return 1; }
    done
    admin delete configmap "${names[@]}" --timeout 60s >/dev/null
    systemctl reset-failed kubelik.service
    server_returns
}

# damage_is_repaired: overwrite the database, and return to the state of a snapshot.
damage_is_repaired() {
    local count=0 database=/var/lib/kubelik/kubelik.db
    admin create configmap marker || return 1
    # Until the next snapshot that contains the marker.
    touch /tmp/marker
    for _ in $(seq 140); do
        count=$(find /var/lib/kubelik/snapshots -name '2*.db' -newer /tmp/marker | wc -l)
        [ "$count" -gt 0 ] && break
        sleep 1
    done
    ls -l /var/lib/kubelik/snapshots
    [ "$count" -gt 0 ] || return 1
    systemctl stop kubelik.service
    dd if=/dev/urandom of="$database" bs=4096 seek=1 conv=notrunc \
        count=$(($(stat -c %s "$database") / 4096 - 1)) 2>/dev/null
    systemctl start kubelik.service && server_returns | grep 'continued with the snapshot' &&
        admin get configmap marker && ls "$database".replaced-*
}

# certificates_are_renewed: let the time jump to shortly before the certificates end, and back.
certificates_are_renewed() {
    local before now result=1
    before=$(md5sum <"$data_dir/pki/apiserver.crt")
    date --set '+340 days'
    for _ in $(seq 60); do
        now=$(md5sum <"$data_dir/pki/apiserver.crt")
        [ "$now" != "$before" ] && break
        sleep 0.5
    done
    sleep 1
    [ "$now" != "$before" ] && admin get nodes && pod_answers && result=0
    date --set '-340 days'
    # The new ones are not valid yet at this time.
    before=$now
    for _ in $(seq 60); do
        now=$(md5sum <"$data_dir/pki/apiserver.crt")
        [ "$now" != "$before" ] && break
        sleep 0.5
    done
    sleep 1
    [ "$now" != "$before" ] && admin get nodes && return "$result"
}

# installed COMMAND...: the installed program, and not the one that these tests came with.
installed() {
    /usr/local/bin/kbk "$@" --mode rootful --config /etc/kubelik/config.json
}

# runs VERSION: this version is installed, and the server uses it.
runs() {
    [ "$("$binary" version)" = "kbk $1" ] || return 1
    for _ in $(seq 60); do
        admin get node -o jsonpath='{.items[0].status.nodeInfo.kubeletVersion}{"\n"}' |
            grep -F "kubelik" | grep -F "$1" && return
        sleep 1
    done
    return 1
}

# phase_is PHASE: wait until the last upgrade is there.
phase_is() {
    for _ in $(seq 90); do
        grep -q "\"phase\": \"$1\"" "$data_dir/upgrade.json" && return
        sleep 1
    done
    cat "$data_dir/upgrade.json"
    return 1
}

# upgrade_works: install a newer version, and keep the containers.
upgrade_works() {
    installed upgrade && runs 9.0.0 && phase_is confirmed && admin create configmap after-upgrade &&
        ! installed upgrade "$updates/9.0.0/kbk-9.0.0-linux-amd64.tar.gz" &&
        installed upgrade | grep 'is the latest version' && status_is_ok env KBK_MODE=rootful
}

rollback_works() {
    installed rollback && runs "$(cat "$seed/version")" && admin get configmap after-upgrade &&
        admin delete configmap after-upgrade && ! installed rollback &&
        status_is_ok env KBK_MODE=rootful | grep 'returned from 9.0.0'
}

# publish_broken SERVER: create a release whose program is a script. SERVER is what it does as server.
publish_broken() {
    local directory
    directory=$(mktemp -d)
    mkdir "$directory/kbk-9.9.0"
    cat >"$directory/kbk-9.9.0/kbk" <<SCRIPT
#!/bin/sh
case "\$1" in
version) sed 's/"9.0.0"/"9.9.0"/' /tmp/release.json ;;
config) ;;
*) $1 ;;
esac
SCRIPT
    chmod +x "$directory/kbk-9.9.0/kbk"
    tar -czf "$directory/broken.tar.gz" -C "$directory" kbk-9.9.0
    python3 "$seed/publish.py" "$updates" 9.9.0 "$directory/broken.tar.gz"
    rm -r "$directory"
}

# broken_upgrade_ends: a version that does not start leads back to the present one.
broken_upgrade_ends() {
    publish_broken 'echo broken >&2; exit 1' && ! installed upgrade && runs "$(cat "$seed/version")" &&
        phase_is reverted && grep 'it ended 3 times' "$data_dir/upgrade.json" &&
        test ! -e /usr/local/bin/kbk.previous && status_is_ok env KBK_MODE=rootful
}

# unhealthy_upgrade_ends: a version that is not healthy in time leads back to the present one.
unhealthy_upgrade_ends() {
    ! installed upgrade --health-timeout 1 "$updates/9.0.0/kbk-9.0.0-linux-amd64.tar.gz" &&
        runs "$(cat "$seed/version")" && phase_is reverted &&
        grep 'after 1 seconds' "$data_dir/upgrade.json" && status_is_ok env KBK_MODE=rootful
}

# interrupt_upgrade ARCHIVE: kill kbk upgrade as soon as the new program is in its place.
interrupt_upgrade() {
    local process is_started=0
    # Not with the function "installed": then the process would be a shell, and the program would survive it.
    /usr/local/bin/kbk upgrade "$1" --mode rootful --config /etc/kubelik/config.json \
        >/tmp/upgrade.log 2>&1 &
    process=$!
    for _ in $(seq 1200); do
        grep -q '"phase": "trial"' "$data_dir/upgrade.json" && [ ! -e /usr/local/bin/kbk.next ] &&
            is_started=1 && break
        sleep 0.05
    done
    [ "$(readlink "/proc/$process/exe")" != "$(readlink -f "$BASH")" ] || return 1
    kill -9 "$process"
    # Otherwise the state is from an earlier upgrade.
    [ "$is_started" = 1 ] || { cat /tmp/upgrade.log; return 1; }
    # The service restarts later, for example because the machine was turned off.
    systemctl reset-failed kubelik.service
    systemctl restart --no-block kubelik.service
}

# interrupted_upgrades_end: without kbk upgrade, the service itself decides.
interrupted_upgrades_end() {
    interrupt_upgrade "$updates/9.9.0/kbk-9.9.0-linux-amd64.tar.gz" && phase_is reverted &&
        runs "$(cat "$seed/version")" && status_is_ok env KBK_MODE=rootful &&
        interrupt_upgrade "$updates/9.0.0/kbk-9.0.0-linux-amd64.tar.gz" && phase_is confirmed &&
        runs 9.0.0 && installed rollback && status_is_ok env KBK_MODE=rootful
}

# refuses TEXT ARGUMENT...: an upgrade fails for this reason.
refuses() {
    local text=$1 output
    shift
    output=$(installed upgrade "$@" 2>&1) && return 1
    grep -F "$text" <<<"$output" || { echo "$output"; return 1; }
}

# unsigned_files_are_refused: a changed archive or signature never becomes a program.
unsigned_files_are_refused() {
    local copy=/tmp/changed name=kbk-9.0.0-linux-amd64.tar.gz
    cp -R "$updates/9.0.0" "$copy" && echo x >>"$copy/$name" &&
        refuses 'differs from its checksum' "$copy/$name" &&
        refuses 'differs from its checksum' --allow-unsigned "$copy/$name" &&
        (cd "$copy" && sha256sum "$name" >SHA256SUMS) && refuses 'cannot verify' "$copy/$name" &&
        rm "$copy/SHA256SUMS.minisig" && refuses 'must be next to' "$copy/$name" &&
        test ! -e /usr/local/bin/kbk.next && rm -r "$copy"
}

# automatic_upgrade_works: the server installs a version by itself.
automatic_upgrade_works() {
    for _ in $(seq 100); do
        [ "$("$binary" version)" = "kbk 9.0.0" ] && break
        sleep 1
    done
    phase_is confirmed && runs 9.0.0 && status_is_ok as_tester
}

rootless_rollback_works() {
    as_tester "$binary" rollback && runs "$(cat "$seed/version")" && status_is_ok as_tester
}

# writer NAME SIZE LIMIT: run a pod that writes megabytes to a volume with a limit.
writer() {
    admin apply -f - <<MANIFEST
apiVersion: v1
kind: Pod
metadata:
  name: $1
spec:
  terminationGracePeriodSeconds: 0
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sh, -c, "dd if=/dev/zero of=/data/big bs=1M count=$2; sleep 1000"]
      volumeMounts: [{name: data, mountPath: /data}]
  volumes:
    - name: data
      emptyDir: {sizeLimit: $3}
MANIFEST
}

# is_evicted NAME: wait until the node ended a pod, and removed its files.
is_evicted() {
    admin wait --for=jsonpath='{.status.reason}'=Evicted "pod/$1" --timeout 100s || return 1
    admin get pod "$1" -o jsonpath='{.status.message}{"\n"}'
    for _ in $(seq 50); do
        [ -e "$data_dir/agent/pods/$(admin get pod "$1" -o jsonpath='{.metadata.uid}')" ] || break
        sleep 0.2
    done
    ! find "$data_dir/agent/pods" -name big | grep . && admin delete pod "$1" --timeout 30s
}

large_pods_end() { writer large 20 10Mi && is_evicted large; }

# full_disk_is_cleaned: fill the disk with a pod and other files.
full_disk_is_cleaned() {
    local free images result=1
    images=("$data_dir"/runtime/*/bin/ctr --address /run/kubelik/containerd.sock --namespace k8s.io images ls)
    "${images[@]}" -q | grep private || return 1
    writer greedy 200 1Gi && admin wait --for=condition=Ready pod/greedy --timeout 30s || return 1
    sleep 5
    free=$(df --output=avail --block-size=1M "$data_dir" | tail -n 1)
    df -m "$data_dir"
    # Less than five percent remain.
    fallocate --length "$((free - 60))M" /var/filler
    if is_evicted greedy; then
        # Nothing else can start until there is space again.
        admin get node -o jsonpath='{.items[0].spec.taints}' | grep disk-pressure &&
            ! "${images[@]}" -q | grep private && result=0
    fi
    df -m "$data_dir"
    rm /var/filler
    for _ in $(seq 100); do
        grep -q pressure <<<"$(admin get node -o jsonpath='{.items[0].spec.taints}')" ||
            return "$result"
        sleep 1
    done
    return 1
}

# bundle_is_safe: look for a password and a key in a bundle.
bundle_is_safe() {
    local directory
    directory=$(mktemp -d)
    admin create secret generic password --from-literal a=hunter2 &&
        admin create service clusterip password --clusterip None &&
        admin annotate service password example.com/copy=hunter2 &&
        kbk debug --mode rootful "$directory" && tar -xzf "$directory"/*.tar.gz -C "$directory" &&
        rm "$directory"/*.tar.gz && find "$directory" -type f -size +1k >/tmp/files &&
        grep objects/pods.json /tmp/files && grep logs/kubelik.log /tmp/files &&
        ! grep -rlE "hunter2|$(printf hunter2 | base64)|PRIVATE KEY" "$directory" &&
        rm -r "$directory" && admin delete service/password secret/password
}

leftovers_are_found() {
    local found
    found=$(/tmp/kbk/uninstall.sh --verify) && return 1
    printf '%s\n' "$found"
    for item in 'a mount at' 'the process' 'network address' 'firewall table' kubelik.service; do
        grep -q "$item" <<<"$found" || return 1
    done
}

pods_are_deleted() {
    admin delete deployment/two pod/web --timeout 60s &&
        admin wait --for=delete pod --all --timeout 60s
}

# nothing_remains: look for what deleted pods can leave behind.
nothing_remains() {
    local found
    found=$(
        pgrep -a containerd-shim
        grep -E 'kubelik.*(shm|rootfs)|cni-' /proc/mounts
        find "$data_dir/agent/pods" -mindepth 1
        find /run/kubelik/addresses /run/user/*/kubelik/addresses -name '10.*' 2>/dev/null
        find /sys/fs/cgroup -regex '.*/\(kubepods.*-\)?pod[0-9a-f][^/]*' -type d
    )
    printf '%s\n' "$found"
    [ -z "$found" ]
}

# wait_until_ready START: print the seconds since START when the node is ready.
wait_until_ready() {
    for _ in $(seq 1200); do
        if grep -q ' Ready ' <<<"$(admin get nodes 2>/dev/null)"; then
            awk -v "start=$1" -v "end=$(date +%s.%N)" 'BEGIN { printf "%.1f s\n", end - start }'
            return
        fi
        sleep 0.05
    done
    echo "not ready"
}

# memory: print the memory of the processes that run without any pod.
memory() {
    local process name
    for name in kbk containerd slirp4netns; do
        for process in $(pgrep -x "$name"); do
            awk -v "name=$name" '/^Rss:/ { rss = $2 } /^Pss:/ { pss = $2 }
                END { printf "%s %.0f MB (proportional %.0f MB); ", name, rss / 1024, pss / 1024 }' \
                "/proc/$process/smaps_rollup"
        done
    done
    echo
}

# host_is_clean: look for everything that kubelik can create on a host.
host_is_clean() {
    local found
    found=$(
        pgrep -af 'containerd|slirp4netns|/kbk'
        grep -E 'kubelik|cni-' /proc/mounts
        find /var/lib/kubelik /var/lib/cni /run/kubelik /run/containerd /run/user/*/kubelik \
            /usr/local/bin/kbk /home/tester/.local /etc/systemd/system/kubelik.service \
            "$units/kubelik.service" /run/netns -maxdepth 2 2>/dev/null
        find /etc/systemd/system -name 'kubepods*'
        find /sys/fs/cgroup -name '*kubepods*' -o -name '*kubelik*'
        diff <(echo "$interfaces") <(ls /sys/class/net)
        "$nft" list tables
        ip address show dev lo | grep 10.43
        grep -v 0 /proc/sys/net/ipv4/conf/all/route_localnet
    )
    printf '%s\n' "$found"
    [ -z "$found" ]
}

port_is_closed() { ! (exec 3<>/dev/tcp/127.0.0.1/6443) 2>/dev/null; }

# confined_pod_runs: check that containers have the AppArmor profile of the runtime.
confined_pod_runs() {
    pod_succeeds confined 'grep cri-containerd.*enforce /proc/self/attr/current'
}

# profile_is_missing: check that the doctor explains why Pods cannot run, and add the profile from the
# documentation.
profile_is_missing() {
    as_tester kbk doctor | grep 'AppArmor blocks user namespaces' &&
        sed -n '/^abi <abi/,/^}/p' "$seed/installation.md" >/etc/apparmor.d/kbk &&
        apparmor_parser --replace /etc/apparmor.d/kbk
}

# pods_use_everything: the most important abilities of Pods, which need different parts of the host.
pods_use_everything() {
    check "pods run" pods_run
    check "a pod answers at its host port" host_port_answers
    check "memory limits work" pod_succeeds limits "grep 67108864 /sys/fs/cgroup/memory.max"
    check "a pod can connect to the host" pod_succeeds client "wget -T 5 -O - http://\$HOST:8080"
    check "pods use ConfigMaps and Secrets" configuration_works
    check "containers use seccomp profiles" profiles_work
    check "files survive their Pod" volumes_work
    check "Services list their Pods" services_work
    check "Services lead to their Pods" services_lead_to_pods
    check "Pods find Services by name" names_resolve
    check "Ingresses lead to Services" ingress_works "$1"
    check "NetworkPolicies protect Pods" policies_work
    check "logs, exec, and port-forward work" sessions_work
}

# other_system NAME: a short test for distributions that differ in security and in their programs.
other_system() {
    echo "# rootless on $1"
    data_dir=/home/tester/.local/share/kubelik
    check "user manager starts with lingering" loginctl enable-linger tester
    sleep 2
    as_tester mkdir -p "$data_dir/images"
    install -o tester -m 0644 "$seed"/images/*.tar "$data_dir/images/"
    if ls "$seed"/*.deb >/dev/null 2>&1; then
        check "uidmap can be installed" dpkg --install "$seed"/*.deb
    fi
    check "installation as a user" as_tester /tmp/kbk/install.sh
    if [ "$1" = ubuntu ]; then
        check "the doctor finds the missing profile" profile_is_missing
        check "user unit restarts with the profile" as_tester systemctl --user restart kubelik.service
    fi
    wait_until_ready 0
    pods_use_everything 10080
    check "the status is ok" status_is_ok as_tester
    check "the doctor finds no failure" as_tester kbk doctor
    check "uninstallation as a user" as_tester /tmp/kbk/uninstall.sh --yes --delete-volumes
    check "no leftovers are found" as_tester /tmp/kbk/uninstall.sh --verify

    echo "# rootful on $1"
    data_dir=/var/lib/kubelik
    install -d -m 0700 "$data_dir" "$data_dir/images"
    cp "$seed"/images/*.tar "$data_dir/images/"
    check "installation as root" /tmp/kbk/install.sh
    wait_until_ready 0
    pods_use_everything 80
    [ "$1" != ubuntu ] || check "containers have an AppArmor profile" confined_pod_runs
    check "the status is ok" status_is_ok env KBK_MODE=rootful
    check "the doctor finds no failure" kbk doctor --mode rootful
    if [ "$failures" -gt 0 ]; then
        journalctl -o cat -u kubelik.service | tail -n 40
        journalctl -o cat _TRANSPORT=audit _TRANSPORT=kernel | grep -i 'denied' | tail -n 20
    fi
    check "uninstallation as root" /tmp/kbk/uninstall.sh --yes --delete-volumes
    check "no leftovers are found" /tmp/kbk/uninstall.sh --verify
}

# continue_after_reboot: run this script again whenever the machine starts.
continue_after_reboot() {
    echo "$failures" >/root/failures
    cp "$0" /root/guest.sh
    cat >/etc/systemd/system/kubelik-test.service <<'UNIT'
[Unit]
After=kubelik.service
SuccessAction=poweroff
FailureAction=poweroff

[Service]
Type=oneshot
ExecStart=/bin/bash /root/guest.sh after-reboot
StandardOutput=file:/dev/ttyS1
StandardError=inherit

[Install]
WantedBy=multi-user.target
UNIT
    systemctl --quiet enable kubelik-test.service
    # The commands for the first boot must not run again.
    touch /etc/cloud/cloud-init.disabled
}

# benchmark_tests: how fast a new installation is.
benchmark_tests() {
    echo "# benchmark"
    install -d -m 0700 "$data_dir" "$data_dir/images"
    cp "$seed"/images/*.tar "$data_dir/images/"
    check "installation as root" /tmp/kbk/install.sh
    wait_until_ready 0
    check "the status is ok" status_is_ok env KBK_MODE=rootful
    # The first start unpacks the runtime, whose pages then count as memory of the program.
    systemctl restart kubelik.service
    wait_until_ready 0
    check "the status is ok after a restart" status_is_ok env KBK_MODE=rootful
    sleep 10
    echo "baseline: memory: $(memory)"
    python3 -B "$seed/benchmark.py" "$data_dir" 127.0.0.1:6443 || failures=$((failures + 1))
    sleep 10
    echo "baseline: memory afterwards: $(memory)"
    check "the server and the runtime need less than 350 MB" memory_is_small
    [ "$failures" -eq 0 ] || journalctl -o cat -u kubelik.service | tail -n 40
}

memory_is_small() {
    local text
    text=$(memory)
    echo "$text"
    awk '{ for (i = 1; i < NF; i++) if ($i ~ /^(kbk|containerd|slirp4netns)$/) sum += $(i + 1) }
        END { exit !(sum > 0 && sum < 350) }' <<<"$text"
}

# finish: report the result and end the test.
finish() {
    if [ "$failures" -eq 0 ]; then
        echo "RESULT: pass"
    else
        echo "RESULT: $failures failed"
    fi
    exit
}

if [ "${1:-}" = after-reboot ]; then
    failures=$(cat /root/failures)
    mountpoint --quiet "$seed" || mount -o ro /dev/disk/by-label/cidata "$seed"
    if [ "$(cat "$seed/tests")" = chaos ]; then
        # shellcheck source=tests/vm/chaos.sh
        . "$seed/chaos.sh"
        chaos_after_reboot
        finish
    fi
    check "pods end in order when the machine shuts down, and return" recorded_pods_return /root/out
    finish
fi

mkdir /tmp/kbk
tar -xzf "$seed/kbk.tar.gz" -C /tmp/kbk --strip-components 1
install -m 0755 "$seed/kubectl" /usr/local/bin/
PATH=/tmp/kbk:$PATH
system=$(cat "$seed/system")
if [ "$system" != debian ]; then
    other_system "$system"
    finish
fi

case $(cat "$seed/tests") in
    benchmark)
        benchmark_tests
        finish
        ;;
    chaos)
        # shellcheck source=tests/vm/chaos.sh
        . "$seed/chaos.sh"
        chaos_tests
        echo 0 >/root/round
        continue_after_reboot
        power_fails
        ;;
esac

echo "# host"
check "cgroup v2 is in use" test -f /sys/fs/cgroup/cgroup.controllers
check "unprivileged user namespaces work" as_tester unshare --user --map-root-user true

echo "# rootful"
check "kbk reports its version" version_matches env
check "rootful defaults" shows rootful /var/lib/kubelik kbk config show --mode rootful
check "rootless defaults" shows rootless /home/tester/.local/share/kubelik as_tester kbk config show
check "config commands create no state" \
    test ! -e /var/lib/kubelik -a ! -e /home/tester/.local/share/kubelik

# The example configuration sets rootless mode, which the system unit must override.
install -D -m 0644 /tmp/kbk/config.example.json /etc/kubelik/config.json
install -d -m 0700 /var/lib/kubelik /var/lib/kubelik/images
cp "$seed"/images/*.tar /var/lib/kubelik/images/
interfaces=$(ls /sys/class/net)
start=$(date +%s.%N)
check "installation as root" /tmp/kbk/install.sh
echo "baseline: installation until the node is ready: $(wait_until_ready "$start")"
check "system unit is valid" systemd-analyze verify /etc/systemd/system/kubelik.service
check "system unit runs" systemctl is-active kubelik.service
check "system unit starts with the host" systemctl is-enabled kubelik.service
check "kubectl can use the rootful server" api_works /var/lib/kubelik env
systemctl stop kubelik.service
start=$(date +%s.%N)
systemctl start kubelik.service
echo "baseline: start until the node is ready: $(wait_until_ready "$start")"
sleep 5
echo "baseline: memory: $(memory)"
start=$(date +%s.%N)
check "pods run" pods_run
echo "baseline: three pods: $(wait_until_ready "$start")"
check "the status is ok after the installation" status_is_ok env KBK_MODE=rootful
check "a pod answers at its address" pod_answers
check "the host has no nftables" bash -c '! command -v nft'
check "a pod answers at its host port" host_port_answers
check "pods share a host port at different addresses" host_port_is_shared
check "memory limits work" pod_succeeds limits "grep 67108864 /sys/fs/cgroup/memory.max"
check "a pod can connect to the host" pod_succeeds client "wget -T 5 -O - http://\$HOST:8080"
check "pods use ConfigMaps and Secrets" configuration_works
# Other checks use the time until the rules return.
for nft in /var/lib/kubelik/runtime/*/bin/nft; do
    "$nft" delete table ip kubelik
done
check "probes work" probes_work
check "HTTPS probes work" https_probes_work
python3 "$seed/registry.py" 5000 right >/dev/null 2>&1 &
check "pods use image pull secrets" private_images_work localhost:5000
kill $!
check "Jobs and CronJobs work" jobs_work
check "StatefulSets and DaemonSets work" sets_work
check "files survive their Pod" volumes_work
check "volumes can be copied" volume_can_be_copied
check "Services list their Pods" services_work
check "removed firewall rules return" rules_return "$nft"
check "Services lead to their Pods" services_lead_to_pods
check "Pods find Services by name" names_resolve
check "names resolve during an update of the DNS server" names_resolve_during_update
check "the status shows changes of add-ons" changes_are_reported env KBK_MODE=rootful
check "usage is measured and leads to more Pods" usage_is_measured
check "charts are installed" charts_work
check "Services follow the address of the host" address_changes
check "Ingresses lead to Services" ingress_works 80
check "NetworkPolicies protect Pods" policies_work
check "tokens identify Pods" tokens_work
check "roles limit access" roles_work
check "containers for debugging work" debugging_works
check "important Pods replace others" priorities_work
check "types and policies can be added" extensions_work
check "Secrets are encrypted in the datastore" secrets_are_encrypted
check "namespaces can limit the privileges of Pods" pod_security_works
check "containers use seccomp profiles" profiles_work
check "logs, exec, and port-forward work" sessions_work
running=$(containers)
check "system unit restarts" restarts_quickly systemctl restart kubelik.service
check "kubectl can use the restarted server" api_works /var/lib/kubelik env
check "containers continue after a restart" same_containers "$running"
check "a pod still answers at its address" pod_answers
check "Services continue after a restart" services_continue
check "volumes disappear with their claim" volumes_disappear
check "pods can be deleted" pods_are_deleted
check "add-ons can be disabled" addons_can_be_disabled /etc/kubelik/config.json \
    systemctl restart kubelik.service
check "deleted pods leave nothing behind" nothing_remains
check "a regular user cannot read the rootful state" \
    bash -c '! runuser -u tester -- ls /var/lib/kubelik'
check "system unit stops" systemctl stop kubelik.service
check "the server stopped cleanly" \
    test "$(systemctl show --property Result --value kubelik.service)" = success
check "the port is closed" port_is_closed
# The unit also reads YAML, and two files would leave the choice open.
printf 'api:\n  port: 0\n' >/etc/kubelik/config.yaml
check "system unit rejects two configuration files" \
    bash -c '! systemctl start kubelik.service && journalctl -u kubelik.service -o cat | grep "keep one"'
systemctl stop kubelik.service
systemctl reset-failed kubelik.service
rm /etc/kubelik/config.json
check "system unit rejects an invalid configuration" \
    bash -c '! systemctl start kubelik.service && journalctl -u kubelik.service -o cat | grep "api.port: must be at least 1"'
systemctl stop kubelik.service
rm /etc/kubelik/config.yaml

echo "# uninstall as root"
updates=/srv/updates
key=$(python3 "$seed/publish.py" "$updates" 9.0.0 "$seed/kbk-9.0.0-linux-amd64.tar.gz")
cat >/etc/kubelik/config.json <<CONFIG
{
  "auditLog": "changes",
  "datastore": {"snapshotIntervalMinutes": 1},
  "updates": {"source": "$updates", "publicKey": "$key"}
}
CONFIG
binary=/usr/local/bin/kbk
# The checks started the unit more often than its limit allows.
systemctl reset-failed kubelik.service
systemctl start kubelik.service || journalctl --no-pager -u kubelik.service -o cat -n 20
check "pods run again" pods_run
check "a volume is in use" eval "keeper_runs && keep_file"
running=$(containers)
check "changes are in the audit log" changes_are_audited
check "a backup brings back the state" backup_restores
check "acknowledged changes survive the end of the server" changes_survive
check "containers continue after a crash" same_containers "$running"
check "a damaged datastore returns to a snapshot" damage_is_repaired
check "containers continue after damage" same_containers "$running"
check "certificates are renewed while everything runs" certificates_are_renewed
check "containers continue with new certificates" same_containers "$running"
check "changed releases are refused" unsigned_files_are_refused
check "an upgrade works" upgrade_works
"$binary" version --json >/tmp/release.json
check "a rollback works" rollback_works
check "a new version that does not start is replaced" broken_upgrade_ends
check "a new version that does not become healthy is replaced" unhealthy_upgrade_ends
check "interrupted upgrades end" interrupted_upgrades_end
check "containers continue with other versions" same_containers "$running"
rm -r "$updates/9.9.0"
echo 9.0.0 >"$updates/channels/stable"
check "a pod that uses too much disk space ends" large_pods_end
check "a full disk ends the pod that filled it" full_disk_is_cleaned
check "the other containers continue" same_containers "$running"
check "the doctor finds no failure" kbk doctor --mode rootful --config /etc/kubelik/config.json
check "an export of the cluster applies" export_applies
check "a bundle for debugging contains no secrets" bundle_is_safe
check "leftovers are found before uninstalling" leftovers_are_found
check "uninstalling needs a confirmation" bash -c '! /tmp/kbk/uninstall.sh'
check "reset refuses while the server runs" bash -c '! kbk reset --yes --mode rootful'
# The host has no program of its own to inspect its firewall.
nft=/tmp/nft
cp /var/lib/kubelik/runtime/*/bin/nft "$nft"
check "uninstallation as root" /tmp/kbk/uninstall.sh --yes
check "volumes stay after uninstalling" \
    grep -r kept /var/lib/kubelik/storage --include file
check "no leftovers are found after uninstalling" /tmp/kbk/uninstall.sh --verify
rm -r /var/lib/kubelik/images /var/lib/kubelik/storage && rmdir /var/lib/kubelik
check "nothing remains after uninstalling" host_is_clean

echo "# rootless"
check "kbk reports its version" version_matches as_tester
check "user manager starts with lingering" loginctl enable-linger tester
for _ in $(seq 50); do
    as_tester systemctl --user show-environment >/dev/null 2>&1 && break
    sleep 0.1
done
check "installation as a user" as_tester /tmp/kbk/install.sh
check "user unit is valid" as_tester systemd-analyze --user verify "$units/kubelik.service"
check "user unit runs" as_tester systemctl --user is-active kubelik.service
check "kubectl can use the rootless server" api_works /home/tester/.local/share/kubelik as_tester
check "pods can be managed in the rootless server" \
    pods_work /home/tester/.local/share/kubelik as_tester
check "user unit stops" as_tester systemctl --user stop kubelik.service
check "the port is closed" port_is_closed

echo "# rootless with uidmap"
data_dir=/home/tester/.local/share/kubelik
node_explains_problem() {
    as_tester systemctl --user start kubelik.service
    for _ in $(seq 50); do
        admin describe node | grep 'newuidmap is not installed' && return
        sleep 0.1
    done
    admin describe node
    return 1
}
check "the node explains why it cannot run pods" node_explains_problem
check "uidmap can be installed" dpkg --install "$seed"/*.deb
as_tester mkdir -p "$data_dir/images"
install -o tester -m 0644 "$seed"/images/*.tar "$data_dir/images/"
check "user unit restarts" as_tester systemctl --user restart kubelik.service
wait_until_ready 0 >/dev/null
sleep 5
echo "baseline: rootless memory: $(memory)"
check "rootless pods run" pods_run
check "the status is ok in rootless mode" status_is_ok as_tester
check "a rootless pod answers at its host port" host_port_answers
check "rootless pods share a host port at different addresses" host_port_is_shared
check "memory limits work in rootless pods" \
    pod_succeeds limits "grep 67108864 /sys/fs/cgroup/memory.max"
check "a rootless pod can connect to the host" \
    pod_succeeds client "wget -T 5 -O - http://\$HOST:8080"
check "rootless pods use ConfigMaps and Secrets" configuration_works
check "probes work in rootless pods" probes_work
check "files survive their rootless Pod" volumes_work
check "volumes of rootless Pods can be copied" volume_can_be_copied
check "Services lead to rootless pods" services_lead_to_pods
check "rootless Pods find Services by name" names_resolve
check "usage of rootless pods is measured" usage_is_measured
check "charts are installed in rootless mode" charts_work
check "Services of rootless pods follow the address of the host" address_changes
check "Ingresses lead to Services of rootless pods" ingress_works 10080
check "NetworkPolicies protect rootless Pods" policies_work
check "types and policies can be added in rootless mode" extensions_work
check "namespaces can limit the privileges of rootless Pods" pod_security_works
check "rootless containers use seccomp profiles" profiles_work
check "logs, exec, and port-forward work in rootless pods" sessions_work
running=$(containers)
check "user unit restarts with pods" restarts_quickly as_tester systemctl --user restart kubelik.service
check "rootless containers continue after a restart" same_containers "$running"
check "a rootless pod still answers at its host port" host_port_answers
check "Services of rootless pods continue after a restart" services_continue
check "volumes of rootless Pods disappear with their claim" volumes_disappear
as_tester mkdir -p /home/tester/.config/kubelik
echo "{\"updates\": {\"source\": \"$updates\", \"publicKey\": \"$key\", \"automatic\": true}}" |
    as_tester tee /home/tester/.config/kubelik/config.json >/dev/null
binary=/home/tester/.local/bin/kbk
running=$(containers)
as_tester systemctl --user restart kubelik.service
check "an automatic upgrade works in rootless mode" automatic_upgrade_works
check "rootless containers continue with another version" same_containers "$running"
rm /home/tester/.config/kubelik/config.json
check "a rollback works in rootless mode" rootless_rollback_works
check "rootless pods can be deleted" pods_are_deleted
check "the host port is closed" bash -c '! (exec 3<>/dev/tcp/127.0.0.1/8080) 2>/dev/null'
check "add-ons can be disabled in rootless mode" \
    addons_can_be_disabled /home/tester/.config/kubelik/config.json \
    as_tester systemctl --user restart kubelik.service
check "deleted rootless pods leave nothing behind" nothing_remains
rm /home/tester/.config/kubelik/config.json
as_tester mkdir /home/tester/out
check "rootless pods can record their end" recording_pods_run /home/tester/out
check "the user session ends and starts" systemctl restart "user@$(id -u tester).service"
check "rootless pods end in order with the session, and return" \
    recorded_pods_return /home/tester/out
rm -r /home/tester/out
check "a rootless volume is in use" eval "keeper_runs && keep_file"
check "uninstallation as a user" as_tester /tmp/kbk/uninstall.sh --yes --delete-volumes
check "volumes are gone if this is wanted" test ! -e "$data_dir/storage"
check "no leftovers are found in rootless mode" as_tester /tmp/kbk/uninstall.sh --verify
as_tester rm -r "$data_dir"
as_tester rmdir /home/tester/.local/share /home/tester/.local/bin /home/tester/.local
check "nothing remains after uninstalling as a user" host_is_clean
if [ "$failures" -gt 0 ]; then
    journalctl -o cat _UID="$(id -u tester)" | tail -n 40
    ls -la "$data_dir/agent"
fi

echo "# reboot"
data_dir=/var/lib/kubelik
install -d -m 0700 "$data_dir" "$data_dir/images"
cp "$seed"/images/*.tar "$data_dir/images/"
mkdir /root/out
check "installation as root again" /tmp/kbk/install.sh
check "pods can record their end" recording_pods_run /root/out
continue_after_reboot
systemctl reboot
sleep infinity
