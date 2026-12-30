# ADR 0038: Full disks and memory

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Without limits, images and files of Pods fill the disk, and then the datastore cannot store anything. The
kubelet removes images and ends Pods for this reason. Its default limits are a share of the disk, which
does not fit personal machines: 15 percent of a disk with 2 TB are 300 GB, and such disks are often fuller
than that because of other files.

## Decision

- **Limits are the smaller one of a share and a size,** see [operations](../operations.md#full-disks-and-memory).
  They leave enough space for the datastore and its snapshots on all disks.
- **What nobody needs goes first:** `emptyDir` volumes of finished Pods in any case, and their containers when
  the disk is almost full. Their logs stay.
- **Unused images are next,** in the order of their last use. Images that came from an archive stay, because a
  machine without internet access cannot get them again. Images have no maximum age. New ones stay for two
  minutes, because their Pod can be on its way.
- **Then one Pod ends at a time,** in the order of upstream. Pods that use little continue, because their end
  would not help. This is the case when other programs fill the disk. Between two steps, there are 30 seconds,
  or 10 if the disk is nearly full, because some file systems free space late. A large Pod that the user
  deletes counts as such a step.
- **Inodes count as well.** If fewer than 5 percent are left, the Pod with the most files ends.
- **The node refuses Pods** that are already assigned to it while it has too little of something, like upstream.
  This includes those of DaemonSets.
- **The end of a Pod works on a full disk.** Its files are removed even if the datastore cannot store the
  reason yet.
- **`MemAvailable` counts for the memory,** and not the memory of the control groups, because other programs
  of a personal machine use a large part of it.
- **The conditions and taints of the node** are those of upstream. They stay for a minute after the reason is
  gone.
- **Limits for ephemeral storage** are measured every minute, with the messages of upstream.

## Consequences

- A program that writes very quickly can fill the disk between two checks.
- Files of PersistentVolumes are never removed, even if they are the reason.
- The limits cannot be configured yet.
- Only the disk with the data directory is checked.
