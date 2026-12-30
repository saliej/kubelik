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
- **Unused images go first,** in the order of their last use. Images that came from an archive stay, because a
  machine without internet access cannot get them again. Images have no maximum age.
- **Then one Pod ends at a time,** in the order of upstream. Pods that use little continue, because their end
  would not help. This is the case when other programs fill the disk.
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
