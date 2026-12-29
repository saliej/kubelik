# Running Konex with systemd

| Unit | Mode | Install path | Configuration |
| --- | --- | --- | --- |
| `packaging/systemd/system/konex.service` | rootful | `/etc/systemd/system/konex.service` | `/etc/konex/config.json`, which must exist |
| `packaging/systemd/user/konex.service` | rootless | `~/.config/systemd/user/konex.service` | Normal [discovery](configuration.md#discovery) |

[`install.sh`](installation.md) installs these units and adapts the path of the program. Both units:

- set `KNX_MODE`, which overrides `mode` in the configuration file, so the mode always matches
  the kind of service;
- count as started once the API is ready (`Type=notify`);
- run `knx config validate` first, so an invalid configuration stops the start with a clear
  message in the journal;
- restart on failure, up to five times in five minutes; and
- keep containers running when they stop or restart. The next start takes them over.

To stop containers as well, delete their Pods first. Containers of the user service are in the unit
`konex-pods.scope`, which can be stopped with `systemctl --user stop konex-pods.scope`.

The user service needs `newuidmap` to run Pods, see
[ADR 0013](decisions/0013-rootless-pods.md#requirements).

A user service stops when the user logs out unless lingering is enabled with
`loginctl enable-linger`.

Use a drop-in (`systemctl edit konex`) for local changes instead of editing the installed file.
