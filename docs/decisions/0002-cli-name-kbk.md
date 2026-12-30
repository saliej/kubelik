# ADR 0002: Project name kubelik, CLI name `kbk`

- **Status:** Accepted
- **Date:** 2026-12-29, changed 2026-12-30

## Context

The project was first named Konex, with the command `knx`. Other products use that name, among them a streaming
service and several apps, and KNX is a standard for building automation. Nothing had been released, so a new name
broke nothing.

A three-letter command is faster to type in daily use and avoids collisions with common tools.

## Decision

- The project is named **kubelik**, after the Czech conductor Rafael Kubelík: Kubernetes is an orchestrator. The
  name is written in lower case, also at the start of a sentence, and without the accent. The project has no
  connection to him or his family.
- The command-line tool is **`kbk`**. The full name would be easy to confuse with `kubelet` and `kubectl`.
- Environment variables use the **`KBK_`** prefix.
- Files, directories, and the Rust package keep the project name: package/lib `kubelik`,
  `~/.config/kubelik/`, `~/.local/share/kubelik/`, `/var/lib/kubelik/`, `/etc/kubelik/`, and
  `$XDG_CONFIG_HOME/kubelik/config.json`.
- Labels, annotations, and API groups use the domain `kubelik.dev`.
- There is no migration from the old names.

## Consequences

- Short command and environment names for interactive use and systemd units.
- Documentation must distinguish the project (kubelik) from the binary (`kbk`).
- Kubeli, a desktop application for clusters, has a similar name. A search in the trademark registers is needed
  before a public release, and so is the registration of `kubelik.dev`.
