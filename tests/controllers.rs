//! Controllers and scheduler, run pass by pass with a simulated node.

use konex::api::{
    DEPLOYMENTS, DeleteOptions, EVENTS, FieldValidation, Filter, NODES, PODS, Part, PatchType,
    Propagation, REPLICA_SETS, Registry, Resource, Scope,
};
use konex::controllers::reconcile;
use konex::datastore::Store;
use serde_json::{Value, json};
use tempfile::TempDir;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// More passes than this mean that the controllers do not come to rest.
const MAX_PASSES: usize = 200;

struct Cluster {
    registry: Registry,
    now: OffsetDateTime,
    _dir: TempDir,
}

fn scope(resource: &'static Resource) -> Scope {
    Scope {
        resource,
        namespace: resource.namespaced.then(|| "default".to_owned()),
    }
}

fn name(object: &Value) -> &str {
    object["metadata"]["name"].as_str().expect("name")
}

fn is_ready(pod: &Value) -> bool {
    let conditions = pod["status"]["conditions"].as_array();
    conditions
        .into_iter()
        .flatten()
        .any(|condition| condition["type"] == "Ready" && condition["status"] == "True")
}

fn deployment(replicas: i64, image: &str) -> Value {
    json!({
        "metadata": {"name": "web"},
        "spec": {
            "replicas": replicas,
            "selector": {"matchLabels": {"app": "web"}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": [{"name": "main", "image": image}]},
            },
        },
    })
}

fn image(image: &str) -> Value {
    json!({"spec": {"template": {"spec": {"containers": [{"name": "main", "image": image}]}}}})
}

impl Cluster {
    fn empty() -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("konex.db")).expect("open datastore");
        Self {
            registry: Registry::new(store).expect("create registry"),
            now: OffsetDateTime::now_utc(),
            _dir: dir,
        }
    }

    fn new() -> Self {
        let cluster = Self::empty();
        cluster.add_node("node-1", json!({}));
        cluster
    }

    fn add_node(&self, name: &str, change: Value) {
        let node = json!({"metadata": {"name": name, "labels": {"disk": "ssd"}}});
        self.create(&NODES, node);
        self.patch(
            &NODES,
            name,
            Part::Status,
            json!({"status": {
                "conditions": [{"type": "Ready", "status": "True"}],
                "allocatable": {"cpu": "2", "memory": "4Gi", "pods": "20"},
            }}),
        );
        self.patch(&NODES, name, Part::Main, change);
    }

    fn create(&self, resource: &'static Resource, document: Value) -> Value {
        self.registry
            .create(&scope(resource), document, FieldValidation::Strict)
            .expect("create")
            .object
    }

    fn patch(&self, resource: &'static Resource, name: &str, part: Part, patch: Value) {
        self.registry
            .patch(
                &scope(resource),
                name,
                part,
                PatchType::Merge,
                &patch,
                FieldValidation::Strict,
            )
            .expect("patch");
    }

    fn change(&self, patch: Value) {
        self.patch(&DEPLOYMENTS, "web", Part::Main, patch);
    }

    fn list(&self, resource: &'static Resource) -> Vec<Value> {
        self.registry
            .list(&scope(resource), &Filter::default())
            .expect("list")
            .0
    }

    fn get(&self, resource: &'static Resource, name: &str) -> Value {
        self.registry.get(&scope(resource), name).expect("get")
    }

    fn delete(&self, resource: &'static Resource, name: &str, propagation: Propagation) {
        let options = DeleteOptions {
            propagation,
            ..DeleteOptions::default()
        };
        self.registry
            .delete(&scope(resource), name, &options)
            .expect("delete");
    }

    /// Run passes until they stop changing anything.
    fn settle(&self) -> Option<OffsetDateTime> {
        for _ in 0..MAX_PASSES {
            let before = self.registry.store().revision();
            let wake = reconcile(&self.registry, self.now).expect("reconcile");
            if self.registry.store().revision() == before {
                return wake;
            }
        }
        panic!("the controllers do not come to rest");
    }

    /// Act like an agent once: start one waiting Pod, and remove one that is shutting down.
    /// Returns whether there was something to do.
    fn work(&self) -> bool {
        let pods = self.list(&PODS);
        let assigned = || {
            pods.iter()
                .filter(|pod| pod["spec"]["nodeName"].is_string())
        };
        let is_deleting = |pod: &&Value| pod["metadata"]["deletionTimestamp"].is_string();
        if let Some(pod) = assigned().find(is_deleting) {
            let options = DeleteOptions {
                grace_period_seconds: Some(0),
                ..DeleteOptions::default()
            };
            let result = self.registry.delete(&scope(&PODS), name(pod), &options);
            result.expect("delete");
            return true;
        }
        let image = |pod: &Value| pod["spec"]["containers"][0]["image"].clone();
        let mut waiting = assigned().filter(|pod| !is_ready(pod) && image(pod) != "broken:1");
        match waiting.next() {
            Some(pod) => {
                self.set_ready(name(pod));
                true
            }
            None => false,
        }
    }

    fn set_ready(&self, pod: &str) {
        let since = self.now.format(&Rfc3339).expect("format");
        let ready = json!({"type": "Ready", "status": "True", "lastTransitionTime": since});
        let status = json!({"status": {"phase": "Running", "conditions": [ready]}});
        self.patch(&PODS, pod, Part::Status, status);
    }

    /// Let controllers and agent work until nothing changes. `check` runs after every step.
    fn run(&self, check: impl Fn(&Self)) {
        for _ in 0..MAX_PASSES {
            self.settle();
            check(self);
            if !self.work() {
                return;
            }
        }
        panic!("the cluster does not come to rest");
    }

    fn status(&self, key: &str) -> Value {
        self.get(&DEPLOYMENTS, "web")["status"][key].clone()
    }

    fn progress(&self) -> Value {
        let conditions = self.status("conditions");
        let conditions = conditions.as_array().expect("conditions");
        let mut conditions = conditions.iter();
        let progressing = conditions.find(|condition| condition["type"] == "Progressing");
        progressing.expect("condition")["reason"].clone()
    }

    fn images(&self) -> Vec<String> {
        let images = self.list(&PODS).into_iter();
        let mut images: Vec<_> = images
            .map(|pod| {
                pod["spec"]["containers"][0]["image"]
                    .as_str()
                    .expect("image")
                    .to_owned()
            })
            .collect();
        images.sort();
        images
    }

    fn reasons(&self) -> Vec<String> {
        let events = self.list(&EVENTS).into_iter();
        events
            .map(|event| event["reason"].as_str().expect("reason").to_owned())
            .collect()
    }
}

#[test]
fn a_deployment_creates_scheduled_pods() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(2, "nginx:1"));
    cluster.run(|_| {});
    let pods = cluster.list(&PODS);
    assert_eq!(pods.len(), 2);
    for pod in &pods {
        assert_eq!(pod["spec"]["nodeName"], "node-1");
        assert_eq!(pod["metadata"]["ownerReferences"][0]["kind"], "ReplicaSet");
        assert!(pod["metadata"]["labels"]["pod-template-hash"].is_string());
    }
    for key in [
        "replicas",
        "updatedReplicas",
        "readyReplicas",
        "availableReplicas",
    ] {
        assert_eq!(cluster.status(key), 2, "{key}");
    }
    assert_eq!(cluster.status("unavailableReplicas"), 0);
    assert_eq!(cluster.progress(), "NewReplicaSetAvailable");
    let reasons = cluster.reasons();
    for reason in ["ScalingReplicaSet", "SuccessfulCreate", "Scheduled"] {
        assert!(reasons.iter().any(|entry| entry == reason), "{reason}");
    }
}

#[test]
fn lost_and_failed_pods_are_replaced() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(2, "nginx:1"));
    cluster.run(|_| {});
    let pods = cluster.list(&PODS);
    cluster.delete(&PODS, name(&pods[0]), Propagation::Background);
    cluster.patch(
        &PODS,
        name(&pods[1]),
        Part::Status,
        json!({"status": {"phase": "Failed", "conditions": null}}),
    );
    cluster.settle();
    let active = cluster.list(&PODS).into_iter().filter(|pod| {
        pod["status"]["phase"] != "Failed" && pod["metadata"]["deletionTimestamp"].is_null()
    });
    assert_eq!(active.count(), 2);
}

#[test]
fn scaling_removes_unready_pods_first() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(3, "nginx:1"));
    cluster.settle();
    let ready = cluster.list(&PODS)[1].clone();
    cluster.set_ready(name(&ready));
    cluster.change(json!({"spec": {"replicas": 1}}));
    cluster.settle();
    let kept: Vec<_> = cluster
        .list(&PODS)
        .into_iter()
        .filter(|pod| pod["metadata"]["deletionTimestamp"].is_null())
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(name(&kept[0]), name(&ready));
    cluster.change(json!({"spec": {"replicas": 0}}));
    cluster.run(|_| {});
    assert_eq!(cluster.images(), [""; 0]);
}

#[test]
fn rolling_updates_stay_within_the_limits() {
    for (surge, unavailable) in [
        (json!(1), json!(0)),
        (json!(0), json!(1)),
        (json!("50%"), json!("50%")),
    ] {
        let cluster = Cluster::new();
        let mut document = deployment(4, "nginx:1");
        document["spec"]["strategy"] =
            json!({"rollingUpdate": {"maxSurge": surge, "maxUnavailable": unavailable}});
        cluster.create(&DEPLOYMENTS, document);
        cluster.run(|_| {});
        let limit = |value: &Value| {
            value
                .as_u64()
                .map_or(2, |value| usize::try_from(value).expect("small"))
        };
        let (surge, unavailable) = (limit(&surge), limit(&unavailable));

        cluster.change(image("nginx:2"));
        cluster.run(|cluster| {
            let pods = cluster.list(&PODS);
            let active: Vec<_> = pods
                .iter()
                .filter(|pod| pod["metadata"]["deletionTimestamp"].is_null())
                .collect();
            assert!(active.len() <= 4 + surge, "too many pods");
            let ready = active.iter().filter(|pod| is_ready(pod)).count();
            assert!(ready >= 4 - unavailable, "only {ready} pods are ready");
        });
        assert_eq!(cluster.images(), ["nginx:2"; 4]);
        assert_eq!(cluster.progress(), "NewReplicaSetAvailable");
        assert_eq!(cluster.list(&REPLICA_SETS).len(), 2);
    }
}

#[test]
fn a_broken_version_does_not_replace_a_working_one() {
    let mut cluster = Cluster::new();
    let mut document = deployment(4, "nginx:1");
    document["spec"]["progressDeadlineSeconds"] = 60.into();
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    cluster.change(image("broken:1"));
    cluster.run(|_| {});
    // One pod is added and one is removed: 25 % of four.
    let working = |cluster: &Cluster| {
        cluster
            .images()
            .iter()
            .filter(|image| *image == "nginx:1")
            .count()
    };
    assert_eq!(working(&cluster), 3);
    assert_eq!(cluster.progress(), "ReplicaSetUpdated");

    let wake = cluster.settle().expect("deadline");
    assert!(wake > cluster.now);
    cluster.now = wake + Duration::seconds(1);
    assert_eq!(cluster.settle(), None);
    assert_eq!(cluster.progress(), "ProgressDeadlineExceeded");

    // Going back uses the first ReplicaSet again.
    cluster.change(image("nginx:1"));
    cluster.run(|_| {});
    assert_eq!(cluster.images(), ["nginx:1"; 4]);
    assert_eq!(cluster.list(&REPLICA_SETS).len(), 2);
    let web = cluster.get(&DEPLOYMENTS, "web");
    assert_eq!(
        web["metadata"]["annotations"]["deployment.kubernetes.io/revision"],
        "3"
    );
    assert_eq!(cluster.progress(), "NewReplicaSetAvailable");
}

#[test]
fn recreate_never_mixes_versions() {
    let cluster = Cluster::new();
    let mut document = deployment(2, "nginx:1");
    document["spec"]["strategy"] = json!({"type": "Recreate"});
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    cluster.change(image("nginx:2"));
    cluster.run(|cluster| {
        let mut images = cluster.images();
        images.dedup();
        assert!(images.len() <= 1, "{images:?}");
    });
    assert_eq!(cluster.images(), ["nginx:2"; 2]);
}

#[test]
fn paused_deployments_scale_but_do_not_roll() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(1, "nginx:1"));
    cluster.run(|_| {});
    cluster.change(json!({"spec": {"paused": true, "replicas": 3}}));
    cluster.change(image("nginx:2"));
    cluster.run(|_| {});
    assert_eq!(cluster.images(), ["nginx:1"; 3]);
    cluster.change(json!({"spec": {"paused": false}}));
    cluster.run(|_| {});
    assert_eq!(cluster.images(), ["nginx:2"; 3]);
}

#[test]
fn pods_are_available_after_the_minimum_time() {
    let mut cluster = Cluster::new();
    let mut document = deployment(1, "nginx:1");
    document["spec"]["minReadySeconds"] = 30.into();
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    assert_eq!(
        (
            cluster.status("readyReplicas"),
            cluster.status("availableReplicas")
        ),
        (json!(1), json!(0))
    );
    let wake = cluster.settle().expect("wake");
    assert!(wake <= cluster.now + Duration::seconds(30));
    cluster.now += Duration::seconds(31);
    cluster.settle();
    assert_eq!(cluster.status("availableReplicas"), 1);
}

#[test]
fn old_versions_are_limited() {
    let cluster = Cluster::new();
    let mut document = deployment(1, "nginx:0");
    document["spec"]["revisionHistoryLimit"] = 2.into();
    cluster.create(&DEPLOYMENTS, document);
    for version in 1..5 {
        cluster.change(image(&format!("nginx:{version}")));
        cluster.run(|_| {});
    }
    assert_eq!(cluster.list(&REPLICA_SETS).len(), 3);
    assert_eq!(cluster.images(), ["nginx:4"]);
}

#[test]
fn deletion_follows_the_propagation_policy() {
    let cluster = Cluster::new();
    let start = || {
        cluster.create(&DEPLOYMENTS, deployment(2, "nginx:1"));
        cluster.run(|_| {});
    };
    start();
    cluster.delete(&DEPLOYMENTS, "web", Propagation::Background);
    assert_eq!(cluster.list(&DEPLOYMENTS).len(), 0);
    cluster.run(|_| {});
    assert_eq!(
        cluster.list(&REPLICA_SETS).len() + cluster.list(&PODS).len(),
        0
    );

    start();
    cluster.delete(&DEPLOYMENTS, "web", Propagation::Foreground);
    cluster.settle();
    assert_eq!(cluster.list(&DEPLOYMENTS).len(), 1, "waits for the pods");
    cluster.run(|_| {});
    assert_eq!(
        cluster.list(&DEPLOYMENTS).len() + cluster.list(&PODS).len(),
        0
    );

    start();
    let pods = cluster.list(&PODS);
    cluster.delete(&DEPLOYMENTS, "web", Propagation::Orphan);
    cluster.run(|_| {});
    assert_eq!(cluster.list(&DEPLOYMENTS).len(), 0);
    assert_eq!(cluster.list(&PODS), pods);
    // The same deployment takes them over again.
    start();
    assert_eq!(cluster.list(&REPLICA_SETS).len(), 1);
    assert_eq!(cluster.list(&PODS).len(), 2);
    let set = &cluster.list(&REPLICA_SETS)[0];
    let web = cluster.get(&DEPLOYMENTS, "web");
    assert_eq!(
        set["metadata"]["ownerReferences"][0]["uid"],
        web["metadata"]["uid"]
    );
}

#[test]
fn pods_with_other_labels_are_released() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(1, "nginx:1"));
    cluster.run(|_| {});
    let pod = cluster.list(&PODS)[0].clone();
    let labels = json!({"metadata": {"labels": {"app": "debug"}}});
    cluster.patch(&PODS, name(&pod), Part::Main, labels);
    cluster.run(|_| {});
    assert_eq!(cluster.list(&PODS).len(), 2);
    let released = cluster.get(&PODS, name(&pod));
    assert_eq!(released["metadata"]["ownerReferences"], json!([]));
}

fn pod(name: &str, spec: &Value) -> Value {
    let mut pod = json!({
        "metadata": {"name": name},
        "spec": {"containers": [{"name": "main", "image": "nginx:1"}]},
    });
    let fields = spec.as_object().expect("object").clone();
    pod["spec"].as_object_mut().expect("spec").extend(fields);
    pod
}

fn container(requests: &Value) -> Value {
    json!({"containers": [
        {"name": "main", "image": "nginx:1", "resources": {"requests": requests}},
    ]})
}

#[test]
fn the_scheduler_explains_why_pods_wait() {
    let affinity = |operator: &str, values: Value| {
        json!({"affinity": {"nodeAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": {
            "nodeSelectorTerms": [{"matchExpressions": [
                {"key": "disk", "operator": operator, "values": values},
            ]}],
        }}}})
    };
    let port = json!({"containers": [
        {"name": "main", "image": "nginx:1", "ports": [{"containerPort": 80, "hostPort": 80}]},
    ]});
    let taint = json!({"spec": {"taints": [{"key": "gpu", "value": "a", "effect": "NoSchedule"}]}});
    let plain = json!({});
    let cordon = json!({"spec": {"unschedulable": true}});
    let tolerate = json!({"tolerations": [{"key": "gpu", "operator": "Exists"}]});
    for (node, spec, reason) in [
        (&plain, json!({}), None),
        (
            &plain,
            container(&json!({"cpu": "2", "memory": "4Gi"})),
            None,
        ),
        (
            &plain,
            container(&json!({"cpu": "2100m"})),
            Some("Insufficient cpu"),
        ),
        (
            &plain,
            container(&json!({"example.com/gpu": "1"})),
            Some("Insufficient example.com/gpu"),
        ),
        (&plain, json!({"nodeSelector": {"disk": "ssd"}}), None),
        (
            &plain,
            json!({"nodeSelector": {"disk": "hdd"}}),
            Some("node affinity/selector"),
        ),
        (&plain, affinity("In", json!(["ssd", "nvme"])), None),
        (
            &plain,
            affinity("NotIn", json!(["ssd"])),
            Some("node affinity/selector"),
        ),
        (&plain, port, None),
        (&cordon, json!({}), Some("were unschedulable")),
        (&taint, json!({}), Some("untolerated taint(s) {gpu: a}")),
        (&taint, tolerate, None),
    ] {
        let cluster = Cluster::empty();
        cluster.add_node("node-1", node.clone());
        cluster.create(&PODS, pod("web", &spec));
        cluster.settle();
        let web = cluster.get(&PODS, "web");
        let condition = &web["status"]["conditions"][0];
        assert_eq!(condition["type"], "PodScheduled");
        if let Some(reason) = reason {
            let message = condition["message"].as_str().expect("message");
            assert!(message.contains(reason), "{message}");
            assert_eq!(condition["reason"], "Unschedulable");
            assert_eq!(cluster.reasons(), ["FailedScheduling"]);
        } else {
            assert_eq!(web["spec"]["nodeName"], "node-1", "{spec}");
        }
    }
}

#[test]
fn waiting_pods_start_when_resources_become_free() {
    let cluster = Cluster::empty();
    let spec = container(&json!({"cpu": "1500m"}));
    cluster.create(&PODS, pod("first", &spec));
    cluster.settle();
    let first = cluster.get(&PODS, "first");
    let message = &first["status"]["conditions"][0]["message"];
    assert_eq!(message, "no nodes available to schedule pods");

    cluster.add_node("node-1", json!({}));
    cluster.settle();
    cluster.create(&PODS, pod("second", &spec));
    cluster.settle();
    assert!(cluster.get(&PODS, "first")["spec"]["nodeName"].is_string());
    assert!(cluster.get(&PODS, "second")["spec"]["nodeName"].is_null());
    // A pod that is still shutting down uses its resources.
    cluster.delete(&PODS, "first", Propagation::Background);
    cluster.settle();
    assert!(cluster.get(&PODS, "second")["spec"]["nodeName"].is_null());
    cluster.work();
    cluster.settle();
    assert_eq!(cluster.get(&PODS, "second")["spec"]["nodeName"], "node-1");
}

#[test]
fn pods_are_spread_over_nodes() {
    let cluster = Cluster::new();
    cluster.add_node("node-2", json!({}));
    cluster.create(&DEPLOYMENTS, deployment(4, "nginx:1"));
    cluster.settle();
    let pods = cluster.list(&PODS);
    let on_first = pods
        .iter()
        .filter(|pod| pod["spec"]["nodeName"] == "node-1");
    assert_eq!(on_first.count(), 2);
}
