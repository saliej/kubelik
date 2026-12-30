//! Volumes whose files come from API objects.
//!
//! The files are replaced together, in the way that upstream Kubernetes uses and that programs
//! which watch their configuration expect: `name` links to `..data/name`, and `..data` links to a
//! directory with the current version. Containers cannot write to these volumes, which is why their
//! paths can be trusted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use time::{Duration, OffsetDateTime};

use super::certificates;
use super::spec::{self, Context};
use crate::api::configuration::{entries, entry};
use crate::api::document::{at, items, text};
use crate::api::pod::containers;
use crate::api::{
    ApiError, CLUSTER_TRUST_BUNDLES, CONFIG_MAPS, Filter, NODES, PERSISTENT_VOLUME_CLAIMS,
    PERSISTENT_VOLUMES, Registry, Resource, SECRETS, SERVICE_ACCOUNTS, Scope,
};
use crate::auth::tokens::Grant;
use crate::controllers::{claims_of, is_owned_by};

/// The link to the current version.
const CURRENT: &str = "..data";
const DEFAULT_MODE: u32 = 0o644;

/// The types of volumes that this module creates.
const KINDS: [&str; 4] = ["configMap", "secret", "downwardAPI", "projected"];

pub(super) fn is_generated(volume: &Value) -> bool {
    KINDS.iter().any(|kind| !volume[*kind].is_null())
}

/// The volumes of a Pod that this module creates.
pub(super) fn generated(pod: &Value) -> impl Iterator<Item = &Value> {
    let volumes = items(at(pod, &["spec", "volumes"])).iter();
    volumes.filter(|volume| is_generated(volume))
}

/// The objects that a Pod needs, as far as they exist.
#[derive(Default)]
pub(super) struct Objects(HashMap<(&'static str, String), Value>);

impl Objects {
    pub(super) fn load(registry: &Registry, pod: &Value) -> Result<Self, ApiError> {
        let mut objects = HashMap::new();
        for (resource, name) in references(pod) {
            let scope = Scope {
                resource,
                namespace: resource
                    .namespaced
                    .then(|| text(pod, &["metadata", "namespace"]).to_owned()),
            };
            match registry.get(&scope, &name) {
                Ok(object) => {
                    objects.insert((resource.kind, name), object);
                }
                Err(error) if error.code == 404 => {}
                Err(error) => return Err(error),
            }
        }
        let has_bundles = generated(pod)
            .flat_map(|volume| items(at(volume, &["projected", "sources"])))
            .any(|source| !source["clusterTrustBundle"].is_null());
        if has_bundles {
            let scope = Scope {
                resource: &CLUSTER_TRUST_BUNDLES,
                namespace: None,
            };
            for bundle in registry.list(&scope, &Filter::default())?.0 {
                let name = text(&bundle, &["metadata", "name"]).to_owned();
                objects.insert((CLUSTER_TRUST_BUNDLES.kind, name), bundle);
            }
        }
        for (claim_name, _) in claims_of(pod) {
            let scope = Scope {
                resource: &PERSISTENT_VOLUME_CLAIMS,
                namespace: Some(text(pod, &["metadata", "namespace"]).to_owned()),
            };
            let result = registry.get(&scope, &claim_name).and_then(|claim| {
                let volumes = Scope {
                    resource: &PERSISTENT_VOLUMES,
                    namespace: None,
                };
                let volume_name = text(&claim, &["spec", "volumeName"]).to_owned();
                objects.insert((scope.resource.kind, claim_name), claim);
                let volume = registry.get(&volumes, &volume_name)?;
                objects.insert((volumes.resource.kind, volume_name), volume);
                Ok(())
            });
            match result {
                Err(error) if error.code != 404 => return Err(error),
                _ => {}
            }
        }
        Ok(Self(objects))
    }

    /// The trust anchors that a projection selects, as PEM. `None` if nothing matches.
    fn anchors(&self, source: &Value) -> Result<Option<String>, String> {
        let name = text(source, &["name"]);
        if !name.is_empty() {
            let bundle = self.get(&CLUSTER_TRUST_BUNDLES, name);
            return Ok(bundle.map(|bundle| text(bundle, &["spec", "trustBundle"]).to_owned()));
        }
        // Without a selector, nothing matches. An empty one matches all bundles of the signer.
        let selector = &source["labelSelector"];
        if selector.is_null() {
            return Ok(None);
        }
        let signer = text(source, &["signerName"]);
        let mut bundles: Vec<_> = self
            .0
            .iter()
            .filter(|((kind, _), bundle)| {
                *kind == CLUSTER_TRUST_BUNDLES.kind
                    && text(bundle, &["spec", "signerName"]) == signer
            })
            .map(|((_, name), bundle)| (name, bundle))
            .collect();
        bundles.sort_by_key(|(name, _)| *name);
        let mut blocks = Vec::new();
        for (_, bundle) in bundles {
            let labels = at(bundle, &["metadata", "labels"]);
            if !crate::api::matches_labels(selector, labels)? {
                continue;
            }
            for block in pem_blocks(text(bundle, &["spec", "trustBundle"])) {
                if !blocks.contains(&block) {
                    blocks.push(block);
                }
            }
        }
        Ok((!blocks.is_empty()).then(|| blocks.concat()))
    }

    fn get(&self, resource: &'static Resource, name: &str) -> Option<&Value> {
        self.0.get(&(resource.kind, name.to_owned()))
    }

    /// Find the object that a reference names. `None` if it is missing and optional.
    pub(super) fn find(
        &self,
        resource: &'static Resource,
        name: &str,
        reference: &Value,
    ) -> Result<Option<&Value>, String> {
        match self.get(resource, name) {
            None if reference["optional"] != true => {
                Err(format!("{} {name:?} not found", resource.singular))
            }
            object => Ok(object),
        }
    }

    /// Find the volume behind a claim, which is ready to be used by the Pod.
    pub(super) fn claimed(
        &self,
        pod: &Value,
        claim_name: &str,
        is_ephemeral: bool,
    ) -> Result<&Value, String> {
        let claim = self.get(&PERSISTENT_VOLUME_CLAIMS, claim_name);
        let claim =
            claim.ok_or_else(|| format!("persistentvolumeclaim {claim_name:?} not found"))?;
        if is_ephemeral && !is_owned_by(claim, pod) {
            return Err(format!(
                "persistentvolumeclaim {claim_name:?} was not created for this pod"
            ));
        }
        if text(claim, &["status", "phase"]) != "Bound" {
            return Err(format!(
                "persistentvolumeclaim {claim_name:?} is not bound to a volume"
            ));
        }
        let volume_name = text(claim, &["spec", "volumeName"]);
        self.get(&PERSISTENT_VOLUMES, volume_name)
            .ok_or_else(|| format!("persistentvolume {volume_name:?} not found"))
    }

    /// Find the value that a reference with a key names. `None` if it is missing and optional.
    pub(super) fn value(
        &self,
        resource: &'static Resource,
        reference: &Value,
    ) -> Result<Option<Vec<u8>>, String> {
        let (name, key) = (text(reference, &["name"]), text(reference, &["key"]));
        let Some(object) = self.find(resource, name, reference)? else {
            return Ok(None);
        };
        match entry(object, key) {
            None if reference["optional"] != true => Err(missing_key(resource, name, key)),
            value => Ok(value),
        }
    }
}

#[cfg(test)]
impl<const N: usize> From<[(&'static str, &str, Value); N]> for Objects {
    fn from(objects: [(&'static str, &str, Value); N]) -> Self {
        let objects = objects.into_iter();
        Self(
            objects
                .map(|(kind, name, object)| ((kind, name.to_owned()), object))
                .collect(),
        )
    }
}

/// The parts of a path in a volume. The API checks the paths, and this makes sure that no file
/// lands outside the volume or on the names of its versions, which start with "..".
fn inner_parts(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let is_inner = !path.starts_with('/')
        && parts.first().is_some_and(|first| !first.starts_with(".."))
        && !parts.contains(&"..");
    if is_inner {
        Ok(parts)
    } else {
        Err(format!("the path {path:?} is not inside the volume"))
    }
}

/// The PEM blocks in a text, without what is between them.
fn pem_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut block: Option<String> = None;
    for line in text.lines() {
        if line.starts_with("-----BEGIN ") {
            block = Some(String::new());
        }
        if let Some(block) = &mut block {
            block.push_str(line.trim_end());
            block.push('\n');
        }
        if line.starts_with("-----END ")
            && let Some(done) = block.take()
        {
            blocks.push(done);
        }
    }
    blocks
}

fn missing_key(resource: &Resource, name: &str, key: &str) -> String {
    format!("{} {name:?} has no key {key:?}", resource.singular)
}

/// The names of the referenced objects, sorted by type.
fn references(pod: &Value) -> impl Iterator<Item = (&'static Resource, String)> {
    let mut maps = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut add = |source: &Value, map: &str, secret: &str| {
        maps.insert(text(source, &[map, "name"]).to_owned());
        secrets.insert(text(source, &[secret, "name"]).to_owned());
    };
    for container in containers(pod) {
        for source in items(&container["envFrom"]) {
            add(source, "configMapRef", "secretRef");
        }
        for variable in items(&container["env"]) {
            add(&variable["valueFrom"], "configMapKeyRef", "secretKeyRef");
        }
    }
    for volume in generated(pod) {
        add(volume, "configMap", "secret");
        for source in items(at(volume, &["projected", "sources"])) {
            add(source, "configMap", "secret");
        }
    }
    for reference in items(at(pod, &["spec", "imagePullSecrets"])) {
        secrets.insert(text(reference, &["name"]).to_owned());
    }
    for volume in generated(pod) {
        secrets.insert(text(volume, &["secret", "secretName"]).to_owned());
    }
    let maps = maps.into_iter().map(|name| (&CONFIG_MAPS, name));
    let secrets = secrets.into_iter().map(|name| (&SECRETS, name));
    let account = text(pod, &["spec", "serviceAccountName"]).to_owned();
    let has_token = generated(pod)
        .flat_map(|volume| items(at(volume, &["projected", "sources"])))
        .any(|source| !source["serviceAccountToken"].is_null());
    let account = has_token.then_some((&SERVICE_ACCOUNTS, account));
    // Tokens also say where the Pod runs.
    let node = text(pod, &["spec", "nodeName"]).to_owned();
    let node = has_token.then_some((&NODES, node));
    let all = maps.chain(secrets).chain(account).chain(node);
    all.filter(|(_, name)| !name.is_empty())
}

#[derive(Debug, PartialEq, Eq)]
struct File {
    contents: Vec<u8>,
    mode: u32,
}

type Files = BTreeMap<String, File>;

/// Create a volume, or update it if the objects changed.
pub(super) fn write(context: &Context, volume: &Value) -> io::Result<()> {
    let group = at(context.pod, &["spec", "securityContext", "fsGroup"]).as_i64();
    let group = group.and_then(|group| u32::try_from(group).ok());
    let (mut files, missing) = collect(context, volume).map_err(io::Error::other)?;
    if group.is_some() {
        // The group exists to give access to containers without root.
        files.values_mut().for_each(|file| file.mode |= 0o440);
    }
    let directory = spec::volume_directory(context, text(volume, &["name"]));
    replace(&directory, &files, |version| match group {
        Some(group) => context.give(version, group),
        None => Ok(()),
    })?;
    // The other files stay current while a certificate is missing.
    match missing {
        Some(missing) => Err(io::Error::other(missing)),
        None => Ok(()),
    }
}

/// Collect the files of a volume, and fail if a certificate is missing.
#[cfg(test)]
fn files(context: &Context, volume: &Value) -> Result<Files, String> {
    let (files, missing) = collect(context, volume)?;
    missing.map_or(Ok(files), Err)
}

/// Collect the files of a volume, and say which certificate is missing.
fn collect(context: &Context, volume: &Value) -> Result<(Files, Option<String>), String> {
    let mut missing = None;
    let mut files = Files::new();
    let directory = spec::volume_directory(context, text(volume, &["name"]));
    for kind in KINDS {
        let source = &volume[kind];
        if source.is_null() {
            continue;
        }
        let mode = mode(&source["defaultMode"]).unwrap_or(DEFAULT_MODE);
        if kind != "projected" {
            add_source(context, &mut files, kind, source, mode)?;
            continue;
        }
        for (index, source) in items(&source["sources"]).iter().enumerate() {
            let kinds = source.as_object().into_iter().flatten();
            for (kind, source) in kinds.filter(|(_, source)| !source.is_null()) {
                if kind == "podCertificate" {
                    let name = format!("{}-{index}", text(volume, &["name"]));
                    match certificates::files(&context.directory, &name, source) {
                        Ok(certificate) => {
                            for (path, contents) in certificate {
                                files.insert(path, File { contents, mode });
                            }
                        }
                        Err(error) => {
                            // Running containers keep the last certificate.
                            for path in certificates::paths(source) {
                                if let Ok(contents) = fs::read(directory.join(CURRENT).join(path)) {
                                    files.insert(path.to_owned(), File { contents, mode });
                                }
                            }
                            missing = Some(error);
                        }
                    }
                    continue;
                }
                if kind == "serviceAccountToken" {
                    let path = text(source, &["path"]);
                    let file = directory.join(inner_parts(path)?.join("/"));
                    let contents = token(context, source, &file)?.into_bytes();
                    files.insert(path.to_owned(), File { contents, mode });
                    continue;
                }
                add_source(context, &mut files, kind, source, mode)?;
            }
        }
    }
    Ok((files, missing))
}

fn mode(value: &Value) -> Option<u32> {
    u32::try_from(value.as_i64()?).ok()
}

fn add_source(
    context: &Context,
    files: &mut Files,
    kind: &str,
    source: &Value,
    default_mode: u32,
) -> Result<(), String> {
    let resource = match kind {
        "configMap" => &CONFIG_MAPS,
        "secret" => &SECRETS,
        "downwardAPI" => {
            for item in items(&source["items"]) {
                let path = text(item, &["path"]);
                let contents = information(context, item)
                    .ok_or_else(|| format!("the field for {path:?} is not supported"))?;
                let mode = mode(&item["mode"]).unwrap_or(default_mode);
                let contents = contents.into_bytes();
                files.insert(path.to_owned(), File { contents, mode });
            }
            return Ok(());
        }
        "clusterTrustBundle" => {
            let path = text(source, &["path"]).to_owned();
            let contents = match context.objects.anchors(source)? {
                Some(anchors) => anchors.into_bytes(),
                None if source["optional"] == true => Vec::new(),
                None => {
                    let detail = match text(source, &["name"]) {
                        "" => format!(
                            "no trust bundle of signer {:?} matches",
                            text(source, &["signerName"])
                        ),
                        name => format!("clustertrustbundle {name:?} not found"),
                    };
                    return Err(detail);
                }
            };
            let mode = default_mode;
            files.insert(path, File { contents, mode });
            return Ok(());
        }
        _ => return Err(format!("the source {kind} is not supported yet")),
    };
    // The field has another name in volumes of the type `secret`.
    let name = match text(source, &["secretName"]) {
        "" => text(source, &["name"]),
        name => name,
    };
    let Some(object) = context.objects.find(resource, name, source)? else {
        return Ok(());
    };
    if items(&source["items"]).is_empty() {
        for (key, contents) in entries(object) {
            let mode = default_mode;
            files.insert(key.to_owned(), File { contents, mode });
        }
    }
    for item in items(&source["items"]) {
        let key = text(item, &["key"]);
        let mode = mode(&item["mode"]).unwrap_or(default_mode);
        match entry(object, key) {
            Some(contents) => {
                let path = text(item, &["path"]).to_owned();
                files.insert(path, File { contents, mode });
            }
            None if source["optional"] == true => {}
            None => return Err(missing_key(resource, name, key)),
        }
    }
    Ok(())
}

/// The token in `file`, or a new one if that is missing or too old.
fn token(context: &Context, source: &Value, file: &Path) -> Result<String, String> {
    let name = text(context.pod, &["spec", "serviceAccountName"]);
    let account = context.objects.find(&SERVICE_ACCOUNTS, name, source)?;
    let audience = text(source, &["audience"]);
    let grant = Grant {
        account: account.unwrap_or(&Value::Null),
        bound: Some(context.pod),
        node: context
            .objects
            .get(&NODES, text(context.pod, &["spec", "nodeName"])),
        audiences: match audience {
            "" => Vec::new(),
            audience => vec![audience.to_owned()],
        },
        lifetime: source["expirationSeconds"].as_i64().map(Duration::seconds),
    };
    let now = OffsetDateTime::now_utc();
    let existing = fs::read_to_string(file).ok();
    match existing.filter(|token| context.tokens.is_fresh(token, &grant, now)) {
        Some(token) => Ok(token),
        None => context
            .tokens
            .issue(&grant, now)
            .map_err(|error| error.message),
    }
}

/// The contents of a file that describes the Pod.
fn information(context: &Context, item: &Value) -> Option<String> {
    if !item["resourceFieldRef"].is_null() {
        return spec::resource_field(context, &Value::Null, &item["resourceFieldRef"]);
    }
    let path = text(item, &["fieldRef", "fieldPath"]);
    let Some(list @ ("labels" | "annotations")) = path.strip_prefix("metadata.") else {
        return spec::field(context, path);
    };
    let entries = at(context.pod, &["metadata", list]).as_object();
    let lines: BTreeMap<_, _> = entries.into_iter().flatten().collect();
    // JSON strings are quoted like the values in upstream Kubernetes.
    let lines = lines.iter().map(|(key, value)| format!("{key}={value}"));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// Make `files` the contents of a volume, unless they already are. `prepare` gets the directory
/// with the new version before containers can see it.
fn replace(
    directory: &Path,
    files: &Files,
    prepare: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let current = directory.join(CURRENT);
    if read(&current).is_ok_and(|existing| existing == *files) {
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    set_mode(directory, 0o755)?;

    let version = format!("..{}", uuid::Uuid::new_v4());
    let target = directory.join(&version);
    fs::create_dir(&target)?;
    set_mode(&target, 0o755)?;
    for (path, file) in files {
        let mut parent = target.clone();
        let mut parts = inner_parts(path).map_err(io::Error::other)?;
        let name = parts.pop().unwrap_or_default();
        for part in parts {
            parent.push(part);
            if !parent.is_dir() {
                fs::create_dir(&parent)?;
                set_mode(&parent, 0o755)?;
            }
        }
        let path = parent.join(name);
        fs::write(&path, &file.contents)?;
        set_mode(&path, file.mode)?;
    }
    prepare(&target)?;

    // Renaming replaces the old link in one step.
    let link = directory.join("..data_tmp");
    match fs::remove_file(&link) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    symlink(&version, &link)?;
    fs::rename(&link, &current)?;

    let names: BTreeSet<_> = files
        .keys()
        .filter_map(|path| path.split('/').find(|part| !part.is_empty()))
        .collect();
    for name in &names {
        let link = directory.join(name);
        if fs::symlink_metadata(&link).is_err() {
            symlink(Path::new(CURRENT).join(name), link)?;
        }
    }
    // Also remove what an interrupted update left behind. Other directories are mount points.
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == CURRENT || name == version || names.contains(name.as_ref()) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            fs::remove_file(entry.path())?;
        } else if name.starts_with("..") {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Find the directories inside of volumes where containers mount other volumes. These volumes are
/// read-only, so that the runtime cannot create the directories itself.
pub(super) fn mount_points(pod: &Value) -> BTreeSet<(String, PathBuf)> {
    let mut points = BTreeSet::new();
    let generated: Vec<_> = generated(pod).map(|volume| &volume["name"]).collect();
    for container in containers(pod) {
        let mounts = items(at(container, &["volumeMounts"]));
        let path = |mount: &Value| PathBuf::from(text(mount, &["mountPath"]));
        for inner in mounts {
            let inner = path(inner);
            let outer = mounts.iter().filter(|outer| {
                let outer = path(outer);
                inner != outer && inner.starts_with(outer)
            });
            let Some(outer) = outer.max_by_key(|outer| path(outer).components().count()) else {
                continue;
            };
            let has_sub_path = ["subPath", "subPathExpr"]
                .iter()
                .any(|key| !text(outer, &[key]).is_empty());
            let relative = inner.strip_prefix(path(outer)).unwrap_or(&inner);
            let is_safe = relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if generated.contains(&&outer["name"]) && !has_sub_path && is_safe {
                let name = text(outer, &["name"]).to_owned();
                points.insert((name, relative.to_owned()));
            }
        }
    }
    points
}

/// Create the directories that [`mount_points`] finds.
pub(super) fn create_mount_point(volume: &Path, point: &Path) -> io::Result<()> {
    let mut directory = volume.to_owned();
    for part in point.components() {
        directory.push(part);
        if !directory.exists() {
            fs::create_dir(&directory)?;
            set_mode(&directory, 0o755)?;
        }
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Read the files in a directory and the directories below.
fn read(directory: &Path) -> io::Result<Files> {
    let mut files = Files::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            for (path, file) in read(&entry.path())? {
                files.insert(format!("{name}/{path}"), file);
            }
        } else {
            let mode = entry.metadata()?.permissions().mode() & 0o777;
            let contents = fs::read(entry.path())?;
            files.insert(name, File { contents, mode });
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::auth::Issuer;

    fn objects() -> Objects {
        let map = json!({"kind": "ConfigMap", "data": {"app.conf": "a=1", "mode": "fast"}});
        let secret = json!({"kind": "Secret", "data": {"password": "aHVudGVyMg=="}});
        Objects::from([("ConfigMap", "app", map), ("Secret", "login", secret)])
    }

    fn context<'a>(pod: &'a Value, directory: &Path) -> Context<'a> {
        Context {
            pod,
            directory: directory.to_owned(),
            host_address: String::new(),
            pod_address: String::new(),
            capacity: &Value::Null,
            systemd: true,
            resolver: String::new(),
            namespace: None,
            objects: objects(),
            network: Default::default(),
            tokens: Arc::new(Issuer::random()),
        }
    }

    fn collect(volume: &Value) -> Result<Vec<(String, String, u32)>, String> {
        let pod = json!({"metadata": {"name": "web", "labels": {"b": "x\"y", "a": "1"}}});
        let files = files(&context(&pod, Path::new("/pods/1")), volume)?;
        let entries = files.into_iter().map(|(path, file)| {
            let contents = String::from_utf8(file.contents).expect("text");
            (path, contents, file.mode)
        });
        Ok(entries.collect())
    }

    fn file(path: &str, contents: &str, mode: u32) -> (String, String, u32) {
        (path.to_owned(), contents.to_owned(), mode)
    }

    #[test]
    fn volumes_contain_the_entries_of_objects() {
        let map = json!({"configMap": {"name": "app", "defaultMode": 0o600}});
        assert_eq!(
            collect(&map),
            Ok(vec![
                file("app.conf", "a=1", 0o600),
                file("mode", "fast", 0o600)
            ])
        );
        let projected = json!({"projected": {"defaultMode": 0o444, "sources": [
            {"configMap": {"name": "app", "items": [
                {"key": "mode", "path": "etc/mode", "mode": 0o400},
            ]}},
            {"secret": {"name": "login"}},
            {"downwardAPI": {"items": [
                {"path": "labels", "fieldRef": {"fieldPath": "metadata.labels"}},
                {"path": "name", "fieldRef": {"fieldPath": "metadata.name"}},
            ]}},
        ]}});
        assert_eq!(
            collect(&projected),
            Ok(vec![
                file("etc/mode", "fast", 0o400),
                file("labels", "a=\"1\"\nb=\"x\\\"y\"", 0o444),
                file("name", "web", 0o444),
                file("password", "hunter2", 0o444),
            ])
        );
    }

    #[test]
    fn missing_objects_and_keys_are_errors_unless_optional() {
        for (source, message) in [
            (json!({"secretName": "other"}), "secret \"other\" not found"),
            (
                json!({"secretName": "login", "items": [{"key": "user", "path": "user"}]}),
                "secret \"login\" has no key \"user\"",
            ),
        ] {
            let mut volume = json!({"secret": source});
            assert_eq!(collect(&volume), Err(message.to_owned()));
            volume["secret"]["optional"] = true.into();
            assert_eq!(collect(&volume), Ok(Vec::new()));
        }
        let token = json!({"projected": {"sources": [{"serviceAccountToken": {"path": "a"}}]}});
        assert!(collect(&token).is_err());
    }

    #[test]
    fn all_references_are_found() {
        let pod = json!({"spec": {
            "initContainers": [{"envFrom": [{"secretRef": {"name": "a"}}]}],
            "containers": [{"env": [
                {"name": "X", "value": "y"},
                {"name": "Y", "valueFrom": {"configMapKeyRef": {"name": "b", "key": "k"}}},
            ]}],
            "volumes": [
                {"name": "1", "secret": {"secretName": "c"}},
                {"name": "2", "projected": {"sources": [{"configMap": {"name": "d"}}]}},
                {"name": "3", "emptyDir": {}},
            ],
        }});
        let found: Vec<_> = references(&pod)
            .map(|(resource, name)| format!("{}/{name}", resource.singular))
            .collect();
        assert_eq!(
            found,
            ["configmap/b", "configmap/d", "secret/a", "secret/c"]
        );
    }

    #[test]
    fn volumes_inside_of_others_need_a_directory() {
        let pod = json!({"spec": {
            "volumes": [
                {"name": "config", "configMap": {"name": "a"}},
                {"name": "data", "emptyDir": {}},
            ],
            "containers": [{"volumeMounts": [
                {"name": "config", "mountPath": "/etc/app"},
                {"name": "data", "mountPath": "/etc/app/extra/data"},
                {"name": "config", "mountPath": "/etc/app/extra/data/config"},
                {"name": "data", "mountPath": "/etc/application"},
            ]}],
        }});
        let expected = ("config".to_owned(), PathBuf::from("extra/data"));
        assert_eq!(mount_points(&pod), BTreeSet::from([expected]));

        // Updates keep the directory.
        let directory = tempfile::tempdir().expect("create temp directory");
        fs::create_dir(directory.path().join("extra")).expect("create");
        replace(directory.path(), &Files::new(), |_| Ok(())).expect("replace");
        assert!(directory.path().join("extra").is_dir());
    }

    #[test]
    fn files_are_replaced_together() {
        let parent = tempfile::tempdir().expect("create temp directory");
        let directory = parent.path().join("volume");
        let update = |files: &[(&str, &str)]| {
            let files = files.iter().map(|(path, contents)| {
                let contents = contents.as_bytes().to_vec();
                (
                    path.to_string(),
                    File {
                        contents,
                        mode: 0o640,
                    },
                )
            });
            replace(&directory, &files.collect(), |_| Ok(())).expect("replace");
            fs::read_link(directory.join(CURRENT)).expect("read link")
        };
        let read = |path: &str| fs::read_to_string(directory.join(path)).ok();
        let first = update(&[("a", "1"), ("dir/b", "2")]);
        assert_eq!(read("a").as_deref(), Some("1"));
        assert_eq!(read("dir/b").as_deref(), Some("2"));
        assert_eq!(
            fs::read_link(directory.join("a")).expect("link"),
            PathBuf::from("..data/a")
        );
        // Programs that watch the files must not see changes without a reason.
        assert_eq!(update(&[("a", "1"), ("dir/b", "2")]), first);

        // An interrupted update left these behind.
        fs::create_dir(directory.join("..old")).expect("create");
        symlink("..old", directory.join("..data_tmp")).expect("link");
        let second = update(&[("a", "3"), ("c", "4")]);
        assert_ne!(first, second);
        assert_eq!(read("a").as_deref(), Some("3"));
        let mut names: Vec<_> = fs::read_dir(&directory)
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("name")
            })
            .collect();
        names.sort();
        let second = second.to_string_lossy().into_owned();
        let mut expected = vec![second, "..data".to_owned(), "a".to_owned(), "c".to_owned()];
        expected.sort();
        assert_eq!(names, expected);
        let mode = fs::metadata(directory.join("a")).expect("metadata");
        assert_eq!(mode.permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn files_stay_inside_the_volume() {
        let directory = tempfile::tempdir().expect("directory");
        let volume = directory.path().join("volume");
        let contents = b"x".to_vec();
        for path in ["../outside", "a/../../outside", "/outside", ".", "..data"] {
            let files = Files::from([(
                path.to_owned(),
                File {
                    contents: contents.clone(),
                    mode: 0o644,
                },
            )]);
            assert!(replace(&volume, &files, |_| Ok(())).is_err(), "{path}");
        }
        assert!(!directory.path().join("outside").exists());
        let files = Files::from([(
            "./a/./b".to_owned(),
            File {
                contents,
                mode: 0o644,
            },
        )]);
        replace(&volume, &files, |_| Ok(())).expect("inner path");
        assert!(volume.join("..data/a/b").exists());
    }

    #[test]
    fn trust_bundles_are_selected_by_name_or_signer() {
        let pem = |name: &str| {
            format!("-----BEGIN CERTIFICATE-----\n{name}\n-----END CERTIFICATE-----\n")
        };
        let bundle = |signer: &str, labels: Value, anchors: String| {
            json!({"metadata": {"labels": labels},
                "spec": {"signerName": signer, "trustBundle": anchors}})
        };
        let pod = json!({"metadata": {"name": "web"}});
        let mut context = context(&pod, Path::new("/pods/1"));
        context.objects = Objects::from([
            (
                "ClusterTrustBundle",
                "plain",
                bundle("", json!({}), pem("p")),
            ),
            (
                "ClusterTrustBundle",
                "s:a",
                bundle("s/x", json!({"live": "true"}), pem("a")),
            ),
            (
                "ClusterTrustBundle",
                "s:b",
                bundle("s/x", json!({}), format!("{}{}", pem("b"), pem("a"))),
            ),
        ]);
        let read = |source: Value| {
            let volume = json!({"projected": {"sources": [{"clusterTrustBundle": source}]}});
            files(&context, &volume).map(|files| {
                let file = &files["ca.pem"];
                (
                    String::from_utf8(file.contents.clone()).expect("text"),
                    file.mode,
                )
            })
        };
        assert_eq!(
            read(json!({"name": "plain", "path": "ca.pem"})),
            Ok((pem("p"), 0o644))
        );
        let all = json!({"signerName": "s/x", "labelSelector": {}, "path": "ca.pem"});
        assert_eq!(read(all), Ok((format!("{}{}", pem("a"), pem("b")), 0o644)));
        let live = json!({"signerName": "s/x", "path": "ca.pem",
            "labelSelector": {"matchLabels": {"live": "true"}}});
        assert_eq!(read(live), Ok((pem("a"), 0o644)));
        // Without a selector nothing matches.
        let none = json!({"signerName": "s/x", "path": "ca.pem"});
        assert!(read(none).is_err());
        let optional = json!({"signerName": "s/x", "path": "ca.pem", "optional": true});
        assert_eq!(read(optional), Ok((String::new(), 0o644)));
        assert!(read(json!({"name": "missing", "path": "ca.pem"})).is_err());
    }

    #[test]
    fn tokens_stay_until_they_are_old() {
        let directory = tempfile::tempdir().expect("directory");
        let metadata = json!({"name": "web", "namespace": "demo", "uid": "1"});
        let spec = json!({"serviceAccountName": "default"});
        let pod = json!({"kind": "Pod", "metadata": metadata, "spec": spec});
        let account = json!({"kind": "ServiceAccount", "metadata": metadata});
        let mut context = context(&pod, directory.path());
        context.objects = Objects::from([("ServiceAccount", "default", account)]);
        let source = json!({"path": "token", "expirationSeconds": 600});
        let sources = json!([{"serviceAccountToken": source}]);
        let volume = json!({"name": "access", "projected": {"sources": sources}});
        let read = || {
            write(&context, &volume).expect("write");
            let file = directory.path().join("volumes/access/token");
            fs::read_to_string(file).expect("token")
        };
        let token = read();
        assert_eq!(token.split('.').count(), 3);
        assert_eq!(read(), token);

        // Tokens of another key are not valid any more.
        context.tokens = Arc::new(Issuer::random());
        write(&context, &volume).expect("write");
        let file = directory.path().join("volumes/access/token");
        assert_ne!(fs::read_to_string(file).expect("token"), token);
    }
}
