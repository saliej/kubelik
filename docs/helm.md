# Helm charts

## With the Helm command

[Helm](https://helm.sh) 3 and 4 work with the credentials that Konex writes, for example:

```sh
export KUBECONFIG=~/.local/share/konex/admin.kubeconfig
helm install web podinfo/podinfo
```

Charts with CustomResourceDefinitions do not work yet.

## Without the Helm command

Konex contains Helm, and installs the charts that objects of the type `HelmChart` describe. This is useful for
machines that are set up by files or by another program, because `kubectl apply` is enough:

```yaml
apiVersion: helm.konex.dev/v1
kind: HelmChart
metadata:
  name: web
  namespace: default
spec:
  repository: https://stefanprodan.github.io/podinfo
  chart: podinfo
  version: 7.1.0
  targetNamespace: web
  createNamespace: true
  values:
    replicaCount: 2
```

| Field | Meaning |
| --- | --- |
| `metadata.name` | The name of the release, with at most 53 characters. |
| `spec.chart` | The name of a chart in the repository, or a URL that starts with `oci://`, `https://`, or `http://`. |
| `spec.repository` | The address of the repository. Not possible together with a URL. |
| `spec.version` | The version of the chart. Without it, Helm takes the latest one when the object changes. |
| `spec.targetNamespace` | Where the release belongs. The default is the namespace of the object. It cannot change. |
| `spec.createNamespace` | Whether Helm creates this namespace. The default is `false`. |
| `spec.values` | The same as in a file for `helm install --values`. |
| `spec.timeoutSeconds` | The time limit for each step. The default is 300. |

```sh
kubectl get helmcharts
kubectl wait --for condition=Ready helmchart/web
kubectl describe helmchart web
```

- `Ready` means that Helm installed the chart, not that its Pods run.
- Konex runs Helm when the object changes, and repeats it with increasing pauses if it fails. The condition
  `Ready` contains the message of Helm.
- Changes that somebody else makes to the objects of the release stay until then. If they affect the same
  fields, Helm reports a conflict.
- Deleting the HelmChart removes the release. The namespace stays.
- If a release with this name exists already, it is changed and belongs to the HelmChart from then on.
- Repositories that need a password are not supported.
- Everyone who can read a HelmChart can read its values. Refer to a Secret instead of writing passwords there.

**Permissions.** Charts are installed with all permissions of the administrator. Creating HelmCharts is
therefore as powerful as the ClusterRole `cluster-admin`, and the ClusterRoles `admin` and `edit` do not allow
it.
