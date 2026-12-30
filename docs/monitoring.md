# Status, metrics, and logs

## Status

```sh
kbk status
```

shows whether each part of the server and each add-on works:

```text
kubelik 0.1.0 (Kubernetes 1.37.4): ok, running for 28s

COMPONENT     STATE      DETAILS
datastore     ok         4739 KiB
snapshots     ok         24, the latest is 12m old
certificates  ok         valid until 2027-12-30
updates       ok         0.2.0 is available
controllers   ok
node          ok         containerd://v2.4.4
network       ok
metrics       ok

ADD-ON        STATE      DETAILS
dns           ok
ingress       ok         changed objects: 1
storage       ok
loadBalancer  ok

Objects of add-ons that differ from their definition:
  Deployment kube-system/traefik: spec.replicas
```

The states are `ok`, `disabled`, `starting`, and `failed`. The exit code is 0 only if everything is `ok` or
`disabled`, so that scripts can wait for the server. `--json` prints the same as JSON.

`updates` shows new versions and the result of the last [upgrade](operations.md#upgrades). It is `starting` while a
new version is on trial, and `disabled` without an update source.

If the server does not run, or a part fails, [`kbk doctor`](operations.md#find-problems) says more.

The command reads the administrator credentials from the data directory. It finds the server with the same
[configuration](configuration.md) as `kbk server`, for example `sudo kbk status --mode rootful` for the
system service.

### Changed add-ons

Users can change the objects of add-ons. Changes stay until a new version of kubelik has another definition of
the same object. The status names the changed fields. Labels and annotations that somebody added do not count.

To return to the definition, delete the object. kubelik creates it again:

```sh
kubectl --namespace kube-system delete deployment traefik
```

All objects of add-ons have the label `kubelik.dev/addon` with the name of the add-on:

```sh
kubectl get all --all-namespaces --selector kubelik.dev/addon=ingress
```

An object with the same name that is not from kubelik stays as it is. The status of the add-on is `failed` then.

## Usage of nodes and Pods

`kubectl top node` and `kubectl top pod` work without another program, about 30 seconds after the start. The
same numbers control HorizontalPodAutoscalers
([ADR 0032](decisions/0032-metrics.md), [ADR 0033](decisions/0033-autoscaling.md)). Autoscalers can also use
other values, such as the length of a queue, if a server for them is installed, for example KEDA
([ADR 0049](decisions/0049-api-aggregation.md)).

## Metrics for Prometheus

The API server has metrics in the text format of Prometheus at `/metrics`:

| Metrics | Content |
| --- | --- |
| `kubelik_component_healthy` | 1 for each part of the server that works, otherwise 0 |
| `kubelik_controller_pass_duration_seconds`, `kubelik_controller_errors_total` | Work of the controllers |
| `kubelik_datastore_size_bytes`, `kubelik_datastore_revision` | Size of the database, and number of changes |
| `kubelik_datastore_snapshot_timestamp_seconds` | Time of the latest [snapshot](operations.md#snapshots) |
| `kubelik_certificate_expiration_timestamp_seconds` | When certificates expire |
| `apiserver_request_total`, `apiserver_request_duration_seconds` | Requests to the API |
| `container_cpu_usage_seconds_total`, `container_memory_working_set_bytes` | Usage of each container |
| `node_cpu_usage_seconds_total`, `node_memory_working_set_bytes` | Usage of the node |
| `process_*` | The process of the server, without containerd |

Reading them needs a permission for this path. The ClusterRole `system:monitoring` has it:

```sh
kubectl create namespace monitoring
kubectl create serviceaccount prometheus --namespace monitoring
kubectl create clusterrolebinding prometheus --clusterrole system:monitoring \
  --serviceaccount monitoring:prometheus
```

A Prometheus in the cluster then uses this configuration:

```yaml
scrape_configs:
  - job_name: kubelik
    scheme: https
    tls_config:
      ca_file: /var/run/secrets/kubernetes.io/serviceaccount/ca.crt
    authorization:
      credentials_file: /var/run/secrets/kubernetes.io/serviceaccount/token
    static_configs:
      - targets: [kubernetes.default.svc:443]
```

## Events

`kubectl get events` shows what happened to objects in the last hour. The same event again only increases its
count. If more than 10 events within 10 minutes only differ in their message, one event with the message
`(combined from similar events)` counts all others.

## Logs

The server writes its messages to standard error, which systemd keeps:

```sh
journalctl --unit kubelik            # as root
journalctl --user --unit kubelik     # as a regular user
```

`logLevel` selects how much it writes. With `"logFormat": "json"`, each message is a JSON object on its own
line, with the fields `timestamp`, `level`, `target`, and `message`, and more depending on the message. The
messages of containerd are in `agent/containerd.log` in the data directory.
