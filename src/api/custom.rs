//! Types that users define (`apiextensions.k8s.io`), and the list of all types that the server has.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};

use super::aggregation::{self, Remote};
use super::document::{at, is_deleting, items, name, now_timestamp, object_mut, set_default, text};
use super::error::Cause;
use super::json_path::JsonPath;
use super::registration;
use super::resource::{NEW_EVENTS, OTHER_VERSIONS, RESOURCES, REVIEWS, Resource, USAGE_GROUP};
use super::structural::{self, Kind, Schema};
use super::validation::{is_dns_label, is_dns_subdomain};

pub(super) const GROUP: &str = "apiextensions.k8s.io";
/// Keeps a definition until all its objects are gone.
pub(crate) const CLEANUP_FINALIZER: &str = "customresourcecleanup.apiextensions.k8s.io";
/// Groups of the Kubernetes project need this.
const APPROVAL: &str = "api-approved.kubernetes.io";
const MAX_SELECTABLE: usize = 8;
const COLUMN_TYPES: [&str; 5] = ["boolean", "date", "integer", "number", "string"];
const COLUMN_FORMATS: [&str; 9] = [
    "byte",
    "date",
    "date-time",
    "double",
    "float",
    "int32",
    "int64",
    "name",
    "password",
];

/// What a custom type has in addition to other types. It exists as long as the server runs, because
/// everything else in the server refers to types in this way.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct Custom {
    pub version: &'static str,
    pub list_kind: &'static str,
    pub columns: Vec<Column>,
    pub scale: Option<ScalePaths>,
    /// What users of an old version see.
    pub warning: Option<String>,
}

/// A column in the output of `kubectl get`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct Column {
    pub name: String,
    pub kind: String,
    pub format: String,
    pub description: String,
    pub priority: i64,
    pub path: JsonPath,
}

/// Where the subresource `scale` finds its values.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct ScalePaths {
    pub wanted: Vec<String>,
    pub present: Vec<String>,
    pub selector: Option<Vec<String>>,
}

/// Keep one copy of each text forever.
pub(super) fn intern(text: &str) -> &'static str {
    static TEXTS: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Mutex::default);
    let mut texts = TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = texts.get(text) {
        return known;
    }
    let text = Box::leak(text.to_owned().into_boxed_str());
    texts.insert(text);
    text
}

fn intern_all(list: &Value) -> &'static [&'static str] {
    static LISTS: LazyLock<Mutex<HashSet<&'static [&'static str]>>> = LazyLock::new(Mutex::default);
    let list: Vec<_> = items(list)
        .iter()
        .filter_map(Value::as_str)
        .map(intern)
        .collect();
    let mut lists = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = lists.get(list.as_slice()) {
        return known;
    }
    let list: &'static [&'static str] = Box::leak(list.into_boxed_slice());
    lists.insert(list);
    list
}

/// Keep one copy of each type forever. There is a new one only if a definition changes its names,
/// columns, or subresources, but not with its schema.
fn intern_type(new: Resource) -> &'static Resource {
    static TYPES: Mutex<Vec<&'static Resource>> = Mutex::new(Vec::new());
    let mut types = TYPES.lock().unwrap_or_else(PoisonError::into_inner);
    let is_same = |known: &&&'static Resource| {
        known.custom == new.custom
            && (known.group, known.kind, known.plural, known.singular)
                == (new.group, new.kind, new.plural, new.singular)
            && (known.namespaced, known.has_status) == (new.namespaced, new.has_status)
            && (known.short_names, known.categories) == (new.short_names, new.categories)
            && known.selectable_fields == new.selectable_fields
    };
    if let Some(known) = types.iter().find(is_same) {
        return known;
    }
    let new = Box::leak(Box::new(new));
    types.push(new);
    new
}

/// One version of a custom type.
#[derive(Debug)]
pub(super) struct Version {
    pub resource: &'static Resource,
    pub schema: Schema,
    /// The schema for clients.
    source: Value,
    is_served: bool,
}

/// A custom type.
#[derive(Debug)]
pub(crate) struct Definition {
    pub name: String,
    pub(super) versions: Vec<Version>,
    /// The version in which objects are stored.
    storage: usize,
    /// What converts objects between versions. Without it, they only differ in `apiVersion`.
    pub(super) webhook: Option<Value>,
    /// No new objects can be created.
    pub(super) is_ending: bool,
    /// Changes when the definition has to be read again.
    revision: Value,
}

/// What the parts of a definition that matter depend on.
fn revision(definition: &Value) -> Value {
    let status = &definition["status"];
    json!([
        definition["metadata"]["uid"],
        definition["metadata"]["generation"],
        status["acceptedNames"],
        has_condition(definition, "Established"),
        is_deleting(definition),
    ])
}

impl Definition {
    /// Read a valid definition. `None` if it is not in use yet.
    fn read(definition: &Value) -> Option<Self> {
        if !has_condition(definition, "Established") {
            return None;
        }
        let spec = &definition["spec"];
        let names = at(definition, &["status", "acceptedNames"]);
        let get = |key: &str| intern(text(names, &[key]));
        let versions = items(&spec["versions"]);
        let storage = versions
            .iter()
            .position(|version| version["storage"] == true)?;
        let versions = versions.iter().map(|version| {
            let source = at(version, &["schema", "openAPIV3Schema"]);
            // Problems were found when the definition was stored.
            let schema = structural::parse(source, "", &mut Vec::new());
            let resource = Resource {
                group: intern(text(spec, &["group"])),
                kind: get("kind"),
                plural: get("plural"),
                singular: get("singular"),
                short_names: intern_all(&names["shortNames"]),
                categories: intern_all(&names["categories"]),
                namespaced: spec["scope"] == "Namespaced",
                has_status: version["subresources"]["status"].is_object(),
                selectable_fields: intern_all(&selectable_fields(version)),
                custom: Some(Custom {
                    version: intern(text(version, &["name"])),
                    list_kind: get("listKind"),
                    columns: columns(version),
                    scale: scale_paths(version),
                    warning: deprecation(definition, version),
                }),
                ..Resource::custom()
            };
            Version {
                resource: intern_type(resource),
                schema,
                source: source.clone(),
                is_served: version["served"] == true,
            }
        });
        Some(Self {
            name: name(definition).to_owned(),
            versions: versions.collect(),
            storage,
            webhook: (at(spec, &["conversion", "strategy"]) == "Webhook")
                .then(|| spec["conversion"]["webhook"].clone()),
            is_ending: is_deleting(definition),
            revision: revision(definition),
        })
    }

    /// The type in the version in which objects are stored.
    pub(crate) fn stored(&self) -> &'static Resource {
        self.versions[self.storage].resource
    }

    /// The type in all versions that clients can use.
    pub(super) fn served(&self) -> Vec<&'static Resource> {
        let versions = self.versions.iter().filter(|version| version.is_served);
        versions.map(|version| version.resource).collect()
    }

    fn version(&self, name: &str) -> Option<&Version> {
        let mut versions = self.versions.iter();
        versions.find(|version| version.resource.version() == name)
    }

    /// The schema of a version.
    pub(super) fn schema(&self, resource: &Resource) -> Option<&Schema> {
        Some(&self.version(resource.version())?.schema)
    }

    /// Complete an object of a version with its schema.
    pub(super) fn present(&self, resource: &Resource, object: &mut Value) {
        if let Some(schema) = self.schema(resource) {
            object["apiVersion"] = resource.api_version().into();
            object["kind"] = resource.kind.into();
            schema.prune_object(object);
            schema.set_defaults(object);
        }
    }
}

/// What a version offers besides the usual fields.
fn columns(version: &Value) -> Vec<Column> {
    let columns = items(&version["additionalPrinterColumns"]).iter();
    let columns = columns.filter_map(|column| {
        let get = |key: &str| text(column, &[key]).to_owned();
        Some(Column {
            name: get("name"),
            kind: get("type"),
            format: get("format"),
            description: get("description"),
            priority: column["priority"].as_i64().unwrap_or(0),
            path: JsonPath::parse(text(column, &["jsonPath"])).ok()?,
        })
    });
    columns.collect()
}

fn scale_paths(version: &Value) -> Option<ScalePaths> {
    let scale = at(version, &["subresources", "scale"]);
    let path = |key: &str| {
        let path = JsonPath::parse(text(scale, &[key])).ok()?;
        let fields = path.fields()?.into_iter().map(str::to_owned);
        Some(fields.collect())
    };
    Some(ScalePaths {
        wanted: path("specReplicasPath")?,
        present: path("statusReplicasPath")?,
        selector: path("labelSelectorPath"),
    })
}

fn selectable_fields(version: &Value) -> Value {
    let fields = items(&version["selectableFields"]).iter();
    let fields = fields.map(|field| text(field, &["jsonPath"]).trim_start_matches('.'));
    fields.collect()
}

fn deprecation(definition: &Value, version: &Value) -> Option<String> {
    if version["deprecated"] != true {
        return None;
    }
    if let Some(warning) = version["deprecationWarning"].as_str() {
        return Some(warning.to_owned());
    }
    let spec = &definition["spec"];
    let (group, kind) = (text(spec, &["group"]), text(spec, &["names", "kind"]));
    let old = text(version, &["name"]);
    let newer = items(&spec["versions"])
        .iter()
        .filter(|other| other["served"] == true && other["deprecated"] != true)
        .map(|other| text(other, &["name"]))
        .filter(|other| priority(other) > priority(old))
        .max_by_key(|other| priority(other));
    let hint = newer.map_or(String::new(), |new| format!("; use {group}/{new} {kind}"));
    Some(format!("{group}/{old} {kind} is deprecated{hint}"))
}

/// Which version is better, by the rules of Kubernetes: `v2`, `v1`, `v2beta1`, `v1alpha1`, and all
/// others.
fn priority(version: &str) -> (u8, u64, u64, std::cmp::Reverse<&str>) {
    let other = (0, 0, 0, std::cmp::Reverse(version));
    let Some(rest) = version.strip_prefix('v') else {
        return other;
    };
    let digits = rest.find(|character: char| !character.is_ascii_digit());
    let (major, rest) = rest.split_at(digits.unwrap_or(rest.len()));
    let Ok(major) = major.parse() else {
        return other;
    };
    let same = std::cmp::Reverse("");
    if rest.is_empty() {
        return (3, major, 0, same);
    }
    for (stage, prefix) in [(2, "beta"), (1, "alpha")] {
        if let Some(Ok(minor)) = rest.strip_prefix(prefix).map(str::parse) {
            return (stage, major, minor, same);
        }
    }
    other
}

pub(crate) fn has_condition(definition: &Value, kind: &str) -> bool {
    items(at(definition, &["status", "conditions"]))
        .iter()
        .any(|condition| condition["type"] == kind && condition["status"] == "True")
}

/// All types that the server has at the moment.
#[derive(Debug, Default)]
pub struct Types {
    custom: Vec<Arc<Definition>>,
    /// What servers in Pods answer for.
    remotes: Arc<[Remote]>,
}

impl Types {
    /// Read all definitions. Those that did not change since the last time stay the same.
    pub(super) fn new(definitions: &[Value], services: &[Value], last: &Self) -> Self {
        let custom = definitions.iter().filter_map(|definition| {
            let revision = revision(definition);
            let mut last = last.custom.iter();
            match last.find(|last| last.revision == revision) {
                Some(last) => Some(last.clone()),
                None => Definition::read(definition).map(Arc::new),
            }
        });
        Self {
            custom: custom.collect(),
            remotes: Remote::all(services).into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_remotes(services: &[Value]) -> Self {
        Self::new(&[], services, &Self::default())
    }

    /// Who answers for a version of a group instead of this server.
    pub(crate) fn remote(&self, group: &str, version: &str) -> Option<&Remote> {
        let is_same = |remote: &&Remote| (remote.group, remote.version) == (group, version);
        self.remotes.iter().find(is_same)
    }

    pub(crate) fn definitions(&self) -> &[Arc<Definition>] {
        &self.custom
    }

    /// The definition of a custom type.
    pub(crate) fn definition(&self, resource: &Resource) -> Option<&Arc<Definition>> {
        resource.custom.as_ref()?;
        self.custom.iter().find(|definition| {
            let stored = definition.stored();
            (stored.group, stored.plural) == (resource.group, resource.plural)
        })
    }

    /// The types of a group in one version, as clients can use them.
    pub fn in_version<'a>(
        &'a self,
        group: &'a str,
        version: &'a str,
    ) -> impl Iterator<Item = &'static Resource> + use<'a> {
        let custom = self
            .custom
            .iter()
            .flat_map(|definition| &definition.versions);
        let custom = custom.filter(|version| version.is_served);
        let custom = custom.map(|version| version.resource);
        Resource::in_group(group)
            .chain(custom)
            .filter(move |resource| resource.group == group && resource.version() == version)
    }

    pub fn find(&self, group: &str, version: &str, plural: &str) -> Option<&'static Resource> {
        let mut resources = self.in_version(group, version);
        resources.find(|resource| resource.plural == plural)
    }

    /// Find a type as other objects refer to it.
    pub fn find_kind(&self, api_version: &str, kind: &str) -> Option<&'static Resource> {
        let (group, version) = api_version.split_once('/').unwrap_or(("", api_version));
        let mut resources = self.in_version(group, version);
        resources.find(|resource| resource.kind == kind)
    }

    /// All types in the version in which their objects are stored.
    pub fn stored(&self) -> Vec<&'static Resource> {
        let custom = self.custom.iter().map(|definition| definition.stored());
        RESOURCES.into_iter().chain(custom).collect()
    }

    /// The versions of a group, the best one first. Empty if the group does not exist.
    pub fn versions(&self, group: &str) -> Vec<&'static str> {
        let local = self.local_versions(group).into_iter();
        let mut versions: Vec<_> = local
            .filter(|version| self.remote(group, version).is_none())
            .map(|version| (aggregation::priority(group).1, version))
            .collect();
        let remotes = self.remotes.iter().filter(|remote| remote.group == group);
        versions.extend(remotes.map(|remote| (remote.priority().1, remote.version)));
        versions.sort_by_key(|(own, version)| std::cmp::Reverse((*own, priority(version))));
        versions.into_iter().map(|(_, version)| version).collect()
    }

    /// The versions of a group that this server can answer for.
    pub(super) fn local_versions(&self, group: &str) -> Vec<&'static str> {
        // The core group is not found by its empty name.
        if Resource::groups().contains(&group) {
            let others = OTHER_VERSIONS.iter().filter(|other| other.group == group);
            let mut versions: Vec<_> = [Resource::version_of(group)]
                .into_iter()
                .chain(others.map(|other| other.version()))
                .collect();
            versions.sort_by_key(|version| std::cmp::Reverse(priority(version)));
            return versions;
        }
        let versions = self
            .custom
            .iter()
            .flat_map(|definition| &definition.versions);
        let versions = versions
            .filter(|version| version.is_served && version.resource.group == group)
            .map(|version| version.resource.version());
        let mut versions: Vec<_> = versions.collect::<BTreeSet<_>>().into_iter().collect();
        versions.sort_by_key(|version| std::cmp::Reverse(priority(version)));
        versions
    }

    /// The names of all groups except the core group, the most important one first.
    pub fn groups(&self) -> Vec<&'static str> {
        let mut groups: Vec<_> = self.group_names().collect();
        groups.sort_by_cached_key(|group| (std::cmp::Reverse(self.priority(group)), *group));
        groups.dedup();
        groups.retain(|group| !self.versions(group).is_empty());
        groups
    }

    /// The same name as in the list of groups, if it is there.
    pub(crate) fn group(&self, name: &str) -> Option<&'static str> {
        let found = self.group_names().find(|group| *group == name);
        found.filter(|group| !self.versions(group).is_empty())
    }

    /// Can contain duplicates and groups without a version.
    fn group_names(&self) -> impl Iterator<Item = &'static str> {
        let custom = self.custom.iter();
        let custom = custom.map(|definition| definition.stored().group);
        let remotes = self.remotes.iter().map(|remote| remote.group);
        let own = Resource::groups().iter().copied();
        own.chain(custom).chain(remotes)
    }

    fn priority(&self, group: &str) -> i64 {
        let remotes = self.remotes.iter().filter(|remote| remote.group == group);
        let remotes = remotes.map(|remote| remote.priority().0);
        let is_local = !self.local_versions(group).is_empty();
        let local = is_local.then(|| aggregation::priority(group).0);
        remotes.chain(local).max().unwrap_or_default()
    }

    /// The schema of a custom type for clients.
    pub fn schema_source(&self, resource: &Resource) -> Option<&Value> {
        let definition = self.definition(resource)?;
        Some(&definition.version(resource.version())?.source)
    }
}

pub(super) fn prepare(definition: &mut Value) {
    definition["status"] = json!({
        "conditions": [],
        "acceptedNames": {"plural": "", "kind": ""},
        "storedVersions": [],
    });
    remember_version(definition);
    protect(definition);
}

/// Let a definition wait for the removal of its objects.
pub(super) fn protect(definition: &mut Value) {
    if let Some(metadata) = object_mut(definition, "metadata") {
        let finalizers = metadata.entry("finalizers").or_insert_with(|| json!([]));
        if finalizers.is_null() {
            *finalizers = json!([]);
        }
        if let Some(finalizers) = finalizers.as_array_mut()
            && !finalizers.iter().any(|entry| entry == CLEANUP_FINALIZER)
        {
            finalizers.push(CLEANUP_FINALIZER.into());
        }
    }
}

/// Add the version for new objects to the versions in which objects can be stored.
fn remember_version(definition: &mut Value) {
    let versions = items(at(definition, &["spec", "versions"])).iter();
    let mut stored = versions.filter(|version| version["storage"] == true);
    let Some(name) = stored.next().map(|version| version["name"].clone()) else {
        return;
    };
    if let Some(status) = object_mut(definition, "status") {
        let stored = status.entry("storedVersions").or_insert_with(|| json!([]));
        if let Some(stored) = stored.as_array_mut()
            && !stored.contains(&name)
        {
            stored.push(name);
        }
    }
}

pub(super) fn set_defaults(definition: &mut Value) {
    let kind = text(definition, &["spec", "names", "kind"]).to_owned();
    if let Some(spec) = definition.get_mut("spec").filter(|spec| spec.is_object()) {
        if let Some(names) = spec.get_mut("names").filter(|_| !kind.is_empty()) {
            set_default(names, "singular", kind.to_lowercase());
            set_default(names, "listKind", format!("{kind}List"));
        }
        set_default(spec, "conversion", json!({"strategy": "None"}));
        let service = at(spec, &["conversion", "webhook", "clientConfig", "service"]);
        if service.is_object() {
            let service = &mut spec["conversion"]["webhook"]["clientConfig"]["service"];
            set_default(service, "port", 443);
        }
    }
    if definition["status"].is_object() {
        remember_version(definition);
    }
}

/// A name that is a label and starts with a letter.
fn is_label(text: &str) -> bool {
    is_dns_label(text) && text.starts_with(|first: char| first.is_ascii_lowercase())
}

const LABEL: &str = "must consist of at most 63 lower case alphanumeric characters or '-', start \
                     with a letter, and end with an alphanumeric character";

pub(super) fn validate(definition: &Value, causes: &mut Vec<Cause>) {
    let spec = &definition["spec"];
    let (group, plural) = (text(spec, &["group"]), text(spec, &["names", "plural"]));
    let wanted = format!("{plural}.{group}");
    if name(definition) != wanted {
        let detail = "must be spec.names.plural+\".\"+spec.group";
        let name = &definition["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", name, detail));
    }
    let is_builtin = Resource::groups().contains(&group)
        || [NEW_EVENTS.group, USAGE_GROUP].contains(&group)
        || REVIEWS.iter().any(|review| review.group == group);
    let mut refuse = |detail: &str| {
        causes.push(Cause::invalid("spec.group", &spec["group"], detail));
    };
    if group.is_empty() {
        causes.push(Cause::required("spec.group", ""));
    } else if !is_dns_subdomain(group) {
        refuse("must be a DNS subdomain");
    } else if !group.contains('.') {
        refuse("should be a domain with at least one dot");
    } else if is_builtin {
        refuse("this group belongs to the server");
    }
    let is_protected = ["k8s.io", "kubernetes.io"]
        .iter()
        .any(|domain| group == *domain || group.ends_with(&format!(".{domain}")));
    if is_protected && text(definition, &["metadata", "annotations", APPROVAL]).is_empty() {
        let detail = "protected groups must have approval annotation \
                      \"api-approved.kubernetes.io\", see \
                      https://github.com/kubernetes/enhancements/pull/1111";
        causes.push(Cause::required("metadata.annotations", detail));
    }
    match text(spec, &["scope"]) {
        "Namespaced" | "Cluster" => {}
        "" => causes.push(Cause::required("spec.scope", "")),
        other => {
            let scopes = ["Cluster", "Namespaced"];
            causes.push(Cause::unsupported("spec.scope", other, &scopes));
        }
    }
    if spec["preserveUnknownFields"] == true {
        let detail = "cannot set to true, set x-kubernetes-preserve-unknown-fields to true in \
                      spec.versions[*].schema instead";
        let value = &spec["preserveUnknownFields"];
        causes.push(Cause::invalid("spec.preserveUnknownFields", value, detail));
    }
    validate_names(&spec["names"], causes);
    validate_conversion(&spec["conversion"], causes);
    let versions = items(&spec["versions"]);
    let mut seen = BTreeSet::new();
    for (index, version) in versions.iter().enumerate() {
        let path = format!("spec.versions[{index}]");
        if !seen.insert(text(version, &["name"])) {
            let detail = "must contain unique version names";
            causes.push(Cause::invalid("spec.versions", &version["name"], detail));
        }
        validate_version(version, &path, causes);
    }
    let count = versions
        .iter()
        .filter(|version| version["storage"] == true)
        .count();
    if count != 1 {
        let detail = "must have exactly one version marked as storage version";
        causes.push(Cause::invalid("spec.versions", &count.into(), detail));
    }
    let stored = items(at(definition, &["status", "storedVersions"])).iter();
    for (index, version) in stored.enumerate() {
        if !version
            .as_str()
            .is_some_and(|version| seen.contains(version))
        {
            let detail = "missing from spec.versions; it was previously a storage version, and \
                          must remain in spec.versions until a storage migration ensures no data \
                          remains persisted in it and removes it from status.storedVersions";
            let field = format!("status.storedVersions[{index}]");
            causes.push(Cause::invalid(field, version, detail));
        }
    }
}

fn validate_names(names: &Value, causes: &mut Vec<Cause>) {
    for key in ["plural", "singular", "kind", "listKind"] {
        let field = format!("spec.names.{key}");
        match text(names, &[key]) {
            "" => causes.push(Cause::required(field, "")),
            // Kinds have capital letters.
            name if !is_label(name)
                && !(key.ends_with("ind") && is_label(&name.to_lowercase())) =>
            {
                causes.push(Cause::invalid(field, &names[key], LABEL));
            }
            _ => {}
        }
    }
    if !names["kind"].is_null() && names["kind"] == names["listKind"] {
        let detail = "kind and listKind may not be the same";
        let field = "spec.names.listKind";
        causes.push(Cause::invalid(field, &names["listKind"], detail));
    }
    for key in ["shortNames", "categories"] {
        for (index, name) in items(&names[key]).iter().enumerate() {
            if !name.as_str().is_some_and(is_label) {
                let field = format!("spec.names.{key}[{index}]");
                causes.push(Cause::invalid(field, name, LABEL));
            }
        }
    }
}

fn validate_conversion(conversion: &Value, causes: &mut Vec<Cause>) {
    let webhook = &conversion["webhook"];
    match text(conversion, &["strategy"]) {
        "None" => {
            if !webhook.is_null() {
                let detail = "should not be set when strategy is not set to Webhook";
                causes.push(Cause::forbidden("spec.conversion.webhook", detail));
            }
        }
        "Webhook" => {
            let client = &webhook["clientConfig"];
            let field = "spec.conversion.webhook.clientConfig";
            if client.is_null() {
                let detail = "required when strategy is set to Webhook";
                causes.push(Cause::required(field, detail));
            } else {
                registration::validate_client(client, field, causes);
            }
            registration::validate_versions(
                &webhook["conversionReviewVersions"],
                "spec.conversion.webhook.conversionReviewVersions",
                &["v1", "v1beta1"],
                causes,
            );
        }
        other => {
            let strategies = ["None", "Webhook"];
            let field = "spec.conversion.strategy";
            causes.push(Cause::unsupported(field, other, &strategies));
        }
    }
}

fn validate_version(version: &Value, path: &str, causes: &mut Vec<Cause>) {
    let at_field = |field: &str| format!("{path}.{field}");
    if !is_label(text(version, &["name"])) {
        causes.push(Cause::invalid(at_field("name"), &version["name"], LABEL));
    }
    if let Some(warning) = version["deprecationWarning"].as_str() {
        let detail = if version["deprecated"] != true {
            Some("can only be set for deprecated versions")
        } else if warning.is_empty() || warning.len() > 256 {
            Some("must have between 1 and 256 characters")
        } else if warning.chars().any(char::is_control) {
            Some("must only contain printable UTF-8 characters")
        } else {
            None
        };
        if let Some(detail) = detail {
            let field = at_field("deprecationWarning");
            causes.push(Cause::invalid(field, &warning.into(), detail));
        }
    }
    let schema_path = at_field("schema.openAPIV3Schema");
    let source = at(version, &["schema", "openAPIV3Schema"]);
    let schema = if source.is_null() {
        causes.push(Cause::required(&schema_path, "schemas are required"));
        Schema::default()
    } else {
        let mut problems = Vec::new();
        let schema = structural::parse(source, &schema_path, &mut problems);
        causes.append(&mut problems);
        schema
    };
    for (index, column) in items(&version["additionalPrinterColumns"])
        .iter()
        .enumerate()
    {
        let field = at_field(&format!("additionalPrinterColumns[{index}]"));
        if text(column, &["name"]).is_empty() {
            causes.push(Cause::required(format!("{field}.name"), ""));
        }
        let kind = text(column, &["type"]);
        if !COLUMN_TYPES.contains(&kind) {
            let field = format!("{field}.type");
            causes.push(Cause::unsupported(field, kind, &COLUMN_TYPES));
        }
        let format = text(column, &["format"]);
        if !format.is_empty() && !COLUMN_FORMATS.contains(&format) {
            let field = format!("{field}.format");
            causes.push(Cause::unsupported(field, format, &COLUMN_FORMATS));
        }
        if let Err(error) = JsonPath::parse(text(column, &["jsonPath"])) {
            let detail = format!("is an invalid path: {error}");
            let field = format!("{field}.jsonPath");
            causes.push(Cause::invalid(field, &column["jsonPath"], &detail));
        }
    }
    validate_scale(at(version, &["subresources", "scale"]), path, causes);
    validate_selectable(version, &schema, path, causes);
}

fn validate_scale(scale: &Value, path: &str, causes: &mut Vec<Cause>) {
    if scale.is_null() {
        return;
    }
    for (key, parts, is_required) in [
        ("specReplicasPath", &["spec"][..], true),
        ("statusReplicasPath", &["status"], true),
        ("labelSelectorPath", &["spec", "status"], false),
    ] {
        let field = format!("{path}.subresources.scale.{key}");
        let value = text(scale, &[key]);
        if value.is_empty() {
            if is_required {
                causes.push(Cause::required(field, ""));
            }
            continue;
        }
        let parsed = JsonPath::parse(value).ok();
        let fields = parsed.as_ref().and_then(JsonPath::fields);
        let is_valid = fields.is_some_and(|fields| {
            fields.len() > 1 && fields.first().is_some_and(|first| parts.contains(first))
        });
        if !is_valid {
            let detail = format!("should be a json path under .{}", parts.join(" or ."));
            causes.push(Cause::invalid(field, &scale[key], &detail));
        }
    }
}

fn validate_selectable(version: &Value, schema: &Schema, path: &str, causes: &mut Vec<Cause>) {
    let fields = items(&version["selectableFields"]);
    let mut seen = BTreeSet::new();
    for (index, field) in fields.iter().enumerate() {
        let at_field = format!("{path}.selectableFields[{index}].jsonPath");
        let value = text(field, &["jsonPath"]);
        let parsed = JsonPath::parse(value).ok();
        let parts = parsed.as_ref().and_then(JsonPath::fields);
        let mut refuse = |detail| {
            causes.push(Cause::invalid(&at_field, &field["jsonPath"], detail));
        };
        let Some(parts) = parts else {
            refuse("is an invalid path");
            continue;
        };
        if parts.first() == Some(&"metadata") {
            refuse("must not point to fields in metadata");
            continue;
        }
        let mut parts = parts.into_iter();
        let found = parts.try_fold(schema, |schema, part| schema.properties.get(part));
        let kinds = [Kind::String, Kind::Boolean, Kind::Integer];
        if !found.is_some_and(|found| kinds.contains(&found.kind)) {
            refuse("must point to a field of type string, boolean or integer");
        }
        if !seen.insert(value) {
            causes.push(Cause::duplicate(&at_field, value));
        }
    }
    if fields.len() > MAX_SELECTABLE {
        let detail = format!("must have at most {MAX_SELECTABLE} items");
        let field = format!("{path}.selectableFields");
        causes.push(Cause::invalid(field, &fields.len().into(), &detail));
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let mut fixed = vec![&["spec", "group"][..], &["spec", "names", "plural"]];
    if has_condition(old, "Established") {
        fixed.extend([&["spec", "scope"][..], &["spec", "names", "kind"]]);
    }
    for path in fixed {
        if at(new, path) != at(old, path) {
            let detail = "field is immutable";
            causes.push(Cause::invalid(path.join("."), at(new, path), detail));
        }
    }
}

/// Decide whether a definition gets the names that it asks for. `others` are all definitions.
pub(super) fn settle(definition: &mut Value, others: &[Value]) {
    let wanted = at(definition, &["spec", "names"]).clone();
    let mut accepted = at(definition, &["status", "acceptedNames"]).clone();
    let group = text(definition, &["spec", "group"]);
    let own_name = name(definition);
    let mut kinds = BTreeSet::new();
    let mut plurals = BTreeSet::new();
    let others = others
        .iter()
        .filter(|other| text(other, &["spec", "group"]) == group && name(other) != own_name);
    for other in others {
        let names = at(other, &["status", "acceptedNames"]);
        kinds.extend(["kind", "listKind"].map(|key| text(names, &[key])));
        plurals.extend(["plural", "singular"].map(|key| text(names, &[key])));
        plurals.extend(items(&names["shortNames"]).iter().filter_map(Value::as_str));
    }
    let mut problem = None;
    for (key, reason, taken) in [
        ("plural", "PluralConflict", &plurals),
        ("singular", "SingularConflict", &plurals),
        ("shortNames", "ShortNamesConflict", &plurals),
        ("kind", "KindConflict", &kinds),
        ("listKind", "ListKindConflict", &kinds),
    ] {
        let names = match &wanted[key] {
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            other => other.as_str().into_iter().collect::<Vec<_>>(),
        };
        match names.iter().find(|name| taken.contains(*name)) {
            Some(name) => problem = Some((reason, format!("{name:?} is already in use"))),
            None => accepted[key] = wanted[key].clone(),
        }
    }
    accepted["categories"] = wanted["categories"].clone();
    if let Some(fields) = accepted.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    let is_accepted = problem.is_none();
    let (reason, message) =
        problem.unwrap_or_else(|| ("NoConflicts", "no conflicts found".to_owned()));
    if !definition["status"].is_object() {
        definition["status"] = json!({});
    }
    definition["status"]["acceptedNames"] = accepted;
    set_condition(definition, "NamesAccepted", is_accepted, reason, &message);
    if is_accepted {
        let message = "the initial names have been accepted";
        let reason = "InitialNamesAccepted";
        set_condition(definition, "Established", true, reason, message);
    } else if !has_condition(definition, "Established") {
        let message = "not all names are accepted";
        set_condition(definition, "Established", false, "NotAccepted", message);
    }
    if is_deleting(definition) {
        let message = "CustomResource deletion is in progress";
        let reason = "InstanceDeletionInProgress";
        set_condition(definition, "Terminating", true, reason, message);
    }
}

fn set_condition(definition: &mut Value, kind: &str, holds: bool, reason: &str, message: &str) {
    let mut condition = json!({
        "type": kind,
        "status": if holds { "True" } else { "False" },
        "lastTransitionTime": now_timestamp(),
        "reason": reason,
        "message": message,
    });
    let conditions = &mut definition["status"]["conditions"];
    if !conditions.is_array() {
        *conditions = json!([]);
    }
    let Some(conditions) = conditions.as_array_mut() else {
        return;
    };
    match conditions.iter_mut().find(|other| other["type"] == kind) {
        Some(old) => {
            if old["status"] == condition["status"] {
                condition["lastTransitionTime"] = old["lastTransitionTime"].clone();
            }
            *old = condition;
        }
        None => conditions.push(condition),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_have_an_order() {
        let mut versions = [
            "foo10",
            "v1",
            "v10beta3",
            "v11alpha2",
            "v2",
            "v11beta2",
            "foo1",
            "v3beta1",
            "v10",
            "v12alpha1",
        ];
        versions.sort_by_key(|version| std::cmp::Reverse(priority(version)));
        let expected = [
            "v10",
            "v2",
            "v1",
            "v11beta2",
            "v10beta3",
            "v3beta1",
            "v12alpha1",
            "v11alpha2",
            "foo1",
            "foo10",
        ];
        assert_eq!(versions, expected);
    }

    #[test]
    fn types_are_kept_once() {
        let new = |version| Resource {
            plural: "tests",
            custom: Some(Custom {
                version,
                list_kind: "TestList",
                columns: Vec::new(),
                scale: None,
                warning: None,
            }),
            ..Resource::custom()
        };
        assert!(std::ptr::eq(intern_type(new("v1")), intern_type(new("v1"))));
        assert!(!std::ptr::eq(
            intern_type(new("v1")),
            intern_type(new("v2"))
        ));
    }
}
