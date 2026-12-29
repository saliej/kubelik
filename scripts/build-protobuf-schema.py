#!/usr/bin/env python3
"""Describe the Protobuf form of the Kubernetes types for the API server.

Usage: python3 -I scripts/build-protobuf-schema.py API_DIR APIMACHINERY_DIR > proto/kubernetes.txt

The arguments are the unpacked Go modules k8s.io/api and k8s.io/apimachinery. The tags of the Go
types contain everything that the conversion to JSON needs. The .proto files do not say which fields
are pointers, and therefore not whether a zero has a meaning.
"""

import pathlib
import re
import sys

PACKAGES = [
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
]
SCALARS = {
    "string": "string",
    "bool": "bool",
    "int": "int",
    "int32": "int",
    "int64": "int",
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
}
IMPORT = re.compile(r'^\s*(?:import\s+)?(\w+)?\s*"([^"]+)"$', re.M)
STRUCT = re.compile(r"^type (\w+) struct \{\n(.*?)^\}", re.M | re.S)
ALIAS = re.compile(r"^(?:type |\t)(\w+)\s+((?:\[\]|map\[[\w.]+\])?[\w.]+)$", re.M)
FIELD = re.compile(r'^\t(?:\w+\s+)?(\S+)\s+`json:"([^"]*)"[^`]*protobuf:"([^"]*)"[^`]*`', re.M)
COMMENT = re.compile(r"^\s*//.*\n|\s+//[^`\n]*$", re.M)


def package_of(path):
    """The short name of a Go package."""
    parts = path.split("/")
    if path.endswith("apimachinery/pkg/apis/meta/v1"):
        return "meta"
    return parts[-2] if parts[-1] == "v1" else parts[-1]


def main():
    api, machinery = map(pathlib.Path, sys.argv[1:])
    files = {}
    for package in PACKAGES:
        name, _, version = package.partition("/")
        # Only packages with several versions need the version in their name.
        files[name + version] = api / name / (version or "v1") / "types.go"
    files["meta"] = machinery / "pkg/apis/meta/v1/types.go"
    structs, aliases = {}, {}
    for package, path in files.items():
        source = COMMENT.sub("", path.read_text())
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

    wanted = sorted(name for name, (fields, _) in structs.items() if is_root(name, fields))
    lines, seen = {}, set(wanted)
    while wanted:
        name = wanted.pop()
        fields, qualify = structs[name]
        parts = []
        for go_type, json, protobuf in fields:
            json_name, _, options = json.partition(",")
            number = protobuf.split(",")[1]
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
            assert container != "items", (name, json)
            parts.append(":".join([number, json_name, flag, container, kind]))
            if "." in kind and kind not in seen:
                seen.add(kind)
                wanted.append(kind)
        lines[name] = " ".join([name, *parts])
    print("\n".join(lines[name] for name in sorted(lines)))


def is_root(name, fields):
    is_object = any(json.startswith("metadata") for _, json, _ in fields)
    return name == "meta.DeleteOptions" or (is_object and not name.endswith("List"))


main()
