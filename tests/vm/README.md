# VM tests

These tests boot a clean Debian 13 VM with systemd and check a release archive in it, both as
root and as a regular user. They run the server as a systemd service and use it through `kubectl`.
They also run Pods, and reboot the VM once. They take about ten minutes after the first run, which downloads a 330 MB
image, `kubectl`, a container image, and the package `uidmap`.

```sh
scripts/build-release.sh amd64
tests/vm/build-next.sh    # a version to upgrade to
tests/vm/run.sh
VM_SYSTEM=ubuntu tests/vm/run.sh    # a short test, also for fedora
VM_TESTS=benchmark tests/vm/run.sh  # speed and memory, compared with the targets of the plan
VM_TESTS=chaos tests/vm/run.sh      # faults, a busy cluster, and power failures, about 20 minutes
```

- QEMU and `genisoimage` are taken from the host if installed, otherwise from a Docker image
  built from the `Dockerfile` here.
- Ubuntu 26.04 (AppArmor, no user namespaces by default) and Fedora 45 (SELinux) have a short test of the
  parts that depend on the host.
- KVM is used when `/dev/kvm` is accessible. Without it, emulation is much slower; raise
  `VM_TIMEOUT` (seconds).
- The images are pinned by build and checksum in `run.sh` and stored in `target/vm/`. They are
  never modified.
- The guest has no internet access, so tests also prove that kubelik works offline.
- On failure the VM console log is kept in `target/vm/console.log`.

Add checks to `guest.sh`, or faults to `chaos.sh`. Only amd64 is covered; arm64 needs an arm64 image, UEFI firmware, and
emulation or a native runner.
