`cri.proto` is an unchanged copy of `pkg/apis/runtime/v1/api.proto` from `kubernetes/cri-api`
v0.37.4 (Apache License 2.0). It defines how the agent talks to containerd.

`kubernetes.txt` describes the Protobuf form of the API objects, and how to merge them. `scripts/build-protobuf-schema.py`
derives it from the Go types in `k8s.io/api`, `k8s.io/apimachinery`, and `k8s.io/apiextensions-apiserver`
v0.37.4 (Apache License 2.0), which for example `https://proxy.golang.org/k8s.io/api/@v/v0.37.4.zip` contains. Every line is a message: its
name, and for each field `number:name:presence:container:type`, or
`number:name:presence:container:type:merge`.

`kubelik.txt` has the same form, and describes the types of kubelik itself.

- Presence: `pointer` fields can be zero, `omitempty` fields have no value then, and the fields of
  `inline` messages belong to the message around them.
- Container: `one`, `list`, `map`, or `mapitems` for a map of lists.
- Type: the name of a message, or a type with its own form in JSON.
- Merge: which parts of the field can have different owners in server-side apply. Without it, these are the
  fields of a message, the entries of a map, and all of a list. `atomic` fields have one owner, `set` is a
  list where every value has its owner, and `by=port,protocol=TCP` a list where every message has its
  owners, and where these fields tell the messages apart. The value after `=` is the default.
