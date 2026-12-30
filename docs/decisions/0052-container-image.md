# ADR 0052: Container image

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

People want to try a distribution, or to test in a CI job, without changing the machine. Containers do this, and k3d
and kind are popular for it. kubelik expects that systemd starts it again after an error, that its containers continue
without the server, and that `/run` is empty after a reboot. A container has none of this.

## Decision

**One layer without a system.** The image has `kbk` and the certificate authorities of Mozilla, nothing else. The
program already contains all others (ADR 0011). There is no shell, but `docker exec kubelik kbk status` works.

**`kbk server` is the first process.** If its number is 1, it does what systemd does elsewhere, and starts itself
again as the server:

- It mounts empty directories at `/run` and `/tmp`, because nothing from the last start is valid.
- It shares mounts, which volumes with `mountPropagation` need.
- It moves all processes to the control group `init`, because a group with controllers for its children cannot have
  processes itself.
- It passes on signals, and waits for processes that lost their parents.

If the server ends, the container ends. Docker starts it again if it has the option `--restart`.

**The container is the machine.** All Pods end with it. The server therefore always ends as if the machine shut down
(ADR 0023), so that Pods can end in order.

**Privileges.** The container needs `--privileged`. Without it, the server says so and ends. Mode `rootful` is the only one, and
the API listens on all addresses of the container, because Docker decides who can reach them. Clients still need a
certificate or a token.

**Build.** `scripts/build-image.sh` writes an archive with `tar`, in the format of OCI and the older one of Docker.
Nothing depends on the time, the place, or the version of a container engine, so that the checksum is
reproducible, as for the other files of a release (ADR 0005).

## Alternatives considered

- **systemd in the container.** Needs a whole system in the image, with its own security updates.
- **A small init such as tini.** It does not prepare mounts and control groups. Another program would have to do that.
- **`docker build`.** The result depends on the version of Docker and the time.
- **Publish at a registry.** This needs an account, and is left for the first public release.

## Consequences

- Whoever controls a Pod with enough rights controls the machine. The documentation says so.
- Updates replace the container. `kbk upgrade` with its way back needs systemd.
