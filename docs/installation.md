# Installation

Konex needs Linux on amd64 or arm64 with control groups version 2, and systemd for the scripts here.
[Verify](releasing.md#verify) the archive first, then unpack it:

```sh
tar -xzf knx-VERSION-linux-amd64.tar.gz
cd knx-VERSION-linux-amd64
```

## Install

```sh
./install.sh         # for your user, containers have no root privileges
sudo ./install.sh    # for the system, containers can have root privileges
```

| | User | System |
| --- | --- | --- |
| Program | `~/.local/bin/knx` | `/usr/local/bin/knx` |
| systemd unit | `~/.config/systemd/user/konex.service` | `/etc/systemd/system/konex.service` |
| Configuration | `~/.config/konex/config.json`, optional | `/etc/konex/config.json`, created if missing |
| State | `~/.local/share/konex` | `/var/lib/konex` |

Both start the service, also after a reboot. `--no-start` only installs the files. Without root,
Pods have some [requirements](decisions/0013-rootless-pods.md#requirements), and the service stops
when you log out unless you run `loginctl enable-linger`.

Use one of them, not both: they use the same port by default.

### Ubuntu

Ubuntu 24.04 and later only let programs with an AppArmor profile create user namespaces, which Pods need
without root. Create `/etc/apparmor.d/knx` with the path of your program:

```
abi <abi/4.0>,
include <tunables/global>

profile knx /home/*/.local/bin/knx flags=(unconfined) {
  userns,
}
```

Then run `sudo apparmor_parser --replace /etc/apparmor.d/knx`, and restart the service. This has not been
tested on Ubuntu yet. `knx doctor` shows whether the profile is missing.

## Use

```sh
export KUBECONFIG=~/.local/share/konex/admin.kubeconfig
kubectl get nodes
```

If something does not work, `knx doctor` shows the reason. More details are in the log:
`journalctl --user -u konex` or `journalctl -u konex`.

Konex downloads the images `registry.k8s.io/coredns/coredns:v1.14.6` for cluster DNS, and
`docker.io/library/traefik:v3.8.3` for Ingresses. Without internet access, put image archives
(`*.tar`, for example from `docker save`) into the directory `images` in the state directory and
restart the service.

Ingresses are available at the ports 80 and 443 of the machine, or 10080 and 10443 in rootless mode.
If other programs need these ports, disable the add-on with the setting `addons.ingress`.

PersistentVolumeClaims get volumes in the state directory, see [storage](storage.md), also for backups.

## Update

```sh
knx upgrade knx-VERSION-linux-amd64.tar.gz    # add sudo and --mode rootful for the system
```

Containers continue, and the previous version returns if the new one does not work, see
[upgrades](operations.md#upgrades). `install.sh` of the new version also works, but without a way back. It is
only necessary if the notes of a release ask for it, because `knx upgrade` does not change the systemd unit.

## Uninstall

```sh
./uninstall.sh --yes
```

This deletes all containers, images, certificates, and API objects. The files of PersistentVolumes stay
in the directory `storage`, unless you add `--delete-volumes`. Files that are not from Konex, for
example in `images`, and the configuration stay as well. The setting
`net.ipv4.ip_forward`, which a system installation enables, stays until the next reboot.

At the end, the script checks that nothing else is left. `./uninstall.sh --verify` repeats this check
without deleting anything.

To delete only the state and keep the installation, stop the service and run `knx reset --yes`. It has
the same option.
