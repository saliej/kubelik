# Running Konex with systemd

> **Current status:** the units run the API server, which does not manage any resources yet.

| Unit | Mode | Install path | Configuration |
| --- | --- | --- | --- |
| `packaging/systemd/system/konex.service` | rootful | `/etc/systemd/system/konex.service` | `/etc/konex/config.json`, which must exist |
| `packaging/systemd/user/konex.service` | rootless | `~/.config/systemd/user/konex.service` | Normal [discovery](configuration.md#discovery) |

Both units expect the binary at `/usr/local/bin/knx` and:

- set `KNX_MODE`, which overrides `mode` in the configuration file, so the mode always matches
  the kind of service;
- count as started once the API is ready (`Type=notify`);
- run `knx config validate` first, so an invalid configuration stops the start with a clear
  message in the journal;
- restart on failure, up to five times in five minutes;
- delegate their cgroup subtree, which the container runtime needs.

A user service stops when the user logs out unless lingering is enabled with
`loginctl enable-linger`.

Use a drop-in (`systemctl edit konex`) for local changes instead of editing the installed file.
