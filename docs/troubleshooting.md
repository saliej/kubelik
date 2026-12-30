# Troubleshooting

Start with these commands. For a system installation, add `sudo` and `--mode rootful` to those of `kbk`.

```sh
kbk doctor                                  # what is wrong, and what to do
kubectl get events --all-namespaces         # what happened to Pods
journalctl --user -u kubelik                  # the log of the server; without --user for the system
```

## The server does not start

| Message | What to do |
| --- | --- |
| `in use by another process` | A server runs with this data directory already. `systemctl --user status kubelik` shows it. |
| `cannot listen on` or `Address already in use` | Another program has the port. Change `api.port`, or stop the other one, for example k3s or minikube. |
| `is not in pki/secrets.key`, or `does not contain usable keys` | The keys for Secrets are missing. Restore it from a [backup](operations.md#backup-and-restore). |
| `has schema version` | An older `kbk` found data of a newer one. Install the newer version. |
| `can be accessed by other users` | The message contains the command that solves it. |
| A setting is not valid | `kbk config validate` shows where, and `kbk config show --sources` where a value comes from. |

systemd stops trying after five failures within five minutes. Afterwards, use
`systemctl --user reset-failed kubelik` before the next start.

## Pods do not start

`kubectl describe pod NAME` shows the events of a Pod.

| State or event | Usual reason |
| --- | --- |
| `Pending`, `FailedScheduling` | The event names each reason: not enough CPU or memory that Pods *request*, a selector, or a volume that is not bound. |
| `ErrImagePull`, `ImagePullBackOff` | The name is wrong, or the registry needs a password (`imagePullSecrets`). Only the network of the machine matters, not the one of the cluster. |
| `CrashLoopBackOff` | The program ends. `kubectl logs NAME --previous` shows its last output. |
| `CreateContainerConfigError` | A ConfigMap, a Secret, or one of its keys does not exist. |
| `Evicted` | The disk or the memory of the machine was full, see [operations](operations.md#full-disks-and-memory). |
| `violates PodSecurity` | The namespace only allows Pods with fewer rights. The message names the fields. |
| `FailedCreatePodSandBox` without root | `kbk doctor` checks user namespaces, and on Ubuntu the [AppArmor profile](installation.md#ubuntu). |
| Permission denied for port 80 | Without root, programs in containers can use all ports, but `hostPort` and `LoadBalancer` below 1024 need another one, such as 10080. |

## The network does not work

```sh
kubectl run test --rm -it --image busybox:1.37 -- sh
nslookup kubernetes.default        # cluster DNS
wget -O - http://SERVICE.NAMESPACE # a Service
```

- No answer from the DNS server: `kubectl -n kube-system get pods` shows whether `coredns` runs.
- A Service does not answer, but its Pod does: `kubectl get endpointslices` is empty if the selector does not match, or
  if no Pod is ready.
- Only some Pods cannot connect: `kubectl get networkpolicies --all-namespaces`.
- The Ingress answers 404: the host in the request must match the rule. Try
  `curl -H 'Host: NAME' http://127.0.0.1` (port 10080 without root).
- In a system installation, a firewall of the machine can drop packets of Pods. Docker, `ufw`, and `firewalld` do this by
  default. Allow forwarding from and to the network 10.42.0.0/16. For example, with `firewalld`:
  `sudo firewall-cmd --permanent --zone trusted --add-source 10.42.0.0/16`, then `sudo firewall-cmd --reload`.

## kubectl does not connect

- `connection refused`: the server does not run, or uses another port.
- `certificate signed by unknown authority`, or `Unauthorized`: the kubeconfig is from another cluster, from before
  `kbk cert rotate --all`, or older than a year. Copy `admin.kubeconfig` from the data directory again.
- From another machine: set `api.bindAddress`, and use a name or address that is in the certificate.

## A namespace or a definition stays in `Terminating`

Something in it has a finalizer, and the program that should remove it does not run any more. The status shows
which objects are left:

```sh
kubectl get namespace NAME --output jsonpath='{.status.conditions}'
```

Start the operator again if possible, so that it can clean up. Otherwise, remove the finalizer yourself. What the
operator created outside of the cluster then stays:

```sh
kubectl patch KIND NAME --namespace NAMESPACE --type merge --patch '{"metadata": {"finalizers": null}}'
```

## All changes are refused by a webhook

`failed calling webhook` means that a program that has to agree to changes does not run. If it cannot start for the same
reason, remove its configuration, which no webhook can prevent. The program creates it again:

```sh
kubectl get validatingwebhookconfigurations,mutatingwebhookconfigurations
kubectl delete validatingwebhookconfiguration NAME
```

## Runbooks

### The machine is lost

1. Install the same version of kubelik with `./install.sh --no-start` on another machine.
2. `kbk restore kubelik.tar` with the last [backup](operations.md#backup-and-restore).
3. Copy the files of volumes to `storage` in the data directory, which must have the same path as before.
4. Start the service, and check `kbk status`.

### The database is damaged

The server does this itself: it stops, starts again with the latest snapshot, and says so in `kbk status`. Changes
of the last hour can be missing. If you have the manifests, apply them again. Check the disk, because SQLite
files do not break by themselves: `journalctl -k | grep -i 'error'` and `smartctl -a /dev/DISK`.

### A key or a kubeconfig became public

1. Stop the service, run `kbk cert rotate --all`, and start it.
2. Replace the values of all Secrets, because whoever had the key could read them.
3. Look for changes in the [audit log](operations.md#audit-log), if it was on, and for unknown objects:
   `kubectl get clusterrolebindings,pods --all-namespaces`.
4. Make a new backup, and delete the old ones.

### An upgrade made something worse

1. `kbk rollback` returns to the previous version, and keeps all objects.
2. `kbk debug` collects what somebody else needs to find the reason.

### Everything has to go

`./uninstall.sh --yes`, and `./uninstall.sh --verify` to check that nothing is left. Files of volumes only go with
`--delete-volumes`.
