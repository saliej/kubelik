# ADR 0051: Tests

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

kubelik implements an API with a specification that is mostly the behavior of another program. It also changes the
network, control groups, and mounts of a machine, and must not lose data. No single kind of test covers this.

## Decision

| Tests | What they find | When |
| --- | --- | --- |
| Unit tests, and those in `tests/` | Wrong rules of the API, controllers, storage, and commands. No network and no root. | Each change |
| Fuzz tests | Inputs that nobody thought of | Each change, and longer before a release |
| `tests/vm` | Installation, reboot, upgrade, uninstallation, and Pods on real systems | Each change |
| `tests/vm`, `VM_TESTS=chaos` | Lost data and leftovers after faults | Before a release |
| `tests/vm`, `VM_TESTS=benchmark` | Budgets of the [plan](../implementation-plan.md) that are not kept | Before a release |
| Conformance tests of Kubernetes | Differences from upstream | Before a release |

**Fuzz tests without a tool.** `src/fuzz.rs` makes random inputs from a seed, and damages valid ones. This runs with
`cargo test` and the pinned compiler. On a failure, it prints the seed. `KUBELIK_FUZZ_SEED` repeats this case, and `KUBELIK_FUZZ_ROUNDS`
multiplies the number of cases. The tests check what must hold for any input:

- Nothing panics, also not because of an overflow, which tests check.
- Whatever a client sends, the answer is never an internal error.
- Controllers can handle everything that the registry accepted.
- A log of the database that is damaged at the end only loses the last writes. A damaged database causes errors,
  but no panic.
- Expressions end within their budget.

**Faults in a machine.** The chaos tests write objects the whole time, and note each one that the server confirmed.
They kill the server, containerd, shims, and programs at random moments, stop the server for a while, take away the
network, fill the disk, and turn off the power. After each fault, everything must run again without help, and every
confirmed object must be there. Then they create and delete namespaces for a while, and look for memory, files, and
mounts that stay.

**Benchmarks are tests.** `tests/vm/benchmark.py` measures in a machine with 2 CPUs and 2 GB of memory, and fails if a
budget is not kept. It uses nothing but Python, so that it can also run elsewhere.

While 100 Pods start at once, both CPUs are overloaded. No budget applies to this, so it is only reported. A higher
priority for the server would halve the slowest reads there (measured with `renice -n -10`), but then the Pods need a
quarter longer to start, and every program that the server starts would have to give the priority back. The allocator
mimalloc makes the server faster as well, but nearly triples its memory after such a load. kubelik uses neither.

## Alternatives considered

- **cargo-fuzz (libFuzzer).** It finds deeper cases, because it follows the branches of the program, but it needs a
  nightly compiler. The seeds make sure that random inputs come far enough: between a third and half of the objects
  are valid.
- **Chaos tools such as Chaos Mesh.** They test programs in a cluster, not the cluster itself.

## Consequences

- A power failure in a virtual machine only loses what the guest did not write. It does not show disks that
  lie about finished writes.
- Conformance tests need an hour, and are started by hand.
