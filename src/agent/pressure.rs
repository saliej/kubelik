//! Keeps the machine usable when its disk or memory gets full.
//!
//! Unused images go first, and then the Pods that use much more than they asked for. The limits are
//! smaller than upstream, because personal machines have large disks that are often almost full.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::statvfs;
use serde_json::{Value, json};
use tokio::time::sleep;
use tracing::{info, warn};

use super::cri::v1;
use super::worker::{Identity, send_event};
use super::{CRITICAL, Error, Node, blocking, logs, node};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, text};
use crate::api::pod::{containers, totals};
use crate::api::{
    ApiError, FieldValidation, NODES, Part, PatchType, Registry, Scope, quantity, quantity_text,
};
use crate::controllers::EventKind;
use crate::tree;

const INTERVAL: Duration = Duration::from_secs(10);
/// How often the files of Pods with limits are measured.
const MEASURE: Duration = Duration::from_secs(60);
/// A condition stays for this long after its reason is gone, so that Pods do not return too early.
const HOLD: Duration = Duration::from_secs(60);
/// Images are not removed so soon after they appeared, because their Pod can still be on its way.
const MIN_IMAGE_AGE: Duration = Duration::from_secs(120);
/// Ending a Pod that uses less would not help.
const MIN_GAIN: f64 = 64.0 * MIB;
/// Like upstream.
const MIN_MEMORY: u64 = 100 * 1024 * 1024;
/// The last part of the inodes, as a percentage.
const MIN_INODES: u64 = 5;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: u64 = 1024 * 1024 * 1024;

pub(super) const DISK: &str = "ephemeral-storage";
const MEMORY: &str = "memory";

/// Why a Pod has to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Eviction {
    pub(super) message: String,
    /// Whether removing its files is the purpose.
    pub(super) frees_disk: bool,
}

/// The free space of a disk, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Space {
    total: u64,
    available: u64,
    /// Whether only few files can be created.
    few_inodes: bool,
}

/// How much space should be free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    /// Below this, Pods have to end.
    evict: u64,
    /// Below this, images are removed.
    collect: u64,
    /// Removing images stops here.
    enough: u64,
}

impl Limits {
    fn new(total: u64) -> Self {
        let part = |percent: u64, limit: u64| (total / 100 * percent).min(limit * GIB);
        Self {
            evict: part(5, 2),
            collect: part(10, 10),
            enough: part(15, 15),
        }
    }
}

/// The free space at which Pods have to end, and at which images are removed.
pub(crate) fn disk_limits(total: u64) -> (u64, u64) {
    let limits = Limits::new(total);
    (limits.evict, limits.collect)
}

impl Space {
    fn read(path: &Path) -> io::Result<Self> {
        let stat = statvfs(path)?;
        // Some file systems have no limit.
        let few_inodes =
            stat.f_files > 0 && stat.f_favail < stat.f_files.saturating_mul(MIN_INODES) / 100;
        Ok(Self {
            total: stat.f_blocks * stat.f_frsize,
            available: stat.f_bavail * stat.f_frsize,
            few_inodes,
        })
    }

    fn is_critical(&self) -> bool {
        self.available < Limits::new(self.total).evict || self.few_inodes
    }
}

/// The memory that programs can still get, in bytes.
fn available_memory(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let amount: u64 = line.split_ascii_whitespace().next()?.parse().ok()?;
    Some(amount * 1024)
}

/// How much disk space a Pod uses that is free again after its end, in bytes.
#[derive(Debug, Default)]
struct Files {
    /// The changed files and the output of each container.
    containers: BTreeMap<String, u64>,
    volumes: BTreeMap<String, u64>,
}

impl Files {
    #[expect(clippy::cast_precision_loss, reason = "sizes are far below the limit")]
    fn total(&self) -> f64 {
        self.containers
            .values()
            .chain(self.volumes.values())
            .sum::<u64>() as f64
    }
}

fn is_on_disk(volume: &Value) -> bool {
    !volume["emptyDir"].is_null() && text(volume, &["emptyDir", "medium"]).is_empty()
}

/// Whether the disk space of a Pod has a limit.
fn has_limits(pod: &Value) -> bool {
    containers(pod).any(|container| !at(container, &["resources", "limits", DISK]).is_null())
        || items(at(pod, &["spec", "volumes"]))
            .iter()
            .any(|volume| is_on_disk(volume) && !at(volume, &["emptyDir", "sizeLimit"]).is_null())
}

/// Find a limit that a Pod exceeds. The messages are those of upstream.
#[expect(clippy::cast_precision_loss, reason = "sizes are far below the limit")]
fn exceeded(pod: &Value, files: &Files) -> Option<String> {
    for volume in items(at(pod, &["spec", "volumes"])) {
        let limit = at(volume, &["emptyDir", "sizeLimit"]);
        let used = files.volumes.get(name_of(volume)).copied();
        if let (Some(size), Some(used)) = (quantity(limit), used)
            && size > 0.0
            && used as f64 > size
        {
            return Some(format!(
                "Usage of EmptyDir volume {:?} exceeds the limit {limit}. ",
                name_of(volume)
            ));
        }
    }
    let running: Vec<_> = items(at(pod, &["spec", "containers"])).iter().collect();
    let limit_of = |container: &Value| quantity(at(container, &["resources", "limits", DISK]));
    if running
        .iter()
        .all(|container| limit_of(container).is_some())
    {
        let limit = totals(pod, "limits").get(DISK).copied().unwrap_or(0.0);
        if files.total() > limit {
            return Some(format!(
                "Pod ephemeral local storage usage exceeds the total limit of containers {}. ",
                quantity_text(DISK, limit)
            ));
        }
    }
    containers(pod).find_map(|container| {
        let limit = limit_of(container)?;
        let used = files.containers.get(name_of(container)).copied()?;
        (used as f64 > limit).then(|| {
            format!(
                "Container {} exceeded its local ephemeral storage limit {}. ",
                name_of(container),
                at(container, &["resources", "limits", DISK])
            )
        })
    })
}

fn name_of(part: &Value) -> &str {
    text(part, &["name"])
}

fn uid(pod: &Value) -> &str {
    text(pod, &["metadata", "uid"])
}

/// Select the Pod whose end helps the most: first those that use more than they asked for, then
/// those with a low priority, and then the one that exceeds its request the most.
fn select<'a>(pods: &'a [Value], resource: &str, used: &HashMap<String, f64>) -> Option<&'a Value> {
    let excess = |pod: &Value| {
        let request = totals(pod, "requests").get(resource).copied();
        used.get(uid(pod)).copied().unwrap_or(0.0) - request.unwrap_or(0.0)
    };
    let priority = |pod: &Value| at(pod, &["spec", "priority"]).as_i64().unwrap_or(0);
    pods.iter()
        .filter(|pod| {
            priority(pod) < CRITICAL && used.get(uid(pod)).is_some_and(|used| *used >= MIN_GAIN)
        })
        .max_by(|a, b| {
            let (left, right) = (excess(a), excess(b));
            (left > 0.0)
                .cmp(&(right > 0.0))
                .then(priority(b).cmp(&priority(a)))
                .then(left.total_cmp(&right))
        })
}

/// When each image was seen for the first time, and when something used it for the last time.
#[derive(Default)]
struct Images(HashMap<String, (Instant, Instant)>);

impl Images {
    /// Find images that nothing uses. The one that was not used for the longest time comes first.
    fn unused<'a>(
        &mut self,
        present: &'a [v1::Image],
        used: &HashSet<String>,
        now: Instant,
    ) -> Vec<&'a v1::Image> {
        self.0
            .retain(|id, _| present.iter().any(|image| image.id == *id));
        let mut unused = Vec::new();
        for image in present {
            let names = [&image.id].into_iter();
            let names = names.chain(&image.repo_tags).chain(&image.repo_digests);
            let is_used = image.pinned || names.clone().any(|name| used.contains(name));
            let (first, last) = self.0.entry(image.id.clone()).or_insert((now, now));
            if is_used {
                *last = now;
            } else if now.duration_since(*first) >= MIN_IMAGE_AGE {
                unused.push(image);
            }
        }
        unused.sort_by_key(|image| self.0[&image.id].1);
        unused
    }
}

/// How an image is written in a Pod can differ from its full name.
fn full_name(image: &str) -> String {
    let (host, path) = match image.split_once('/') {
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => (host, path),
        Some(_) => ("docker.io", image),
        None => return full_name(&format!("docker.io/library/{image}")),
    };
    let last = path.rsplit('/').next().unwrap_or(path);
    let tag = if last.contains([':', '@']) {
        ""
    } else {
        ":latest"
    };
    format!("{host}/{path}{tag}")
}

/// Watch the disk and the memory until something unexpected happens.
pub(super) async fn watch(node: Arc<Node>) -> Result<Infallible, Error> {
    let mut images = Images::default();
    let mut measured = Instant::now();
    let mut low_disk = Hold::default();
    let mut low_memory = Hold::default();
    let mut few_memory_before = false;
    loop {
        sleep(INTERVAL).await;
        let mut space = Space::read(&node.pods)?;
        let limits = Limits::new(space.total);
        // Also remembers which images are used.
        let unused = unused_images(&node, &mut images).await?;
        if space.available < limits.collect || space.few_inodes {
            space = collect(&node, &unused, limits).await?;
        }
        let memory = available_memory(&fs::read_to_string("/proc/meminfo")?);
        let few_memory = memory.is_some_and(|memory| memory < MIN_MEMORY);
        // Peaks happen, and the kernel can still free something.
        let is_low = few_memory && few_memory_before;
        few_memory_before = few_memory;

        let conditions = [
            ("DiskPressure", low_disk.update(space.is_critical())),
            ("MemoryPressure", low_memory.update(is_low)),
        ];
        let (registry, own_name) = (node.registry.clone(), node.name.clone());
        blocking(move || report(&registry, &own_name, conditions)).await?;

        let is_measuring = measured.elapsed() >= MEASURE;
        if is_measuring {
            measured = Instant::now();
        }
        if !(is_measuring || space.is_critical() || is_low) || !node.evictions().is_empty() {
            continue;
        }
        let mut pods = super::list(&node, &node.name).await?;
        pods.retain(|pod| {
            !is_deleting(pod) && !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
        });
        if is_measuring || space.is_critical() {
            let files = measure(&node, &pods, space.is_critical()).await?;
            let mut is_enough = false;
            for (pod, files) in pods.iter().zip(&files) {
                if let Some(message) = exceeded(pod, files) {
                    is_enough = true;
                    evict(&node, pod, message, true);
                }
            }
            if space.is_critical() && !is_enough {
                let used = pods.iter().zip(&files);
                let used = used.map(|(pod, files)| (uid(pod).to_owned(), files.total()));
                evict_one(&node, &pods, DISK, &used.collect());
            }
        }
        if is_low {
            evict_one(&node, &pods, MEMORY, &memory_usage(&node).await?);
        }
    }
}

/// A state that lasts a while longer than its reason.
#[derive(Default)]
struct Hold(Option<Instant>);

impl Hold {
    fn update(&mut self, is_true: bool) -> bool {
        if is_true {
            self.0 = Some(Instant::now());
        }
        self.0.is_some_and(|last| last.elapsed() < HOLD)
    }
}

/// Find images that no Pod and no container uses.
async fn unused_images(node: &Arc<Node>, images: &mut Images) -> Result<Vec<v1::Image>, Error> {
    let present = node.client.images().await?;
    let mut used: HashSet<String> = node.kept_images.iter().cloned().collect();
    for pod in super::list(node, &node.name).await? {
        used.extend(containers(&pod).map(|container| full_name(text(container, &["image"]))));
    }
    used.extend(node.client.used_images().await?);
    let unused = images.unused(&present, &used, Instant::now());
    Ok(unused.into_iter().cloned().collect())
}

/// Remove images until there is enough space.
async fn collect(node: &Arc<Node>, unused: &[v1::Image], limits: Limits) -> Result<Space, Error> {
    let mut space = Space::read(&node.pods)?;
    for image in unused {
        if space.available >= limits.enough && !space.few_inodes {
            break;
        }
        let shown = image.repo_tags.first().unwrap_or(&image.id);
        match node.client.remove_image(&image.id).await {
            Ok(()) => info!("removed the unused image {shown}, because the disk is almost full"),
            Err(status) => warn!("cannot remove the image {shown}: {}", status.message()),
        }
        // The runtime removes the files a moment later.
        sleep(Duration::from_secs(1)).await;
        space = Space::read(&node.pods)?;
    }
    Ok(space)
}

/// Measure the files of Pods, or only of those with limits.
async fn measure(node: &Arc<Node>, pods: &[Value], all: bool) -> Result<Vec<Files>, Error> {
    let mut layers = HashMap::new();
    if all || pods.iter().any(has_limits) {
        layers = node.client.changed_files().await?;
    }
    let (node, pods) = (node.clone(), pods.to_vec());
    let work = move || {
        let usage = |path: &Path| {
            if !path.exists() {
                return 0;
            }
            let result = match &node.namespace {
                Some(namespace) => namespace.disk_usage(path),
                None => tree::disk_usage(path),
            };
            // Files can disappear in the meantime.
            result.unwrap_or(0)
        };
        let files = pods.iter().map(|pod| {
            let mut files = Files::default();
            if !all && !has_limits(pod) {
                return files;
            }
            let directory = node.pods.join(uid(pod));
            for container in containers(pod) {
                let container = name_of(container).to_owned();
                let key = (uid(pod).to_owned(), container.clone());
                let layer = layers.get(&key).copied().unwrap_or(0);
                let output = usage(&logs::directory(&directory, &container));
                files.containers.insert(container, layer + output);
            }
            for volume in items(at(pod, &["spec", "volumes"])) {
                if is_on_disk(volume) {
                    let name = name_of(volume);
                    let used = usage(&directory.join("volumes").join(name));
                    files.volumes.insert(name.to_owned(), used);
                }
            }
            files
        });
        files.collect()
    };
    Ok(tokio::task::spawn_blocking(work).await?)
}

/// The memory of each Pod by its UID, in bytes.
#[expect(clippy::cast_precision_loss, reason = "sizes are far below the limit")]
async fn memory_usage(node: &Node) -> Result<HashMap<String, f64>, Error> {
    let mut used: HashMap<String, f64> = HashMap::new();
    for container in node.client.container_usage().await? {
        *used.entry(container.pod).or_default() += container.counter.memory as f64;
    }
    Ok(used)
}

fn evict(node: &Node, pod: &Value, message: String, frees_disk: bool) {
    warn!("pod {} has to end: {}", name(pod), message.trim_end());
    let eviction = Eviction {
        message,
        frees_disk,
    };
    node.evictions().insert(uid(pod).to_owned(), eviction);
    node.evicting.notify_one();
}

fn evict_one(node: &Arc<Node>, pods: &[Value], resource: &str, used: &HashMap<String, f64>) {
    let Some(pod) = select(pods, resource, used) else {
        warn!("the node has too little {resource}, but no pod uses much of it");
        return;
    };
    let message = format!(
        "The node was low on resource: {resource}. The pod was using {} MiB, request is {}. ",
        (used.get(uid(pod)).copied().unwrap_or(0.0) / MIB).round(),
        quantity_text(
            resource,
            totals(pod, "requests")
                .get(resource)
                .copied()
                .unwrap_or(0.0)
        )
    );
    evict(node, pod, message, resource == DISK);
}

fn nodes() -> Scope {
    Scope {
        resource: &NODES,
        namespace: None,
    }
}

/// Show conditions in the node, and keep new Pods away.
fn report(
    registry: &Registry,
    node_name: &str,
    conditions: [(&str, bool); 2],
) -> Result<(), ApiError> {
    let node = registry.get(&nodes(), node_name)?;
    // First, because the changes below give the node a new version.
    update_taints(registry, &node, conditions)?;
    let present = items(at(&node, &["status", "conditions"]));
    let mut changes = Vec::new();
    for (kind, is_true) in conditions {
        let status = if is_true { "True" } else { "False" };
        let previous = present.iter().find(|condition| condition["type"] == kind);
        if previous.is_some_and(|previous| previous["status"] == status) {
            continue;
        }
        let (reason, message) = match (kind, is_true) {
            ("DiskPressure", true) => ("KubeletHasDiskPressure", "the disk is almost full"),
            ("DiskPressure", false) => ("KubeletHasNoDiskPressure", "the disk has free space"),
            (_, true) => ("KubeletHasInsufficientMemory", "the memory is almost full"),
            (_, false) => ("KubeletHasSufficientMemory", "the node has free memory"),
        };
        if is_true {
            warn!("{message}");
        } else if previous.is_some() {
            info!("{message}");
        }
        let now = now_timestamp();
        changes.push(json!({
            "type": kind,
            "status": status,
            "reason": reason,
            "message": message,
            "lastHeartbeatTime": now,
            "lastTransitionTime": now,
        }));
    }
    if !changes.is_empty() {
        let patch = json!({"status": {"conditions": changes}});
        node::patch_status(registry, node_name, &patch)?;
    }
    Ok(())
}

/// Keep new Pods away while the node has too little of something.
fn update_taints(
    registry: &Registry,
    node: &Value,
    conditions: [(&str, bool); 2],
) -> Result<(), ApiError> {
    let taints = items(at(node, &["spec", "taints"]));
    let is_own = |taint: &Value| {
        [
            "node.kubernetes.io/disk-pressure",
            "node.kubernetes.io/memory-pressure",
        ]
        .contains(&text(taint, &["key"]))
    };
    let mut wanted: Vec<_> = taints
        .iter()
        .filter(|taint| !is_own(taint))
        .cloned()
        .collect();
    for ((_, is_true), kind) in conditions.iter().zip(["disk", "memory"]) {
        if *is_true {
            let key = format!("node.kubernetes.io/{kind}-pressure");
            wanted.push(json!({"key": key, "effect": "NoSchedule"}));
        }
    }
    let key = |taint: &Value| text(taint, &["key"]).to_owned();
    if taints.iter().map(key).collect::<HashSet<_>>() == wanted.iter().map(key).collect() {
        return Ok(());
    }
    let version = &node["metadata"]["resourceVersion"];
    let patch = json!({"metadata": {"resourceVersion": version}, "spec": {"taints": wanted}});
    let validation = FieldValidation::Ignore;
    let kind = PatchType::Merge;
    match registry.patch(&nodes(), name(node), Part::Main, kind, &patch, validation) {
        // Somebody else changed the node. The next pass repeats this.
        Err(error) if error.code != 409 => Err(error),
        _ => Ok(()),
    }
}

/// Tell the user about the end of a Pod.
pub(super) async fn announce(node: &Node, pod: &Value, eviction: &Eviction) {
    let message = eviction.message.clone();
    send_event(&node.registry, pod, EventKind::Warning, "Evicted", message).await;
}

/// The Pods that no longer exist need no eviction.
pub(super) fn forget(node: &Node, identity: &Identity) {
    node.evictions().remove(&identity.uid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_disks_can_be_fuller() {
        let small = Limits::new(20 * GIB);
        assert_eq!(small.evict / 1024 / 1024, 1023);
        assert!(small.evict < small.collect && small.collect < small.enough);
        let large = Limits::new(4000 * GIB);
        assert_eq!(
            [large.evict, large.collect, large.enough],
            [2 * GIB, 10 * GIB, 15 * GIB]
        );
        assert!(Space::read(Path::new("/")).expect("read").total > 0);
        let memory = "MemTotal: 9 kB\nMemAvailable:   3 kB\n";
        assert_eq!(available_memory(memory), Some(3072));
    }

    fn pod(uid: &str, priority: i64, request: &str) -> Value {
        json!({
            "metadata": {"uid": uid, "name": uid},
            "spec": {
                "priority": priority,
                "containers": [{
                    "name": "main",
                    "resources": {"requests": {DISK: request}},
                }],
            },
        })
    }

    #[test]
    fn the_pod_with_the_largest_excess_ends_first() {
        let pods = [
            pod("fits", 0, "10Gi"),
            pod("large", 0, "0"),
            pod("larger", 0, "0"),
            pod("important", 5, "0"),
            pod("critical", CRITICAL, "0"),
        ];
        let mut used: HashMap<String, f64> = [
            ("fits", 3000.0),
            ("large", 1000.0),
            ("larger", 2000.0),
            ("important", 5000.0),
            ("critical", 9000.0),
        ]
        .map(|(uid, size)| (uid.to_owned(), size * MIB))
        .into();
        for expected in ["larger", "large", "important", "fits"] {
            let found = select(&pods, DISK, &used).expect("pod");
            assert_eq!(uid(found), expected);
            used.remove(expected);
        }
        assert!(select(&pods, DISK, &used).is_none());
        // This would not help.
        used.insert("large".to_owned(), MIB);
        assert!(select(&pods, DISK, &used).is_none());
    }

    #[test]
    fn limits_apply_to_volumes_containers_and_pods() {
        let pod = json!({"spec": {
            "containers": [
                {"name": "a", "resources": {"limits": {DISK: "1Mi"}}},
                {"name": "b", "resources": {"limits": {DISK: "2Mi"}}},
            ],
            "volumes": [
                {"name": "v", "emptyDir": {"sizeLimit": "1Mi"}},
                {"name": "w", "emptyDir": {"medium": "Memory", "sizeLimit": "1Mi"}},
            ],
        }});
        assert!(has_limits(&pod));
        let find = |a: u64, b: u64, v: u64| {
            let files = Files {
                containers: [("a".to_owned(), a << 10), ("b".to_owned(), b << 10)].into(),
                volumes: [("v".to_owned(), v << 10)].into(),
            };
            exceeded(&pod, &files).unwrap_or_default()
        };
        assert_eq!(find(1024, 1000, 1000), "");
        assert!(find(1025, 0, 0).contains("Container a exceeded"));
        assert!(find(0, 0, 1025).contains("EmptyDir volume \"v\" exceeds the limit \"1Mi\""));
        assert!(find(1024, 1500, 1000).contains("total limit of containers"));
    }

    #[test]
    fn images_go_in_the_order_of_their_last_use() {
        let image = |id: &str| v1::Image {
            id: id.to_owned(),
            repo_tags: vec![format!("docker.io/library/{id}:latest")],
            ..Default::default()
        };
        let mut pinned = image("pinned");
        pinned.pinned = true;
        let present = [image("a"), image("b"), image("c"), pinned];
        let mut images = Images::default();
        let start = Instant::now();
        let used = |names: &[&str]| names.iter().map(|name| full_name(name)).collect();
        assert!(images.unused(&present, &used(&[]), start).is_empty(), "new");
        let later = start + MIN_IMAGE_AGE;
        images.unused(&present, &used(&["a"]), later);
        let unused = images.unused(&present, &used(&["c"]), later + MIN_IMAGE_AGE);
        let ids: Vec<_> = unused.iter().map(|image| image.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn names_of_images_are_completed() {
        for (short, full) in [
            ("busybox", "docker.io/library/busybox:latest"),
            ("a/b:1", "docker.io/a/b:1"),
            ("localhost/a", "localhost/a:latest"),
            ("host:5000/a/b", "host:5000/a/b:latest"),
            ("quay.io/a@sha256:1", "quay.io/a@sha256:1"),
        ] {
            assert_eq!(full_name(short), full);
        }
    }
}
