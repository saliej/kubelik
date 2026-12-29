# ADR 0017: Jobs and CronJobs

- **Status:** Accepted
- **Date:** 2026-12-29

## Decision

- **Counting.** The result of each Pod counts exactly once, even if somebody deletes the Pod or the
  server stops in between. As in upstream, Pods have the finalizer
  `batch.kubernetes.io/job-tracking` until their result is part of the status, and
  `uncountedTerminatedPods` lists the results that are on their way.
- **Completion modes.** `NonIndexed` and `Indexed` are supported, including growing and shrinking
  indexed Jobs, and Jobs without `completions`.
- **Failures.** A failed Pod is replaced after 10 seconds. The delay doubles with every further
  failure, up to 10 minutes, and starts again after a success. It follows from the Pods that exist,
  so that it survives a restart of the server.
- **Limits per index.** With `backoffLimitPerIndex`, every index has its own failures and delays. The
  Pods carry the number of failures in an annotation, as in upstream. A failed Pod keeps its
  finalizer until the next one has taken over the number. `maxFailedIndexes`, the action `FailIndex`,
  and `successPolicy` work as well.
- **End of a Job.** `Complete` and `Failed` are set when no Pod runs any more. Before that,
  `SuccessCriteriaMet` or `FailureTarget` announce the result.
- **Other fields.** `suspend`, `activeDeadlineSeconds`, `ttlSecondsAfterFinished`,
  `podReplacementPolicy`, `managedBy`, and `podFailurePolicy` work.
- **Orphans.** Jobs take over Pods without an owner that match their selector, and let Pods go whose
  labels do not match any more.
- **Deleted Pods.** The agent reports `Failed` or `Succeeded` for a deleted Pod after its containers
  ended, whatever its restart policy is. `podReplacementPolicy: Failed` depends on this.
- **Schedules.** Konex parses schedules itself and follows the rules of upstream, for example when
  both the day and the weekday are restricted. Times that a clock change skips do not start a Job,
  and times that it repeats start two.
- **Time zones.** The crate `jiff` calculates local times. It uses the time zone database of the
  system, and contains one for systems without it.
- **Clock.** The controllers wait with a timer that follows the clock of the system. Ordinary timers
  stand still while a computer sleeps, so that a CronJob would start late afterwards.
- **Missed times** lead to one Job for the latest of them, unless `startingDeadlineSeconds` excludes
  it. The name of a Job contains its scheduled time, so that no time leads to two Jobs.

## Differences from upstream

- Indexed Jobs can have at most 100,000 completions.
- The Pod template cannot change, not even while a Job is suspended.
- Pods that the controller stops itself, for example for `suspend`, do not count as failed.
- Schedules of the form `@every 1h` are refused.
- `concurrencyPolicy: Forbid` delays a start without an event.
- `kubectl create job` and `kubectl create cronjob` do not work, because they send Protobuf (ADR
  0009).
