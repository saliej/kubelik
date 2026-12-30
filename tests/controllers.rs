//! Controllers and scheduler, run pass by pass with a simulated node.

use std::sync::{Arc, Mutex};

use kubelik::api::{
    API_SERVICES, CERTIFICATE_SIGNING_REQUESTS, CLUSTER_ROLES, CONFIG_MAPS, CONTROLLER_REVISIONS,
    CRON_JOBS, CUSTOM_RESOURCE_DEFINITIONS, Caller, DAEMON_SETS, DEPLOYMENTS, DeleteOptions,
    ENDPOINT_SLICES, ENDPOINTS, EVENTS, FieldValidation, Filter, HORIZONTAL_POD_AUTOSCALERS, JOBS,
    NAMESPACES, NODES, PERSISTENT_VOLUME_CLAIMS, PERSISTENT_VOLUMES, POD_DISRUPTION_BUDGETS, PODS,
    PRIORITY_CLASSES, Part, PatchType, Propagation, REPLICA_SETS, REPLICATION_CONTROLLERS,
    RESOURCE_QUOTAS, Registry, Resource, SECRETS, SERVICE_ACCOUNTS, SERVICES, STATEFUL_SETS,
    STORAGE_CLASSES, STORAGE_VERSION_MIGRATIONS, Scope, VALIDATING_POLICIES,
    VALIDATING_POLICY_BINDINGS,
};
use kubelik::auth::{Authority, Issuer};
use kubelik::config::AddonsConfig;
use kubelik::controllers::{Autoscaling, MetricSource, Settings, reconcile};
use kubelik::datastore::Store;
use kubelik::pki;
use kubelik::usage::{ContainerCounter, Counter, Meter, Reading};
use serde_json::{Value, json};
use tempfile::TempDir;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// More passes than this mean that the controllers do not come to rest.
const MAX_PASSES: usize = 200;

struct Cluster {
    registry: Registry,
    settings: Settings,
    meter: Arc<Meter>,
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
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let (_, key) = pki::token_key(dir.path()).expect("create key");
        let meter = Arc::new(Meter::default());
        Self {
            registry: Registry::new(store).expect("create registry"),
            settings: Settings {
                authority: Authority {
                    ca_certificate: "authority".into(),
                    tokens: Issuer::from_pem(&key).expect("create issuer").into(),
                },
                front_ca: tokio::sync::watch::channel("front".into()).1,
                signer: None,
                api_port: 6443,
                addons: None,
                autoscaling: Autoscaling::new(meter.clone()),
                telemetry: Arc::default(),
            },
            meter,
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

    /// All objects, apart from the Service of the API and its endpoints, which every cluster has.
    fn list(&self, resource: &'static Resource) -> Vec<Value> {
        let list = self.registry.list(&scope(resource), &Filter::default());
        let mut list = list.expect("list").0;
        list.retain(|object| object["metadata"]["name"] != "kubernetes");
        list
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
            let wake = reconcile(&self.registry, &self.settings, self.now).expect("reconcile");
            if self.registry.store().revision() == before {
                return wake;
            }
        }
        panic!("the controllers do not come to rest");
    }

    /// Act like an agent once: start one waiting Pod, and remove one that is shutting down.
    /// Returns whether there was something to do.
    fn work(&self) -> bool {
        if self.provision() {
            return true;
        }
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

    /// Create a volume for one claim that waits for the provisioner.
    fn provision(&self) -> bool {
        let claims = self.list(&PERSISTENT_VOLUME_CLAIMS);
        let mut waiting = claims.iter().filter(|claim| {
            claim["metadata"]["annotations"]["volume.kubernetes.io/storage-provisioner"]
                == "example.com/disk"
                && claim["spec"]["volumeName"].is_null()
                && claim["metadata"]["deletionTimestamp"].is_null()
        });
        let Some(claim) = waiting.next() else {
            return false;
        };
        let mut volume = volume(&format!("pv-{}", name(claim)), "1Gi");
        volume["metadata"]["annotations"] =
            json!({"pv.kubernetes.io/provisioned-by": "example.com/disk"});
        volume["spec"]["persistentVolumeReclaimPolicy"] = "Delete".into();
        volume["spec"]["storageClassName"] = claim["spec"]["storageClassName"].clone();
        volume["spec"]["claimRef"] = json!({
            "namespace": "default",
            "name": name(claim),
            "uid": claim["metadata"]["uid"],
        });
        self.create(&PERSISTENT_VOLUMES, volume);
        true
    }

    fn set_ready(&self, pod: &str) {
        let since = self.now.format(&Rfc3339).expect("format");
        let ready = json!({"type": "Ready", "status": "True", "lastTransitionTime": since});
        let status = json!({"status": {
            "phase": "Running",
            "startTime": since,
            "conditions": [ready],
        }});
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
fn a_new_size_is_shared_by_the_versions_of_a_rollout() {
    let cluster = Cluster::new();
    cluster.add_node("node-2", json!({}));
    let mut document = deployment(10, "nginx:1");
    document["spec"]["strategy"] = json!({"rollingUpdate": {"maxSurge": 3, "maxUnavailable": 2}});
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    cluster.change(image("broken:1"));
    cluster.run(|_| {});
    let sizes = || {
        let sets = cluster.list(&REPLICA_SETS);
        let size = |image: &str| {
            let mut sets = sets.iter();
            let is_wanted =
                |set: &&Value| set["spec"]["template"]["spec"]["containers"][0]["image"] == image;
            sets.find(is_wanted).expect("set")["spec"]["replicas"].clone()
        };
        (size("nginx:1"), size("broken:1"))
    };
    assert_eq!(sizes(), (json!(8), json!(5)));
    cluster.change(json!({"spec": {"replicas": 30}}));
    cluster.settle();
    assert_eq!(sizes(), (json!(20), json!(13)));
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
fn replication_controllers_work_like_replica_sets() {
    let cluster = Cluster::new();
    let template = json!({
        "metadata": {"labels": {"app": "web"}},
        "spec": {"containers": [{"name": "main", "image": "nginx:1"}]},
    });
    let controller = json!({
        "metadata": {"name": "web"},
        "spec": {"replicas": 2, "template": template},
    });
    let created = cluster.create(&REPLICATION_CONTROLLERS, controller);
    assert_eq!(created["spec"]["selector"], json!({"app": "web"}));
    assert_eq!(created["metadata"]["labels"], json!({"app": "web"}));
    cluster.run(|_| {});
    let status = cluster.get(&REPLICATION_CONTROLLERS, "web")["status"].clone();
    assert_eq!(
        (&status["readyReplicas"], &status["observedGeneration"]),
        (&json!(2), &json!(1))
    );

    let pod = name(&cluster.list(&PODS)[0]).to_owned();
    let labels = json!({"metadata": {"labels": {"app": "debug"}}});
    cluster.patch(&PODS, &pod, Part::Main, labels);
    cluster.run(|_| {});
    assert_eq!(cluster.list(&PODS).len(), 3);
    assert_eq!(
        cluster.get(&PODS, &pod)["metadata"]["ownerReferences"],
        json!([])
    );

    cluster.delete(&REPLICATION_CONTROLLERS, "web", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.names(), [pod]);
}

#[test]
fn budgets_count_the_wanted_pods() {
    let cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(4, "nginx:1"));
    let budget = |name: &str, key: &str, value: Value| {
        let selector = json!({"matchLabels": {"app": "web"}});
        let mut budget = json!({"metadata": {"name": name}, "spec": {"selector": selector}});
        budget["spec"][key] = value;
        cluster.create(&POD_DISRUPTION_BUDGETS, budget);
    };
    budget("percent", "minAvailable", "50%".into());
    budget("number", "maxUnavailable", 1.into());
    let status = |name: &str| {
        let status = cluster.get(&POD_DISRUPTION_BUDGETS, name)["status"].clone();
        let keys = [
            "expectedPods",
            "desiredHealthy",
            "currentHealthy",
            "disruptionsAllowed",
        ];
        keys.map(|key| status[key].as_i64().expect("number"))
    };
    cluster.settle();
    assert_eq!(status("percent"), [4, 2, 0, 0]);
    cluster.run(|_| {});
    assert_eq!(status("percent"), [4, 2, 4, 2]);
    assert_eq!(status("number"), [4, 3, 4, 1]);
}

#[test]
fn quotas_show_their_use_and_stop_controllers() {
    let cluster = Cluster::new();
    let hard = json!({"pods": "1", "count/deployments.apps": "5", "requests.memory": "1Gi"});
    let quota = json!({"metadata": {"name": "small"}, "spec": {"hard": hard}});
    cluster.create(&RESOURCE_QUOTAS, quota);
    let mut web = deployment(3, "nginx:1");
    web["spec"]["template"]["spec"]["containers"][0]["resources"] =
        json!({"requests": {"memory": "64Mi"}});
    cluster.create(&DEPLOYMENTS, web);
    // Every pass tries again and reports an event, but nothing else changes.
    let pass = || {
        reconcile(&cluster.registry, &cluster.settings, cluster.now).expect("reconcile");
        let sets = cluster.list(&REPLICA_SETS);
        sets.first()
            .map(|set| set["metadata"]["resourceVersion"].clone())
    };
    let mut versions: Vec<_> = (0..10).map(|_| pass()).collect();
    versions.drain(..5);
    versions.dedup();
    assert_eq!(versions.len(), 1, "{versions:?}");
    let status = cluster.get(&RESOURCE_QUOTAS, "small")["status"].clone();
    let used = json!({"pods": "1", "count/deployments.apps": "1", "requests.memory": "64Mi"});
    assert_eq!(status, json!({"hard": hard, "used": used}));
    let failure = |set: &Value| set["status"]["conditions"][0]["type"] == "ReplicaFailure";
    assert!(cluster.list(&REPLICA_SETS).iter().all(failure));

    // More room helps immediately.
    let hard = json!({"pods": "4", "requests.memory": null});
    cluster.patch(
        &RESOURCE_QUOTAS,
        "small",
        Part::Main,
        json!({"spec": {"hard": hard}}),
    );
    cluster.run(|_| {});
    assert_eq!(cluster.list(&PODS).len(), 3);
    assert!(!cluster.list(&REPLICA_SETS).iter().any(failure));
    let used = &cluster.get(&RESOURCE_QUOTAS, "small")["status"]["used"];
    assert_eq!(used, &json!({"pods": "3", "count/deployments.apps": "1"}));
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
        (
            &plain,
            json!({"resourceClaims": [{"name": "gpu", "resourceClaimName": "gpu"}]}),
            Some("cannot allocate devices"),
        ),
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
fn pods_share_a_port_at_different_addresses() {
    let cluster = Cluster::empty();
    cluster.add_node("node-1", json!({}));
    let start = |name: &str, address: &str, protocol: &str| {
        let port = json!({
            "containerPort": 80, "hostPort": 80, "hostIP": address, "protocol": protocol,
        });
        let spec = json!({"containers": [{"name": "main", "image": "nginx:1", "ports": [port]}]});
        cluster.create(&PODS, pod(name, &spec));
        cluster.settle();
        cluster.get(&PODS, name)["spec"]["nodeName"].is_string()
    };
    assert!(start("local", "127.0.0.1", "TCP"));
    assert!(start("public", "192.0.2.1", "TCP"));
    assert!(start("datagrams", "0.0.0.0", "UDP"));
    assert!(!start("same", "127.0.0.1", "TCP"));
    assert!(!start("everywhere", "", "TCP"));
    assert!(!start("other-datagrams", "127.0.0.1", "UDP"));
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

const TRACKING: &str = "batch.kubernetes.io/job-tracking";

fn job(spec: Value) -> Value {
    let mut job = json!({
        "metadata": {"name": "work"},
        "spec": {"template": {"spec": {
            "restartPolicy": "Never",
            "containers": [{"name": "main", "image": "tool:1"}],
        }}},
    });
    for (key, value) in spec.as_object().expect("object") {
        job["spec"][key] = value.clone();
    }
    job
}

impl Cluster {
    fn work_status(&self) -> Value {
        self.get(&JOBS, "work")["status"].clone()
    }

    fn work_conditions(&self) -> Vec<String> {
        let status = self.work_status();
        let conditions = status["conditions"].as_array().into_iter().flatten();
        conditions
            .filter(|condition| condition["status"] == "True")
            .map(|condition| {
                let text = |key: &str| condition[key].as_str().expect("text").to_owned();
                format!("{} {}", text("type"), text("reason"))
            })
            .collect()
    }

    /// The names of Pods that have not ended.
    fn unfinished(&self) -> Vec<String> {
        let pods = self.list(&PODS).into_iter();
        pods.filter(|pod| {
            ["Pending", "Running"].contains(&pod["status"]["phase"].as_str().unwrap())
        })
        .map(|pod| name(&pod).to_owned())
        .collect()
    }

    /// End a Pod with an exit code at the current time.
    fn end(&self, pod: &str, code: i64) {
        let phase = if code == 0 { "Succeeded" } else { "Failed" };
        let time = self.now.replace_nanosecond(0).expect("time");
        let end = json!({"exitCode": code, "finishedAt": time.format(&Rfc3339).expect("format")});
        let container = json!({
            "name": "main", "image": "", "imageID": "", "ready": false, "restartCount": 0,
            "state": {"terminated": end},
        });
        let status = json!({"status": {"phase": phase, "containerStatuses": [container]}});
        self.patch(&PODS, pod, Part::Status, status);
    }

    /// End one Pod, and let the controllers handle it.
    fn end_one(&self, code: i64) {
        self.end(&self.unfinished()[0], code);
        self.settle();
    }
}

#[test]
fn a_job_runs_pods_until_enough_succeed() {
    let cluster = Cluster::new();
    let created = cluster.create(&JOBS, job(json!({"completions": 3, "parallelism": 2})));
    cluster.run(|_| {});
    let pods = cluster.list(&PODS);
    assert_eq!(pods.len(), 2);
    for pod in &pods {
        assert_eq!(pod["metadata"]["finalizers"], json!([TRACKING]));
        let labels = &pod["metadata"]["labels"];
        assert_eq!(labels["job-name"], "work");
        assert_eq!(
            labels["batch.kubernetes.io/controller-uid"],
            created["metadata"]["uid"]
        );
    }
    let status = cluster.work_status();
    assert_eq!(
        (&status["active"], &status["ready"]),
        (&json!(2), &json!(2))
    );
    assert!(status["startTime"].is_string());

    cluster.end_one(0);
    assert_eq!(cluster.unfinished().len(), 2);
    cluster.end_one(0);
    // Only one is still missing.
    assert_eq!(cluster.unfinished().len(), 1);
    assert_eq!(cluster.work_status()["succeeded"], 2);
    cluster.end_one(0);
    let status = cluster.work_status();
    assert_eq!(
        (&status["active"], &status["succeeded"]),
        (&json!(0), &json!(3))
    );
    assert!(status["completionTime"].is_string());
    let conditions = cluster.work_conditions();
    let expected = [
        "SuccessCriteriaMet CompletionsReached",
        "Complete CompletionsReached",
    ];
    assert_eq!(conditions, expected);
    let pods = cluster.list(&PODS);
    assert!(
        pods.len() == 3
            && pods
                .iter()
                .all(|pod| pod["metadata"]["finalizers"].is_null()
                    || pod["metadata"]["finalizers"] == json!([]))
    );
    assert!(cluster.reasons().iter().any(|reason| reason == "Completed"));

    cluster.delete(&JOBS, "work", Propagation::Background);
    cluster.settle();
    assert!(cluster.list(&PODS).is_empty());
}

#[test]
fn failed_pods_are_replaced_after_a_growing_delay() {
    let mut cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({"backoffLimit": 2})));
    cluster.settle();
    for seconds in [10, 20] {
        cluster.end_one(1);
        assert!(cluster.unfinished().is_empty());
        cluster.now += Duration::seconds(seconds - 2);
        assert!(cluster.settle().is_some() && cluster.unfinished().is_empty());
        cluster.now += Duration::seconds(3);
        cluster.settle();
        assert_eq!(cluster.unfinished().len(), 1);
    }
    cluster.end_one(1);
    let expected = [
        "FailureTarget BackoffLimitExceeded",
        "Failed BackoffLimitExceeded",
    ];
    assert_eq!(cluster.work_conditions(), expected);
    let status = cluster.work_status();
    assert_eq!(
        (&status["failed"], &status["succeeded"]),
        (&json!(3), &json!(0))
    );
    assert!(status["completionTime"].is_null());
}

#[test]
fn results_are_counted_once() {
    let cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({"completions": 2, "parallelism": 2})));
    cluster.settle();
    let pods = cluster.unfinished();
    // Deleting a finished Pod right away does not lose its result.
    cluster.end(&pods[0], 0);
    cluster.delete(&PODS, &pods[0], Propagation::Background);
    cluster.settle();
    assert_eq!(cluster.work_status()["succeeded"], 1);
    assert_eq!(cluster.unfinished(), [pods[1].clone()]);
    assert_eq!(cluster.list(&PODS).len(), 1);

    // The server stopped after it removed the finalizer, but before it changed the counter.
    let pod = cluster.get(&PODS, &pods[1]);
    let list = json!({"succeeded": [pod["metadata"]["uid"]], "failed": []});
    cluster.end(&pods[1], 0);
    let patch = json!({"status": {"uncountedTerminatedPods": list}});
    cluster.patch(&JOBS, "work", Part::Status, patch);
    let patch = json!({"metadata": {"finalizers": null}});
    cluster.patch(&PODS, &pods[1], Part::Main, patch);
    cluster.settle();
    assert_eq!(cluster.work_status()["succeeded"], 2);
    assert_eq!(cluster.work_conditions().len(), 2);
}

#[test]
fn deleted_pods_count_as_failed() {
    let mut cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({})));
    cluster.run(|_| {});
    let pod = cluster.unfinished().remove(0);
    cluster.delete(&PODS, &pod, Propagation::Background);
    cluster.settle();
    assert_eq!(cluster.work_status()["failed"], 1);
    cluster.now += Duration::seconds(11);
    cluster.run(|_| {});
    let pods = cluster.unfinished();
    assert!(pods.len() == 1 && pods[0] != pod);
}

#[test]
fn indexed_jobs_run_every_index() {
    let mut cluster = Cluster::new();
    let spec = json!({"completions": 4, "parallelism": 4, "completionMode": "Indexed"});
    cluster.create(&JOBS, job(spec));
    cluster.settle();
    let index = |pod: &Value| {
        let index = &pod["metadata"]["annotations"]["batch.kubernetes.io/job-completion-index"];
        index.as_str().expect("index").to_owned()
    };
    let mut pods = cluster.list(&PODS);
    pods.sort_by_key(index);
    assert_eq!(
        pods.iter().map(index).collect::<Vec<_>>(),
        ["0", "1", "2", "3"]
    );
    assert_eq!(pods[2]["spec"]["hostname"], "work-2");
    assert!(name(&pods[2]).starts_with("work-2-"));
    let variable = &pods[2]["spec"]["containers"][0]["env"][0];
    assert_eq!(variable["name"], "JOB_COMPLETION_INDEX");

    for (pod, code) in pods.iter().zip([0, 0, 1, 0]) {
        cluster.end(name(pod), code);
    }
    cluster.settle();
    assert_eq!(cluster.work_status()["completedIndexes"], "0,1,3");
    cluster.now += Duration::seconds(11);
    cluster.settle();
    let retry = cluster.unfinished();
    assert!(retry.len() == 1 && retry[0].starts_with("work-2-"));

    // The Job can become smaller, so that the rest is not needed any more.
    let smaller = json!({"spec": {"completions": 2, "parallelism": 2}});
    cluster.patch(&JOBS, "work", Part::Main, smaller);
    cluster.run(|_| {});
    let status = cluster.work_status();
    assert_eq!(
        (&status["completedIndexes"], &status["succeeded"]),
        (&json!("0,1"), &json!(2))
    );
    assert_eq!(cluster.work_conditions().len(), 2);
}

#[test]
fn each_index_can_have_its_own_limit() {
    let mut cluster = Cluster::new();
    let spec = json!({
        "completions": 3, "parallelism": 3, "completionMode": "Indexed",
        "backoffLimitPerIndex": 1,
    });
    cluster.create(&JOBS, job(spec));
    cluster.settle();
    let pod_of = |cluster: &Cluster, index: &str| {
        let unfinished = cluster.unfinished();
        let key = "batch.kubernetes.io/job-completion-index";
        let mut pods = unfinished.into_iter();
        pods.find(|pod| cluster.get(&PODS, pod)["metadata"]["labels"][key] == index)
    };
    cluster.end(&pod_of(&cluster, "0").expect("pod"), 0);
    cluster.end(&pod_of(&cluster, "1").expect("pod"), 1);
    cluster.settle();
    assert!(pod_of(&cluster, "1").is_none());
    cluster.now += Duration::seconds(11);
    cluster.settle();
    let second = pod_of(&cluster, "1").expect("second attempt");
    let key = "batch.kubernetes.io/job-index-failure-count";
    assert_eq!(
        cluster.get(&PODS, &second)["metadata"]["annotations"][key],
        "1"
    );
    cluster.end(&second, 1);
    cluster.settle();
    assert_eq!(cluster.work_status()["failedIndexes"], "1");
    // The other index still gets its chance.
    cluster.end(&pod_of(&cluster, "2").expect("pod"), 0);
    cluster.settle();
    let status = cluster.work_status();
    assert_eq!(status["completedIndexes"], "0,2");
    assert_eq!(
        (&status["succeeded"], &status["failed"]),
        (&json!(2), &json!(2))
    );
    let conditions = cluster.work_conditions();
    assert_eq!(
        conditions,
        ["FailureTarget FailedIndexes", "Failed FailedIndexes"]
    );
    let pods = cluster.list(&PODS);
    assert!(
        pods.iter()
            .all(|pod| pod["metadata"]["finalizers"] == json!([]))
    );
}

#[test]
fn too_many_failed_indexes_end_a_job() {
    let cluster = Cluster::new();
    let rule = json!({"action": "FailIndex", "onExitCodes": {"operator": "In", "values": [7]}});
    let spec = json!({
        "completions": 4, "parallelism": 4, "completionMode": "Indexed",
        "backoffLimitPerIndex": 5, "maxFailedIndexes": 1, "podFailurePolicy": {"rules": [rule]},
    });
    cluster.create(&JOBS, job(spec));
    cluster.settle();
    cluster.end_one(7);
    assert_eq!(cluster.unfinished().len(), 3);
    cluster.end_one(7);
    cluster.run(|_| {});
    let reason = "MaxFailedIndexesExceeded";
    let expected = [
        format!("FailureTarget {reason}"),
        format!("Failed {reason}"),
    ];
    assert_eq!(cluster.work_conditions(), expected);
}

#[test]
fn some_indexes_can_be_enough() {
    let cluster = Cluster::new();
    let spec = json!({
        "completions": 4, "parallelism": 4, "completionMode": "Indexed",
        "successPolicy": {"rules": [{"succeededIndexes": "0-2", "succeededCount": 2}]},
    });
    cluster.create(&JOBS, job(spec));
    cluster.settle();
    let pods = cluster.list(&PODS);
    let index = |pod: &Value| {
        let labels = &pod["metadata"]["labels"];
        labels["batch.kubernetes.io/job-completion-index"].clone()
    };
    for wanted in ["3", "0", "2"] {
        assert!(cluster.work_conditions().is_empty());
        let pod = pods.iter().find(|pod| index(pod) == wanted).expect("pod");
        cluster.end(name(pod), 0);
        cluster.settle();
    }
    cluster.run(|_| {});
    let expected = ["SuccessCriteriaMet SuccessPolicy", "Complete SuccessPolicy"];
    assert_eq!(cluster.work_conditions(), expected);
}

#[test]
fn orphans_return_to_their_job() {
    let cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({"completions": 1})));
    cluster.settle();
    let pod = cluster.unfinished()[0].clone();
    let orphan = json!({"metadata": {"ownerReferences": null, "finalizers": null}});
    cluster.patch(&PODS, &pod, Part::Main, orphan);
    cluster.settle();
    assert_eq!(cluster.unfinished(), [pod.as_str()]);
    cluster.end(&pod, 0);
    cluster.settle();
    assert_eq!(cluster.work_status()["succeeded"], 1);
}

#[test]
fn pods_with_other_labels_leave_their_job() {
    let cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({})));
    cluster.settle();
    let pod = cluster.unfinished()[0].clone();
    let labels = json!({"metadata": {"labels": null}});
    cluster.patch(&PODS, &pod, Part::Main, labels);
    cluster.settle();
    let metadata = cluster.get(&PODS, &pod)["metadata"].clone();
    assert_eq!(metadata["ownerReferences"], json!([]));
    assert_eq!(metadata["finalizers"], json!([]));
    assert_eq!(cluster.unfinished().len(), 2);
}

#[test]
fn work_queues_end_after_the_first_success() {
    let cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({"parallelism": 3})));
    cluster.settle();
    cluster.end_one(0);
    assert_eq!(cluster.unfinished().len(), 2);
    assert!(cluster.work_conditions().is_empty());
    cluster.end_one(0);
    cluster.end_one(0);
    assert_eq!(cluster.work_conditions().len(), 2);
}

#[test]
fn jobs_can_be_suspended() {
    let cluster = Cluster::new();
    cluster.create(
        &JOBS,
        job(json!({"suspend": true, "parallelism": 2, "completions": 2})),
    );
    cluster.run(|_| {});
    assert!(cluster.list(&PODS).is_empty());
    assert_eq!(cluster.work_conditions(), ["Suspended JobSuspended"]);
    let suspend = |value: bool| {
        let patch = json!({"spec": {"suspend": value}});
        cluster.patch(&JOBS, "work", Part::Main, patch);
        cluster.run(|_| {});
    };
    suspend(false);
    assert_eq!(cluster.unfinished().len(), 2);
    assert!(cluster.work_conditions().is_empty());
    suspend(true);
    let status = cluster.work_status();
    assert!(cluster.list(&PODS).is_empty() && status["startTime"].is_null());
    // The Pods did nothing wrong.
    assert_eq!(status["failed"], 0);
}

#[test]
fn jobs_have_a_deadline_and_an_expiry() {
    let mut cluster = Cluster::new();
    let spec = json!({"activeDeadlineSeconds": 60, "ttlSecondsAfterFinished": 100});
    cluster.create(&JOBS, job(spec));
    cluster.run(|_| {});
    assert!(cluster.settle().is_some());
    cluster.now += Duration::seconds(61);
    cluster.run(|_| {});
    assert!(cluster.unfinished().is_empty());
    let expected = ["FailureTarget DeadlineExceeded", "Failed DeadlineExceeded"];
    assert_eq!(cluster.work_conditions(), expected);
    cluster.now += Duration::seconds(110);
    cluster.settle();
    assert!(cluster.list(&JOBS).is_empty());
}

#[test]
fn a_policy_decides_what_failures_mean() {
    let policy = json!({"podFailurePolicy": {"rules": [
        {"action": "FailJob", "onExitCodes": {"operator": "In", "values": [42]}},
        {"action": "Ignore", "onExitCodes": {
            "containerName": "main", "operator": "NotIn", "values": [1, 42],
        }},
    ]}, "backoffLimit": 1});
    let mut cluster = Cluster::new();
    cluster.create(&JOBS, job(policy));
    cluster.settle();
    for (code, failed) in [(7, 0), (1, 1)] {
        cluster.end_one(code);
        assert_eq!(cluster.work_status()["failed"], failed);
        cluster.now += Duration::seconds(30);
        cluster.settle();
        assert_eq!(cluster.unfinished().len(), 1);
    }
    cluster.end_one(42);
    let expected = ["FailureTarget PodFailurePolicy", "Failed PodFailurePolicy"];
    assert_eq!(cluster.work_conditions(), expected);
}

fn cron_job(spec: Value) -> Value {
    let mut cron_job = json!({
        "metadata": {"name": "tick"},
        "spec": {
            "schedule": "0 * * * *",
            "timeZone": "Etc/UTC",
            "jobTemplate": {"metadata": {"labels": {"app": "tick"}}, "spec": job(json!({}))["spec"]},
        },
    });
    for (key, value) in spec.as_object().expect("object") {
        cron_job["spec"][key] = value.clone();
    }
    cron_job
}

impl Cluster {
    /// Create a CronJob, and move the clock to a few seconds after its first time.
    fn with_cron_job(spec: Value) -> Self {
        let mut cluster = Self::new();
        cluster.create(&CRON_JOBS, cron_job(spec));
        let wake = cluster.settle();
        assert!(cluster.list(&JOBS).is_empty());
        cluster.now = wake.expect("time") + Duration::seconds(5);
        cluster.settle();
        cluster
    }

    fn next_hour(&mut self) {
        self.now += Duration::hours(1);
        self.settle();
    }

    fn cron_status(&self) -> Value {
        self.get(&CRON_JOBS, "tick")["status"].clone()
    }

    fn jobs(&self) -> Vec<String> {
        let jobs = self.list(&JOBS).into_iter();
        jobs.map(|job| name(&job).to_owned()).collect()
    }
}

#[test]
fn cron_jobs_start_jobs_on_time() {
    let mut cluster = Cluster::with_cron_job(json!({}));
    let jobs = cluster.list(&JOBS);
    assert_eq!(jobs.len(), 1);
    let time = cluster.now - Duration::seconds(5);
    assert_eq!(
        name(&jobs[0]),
        format!("tick-{}", time.unix_timestamp() / 60)
    );
    let metadata = &jobs[0]["metadata"];
    assert_eq!(metadata["labels"]["app"], "tick");
    assert_eq!(metadata["ownerReferences"][0]["kind"], "CronJob");
    let scheduled = &metadata["annotations"]["batch.kubernetes.io/cronjob-scheduled-timestamp"];
    assert!(scheduled.as_str().expect("time").ends_with("+00:00"));
    let status = cluster.cron_status();
    assert_eq!(
        status["lastScheduleTime"],
        time.format(&Rfc3339).expect("format")
    );
    assert_eq!(status["active"][0]["name"], metadata["name"]);
    assert_eq!(cluster.unfinished().len(), 1);

    // Missed times lead to a single Job.
    cluster.now += Duration::hours(5);
    cluster.settle();
    assert_eq!(cluster.jobs().len(), 2);

    for pod in cluster.unfinished() {
        cluster.end(&pod, 0);
    }
    cluster.settle();
    let status = cluster.cron_status();
    assert_eq!(status["active"], json!([]));
    assert!(status["lastSuccessfulTime"].is_string());

    cluster.delete(&CRON_JOBS, "tick", Propagation::Background);
    cluster.run(|_| {});
    assert!(cluster.jobs().is_empty() && cluster.list(&PODS).is_empty());
}

#[test]
fn cron_jobs_keep_a_limited_history() {
    let mut cluster = Cluster::with_cron_job(json!({"successfulJobsHistoryLimit": 2}));
    let mut all = Vec::new();
    for _ in 0..4 {
        all.extend(cluster.jobs().into_iter().last());
        cluster.end_one(0);
        cluster.next_hour();
    }
    // Two finished ones and the one that runs.
    let jobs = cluster.jobs();
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[..2], all[2..]);
    assert_eq!(cluster.unfinished().len(), 1);
}

#[test]
fn cron_jobs_can_avoid_overlaps() {
    let mut cluster = Cluster::with_cron_job(json!({"concurrencyPolicy": "Forbid"}));
    let first = cluster.jobs();
    cluster.next_hour();
    assert_eq!(cluster.jobs(), first);
    // The Job that had to wait starts now.
    cluster.end_one(0);
    assert_eq!(cluster.jobs().len(), 2);

    let mut cluster = Cluster::with_cron_job(json!({"concurrencyPolicy": "Replace"}));
    let first = cluster.jobs();
    cluster.next_hour();
    let jobs = cluster.jobs();
    assert!(jobs.len() == 1 && jobs != first);
}

#[test]
fn cron_jobs_can_skip_late_starts() {
    let mut cluster = Cluster::with_cron_job(json!({"startingDeadlineSeconds": 60}));
    assert_eq!(cluster.jobs().len(), 1);
    cluster.now += Duration::minutes(90);
    cluster.settle();
    assert_eq!(cluster.jobs().len(), 1);

    let suspend = json!({"spec": {"suspend": true}});
    cluster.patch(&CRON_JOBS, "tick", Part::Main, suspend);
    assert!(cluster.settle().is_none());
    cluster.now += Duration::minutes(30);
    cluster.settle();
    assert_eq!(cluster.jobs().len(), 1);
}

/// A StatefulSet or a DaemonSet with the name `db`.
fn numbered(image: &str, spec: Value) -> Value {
    let mut set = json!({
        "metadata": {"name": "db"},
        "spec": {
            "selector": {"matchLabels": {"app": "db"}},
            "template": {
                "metadata": {"labels": {"app": "db"}},
                "spec": {"containers": [{"name": "main", "image": image}]},
            },
        },
    });
    for (key, value) in spec.as_object().expect("object") {
        set["spec"][key] = value.clone();
    }
    set
}

impl Cluster {
    fn names(&self) -> Vec<String> {
        let pods = self.list(&PODS).into_iter();
        pods.map(|pod| name(&pod).to_owned()).collect()
    }

    /// The names of the Pods with their images.
    fn versions(&self) -> Vec<String> {
        let pods = self.list(&PODS).into_iter();
        pods.map(|pod| {
            let image = pod["spec"]["containers"][0]["image"].as_str();
            format!("{} {}", name(&pod), image.expect("image"))
        })
        .collect()
    }

    /// The number of Pods that are ready and not shutting down.
    fn ready(&self) -> usize {
        let is_working =
            |pod: &&Value| is_ready(pod) && pod["metadata"]["deletionTimestamp"].is_null();
        self.list(&PODS).iter().filter(is_working).count()
    }

    fn set_image(&self, resource: &'static Resource, version: &str) {
        self.patch(resource, "db", Part::Main, image(version));
    }
}

#[test]
fn stateful_sets_start_and_stop_in_order() {
    let cluster = Cluster::new();
    let spec = json!({"replicas": 3, "serviceName": "db"});
    cluster.create(&STATEFUL_SETS, numbered("db:1", spec));
    for count in 1..=3 {
        cluster.settle();
        let names: Vec<_> = (0..count).map(|ordinal| format!("db-{ordinal}")).collect();
        assert_eq!(cluster.names(), names);
        assert!(cluster.work());
    }
    cluster.run(|_| {});
    let pod = cluster.get(&PODS, "db-1");
    let labels = &pod["metadata"]["labels"];
    assert_eq!(labels["statefulset.kubernetes.io/pod-name"], "db-1");
    assert_eq!(labels["apps.kubernetes.io/pod-index"], "1");
    assert_eq!(
        (&pod["spec"]["hostname"], &pod["spec"]["subdomain"]),
        (&json!("db-1"), &json!("db"))
    );
    let status = cluster.get(&STATEFUL_SETS, "db")["status"].clone();
    for key in [
        "replicas",
        "readyReplicas",
        "availableReplicas",
        "currentReplicas",
        "updatedReplicas",
    ] {
        assert_eq!(status[key], 3, "{key}");
    }
    assert_eq!(
        labels["controller-revision-hash"],
        status["currentRevision"]
    );

    // A lost Pod returns with the same name.
    cluster.delete(&PODS, "db-1", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.names(), ["db-0", "db-1", "db-2"]);
    assert_ne!(
        cluster.get(&PODS, "db-1")["metadata"]["uid"],
        pod["metadata"]["uid"]
    );

    let patch = json!({"spec": {"replicas": 1}});
    cluster.patch(&STATEFUL_SETS, "db", Part::Main, patch);
    cluster.settle();
    let deleting =
        |name: &str| cluster.get(&PODS, name)["metadata"]["deletionTimestamp"].is_string();
    assert!(deleting("db-2") && !deleting("db-1"));
    cluster.run(|_| {});
    assert_eq!(cluster.names(), ["db-0"]);

    cluster.delete(&STATEFUL_SETS, "db", Propagation::Background);
    cluster.run(|_| {});
    assert!(cluster.names().is_empty() && cluster.list(&CONTROLLER_REVISIONS).is_empty());
}

#[test]
fn stateful_sets_do_not_shrink_while_a_pod_is_broken() {
    let cluster = Cluster::new();
    cluster.create(&STATEFUL_SETS, numbered("db:1", json!({"replicas": 3})));
    cluster.run(|_| {});
    let break_pod = |name: &str| {
        let ready = json!({"type": "Ready", "status": "False"});
        let status = json!({"status": {"phase": "Running", "conditions": [ready]}});
        cluster.patch(&PODS, name, Part::Status, status);
    };
    break_pod("db-0");
    break_pod("db-2");
    let patch = json!({"spec": {"replicas": 0}});
    cluster.patch(&STATEFUL_SETS, "db", Part::Main, patch);
    cluster.settle();
    let is_complete = || {
        let pods = cluster.list(&PODS);
        pods.len() == 3
            && pods
                .iter()
                .all(|pod| pod["metadata"]["deletionTimestamp"].is_null())
    };
    assert!(is_complete());
    cluster.set_ready("db-0");
    cluster.run(|_| {});
    assert!(cluster.names().is_empty());
}

#[test]
fn stateful_sets_update_from_the_end() {
    let cluster = Cluster::new();
    cluster.create(&STATEFUL_SETS, numbered("db:1", json!({"replicas": 3})));
    cluster.run(|_| {});
    let partition = |value: i64| {
        let patch = json!({"spec": {"updateStrategy": {"rollingUpdate": {"partition": value}}}});
        cluster.patch(&STATEFUL_SETS, "db", Part::Main, patch);
    };
    partition(2);
    cluster.set_image(&STATEFUL_SETS, "db:2");
    cluster.run(|cluster| assert!(cluster.ready() >= 2));
    assert_eq!(cluster.versions(), ["db-0 db:1", "db-1 db:1", "db-2 db:2"]);
    let status = cluster.get(&STATEFUL_SETS, "db")["status"].clone();
    assert_eq!(
        (&status["currentReplicas"], &status["updatedReplicas"]),
        (&json!(2), &json!(1))
    );
    assert_ne!(status["currentRevision"], status["updateRevision"]);

    // A Pod below the partition keeps its version, even if it is lost.
    cluster.delete(&PODS, "db-0", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.versions()[0], "db-0 db:1");

    partition(0);
    cluster.run(|cluster| {
        assert!(cluster.ready() >= 2);
        // The later Pod is always updated first.
        let versions = cluster.versions();
        assert!(
            !(versions.contains(&"db-0 db:2".into()) && versions.contains(&"db-1 db:1".into()))
        );
    });
    assert_eq!(cluster.versions(), ["db-0 db:2", "db-1 db:2", "db-2 db:2"]);
    let status = cluster.get(&STATEFUL_SETS, "db")["status"].clone();
    assert_eq!(status["currentRevision"], status["updateRevision"]);
    assert_eq!(cluster.list(&CONTROLLER_REVISIONS).len(), 2);

    // Returning to an earlier version uses its revision again.
    cluster.set_image(&STATEFUL_SETS, "db:1");
    cluster.run(|_| {});
    let mut numbers: Vec<_> = cluster
        .list(&CONTROLLER_REVISIONS)
        .iter()
        .map(|revision| revision["revision"].as_i64().expect("number"))
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [2, 3]);
}

#[test]
fn a_new_rollout_replaces_a_broken_one() {
    let cluster = Cluster::new();
    cluster.create(&STATEFUL_SETS, numbered("db:1", json!({"replicas": 2})));
    cluster.run(|_| {});
    cluster.set_image(&STATEFUL_SETS, "broken:1");
    cluster.run(|_| {});
    assert_eq!(cluster.versions(), ["db-0 db:1", "db-1 broken:1"]);
    cluster.set_image(&STATEFUL_SETS, "db:2");
    cluster.run(|cluster| assert!(cluster.ready() >= 1));
    assert_eq!(cluster.versions(), ["db-0 db:2", "db-1 db:2"]);
}

#[test]
fn stateful_sets_can_work_in_parallel() {
    let cluster = Cluster::new();
    let spec = json!({
        "replicas": 3,
        "ordinals": {"start": 5},
        "podManagementPolicy": "Parallel",
        "updateStrategy": {"type": "OnDelete"},
        "volumeClaimTemplates": [template()],
    });
    cluster.create(&STORAGE_CLASSES, storage_class("Immediate"));
    cluster.create(&STATEFUL_SETS, numbered("db:1", spec));
    cluster.settle();
    assert_eq!(cluster.names(), ["db-5", "db-6", "db-7"]);
    let volume = &cluster.get(&PODS, "db-6")["spec"]["volumes"][0];
    assert_eq!(volume["persistentVolumeClaim"]["claimName"], "data-db-6");
    cluster.run(|_| {});

    cluster.set_image(&STATEFUL_SETS, "db:2");
    cluster.run(|_| {});
    assert_eq!(cluster.images(), ["db:1", "db:1", "db:1"]);
    cluster.delete(&PODS, "db-5", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.versions(), ["db-5 db:2", "db-6 db:1", "db-7 db:1"]);
}

#[test]
fn orphans_return_to_their_stateful_set() {
    let cluster = Cluster::new();
    let set = numbered("db:1", json!({"replicas": 2}));
    cluster.create(&STATEFUL_SETS, set.clone());
    cluster.run(|_| {});
    let uids = || -> Vec<_> {
        let pods = cluster.list(&PODS).into_iter();
        pods.map(|pod| pod["metadata"]["uid"].clone()).collect()
    };
    let before = uids();
    cluster.delete(&STATEFUL_SETS, "db", Propagation::Orphan);
    cluster.run(|_| {});
    assert!(cluster.list(&STATEFUL_SETS).is_empty());
    let created = cluster.create(&STATEFUL_SETS, set);
    cluster.run(|_| {});
    assert_eq!(uids(), before);
    let owner = &cluster.get(&PODS, "db-0")["metadata"]["ownerReferences"][0]["uid"];
    assert_eq!(*owner, created["metadata"]["uid"]);
}

#[test]
fn daemon_sets_run_on_every_suitable_node() {
    let cluster = Cluster::new();
    let taint = |effect: &str| json!({"spec": {"taints": [{"key": "gpu", "effect": effect}]}});
    cluster.add_node("node-2", json!({"spec": {"unschedulable": true}}));
    cluster.add_node("node-3", taint("NoSchedule"));
    cluster.add_node("node-4", json!({"metadata": {"labels": {"disk": "hdd"}}}));
    let mut set = numbered("db:1", json!({}));
    set["spec"]["template"]["spec"]["nodeSelector"] = json!({"disk": "ssd"});
    cluster.create(&DAEMON_SETS, set);
    cluster.run(|_| {});
    let nodes = || {
        let pods = cluster.list(&PODS).into_iter();
        let mut nodes: Vec<_> = pods
            .map(|pod| pod["spec"]["nodeName"].as_str().expect("node").to_owned())
            .collect();
        nodes.sort();
        nodes
    };
    assert_eq!(nodes(), ["node-1", "node-2"]);
    let status = cluster.get(&DAEMON_SETS, "db")["status"].clone();
    for key in [
        "desiredNumberScheduled",
        "currentNumberScheduled",
        "numberReady",
        "numberAvailable",
        "updatedNumberScheduled",
    ] {
        assert_eq!(status[key], 2, "{key}");
    }

    // Pods stay on nodes that do not accept new ones, unless the node does not tolerate them.
    cluster.patch(&NODES, "node-2", Part::Main, taint("NoSchedule"));
    cluster.run(|_| {});
    assert_eq!(nodes(), ["node-1", "node-2"]);
    assert_eq!(
        cluster.get(&DAEMON_SETS, "db")["status"]["numberMisscheduled"],
        1
    );
    cluster.patch(&NODES, "node-2", Part::Main, taint("NoExecute"));
    cluster.patch(
        &NODES,
        "node-3",
        Part::Main,
        json!({"spec": {"taints": null}}),
    );
    cluster.run(|_| {});
    assert_eq!(nodes(), ["node-1", "node-3"]);
}

#[test]
fn taints_can_end_pods() {
    let mut cluster = Cluster::new();
    let pod = |name: &str, tolerations: Value| {
        json!({
            "metadata": {"name": name},
            "spec": {
                "terminationGracePeriodSeconds": 0,
                "containers": [{"name": "main", "image": "nginx:1"}],
                "tolerations": tolerations,
            },
        })
    };
    let all = json!({"operator": "Exists"});
    let some = |seconds: i64| json!({"key": "a", "value": "x", "effect": "NoExecute", "tolerationSeconds": seconds});
    cluster.create(&PODS, pod("stays", json!([all])));
    cluster.create(&PODS, pod("ends", json!([])));
    cluster.create(&PODS, pod("ends-later", json!([some(60)])));
    cluster.create(&PODS, pod("ends-last", json!([some(300), all])));
    cluster.run(|_| {});
    let taint = |others: Value| {
        let mut taints = vec![json!({"key": "a", "value": "x", "effect": "NoExecute"})];
        taints.extend(others.as_array().expect("list").iter().cloned());
        json!({"spec": {"taints": taints}})
    };
    let names = |cluster: &Cluster| {
        let pods = cluster.list(&PODS);
        let mut names: Vec<_> = pods.iter().map(|pod| name(pod).to_owned()).collect();
        names.sort();
        names
    };
    assert_eq!(names(&cluster).len(), 4);
    cluster.patch(&NODES, "node-1", Part::Main, taint(json!([])));
    cluster.run(|_| {});
    assert_eq!(names(&cluster), ["ends-last", "ends-later", "stays"]);

    // The time does not start again when other taints change.
    let added =
        |cluster: &Cluster| cluster.get(&NODES, "node-1")["spec"]["taints"][0]["timeAdded"].clone();
    let before = added(&cluster);
    assert!(before.is_string());
    let other = json!([{"key": "b", "effect": "NoSchedule"}]);
    cluster.patch(&NODES, "node-1", Part::Main, taint(other));
    assert_eq!(added(&cluster), before);
    let wake = reconcile(&cluster.registry, &cluster.settings, cluster.now).expect("reconcile");
    let wait = wake.expect("a time") - cluster.now;
    assert!(
        (Duration::seconds(50)..Duration::seconds(65)).contains(&wait),
        "{wait}"
    );
    cluster.now += Duration::seconds(65);
    cluster.run(|_| {});
    assert_eq!(names(&cluster), ["ends-last", "stays"]);
    cluster.now += Duration::seconds(300);
    cluster.run(|_| {});
    assert_eq!(names(&cluster), ["stays"]);
}

#[test]
fn daemon_sets_update_within_the_limits() {
    let update = |strategy: Value, minimum: usize, maximum: usize| {
        let cluster = Cluster::new();
        cluster.add_node("node-2", json!({}));
        cluster.add_node("node-3", json!({}));
        let spec = json!({"updateStrategy": {"rollingUpdate": strategy}});
        cluster.create(&DAEMON_SETS, numbered("db:1", spec));
        cluster.run(|_| {});
        cluster.set_image(&DAEMON_SETS, "db:2");
        cluster.run(|cluster| {
            assert!(cluster.ready() >= minimum && cluster.names().len() <= maximum);
        });
        assert_eq!(cluster.images(), ["db:2", "db:2", "db:2"]);

        // A broken version stops the rollout, and the next one repairs it.
        cluster.set_image(&DAEMON_SETS, "broken:1");
        cluster.run(|cluster| assert!(cluster.ready() >= minimum));
        cluster.set_image(&DAEMON_SETS, "db:3");
        cluster.run(|cluster| assert!(cluster.ready() >= minimum));
        assert_eq!(cluster.images(), ["db:3", "db:3", "db:3"]);
    };
    update(json!({}), 2, 3);
    update(json!({"maxUnavailable": 0, "maxSurge": 1}), 3, 4);
}

#[test]
fn failed_daemon_pods_are_replaced_slowly() {
    let mut cluster = Cluster::new();
    cluster.create(&DAEMON_SETS, numbered("db:1", json!({})));
    cluster.run(|_| {});
    let first = cluster.names();
    cluster.end(&first[0], 1);
    assert!(cluster.settle().is_some());
    assert_eq!(cluster.names(), first);
    cluster.now += Duration::seconds(11);
    cluster.run(|_| {});
    let names = cluster.names();
    assert!(names.len() == 1 && names != first);
}

impl Cluster {
    /// Create a running Pod with an address.
    fn add_backend(&self, name: &str, address: &str, port: i64) {
        self.create(
            &PODS,
            json!({
                "metadata": {"name": name, "labels": {"app": "web"}},
                "spec": {"containers": [{
                    "name": "main",
                    "image": "web:1",
                    "ports": [{"name": "http", "containerPort": port}],
                }]},
            }),
        );
        self.settle();
        let status = json!({"status": {"phase": "Running", "podIP": address}});
        self.patch(&PODS, name, Part::Status, status);
    }

    /// The ports of each slice, and its addresses with their conditions.
    fn slices(&self) -> Vec<String> {
        let slices = self.list(&ENDPOINT_SLICES).into_iter();
        let mut slices: Vec<_> = slices
            .map(|slice| {
                assert_eq!(
                    slice["metadata"]["labels"]["kubernetes.io/service-name"],
                    "web"
                );
                let list = |key: &str| slice[key].as_array().cloned().unwrap_or_default();
                let ports: Vec<_> = list("ports")
                    .iter()
                    .map(|port| port["port"].to_string())
                    .collect();
                let endpoints = list("endpoints").into_iter().map(|endpoint| {
                    let is = |key: &str| endpoint["conditions"][key] == true;
                    let state = [("ready", "r"), ("serving", "s"), ("terminating", "t")];
                    let state: String = state
                        .iter()
                        .filter(|(key, _)| is(key))
                        .map(|(_, text)| *text)
                        .collect();
                    format!(
                        "{} {state}",
                        endpoint["addresses"][0].as_str().expect("address")
                    )
                });
                format!(
                    "{}: {}",
                    ports.join(","),
                    endpoints.collect::<Vec<_>>().join(", ")
                )
            })
            .collect();
        slices.sort();
        slices
    }
}

#[test]
fn services_list_their_pods() {
    let cluster = Cluster::new();
    let web = |change: Value| {
        let mut service = json!({"metadata": {"name": "web"}, "spec": {
            "selector": {"app": "web"},
            "ports": [{"port": 80, "targetPort": "http"}],
        }});
        for (key, value) in change.as_object().expect("object") {
            service["spec"][key] = value.clone();
        }
        service
    };
    cluster.create(&SERVICES, web(json!({})));
    cluster.settle();
    assert_eq!(cluster.slices(), [": "]);
    cluster.add_backend("a", "10.42.0.2", 8080);
    cluster.add_backend("b", "10.42.0.3", 8080);
    // The same name can mean another number.
    cluster.add_backend("c", "10.42.0.4", 9090);
    let ready = json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}});
    for pod in ["a", "c"] {
        cluster.patch(&PODS, pod, Part::Status, ready.clone());
    }
    cluster.settle();
    assert_eq!(
        cluster.slices(),
        ["8080: 10.42.0.2 rs, 10.42.0.3 ", "9090: 10.42.0.4 rs"]
    );
    let endpoints = cluster.get(&ENDPOINTS, "web");
    let subsets = endpoints["subsets"].as_array().expect("subsets");
    let first = &subsets[0];
    assert_eq!(subsets.len(), 2);
    assert_eq!(first["addresses"][0]["ip"], "10.42.0.2");
    assert_eq!(first["notReadyAddresses"][0]["targetRef"]["name"], "b");
    assert_eq!(first["ports"], json!([{"port": 8080, "protocol": "TCP"}]));

    // Pods that stop still serve open connections, and finished ones do not count.
    cluster.delete(&PODS, "a", Propagation::Background);
    cluster.patch(
        &PODS,
        "c",
        Part::Status,
        json!({"status": {"phase": "Failed"}}),
    );
    cluster.settle();
    assert_eq!(cluster.slices(), ["8080: 10.42.0.2 st, 10.42.0.3 "]);
    assert!(cluster.get(&ENDPOINTS, "web")["subsets"][0]["addresses"].is_null());

    // Somebody else's changes do not last.
    let slice = name(&cluster.list(&ENDPOINT_SLICES)[0]).to_owned();
    cluster.delete(&ENDPOINT_SLICES, &slice, Propagation::Background);
    cluster.settle();
    assert_eq!(cluster.slices().len(), 1);

    let publish = json!({"spec": {"publishNotReadyAddresses": true}});
    cluster.patch(&SERVICES, "web", Part::Main, publish);
    cluster.settle();
    assert_eq!(cluster.slices(), ["8080: 10.42.0.2 rst, 10.42.0.3 rs"]);

    cluster.delete(&SERVICES, "web", Propagation::Background);
    cluster.settle();
    assert!(cluster.list(&ENDPOINT_SLICES).is_empty() && cluster.list(&ENDPOINTS).is_empty());
}

#[test]
fn users_can_write_endpoints_themselves() {
    let cluster = Cluster::new();
    let service = json!({"metadata": {"name": "web"}, "spec": {"ports": [{"port": 5432}]}});
    cluster.create(&SERVICES, service);
    cluster.settle();
    assert!(cluster.list(&ENDPOINT_SLICES).is_empty());
    let subset = json!({"addresses": [{"ip": "192.0.2.7"}], "ports": [{"port": 5432}]});
    let endpoints = json!({"metadata": {"name": "web"}, "subsets": [subset]});
    cluster.create(&ENDPOINTS, endpoints);
    cluster.settle();
    assert_eq!(cluster.slices(), ["5432: 192.0.2.7 r"]);
    let patch = json!({"subsets": []});
    cluster.patch(&ENDPOINTS, "web", Part::Main, patch);
    cluster.settle();
    assert!(cluster.list(&ENDPOINT_SLICES).is_empty());
}

#[test]
fn pods_can_find_the_api() {
    let cluster = Cluster::new();
    cluster.settle();
    let check = || {
        let service = cluster.get(&SERVICES, "kubernetes");
        assert_eq!(service["spec"]["clusterIP"], "10.43.0.1");
        assert_eq!(service["spec"]["ports"][0]["port"], 443);
        let endpoints = cluster.get(&ENDPOINTS, "kubernetes");
        assert_eq!(endpoints["subsets"][0]["ports"][0]["port"], 6443);
        let slice = cluster.get(&ENDPOINT_SLICES, "kubernetes");
        assert_eq!(slice["endpoints"][0]["addresses"], json!(["10.43.0.1"]));
        service
    };
    let service = check();
    // Changes of users do not last, but others can add labels.
    let patch = json!({
        "metadata": {"labels": {"team": "a"}},
        "spec": {"ports": [{"port": 444}]},
    });
    cluster.patch(&SERVICES, "kubernetes", Part::Main, patch);
    cluster.settle();
    assert_eq!(check()["metadata"]["labels"]["team"], "a");
    cluster.delete(&SERVICES, "kubernetes", Propagation::Background);
    cluster.settle();
    assert_ne!(check()["metadata"]["uid"], service["metadata"]["uid"]);
}

#[test]
fn add_ons_follow_the_configuration() {
    let mut cluster = Cluster::new();
    let set = |cluster: &mut Cluster, dns| {
        cluster.settings.addons = Some(AddonsConfig {
            dns,
            ingress: dns,
            load_balancer: true,
            storage: dns,
        });
        cluster.settle();
    };
    let scope = |resource| Scope {
        resource,
        namespace: Some("kube-system".to_owned()),
    };
    let find =
        |cluster: &Cluster, resource, name: &str| cluster.registry.get(&scope(resource), name).ok();
    set(&mut cluster, true);
    let service = find(&cluster, &SERVICES, "kube-dns").expect("service");
    assert_eq!(service["spec"]["clusterIP"], "10.43.0.10");
    assert!(find(&cluster, &DEPLOYMENTS, "traefik").is_some());

    // Users can change objects, until kubelik has another version of them.
    let patch = |change: Value| {
        let merge = PatchType::Merge;
        let ignore = FieldValidation::Ignore;
        let scope = scope(&DEPLOYMENTS);
        cluster
            .registry
            .patch(&scope, "coredns", Part::Main, merge, &change, ignore)
            .expect("patch");
    };
    let replicas = |cluster: &Cluster| {
        let deployment = find(cluster, &DEPLOYMENTS, "coredns").expect("deployment");
        deployment["spec"]["replicas"].clone()
    };
    patch(json!({"spec": {"replicas": 2}}));
    cluster.settle();
    assert_eq!(replicas(&cluster), 2);
    patch(json!({"metadata": {"annotations": {"kubelik.dev/version": "old"}}}));
    cluster.settle();
    assert_eq!(replicas(&cluster), 1);

    set(&mut cluster, false);
    assert!(find(&cluster, &DEPLOYMENTS, "coredns").is_none());
    assert!(find(&cluster, &SERVICES, "kube-dns").is_none());
    assert!(find(&cluster, &SERVICES, "traefik").is_none());

    // The same name does not make an object part of an add-on.
    let map = json!({"metadata": {"name": "coredns"}, "data": {"a": "b"}});
    let maps = scope(&CONFIG_MAPS);
    let ignore = FieldValidation::Ignore;
    cluster.registry.create(&maps, map, ignore).expect("create");
    cluster.settle();
    assert!(find(&cluster, &CONFIG_MAPS, "coredns").is_some());
}

#[test]
fn many_endpoints_need_several_slices() {
    let cluster = Cluster::new();
    let service = json!({"metadata": {"name": "web"}, "spec": {"ports": [{"port": 80}]}});
    cluster.create(&SERVICES, service);
    let addresses: Vec<_> = (0..250)
        .map(|index| json!({"ip": format!("192.0.2.{index}")}))
        .collect();
    let subset = json!({"addresses": addresses, "ports": [{"port": 80}]});
    let endpoints = json!({"metadata": {"name": "web"}, "subsets": [subset]});
    cluster.create(&ENDPOINTS, endpoints);
    cluster.settle();
    let mut counts: Vec<_> = cluster
        .list(&ENDPOINT_SLICES)
        .iter()
        .map(|slice| slice["endpoints"].as_array().expect("endpoints").len())
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, [50, 100, 100]);
}

#[test]
fn namespaces_are_prepared_for_service_accounts() {
    let cluster = Cluster::new();
    cluster.settle();
    let map = cluster.get(&CONFIG_MAPS, "kube-root-ca.crt");
    assert_eq!(map["data"]["ca.crt"], "authority");
    let uid = cluster.get(&SERVICE_ACCOUNTS, "default")["metadata"]["uid"].clone();

    let change = json!({"data": {"ca.crt": "other"}});
    cluster.patch(&CONFIG_MAPS, "kube-root-ca.crt", Part::Main, change);
    cluster.delete(&SERVICE_ACCOUNTS, "default", Propagation::Background);
    cluster.settle();
    let map = cluster.get(&CONFIG_MAPS, "kube-root-ca.crt");
    assert_eq!(map["data"]["ca.crt"], "authority");
    assert_ne!(
        cluster.get(&SERVICE_ACCOUNTS, "default")["metadata"]["uid"],
        uid
    );
}

#[test]
fn secrets_get_tokens_and_end_with_their_account() {
    let cluster = Cluster::new();
    let secret = json!({
        "metadata": {
            "name": "token",
            "annotations": {"kubernetes.io/service-account.name": "builder"},
        },
        "type": "kubernetes.io/service-account-token",
    });
    cluster.create(&SECRETS, secret);
    cluster.settle();
    // The account can come later.
    assert!(cluster.get(&SECRETS, "token")["data"].is_null());
    let account = json!({"metadata": {"name": "builder"}});
    cluster.create(&SERVICE_ACCOUNTS, account.clone());
    cluster.settle();
    let filled = cluster.get(&SECRETS, "token");
    assert_eq!(filled["data"]["ca.crt"], "YXV0aG9yaXR5");
    assert_eq!(filled["data"]["namespace"], "ZGVmYXVsdA==");
    let token = filled["data"]["token"].as_str().expect("token");
    assert!(token.len() > 100);

    let change = json!({"data": {"token": "YnJva2Vu"}});
    cluster.patch(&SECRETS, "token", Part::Main, change);
    cluster.settle();
    let repaired = cluster.get(&SECRETS, "token")["data"]["token"].clone();
    assert!(repaired.as_str().is_some_and(|token| token.len() > 100));

    // An account with the same name is not the same account.
    cluster.delete(&SERVICE_ACCOUNTS, "builder", Propagation::Background);
    cluster.create(&SERVICE_ACCOUNTS, account);
    cluster.settle();
    assert!(cluster.list(&SECRETS).is_empty());
}

#[test]
fn combined_roles_follow_their_parts() {
    let cluster = Cluster::new();
    cluster.settle();
    let resources = |name: &str| -> Vec<String> {
        let role = cluster.get(&CLUSTER_ROLES, name);
        let rules = role["rules"].as_array().expect("rules").iter();
        let resources = rules.flat_map(|rule| rule["resources"].as_array().expect("resources"));
        resources
            .map(|name| name.as_str().expect("name").to_owned())
            .collect()
    };
    let has = |role: &str, resource: &str| resources(role).iter().any(|name| name == resource);
    assert!(has("view", "pods") && !has("view", "secrets"));
    assert!(has("edit", "pods") && has("edit", "secrets") && !has("edit", "roles"));
    assert!(has("admin", "pods") && has("admin", "secrets") && has("admin", "roles"));

    let extension = json!({
        "metadata": {
            "name": "widgets",
            "labels": {"rbac.authorization.k8s.io/aggregate-to-view": "true"},
        },
        "rules": [{"apiGroups": ["example.com"], "resources": ["widgets"], "verbs": ["get"]}],
    });
    cluster.create(&CLUSTER_ROLES, extension);
    cluster.settle();
    assert!(
        ["view", "edit", "admin"]
            .iter()
            .all(|role| has(role, "widgets"))
    );
    cluster.delete(&CLUSTER_ROLES, "widgets", Propagation::Background);
    cluster.settle();
    assert!(
        !["view", "edit", "admin"]
            .iter()
            .any(|role| has(role, "widgets"))
    );
}

#[test]
fn important_pods_replace_others() {
    let cluster = Cluster::new();
    for (name, value) in [("high", 1000), ("low", 10)] {
        cluster.create(
            &PRIORITY_CLASSES,
            json!({"metadata": {"name": name}, "value": value}),
        );
    }
    let create = |name: &str, class: &str, cpu: &str| {
        let mut spec = container(&json!({"cpu": cpu}));
        if !class.is_empty() {
            spec["priorityClassName"] = class.into();
        }
        cluster.create(&PODS, pod(name, &spec))
    };
    let node = |name: &str| cluster.get(&PODS, name)["spec"]["nodeName"].clone();
    let is_deleting =
        |name: &str| cluster.get(&PODS, name)["metadata"]["deletionTimestamp"].is_string();
    assert_eq!(create("small", "", "500m")["spec"]["priority"], 0);
    assert_eq!(create("medium", "low", "1")["spec"]["priority"], 10);
    cluster.settle();

    // The least important Pod that makes enough room has to go.
    create("first", "high", "1");
    cluster.settle();
    assert!(is_deleting("small") && !is_deleting("medium"));
    let first = cluster.get(&PODS, "first");
    assert_eq!(first["status"]["nominatedNodeName"], "node-1");
    let victim = cluster.get(&PODS, "small");
    let conditions = victim["status"]["conditions"]
        .as_array()
        .expect("conditions");
    assert!(
        conditions
            .iter()
            .any(|entry| entry["type"] == "DisruptionTarget")
    );
    assert!(cluster.reasons().iter().any(|reason| reason == "Preempted"));

    // Nobody else takes the room in the meantime.
    create("late", "", "500m");
    cluster.settle();
    assert!(node("late").is_null());
    cluster.run(|_| {});
    assert_eq!(node("first"), "node-1");
    assert!(cluster.get(&PODS, "first")["status"]["nominatedNodeName"].is_null());
    assert!(!is_deleting("medium") && node("late").is_null());

    // Pods with the same priority stay, and also if it would not help.
    create("second", "high", "1500m");
    cluster.run(|_| {});
    assert!(node("second").is_null());
    assert!(!is_deleting("medium") && !is_deleting("first"));
}

#[test]
fn pods_that_have_to_go_are_counted_once() {
    let cluster = Cluster::empty();
    for name in ["node-1", "node-2"] {
        cluster.add_node(name, json!({}));
    }
    for (name, value) in [("high", 1000), ("middle", 20), ("low", 10)] {
        let class = json!({"metadata": {"name": name}, "value": value});
        cluster.create(&PRIORITY_CLASSES, class);
    }
    let create = |name: &str, class: &str, cpu: &str, node: Option<&str>| {
        let mut spec = container(&json!({"cpu": cpu}));
        if !class.is_empty() {
            spec["priorityClassName"] = class.into();
        }
        if let Some(node) = node {
            spec["nodeName"] = node.into();
        }
        cluster.create(&PODS, pod(name, &spec));
    };
    create("large", "low", "2", Some("node-1"));
    create("important", "middle", "1", Some("node-2"));
    create("small", "", "1", Some("node-2"));
    cluster.settle();
    // Both find a place on the first node when the large Pod is gone.
    create("first", "high", "1500m", None);
    create("second", "high", "500m", None);
    cluster.settle();
    let is_deleting =
        |name: &str| cluster.get(&PODS, name)["metadata"]["deletionTimestamp"].is_string();
    assert!(is_deleting("large") && !is_deleting("important"));
    assert!(!is_deleting("small"));
    cluster.run(|_| {});
    for name in ["first", "second"] {
        assert_eq!(cluster.get(&PODS, name)["spec"]["nodeName"], "node-1");
    }
}

#[test]
fn pods_wait_for_others_that_already_stop() {
    let cluster = Cluster::new();
    let class = json!({"metadata": {"name": "high"}, "value": 1000});
    cluster.create(&PRIORITY_CLASSES, class);
    for name in ["stopping", "running"] {
        let mut document = pod(name, &container(&json!({"cpu": "1"})));
        document["metadata"]["finalizers"] = json!(["example.com/wait"]);
        cluster.create(&PODS, document);
    }
    cluster.run(|_| {});
    cluster.delete(&PODS, "stopping", Propagation::Background);
    let mut spec = container(&json!({"cpu": "1"}));
    spec["priorityClassName"] = "high".into();
    cluster.create(&PODS, pod("important", &spec));
    cluster.settle();
    let important = || cluster.get(&PODS, "important");
    let is_deleting = || cluster.get(&PODS, "running")["metadata"]["deletionTimestamp"].is_string();
    assert!(important()["spec"]["nodeName"].is_null() && !is_deleting());
    // The finalizer keeps the object, but no resources once the containers ended.
    let status = json!({"status": {"phase": "Succeeded"}});
    cluster.patch(&PODS, "stopping", Part::Status, status);
    cluster.settle();
    assert_eq!(important()["spec"]["nodeName"], "node-1");
    assert!(!is_deleting());
}

#[test]
fn some_pods_never_replace_others() {
    let cluster = Cluster::new();
    let class = json!({
        "metadata": {"name": "patient"}, "value": 1000, "preemptionPolicy": "Never",
    });
    cluster.create(&PRIORITY_CLASSES, class);
    cluster.create(&PODS, pod("running", &container(&json!({"cpu": "2"}))));
    cluster.settle();
    cluster.create(&PODS, pod("early", &container(&json!({"cpu": "1"}))));
    let mut spec = container(&json!({"cpu": "2"}));
    spec["priorityClassName"] = "patient".into();
    cluster.create(&PODS, pod("patient", &spec));
    cluster.run(|_| {});
    assert_eq!(cluster.get(&PODS, "running")["spec"]["nodeName"], "node-1");
    // It is still the first in the queue.
    cluster.delete(&PODS, "running", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.get(&PODS, "patient")["spec"]["nodeName"], "node-1");
    assert!(cluster.get(&PODS, "early")["spec"]["nodeName"].is_null());
}

#[test]
fn wishes_decide_between_suitable_nodes() {
    let prefer = |weight: i64, key: &str| {
        let term = json!({"matchExpressions": [{"key": key, "operator": "Exists"}]});
        json!({"weight": weight, "preference": term})
    };
    let affinity = |wishes: Value| {
        let node = json!({"preferredDuringSchedulingIgnoredDuringExecution": wishes});
        json!({"affinity": {"nodeAffinity": node}})
    };
    let labels = |key: &str| json!({"metadata": {"labels": {key: "yes"}}});
    let avoid = json!({"spec": {"taints": [{"key": "old", "effect": "PreferNoSchedule"}]}});
    for (changes, spec, expected) in [
        (
            [json!({}), labels("fast")],
            affinity(json!([prefer(1, "fast")])),
            "node-2",
        ),
        (
            [labels("near"), labels("fast")],
            affinity(json!([prefer(10, "near"), prefer(20, "fast")])),
            "node-2",
        ),
        (
            [json!({}), json!({})],
            affinity(json!([prefer(1, "fast")])),
            "node-1",
        ),
        ([avoid.clone(), json!({})], json!({}), "node-2"),
        ([avoid.clone(), avoid], json!({}), "node-1"),
    ] {
        let cluster = Cluster::empty();
        for (name, change) in ["node-1", "node-2"].iter().zip(changes) {
            cluster.add_node(name, change);
        }
        cluster.create(&PODS, pod("web", &spec));
        cluster.settle();
        assert_eq!(
            cluster.get(&PODS, "web")["spec"]["nodeName"],
            expected,
            "{spec}"
        );
    }
}

fn storage_class(mode: &str) -> Value {
    json!({
        "metadata": {
            "name": "disk",
            "annotations": {"storageclass.kubernetes.io/is-default-class": "true"},
        },
        "provisioner": "example.com/disk",
        "volumeBindingMode": mode,
    })
}

fn volume(name: &str, size: &str) -> Value {
    json!({
        "metadata": {"name": name},
        "spec": {
            "accessModes": ["ReadWriteOnce"],
            "capacity": {"storage": size},
            "hostPath": {"path": "/data"},
        },
    })
}

fn claim(name: &str, size: &str) -> Value {
    json!({
        "metadata": {"name": name},
        "spec": {
            "accessModes": ["ReadWriteOnce"],
            "resources": {"requests": {"storage": size}},
        },
    })
}

/// A claim for a StatefulSet.
fn template() -> Value {
    claim("data", "1Gi")
}

fn uses_claim(claim: &str) -> Value {
    json!({"volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": claim}}]})
}

impl Cluster {
    fn phase(&self, resource: &'static Resource, name: &str) -> String {
        let phase = &self.get(resource, name)["status"]["phase"];
        phase.as_str().expect("phase").to_owned()
    }

    fn volume_of(&self, claim: &str) -> Value {
        self.get(&PERSISTENT_VOLUME_CLAIMS, claim)["spec"]["volumeName"].clone()
    }

    fn all_names(&self, resource: &'static Resource) -> Vec<String> {
        let objects = self.list(resource);
        objects
            .iter()
            .map(|object| name(object).to_owned())
            .collect()
    }

    /// Why a Pod has no node.
    fn obstacle(&self, pod: &str) -> String {
        let pod = self.get(&PODS, pod);
        let message = &pod["status"]["conditions"][0]["message"];
        message.as_str().unwrap_or_default().to_owned()
    }
}

#[test]
fn claims_get_the_smallest_volume_that_fits() {
    let cluster = Cluster::new();
    for (name, size) in [("large", "10Gi"), ("medium", "3Gi"), ("small", "1Gi")] {
        cluster.create(&PERSISTENT_VOLUMES, volume(name, size));
    }
    let mut labeled = claim("labeled", "1Gi");
    labeled["spec"]["selector"] = json!({"matchLabels": {"disk": "fast"}});
    let mut shared = claim("shared", "1Gi");
    shared["spec"]["accessModes"] = json!(["ReadWriteMany"]);
    for claim in [claim("a", "2Gi"), claim("b", "20Gi"), labeled, shared] {
        cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim);
    }
    cluster.settle();
    assert_eq!(cluster.volume_of("a"), "medium");
    let claim_a = cluster.get(&PERSISTENT_VOLUME_CLAIMS, "a");
    assert_eq!(claim_a["status"]["capacity"]["storage"], "3Gi");
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "medium"), "Bound");
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "large"), "Available");
    for claim in ["b", "labeled", "shared"] {
        assert_eq!(cluster.phase(&PERSISTENT_VOLUME_CLAIMS, claim), "Pending");
    }
    let labels = json!({"metadata": {"labels": {"disk": "fast"}}});
    cluster.patch(&PERSISTENT_VOLUMES, "large", Part::Main, labels);
    cluster.settle();
    assert_eq!(cluster.volume_of("labeled"), "large");

    // The data stays, and nobody else gets it.
    cluster.delete(&PERSISTENT_VOLUME_CLAIMS, "a", Propagation::Background);
    cluster.settle();
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "medium"), "Released");
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim("a", "2Gi"));
    cluster.settle();
    assert_eq!(cluster.volume_of("a"), Value::Null);
    let release = json!({"spec": {"claimRef": null}});
    cluster.patch(&PERSISTENT_VOLUMES, "medium", Part::Main, release);
    cluster.settle();
    assert_eq!(cluster.volume_of("a"), "medium");

    // A claim never gets a new volume in place of a lost one.
    cluster.delete(&PERSISTENT_VOLUMES, "medium", Propagation::Background);
    cluster.settle();
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "medium"), "Bound");
    let forced = json!({"metadata": {"finalizers": null}});
    cluster.patch(&PERSISTENT_VOLUMES, "medium", Part::Main, forced);
    cluster.settle();
    assert_eq!(cluster.phase(&PERSISTENT_VOLUME_CLAIMS, "a"), "Lost");
}

#[test]
fn users_can_choose_the_volume() {
    let cluster = Cluster::new();
    cluster.create(&PERSISTENT_VOLUMES, volume("first", "1Gi"));
    let mut reserved = volume("reserved", "5Gi");
    reserved["spec"]["claimRef"] = json!({"namespace": "default", "name": "a"});
    cluster.create(&PERSISTENT_VOLUMES, reserved);
    let mut chosen = claim("b", "1Gi");
    chosen["spec"]["volumeName"] = "later".into();
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, chosen);
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim("a", "1Gi"));
    cluster.settle();
    assert_eq!(cluster.volume_of("a"), "reserved");
    assert_eq!(cluster.phase(&PERSISTENT_VOLUME_CLAIMS, "b"), "Pending");
    cluster.create(&PERSISTENT_VOLUMES, volume("later", "1Mi"));
    cluster.settle();
    assert_eq!(cluster.phase(&PERSISTENT_VOLUME_CLAIMS, "b"), "Pending");
    let larger = json!({"spec": {"capacity": {"storage": "1Gi"}}});
    cluster.patch(&PERSISTENT_VOLUMES, "later", Part::Main, larger);
    cluster.settle();
    assert_eq!(cluster.phase(&PERSISTENT_VOLUME_CLAIMS, "b"), "Bound");
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "first"), "Available");
}

#[test]
fn volumes_are_provisioned_when_a_pod_needs_them() {
    let cluster = Cluster::new();
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim("a", "1Gi"));
    cluster.create(&PODS, pod("user", &uses_claim("a")));
    cluster.settle();
    assert!(cluster.obstacle("user").contains("unbound immediate"));

    // The claim is older than its class.
    cluster.create(&STORAGE_CLASSES, storage_class("WaitForFirstConsumer"));
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim("unused", "1Gi"));
    cluster.run(|_| {});
    let claim = cluster.get(&PERSISTENT_VOLUME_CLAIMS, "a");
    let node = &claim["metadata"]["annotations"]["volume.kubernetes.io/selected-node"];
    assert_eq!(node, "node-1");
    assert_eq!(claim["status"]["phase"], "Bound");
    assert!(is_ready(&cluster.get(&PODS, "user")));
    assert_eq!(cluster.volume_of("unused"), Value::Null);

    // The Pod keeps the claim, and the claim keeps the volume.
    cluster.delete(&PERSISTENT_VOLUME_CLAIMS, "a", Propagation::Background);
    cluster.settle();
    cluster.create(&PODS, pod("late", &uses_claim("a")));
    cluster.settle();
    assert!(cluster.obstacle("late").contains("is being deleted"));
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "pv-a"), "Bound");
    cluster.delete(&PODS, "user", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.all_names(&PERSISTENT_VOLUME_CLAIMS), ["unused"]);
    // The rest is the task of the provisioner.
    assert_eq!(cluster.phase(&PERSISTENT_VOLUMES, "pv-a"), "Released");
    assert!(cluster.obstacle("late").contains("not found"));
}

#[test]
fn an_exclusive_claim_has_one_user() {
    let cluster = Cluster::new();
    let mut document = claim("a", "1Gi");
    document["spec"]["accessModes"] = json!(["ReadWriteOncePod"]);
    document["spec"]["storageClassName"] = "".into();
    let mut disk = volume("disk", "1Gi");
    disk["spec"]["accessModes"] = json!(["ReadWriteOncePod"]);
    cluster.create(&PERSISTENT_VOLUMES, disk);
    document["spec"]["volumeName"] = "disk".into();
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, document);
    // Both wait for a node in the same pass.
    cluster.create(&PODS, pod("one", &uses_claim("a")));
    cluster.create(&PODS, pod("two", &uses_claim("a")));
    cluster.settle();
    let assigned = |name: &str| cluster.get(&PODS, name)["spec"]["nodeName"].is_string();
    assert!(assigned("one") != assigned("two"));
}

#[test]
fn pods_follow_their_volumes() {
    let cluster = Cluster::new();
    cluster.add_node(
        "node-2",
        json!({"metadata": {"labels": {"kubernetes.io/hostname": "b"}}}),
    );
    let mut class = storage_class("WaitForFirstConsumer");
    class["provisioner"] = "kubernetes.io/no-provisioner".into();
    cluster.create(&STORAGE_CLASSES, class);
    let mut claim = claim("a", "1Gi");
    claim["spec"]["accessModes"] = json!(["ReadWriteOncePod"]);
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim);
    cluster.create(&PODS, pod("user", &uses_claim("a")));
    cluster.settle();
    let obstacle = cluster.obstacle("user");
    assert!(
        obstacle.contains("2 node(s) didn't find available"),
        "{obstacle}"
    );

    let mut volume = volume("disk-b", "1Gi");
    let fields = volume["spec"].as_object_mut().expect("spec");
    fields.remove("hostPath");
    fields.insert("local".into(), json!({"path": "/data"}));
    fields.insert("accessModes".into(), json!(["ReadWriteOncePod"]));
    fields.insert("storageClassName".into(), "disk".into());
    let host = json!({"key": "kubernetes.io/hostname", "operator": "In", "values": ["b"]});
    let term = json!({"matchExpressions": [host]});
    let affinity = json!({"required": {"nodeSelectorTerms": [term]}});
    fields.insert("nodeAffinity".into(), affinity);
    cluster.create(&PERSISTENT_VOLUMES, volume);
    cluster.run(|_| {});
    assert_eq!(cluster.get(&PODS, "user")["spec"]["nodeName"], "node-2");

    cluster.create(&PODS, pod("other", &uses_claim("a")));
    cluster.settle();
    assert!(cluster.obstacle("other").contains("ReadWriteOncePod"));
    cluster.delete(&PODS, "user", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.get(&PODS, "other")["spec"]["nodeName"], "node-2");
}

/// A volume that only the node with this host name can use.
fn local_volume(name: &str, host: &str) -> Value {
    let mut volume = volume(name, "1Gi");
    let fields = volume["spec"].as_object_mut().expect("spec");
    fields.remove("hostPath");
    fields.insert("local".into(), json!({"path": "/data"}));
    fields.insert("storageClassName".into(), "disk".into());
    let host = json!({"key": "kubernetes.io/hostname", "operator": "In", "values": [host]});
    let term = json!({"matchExpressions": [host]});
    let affinity = json!({"required": {"nodeSelectorTerms": [term]}});
    fields.insert("nodeAffinity".into(), affinity);
    volume
}

#[test]
fn claims_wait_for_a_node_that_exists() {
    let cluster = Cluster::empty();
    for host in ["a", "b"] {
        let labels = json!({"metadata": {"labels": {"kubernetes.io/hostname": host}}});
        cluster.add_node(&format!("node-{host}"), labels);
    }
    let mut class = storage_class("WaitForFirstConsumer");
    class["provisioner"] = "kubernetes.io/no-provisioner".into();
    cluster.create(&STORAGE_CLASSES, class);
    cluster.create(&PERSISTENT_VOLUMES, local_volume("disk-a", "a"));
    let mut document = claim("data", "1Gi");
    let selected = json!({"volume.kubernetes.io/selected-node": "gone"});
    document["metadata"]["annotations"] = selected;
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, document);
    cluster.settle();
    // The Pod may not be able to use the only volume.
    assert_eq!(cluster.volume_of("data"), Value::Null);

    let mut spec = uses_claim("data");
    spec["nodeSelector"] = json!({"kubernetes.io/hostname": "b"});
    cluster.create(&PODS, pod("user", &spec));
    cluster.settle();
    assert_eq!(cluster.volume_of("data"), Value::Null);
    cluster.create(&PERSISTENT_VOLUMES, local_volume("disk-b", "b"));
    cluster.run(|_| {});
    assert_eq!(cluster.volume_of("data"), "disk-b");
    assert_eq!(cluster.get(&PODS, "user")["spec"]["nodeName"], "node-b");
}

#[test]
fn pods_go_where_their_reserved_volume_is() {
    let cluster = Cluster::empty();
    for host in ["a", "b"] {
        let labels = json!({"metadata": {"labels": {"kubernetes.io/hostname": host}}});
        cluster.add_node(&format!("node-{host}"), labels);
    }
    cluster.create(&STORAGE_CLASSES, storage_class("WaitForFirstConsumer"));
    let mut volume = local_volume("disk-b", "b");
    volume["spec"]["claimRef"] = json!({"namespace": "default", "name": "data"});
    cluster.create(&PERSISTENT_VOLUMES, volume);
    // The node was chosen before somebody reserved the volume.
    let mut document = claim("data", "1Gi");
    let selected = json!({"volume.kubernetes.io/selected-node": "node-a"});
    document["metadata"]["annotations"] = selected;
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, document);
    cluster.create(&PODS, pod("user", &uses_claim("data")));
    cluster.run(|_| {});
    assert_eq!(cluster.volume_of("data"), "disk-b");
    assert_eq!(cluster.get(&PODS, "user")["spec"]["nodeName"], "node-b");
}

#[test]
fn some_claims_live_as_long_as_a_pod() {
    let cluster = Cluster::new();
    cluster.create(&STORAGE_CLASSES, storage_class("WaitForFirstConsumer"));
    let source = json!({"volumeClaimTemplate": {"spec": template()["spec"]}});
    let volumes = json!({"volumes": [{"name": "scratch", "ephemeral": source}]});
    cluster.create(&PODS, pod("job", &volumes));
    cluster.run(|_| {});
    assert!(is_ready(&cluster.get(&PODS, "job")));
    assert_eq!(cluster.volume_of("job-scratch"), "pv-job-scratch");
    cluster.delete(&PODS, "job", Propagation::Background);
    cluster.run(|_| {});
    assert!(cluster.list(&PERSISTENT_VOLUME_CLAIMS).is_empty());

    // A claim of somebody else is not taken.
    cluster.create(&PERSISTENT_VOLUME_CLAIMS, claim("job-scratch", "1Gi"));
    cluster.create(&PODS, pod("job", &volumes));
    cluster.run(|_| {});
    assert!(cluster.obstacle("job").contains("not owner"));
}

#[test]
fn stateful_sets_keep_their_claims() {
    let cluster = Cluster::new();
    cluster.create(&STORAGE_CLASSES, storage_class("WaitForFirstConsumer"));
    let spec = json!({"replicas": 2, "volumeClaimTemplates": [template()]});
    cluster.create(&STATEFUL_SETS, numbered("db:1", spec));
    cluster.run(|_| {});
    let claims = || cluster.all_names(&PERSISTENT_VOLUME_CLAIMS);
    assert_eq!(claims(), ["data-db-0", "data-db-1"]);
    let first = cluster.get(&PERSISTENT_VOLUME_CLAIMS, "data-db-0");
    assert_eq!(first["metadata"]["labels"], json!({"app": "db"}));
    assert_eq!(first["metadata"]["ownerReferences"], Value::Null);
    cluster.delete(&PODS, "db-0", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(cluster.ready(), 2);
    let again = cluster.get(&PERSISTENT_VOLUME_CLAIMS, "data-db-0");
    assert_eq!(first["metadata"]["uid"], again["metadata"]["uid"]);

    let scale = |replicas: i64| {
        let patch = json!({"spec": {"replicas": replicas}});
        cluster.patch(&STATEFUL_SETS, "db", Part::Main, patch);
        cluster.run(|_| {});
    };
    scale(1);
    assert_eq!(claims(), ["data-db-0", "data-db-1"]);
    scale(2);
    let policy = |deleted: &str, scaled: &str| {
        let policy = json!({"whenDeleted": deleted, "whenScaled": scaled});
        let patch = json!({"spec": {"persistentVolumeClaimRetentionPolicy": policy}});
        cluster.patch(&STATEFUL_SETS, "db", Part::Main, patch);
        cluster.run(|_| {});
    };
    policy("Delete", "Delete");
    scale(1);
    assert_eq!(claims(), ["data-db-0"]);
    policy("Retain", "Delete");

    // The claim of another controller stays as it is.
    let map = json!({"metadata": {"name": "other"}});
    let map = cluster.create(&CONFIG_MAPS, map);
    let owners = json!([{
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "name": "other",
        "uid": map["metadata"]["uid"],
        "controller": true,
    }]);
    let taken = json!({"metadata": {"ownerReferences": owners}});
    cluster.patch(&PERSISTENT_VOLUME_CLAIMS, "data-db-0", Part::Main, taken);
    policy("Delete", "Delete");
    let claim = cluster.get(&PERSISTENT_VOLUME_CLAIMS, "data-db-0");
    let present = claim["metadata"]["ownerReferences"].as_array();
    let present = present.expect("owners");
    assert_eq!((present.len(), &present[0]["name"]), (1, &json!("other")));
    let released = json!({"metadata": {"ownerReferences": null}});
    cluster.patch(&PERSISTENT_VOLUME_CLAIMS, "data-db-0", Part::Main, released);
    policy("Retain", "Delete");
    cluster.delete(&STATEFUL_SETS, "db", Propagation::Background);
    cluster.run(|_| {});
    assert_eq!(claims(), ["data-db-0"]);

    let spec = json!({
        "replicas": 1,
        "volumeClaimTemplates": [template()],
        "persistentVolumeClaimRetentionPolicy": {"whenDeleted": "Delete"},
    });
    cluster.create(&STATEFUL_SETS, numbered("db:1", spec));
    cluster.run(|_| {});
    cluster.delete(&STATEFUL_SETS, "db", Propagation::Background);
    cluster.run(|_| {});
    assert!(claims().is_empty());
}

#[test]
fn endless_durations_do_not_stop_the_controllers() {
    let cluster = Cluster::new();
    cluster.create(&JOBS, job(json!({"activeDeadlineSeconds": i64::MAX})));
    let mut document = deployment(1, "nginx:1");
    document["spec"]["template"]["spec"]["terminationGracePeriodSeconds"] = i64::MAX.into();
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    assert_eq!(cluster.status("readyReplicas"), 1);
    cluster.change(json!({"spec": {"replicas": 0}}));
    cluster.settle();
    let pods = cluster.list(&PODS);
    let is_deleting = |pod: &&Value| pod["metadata"]["deletionTimestamp"].is_string();
    assert_eq!(pods.iter().filter(is_deleting).count(), 1);
}

fn owned_by(resource: &Resource, owner: &Value) -> Value {
    json!({
        "apiVersion": resource.api_version(),
        "kind": resource.kind,
        "name": name(owner),
        "uid": owner["metadata"]["uid"],
    })
}

#[test]
fn an_object_stays_as_long_as_one_owner() {
    let cluster = Cluster::new();
    let config = |name: &str| json!({"metadata": {"name": name}});
    let a = cluster.create(&CONFIG_MAPS, config("a"));
    let b = cluster.create(&CONFIG_MAPS, config("b"));
    let mut shared = config("shared");
    shared["metadata"]["ownerReferences"] =
        json!([owned_by(&CONFIG_MAPS, &a), owned_by(&CONFIG_MAPS, &b)]);
    cluster.create(&CONFIG_MAPS, shared);
    // A reference from outside of the namespace says too little to act on it.
    let mut role = config("role");
    role["metadata"]["ownerReferences"] = json!([owned_by(&CONFIG_MAPS, &a)]);
    cluster.create(&CLUSTER_ROLES, role);
    cluster.delete(&CONFIG_MAPS, "a", Propagation::Foreground);
    cluster.settle();
    let shared = cluster.get(&CONFIG_MAPS, "shared");
    assert!(shared["metadata"]["deletionTimestamp"].is_null());
    assert_eq!(
        shared["metadata"]["ownerReferences"],
        json!([owned_by(&CONFIG_MAPS, &b)])
    );
    let names: Vec<_> = cluster
        .list(&CONFIG_MAPS)
        .iter()
        .map(|map| name(map).to_owned())
        .collect();
    assert!(!names.contains(&"a".to_owned()), "{names:?}");
    cluster.get(&CLUSTER_ROLES, "role");
    cluster.delete(&CONFIG_MAPS, "b", Propagation::Foreground);
    cluster.settle();
    let names: Vec<_> = cluster
        .list(&CONFIG_MAPS)
        .iter()
        .map(|map| name(map).to_owned())
        .collect();
    assert!(!names.contains(&"shared".to_owned()), "{names:?}");
}

#[test]
fn objects_that_own_each_other_can_be_deleted() {
    let cluster = Cluster::new();
    let names = ["a", "b", "c"];
    let maps = names.map(|name| {
        let config = json!({"metadata": {"name": name}});
        cluster.create(&CONFIG_MAPS, config)
    });
    for (index, name) in names.iter().enumerate() {
        let mut owner = owned_by(&CONFIG_MAPS, &maps[(index + 2) % 3]);
        owner["blockOwnerDeletion"] = true.into();
        let patch = json!({"metadata": {"ownerReferences": [owner]}});
        cluster.patch(&CONFIG_MAPS, name, Part::Main, patch);
    }
    cluster.settle();
    let count = || {
        let maps = cluster.list(&CONFIG_MAPS);
        maps.iter().filter(|map| names.contains(&name(map))).count()
    };
    assert_eq!(count(), 3);
    cluster.delete(&CONFIG_MAPS, "a", Propagation::Foreground);
    cluster.settle();
    assert_eq!(count(), 0);
}

#[test]
fn recreate_waits_even_without_a_history() {
    let cluster = Cluster::new();
    let mut document = deployment(2, "nginx:1");
    document["spec"]["strategy"] = json!({"type": "Recreate"});
    document["spec"]["revisionHistoryLimit"] = 0.into();
    cluster.create(&DEPLOYMENTS, document);
    cluster.run(|_| {});
    cluster.change(image("nginx:2"));
    cluster.run(|cluster| {
        let mut images = cluster.images();
        images.dedup();
        assert!(images.len() <= 1, "{images:?}");
    });
    assert_eq!(cluster.images(), ["nginx:2"; 2]);
    assert_eq!(cluster.list(&REPLICA_SETS).len(), 1);
}

#[test]
fn the_size_does_not_restart_the_deadline_of_a_rollout() {
    let mut cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(1, "nginx:1"));
    cluster.run(|_| {});
    assert_eq!(cluster.progress(), "NewReplicaSetAvailable");
    // More than fit on the node.
    cluster.change(json!({"spec": {"replicas": 50}}));
    cluster.run(|_| {});
    cluster.now += Duration::hours(1);
    cluster.settle();
    assert_eq!(cluster.progress(), "NewReplicaSetAvailable");
}

#[test]
fn a_deleted_pod_without_a_node_is_replaced() {
    let mut cluster = Cluster::empty();
    cluster.create(&JOBS, job(json!({"podReplacementPolicy": "Failed"})));
    cluster.settle();
    let first = name(&cluster.list(&PODS)[0]).to_owned();
    cluster.delete(&PODS, &first, Propagation::Background);
    cluster.settle();
    cluster.now += Duration::minutes(10);
    cluster.settle();
    let names: Vec<_> = cluster
        .list(&PODS)
        .iter()
        .map(|pod| name(pod).to_owned())
        .collect();
    assert!(names.len() == 1 && names[0] != first, "{names:?}");
}

#[test]
fn roles_can_select_each_other() {
    let cluster = Cluster::new();
    let role = |name: &str, own: &str, selected: &str| {
        let mut role = json!({"metadata": {"name": name, "labels": {own: "true"}}, "rules": []});
        if selected.is_empty() {
            role["rules"] = json!([{"apiGroups": [""], "resources": [name], "verbs": ["get"]}]);
        } else {
            let selector = json!({"matchLabels": {selected: "true"}});
            role["aggregationRule"] = json!({"clusterRoleSelectors": [selector]});
        }
        role
    };
    cluster.create(&CLUSTER_ROLES, role("a", "for-b", "for-a"));
    cluster.create(&CLUSTER_ROLES, role("b", "for-a", "for-b"));
    cluster.create(&CLUSTER_ROLES, role("c", "for-a", ""));
    cluster.create(&CLUSTER_ROLES, role("d", "for-b", ""));
    cluster.settle();
    for name in ["a", "b"] {
        let rules = cluster.get(&CLUSTER_ROLES, name)["rules"].clone();
        assert_eq!(rules.as_array().map(Vec::len), Some(2), "{rules}");
    }
}

/// Let some time pass in which every container needs `cpu` thousandths of a CPU.
fn measure(cluster: &mut Cluster, minutes: i64, cpu: u64) {
    // The server looks more often, so that a long time without it would be a pause.
    for _ in 1..minutes {
        measure(cluster, 1, cpu);
    }
    cluster.now += Duration::minutes(minutes.min(1));
    let pods = cluster.list(&PODS);
    measure_pods(cluster, &pods, cpu);
}

fn measure_pods(cluster: &Cluster, pods: &[Value], cpu: u64) {
    let read = |seconds: u64| {
        let containers = pods.iter().map(|pod| {
            let uid = pod["metadata"]["uid"].as_str().expect("uid");
            ContainerCounter {
                id: format!("{uid}-main"),
                pod: uid.to_owned(),
                name: "main".to_owned(),
                counter: Counter {
                    time: i64::try_from(seconds * 1_000_000_000).expect("time"),
                    cpu: seconds * cpu * 1_000_000,
                    memory: 64 << 20,
                },
            }
        });
        Reading {
            node: None,
            containers: containers.collect(),
        }
    };
    let window = Duration::seconds(15);
    cluster.meter.record(cluster.now - window, read(0));
    cluster.meter.record(cluster.now, read(15));
    cluster.run(|_| {});
}

fn autoscaled(spec: Value) -> Cluster {
    let mut cluster = Cluster::new();
    let mut web = deployment(2, "nginx:1");
    web["spec"]["template"]["spec"]["containers"][0]["resources"] =
        json!({"requests": {"cpu": "100m", "memory": "32Mi"}});
    cluster.create(&DEPLOYMENTS, web);
    let mut autoscaler = json!({
        "metadata": {"name": "web"},
        "spec": {
            "maxReplicas": 7,
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
            "metrics": [{"type": "Resource", "resource": {
                "name": "cpu",
                "target": {"type": "Utilization", "averageUtilization": 50},
            }}],
        },
    });
    for (key, value) in spec.as_object().expect("spec") {
        autoscaler["spec"][key] = value.clone();
    }
    cluster.create(&HORIZONTAL_POD_AUTOSCALERS, autoscaler);
    cluster.run(|_| {});
    // New Pods do not count immediately.
    cluster.now += Duration::minutes(1);
    cluster
}

fn autoscaler_condition(cluster: &Cluster, kind: &str) -> (String, String) {
    let autoscaler = cluster.get(&HORIZONTAL_POD_AUTOSCALERS, "web");
    let conditions = autoscaler["status"]["conditions"].as_array().cloned();
    let conditions = conditions.expect("conditions");
    let found = conditions.iter().find(|entry| entry["type"] == kind);
    let found = found.expect("condition");
    let field = |key: &str| found[key].as_str().expect("text").to_owned();
    (field("status"), field("reason"))
}

fn is_condition(cluster: &Cluster, kind: &str, status: &str, reason: &str) {
    let found = autoscaler_condition(cluster, kind);
    assert_eq!((found.0.as_str(), found.1.as_str()), (status, reason));
}

#[test]
fn autoscalers_follow_the_usage_of_pods() {
    let size = |cluster: &Cluster| cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"].clone();
    let mut cluster = autoscaled(json!({}));
    is_condition(
        &cluster,
        "ScalingActive",
        "False",
        "FailedGetResourceMetric",
    );
    assert_eq!(size(&cluster), 2);

    // Close enough to the target.
    measure(&mut cluster, 1, 54);
    assert_eq!(size(&cluster), 2);
    is_condition(&cluster, "AbleToScale", "True", "ReadyForNewScale");
    is_condition(&cluster, "ScalingActive", "True", "ValidMetricFound");
    let status = cluster.get(&HORIZONTAL_POD_AUTOSCALERS, "web")["status"].clone();
    assert_eq!(status["currentReplicas"], 2);
    assert_eq!(
        status["currentMetrics"][0]["resource"]["current"],
        json!({"averageUtilization": 54, "averageValue": "54m"})
    );

    measure(&mut cluster, 1, 90);
    assert_eq!(size(&cluster), 4);
    is_condition(&cluster, "AbleToScale", "True", "SucceededRescale");
    assert!(cluster.reasons().contains(&"SuccessfulRescale".to_owned()));

    measure(&mut cluster, 1, 500);
    assert_eq!(size(&cluster), 7);
    is_condition(&cluster, "ScalingLimited", "True", "TooManyReplicas");

    // Shrinking waits, in case the load comes back.
    measure(&mut cluster, 1, 1);
    assert_eq!(size(&cluster), 7);
    is_condition(&cluster, "AbleToScale", "True", "ScaleDownStabilized");
    measure(&mut cluster, 6, 1);
    assert_eq!(size(&cluster), 1);
}

type Answer = Option<Result<Value, String>>;

/// Answers like another server.
#[derive(Default)]
struct Metrics {
    answer: Mutex<Answer>,
    questions: Mutex<Vec<String>>,
}

impl Metrics {
    fn set(&self, answer: Answer) {
        *self.answer.lock().expect("lock") = answer;
    }
}

impl MetricSource for Metrics {
    fn ask(&self, group: &str, path: &str) -> Answer {
        let mut questions = self.questions.lock().expect("lock");
        questions.push(format!("{group}/{path}"));
        self.answer.lock().expect("lock").clone()
    }
}

#[test]
fn autoscalers_use_metrics_of_other_servers() {
    let size = |cluster: &Cluster| cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"].clone();
    let values = |values: &[&str]| {
        let items = values.iter().map(|value| json!({"value": value}));
        Some(Ok(json!({"items": items.collect::<Vec<_>>()})))
    };
    let queue = |target: Value| {
        json!([{"type": "External", "external": {
            "metric": {"name": "queue/length", "selector": {"matchLabels": {"queue": "a b"}}},
            "target": target,
        }}])
    };
    let object = json!([{"type": "Object", "object": {
        "describedObject": {
            "apiVersion": "networking.k8s.io/v1",
            "kind": "Ingress",
            "name": "main",
        },
        "metric": {"name": "requests"},
        "target": {"type": "Value", "value": "2k"},
    }}]);
    let average = queue(json!({"type": "AverageValue", "averageValue": "30"}));
    for (metrics, answer, question, expected, current) in [
        (
            average.clone(),
            values(&["100", "20"]),
            "external.metrics.k8s.io/namespaces/default/queue%2Flength?labelSelector=queue%3Da%20b",
            4,
            json!({"averageValue": "60"}),
        ),
        // The sum of these is slightly too large if computers calculate with fractions.
        (
            queue(json!({"type": "AverageValue", "averageValue": "100m"})),
            values(&["100m", "200m"]),
            "external.metrics.k8s.io/namespaces/default/queue%2Flength?labelSelector=queue%3Da%20b",
            3,
            json!({"averageValue": "150m"}),
        ),
        // Within the tolerance.
        (
            average,
            values(&["65"]),
            "external.metrics.k8s.io/namespaces/default/queue%2Flength?labelSelector=queue%3Da%20b",
            2,
            json!({"averageValue": "32500m"}),
        ),
        (
            queue(json!({"type": "Value", "value": "10"})),
            values(&["15"]),
            "external.metrics.k8s.io/namespaces/default/queue%2Flength?labelSelector=queue%3Da%20b",
            3,
            json!({"value": "15"}),
        ),
        (
            object,
            values(&["4000"]),
            "custom.metrics.k8s.io/namespaces/default/ingresses.networking.k8s.io/main/requests?",
            4,
            json!({"value": "4000"}),
        ),
    ] {
        let mut cluster = Cluster::new();
        cluster.create(&DEPLOYMENTS, deployment(2, "nginx:1"));
        cluster.run(|_| {});
        let source = Arc::new(Metrics::default());
        let autoscaling = cluster.settings.autoscaling.clone();
        cluster.settings.autoscaling = autoscaling.with_source(source.clone());
        cluster.create(
            &HORIZONTAL_POD_AUTOSCALERS,
            json!({
                "metadata": {"name": "web"},
                "spec": {
                    "maxReplicas": 7,
                    "scaleTargetRef": {
                        "apiVersion": "apps/v1",
                        "kind": "Deployment",
                        "name": "web",
                    },
                    "metrics": metrics,
                },
            }),
        );
        // Nothing happens before there is an answer.
        cluster.run(|_| {});
        let status =
            |cluster: &Cluster| cluster.get(&HORIZONTAL_POD_AUTOSCALERS, "web")["status"].clone();
        assert!(status(&cluster)["conditions"].is_null());
        assert_eq!(source.questions.lock().expect("lock")[0], question);
        source.set(answer);
        cluster.now += Duration::seconds(1);
        cluster.run(|_| {});
        assert_eq!(size(&cluster), expected, "{question}");
        is_condition(&cluster, "ScalingActive", "True", "ValidMetricFound");
        let shown = &status(&cluster)["currentMetrics"][0];
        let shown = [&shown["external"], &shown["object"]];
        let shown = shown.into_iter().find(|status| !status.is_null());
        assert_eq!(shown.expect("status")["current"], current);
        // A failure changes nothing.
        source.set(Some(Err("broken".to_owned())));
        cluster.now += Duration::seconds(15);
        cluster.run(|_| {});
        assert_eq!(size(&cluster), expected);
        assert_eq!(autoscaler_condition(&cluster, "ScalingActive").0, "False");
    }
}

#[test]
fn autoscalers_use_metrics_of_single_pods() {
    let mut cluster = Cluster::new();
    cluster.create(&DEPLOYMENTS, deployment(2, "nginx:1"));
    cluster.run(|_| {});
    let pods = cluster.list(&PODS);
    let entry = |(pod, value): (&Value, &str)| json!({"describedObject": {"name": pod["metadata"]["name"]}, "value": value});
    let entries: Vec<_> = pods.iter().zip(["900m", "300m"]).map(entry).collect();
    let source = Arc::new(Metrics::default());
    source.set(Some(Ok(json!({"items": entries}))));
    let autoscaling = cluster.settings.autoscaling.clone();
    cluster.settings.autoscaling = autoscaling.with_source(source.clone());
    let metric = json!({"type": "Pods", "pods": {
        "metric": {"name": "requests"},
        "target": {"type": "AverageValue", "averageValue": "200m"},
    }});
    let reference = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"});
    cluster.create(
        &HORIZONTAL_POD_AUTOSCALERS,
        json!({
            "metadata": {"name": "web"},
            "spec": {"maxReplicas": 9, "scaleTargetRef": reference, "metrics": [metric]},
        }),
    );
    cluster.run(|_| {});
    assert_eq!(
        source.questions.lock().expect("lock")[0],
        "custom.metrics.k8s.io/namespaces/default/pods/*/requests?labelSelector=app%3Dweb"
    );
    assert_eq!(cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"], 6);
    let status = cluster.get(&HORIZONTAL_POD_AUTOSCALERS, "web")["status"].clone();
    let shown = &status["currentMetrics"][0]["pods"];
    assert_eq!(shown["current"]["averageValue"], "600m");
    assert_eq!(shown["metric"]["name"], "requests");
}

#[test]
fn owners_can_be_in_other_servers() {
    let cluster = Cluster::new();
    let names = json!({"kind": "Widget", "plural": "widgets"});
    let schema = json!({"openAPIV3Schema": {"type": "object"}});
    let version = json!({"name": "v1", "served": true, "storage": true, "schema": schema});
    let spec = json!({
        "group": "example.org", "scope": "Namespaced", "names": names, "versions": [version],
    });
    let definition = json!({"metadata": {"name": "widgets.example.org"}, "spec": spec});
    cluster.create(&CUSTOM_RESOURCE_DEFINITIONS, definition);
    let owned = |name: &str| {
        let owner = json!({
            "apiVersion": "example.org/v1", "kind": "Widget", "name": "a", "uid": "1-2-3",
        });
        json!({"metadata": {"name": name, "ownerReferences": [owner]}})
    };
    cluster.create(&CONFIG_MAPS, owned("before"));
    cluster.run(|_| {});
    let has = |name: &str| cluster.registry.get(&scope(&CONFIG_MAPS), name).is_ok();
    assert!(!has("before"));

    let entry = json!({"metadata": {"name": "v1.example.org"}, "spec": {
        "group": "example.org",
        "version": "v1",
        "groupPriorityMinimum": 100,
        "versionPriority": 10,
        "insecureSkipTLSVerify": true,
        "service": {"namespace": "default", "name": "widgets"},
    }});
    // The definition has an entry with this name already.
    let result = cluster.registry.delete(
        &scope(&API_SERVICES),
        "v1.example.org",
        &DeleteOptions::default(),
    );
    drop(result);
    cluster.create(&API_SERVICES, entry);
    cluster.create(&CONFIG_MAPS, owned("after"));
    cluster.run(|_| {});
    assert!(has("after"));
}

#[test]
fn autoscalers_respect_their_limits() {
    let size = |cluster: &Cluster| cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"].clone();
    let one_at_a_time = json!({"policies": [{"type": "Pods", "value": 1, "periodSeconds": 60}]});
    let mut cluster = autoscaled(json!({
        "minReplicas": 3,
        "behavior": {"scaleUp": one_at_a_time, "scaleDown": {"selectPolicy": "Disabled"}},
    }));
    // The minimum does not need a measurement.
    assert_eq!(size(&cluster), 3);
    measure(&mut cluster, 1, 500);
    assert_eq!(size(&cluster), 4);
    is_condition(&cluster, "ScalingLimited", "True", "ScaleUpLimit");
    // The changes within the period count together.
    cluster.now += Duration::seconds(20);
    measure(&mut cluster, 0, 500);
    assert_eq!(size(&cluster), 4);
    measure(&mut cluster, 10, 1);
    assert_eq!(size(&cluster), 4);

    cluster.change(json!({"spec": {"replicas": 9}}));
    measure(&mut cluster, 1, 1);
    assert_eq!(size(&cluster), 7);
    cluster.change(json!({"spec": {"replicas": 0}}));
    measure(&mut cluster, 1, 1);
    assert_eq!(size(&cluster), 0);
    is_condition(&cluster, "ScalingActive", "False", "ScalingDisabled");
}

#[test]
fn unmeasured_pods_do_not_cause_changes() {
    let size = |cluster: &Cluster| cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"].clone();
    let mut cluster = autoscaled(json!({}));
    for cpu in [49, 50, 51] {
        cluster.now += Duration::minutes(1);
        measure_pods(&cluster, &cluster.list(&PODS)[..1], cpu);
        assert_eq!(size(&cluster), 2, "{cpu}");
    }
}

#[test]
fn autoscalers_survive_changes_of_the_clock() {
    let size = |cluster: &Cluster| cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"].clone();
    let mut cluster = autoscaled(json!({}));
    measure(&mut cluster, 2, 500);
    assert_eq!(size(&cluster), 7);
    // Nothing used the CPU while the machine was suspended.
    cluster.now += Duration::hours(1);
    measure(&mut cluster, 1, 1);
    assert_eq!(size(&cluster), 7);
    measure(&mut cluster, 6, 1);
    assert_eq!(size(&cluster), 1);
    cluster.now -= Duration::hours(1);
    let past = cluster.now - Duration::minutes(10);
    let since = past.format(&Rfc3339).expect("format");
    for pod in cluster.list(&PODS) {
        let ready = json!({"type": "Ready", "status": "True", "lastTransitionTime": since});
        let status = json!({"status": {"startTime": since, "conditions": [ready]}});
        cluster.patch(&PODS, name(&pod), Part::Status, status);
    }
    measure(&mut cluster, 1, 500);
    assert_eq!(size(&cluster), 5);
}

#[test]
fn controllers_rest_while_a_namespace_disappears() {
    let cluster = Cluster::new();
    let names = |resource: &'static Resource| {
        let scope = Scope {
            resource,
            namespace: Some("demo".to_owned()),
        };
        let list = cluster.registry.list(&scope, &Filter::default());
        let list = list.expect("list").0;
        (
            scope,
            list.iter()
                .map(|object| name(object).to_owned())
                .collect::<Vec<_>>(),
        )
    };
    let create = |resource: &'static Resource, document: Value| {
        let (scope, _) = names(resource);
        let created = cluster
            .registry
            .create(&scope, document, FieldValidation::Strict);
        created.expect("create");
    };
    cluster.create(&NAMESPACES, json!({"metadata": {"name": "demo"}}));
    create(&DEPLOYMENTS, deployment(2, "nginx:1"));
    create(
        &JOBS,
        json!({
            "metadata": {"name": "index"},
            "spec": {
                "completions": 2,
                "parallelism": 2,
                "completionMode": "Indexed",
                "backoffLimitPerIndex": 1,
                "template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{"name": "main", "image": "a"}],
                }},
            },
        }),
    );
    cluster.settle();
    let (pods, started) = names(&PODS);
    assert_eq!(started.len(), 4);
    cluster.delete(&NAMESPACES, "demo", Propagation::Background);
    // The Pods need some time to stop.
    cluster.settle();
    let sets = names(&REPLICA_SETS);
    let set = cluster.registry.get(&sets.0, &sets.1[0]).expect("get");
    assert_eq!(set["status"]["conditions"], json!([]));
    let options = DeleteOptions {
        grace_period_seconds: Some(0),
        ..DeleteOptions::default()
    };
    for pod in started {
        let _ = cluster.registry.delete(&pods, &pod, &options);
    }
    cluster.settle();
    let scope = scope(&NAMESPACES);
    let namespace = cluster.registry.get(&scope, "demo").expect_err("get");
    assert_eq!(namespace.code, 404);
}

#[test]
fn two_autoscalers_for_the_same_pods_do_nothing() {
    let mut cluster = autoscaled(json!({}));
    let mut other = cluster.get(&HORIZONTAL_POD_AUTOSCALERS, "web");
    other["metadata"] = json!({"name": "other"});
    other["status"] = Value::Null;
    cluster.create(&HORIZONTAL_POD_AUTOSCALERS, other);
    measure(&mut cluster, 2, 500);
    is_condition(&cluster, "ScalingActive", "False", "AmbiguousSelector");
    assert_eq!(cluster.get(&DEPLOYMENTS, "web")["spec"]["replicas"], 2);
}

#[test]
fn dependents_of_a_deleted_type_are_collected() {
    let cluster = Cluster::new();
    let definition = json!({"metadata": {"name": "ships.example.org"}, "spec": {
        "group": "example.org",
        "scope": "Namespaced",
        "names": {"plural": "ships", "kind": "Ship"},
        "versions": [{
            "name": "v1",
            "served": true,
            "storage": true,
            "schema": {"openAPIV3Schema": {"type": "object"}},
        }],
    }});
    cluster.create(&CUSTOM_RESOURCE_DEFINITIONS, definition);
    let types = cluster.registry.types();
    let ships = types.find("example.org", "v1", "ships").expect("type");
    let owner = cluster.create(ships, json!({"metadata": {"name": "one"}}));
    for (name, kind) in [("known", "Ship"), ("unknown", "Submarine")] {
        let reference = json!({
            "apiVersion": "example.org/v1",
            "kind": kind,
            "name": "one",
            "uid": owner["metadata"]["uid"],
        });
        let metadata = json!({"name": name, "ownerReferences": [reference]});
        cluster.create(&CONFIG_MAPS, json!({"metadata": metadata}));
    }
    cluster.settle();
    let background = Propagation::Background;
    cluster.delete(
        &CUSTOM_RESOURCE_DEFINITIONS,
        "ships.example.org",
        background,
    );
    cluster.settle();
    let left = cluster.list(&CONFIG_MAPS);
    let left: Vec<_> = left.iter().map(name).collect();
    assert!(
        left.contains(&"unknown") && !left.contains(&"known"),
        "{left:?}"
    );
}

/// A webhook that is gone.
struct Nobody;

impl Caller for Nobody {
    fn call(
        &self,
        _: &Registry,
        _: &Value,
        _: &Value,
        _: std::time::Duration,
    ) -> Result<Value, String> {
        Err("nobody is there".to_owned())
    }
}

#[test]
fn deletions_do_not_need_a_conversion() {
    let cluster = Cluster::new();
    cluster.registry.set_caller(Arc::new(Nobody));
    let versions = |stored: &str| {
        let version = |name: &str| {
            json!({
                "name": name,
                "served": true,
                "storage": name == stored,
                "schema": {"openAPIV3Schema": {"type": "object"}},
            })
        };
        json!([version("v1"), version("v2")])
    };
    let definition = json!({"metadata": {"name": "ships.example.org"}, "spec": {
        "group": "example.org",
        "scope": "Namespaced",
        "names": {"plural": "ships", "kind": "Ship"},
        "versions": versions("v1"),
        "conversion": {"strategy": "Webhook", "webhook": {
            "clientConfig": {"url": "https://example.org"},
            "conversionReviewVersions": ["v1"],
        }},
    }});
    cluster.create(&CUSTOM_RESOURCE_DEFINITIONS, definition);
    let ships = |version: &str| {
        let types = cluster.registry.types();
        types.find("example.org", version, "ships").expect("type")
    };
    let object = |name: &str, owners: Value| {
        let metadata = json!({"name": name, "ownerReferences": owners});
        cluster.create(ships("v1"), json!({"metadata": metadata}))
    };
    let reference = |owner: &Value| {
        json!({
            "apiVersion": "example.org/v1",
            "kind": "Ship",
            "name": owner["metadata"]["name"],
            "uid": owner["metadata"]["uid"],
            "blockOwnerDeletion": true,
        })
    };
    let (one, other) = (object("one", json!([])), object("other", json!([])));
    object("own", json!([reference(&one)]));
    object("shared", json!([reference(&one), reference(&other)]));
    let patch = json!({"spec": {"versions": versions("v2")}});
    let name = "ships.example.org";
    cluster.patch(&CUSTOM_RESOURCE_DEFINITIONS, name, Part::Main, patch);
    let ships = ships("v2");
    assert!(cluster.registry.get(&scope(ships), "one").is_err());

    let options = DeleteOptions {
        propagation: Propagation::Foreground,
        ..DeleteOptions::default()
    };
    let deleted = cluster.registry.delete(&scope(ships), "one", &options);
    deleted.expect("delete");
    cluster.settle();
    let left = |name: &str| {
        let result = cluster.registry.get(&scope(ships), name);
        result.is_err_and(|error| error.code != 404)
    };
    assert_eq!(
        ["one", "other", "own", "shared"].map(left),
        [false, true, false, true]
    );
}

#[test]
fn migrations_store_objects_in_the_current_version() {
    let mut cluster = Cluster::new();
    let schema = |maximum: i64| {
        json!({"openAPIV3Schema": {"type": "object", "properties": {
            "size": {"type": "integer", "maximum": maximum},
        }}})
    };
    let version = |name: &str, storage: bool, maximum: i64| json!({"name": name, "served": true, "storage": storage, "schema": schema(maximum)});
    let names = json!({"plural": "widgets", "kind": "Widget"});
    let definition = |versions: Value| {
        json!({"metadata": {"name": "widgets.example.org"}, "spec": {
            "group": "example.org", "scope": "Namespaced", "names": names, "versions": versions,
        }})
    };
    let versions = json!([version("v1", true, 10)]);
    cluster.create(&CUSTOM_RESOURCE_DEFINITIONS, definition(versions));
    let old = cluster
        .registry
        .types()
        .find("example.org", "v1", "widgets");
    let old = old.expect("the type");
    // More than one pass writes.
    for index in 0..150 {
        cluster.create(
            old,
            json!({"metadata": {"name": format!("w{index}")}, "size": 5}),
        );
    }
    let versions = json!([version("v1", false, 10), version("v2", true, 10)]);
    let patch = json!({"spec": {"versions": versions}});
    cluster.patch(
        &CUSTOM_RESOURCE_DEFINITIONS,
        "widgets.example.org",
        Part::Main,
        patch,
    );
    let stored = |name: &str| {
        let key = kubelik::datastore::ResourceKey::new("example.org", "widgets", "default", name);
        let object = cluster.registry.store().get(&key).expect("get");
        object.expect("object").value["apiVersion"].clone()
    };
    assert_eq!(stored("w0"), "example.org/v1");

    let migration = |name: &str, group: &str, resource: &str| {
        json!({"metadata": {"name": name},
            "spec": {"resource": {"group": group, "resource": resource}}})
    };
    let migrations = [
        ("widgets", "example.org", "widgets"),
        ("missing", "example.org", "gadgets"),
        ("pods", "", "pods"),
    ];
    for (name, group, resource) in migrations {
        cluster.create(
            &STORAGE_VERSION_MIGRATIONS,
            migration(name, group, resource),
        );
    }
    cluster.run(|_| {});
    assert_eq!(stored("w0"), "example.org/v2");
    assert_eq!(stored("w149"), "example.org/v2");
    let status = |cluster: &Cluster, name: &str| {
        let migration = cluster.get(&STORAGE_VERSION_MIGRATIONS, name);
        let conditions = migration["status"]["conditions"].as_array().cloned();
        let states: Vec<String> = conditions
            .unwrap_or_default()
            .iter()
            .map(|condition| {
                let kind = condition["type"].as_str().unwrap_or("");
                format!("{kind}={}", condition["status"].as_str().unwrap_or(""))
            })
            .collect();
        (states, migration["status"]["resourceVersion"].clone())
    };
    let (states, revision) = status(&cluster, "widgets");
    assert_eq!(states, ["Running=False", "Succeeded=True"]);
    assert!(
        revision
            .as_str()
            .is_some_and(|revision| !revision.is_empty())
    );
    let (states, revision) = status(&cluster, "pods");
    assert_eq!(states, ["Succeeded=True"]);
    assert!(revision.is_string());
    // The definition of a type can come a little later.
    assert_eq!(status(&cluster, "missing"), (vec![], Value::Null));
    cluster.now += Duration::minutes(2);
    cluster.settle();
    assert_eq!(status(&cluster, "missing").0, ["Failed=True"]);

    // A migration that ended stays as it is.
    let before = cluster.get(&STORAGE_VERSION_MIGRATIONS, "widgets");
    cluster.run(|_| {});
    assert_eq!(cluster.get(&STORAGE_VERSION_MIGRATIONS, "widgets"), before);

    // An object that admission refuses ends the migration.
    let versions = json!([
        version("v1", false, 10),
        version("v2", false, 10),
        version("v3", true, 10),
    ]);
    let patch = json!({"spec": {"versions": versions}});
    cluster.patch(
        &CUSTOM_RESOURCE_DEFINITIONS,
        "widgets.example.org",
        Part::Main,
        patch,
    );
    let rule = json!({"apiGroups": ["example.org"], "apiVersions": ["*"],
        "resources": ["widgets"], "operations": ["UPDATE"]});
    let policy = json!({"metadata": {"name": "frozen"}, "spec": {
        "matchConstraints": {"resourceRules": [rule]},
        "validations": [{"expression": "false", "message": "widgets stay"}],
    }});
    cluster.create(&VALIDATING_POLICIES, policy);
    let binding = json!({"metadata": {"name": "frozen"},
        "spec": {"policyName": "frozen", "validationActions": ["Deny"]}});
    cluster.create(&VALIDATING_POLICY_BINDINGS, binding);
    cluster.create(
        &STORAGE_VERSION_MIGRATIONS,
        migration("v3", "example.org", "widgets"),
    );
    cluster.run(|_| {});
    let migration = cluster.get(&STORAGE_VERSION_MIGRATIONS, "v3");
    assert_eq!(status(&cluster, "v3").0, ["Running=False", "Failed=True"]);
    let message = migration["status"]["conditions"][1]["message"].as_str();
    assert!(
        message.is_some_and(|message| message.contains("widgets stay")),
        "{migration}"
    );
}

/// A PEM request for a certificate with these names.
fn certificate_request(common_name: &str, organization: &str, dns_names: &[&str]) -> String {
    let names: Vec<String> = dns_names.iter().map(|name| (*name).to_owned()).collect();
    let mut params = rcgen::CertificateParams::new(names).expect("params");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, common_name);
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, organization);
    let key = rcgen::KeyPair::generate().expect("key");
    let request = params.serialize_request(&key).expect("request");
    request.pem().expect("pem")
}

fn signing_request(name: &str, signer: &str, usages: Value, request: &str) -> Value {
    use base64::Engine;
    let request = base64::engine::general_purpose::STANDARD.encode(request);
    json!({"metadata": {"name": name}, "spec": {
        "request": request, "signerName": signer, "usages": usages, "expirationSeconds": 3600,
    }})
}

#[test]
fn approved_requests_get_certificates() {
    use base64::Engine;
    let mut cluster = Cluster::empty();
    let pki_directory = cluster._dir.path().join("pki");
    pki::ensure(
        &pki_directory,
        "node-1",
        "127.0.0.1".parse().expect("ip"),
        cluster.now,
    )
    .expect("create the authority");
    cluster.settings.signer = Some(pki::Signer::new(&pki_directory));
    let client = json!(["client auth", "digital signature"]);
    let serving = json!(["server auth", "key encipherment", "digital signature"]);
    let requests = [
        (
            "client",
            "kubernetes.io/kube-apiserver-client",
            &client,
            "jane",
            "dev",
            &[][..],
        ),
        (
            "serving",
            "kubernetes.io/kubelet-serving",
            &serving,
            "system:node:a",
            "system:nodes",
            &["a.local"],
        ),
        (
            "hostless",
            "kubernetes.io/kubelet-serving",
            &serving,
            "system:node:a",
            "system:nodes",
            &[],
        ),
        (
            "wrong-usage",
            "kubernetes.io/kube-apiserver-client",
            &serving,
            "jane",
            "dev",
            &[],
        ),
        (
            "pending",
            "kubernetes.io/kube-apiserver-client",
            &client,
            "jane",
            "dev",
            &[],
        ),
        ("other", "example.com/signer", &client, "jane", "dev", &[]),
        (
            "kubelet",
            "kubernetes.io/kube-apiserver-client-kubelet",
            &client,
            "system:node:a",
            "system:nodes",
            &[],
        ),
        (
            "denied",
            "kubernetes.io/kube-apiserver-client",
            &client,
            "jane",
            "dev",
            &[],
        ),
    ];
    for (name, signer, usages, common_name, organization, dns_names) in requests {
        let pem = certificate_request(common_name, organization, dns_names);
        let request = signing_request(name, signer, (*usages).clone(), &pem);
        cluster.create(&CERTIFICATE_SIGNING_REQUESTS, request);
        if name == "denied" {
            let denied = json!({"status": {"conditions": [{
                "type": "Denied", "status": "True", "reason": "Test",
            }]}});
            cluster.patch(&CERTIFICATE_SIGNING_REQUESTS, name, Part::Approval, denied);
        } else if name != "pending" {
            let approved = json!({"status": {"conditions": [{
                "type": "Approved", "status": "True", "reason": "Test",
            }]}});
            cluster.patch(
                &CERTIFICATE_SIGNING_REQUESTS,
                name,
                Part::Approval,
                approved,
            );
        }
    }
    cluster.settle();
    let certificate = |name: &str| {
        let request = cluster.get(&CERTIFICATE_SIGNING_REQUESTS, name);
        let encoded = request["status"]["certificate"]
            .as_str()
            .unwrap_or_default();
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64")
    };
    let failed = |name: &str| {
        let request = cluster.get(&CERTIFICATE_SIGNING_REQUESTS, name);
        let conditions = request["status"]["conditions"].as_array().cloned();
        conditions.unwrap_or_default().iter().any(|condition| {
            condition["type"] == "Failed" && condition["reason"] == "SignerValidationFailure"
        })
    };
    for name in ["client", "serving", "kubelet"] {
        let pem = certificate(name);
        let (_, pem) = x509_parser::pem::parse_x509_pem(&pem).expect("pem");
        let parsed = pem.parse_x509().expect("certificate");
        let lifetime = parsed.validity().time_to_expiration().expect("valid");
        assert!(lifetime <= Duration::hours(1), "{name}: {lifetime}");
        assert!(parsed.subject().to_string().contains("CN="), "{name}");
    }
    for name in ["hostless", "wrong-usage"] {
        assert!(failed(name), "{name} fails");
        assert!(certificate(name).is_empty(), "{name} has no certificate");
    }
    for name in ["pending", "other", "denied"] {
        assert!(
            !failed(name) && certificate(name).is_empty(),
            "{name} waits"
        );
    }

    // Decided requests go after an hour, requests without conditions after a day, and approved
    // ones wait for their signer.
    cluster.now += Duration::hours(2);
    cluster.settle();
    let names: Vec<_> = cluster
        .list(&CERTIFICATE_SIGNING_REQUESTS)
        .iter()
        .map(|request| name(request).to_owned())
        .collect();
    assert_eq!(names, ["other", "pending"]);
    cluster.now += Duration::days(1);
    assert_eq!(cluster.settle(), None);
    let names: Vec<_> = cluster
        .list(&CERTIFICATE_SIGNING_REQUESTS)
        .iter()
        .map(|request| name(request).to_owned())
        .collect();
    assert_eq!(names, ["other"]);
}
