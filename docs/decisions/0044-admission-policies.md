# ADR 0044: Admission policies

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

`ValidatingAdmissionPolicy` and `MutatingAdmissionPolicy` decide about requests with expressions (CEL) instead
of webhooks. They need no Pod, so that they fit a single node well.

## Decision

**The same way as webhooks.** Policies use the rules, selectors, and versions of webhooks (ADR 0043), and
are asked at the same places. They come before the webhooks, so that no webhook is asked about a request that a policy
refuses. A policy can look again after later changes (`reinvocationPolicy`), also after those of webhooks.

**Variables are lazy.** Each variable of a policy is evaluated when an expression first uses it, and only once for a
request. All expressions together have a budget. Variables that need each other have a limit of 150 levels, because each
level needs memory on the stack.

**Types.** The server checks the expressions of a validating policy against the types that it names, and writes
problems to `status.typeChecking`. This happens while the policy is stored, and not in a controller. The types come
from the schema of the server, or from the definition of a custom type.

**Changes.** An `ApplyConfiguration` is merged like server-side apply, but without owners. It cannot change lists and
maps that only have one owner, because it would replace them. Unknown fields are errors.

**Permissions.** Who writes a policy or binding with parameters must be allowed to read them. Otherwise the messages of
a policy could show the content of Secrets.

**Safety.** Policies are not asked about policies and their bindings, so that a broken one can always be removed. They
are asked about configurations of webhooks.

## Consequences

- If a definition of a custom type changes, the types are only checked again when somebody changes the policy.
- `Audit` writes to the log of the server.
- The names of the types in expressions, such as `Object.spec`, are checked when the policy is stored, and not when it
  is evaluated.
- Policies are not asked about each object in a namespace that is deleted, as with webhooks.

## Alternatives considered

- **A controller for the status:** needs another loop, and users would have to wait for the result.
