#!/usr/bin/env python3
"""Describe the Protobuf form of the Kubernetes types, and how to merge them, for the API server.

Usage: python3 -I scripts/build-protobuf-schema.py API_DIR APIMACHINERY_DIR APIEXTENSIONS_DIR \\
           > proto/kubernetes.txt

The arguments are the unpacked Go modules k8s.io/api, k8s.io/apimachinery, and
k8s.io/apiextensions-apiserver. The tags of the Go
types contain everything that the conversion to JSON needs. The .proto files do not say which fields
are pointers, and therefore not whether a zero has a meaning. Markers in the comments say how
several users can manage parts of a field.
"""

import pathlib
import re
import sys

PACKAGES = [
    "admissionregistration",
    "apps",
    "authentication",
    "authorization",
    "autoscaling",
    "autoscaling/v2",
    "batch",
    "certificates",
    "coordination",
    "core",
    "discovery",
    "events",
    "networking",
    "node",
    "policy",
    "rbac",
    "scheduling",
    "storage",
    "storagemigration",
    "resource",
]
SCALARS = {
    "string": "string",
    "bool": "bool",
    "int": "int",
    "int32": "int",
    "int64": "int",
    "float64": "float",
    "[]byte": "bytes",
}
# Types with their own form in JSON.
SPECIAL = {
    "types.UID": "string",
    "types.NodeName": "string",
    "types.NamespacedName": None,
    "resource.Quantity": "quantity",
    "resource.QuantityValue": "quantity",
    "intstr.IntOrString": "intorstring",
    "runtime.RawExtension": "raw",
    "meta.FieldsV1": "raw",
    "meta.Time": "time",
    "meta.MicroTime": "microtime",
    "meta.Duration": "duration",
    "apiextensions.JSON": "raw",
    "apiextensions.JSONSchemaPropsOrArray": "schemaorarray",
    "apiextensions.JSONSchemaPropsOrBool": "schemaorbool",
    "apiextensions.JSONSchemaPropsOrStringArray": "schemaorstrings",
}
IMPORT = re.compile(r'^\s*(?:import\s+)?(\w+)?\s*"([^"]+)"$', re.M)
STRUCT = re.compile(r"^type (\w+) struct \{\n(.*?)^\}", re.M | re.S)
EMPTY = re.compile(r"^type (\w+) struct\s*\{\}$", re.M)
ALIAS = re.compile(r"^(?:type |\t)(\w+)\s+((?:\[\]|map\[[\w.]+\])?[\w.]+)$", re.M)
FIELD = re.compile(r'^\t(?:\w+\s+)?(\S+)\s+`(json:"[^"]*"[^`]*protobuf:"[^`]*)`', re.M)
TAG = re.compile(r'(\w+):"([^"]*)"')
MARKER = re.compile(r"//\s*\+(\w+)=(.*)")
COMMENT = re.compile(r"^\s*//.*\n|\s+//[^`\n]*$", re.M)


def package_of(path):
    """The short name of a Go package."""
    parts = path.split("/")
    if path.endswith("apimachinery/pkg/apis/meta/v1"):
        return "meta"
    return parts[-2] if parts[-1] == "v1" else parts[-1]


def markers_of(package, source):
    """The markers of all types and fields, which are in the comments before them."""
    found, pending, current = {}, {}, None
    for line in source.splitlines():
        text = line.strip()
        if text.startswith("//"):
            if marker := MARKER.match(text):
                pending.setdefault(marker[1], []).append(marker[2].strip())
            continue
        if start := re.match(r"type (\w+) struct \{", line):
            current = f"{package}.{start[1]}"
            found[current] = pending
        elif field := re.search(r'`json:"([^",]*)', line):
            found[current, field[1]] = pending
        elif not text:
            continue
        pending = {}
    return found


def main():
    api, machinery, extensions = map(pathlib.Path, sys.argv[1:])
    files = {}
    for package in PACKAGES:
        name, _, version = package.partition("/")
        # Only packages with several versions need the version in their name.
        files[name + version] = [api / name / (version or "v1") / "types.go"]
    files["meta"] = [machinery / "pkg/apis/meta/v1" / name for name in ("types.go", "group_version.go")]
    files["apiextensions"] = [
        extensions / "pkg/apis/apiextensions/v1" / name
        for name in ("types.go", "types_jsonschema.go")
    ]
    structs, aliases, markers = {}, {}, {}
    for package, paths in files.items():
        source = "\n".join(path.read_text() for path in paths)
        markers |= markers_of(package, source)
        source = COMMENT.sub("", source)
        imports = {}
        for alias, target in IMPORT.findall(source):
            imports[alias or target.split("/")[-1]] = package_of(target)

        def qualify(name, package=package, imports=imports):
            if name in SCALARS:
                return name
            prefix, _, rest = name.rpartition(".")
            return f"{imports[prefix]}.{rest}" if prefix else f"{package}.{name}"

        for name, body in STRUCT.findall(source):
            structs[f"{package}.{name}"] = (FIELD.findall(body), qualify)
        for name in EMPTY.findall(source):
            structs[f"{package}.{name}"] = ([], qualify)
        for name, target in ALIAS.findall(STRUCT.sub("", source)):
            aliases[f"{package}.{name}"] = (target, qualify)

    def resolve(text, qualify):
        """Split a Go type into its container (one, list, map, items) and the type of its values."""
        if text in SCALARS:
            return "one", SCALARS[text]
        if text.startswith("[]"):
            inner, kind = resolve(text[2:], qualify)
            assert inner == "one", text
            return "list", kind
        if text.startswith("map["):
            inner, kind = resolve(text[text.index("]") + 1 :], qualify)
            assert inner in ("one", "items"), text
            return ("map" if inner == "one" else "mapitems"), kind
        name = qualify(text)
        if name in SPECIAL:
            return "one", SPECIAL[name]
        if name in structs:
            return "one", name
        target, owner = aliases[name]
        inner, kind = resolve(target, owner)
        # Protobuf has no lists in maps, so that these are messages.
        return ("items" if inner == "list" else inner), kind

    def merging(name, json_name, tags, container, kind):
        """How to merge a field, if it is not the usual way for its container."""
        own = markers.get((name, json_name), {})
        if container == "list":
            merges = "merge" in tags.get("patchStrategy", "").split(",")
            key = tags.get("patchMergeKey")
            default = "atomic" if not merges else "map" if key else "set"
            how = own.get("listType", [default])[0]
            if how != "map":
                return "set" if how == "set" else None
            keys = []
            for key in own.get("listMapKey", [key]):
                # Objects without a value for the key have the default one.
                defaults = markers.get((kind, key), {}).get("default", [])
                keys.append("=".join([key, *(value.strip('"') for value in defaults)]))
            return "by=" + ",".join(keys)
        whole = own if container == "map" else own | markers.get(kind, {})
        types = whole.get("structType", []) + whole.get("mapType", [])
        return "atomic" if "atomic" in types else None

    wanted = sorted(name for name, (fields, _) in structs.items() if is_root(name, fields))
    lines, seen = {}, set(wanted)
    while wanted:
        name = wanted.pop()
        fields, qualify = structs[name]
        parts = []
        for go_type, tags in fields:
            tags = dict(TAG.findall(tags))
            json_name, _, options = tags["json"].partition(",")
            number = tags["protobuf"].split(",")[1]
            inline = not json_name
            try:
                container, kind = resolve(go_type.lstrip("*"), qualify)
            except KeyError as error:
                # Fields for features that are not stable. The server does not know them either.
                print(f"skipped {name}.{json_name}: {error}", file=sys.stderr)
                continue
            if inline:
                flag = "inline"
            elif go_type.startswith("*"):
                flag = "pointer"
            elif "omitempty" in options:
                flag = "omitempty"
            else:
                flag = "always"
            if container == "items" and "rep" in tags["protobuf"].split(","):
                container = "list"
            assert container != "items", (name, json_name)
            merge = merging(name, json_name, tags, container, kind)
            parts.append(":".join([number, json_name, flag, container, kind] + [merge] * bool(merge)))
            if "." in kind and kind not in seen:
                seen.add(kind)
                wanted.append(kind)
        lines[name] = " ".join([name, *parts])
    print("\n".join(lines[name] for name in sorted(lines)))


def is_root(name, fields):
    is_object = any(tags.startswith('json:"metadata') for _, tags in fields)
    return name == "meta.DeleteOptions" or (is_object and not name.endswith("List"))


main()
