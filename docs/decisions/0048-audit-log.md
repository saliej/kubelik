# ADR 0048: Audit log

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

An audit log says who changed something, for example after a mistake or an attack. Upstream writes one if it gets a
policy file, whose rules choose requests and how much of them to write.

## Decision

- **One setting** instead of a policy: `auditLog` is `off` (default), `changes`, or `all`. `changes` contains requests that
  change something, commands in containers, and requests that are not allowed (403). It leaves out Events, Leases, and
  reviews of permissions, which programs send all the time.
- **The format of upstream**, `audit.k8s.io/v1` with one JSON object per line, so that present tools can read it.
- **Never contents.** Events have the level `Metadata`, so that Secrets cannot get into the log. An error about a
  Secret is there without its message, which can repeat a value.
- **Files.** `audit/audit.log` in the data directory, at most five files with 20 MiB each. The user of the server
  is the only one who can read them.
- **Annotations** of validating policies (`auditAnnotations`, and failures with the action `Audit`) and of Pod Security
  are part of the events.

## Consequences

- Problems with the file do not stop the API. The log of the server mentions them.
- Changes by the controllers and the agent inside the server are not in the log, because they do not use HTTP. If a
  policy with the action `Audit` finds a problem in one of these, it is in the log of the server.
- A change continues if the client closes the connection, so that it is always in the log.
- Requests with invalid credentials (401) are only in the log with `all`, because anybody could fill the log with them.
- An attacker who can write files of the server can also change the log. Copy it to another machine if this matters.
