# kubelik Configuration Reference

kubelik configuration is **JSON** or **YAML**. The current schema version is **1**.

Files whose names end in `.yaml` or `.yml` are YAML; all others are JSON. Both have the same fields and are
checked the same way. In YAML, comments are possible, and a file with only comments is an empty configuration:

```yaml
# /etc/kubelik/config.yaml
logLevel: debug
api:
  port: 7443
addons:
  ingress: false
```

YAML follows version 1.1, as in Kubernetes: `yes`, `no`, `on`, and `off` are true or false. Anchors, aliases,
tags, and more than one document are not supported.

> **Current status:** `kbk server` uses every setting.

## Discovery

kubelik loads at most one configuration file, chosen in this order:

1. `--config PATH`
2. `KBK_CONFIG`
3. `config.json`, `config.yaml`, or `config.yml` in `$XDG_CONFIG_HOME/kubelik` (default: `$HOME/.config/kubelik`)

Rules:

- An explicitly selected path (flag or environment) must exist and be readable. Failure is an error and never falls back to another file.
- An explicitly selected directory stands for the configuration file in it, which must exist.
- A directory with more than one of `config.json`, `config.yaml`, and `config.yml` is an error, so it is always clear which file applies.
- If `XDG_CONFIG_HOME` is set and non-empty, it is authoritative and must be absolute. kubelik does not fall back to `$HOME/.config` when no file exists there.
- If `XDG_CONFIG_HOME` is unset or empty, `HOME` is used (it must be non-empty and absolute). Without either, no user config is searched.
- There is no implicit `/etc/kubelik` lookup. System and rootful services pass `--config /etc/kubelik` (or set `KBK_CONFIG`) so host configuration is only used when explicitly selected.
- A discovered file that exists but cannot be read, including a dangling symlink at the file or its `kubelik` directory, or a directory without search permission, is an error.
- If no file is selected or found, built-in defaults apply.

## Precedence

Settings are resolved in this order, highest first:

1. CLI flags
2. `KBK_*` environment variables
3. the configuration file
4. defaults from the selected profile
5. built-in defaults

`dataDir` is derived from the effective mode when no source sets it (see below).

Formatting and type errors are always errors. Setting values supplied by the file or environment are parsed as their declared type even when a higher-precedence layer overrides them, and CLI/environment values that cannot be parsed are rejected. Semantic constraints (port range, positive snapshot counts, safe `dataDir`) are validated on the effective configuration after precedence is applied.

## Schema

```json
{
  "schemaVersion": 1,
  "profile": "home",
  "mode": "rootless",
  "dataDir": "/home/alice/.local/share/kubelik",
  "logLevel": "info",
  "logFormat": "text",
  "auditLog": "off",
  "api": {
    "bindAddress": "127.0.0.1",
    "port": 6443
  },
  "datastore": {
    "snapshotIntervalMinutes": 60,
    "snapshotRetention": 24
  },
  "addons": {
    "dns": true,
    "ingress": true,
    "loadBalancer": true,
    "storage": true
  },
  "updates": {
    "source": "https://example.org/kubelik",
    "channel": "stable",
    "automatic": false
  }
}
```

Every field is optional. Unknown fields are rejected at the top level and inside `api`, `datastore`, `addons`, and `updates`. Duplicate keys, `null` values, and arrays in place of objects are rejected. An empty object (`{}`) is valid.

### Profiles

| Profile | `mode` default | `logLevel` default |
| --- | --- | --- |
| `dev` | `rootless` | `debug` |
| `home` (default) | `rootless` | `info` |
| `edge` | `rootful` | `info` |

Profiles only supply defaults. A `mode` or `logLevel` set by the file, environment, or a flag overrides the profile value.

### Fields

| JSON key | Type | Default | Constraints and notes | Environment | CLI flag |
| --- | --- | --- | --- | --- | --- |
| `schemaVersion` | integer | `1` | Must be `1`. | — | — |
| `profile` | string | `home` | `dev`, `home`, `edge`. | `KBK_PROFILE` | `--profile` |
| `mode` | string | profile default | `rootless`, `rootful`. | `KBK_MODE` | `--mode` |
| `dataDir` | string | derived | Absolute UTF-8 path, not `/`, and no `..` components. | `KBK_DATA_DIR` | `--data-dir` |
| `logLevel` | string | profile default | `error`, `warn`, `info`, `debug`, `trace`. | `KBK_LOG_LEVEL` | `--log-level` |
| `logFormat` | string | `text` | `text`, `json`. See [logs](monitoring.md#logs). | `KBK_LOG_FORMAT` | `--log-format` |
| `auditLog` | string | `off` | `off`, `changes`, `all`. See [audit log](operations.md#audit-log). | `KBK_AUDIT_LOG` | `--audit-log` |
| `api.bindAddress` | string | `127.0.0.1` | IPv4 or IPv6 literal. | `KBK_API_BIND` | `--api-bind` |
| `api.port` | integer | `6443` | 1–65535. | `KBK_API_PORT` | `--api-port` |
| `datastore.snapshotIntervalMinutes` | integer | `60` | At least 1. | `KBK_SNAPSHOT_INTERVAL_MINUTES` | `--snapshot-interval` |
| `datastore.snapshotRetention` | integer | `24` | At least 1. | `KBK_SNAPSHOT_RETENTION` | `--snapshot-retention` |
| `addons.dns` | boolean | `true` | Run the DNS server of the cluster. | `KBK_ADDON_DNS` | `--addon-dns` |
| `addons.ingress` | boolean | `true` | Run an ingress controller at the ports 80 and 443 (10080 and 10443 in rootless mode). | `KBK_ADDON_INGRESS` | `--addon-ingress` |
| `addons.loadBalancer` | boolean | `true` | Use this node for Services with the type `LoadBalancer`. | `KBK_ADDON_LOAD_BALANCER` | `--addon-load-balancer` |
| `addons.storage` | boolean | `true` | Provide `local-path`, the default StorageClass, which creates [volumes](storage.md) in the data directory. | `KBK_ADDON_STORAGE` | `--addon-storage` |
| `updates.source` | string | none | Where [new versions](operations.md#upgrades) come from: a URL that starts with `https://`, or an absolute path. Without it, kubelik looks for nothing. | `KBK_UPDATE_SOURCE` | `--update-source` |
| `updates.channel` | string | `stable` | `edge`, `stable`, `lts`. | `KBK_UPDATE_CHANNEL` | `--update-channel` |
| `updates.publicKey` | string | key in the program | Second line of the minisign public key that must have signed new versions. | `KBK_UPDATE_PUBLIC_KEY` | `--update-public-key` |
| `updates.automatic` | boolean | `false` | Install new versions without being asked. Needs `updates.source`. | `KBK_UPDATE_AUTOMATIC` | `--update-automatic` |

### `dataDir` resolution

When no source sets `dataDir`:

- `mode: rootful` → `/var/lib/kubelik`
- `mode: rootless` → `$XDG_DATA_HOME/kubelik` if `XDG_DATA_HOME` is set and non-empty; otherwise `$HOME/.local/share/kubelik`
- If `mode: rootless` and neither `XDG_DATA_HOME` nor `HOME` is usable, configuration resolution fails.
- A non-empty `XDG_DATA_HOME` or `HOME` used for derivation must be absolute. Empty values are treated as unset.

The resulting state directory is validated as an absolute path that is not the filesystem root and contains no `..` components. `kbk config` commands do not create or probe the directory; runtime commands will enforce ownership and permissions.

### Validation summary

- `schemaVersion` must equal `1`. Any other integer is reported as an unsupported version, even if the file also contains fields unknown to this version.
- `api.port` must be at least 1 (at most 65535 by type).
- Snapshot interval and retention must be at least 1.
- `api.bindAddress` must parse as an IPv4 or IPv6 address.
- `dataDir` must be valid UTF-8, absolute, not `/`, and free of `..` components.
- Enum fields are case-sensitive in JSON: use `dev`, `home`, `edge`, `rootless`, `rootful`, `error`, `warn`, `info`, `debug`, `trace`, `text`, `json`, `off`, `changes`, `all`.
- When used, `KBK_DATA_DIR` must not be empty.
- Unrecognized `KBK_*` variables are ignored with a warning on stderr; the output and exit code do not change.
- Semantic problems are collected and reported together, one per line.

## Inspecting configuration

```sh
kbk config show
```

Prints the effective configuration as JSON. This output is itself a valid configuration file.

```sh
kbk config show --sources
```

Prints a wrapper object:

```json
{
  "config": { "...effective configuration..." },
  "configFile": "/home/alice/.config/kubelik/config.json",
  "sources": {
    "schemaVersion": "file",
    "profile": "file",
    "mode": "profile",
    "dataDir": "derived",
    "logLevel": "profile",
    "logFormat": "builtin",
    "auditLog": "builtin",
    "api.bindAddress": "builtin",
    "api.port": "flag",
    "datastore.snapshotIntervalMinutes": "builtin",
    "datastore.snapshotRetention": "builtin",
    "addons.dns": "builtin",
    "addons.ingress": "builtin",
    "addons.loadBalancer": "builtin",
    "addons.storage": "builtin"
  }
}
```

`configFile` is `null` when no configuration file was loaded. Source values are:

| Source | Meaning |
| --- | --- |
| `flag` | CLI flag |
| `env` | `KBK_*` environment variable |
| `file` | Configuration file |
| `profile` | Selected profile defaults |
| `builtin` | Built-in default (including the default profile choice) |
| `derived` | Computed from other settings (currently `dataDir`) |

```sh
kbk config validate
```

Validates the effective configuration and prints `configuration is valid` on success.

Exit codes: `0` success, `1` configuration error, `2` command-line usage error.

## Paths

| Purpose | Path |
| --- | --- |
| User config | `config.json` or `config.yaml` in `$XDG_CONFIG_HOME/kubelik` (default `$HOME/.config/kubelik`) |
| System config convention (explicit) | `config.json` or `config.yaml` in `/etc/kubelik` |
| Rootless state (`dataDir`) | `$XDG_DATA_HOME/kubelik` (default `$HOME/.local/share/kubelik`) |
| Rootful state (`dataDir`) | `/var/lib/kubelik` |
| Datastore snapshots | `$dataDir/snapshots` |

The environment prefix is `KBK_`; project directories keep the name `kubelik`.
