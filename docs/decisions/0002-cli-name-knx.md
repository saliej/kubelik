# ADR 0002: CLI name `knx`

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

The project is named **Konex**, from CONEX (*Container Express*), the standardized shipping
container. A three-letter command is faster to type in daily use and avoids collisions with
common tools.

## Decision

- The command-line tool is **`knx`**.
- The command set starts with `knx version`, `knx config show`, and `knx config validate`.
  Runtime commands will be `knx server` and `knx agent`.
- Environment variables use the **`KNX_`** prefix.
- Files, directories, and the Rust package keep the project name: package/lib `konex`,
  `~/.config/konex/`, `~/.local/share/konex/`, `/var/lib/konex/`, `/etc/konex/`, and
  `$XDG_CONFIG_HOME/konex/config.json`.

## Consequences

- Short command and environment names for interactive use and systemd units.
- Documentation must distinguish the project (Konex) from the binary (`knx`).
- The name `knx` may collide with other tools; that is acceptable for a personal,
  self-built distribution and should be checked before any public release.
