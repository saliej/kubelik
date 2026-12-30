# ADR 0045: Encryption of Secrets

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

The datastore and its snapshots contained Secrets as plain text. Whoever got a copy of one of these files could
read them. Upstream only encrypts Secrets after a manual configuration.

## Decision

**Always on.** The documents of Secrets are encrypted with AES-256-GCM, also in the history for watches. Each
document has a random nonce, and is bound to the namespace and name of its object, so that nobody can exchange two
Secrets unnoticed. Other objects are not encrypted.

**Keys** are in `pki/secrets.key`, which only the user of the server can read. The first one is for new documents, and
the others stay for earlier snapshots. A backup contains this file, and a restore keeps the present keys as
well. There is no additional layer of keys (envelope), because no external service holds the outer key. Random nonces
are safe for about four billion changes of Secrets with one key.

**Lost keys.** If the datastore has Secrets and their key is missing, the server does not start, and does not create a
new key. It also does not return to a snapshot, which would need the same key.

**Rotation.** `kbk cert rotate --all` also creates a new key for Secrets. The next start encrypts all Secrets with it.

**Earlier datastores.** The server encrypts them when it starts for the first time, and then rewrites the file, because
unused parts still contain the plain text. If the disk is too full for this, the next start tries it again. Earlier
versions cannot read the new datastore, so a rollback works as described in ADR 0040.

## Consequences

- This protects copies of the datastore and of snapshots. It does not protect against somebody who can read the whole
  data directory or a backup, or who is an administrator of the machine.
- Earlier snapshots, `kubelik.db.replaced-N`, and the snapshot from before an upgrade keep the plain text until newer ones
  replace them.
- Names, namespaces, and the times of changes stay readable.
