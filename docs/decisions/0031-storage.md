# ADR 0031: Storage

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Databases and other programs with state need files that survive their Pod. The plan names a local-path
provisioner. The usual one is a separate program that starts a Pod with a shell for each volume. kubelik
has one node, and its agent already prepares all other volumes.

## Decision

- **API.** PersistentVolumes, PersistentVolumeClaims, and StorageClasses behave as upstream, including
  default classes, protection while they are used, quotas, and limits. Objects for CSI drivers can be
  stored, but kubelik does not run such drivers.
- **Binding** is a controller like all others. It asks provisioners for volumes with the usual
  annotations, so that provisioners from others work as well, as long as their volumes have the type
  `local` or `hostPath`.
- **The agent is the provisioner** `kubelik.dev/local-path`. A volume is a directory
  `storage/VOLUME_NAMESPACE_CLAIM` in the data directory, or below the parameter `path` of the
  StorageClass. A directory for `path` must exist, because it can belong to a disk that is not mounted.
- **The class `local-path`** is an add-on, and the default. It creates volumes when a Pod needs them,
  and deletes them with their claim.
- **Missing data is an error.** If the directory of a volume does not exist, its Pods wait. A new empty
  directory would look like lost data to the program, and hide the reason.
- **Sizes are not enforced.** Directories have no limit that works for all file systems and without
  root. Instead, the agent measures volumes: after 15 seconds at first, then less often, up to every ten
  minutes. The claim has the result in the annotation `kubelik.dev/used`, which `kubectl get pvc -o wide`
  shows. An event tells if it is more than the requested size.
- **Shared access.** All access modes are possible, because all Pods run on the same node.
- **Work on files of volumes** never follows links and never uses a path twice, because containers can
  replace files at any time. In rootless mode it happens in the namespaces of the containers.
- **Reset and uninstall keep volumes.** They are only deleted with `--delete-volumes`.
- **No backup function.** A copy is only consistent if the program is stopped or helps with it, which
  kubelik cannot know. [The documentation](../storage.md) has steps for both cases that only need
  `kubectl`.

## Consequences

- Volumes belong to one machine, and are lost with its disk.
- A volume can fill the disk of the node.
- Volumes with the mode `Block`, snapshots, and copies of other volumes (`dataSource`) are refused with
  an event.
- After a reset without `--delete-volumes`, the new cluster does not know the old directories. They can
  be used again with a PersistentVolume that names the directory.

## Alternatives considered

- **The local-path provisioner of Rancher.** Is one more image and Pod, needs privileged helper Pods,
  and does not measure volumes.
- **Project quotas of XFS and ext4.** Would enforce sizes, but need root and special mount options.
- **Files with a file system for each volume.** Need root for loop devices, and reserve space.
- **Snapshots of the file system.** Only some file systems have them. They are still possible outside
  of kubelik, because volumes are normal directories.
