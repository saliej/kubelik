# Running kubelik with systemd

| Unit | Mode | Install path | Configuration |
| --- | --- | --- | --- |
| `packaging/systemd/system/kubelik.service` | rootful | `/etc/systemd/system/kubelik.service` | `config.json` or `config.yaml` in `/etc/kubelik`, which must exist |
| `packaging/systemd/user/kubelik.service` | rootless | `~/.config/systemd/user/kubelik.service` | Normal [discovery](configuration.md#discovery) |

A system installation also needs `packaging/systemd/system/kubepods.conf` as `kubelik.conf` in the
directories `kubepods.slice.d` and `kubepods-.slice.d` in `/etc/systemd/system`.

[`install.sh`](installation.md) installs these units and adapts the path of the program. Both units:

- set `KBK_MODE`, which overrides `mode` in the configuration file, so the mode always matches
  the kind of service;
- count as started once the API is ready (`Type=notify`);
- first run the hidden command `kbk guard` of the previous version after an [upgrade](operations.md#upgrades),
  which lets this version return if the new one ended three times;
- run `kbk config validate`, so an invalid configuration stops the start with a clear
  message in the journal;
- restart on failure, up to five times in five minutes;
- keep containers running when they stop or restart. The next start takes them over; and
- stop all Pods in order when the machine shuts down or the user session ends, see
  [ADR 0023](decisions/0023-node-shutdown.md).

To stop containers as well, delete their Pods first. Containers of the user service are in the unit
`kubelik-pods.scope`, which can be stopped with `systemctl --user stop kubelik-pods.scope`.

The user service needs `newuidmap` to run Pods, see
[ADR 0013](decisions/0013-rootless-pods.md#requirements).

A user service stops when the user logs out unless lingering is enabled with
`loginctl enable-linger`.

Use a drop-in (`systemctl edit kubelik`) for local changes instead of editing the installed file.
