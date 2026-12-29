# ADR 0014: ConfigMaps and Secrets

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Most workloads get their settings from ConfigMaps and Secrets, as environment variables or files.
Upstream caches these objects in the kubelet and updates files with a delay of up to a minute.

## Decision

- **Reading.** The agent reads the objects from the datastore when it needs them. There is no cache.
- **Missing objects.** The container waits with the reason `CreateContainerConfigError`. A change of
  any ConfigMap or Secret makes the agent check again, so that the container starts at once when the
  missing object appears. This happens before the image is downloaded.
- **Files** are replaced together, with the same links (`..data`) as upstream, because programs that
  watch their configuration rely on them. Changes arrive within about a second. Containers can only
  read these volumes. Files of deleted objects stay until the Pod ends.
- **Sources.** `configMap`, `secret`, `downwardAPI`, and `projected` volumes with these sources.
- **Resource fields** of a container without a limit contain the resources of the node, as in upstream.
- **`subPath`** and `subPathExpr` work for all volumes. In volumes that containers can write to, they
  could replace a part of the path with a link to files of the host. There, the kernel resolves the
  path within the volume (`openat2`), and the agent mounts the result in a directory of the Pod that
  containers cannot reach. As in upstream, files of ConfigMaps and similar volumes that are mounted
  this way are not updated, and missing directories are created.

## Limitations

- **Secrets are not encrypted.** They are stored in the datastore and its snapshots, and as files of
  running Pods in `$dataDir/agent/pods/`. Only the user that runs Konex can read these directories.
  Upstream keeps the files in memory. Encryption at rest is part of Phase 8.
- `kubectl create configmap` and `kubectl create secret` send Protobuf, which is refused (ADR 0009).
  This works instead: `kubectl create secret generic NAME --from-literal=KEY=VALUE
  --dry-run=client -o yaml | kubectl apply -f -`. Note that `apply` also stores the values in an
  annotation of the object, as with upstream Kubernetes.
