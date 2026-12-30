# ADR 0003: JSON configuration

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

kubelik is configured through one file plus flags and environment variables. YAML was
considered (K3s uses it) but has implicit typing, ambiguities, and a larger grammar and
parser surface. The project explicitly wants JSON configuration.

## Decision

- Configuration files are JSON with schema version `1` and camelCase keys.
- Unknown fields and duplicate keys are rejected at every object level.
- One file is loaded, selected by `--config`, `KBK_CONFIG`, or
  `$XDG_CONFIG_HOME/kubelik/config.json`; there is no implicit system file lookup.
- Precedence: flags > `KBK_*` environment > file > profile defaults > built-in defaults.
- Profiles (`dev`, `home`, `edge`) supply defaults for `mode` and `logLevel`.
- Effective configuration is validated after precedence is applied; structural and type
  errors in supplied values are always rejected.
- `kbk config show --sources` reports where each effective value came from
  (`flag`, `env`, `file`, `profile`, `builtin`, `derived`).
- JSON output from `kbk config show` is a valid configuration file.

## Consequences

- No comments in configuration files; the source configuration remains machine-readable and
  round-trippable.
- Typos in keys and malformed values fail fast instead of being silently ignored.
- Schema evolution requires bumping `schemaVersion`; unknown versions are rejected.
- Fewer dependencies and no YAML-specific coercion rules to document or test.

See [configuration.md](../configuration.md) for the full contract.
