# Architecture

kubelik is one program, `kbk`, for one machine. This page explains how its parts work together. The reasons are in
the [decisions](decisions/).

## Processes

```text
kbk server                  API, controllers, scheduler, agent, and add-ons
├── slirp4netns             only without root: the network of the user namespace
└── containerd              contained in kbk, unpacked into the data directory
containerd-shim             one for each Pod; not a child of the server
└── containers of the Pod
```

`kbk server` is a single process with an asynchronous runtime (tokio). It starts containerd, and starts it again
if it ends. Containers belong to their shims, so that they continue while the server restarts, crashes, or gets
an [upgrade](decisions/0040-upgrades.md).

Without root, containerd and all containers live in namespaces that the server creates
([ADR 0013](decisions/0013-rootless-pods.md)). In a container, `kbk` is also the first process
([ADR 0052](decisions/0052-container-image.md)).

## The way of a Deployment

1. `kubectl apply` sends the object to the API. `src/server` checks who sends it (certificate or token) and what
   they may do (RBAC).
2. `src/api`, the **registry**, checks the fields and sets defaults. It asks policies and webhooks, checks Pod
   Security and quotas, and writes the object to the **datastore**.
3. The write wakes the **controllers** in `src/controllers`. They run one after another, as passes over the present
   objects: one creates a ReplicaSet, the next one a Pod, and the scheduler gives it a node. If a pass changes
   nothing, the controllers sleep until the next change.
4. The **agent** in `src/agent` has a worker for each Pod. It compares what should run with what containerd
   reports, and does the next step: sandbox, network, volumes, images, and containers. It writes the status of the
   Pod through the registry.
5. The endpoints controller sees that the Pod is ready. The **proxy** in the agent writes the rules for Services
   as one nftables table.

All parts talk to each other through the datastore and never directly. Each one can start again at any time and
continue with what it finds.

## Datastore

`src/datastore` keeps all objects as JSON in an SQLite file ([ADR 0006](decisions/0006-resource-store.md)). Each
write is on the disk before its request gets an answer, and gets the next revision, which is the `resourceVersion` of
Kubernetes. Watches read the log of changes, which has the last ones. Secrets are encrypted
([ADR 0045](decisions/0045-encryption-of-secrets.md)). Verified copies are made every hour, and a damaged file is
replaced by the latest one ([ADR 0037](decisions/0037-snapshots-and-backups.md)).

## Rules inside the program

- The registry and the datastore block, and run on their own threads. Requests over HTTP wait for them
  asynchronously.
- Controllers must not wait for other servers. Webhooks are the only exception, with a limit
  ([ADR 0043](decisions/0043-webhooks.md)).
- Everything in the server uses the registry, like clients do. Admission also applies to controllers.
- A mistake in one controller does not stop the others.
- No lock is held while a webhook is asked.

## Files

| Path in the data directory | Content |
| --- | --- |
| `kubelik.db`, `kubelik.db-wal` | The datastore |
| `snapshots/` | Copies of the datastore |
| `pki/` | Certificate authority, certificates, and keys, also those for Secrets |
| `admin.kubeconfig` | Access for the administrator |
| `runtime/` | containerd, runc, CNI plugins, nftables, Helm, and slirp4netns from the program |
| `agent/` | State of containerd with all images, and files of Pods |
| `images/` | Image archives to import at the start |
| `storage/` | Files of PersistentVolumes |
| `audit/` | The [audit log](operations.md#audit-log), if it is on |

## Source code

| Directory | Content |
| --- | --- |
| `src/server` | TLS, HTTP, discovery, watches, sessions, status, and the start and end of the server |
| `src/api` | All types: checks, defaults, patches, admission, and custom types |
| `src/cel` | The expression language of rules and policies ([ADR 0042](decisions/0042-cel.md)) |
| `src/auth` | Users, tokens, and RBAC |
| `src/datastore` | Storage, watches, snapshots, and keys |
| `src/controllers` | Controllers and the scheduler |
| `src/agent` | containerd, Pods, volumes, probes, network rules, and disk space |
| `src/addons` | Cluster DNS, the Ingress controller, and their updates |
| `src/upgrade` | Signed releases, trials, and rollbacks |
| `src/config` | The configuration ([reference](configuration.md)) |
| `proto/` | The interface of containerd, and the fields of all types |
| `tests/` | Tests of the API, the controllers, the program, and whole machines (`tests/vm`) |

How the tests work together is in [ADR 0051](decisions/0051-testing.md).
