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
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rustix::fs::statvfs;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::sleep;
use tracing::{info, warn};

use super::cri::v1;
use super::worker::{Identity, send_event};
use super::{CRITICAL, Error, Node, blocking, logs, node};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::pod::{containers, totals};
use crate::api::{
    ApiError, FieldValidation, NODES, Part, PatchType, Registry, Scope, quantity, quantity_text,
};
use crate::controllers::{EventKind, is_tolerated};
use crate::tree::{self, Size};

const INTERVAL: Duration = Duration::from_secs(10);
/// How often the files of Pods with limits are measured.
const MEASURE: Duration = Duration::from_secs(60);
/// A condition stays for this long after its reason is gone, so that Pods do not return too early.
const HOLD: Duration = Duration::from_secs(60);
/// How long the free space can take to grow after something was removed, and less if there is almost
/// none left.
const SETTLE: Duration = Duration::from_secs(30);
const SETTLE_URGENT: Duration = Duration::from_secs(10);
/// How long a Pod that somebody deletes can keep others from ending.
const DELETION: time::Duration = time::Duration::seconds(60);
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
const INODES: &str = "inodes";
const DISK_TAINT: &str = "node.kubernetes.io/disk-pressure";
const MEMORY_TAINT: &str = "node.kubernetes.io/memory-pressure";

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
    /// How many files the disk can have, or zero if there is no limit.
    files: u64,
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
            files: stat.f_files,
        })
    }

    /// Ending a Pod with fewer files would not help.
    #[expect(
        clippy::cast_precision_loss,
        reason = "numbers are far below the limit"
    )]
    fn min_files(&self) -> f64 {
        (self.files / 100) as f64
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

/// How much of the disk a Pod uses that is free again after its end.
#[derive(Debug, Default)]
struct Files {
    /// The changed files and the output of each container. Earlier attempts do not count.
    containers: BTreeMap<String, Size>,
    /// What earlier attempts of the containers left.
    earlier: Size,
    volumes: BTreeMap<String, Size>,
}

impl Files {
    #[expect(clippy::cast_precision_loss, reason = "sizes are far below the limit")]
    fn total(&self) -> f64 {
        (self.limited() + self.earlier).bytes as f64
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "numbers are far below the limit"
    )]
    fn count(&self) -> f64 {
        (self.limited() + self.earlier).files as f64
    }

    /// What counts for the limits of the Pod.
    fn limited(&self) -> Size {
        let all = self.containers.values().chain(self.volumes.values());
        all.fold(Size::default(), |sum, size| sum + *size)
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
        let used = files.volumes.get(name_of(volume)).map(|size| size.bytes);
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
        if files.limited().bytes as f64 > limit {
            return Some(format!(
                "Pod ephemeral local storage usage exceeds the total limit of containers {}. ",
                quantity_text(DISK, limit)
            ));
        }
    }
    containers(pod).find_map(|container| {
        let limit = limit_of(container)?;
        let used = files.containers.get(name_of(container))?.bytes;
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
fn select<'a>(
    pods: &'a [Value],
    resource: &str,
    used: &HashMap<String, f64>,
    min_gain: f64,
) -> Option<&'a Value> {
    let excess = |pod: &Value| {
        let request = totals(pod, "requests").get(resource).copied();
        used.get(uid(pod)).copied().unwrap_or(0.0) - request.unwrap_or(0.0)
    };
    let priority = |pod: &Value| at(pod, &["spec", "priority"]).as_i64().unwrap_or(0);
    pods.iter()
        .filter(|pod| {
            !is_deleting(pod)
                && priority(pod) < CRITICAL
                && used.get(uid(pod)).is_some_and(|used| *used >= min_gain)
        })
        .max_by(|a, b| {
            let (left, right) = (excess(a), excess(b));
            (left > 0.0)
                .cmp(&(right > 0.0))
                .then(priority(b).cmp(&priority(a)))
                .then(left.total_cmp(&right))
        })
}

/// Whether somebody deletes a Pod that uses much, so that its end should be enough.
fn is_one_ending(
    pods: &[Value],
    used: &HashMap<String, f64>,
    min_gain: f64,
    now: OffsetDateTime,
) -> bool {
    pods.iter().any(|pod| {
        let end = parse_timestamp(text(pod, &["metadata", "deletionTimestamp"]));
        // Containers can take a moment longer than allowed.
        end.is_some_and(|end| end - now < DELETION && now - end < DELETION / 2)
            && used.get(uid(pod)).is_some_and(|used| *used >= min_gain)
    })
}

/// When each image appeared, unless it was there before, and when something used it for the last
/// time.
#[derive(Default)]
struct Images {
    known: HashMap<String, (Option<Instant>, Instant)>,
    is_started: bool,
}

impl Images {
    /// Find images that nothing uses. The one that was not used for the longest time comes first.
    fn unused<'a>(
        &mut self,
        present: &'a [v1::Image],
        used: &HashSet<String>,
        now: Instant,
    ) -> Vec<&'a v1::Image> {
        self.known
            .retain(|id, _| present.iter().any(|image| image.id == *id));
        let appeared = self.is_started.then_some(now);
        self.is_started = true;
        let mut unused = Vec::new();
        for image in present {
            let entry = self.known.entry(image.id.clone());
            let (appeared, last) = entry.or_insert((appeared, now));
            let is_old = appeared.is_none_or(|time| now.duration_since(time) >= MIN_IMAGE_AGE);
            if is_image_used(image, used) {
                *last = now;
            } else if is_old {
                unused.push(image);
            }
        }
        unused.sort_by_key(|image| self.known[&image.id].1);
        unused
    }
}

fn is_image_used(image: &v1::Image, used: &HashSet<String>) -> bool {
    let names = [&image.id].into_iter();
    let mut names = names.chain(&image.repo_tags).chain(&image.repo_digests);
    image.pinned || names.any(|name| used.contains(name))
}

/// How an image is written in a Pod or an archive can differ from its full name.
pub(super) fn full_name(image: &str) -> String {
    let (host, path) = match image.split_once('/') {
        Some(("index.docker.io", path)) => ("docker.io", path),
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => (host, path),
        _ => ("docker.io", image),
    };
    let library = if host == "docker.io" && !path.contains('/') {
        "library/"
    } else {
        ""
    };
    let (path, digest) = match path.split_once('@') {
        Some((path, digest)) => (path, Some(digest)),
        None => (path, None),
    };
    let directory = path.rfind('/').map_or(0, |index| index + 1);
    let tag = path[directory..].find(':').map(|index| directory + index);
    match (digest, tag) {
        // The runtime ignores a tag next to a digest.
        (Some(digest), tag) => {
            let path = &path[..tag.unwrap_or(path.len())];
            format!("{host}/{library}{path}@{digest}")
        }
        (None, Some(_)) => format!("{host}/{library}{path}"),
        (None, None) => format!("{host}/{library}{path}:latest"),
    }
}

/// What the passes remember.
struct State {
    images: Images,
    measured: Instant,
    low_disk: Hold,
    low_memory: Hold,
    few_memory_before: bool,
    /// When something was removed for the last time.
    removed: Option<Instant>,
}

/// Watch the disk and the memory. Failures do not end this, because it can solve their reason.
pub(super) async fn watch(node: Arc<Node>) -> Result<Infallible, Error> {
    let mut state = State {
        images: Images::default(),
        measured: Instant::now(),
        low_disk: Hold::default(),
        low_memory: Hold::default(),
        few_memory_before: false,
        removed: None,
    };
    loop {
        sleep(INTERVAL).await;
        if let Err(error) = check(&node, &mut state).await {
            warn!("cannot check the disk and the memory: {error}");
        }
    }
}

async fn check(node: &Arc<Node>, state: &mut State) -> Result<(), Error> {
    let mut space = Space::read(&node.pods)?;
    let limits = Limits::new(space.total);
    let is_low_disk = space.available < limits.collect || space.few_inodes;
    let mut pods = super::list(node, &node.name).await?;

    // Finished Pods come first, because nothing needs their files any more.
    let needed_space = node.needs_space.swap(is_low_disk, Ordering::Relaxed);
    if is_low_disk && !needed_space {
        if pods.iter().any(is_finished) {
            state.removed = Some(Instant::now());
        }
        node.evicting.notify_one();
    }
    // Also remembers which images are used. Without knowing them, everything stays, but the
    // conditions are still reported.
    let unused = match unused_images(node, &mut state.images).await {
        Ok(unused) => unused,
        Err(error) => {
            warn!("cannot find unused images: {error}");
            Vec::new()
        }
    };
    if is_low_disk && !unused.is_empty() {
        let is_removed;
        (space, is_removed) = collect(node, &unused, limits).await?;
        if is_removed {
            state.removed = Some(Instant::now());
        }
    }
    let memory = available_memory(&fs::read_to_string("/proc/meminfo")?);
    let few_memory = memory.is_some_and(|memory| memory < MIN_MEMORY);
    // Peaks happen, and the kernel can still free something.
    let is_low_memory = few_memory && state.few_memory_before;
    state.few_memory_before = few_memory;

    let conditions = [
        ("DiskPressure", state.low_disk.update(space.is_critical())),
        ("MemoryPressure", state.low_memory.update(is_low_memory)),
    ];
    node.low_disk.store(conditions[0].1, Ordering::Relaxed);
    node.low_memory.store(conditions[1].1, Ordering::Relaxed);
    let (registry, own_name) = (node.registry.clone(), node.name.clone());
    if let Err(error) = blocking(move || report(&registry, &own_name, conditions)).await {
        // A full disk can be the reason, so that this has to continue.
        warn!("cannot update the node: {error}");
    }

    let is_measuring = state.measured.elapsed() >= MEASURE;
    if is_measuring {
        state.measured = Instant::now();
    }
    pods.retain(|pod| !is_finished(pod));
    {
        // Others may have deleted a Pod before its worker saw the eviction.
        let mut evictions = node.evictions();
        evictions.retain(|id, _| pods.iter().any(|pod| uid(pod) == id && !is_deleting(pod)));
        if !evictions.is_empty() {
            return Ok(());
        }
    }
    let is_critical = space.is_critical();
    if is_measuring || is_critical {
        let sizes = measure(node, &pods, is_critical).await?;
        let mut is_ending = false;
        for (pod, files) in pods.iter().zip(&sizes) {
            if !is_deleting(pod)
                && let Some(message) = exceeded(pod, files)
            {
                is_ending = true;
                evict(node, pod, message, true);
            }
        }
        // Some file systems need a while until removed files are free space.
        let settle = if space.available < limits.evict / 4 {
            SETTLE_URGENT
        } else {
            SETTLE
        };
        let is_settled = state.removed.is_none_or(|time| time.elapsed() >= settle);
        if is_critical && !is_ending && is_settled {
            // The resource that is missing decides which Pod helps.
            let is_space = space.available < limits.evict;
            let resource = if is_space { DISK } else { INODES };
            let used = pods.iter().zip(&sizes).map(|(pod, files)| {
                let amount = if is_space {
                    files.total()
                } else {
                    files.count()
                };
                (uid(pod).to_owned(), amount)
            });
            let min_gain = if is_space {
                MIN_GAIN
            } else {
                space.min_files()
            };
            if evict_one(node, &pods, resource, &used.collect(), min_gain) {
                state.removed = Some(Instant::now());
            }
        }
    }
    if is_low_memory && node.evictions().is_empty() {
        let used = memory_usage(node).await?;
        evict_one(node, &pods, MEMORY, &used, MIN_GAIN);
    }
    Ok(())
}

fn is_finished(pod: &Value) -> bool {
    ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
}

/// Why the node does not start another Pod, which can already be assigned to it.
pub(super) fn refuses(node: &Node, pod: &Value) -> Option<&'static str> {
    if at(pod, &["spec", "priority"]).as_i64().unwrap_or(0) >= CRITICAL {
        return None;
    }
    if node.low_disk.load(Ordering::Relaxed) {
        return Some("DiskPressure");
    }
    let taint = json!({"key": MEMORY_TAINT, "effect": "NoSchedule"});
    let accepts = text(pod, &["status", "qosClass"]) != "BestEffort" || is_tolerated(pod, &taint);
    (node.low_memory.load(Ordering::Relaxed) && !accepts).then_some("MemoryPressure")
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
    let used = used_images(node).await?;
    let unused = images.unused(&present, &used, Instant::now());
    Ok(unused.into_iter().cloned().collect())
}

/// The names and IDs of all images that have to stay.
async fn used_images(node: &Arc<Node>) -> Result<HashSet<String>, Error> {
    let mut used: HashSet<String> = node.kept_images.iter().cloned().collect();
    for pod in super::list(node, &node.name).await? {
        // Finished Pods never start again.
        if !is_finished(&pod) {
            used.extend(containers(&pod).map(|container| full_name(text(container, &["image"]))));
            let volumes = items(at(&pod, &["spec", "volumes"])).iter();
            let images = volumes.map(|volume| text(volume, &["image", "reference"]));
            used.extend(images.filter(|image| !image.is_empty()).map(full_name));
        }
    }
    used.extend(node.client.used_images().await?);
    Ok(used)
}

/// Remove images until there is enough space. Also returns whether there was one.
async fn collect(
    node: &Arc<Node>,
    unused: &[v1::Image],
    limits: Limits,
) -> Result<(Space, bool), Error> {
    let mut space = Space::read(&node.pods)?;
    let before = space.available;
    let mut removed = None;
    for image in unused {
        // Some file systems need a while until removed files are free space.
        let expected = before + removed.unwrap_or(0);
        if space.available.max(expected) >= limits.enough && !space.few_inodes {
            break;
        }
        // A new Pod can use it by now.
        if is_image_used(image, &used_images(node).await?) {
            continue;
        }
        let shown = image.repo_tags.first().unwrap_or(&image.id);
        match node.client.remove_image(&image.id).await {
            Ok(()) => {
                info!("removed the unused image {shown}, because the disk is almost full");
                removed = Some(removed.unwrap_or(0) + image.size);
            }
            Err(status) => warn!("cannot remove the image {shown}: {}", status.message()),
        }
        // The runtime removes the files a moment later.
        sleep(Duration::from_secs(1)).await;
        space = Space::read(&node.pods)?;
    }
    Ok((space, removed.is_some()))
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
                return Size::default();
            }
            let result = match &node.namespace {
                Some(namespace) => namespace.disk_usage(path),
                None => tree::disk_usage(path),
            };
            // Files can disappear in the meantime.
            result.unwrap_or_default()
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
                let layers = layers.get(&key).copied().unwrap_or_default();
                let output = usage(&logs::directory(&directory, &container));
                files.earlier = files.earlier + layers.earlier;
                files.containers.insert(container, layers.latest + output);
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

/// End the Pod that helps the most. Returns whether one ends, also if the user wanted that.
fn evict_one(
    node: &Arc<Node>,
    pods: &[Value],
    resource: &str,
    used: &HashMap<String, f64>,
    min_gain: f64,
) -> bool {
    if is_one_ending(pods, used, min_gain, OffsetDateTime::now_utc()) {
        return true;
    }
    let Some(pod) = select(pods, resource, used, min_gain) else {
        warn!("the node has too little {resource}, but no pod uses much of it");
        return false;
    };
    let amount = used.get(uid(pod)).copied().unwrap_or(0.0);
    let details = if resource == INODES {
        format!("The pod has {amount} files. ")
    } else {
        let requests = totals(pod, "requests");
        let request = requests.get(resource).copied().unwrap_or(0.0);
        format!(
            "The pod was using {} MiB, request is {}. ",
            (amount / MIB).round(),
            quantity_text(resource, request)
        )
    };
    let message = format!("The node was low on resource: {resource}. {details}");
    evict(node, pod, message, resource != MEMORY);
    true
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
    let is_own = |taint: &Value| [DISK_TAINT, MEMORY_TAINT].contains(&text(taint, &["key"]));
    let mut wanted: Vec<_> = taints
        .iter()
        .filter(|taint| !is_own(taint))
        .cloned()
        .collect();
    for ((_, is_true), key) in conditions.iter().zip([DISK_TAINT, MEMORY_TAINT]) {
        if *is_true {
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
            let found = select(&pods, DISK, &used, MIN_GAIN).expect("pod");
            assert_eq!(uid(found), expected);
            used.remove(expected);
        }
        assert!(select(&pods, DISK, &used, MIN_GAIN).is_none());
        // This would not help.
        used.insert("large".to_owned(), MIB);
        assert!(select(&pods, DISK, &used, MIN_GAIN).is_none());
    }

    #[test]
    fn a_deleted_pod_can_be_enough() {
        let mut pod = pod("large", 0, "0");
        let used = [("large".to_owned(), MIN_GAIN)].into();
        let now = parse_timestamp("2026-01-01T00:01:00Z").expect("time");
        let is_ending =
            |pod: &Value| is_one_ending(std::slice::from_ref(pod), &used, MIN_GAIN, now);
        assert!(!is_ending(&pod));
        for (end, expected) in [
            ("2026-01-01T00:01:30Z", true),
            ("2026-01-01T00:00:50Z", true),
            ("2026-01-01T00:00:20Z", false),
            ("2026-01-01T01:00:00Z", false),
        ] {
            pod["metadata"]["deletionTimestamp"] = end.into();
            assert_eq!(is_ending(&pod), expected, "{end}");
            assert!(select(&[pod.clone()], DISK, &used, MIN_GAIN).is_none());
        }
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
            let size = |kibibytes: u64| Size {
                bytes: kibibytes << 10,
                files: 1,
            };
            let files = Files {
                containers: [("a".to_owned(), size(a)), ("b".to_owned(), size(b))].into(),
                earlier: size(5000),
                volumes: [("v".to_owned(), size(v))].into(),
            };
            assert!(files.total() > files.limited().bytes as f64);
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
        let ids = |unused: Vec<&v1::Image>| -> Vec<_> {
            unused.iter().map(|image| image.id.clone()).collect()
        };
        // Those that exist at the start can be old.
        let unused = images.unused(&present[..1], &used(&[]), start);
        assert_eq!(ids(unused), ["a"]);
        let unused = images.unused(&present, &used(&["a"]), start + INTERVAL);
        assert!(unused.is_empty(), "the others are new");
        let later = start + INTERVAL + MIN_IMAGE_AGE;
        let unused = images.unused(&present, &used(&["c"]), later);
        assert_eq!(ids(unused), ["a", "b"]);
        images.unused(&present, &used(&["a"]), later + INTERVAL);
        let unused = images.unused(&present, &used(&["c"]), later + INTERVAL);
        assert_eq!(ids(unused), ["b", "a"]);
    }

    #[test]
    fn names_of_images_are_completed() {
        for (short, full) in [
            ("busybox", "docker.io/library/busybox:latest"),
            ("a/b:1", "docker.io/a/b:1"),
            ("localhost/a", "localhost/a:latest"),
            ("host:5000/a/b", "host:5000/a/b:latest"),
            ("quay.io/a@sha256:1", "quay.io/a@sha256:1"),
            ("quay.io/a:2@sha256:1", "quay.io/a@sha256:1"),
            ("docker.io/nginx", "docker.io/library/nginx:latest"),
            ("index.docker.io/a/b:1", "docker.io/a/b:1"),
            ("nginx:1@sha256:1", "docker.io/library/nginx@sha256:1"),
        ] {
            assert_eq!(full_name(short), full);
        }
    }
}
