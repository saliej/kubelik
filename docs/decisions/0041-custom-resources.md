# ADR 0041: Custom resources

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Operators define their own types with CustomResourceDefinitions. The API of kubelik knew only types that are part
of the program. Clients such as kubectl and controllers expect that a custom type behaves like any other, and that
wrong objects are refused with the same messages as upstream.

## Decision

**One path for all types.** Custom types are `Resource` values like the ones in the program, so that storage, watches,
patches, managed fields, garbage collection, and permissions work without a second implementation. A catalog
(`Types`) contains all types at one moment. Each request uses one catalog from its start to its end.

**The catalog follows the definitions.** It is built again after each change of a definition, under one lock. A
definition that did not change keeps its compiled schema.

**Schemas** are parsed once into a form of our own for pruning, defaults, validation, and merging. Values that were
invalid before and did not change are accepted (ratcheting), so that a stricter schema does not block other changes.

**Deletion.** A definition has a finalizer until all its objects are gone. New objects are refused from the moment
in which the deletion starts, with the same lock that protects namespaces.

## Consequences

- Objects are stored in one version. Unless a webhook converts them (ADR 0043), the versions of a type only differ
  in `apiVersion`.
- The storage version hash in discovery is not provided.

## Alternatives considered

- **A generic JSON Schema crate:** knows neither pruning, defaults, nor the `x-kubernetes-*` extensions, and has other
  messages.
