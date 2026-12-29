# ADR 0023: Shutting down the machine

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Containers continue when the server stops or restarts. When the machine shuts down, systemd would
end them all at the same time, without running their hooks. Upstream delays the shutdown with a lock
of `systemd-logind`, which has to be configured to allow more than a few seconds.

## Decision

- **Detection.** When systemd stops the service, the server asks it whether the whole system is
  stopping. For a user service, this is the user session. Only then does the server stop the Pods.
- **Order.** Pods have at most 50 seconds, and then those that are critical for the system
  (priority 2000000000 and above) at most 10 seconds. Hooks and sidecars work like for a deletion.
  The API answers during this time.
- **systemd** must not stop the containers itself in the meantime. For a system service, a drop-in
  excludes the slices of Pods from the shutdown. For a user service, the scope of the Pods stops
  after the service.
- **After the boot**, Pods with the restart policy `Always` start again under the same name, because
  on a single machine nobody else could run them. Other Pods get the phase `Failed` and the reason
  `Terminated`, so that Jobs repeat them.

## Differences from upstream

- Upstream marks all Pods as failed, also those with the restart policy `Always`.
- The limits cannot be configured yet.

## Consequences

- A shutdown can take one minute longer if Pods do not react to signals.
- The drop-in also applies to a kubelet on the same host. Running both is not supported.
- Without systemd, and after a loss of power, containers end without a warning.
