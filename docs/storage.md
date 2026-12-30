# Storage

kubelik creates volumes for PersistentVolumeClaims in directories of the machine. A claim without a class
gets the class `local-path`:

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: data
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 5Gi
```

The volume appears when the first Pod uses the claim. It is the directory
`storage/VOLUME_NAMESPACE_CLAIM` in the [data directory](configuration.md#datadir-resolution), and it is
**deleted with the claim**. StatefulSets keep their claims when they are deleted or become smaller,
unless their `persistentVolumeClaimRetentionPolicy` says something else.

## Sizes

The size of a claim is **not enforced**. A volume can use all free space of its disk. The last column
shows how much its files take, and an event tells if this is more than requested:

```sh
kubectl get pvc -o wide
kubectl describe pvc data
```

The value is up to ten minutes old. Claims can become larger, but not smaller.

## Other disks, and volumes that stay

Create another class. The directory in `path` must exist, and in rootless mode it must belong to your
user. It cannot be the mount point of the disk itself, because kubelik could then not notice that the
disk is missing. With `Retain`, files stay when the claim is deleted:

```yaml
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: big-disk
provisioner: kubelik.dev/local-path
volumeBindingMode: WaitForFirstConsumer
allowVolumeExpansion: true
reclaimPolicy: Retain
parameters:
  path: /mnt/big/kubelik
```

To make it the default, add the annotation `storageclass.kubernetes.io/is-default-class: "true"`, and
remove the class `local-path` with the setting `addons.storage`. Existing volumes continue.

PersistentVolumes with the types `local` and `hostPath` also work. Other types, volumes with the mode
`Block`, and snapshots are not supported.

## Backup

Volumes only exist on this machine. kubelik does not copy them anywhere, and
[`kbk backup`](operations.md#backup-and-restore) only saves API objects and keys. Copy them yourself, regularly, to
another machine or disk.

**Databases** have their own tools, which work while the database runs and are the best choice. For a
PostgreSQL Pod `db-0`:

```sh
kubectl exec db-0 -- pg_dumpall -U postgres >backup.sql
```

**Other programs** have to stop first. A copy of files that change at the same time can be useless.

```sh
kubectl scale statefulset/app --replicas=0
kubectl wait --for=delete pod/app-0

kubectl apply -f - <<'MANIFEST'
apiVersion: v1
kind: Pod
metadata:
  name: backup
spec:
  terminationGracePeriodSeconds: 0
  containers:
    - name: main
      image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
      command: [sleep, "36000"]
      volumeMounts:
        - name: data
          mountPath: /data
  volumes:
    - name: data
      persistentVolumeClaim:
        claimName: data-app-0
MANIFEST
kubectl wait --for=condition=Ready pod/backup

kubectl exec backup -- tar -C /data -cf - . >backup.tar      # save
kubectl exec -i backup -- tar -C /data -xf - <backup.tar     # restore

kubectl delete pod backup
kubectl scale statefulset/app --replicas=1
```

To restore on another machine, create the claim there first. `tar` keeps owners and permissions. It does
not remove files that are only in the volume, so start with an empty one.

In rootless mode, files in volumes belong to other user IDs, and normal programs of the host cannot read
all of them. That is why these steps use a Pod.

## Reset and uninstall

`kbk reset` and `uninstall.sh` keep volumes in the data directory, unless `--delete-volumes` is given.
Volumes in directories of other classes always stay. Without the cluster, in rootless mode, this
command deletes the files:

```sh
unshare --map-auto --map-root-user rm -r ~/.local/share/kubelik/storage
```
