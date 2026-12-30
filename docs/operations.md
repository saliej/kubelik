# Operations

`kbk` finds the server with the same [configuration](configuration.md) as the service. For a system
installation, add `sudo` and `--mode rootful` to the commands here, and
`--config /etc/kubelik/config.json` if you changed the port or the data directory.

## Find problems

```sh
kbk doctor
```

checks the machine, the files of kubelik, and the server, and says what to do. It also works when the server
does not start. The exit code is 1 if something fails, and 0 if there are only warnings. `--json` prints the
same as JSON. [`kbk status`](monitoring.md) only looks at the running server.

To ask somebody else for help, collect everything that explains a problem in one file:

```sh
kbk debug
```

The archive has logs, API objects, the configuration, and facts about the machine. Secrets, ConfigMaps, and
keys are left out. In other objects, `[hidden]` replaces variables of containers, headers of HTTP requests,
values of charts, attributes of volumes, users and queries in URLs, arguments of commands, and most annotations. The archive still
contains names, addresses, messages of events, and the output of the server and the add-ons, so look at
it before you share it.

## Snapshots

The server saves all API objects every 60 minutes in `snapshots` in the data directory, and keeps the last
24 copies. The settings `datastore.snapshotIntervalMinutes` and `datastore.snapshotRetention` change this.

If the database is damaged or missing when the server starts, the server continues with the latest snapshot
that works. If it finds the damage while it runs, it stops, and systemd starts it again. Changes since the
snapshot are lost:

- Containers of Pods that the snapshot does not know are removed.
- Files of newer PersistentVolumes stay in `storage`, but no claim leads to them.

The log and `kbk status` say which snapshot was used. The damaged files stay as
`kubelik.db.replaced-NUMBER`, for the last three times.

## Audit log

With the setting `auditLog`, the server writes who sent which request to `audit/audit.log` in the data
directory: `changes` for requests that change something or are not allowed, or `all`. Each line is an event in
the format of Kubernetes. Contents of objects are never part of it. A full file becomes `audit.log.1`, and the
last four of them stay.

```sh
jq -r 'select(.objectRef.resource == "secrets") | [.stageTimestamp, .user.username, .verb, .objectRef.name] | @tsv' audit.log
```

## Who can control the machine

As in every Kubernetes, **whoever can create Pods can control the node**, unless you limit what Pods can do. A Pod can
use files of the host, be privileged, or use the network of the host, where NetworkPolicies have no effect. The role
`edit` is enough for this. With a rootless installation, such a Pod gets no further than the user who runs kubelik.

If others create Pods, limit the namespace that they use:

```sh
kubectl label namespace team pod-security.kubernetes.io/enforce=baseline
```

The level `baseline` refuses all of these, and `restricted` also refuses Pods that run as root. The roles `edit` and
`admin` cannot change the labels of a namespace.

## Keys of Secrets

Secrets are encrypted in the database and in snapshots. The keys are in `pki/secrets.key` in the data directory.
Without this file, nobody can read the Secrets, and the server does not start. [Backups](#backup-and-restore)
contain it. If somebody could have copied the keys, stop the server and run `kbk cert rotate --all`. This
replaces all keys and certificates, so that earlier kubeconfigs stop working.

## Backup and restore

Snapshots are on the same disk. For another place, save the state of the cluster in one file:

```sh
kbk backup /mnt/other-disk          # a new file in this directory
ssh server kbk backup - >kubelik.tar  # or through the network
```

The server can run meanwhile. The file contains all API objects, **including Secrets, and the private keys** of
the cluster. Whoever has it controls the cluster, so keep it as safe as a password. It does not contain
images, or [files of volumes](storage.md#backup).

To return to a backup, on the same or on another machine:

```sh
systemctl --user stop kubelik
kbk restore kubelik.tar
systemctl --user start kubelik
```

This needs free space for two copies of the database. The previous state stays in the data directory, and
`kbk restore` prints where. A file from `snapshots` works
as well, and leaves certificates and keys as they are. It needs the keys of the cluster that made it.

On another machine, the node keeps its earlier name, because Pods and volumes belong to it. Copy the files of
volumes to the same place in the new data directory before you start the server. The path of the data
directory must be the same as well, because PersistentVolumes contain it.

## Export

A backup is a clone: the same cluster, with its keys, its node, and its history. To set up a new cluster with the
same workloads instead, export the objects that people made:

```sh
kbk export >cluster.yaml            # or --json
kubectl apply -f cluster.yaml       # in the other cluster
```

The file has no status, uids, versions, or other fields that the server fills in. It leaves out what every
cluster makes for itself: add-ons, default RBAC and namespaces, Events, objects that a controller made (such
as the ReplicaSets and Pods of a Deployment, or the Endpoints of a Service with a selector), and the releases
of [Helm charts](helm.md), which the HelmChart objects in the file install again. PersistentVolumes that a
provisioner made are left out, and their claims get new ones. Data of volumes is not in the file.

Secrets are left out, and `kbk export` names them. `kbk export --secrets` includes them, in plain text, so keep
that file safe. Tokens of ServiceAccounts are not in it: the new cluster writes new ones.

Webhooks and admission policies come last, after the workloads that serve them. Custom resources come after
their definitions, but the server can need a moment to accept them: if `kubectl apply` reports missing kinds,
run it a second time.

## Upgrades

```sh
kbk upgrade kbk-0.2.0-linux-amd64.tar.gz    # this archive
kbk upgrade                                 # the latest version from updates.source
```

The files `SHA256SUMS` and `SHA256SUMS.minisig` of the release must be next to the archive. The signature must
come from the key in the program, or from `updates.publicKey`. With `--allow-unsigned`, the signature can be
missing, and for an archive also the checksums. A wrong checksum is always an error, and so is a wrong signature
if there is a key.

kubelik checks that the new version can follow the present one, saves all API objects, replaces the program, and
restarts the service. Containers continue. The new version then has ten minutes until everything works that
worked before. `--health-timeout SECONDS` changes this, for example if it has to download images slowly. If it
does not succeed, or ends three times, the previous version returns by itself, also if `kbk upgrade` was
interrupted or the machine restarted.

`kbk status` shows a running trial and why the last one failed. An automatic upgrade that ends before the trial, for
example because of a wrong signature, only appears in `journalctl -u kubelik-upgrade`. Upgrades cannot skip a minor version of
Kubernetes. If the server does not run as the service, the new version starts with the next
`kbk server`, and only `kbk rollback` returns to the previous one.

### Return to the previous version

```sh
kbk rollback
```

This works until the next upgrade. Changes of API objects since the upgrade stay. If the previous version cannot
read the new datastore, the command says so, and only continues with `--discard-changes`, which returns to the
state before the upgrade. If the new program does not even start, use the previous one, which has the name
`kbk.previous` in the same directory: `kbk.previous rollback`.

### Look for new versions

With the setting `updates.source`, the server looks for new versions of `updates.channel` once a day, and
`kbk status` shows them. With `updates.automatic`, it also installs them, but not again after a failure. This
needs systemd and a public key.

| Channel | Content |
| --- | --- |
| `edge` | Every release, also candidates |
| `stable` | Releases for everybody |
| `lts` | Only corrections for an older minor version |

The source is a website or a directory, for example on a machine without internet access, see
[releases](releasing.md#publish). Proxies are not supported; download the archive yourself there.

## Certificates

The certificate authority of a cluster is valid for ten years, and all other certificates for one year. The
server renews them a month before they expire, while everything continues to run, and writes them to
`admin.kubeconfig`. **Copies of this file** in other places expire after a year at most. Copy it again, or
use the original.

```sh
kbk cert rotate          # new certificates now
kbk cert rotate --all    # also a new authority and new keys for tokens and Secrets
```

Use `--all` if somebody else could have copied a key, a kubeconfig, or a backup, or before the authority
expires. The server must be stopped. Afterwards, no earlier kubeconfig, certificate, or token works. Pods get
new tokens when the server starts. Restart those that read the certificate of the authority only once.

## Full disks and memory

Every ten seconds, kubelik checks the disk with the data directory and the memory of the machine:

| Free space on the disk is below | What happens |
| --- | --- |
| 10 percent, but at most 10 GiB | Containers of finished Pods are removed, but not their logs, and images that no container uses, until 15 percent or 15 GiB are free. |
| 5 percent, but at most 2 GiB | Also, no new Pods start, and Pods that use much space have to end. |

If less than 5 percent of the inodes are free, the same happens, and the Pod with the most files ends first.

If less than 100 MiB of memory are available for 20 seconds, no new Pods start either, and Pods that use much
memory have to end.

`emptyDir` volumes of finished Pods are always removed.

One Pod ends at a time: first those that use more than they request, then those with a lower priority, and then
the largest one. Pods that use less than 64 MiB, and those with a system priority, continue. An ended
Pod has the status `Failed` with the reason `Evicted`. If the disk was the reason, its logs and `emptyDir`
volumes are deleted. Deployments and other controllers start another one as soon as there is space.

Images from archives in the directory `images`, and those that Pods mention, are never removed.

**Limits for a Pod** are checked every minute, for changed files and logs of containers with
`resources.limits.ephemeral-storage`, and for `emptyDir` volumes with `sizeLimit`. A Pod that exceeds them has
to end. Logs of a container take up to 50 MiB in any case. The size of a
[PersistentVolume](storage.md#sizes) has no limit.
