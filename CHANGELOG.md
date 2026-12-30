# Changes

## 0.1.0 (not released yet)

The first version. It has one node, on Linux with amd64 or arm64, and the API of Kubernetes 1.37.

- **Workloads:** Pods with all kinds of probes, hooks, and init containers, and resources that change while they
  run; Deployments, StatefulSets, DaemonSets, Jobs, CronJobs, autoscaling in `autoscaling/v2` and `v1`,
  disruption budgets, priorities, and quotas.
- **Network:** Services, DNS, Ingresses, and NetworkPolicies, also without root.
- **Storage:** PersistentVolumes in directories of the machine, and images as volumes.
- **Extensions:** custom resources and migrations of their stored versions, webhooks, admission policies,
  other API servers, and Helm charts.
- **Security:** RBAC, Pod Security, seccomp, AppArmor, encrypted Secrets, an audit log, certificates for
  approved requests, and trust bundles and certificates for Pods in volumes.
- **Operations:** snapshots, backups, export of objects to another cluster, repair of the database, renewal of
  certificates, diagnostics, and signed upgrades with a way back.
- **Installation:** for a user or the system, or as a container image.
- **Configuration:** a file in JSON or YAML, variables, or options.

What does not work yet is in the [known gaps](docs/conformance.md#known-gaps).
