//! Kubernetes semantics of the API objects, without HTTP.

use std::thread;

use kubelik::api::{
    ApiError, DeleteOptions, Deleted, FieldValidation, Filter, Listed, PODS, Page, Part, PatchType,
    Propagation, RESOURCES, Registry, Resource, RowObject, Scope, table,
};
use kubelik::datastore::{ResourceKey, Store};
use serde_json::{Value, json};
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};

struct Fixture {
    registry: Registry,
    dir: TempDir,
}

fn scope(plural: &str, namespace: Option<&str>) -> Scope {
    Scope {
        resource: RESOURCES
            .into_iter()
            .find(|resource| resource.plural == plural)
            .expect("resource"),
        namespace: namespace.map(str::to_owned),
    }
}

fn pods(namespace: &str) -> Scope {
    scope("pods", Some(namespace))
}

fn namespaces() -> Scope {
    scope("namespaces", None)
}

fn pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "labels": {"app": name}},
        "spec": {"containers": [{"name": "main", "image": "nginx:1"}]},
    })
}

fn grace(seconds: i64) -> DeleteOptions {
    DeleteOptions {
        grace_period_seconds: Some(seconds),
        ..DeleteOptions::default()
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        Self { registry, dir }
    }

    /// Open the same data again, like a restarted server.
    fn restart(self) -> Self {
        let Self { registry, dir } = self;
        drop(registry);
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        Self { registry, dir }
    }

    fn try_create(&self, scope: &Scope, document: Value) -> Result<Value, ApiError> {
        self.registry
            .create(scope, document, FieldValidation::Strict)
            .map(|written| written.object)
    }

    fn create(&self, scope: &Scope, document: Value) -> Value {
        self.try_create(scope, document).expect("create object")
    }

    fn update(&self, scope: &Scope, part: Part, document: &Value) -> Result<Value, ApiError> {
        let name = document["metadata"]["name"].as_str().expect("name");
        self.registry
            .update(scope, name, part, document, FieldValidation::Strict)
            .map(|written| written.object)
    }

    fn merge(&self, scope: &Scope, name: &str, patch: &Value) -> Result<Value, ApiError> {
        let (part, kind) = (Part::Main, PatchType::Merge);
        self.registry
            .patch(scope, name, part, kind, patch, FieldValidation::Strict)
            .map(|written| written.object)
    }

    fn names(&self, scope: &Scope, labels: &str, fields: &str) -> Vec<String> {
        let filter = Filter::parse(scope.resource, labels, fields).expect("selector");
        let (items, _) = self.registry.list(scope, &filter).expect("list");
        items
            .iter()
            .map(|item| item["metadata"]["name"].as_str().expect("name").to_owned())
            .collect()
    }

    fn exists(&self, scope: &Scope, name: &str) -> bool {
        match self.registry.get(scope, name) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!((error.code, error.reason), (404, "NotFound"));
                false
            }
        }
    }

    fn bind(&self, name: &str, node: &str) -> Result<(), ApiError> {
        let binding = json!({"target": {"kind": "Node", "name": node}});
        self.registry.bind(&pods("default"), name, &binding)
    }
}

fn fields(error: &ApiError) -> Vec<&str> {
    assert_eq!((error.code, error.reason), (422, "Invalid"), "{error:?}");
    let details = error.details.as_ref().expect("details");
    let causes = details["causes"].as_array().expect("causes");
    causes
        .iter()
        .map(|cause| cause["field"].as_str().expect("field"))
        .collect()
}

#[test]
fn system_namespaces_exist_and_survive_restarts() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.names(&namespaces(), "", ""),
        ["default", "kube-node-lease", "kube-system"]
    );
    let before = fixture.registry.get(&namespaces(), "default").expect("get");
    assert_eq!(before["status"]["phase"], "Active");
    assert_eq!(
        before["metadata"]["labels"]["kubernetes.io/metadata.name"],
        "default"
    );
    let fixture = fixture.restart();
    let after = fixture.registry.get(&namespaces(), "default").expect("get");
    assert_eq!(before, after);

    let error = fixture
        .registry
        .delete(&namespaces(), "default", &DeleteOptions::default())
        .expect_err("protected");
    assert_eq!(error.code, 403);
}

#[test]
fn creation_sets_metadata_defaults_and_status() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["metadata"]["uid"] = "chosen by the client".into();
    document["status"] = json!({"phase": "Running"});
    document["spec"]["containers"][0]["resources"] =
        json!({"limits": {"cpu": "1", "memory": "1Gi"}});
    let created = fixture.create(&pods("default"), document);

    let metadata = &created["metadata"];
    assert_eq!(metadata["namespace"], "default");
    assert_eq!(metadata["generation"], 1);
    assert_eq!(metadata["uid"].as_str().map(str::len), Some(36));
    assert!(metadata["creationTimestamp"].is_string());
    assert_eq!(
        created["status"],
        json!({"phase": "Pending", "qosClass": "Guaranteed"})
    );
    let spec = &created["spec"];
    assert_eq!(spec["restartPolicy"], "Always");
    assert_eq!(spec["terminationGracePeriodSeconds"], 30);
    let container = &spec["containers"][0];
    assert_eq!(container["imagePullPolicy"], "IfNotPresent");
    assert_eq!(container["resources"]["requests"]["cpu"], "1");
    assert_eq!(fixture.registry.get(&pods("default"), "web"), Ok(created));

    let error = fixture
        .try_create(&pods("default"), pod("web"))
        .expect_err("exists");
    assert_eq!((error.code, error.reason), (409, "AlreadyExists"));
}

#[test]
fn untagged_and_latest_images_are_always_pulled() {
    let fixture = Fixture::new();
    for (index, (image, policy)) in [
        ("nginx", "Always"),
        ("nginx:latest", "Always"),
        ("registry:5000/nginx", "Always"),
        ("registry:5000/nginx:1", "IfNotPresent"),
        ("nginx@sha256:abc", "IfNotPresent"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut document = pod(&format!("pod-{index}"));
        document["spec"]["containers"][0]["image"] = image.into();
        let created = fixture.create(&pods("default"), document);
        let actual = &created["spec"]["containers"][0]["imagePullPolicy"];
        assert_eq!(actual, policy, "{image}");
    }
}

#[test]
fn names_can_be_generated() {
    let fixture = Fixture::new();
    let mut document = pod("");
    document["metadata"] = json!({"generateName": "web-"});
    let first = fixture.create(&pods("default"), document.clone());
    let second = fixture.create(&pods("default"), document);
    let name = first["metadata"]["name"].as_str().expect("name");
    assert!(name.starts_with("web-") && name.len() == 9, "{name}");
    assert_ne!(first["metadata"]["name"], second["metadata"]["name"]);
}

#[test]
fn invalid_objects_are_rejected_with_the_fields() {
    let fixture = Fixture::new();
    let check = |change: fn(&mut Value), expected: &[&str]| {
        let mut document = pod("web");
        change(&mut document);
        let error = fixture
            .try_create(&pods("default"), document)
            .expect_err("invalid");
        assert_eq!(fields(&error), expected);
    };
    check(
        |pod| pod["metadata"]["name"] = "Web_1".into(),
        &["metadata.name"],
    );
    check(
        |pod| pod["metadata"]["labels"]["a b"] = "c".into(),
        &["metadata.labels"],
    );
    check(
        |pod| pod["spec"]["containers"] = json!([]),
        &["spec.containers"],
    );
    check(
        |pod| {
            pod["spec"]["restartPolicy"] = "Sometimes".into();
            pod["spec"]["containers"][0] = json!({
                "name": "main",
                "ports": [{"containerPort": 70000}],
                "volumeMounts": [
                    {"name": "missing", "mountPath": "/data", "subPath": "../a", "subPathExpr": "b"},
                ],
                "resources": {"requests": {"cpu": "2"}, "limits": {"cpu": "1500m"}},
            });
        },
        &[
            "spec.restartPolicy",
            "spec.containers[0].image",
            "spec.containers[0].ports[0].containerPort",
            "spec.containers[0].volumeMounts[0].name",
            "spec.containers[0].volumeMounts[0].subPath",
            "spec.containers[0].volumeMounts[0].subPathExpr",
            "spec.containers[0].resources.requests[cpu]",
        ],
    );
    check(
        |pod| {
            let container = pod["spec"]["containers"][0].clone();
            pod["spec"]["initContainers"] = json!([container]);
        },
        &["spec.containers[0].name"],
    );
    check(
        |pod| {
            pod["spec"]["hostNetwork"] = true.into();
            pod["spec"]["securityContext"] = json!({"sysctls": [
                {"name": "kernel.shm_rmid_forced", "value": "1"},
                {"name": "foo-", "value": "bar"},
                {"name": "", "value": "1"},
                {"name": "net.ipv4.tcp_syncookies", "value": "1"},
                {"name": "kernel/shm_rmid_forced", "value": "0"},
            ]});
        },
        &[
            "spec.securityContext.sysctls[1].name",
            "spec.securityContext.sysctls[2].name",
            "spec.securityContext.sysctls[3].name",
            "spec.securityContext.sysctls[4].name",
        ],
    );
    check(
        |pod| {
            pod["spec"]["volumes"] = json!([
                {"name": "a", "hostPath": {}},
                {"name": "b", "hostPath": {"path": "/a/../b"}},
                {"name": "c", "hostPath": {"path": "/a", "type": "Folder"}},
                {"name": "d", "hostPath": {"path": "/a", "type": "Directory"}},
            ]);
        },
        &[
            "spec.volumes[0].hostPath.path",
            "spec.volumes[1].hostPath.path",
            "spec.volumes[2].hostPath.type",
        ],
    );
    assert_eq!(fixture.names(&pods("default"), "", ""), [""; 0]);
}

#[test]
fn malformed_objects_never_reach_the_defaults() {
    let fixture = Fixture::new();
    for document in [
        json!([]),
        json!("text"),
        json!({"metadata": 1}),
        json!({"kind": "Node", "metadata": {"name": "a"}}),
        json!({"metadata": {"name": "a", "namespace": "other"}}),
        json!({"metadata": {"name": "a"}, "spec": "text"}),
        json!({"metadata": {"name": "a"}, "spec": {"containers": {"name": "a"}}}),
        json!({"metadata": {"name": "a"}, "spec": {"containers": ["a"]}}),
        json!({"metadata": {"name": "a"}, "spec": {"containers": [{"name": "a", "resources": 1}]}}),
    ] {
        let error = fixture
            .try_create(&pods("default"), document.clone())
            .expect_err("malformed");
        assert_eq!(error.code, 400, "{document} {error:?}");
    }
    let error = fixture
        .try_create(&pods("default"), json!({"metadata": {"name": "a"}}))
        .expect_err("no spec");
    assert_eq!(fields(&error), ["spec.containers"]);
    let mut document = pod("a");
    document["metadata"]["resourceVersion"] = "1".into();
    let error = fixture
        .try_create(&pods("default"), document)
        .expect_err("old version");
    assert_eq!(error.code, 400);
    assert_eq!(fixture.names(&pods("default"), "", ""), [""; 0]);
}

#[test]
fn unknown_fields_are_reported_and_kept() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["spec"]["containers"][0]["imagee"] = "x".into();
    let error = fixture
        .try_create(&pods("default"), document.clone())
        .expect_err("unknown field");
    assert_eq!(error.code, 400);
    assert!(
        error.message.contains("spec.containers[0].imagee"),
        "{error:?}"
    );

    let create = |document, validation| {
        let written = fixture
            .registry
            .create(&pods("default"), document, validation);
        written.expect("create")
    };
    let written = create(document.clone(), FieldValidation::Warn);
    assert_eq!(written.warnings.len(), 1);
    assert_eq!(written.object["spec"]["containers"][0]["imagee"], "x");
    document["metadata"]["name"] = "other".into();
    assert!(
        create(document, FieldValidation::Ignore)
            .warnings
            .is_empty()
    );

    // Fields that are already there do not get in the way of other changes.
    let patch = json!({"metadata": {"labels": {"a": "b"}}});
    fixture
        .merge(&pods("default"), "web", &patch)
        .expect("patch");
}

#[test]
fn updates_detect_conflicts_and_keep_managed_fields() {
    let fixture = Fixture::new();
    let created = fixture.create(&pods("default"), pod("web"));
    let mut changed = created.clone();
    changed["spec"]["containers"][0]["image"] = "nginx:2".into();
    changed["status"]["phase"] = "Running".into();
    changed["metadata"]["creationTimestamp"] = "2000-01-01T00:00:00Z".into();
    let updated = fixture
        .update(&pods("default"), Part::Main, &changed)
        .expect("update");
    assert_eq!(updated["metadata"]["generation"], 2);
    assert_eq!(updated["status"], created["status"]);
    assert_eq!(
        updated["metadata"]["creationTimestamp"],
        created["metadata"]["creationTimestamp"]
    );

    let error = fixture
        .update(&pods("default"), Part::Main, &changed)
        .expect_err("outdated");
    assert_eq!((error.code, error.reason), (409, "Conflict"));

    // The same content again does not create a new version.
    let same = fixture
        .update(&pods("default"), Part::Main, &updated)
        .expect("update");
    assert_eq!(same, updated);

    let mut other = updated.clone();
    other["metadata"]["uid"] = "other".into();
    let error = fixture
        .update(&pods("default"), Part::Main, &other)
        .expect_err("other uid");
    assert_eq!(error.code, 409);

    let mut status = updated.clone();
    status["status"]["phase"] = "Running".into();
    status["spec"]["containers"][0]["image"] = "ignored".into();
    let updated = fixture
        .update(&pods("default"), Part::Status, &status)
        .expect("update status");
    assert_eq!(updated["status"]["phase"], "Running");
    assert_eq!(updated["spec"]["containers"][0]["image"], "nginx:2");
    assert_eq!(updated["metadata"]["generation"], 2);

    let missing = fixture.update(&pods("default"), Part::Main, &pod("missing"));
    assert_eq!(missing.expect_err("missing").code, 404);
}

#[test]
fn most_pod_fields_cannot_change() {
    let fixture = Fixture::new();
    fixture.create(&pods("default"), pod("web"));
    for patch in [
        json!({"spec": {"nodeName": "a"}}),
        json!({"spec": {"restartPolicy": "Never"}}),
        json!({"spec": {"containers": [{"name": "other", "image": "nginx:1"}]}}),
    ] {
        let error = fixture
            .merge(&pods("default"), "web", &patch)
            .expect_err("immutable");
        assert_eq!(fields(&error), ["spec"], "{patch}");
    }
    let patch = json!({"spec": {"tolerations": [{"operator": "Exists"}]}});
    fixture
        .merge(&pods("default"), "web", &patch)
        .expect("add toleration");
    let patch = json!({"spec": {"tolerations": null}});
    let error = fixture
        .merge(&pods("default"), "web", &patch)
        .expect_err("remove toleration");
    assert_eq!(fields(&error), ["spec"]);
}

#[test]
fn concurrent_patches_are_all_applied() {
    let fixture = Fixture::new();
    fixture.create(&pods("default"), pod("web"));
    thread::scope(|threads| {
        for worker in 0..4 {
            let fixture = &fixture;
            threads.spawn(move || {
                for index in 0..10 {
                    let key = format!("key-{worker}-{index}");
                    let patch = json!({"metadata": {"annotations": {key: "x"}}});
                    fixture
                        .merge(&pods("default"), "web", &patch)
                        .expect("patch");
                }
            });
        }
    });
    let web = fixture.registry.get(&pods("default"), "web").expect("get");
    let annotations = web["metadata"]["annotations"]
        .as_object()
        .expect("annotations");
    assert_eq!(annotations.len(), 40);
}

#[test]
fn selectors_filter_lists() {
    let fixture = Fixture::new();
    fixture.create(&namespaces(), json!({"metadata": {"name": "other"}}));
    for name in ["a", "b"] {
        fixture.create(&pods("default"), pod(name));
    }
    fixture.create(&pods("other"), pod("c"));
    fixture.bind("b", "node-1").expect("bind");
    let all = scope("pods", None);
    assert_eq!(fixture.names(&all, "", ""), ["a", "b", "c"]);
    assert_eq!(fixture.names(&pods("other"), "", ""), ["c"]);
    assert_eq!(fixture.names(&all, "app in (a,c)", ""), ["a", "c"]);
    assert_eq!(
        fixture.names(&all, "app!=a", "metadata.namespace=default"),
        ["b"]
    );
    assert_eq!(fixture.names(&all, "", "spec.nodeName="), ["a", "c"]);
    assert_eq!(fixture.names(&all, "", "spec.nodeName=node-1"), ["b"]);
    assert!(Filter::parse(all.resource, "", "spec.unknown=1").is_err());
}

#[test]
fn a_pod_is_bound_once() {
    let fixture = Fixture::new();
    fixture.create(&pods("default"), pod("web"));
    fixture.bind("web", "node-1").expect("bind");
    let web = fixture.registry.get(&pods("default"), "web").expect("get");
    assert_eq!(web["spec"]["nodeName"], "node-1");
    assert_eq!(web["status"]["conditions"][0]["type"], "PodScheduled");
    assert_eq!(fixture.bind("web", "node-2").expect_err("bound").code, 409);
    assert_eq!(
        fixture.bind("missing", "node-1").expect_err("missing").code,
        404
    );
}

#[test]
fn running_pods_are_deleted_gracefully() {
    let fixture = Fixture::new();
    let scope = pods("default");
    let delete = |options: &DeleteOptions| fixture.registry.delete(&scope, "web", options);

    // Nothing has to stop before the pod has a node.
    fixture.create(&scope, pod("web"));
    let deleted = delete(&DeleteOptions::default()).expect("delete");
    assert!(matches!(deleted, Deleted::Removed(_)));

    fixture.create(&scope, pod("web"));
    fixture.bind("web", "node-1").expect("bind");
    let marked = |options: &DeleteOptions| match delete(options).expect("delete") {
        Deleted::Terminating(pod) => {
            assert_eq!(
                pod["metadata"]["generation"], 2,
                "only the first one counts"
            );
            pod["metadata"]["deletionGracePeriodSeconds"].clone()
        }
        Deleted::Removed(_) => panic!("removed too early"),
    };
    assert_eq!(marked(&DeleteOptions::default()), 30);
    assert_eq!(marked(&grace(5)), 5, "a deletion can be shortened");
    assert_eq!(marked(&grace(60)), 5, "a deletion cannot be extended");
    assert!(matches!(delete(&grace(0)), Ok(Deleted::Removed(_))));
    assert!(!fixture.exists(&scope, "web"));
}

#[test]
fn deletion_preconditions_are_checked() {
    let fixture = Fixture::new();
    let created = fixture.create(&pods("default"), pod("web"));
    let with_uid = |uid: &str| DeleteOptions {
        uid: Some(uid.to_owned()),
        ..DeleteOptions::default()
    };
    let error = fixture
        .registry
        .delete(&pods("default"), "web", &with_uid("other"))
        .expect_err("other uid");
    assert_eq!(error.code, 409);
    let uid = created["metadata"]["uid"].as_str().expect("uid");
    fixture
        .registry
        .delete(&pods("default"), "web", &with_uid(uid))
        .expect("delete");
}

#[test]
fn collections_are_deleted_by_selector() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let create = |name: &str, app: &str| {
        let mut pod = pod(name);
        pod["metadata"]["labels"] = json!({"app": app});
        fixture.create(&pods("default"), pod);
    };
    create("a", "web");
    create("b", "web");
    create("c", "db");
    let filter = |labels: &str| Filter::parse(pods("default").resource, labels, "").expect("parse");
    let delete = |labels: &str, options: &DeleteOptions| {
        registry.delete_all(&pods("default"), &filter(labels), options)
    };
    let mut wrong = grace(0);
    wrong.uid = Some("other".to_owned());
    assert_eq!(delete("app=web", &wrong).expect_err("uid").code, 409);
    let (deleted, _) = delete("app=web", &grace(0)).expect("delete");
    assert_eq!(deleted.len(), 2);
    let (left, _) = registry.list(&pods("default"), &filter("")).expect("list");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["metadata"]["name"], "c");
}

#[test]
fn finalizers_delay_a_deletion() {
    let fixture = Fixture::new();
    let nodes = scope("nodes", None);
    let node = json!({"metadata": {"name": "a", "finalizers": ["example.com/cleanup"]}});
    fixture.create(&nodes, node);
    let deleted = fixture
        .registry
        .delete(&nodes, "a", &DeleteOptions::default());
    assert!(matches!(deleted, Ok(Deleted::Terminating(_))));
    assert!(fixture.exists(&nodes, "a"));
    let patch = json!({"metadata": {"finalizers": null}});
    fixture
        .merge(&nodes, "a", &patch)
        .expect("remove finalizer");
    assert!(!fixture.exists(&nodes, "a"));
}

#[test]
fn deleting_a_namespace_removes_its_contents_first() {
    let fixture = Fixture::new();
    fixture.create(&namespaces(), json!({"metadata": {"name": "demo"}}));
    let scope = pods("demo");
    fixture.create(&scope, pod("idle"));
    fixture.create(&scope, pod("running"));
    let binding = json!({"target": {"name": "node-1"}});
    fixture
        .registry
        .bind(&scope, "running", &binding)
        .expect("bind");

    let options = DeleteOptions::default();
    let delete = || fixture.registry.delete(&namespaces(), "demo", &options);
    assert!(matches!(delete(), Ok(Deleted::Terminating(_))));
    assert_eq!(fixture.names(&scope, "", ""), ["running"]);
    let demo = fixture.registry.get(&namespaces(), "demo").expect("get");
    assert_eq!(demo["status"]["phase"], "Terminating");
    let error = fixture
        .try_create(&scope, pod("late"))
        .expect_err("terminating");
    assert_eq!(error.code, 403);

    // An interrupted deletion continues, but still waits for the running pod.
    let fixture = fixture.restart();
    assert!(fixture.exists(&namespaces(), "demo"));
    fixture
        .registry
        .delete(&scope, "running", &grace(0))
        .expect("delete");
    assert!(!fixture.exists(&namespaces(), "demo"));
    let error = fixture
        .try_create(&scope, pod("late"))
        .expect_err("no namespace");
    assert_eq!(error.code, 404);
}

#[test]
fn pods_leave_a_namespace_before_other_objects() {
    let fixture = Fixture::new();
    fixture.create(&namespaces(), json!({"metadata": {"name": "demo"}}));
    let configs = scope("configmaps", Some("demo"));
    fixture.create(&configs, json!({"metadata": {"name": "config"}}));
    let mut held = pod("held");
    held["metadata"]["finalizers"] = json!(["example.com/wait"]);
    fixture.create(&pods("demo"), held);
    let options = DeleteOptions::default();
    let delete = fixture.registry.delete(&namespaces(), "demo", &options);
    delete.expect("delete");
    assert!(fixture.exists(&configs, "config"));
    let conditions = || {
        let demo = fixture.registry.get(&namespaces(), "demo").expect("get");
        let conditions = demo["status"]["conditions"].as_array().expect("list");
        let texts = conditions.iter().map(|entry| {
            let text = |key: &str| entry[key].as_str().expect("text").to_owned();
            (text("type"), text("status"), text("message"))
        });
        texts.collect::<Vec<_>>()
    };
    let shown = conditions();
    assert_eq!(shown[0].0, "NamespaceDeletionContentFailure");
    assert_eq!(
        shown[1].2,
        "Some resources are remaining: pods has 1 resource instances"
    );
    assert_eq!(
        shown[2].2,
        "Some content in the namespace has finalizers remaining: \
         example.com/wait in 1 resource instances"
    );

    // Somebody else also wants to finish something first.
    let mut demo = json!({"metadata": {"name": "demo"}});
    demo["spec"]["finalizers"] = json!(["kubernetes", "example.com/other"]);
    let changed = fixture.update(&namespaces(), Part::Finalizers, &demo);
    assert_eq!(changed.expect("update")["spec"], demo["spec"]);
    let patch = json!({"metadata": {"finalizers": null}});
    fixture
        .merge(&pods("demo"), "held", &patch)
        .expect("remove finalizer");
    assert!(!fixture.exists(&configs, "config"));
    let shown = conditions();
    assert!(shown.iter().all(|(_, status, _)| status == "False"));
    demo["spec"]["finalizers"] = json!([]);
    // Usual changes do not affect these finalizers.
    fixture
        .update(&namespaces(), Part::Main, &demo)
        .expect("update");
    assert!(fixture.exists(&namespaces(), "demo"));
    fixture
        .update(&namespaces(), Part::Finalizers, &demo)
        .expect("update");
    assert!(!fixture.exists(&namespaces(), "demo"));
}

#[test]
fn jobs_and_charts_leave_a_namespace_before_what_they_need() {
    let fixture = Fixture::new();
    fixture.create(&namespaces(), json!({"metadata": {"name": "demo"}}));
    let held = |mut document: Value| {
        document["metadata"]["name"] = "held".into();
        document["metadata"]["finalizers"] = json!(["example.com/wait"]);
        document
    };
    let chart = held(json!({"spec": {"chart": "oci://example.com/web"}}));
    let charts = Scope {
        resource: Resource::find("helm.kubelik.dev", "helmcharts").expect("type"),
        namespace: Some("demo".to_owned()),
    };
    let jobs = Scope {
        resource: Resource::find("batch", "jobs").expect("type"),
        ..charts.clone()
    };
    let secrets = scope("secrets", Some("demo"));
    fixture.create(&charts, chart);
    fixture.create(
        &jobs,
        held(json!({"spec": {"template": {"spec": {
            "restartPolicy": "Never", "containers": [{"name": "a", "image": "a"}],
        }}}})),
    );
    fixture.create(&pods("demo"), held(pod("held")));
    fixture.create(&secrets, json!({"metadata": {"name": "release"}}));
    let is_leaving = |scope: &Scope| {
        let object = fixture.registry.get(scope, "held").expect("get");
        object["metadata"]["deletionTimestamp"].is_string()
    };
    let release = |scope: &Scope| {
        let patch = json!({"metadata": {"finalizers": null}});
        fixture.merge(scope, "held", &patch).expect("release");
    };
    let options = DeleteOptions::default();
    let delete = fixture.registry.delete(&namespaces(), "demo", &options);
    delete.expect("delete");
    assert!(is_leaving(&charts) && !is_leaving(&jobs) && !is_leaving(&pods("demo")));
    release(&charts);
    // Jobs let their Pods go when they are deleted themselves.
    assert!(is_leaving(&jobs) && is_leaving(&pods("demo")));
    assert!(fixture.exists(&secrets, "release"));
    release(&jobs);
    release(&pods("demo"));
    assert!(!fixture.exists(&namespaces(), "demo"));
}

#[test]
fn a_later_policy_replaces_finalizers_for_dependents() {
    let fixture = Fixture::new();
    let configs = scope("configmaps", Some("default"));
    let finalizers = json!(["orphan", "example.com/wait"]);
    let config = json!({"metadata": {"name": "a", "finalizers": finalizers}});
    fixture.create(&configs, config);
    let options = DeleteOptions {
        propagation: Propagation::Foreground,
        ..DeleteOptions::default()
    };
    let deleted = fixture.registry.delete(&configs, "a", &options);
    let Ok(Deleted::Terminating(config)) = deleted else {
        panic!("{deleted:?}");
    };
    let expected = json!(["example.com/wait", "foregroundDeletion"]);
    assert_eq!(config["metadata"]["finalizers"], expected);
}

#[test]
fn null_in_an_apply_does_not_take_fields_from_others() {
    let fixture = Fixture::new();
    let scope = Scope {
        resource: Resource::find("apps", "deployments").expect("type"),
        namespace: Some("default".to_owned()),
    };
    let apply = |document: &Value, force: bool| {
        let registry = fixture.registry.for_manager("helm");
        let (kind, validation) = (PatchType::Apply { force }, FieldValidation::Strict);
        let result = registry.patch(&scope, "web", Part::Main, kind, document, validation);
        result.map(|written| written.object)
    };
    let mut document = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web"},
        "spec": {
            "selector": {"matchLabels": {"app": "web"}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": [{"name": "a", "image": "a", "resources": null}]},
            },
        },
    });
    let first = apply(&document, false).expect("apply");
    assert_eq!(apply(&document, false).expect("repeat"), first);
    let other = fixture.registry.for_manager("other");
    let (kind, patch) = (PatchType::Merge, json!({"spec": {"replicas": 5}}));
    let validation = FieldValidation::Strict;
    let changed = other.patch(&scope, "web", Part::Main, kind, &patch, validation);
    changed.expect("patch");
    document["spec"]["replicas"] = Value::Null;
    let error = apply(&document, false).expect_err("conflict");
    assert_eq!(error.code, 409);
    assert!(
        error.message.contains(".spec.replicas"),
        "{}",
        error.message
    );
    let forced = apply(&document, true).expect("apply");
    assert_eq!(forced["spec"]["replicas"], 1);
    // Defaults replace the null, and the time of an entry alone is no change.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(apply(&document, false).expect("repeat"), forced);
}

#[test]
fn many_owners_do_not_take_long() {
    let fixture = Fixture::new();
    let configs = scope("configmaps", Some("default"));
    fixture.create(&configs, json!({"metadata": {"name": "a"}}));
    let entries = |operation: &str| {
        let entries = (0..8000).map(|index| {
            json!({
                "manager": format!("m{index}"),
                "operation": operation,
                "apiVersion": "v1",
                "fieldsType": "FieldsV1",
                "time": "2026-01-01T00:00:00Z",
                "fieldsV1": {"f:data": {format!("f:k{index}"): {}}},
            })
        });
        entries.collect::<Vec<_>>()
    };
    // Unlike the time of a clock, this does not depend on what else the computer does.
    let used = || rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime).tv_sec;
    let start = used();
    for operation in ["Update", "Apply"] {
        let document = json!({
            "metadata": {"name": "a", "managedFields": entries(operation)},
            "data": {"a": operation},
        });
        fixture
            .update(&configs, Part::Main, &document)
            .expect("update");
    }
    let config = json!({
        "apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "a"}, "data": {"b": "c"},
    });
    let kind = PatchType::Apply { force: true };
    let validation = FieldValidation::Strict;
    for _ in 0..2 {
        let result = fixture
            .registry
            .patch(&configs, "a", Part::Main, kind, &config, validation);
        result.expect("apply");
    }
    assert!(used() - start < 8);
}

#[test]
fn large_objects_can_move_to_server_side_applies() {
    let fixture = Fixture::new();
    let configs = scope("configmaps", Some("default"));
    let key = "kubectl.kubernetes.io/last-applied-configuration";
    let last = json!({"apiVersion": "v1", "kind": "ConfigMap", "data": {"a": "b"}}).to_string();
    fixture.create(
        &configs,
        json!({"metadata": {"name": "a", "annotations": {key: last}}, "data": {"a": "b"}}),
    );
    let apply = |size: usize| {
        let registry = fixture.registry.for_manager("kubectl");
        let config = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "a"}, "data": {"a": "x".repeat(size)},
        });
        let (kind, validation) = (PatchType::Apply { force: true }, FieldValidation::Strict);
        let result = registry.patch(&configs, "a", Part::Main, kind, &config, validation);
        result.expect("apply").object["metadata"]["annotations"][key].clone()
    };
    assert!(apply(10).is_string());
    assert!(apply(300_000).is_null());
}

#[test]
fn lists_can_have_several_parts() {
    let fixture = Fixture::new();
    let scope = pods("default");
    for index in 0..7 {
        fixture.create(&scope, pod(&format!("pod-{index}")));
    }
    let list = |labels: &str, token: &str| {
        let filter = Filter::parse(scope.resource, labels, "").expect("selector");
        let page = Page::new("3", token, None).expect("page");
        fixture.registry.list_page(&scope, &filter, &page)
    };
    let page = Page::new("", "", None).expect("page");
    let future = page.not_before(Some(fixture.registry.store().revision() + 1));
    let error = fixture
        .registry
        .list_page(&scope, &Filter::default(), &future);
    assert_eq!(error.expect_err("future").code, 504);
    let names = |list: &Listed| {
        let names = list
            .items
            .iter()
            .map(|item| item["metadata"]["name"].clone());
        names.collect::<Vec<_>>()
    };
    let first = list("", "").expect("list");
    assert_eq!(names(&first), ["pod-0", "pod-1", "pod-2"]);
    assert_eq!(first.remaining, Some(4));

    // Later parts show the state of the first one.
    let options = DeleteOptions::default();
    for name in ["pod-2", "pod-4"] {
        fixture
            .registry
            .delete(&scope, name, &options)
            .expect("delete");
    }
    fixture.create(&scope, pod("pod-3a"));
    let token = first.next.expect("token");
    let second = list("", &token).expect("list");
    assert_eq!(names(&second), ["pod-3", "pod-4", "pod-5"]);
    assert_eq!(
        (second.remaining, second.revision),
        (Some(1), first.revision)
    );
    let third = list("", &second.next.expect("token")).expect("list");
    assert_eq!(names(&third), ["pod-6"]);
    assert_eq!((third.remaining, third.next), (None, None));
    let filtered = list("app!=pod-1", "").expect("list");
    assert_eq!(names(&filtered), ["pod-0", "pod-3", "pod-3a"]);
    assert_eq!(filtered.remaining, None);
    assert!(filtered.next.is_some());

    // Without the history, the client can continue with the present state.
    let store = fixture.registry.store();
    store.compact(store.revision()).expect("compact");
    let error = list("", &token).expect_err("too old");
    assert_eq!((error.code, error.reason), (410, "Expired"));
    let status = error.to_status();
    let token = status["metadata"]["continue"].as_str().expect("token");
    let rest = list("", token).expect("list");
    assert_eq!(names(&rest), ["pod-3", "pod-3a", "pod-5"]);
    assert_eq!(rest.revision, store.revision());
    for (limit, token) in [("x", ""), ("", "x"), ("", "e30")] {
        assert_eq!(Page::new(limit, token, None).expect_err("page").code, 400);
    }
}

#[test]
fn no_object_outlives_its_namespace() {
    let fixture = Fixture::new();
    for _ in 0..10 {
        fixture.create(&namespaces(), json!({"metadata": {"name": "demo"}}));
        thread::scope(|threads| {
            for worker in 0..3 {
                let fixture = &fixture;
                threads.spawn(move || {
                    for index in 0..10 {
                        let name = format!("pod-{worker}-{index}");
                        if let Err(error) = fixture.try_create(&pods("demo"), pod(&name)) {
                            assert!([403, 404].contains(&error.code), "{error:?}");
                        }
                    }
                });
            }
            fixture
                .registry
                .delete(&namespaces(), "demo", &DeleteOptions::default())
                .expect("delete");
        });
        assert!(!fixture.exists(&namespaces(), "demo"));
        assert_eq!(fixture.names(&pods("demo"), "", ""), [""; 0]);
    }
}

#[test]
fn tables_show_what_kubectl_prints() {
    let web = json!({
        "metadata": {"name": "web", "creationTimestamp": "2000-01-01T00:00:00Z"},
        "spec": {"containers": [{}, {}], "nodeName": "node-1"},
        "status": {"phase": "Running", "podIP": "10.0.0.1", "containerStatuses": [
            {"ready": true, "restartCount": 1, "state": {"running": {}}},
            {"ready": false, "restartCount": 2,
             "state": {"waiting": {"reason": "CrashLoopBackOff"}}},
        ]},
    });
    let table = table(&PODS, &[web], json!({}), RowObject::Metadata);
    let row = &table["rows"][0];
    let cells = row["cells"].as_array().expect("cells");
    assert_eq!(
        cells.len(),
        table["columnDefinitions"].as_array().map_or(0, Vec::len)
    );
    assert_eq!(
        cells[..4],
        [
            json!("web"),
            json!("1/2"),
            json!("CrashLoopBackOff"),
            json!("3")
        ]
    );
    assert_eq!(cells[5..7], [json!("10.0.0.1"), json!("node-1")]);
    assert_eq!(row["object"]["kind"], "PartialObjectMetadata");
}

fn deployment(name: &str) -> Value {
    json!({
        "metadata": {"name": name},
        "spec": {
            "selector": {"matchLabels": {"app": name}},
            "template": {
                "metadata": {"labels": {"app": name}},
                "spec": {"containers": [{"name": "main", "image": "nginx:1"}]},
            },
        },
    })
}

#[test]
fn labels_of_selectors_are_checked() {
    let fixture = Fixture::new();
    let selector = json!({"matchLabels": {"a b": "c"}});
    let mut workload = deployment("web");
    workload["spec"]["selector"] = selector.clone();
    workload["spec"]["template"]["metadata"]["labels"] = json!({"a b": "c"});
    let error = fixture.try_create(&scope("deployments", Some("default")), workload);
    assert!(fields(&error.expect_err("invalid")).contains(&"spec.selector.matchLabels"));
    let budget = json!({"metadata": {"name": "web"}, "spec": {"selector": selector}});
    let error = fixture.try_create(&scope("poddisruptionbudgets", Some("default")), budget);
    assert_eq!(
        fields(&error.expect_err("invalid")),
        ["spec.selector.matchLabels"]
    );

    let expression = |key: &str, value: &str| {
        let expression = json!({"key": key, "operator": "NotIn", "values": ["a", value]});
        json!({"matchExpressions": [expression]})
    };
    for (selector, field) in [
        (
            expression("a b", "c"),
            "spec.selector.matchExpressions[0].key",
        ),
        (
            expression("a", "b c"),
            "spec.selector.matchExpressions[0].values[1]",
        ),
    ] {
        let mut workload = deployment("web");
        workload["spec"]["selector"] = selector.clone();
        let error = fixture.try_create(&scope("deployments", Some("default")), workload);
        assert_eq!(fields(&error.expect_err("invalid")), [field]);
        let budget = json!({"metadata": {"name": "web"}, "spec": {"selector": selector}});
        let error = fixture.try_create(&scope("poddisruptionbudgets", Some("default")), budget);
        assert_eq!(fields(&error.expect_err("invalid")), [field]);
    }
    // As in Kubernetes, a budget without a selector is allowed. It protects nothing.
    let budget = json!({"metadata": {"name": "web"}, "spec": {"minAvailable": 1}});
    let created = fixture.try_create(&scope("poddisruptionbudgets", Some("default")), budget);
    created.expect("no selector");
}

#[test]
fn workloads_have_defaults_and_rules() {
    let fixture = Fixture::new();
    let scope = scope("deployments", Some("default"));
    let created = fixture.create(&scope, deployment("web"));
    assert_eq!(created["apiVersion"], "apps/v1");
    let spec = &created["spec"];
    assert_eq!(spec["replicas"], 1);
    let rolling = json!({"maxSurge": "25%", "maxUnavailable": "25%"});
    assert_eq!(
        spec["strategy"],
        json!({"type": "RollingUpdate", "rollingUpdate": rolling})
    );
    assert_eq!(spec["template"]["spec"]["restartPolicy"], "Always");

    let check = |patch: Value, expected: &[&str]| {
        let mut document = deployment("other");
        let spec = document["spec"].as_object_mut().expect("spec");
        spec.extend(patch.as_object().expect("object").clone());
        let error = fixture.try_create(&scope, document).expect_err("invalid");
        assert!(
            error
                .message
                .starts_with("Deployment.apps \"other\" is invalid")
        );
        assert_eq!(fields(&error), expected, "{patch}");
    };
    check(json!({"replicas": -1}), &["spec.replicas"]);
    check(json!({"selector": {}}), &["spec.selector"]);
    check(
        json!({"selector": {"matchLabels": {"app": "web"}}}),
        &["spec.template.metadata.labels"],
    );
    check(
        json!({"selector": {"matchExpressions": [{"key": "app", "operator": "Like"}]}}),
        &["spec.selector"],
    );
    let zero = json!({"maxSurge": 0, "maxUnavailable": 0});
    check(
        json!({"strategy": {"rollingUpdate": zero}}),
        &["spec.strategy.rollingUpdate.maxUnavailable"],
    );
    check(
        json!({"strategy": {"type": "Recreate", "rollingUpdate": zero}}),
        &["spec.strategy.rollingUpdate"],
    );
    let mut template = deployment("other")["spec"]["template"].clone();
    template["spec"]["restartPolicy"] = "Never".into();
    template["spec"]["containers"][0]["image"] = "".into();
    check(
        json!({"template": template}),
        &[
            "spec.template.spec.containers[0].image",
            "spec.template.spec.restartPolicy",
        ],
    );

    let selector = json!({"spec": {"selector": {"matchLabels": {"b": "c"}}}});
    let error = fixture
        .merge(&scope, "web", &selector)
        .expect_err("immutable");
    assert!(fields(&error).contains(&"spec.selector"));
}

#[test]
fn pod_templates_merge_like_pods() {
    let fixture = Fixture::new();
    let scope = scope("deployments", Some("default"));
    let mut document = deployment("web");
    document["spec"]["template"]["spec"]["containers"] = json!([
        {"name": "main", "image": "nginx:1"},
        {"name": "helper", "image": "helper:1"},
    ]);
    fixture.create(&scope, document);
    let change = json!([{"name": "main", "image": "nginx:2"}]);
    let patch = json!({"spec": {"template": {"spec": {"containers": change}}}});
    let (part, kind) = (Part::Main, PatchType::Strategic);
    let written = fixture
        .registry
        .patch(&scope, "web", part, kind, &patch, FieldValidation::Strict)
        .expect("patch");
    let containers = &written.object["spec"]["template"]["spec"]["containers"];
    assert_eq!(containers[0]["image"], "nginx:2");
    assert_eq!(containers[1]["image"], "helper:1");
    assert_eq!(written.object["metadata"]["generation"], 2);
}

#[test]
fn events_expire_after_an_hour() {
    let fixture = Fixture::new();
    let scope = scope("events", Some("default"));
    let event = json!({
        "metadata": {"name": "web.1"},
        "involvedObject": {"kind": "Pod", "namespace": "default", "name": "web"},
        "reason": "Test",
        "source": {"component": "tester"},
    });
    let created = fixture.create(&scope, event.clone());
    assert_eq!(created["type"], "Normal");
    assert_eq!(
        fixture.names(&scope, "", "involvedObject.name=web,type=Normal"),
        ["web.1"]
    );
    assert_eq!(fixture.names(&scope, "", "source=tester"), ["web.1"]);
    assert_eq!(fixture.names(&scope, "", "source=other"), [""; 0]);

    let mut other = event;
    other["metadata"]["name"] = "web.2".into();
    other["involvedObject"]["namespace"] = "other".into();
    let error = fixture
        .try_create(&scope, other)
        .expect_err("other namespace");
    assert_eq!(fields(&error), ["involvedObject.namespace"]);

    let now = OffsetDateTime::now_utc();
    fixture
        .registry
        .expire_events(now + Duration::minutes(59))
        .expect("expire");
    assert!(fixture.exists(&scope, "web.1"));
    fixture
        .registry
        .expire_events(now + Duration::minutes(61))
        .expect("expire");
    assert!(!fixture.exists(&scope, "web.1"));
}

#[test]
fn secrets_hide_plain_text_and_check_their_type() {
    let fixture = Fixture::new();
    let secrets = scope("secrets", Some("default"));
    let created = fixture.create(
        &secrets,
        json!({
            "metadata": {"name": "login"},
            "data": {"user": "cm9vdA==", "password": "b2xk"},
            "stringData": {"password": "hunter2"},
        }),
    );
    assert_eq!(created["type"], "Opaque");
    assert_eq!(created["stringData"], Value::Null);
    assert_eq!(
        created["data"],
        json!({"user": "cm9vdA==", "password": "aHVudGVyMg=="})
    );
    let patched = fixture
        .merge(&secrets, "login", &json!({"stringData": {"user": "me"}}))
        .expect("patch");
    assert_eq!(patched["data"]["user"], "bWU=");
    let error = fixture
        .merge(&secrets, "login", &json!({"type": "other"}))
        .expect_err("type is fixed");
    assert_eq!(fields(&error), ["type"]);
    assert_eq!(fixture.names(&secrets, "", "type=Opaque"), ["login"]);

    let error = fixture
        .try_create(
            &secrets,
            json!({"metadata": {"name": "a"}, "data": {"b": "no base64!"}}),
        )
        .expect_err("not base64");
    assert_eq!(error.code, 400);
    for (kind, data, expected) in [
        (
            "kubernetes.io/tls",
            json!({}),
            &["data[tls.crt]", "data[tls.key]"][..],
        ),
        (
            "kubernetes.io/dockerconfigjson",
            json!({".dockerconfigjson": "not-json-hunter2"}),
            &["data[.dockerconfigjson]"],
        ),
        ("Opaque", json!({"a/b": "c"}), &["data[a/b]"]),
    ] {
        let secret = json!({"metadata": {"name": "a"}, "type": kind, "stringData": data});
        let error = fixture.try_create(&secrets, secret).expect_err("invalid");
        assert_eq!(fields(&error), expected);
        assert!(!error.message.contains("hunter2"), "{}", error.message);
    }
}

#[test]
fn immutable_config_maps_cannot_change() {
    let fixture = Fixture::new();
    let maps = scope("configmaps", Some("default"));
    fixture.create(
        &maps,
        json!({"metadata": {"name": "app"}, "data": {"a": "1"}, "binaryData": {"b": "AAE="}}),
    );
    fixture
        .merge(
            &maps,
            "app",
            &json!({"data": {"a": "2"}, "immutable": true}),
        )
        .expect("still mutable");
    for (patch, field) in [
        (json!({"data": {"a": "3"}}), "data"),
        (json!({"binaryData": null}), "binaryData"),
        (json!({"immutable": null}), "immutable"),
    ] {
        let error = fixture.merge(&maps, "app", &patch).expect_err("immutable");
        assert_eq!(fields(&error), [field]);
    }
    fixture
        .merge(&maps, "app", &json!({"metadata": {"labels": {"a": "b"}}}))
        .expect("labels can change");

    let large = json!({"metadata": {"name": "large"}, "data": {"a": "x".repeat(1024 * 1024 + 1)}});
    let error = fixture.try_create(&maps, large).expect_err("too large");
    assert_eq!(fields(&error), ["data"]);
    let twice = json!({
        "metadata": {"name": "b"}, "data": {"a": ""}, "binaryData": {"a": ""},
    });
    let error = fixture.try_create(&maps, twice).expect_err("duplicate");
    assert_eq!(fields(&error), ["binaryData[a]"]);
}

#[test]
fn references_to_configuration_are_checked() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["spec"]["volumes"] = json!([
        {"name": "a", "secret": {}},
        {"name": "b", "configMap": {"name": "app", "defaultMode": 1000, "items": [
            {"key": "a", "path": "../../etc/passwd"},
            {"key": "a", "path": "b/../../c"},
            {"key": "a", "path": "/c"},
        ]}},
        {"name": "c", "projected": {"sources": [{"secret": {"items": []}}]}},
    ]);
    document["spec"]["containers"][0]["env"] = json!([
        {"name": "A", "valueFrom": {"secretKeyRef": {"name": "b"}}},
        {"name": "B", "valueFrom": {}},
    ]);
    document["spec"]["containers"][0]["envFrom"] = json!([
        {"prefix": "A=", "configMapRef": {"name": "app"}},
        {"secretRef": {}},
    ]);
    let error = fixture
        .registry
        .create(&pods("default"), document, FieldValidation::Ignore)
        .expect_err("invalid");
    assert_eq!(
        fields(&error),
        [
            "spec.volumes[0].secret.secretName",
            "spec.volumes[1].configMap.defaultMode",
            "spec.volumes[1].configMap.items[0].path",
            "spec.volumes[1].configMap.items[1].path",
            "spec.volumes[1].configMap.items[2].path",
            "spec.volumes[2].projected.sources[0].secret.name",
            "spec.containers[0].env[0].valueFrom.secretKeyRef.key",
            "spec.containers[0].env[1].valueFrom",
            "spec.containers[0].envFrom[0].prefix",
            "spec.containers[0].envFrom[1].secretRef.name",
        ]
    );
}

#[test]
fn probes_and_hooks_are_checked() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["spec"]["activeDeadlineSeconds"] = 0.into();
    document["spec"]["initContainers"] = json!([
        {"name": "once", "image": "a:1", "readinessProbe": {"exec": {"command": ["true"]}}},
        {"name": "sidecar", "image": "a:1", "restartPolicy": "Always",
         "startupProbe": {"tcpSocket": {"port": "web"}}},
    ]);
    let container = &mut document["spec"]["containers"][0];
    container["livenessProbe"] = json!({"httpGet": {"port": 0}, "successThreshold": 2});
    container["readinessProbe"] = json!({"periodSeconds": 0, "exec": {"command": []}});
    container["startupProbe"] = json!({"grpc": {"port": 1}, "tcpSocket": {"port": 1}});
    container["lifecycle"] = json!({"preStop": {"tcpSocket": {"port": 1}}});
    let error = fixture
        .try_create(&pods("default"), document)
        .expect_err("invalid");
    assert_eq!(
        fields(&error),
        [
            "spec.activeDeadlineSeconds",
            "spec.initContainers[0].readinessProbe",
            "spec.containers[0].livenessProbe.httpGet.port",
            "spec.containers[0].livenessProbe.successThreshold",
            "spec.containers[0].readinessProbe.exec.command",
            "spec.containers[0].readinessProbe.periodSeconds",
            "spec.containers[0].startupProbe",
            "spec.containers[0].lifecycle.preStop",
        ]
    );
    let mut document = pod("web");
    document["spec"]["containers"][0]["livenessProbe"] = json!({"httpGet": {"port": 80}});
    let created = fixture.create(&pods("default"), document);
    assert_eq!(
        created["spec"]["containers"][0]["livenessProbe"],
        json!({
            "httpGet": {"port": 80, "path": "/", "scheme": "HTTP"},
            "timeoutSeconds": 1, "periodSeconds": 10, "successThreshold": 1, "failureThreshold": 3,
        })
    );
}

fn job(spec: Value) -> Value {
    let mut job = json!({"metadata": {"name": "work"}, "spec": {"template": {"spec": {
        "restartPolicy": "Never",
        "containers": [{"name": "main", "image": "tool:1"}],
    }}}});
    for (key, value) in spec.as_object().expect("object") {
        job["spec"][key] = value.clone();
    }
    job
}

#[test]
fn jobs_have_defaults_and_rules() {
    let fixture = Fixture::new();
    let jobs = scope("jobs", Some("default"));
    let created = fixture.create(&jobs, job(json!({})));
    let spec = &created["spec"];
    assert_eq!(
        (&spec["completions"], &spec["parallelism"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(spec["backoffLimit"], 6);
    let uid = &created["metadata"]["uid"];
    let selector = json!({"matchLabels": {"batch.kubernetes.io/controller-uid": uid}});
    assert_eq!(spec["selector"], selector);
    assert_eq!(spec["template"]["metadata"]["labels"]["job-name"], "work");

    for (patch, field) in [
        (json!({"completions": 2}), "spec.completions"),
        (json!({"completionMode": "Indexed"}), "spec.completionMode"),
        (
            json!({"template": {"metadata": {"labels": {"a": "b"}}}}),
            "spec.template",
        ),
    ] {
        let error = fixture.merge(&jobs, "work", &json!({"spec": patch}));
        assert_eq!(fields(&error.expect_err("immutable")), [field]);
    }
    let patch = json!({"spec": {"parallelism": 3, "suspend": true}});
    fixture.merge(&jobs, "work", &patch).expect("change");

    let codes = |operator: &str, values: Value| {
        json!({"podFailurePolicy": {"rules": [
            {"action": "FailJob", "onExitCodes": {"operator": operator, "values": values}},
        ]}})
    };
    for (spec, field) in [
        (json!({"completions": -1}), "spec.completions"),
        (
            json!({"completionMode": "Indexed", "parallelism": 1}),
            "spec.completions",
        ),
        (
            json!({"successPolicy": {"rules": [{"succeededCount": 1}]}}),
            "spec.successPolicy",
        ),
        (
            json!({
                "completionMode": "Indexed", "completions": 3,
                "successPolicy": {"rules": [{"succeededIndexes": "2-3"}]},
            }),
            "spec.successPolicy.rules[0].succeededIndexes",
        ),
        (
            json!({
                "completionMode": "Indexed", "completions": 3,
                "successPolicy": {"rules": [{"succeededIndexes": "0,2", "succeededCount": 3}]},
            }),
            "spec.successPolicy.rules[0].succeededCount",
        ),
        (
            json!({"backoffLimitPerIndex": 1}),
            "spec.backoffLimitPerIndex",
        ),
        (json!({"maxFailedIndexes": 1}), "spec.maxFailedIndexes"),
        (
            json!({"selector": {"matchLabels": {"a": "b"}}}),
            "spec.selector",
        ),
        (
            codes("In", json!([0])),
            "spec.podFailurePolicy.rules[0].onExitCodes.values",
        ),
        (
            codes("Is", json!([1])),
            "spec.podFailurePolicy.rules[0].onExitCodes.operator",
        ),
        (
            json!({"podFailurePolicy": {"rules": [{"action": "Ignore"}]}}),
            "spec.podFailurePolicy.rules[0]",
        ),
    ] {
        let mut document = job(spec);
        document["metadata"]["name"] = "other".into();
        let error = fixture.try_create(&jobs, document).expect_err("invalid");
        assert_eq!(fields(&error), [field]);
    }
    let mut document = job(json!({}));
    document["metadata"]["name"] = "other".into();
    document["spec"]["template"]["spec"]["restartPolicy"] = Value::Null;
    let error = fixture.try_create(&jobs, document).expect_err("invalid");
    assert_eq!(fields(&error), ["spec.template.spec.restartPolicy"]);
}

#[test]
fn cron_jobs_have_defaults_and_rules() {
    let fixture = Fixture::new();
    let cron_jobs = scope("cronjobs", Some("default"));
    let cron_job = |name: &str, change: Value| {
        let mut document = json!({"metadata": {"name": name}, "spec": {
            "schedule": "*/5 * * * *",
            "jobTemplate": {"spec": job(json!({}))["spec"]},
        }});
        for (key, value) in change.as_object().expect("object") {
            document["spec"][key] = value.clone();
        }
        document
    };
    let change = json!({"timeZone": "Europe/Berlin"});
    let created = fixture.create(&cron_jobs, cron_job("tick", change));
    let spec = &created["spec"];
    assert_eq!(spec["concurrencyPolicy"], "Allow");
    assert_eq!(spec["jobTemplate"]["spec"]["backoffLimit"], 6);
    assert!(spec["jobTemplate"]["spec"]["selector"].is_null());

    let mut with_selector = job(json!({"manualSelector": true}));
    with_selector["spec"]["selector"] = json!({"matchLabels": {"a": "b"}});
    let template = json!({"spec": with_selector["spec"]});
    for (change, expected) in [
        (json!({"schedule": "* * * *"}), &["spec.schedule"][..]),
        (json!({"schedule": "TZ=UTC * * * * *"}), &["spec.schedule"]),
        (json!({"timeZone": "Nowhere"}), &["spec.timeZone"]),
        (
            json!({"concurrencyPolicy": "Maybe"}),
            &["spec.concurrencyPolicy"],
        ),
        (
            json!({"jobTemplate": template}),
            &[
                "spec.jobTemplate.spec.selector",
                "spec.jobTemplate.spec.manualSelector",
            ],
        ),
    ] {
        let error = fixture.try_create(&cron_jobs, cron_job("other", change));
        assert_eq!(fields(&error.expect_err("invalid")), expected);
    }
    let error = fixture.try_create(&cron_jobs, cron_job(&"a".repeat(53), json!({})));
    assert_eq!(fields(&error.expect_err("too long")), ["metadata.name"]);

    let cells = |scope: &Scope, object: &Value| {
        let objects = [object.clone()];
        let table = table(scope.resource, &objects, json!({}), RowObject::Nothing);
        let cells = table["rows"][0]["cells"].as_array().expect("cells").clone();
        assert_eq!(
            cells.len(),
            table["columnDefinitions"]
                .as_array()
                .expect("columns")
                .len()
        );
        cells
    };
    let actual = cells(&cron_jobs, &created);
    let expected = [
        json!("tick"),
        json!("*/5 * * * *"),
        json!("Europe/Berlin"),
        json!(false),
        json!(0),
        json!("<none>"),
    ];
    assert_eq!(actual[..6], expected);
    assert_eq!(
        actual[7..],
        [json!("main"), json!("tool:1"), json!("<none>")]
    );

    let mut finished = job(json!({"completions": 2}));
    finished["status"] = json!({
        "succeeded": 2,
        "startTime": "2026-12-29T10:00:00Z",
        "completionTime": "2026-12-29T10:00:42Z",
        "conditions": [{"type": "Complete", "status": "True"}],
    });
    let actual = cells(&scope("jobs", Some("default")), &finished);
    assert_eq!(
        actual[..4],
        ["work", "Complete", "2/2", "42s"].map(Value::from)
    );
}

#[test]
fn stateful_and_daemon_sets_have_defaults_and_rules() {
    let fixture = Fixture::new();
    let stateful_sets = scope("statefulsets", Some("default"));
    let daemon_sets = scope("daemonsets", Some("default"));
    let set = |change: Value| {
        // The strategy of Deployments does not exist here.
        let mut set = deployment("db");
        for (key, value) in change.as_object().expect("object") {
            set["spec"][key] = value.clone();
        }
        set.as_object_mut().expect("object").remove("kind");
        set
    };
    let templates = json!({"volumeClaimTemplates": [{"metadata": {"name": "Data"}}]});
    let error = fixture.try_create(&stateful_sets, set(templates));
    assert_eq!(
        fields(&error.expect_err("invalid")),
        [
            "spec.template.spec.volumes[0].name",
            "spec.volumeClaimTemplates[0].metadata.name",
            "spec.volumeClaimTemplates[0].spec.accessModes",
            "spec.volumeClaimTemplates[0].spec.resources[storage]",
        ]
    );
    let claim = json!({
        "accessModes": ["ReadWriteOnce"],
        "resources": {"requests": {"storage": "1Gi"}},
    });
    let template = json!({"metadata": {"name": "data"}, "spec": claim});
    let mut document = set(json!({"volumeClaimTemplates": [template]}));
    let mount = json!([{"name": "data", "mountPath": "/data"}]);
    document["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] = mount;
    let created = fixture.create(&stateful_sets, document);
    let spec = &created["spec"];
    assert_eq!(spec["podManagementPolicy"], "OrderedReady");
    let rolling = json!({"partition": 0, "maxUnavailable": 1});
    assert_eq!(
        spec["updateStrategy"],
        json!({"type": "RollingUpdate", "rollingUpdate": rolling})
    );
    let error = fixture.merge(&stateful_sets, "db", &json!({"spec": {"serviceName": "x"}}));
    assert_eq!(fields(&error.expect_err("immutable")), ["spec.serviceName"]);

    let daemon_set = set(json!({"replicas": null}));
    let created = fixture.create(&daemon_sets, daemon_set);
    assert!(created["spec"]["replicas"].is_null());
    let rolling = json!({"maxUnavailable": 1, "maxSurge": 0});
    assert_eq!(created["spec"]["updateStrategy"]["rollingUpdate"], rolling);

    let strategy = |kind: &str, rolling: Value| json!({"replicas": null, "updateStrategy": {"type": kind, "rollingUpdate": rolling}});
    let field = |name: &str| format!("spec.updateStrategy.{name}");
    for (scope, change, expected) in [
        (
            &daemon_sets,
            strategy("RollingUpdate", json!({"maxSurge": 1})),
            "rollingUpdate.maxSurge",
        ),
        (
            &daemon_sets,
            strategy("RollingUpdate", json!({"maxUnavailable": 0})),
            "rollingUpdate.maxSurge",
        ),
        (&daemon_sets, strategy("Recreate", Value::Null), "type"),
        (
            &stateful_sets,
            strategy("OnDelete", json!({"partition": 1})),
            "rollingUpdate",
        ),
        (
            &stateful_sets,
            strategy("RollingUpdate", json!({"partition": -1})),
            "rollingUpdate.partition",
        ),
    ] {
        let mut document = set(change);
        document["metadata"]["name"] = "other".into();
        let error = fixture.try_create(scope, document).expect_err("invalid");
        assert_eq!(fields(&error), [field(expected)]);
    }

    for scope in [
        &stateful_sets,
        &daemon_sets,
        &scope("controllerrevisions", Some("default")),
    ] {
        let object = json!({"metadata": {"name": "db"}, "revision": 1, "spec": {"replicas": 1}});
        let table = table(scope.resource, &[object], json!({}), RowObject::Nothing);
        let cells = table["rows"][0]["cells"].as_array().expect("cells");
        assert_eq!(
            cells.len(),
            table["columnDefinitions"]
                .as_array()
                .expect("columns")
                .len()
        );
        if scope.resource.kind == "DaemonSet" {
            assert_eq!(cells[6], "<none>");
        }
    }
}

fn service(name: &str, spec: Value) -> Value {
    let mut service = json!({"metadata": {"name": name}, "spec": {"ports": [{"port": 80}]}});
    for (key, value) in spec.as_object().expect("object") {
        service["spec"][key] = value.clone();
    }
    service
}

#[test]
fn services_get_addresses_and_ports() {
    let fixture = Fixture::new();
    let services = scope("services", Some("default"));
    let first = fixture.create(&services, service("first", json!({})));
    let spec = &first["spec"];
    let address = spec["clusterIP"].as_str().expect("address");
    assert!(address.starts_with("10.43.") && !address.starts_with("10.43.0."));
    assert_eq!(spec["clusterIPs"], json!([address]));
    let port = json!([{"port": 80, "protocol": "TCP", "targetPort": 80}]);
    assert_eq!(
        (&spec["type"], &spec["ports"]),
        (&json!("ClusterIP"), &port)
    );

    // Go clients send null for an empty time.
    let ready = json!({"type": "Ready", "status": "True", "reason": "Test", "message": "",
        "lastTransitionTime": null});
    let mut changed = first.clone();
    changed["status"]["conditions"] = json!([ready]);
    let first = fixture
        .update(&services, Part::Status, &changed)
        .expect("update status");
    assert_eq!(first["status"]["conditions"][0]["type"], "Ready");

    // A replacement without an address keeps the present one.
    let mut replacement = service("first", json!({"ports": [{"port": 81}]}));
    replacement["metadata"]["resourceVersion"] = first["metadata"]["resourceVersion"].clone();
    let replaced = fixture
        .update(&services, Part::Main, &replacement)
        .expect("update");
    assert_eq!(replaced["spec"]["clusterIP"], address);
    let change = json!({"spec": {"clusterIP": "10.43.0.9", "clusterIPs": null}});
    let error = fixture
        .merge(&services, "first", &change)
        .expect_err("immutable");
    assert_eq!(fields(&error), ["spec.clusterIP"]);

    // Ports of the node come and go with the type.
    let patch = json!({"spec": {"type": "LoadBalancer"}});
    let changed = fixture.merge(&services, "first", &patch).expect("change");
    let node_port = changed["spec"]["ports"][0]["nodePort"]
        .as_i64()
        .expect("port");
    assert!((30086..=32767).contains(&node_port));
    let patch = json!({"spec": {"externalTrafficPolicy": "Local"}});
    let changed = fixture.merge(&services, "first", &patch).expect("change");
    assert!(changed["spec"]["healthCheckNodePort"].is_i64());
    for port in [
        json!(80),
        json!(-1),
        json!(node_port),
        changed["spec"]["healthCheckNodePort"].clone(),
    ] {
        let spec = json!({
            "type": "LoadBalancer", "externalTrafficPolicy": "Local", "healthCheckNodePort": port,
        });
        let error = fixture.try_create(&services, service("other", spec));
        let error = error.expect_err("invalid port");
        assert_eq!(fields(&error), ["spec.healthCheckNodePort"], "{port}");
    }
    let spec = json!({"type": "NodePort", "ports": [{"port": 80, "nodePort": -1}]});
    let error = fixture.try_create(&services, service("other", spec));
    assert_eq!(
        fields(&error.expect_err("invalid port")),
        ["spec.ports[0].nodePort"]
    );
    let patch = json!({"spec": {"type": "ClusterIP"}});
    let changed = fixture.merge(&services, "first", &patch).expect("change");
    assert_eq!(changed["spec"]["clusterIP"], address);
    for key in [
        "externalTrafficPolicy",
        "healthCheckNodePort",
        "allocateLoadBalancerNodePorts",
    ] {
        assert!(changed["spec"][key].is_null(), "{key}");
    }
    assert!(changed["spec"]["ports"][0]["nodePort"].is_null());
    let patch = json!({"spec": {"type": "ExternalName", "externalName": "example.com"}});
    let changed = fixture.merge(&services, "first", &patch).expect("change");
    assert!(changed["spec"]["clusterIP"].is_null());
    let patch = json!({"spec": {"type": "ClusterIP"}});
    let changed = fixture.merge(&services, "first", &patch).expect("change");
    assert!(changed["spec"]["clusterIP"].is_string());

    let headless = fixture.create(&services, service("headless", json!({"clusterIP": "None"})));
    assert_eq!(headless["spec"]["clusterIPs"], json!(["None"]));
}

#[test]
fn services_do_not_share_numbers() {
    let fixture = Fixture::new();
    let services = scope("services", Some("default"));
    let chosen = |port: i64| {
        json!({
            "type": "NodePort",
            "clusterIP": "10.43.0.7",
            "ports": [{"port": 80, "nodePort": port}],
        })
    };
    fixture.create(&services, service("first", chosen(30000)));
    let error = fixture.try_create(&services, service("second", chosen(30000)));
    let expected = ["spec.clusterIP", "spec.ports[0].nodePort"];
    assert_eq!(fields(&error.expect_err("in use")), expected);
    let reserved = json!({"clusterIP": "10.43.0.1"});
    let error = fixture.try_create(&services, service("second", reserved));
    assert_eq!(fields(&error.expect_err("reserved")), ["spec.clusterIP"]);

    // Numbers are free again after the deletion.
    let options = DeleteOptions::default();
    fixture
        .registry
        .delete(&services, "first", &options)
        .expect("delete");
    fixture.create(&services, service("second", chosen(30000)));

    let registry = &fixture.registry;
    thread::scope(|threads| {
        for thread in 0..4 {
            let services = &services;
            threads.spawn(move || {
                for index in 0..20 {
                    let document =
                        service(&format!("s{thread}-{index}"), json!({"type": "NodePort"}));
                    let validation = FieldValidation::Strict;
                    registry
                        .create(services, document, validation)
                        .expect("create");
                }
            });
        }
    });
    let (all, _) = registry.list(&services, &Filter::default()).expect("list");
    let distinct = |path: &str| {
        let values = all
            .iter()
            .map(|service| service.pointer(path).expect("value").to_string());
        values.collect::<std::collections::HashSet<_>>().len()
    };
    assert_eq!((all.len(), distinct("/spec/clusterIP")), (81, 81));
    assert_eq!(distinct("/spec/ports/0/nodePort"), 81);
}

#[test]
fn service_rules_are_checked() {
    let fixture = Fixture::new();
    let services = scope("services", Some("default"));
    for (spec, expected) in [
        (json!({"ports": []}), "spec.ports"),
        (
            json!({"ports": [{"port": 1}, {"name": "b", "port": 2}]}),
            "spec.ports[0].name",
        ),
        (
            json!({"ports": [{"port": 0, "targetPort": 80}]}),
            "spec.ports[0].port",
        ),
        (
            json!({"ports": [{"port": 1, "targetPort": "a b"}]}),
            "spec.ports[0].targetPort",
        ),
        (
            json!({"ports": [{"port": 1, "nodePort": 30001}]}),
            "spec.ports[0].nodePort",
        ),
        (
            json!({"type": "NodePort", "ports": [{"port": 1, "nodePort": 80}]}),
            "spec.ports[0].nodePort",
        ),
        (json!({"clusterIP": "10.44.0.1"}), "spec.clusterIP"),
        (
            json!({"clusterIP": "None", "type": "NodePort"}),
            "spec.clusterIP",
        ),
        (json!({"ipFamilies": ["IPv6"]}), "spec.ipFamilies"),
        (json!({"type": "ExternalName"}), "spec.externalName"),
        (json!({"type": "Other"}), "spec.type"),
        (
            json!({"externalTrafficPolicy": "Local"}),
            "spec.externalTrafficPolicy",
        ),
        (json!({"externalIPs": ["a"]}), "spec.externalIPs[0]"),
    ] {
        let error = fixture.try_create(&services, service("bad", spec));
        assert_eq!(fields(&error.expect_err(expected)), [expected]);
    }
    let error = fixture.try_create(&services, service("a.b", json!({})));
    assert_eq!(fields(&error.expect_err("name")), ["metadata.name"]);

    let slices = scope("endpointslices", Some("default"));
    let slice = json!({
        "metadata": {"name": "a"},
        "addressType": "IPv4",
        "endpoints": [{"addresses": ["::1"]}],
    });
    let error = fixture
        .try_create(&slices, slice.clone())
        .expect_err("address");
    assert_eq!(fields(&error), ["endpoints[0].addresses[0]"]);
    // Services must not lead to programs that only listen on the machine itself.
    let endpoints = scope("endpoints", Some("default"));
    for address in ["127.0.0.1", "0.0.0.0", "169.254.169.254", "224.0.0.1"] {
        let mut slice = slice.clone();
        slice["endpoints"][0]["addresses"][0] = address.into();
        let error = fixture.try_create(&slices, slice).expect_err(address);
        assert_eq!(fields(&error), ["endpoints[0].addresses[0]"]);
        let subset = json!({"addresses": [{"ip": address}], "ports": [{"port": 80}]});
        let object = json!({"metadata": {"name": "a"}, "subsets": [subset]});
        let error = fixture.try_create(&endpoints, object).expect_err(address);
        assert_eq!(fields(&error), ["subsets[0].addresses[0].ip"]);
        let spec = json!({"externalIPs": [address], "ports": [{"port": 80}]});
        let error = fixture.try_create(&services, service("outer", spec));
        assert_eq!(fields(&error.expect_err(address)), ["spec.externalIPs[0]"]);
    }

    let row = |plural: &str, object: Value| {
        let resource = scope(plural, None).resource;
        let table = table(resource, &[object], json!({}), RowObject::Nothing);
        let cells = table["rows"][0]["cells"].as_array().expect("cells").clone();
        assert_eq!(
            cells.len(),
            table["columnDefinitions"]
                .as_array()
                .expect("columns")
                .len()
        );
        cells[1..cells.len() - 1].to_vec()
    };
    let spec = json!({
        "type": "LoadBalancer",
        "clusterIP": "10.43.0.7",
        "ports": [
            {"port": 80, "protocol": "TCP", "nodePort": 30080},
            {"port": 53, "protocol": "UDP"},
        ],
    });
    let cells = row("services", service("web", spec));
    assert_eq!(
        cells[..4],
        [
            "LoadBalancer",
            "10.43.0.7",
            "<pending>",
            "80:30080/TCP,53/UDP"
        ]
    );
    let addresses = ["10.42.0.1", "10.42.0.2", "10.42.0.3", "10.42.0.4"];
    let endpoints = addresses.map(|address| json!({"addresses": [address]}));
    let cells = row(
        "endpointslices",
        json!({
            "addressType": "IPv4", "ports": [{"port": 80}], "endpoints": endpoints,
        }),
    );
    assert_eq!(
        cells,
        ["IPv4", "80", "10.42.0.1,10.42.0.2,10.42.0.3 + 1 more..."]
    );
    let addresses = addresses.map(|address| json!({"ip": address}));
    let subset = json!({"addresses": addresses[..2], "ports": [{"port": 80}]});
    let cells = row("endpoints", json!({"subsets": [subset]}));
    assert_eq!(cells, ["10.42.0.1:80,10.42.0.2:80"]);
}

#[test]
fn pods_get_the_settings_of_their_service_account() {
    let fixture = Fixture::new();
    let accounts = scope("serviceaccounts", Some("default"));
    let mount = |pod: &Value| pod["spec"]["containers"][0]["volumeMounts"][0].clone();

    // The default account does not have to exist yet.
    let created = fixture.create(&pods("default"), pod("plain"));
    assert_eq!(created["spec"]["serviceAccountName"], "default");
    assert_eq!(created["spec"]["serviceAccount"], "default");
    assert!(fixture.exists(&accounts, "default"));
    let path = "/var/run/secrets/kubernetes.io/serviceaccount";
    assert_eq!(mount(&created)["mountPath"], path);
    assert_eq!(mount(&created)["readOnly"], true);
    let volume = &created["spec"]["volumes"][0];
    assert_eq!(volume["name"], mount(&created)["name"]);
    let token = &volume["projected"]["sources"][0]["serviceAccountToken"];
    assert_eq!(*token, json!({"path": "token", "expirationSeconds": 3607}));

    let mut other = pod("other");
    other["spec"]["serviceAccountName"] = "builder".into();
    let error = fixture
        .try_create(&pods("default"), other.clone())
        .expect_err("missing account");
    assert_eq!(error.code, 403);
    let account = json!({
        "metadata": {"name": "builder"},
        "automountServiceAccountToken": false,
        "imagePullSecrets": [{"name": "registry"}],
    });
    fixture.create(&accounts, account);
    let created = fixture.create(&pods("default"), other.clone());
    let secrets = json!([{"name": "registry"}]);
    assert_eq!(created["spec"]["imagePullSecrets"], secrets);
    assert!(mount(&created).is_null());

    // The Pod decides if both say something.
    other["metadata"]["name"] = "third".into();
    other["spec"]["automountServiceAccountToken"] = true.into();
    other["spec"]["imagePullSecrets"] = json!([{"name": "own"}]);
    let created = fixture.create(&pods("default"), other);
    assert_eq!(created["spec"]["imagePullSecrets"][0]["name"], "own");
    assert_eq!(mount(&created)["mountPath"], path);

    // Somebody who mounts something else there does not want the token.
    let mut own = pod("own");
    own["spec"]["volumes"] = json!([{"name": "mine", "emptyDir": {}}]);
    own["spec"]["containers"][0]["volumeMounts"] = json!([{"name": "mine", "mountPath": path}]);
    let created = fixture.create(&pods("default"), own);
    assert_eq!(created["spec"]["volumes"].as_array().map(Vec::len), Some(1));
}

#[test]
fn token_volumes_are_checked() {
    let fixture = Fixture::new();
    let create = |name: &str, token: Value| {
        let mut pod = pod(name);
        let projected = json!({"sources": [{"serviceAccountToken": token}]});
        pod["spec"]["volumes"] = json!([{"name": "token", "projected": projected}]);
        fixture.try_create(&pods("default"), pod)
    };
    let source = |pod: &Value| {
        pod["spec"]["volumes"][0]["projected"]["sources"][0]["serviceAccountToken"].clone()
    };
    let created = create("web", json!({"path": "token"})).expect("valid");
    assert_eq!(source(&created)["expirationSeconds"], 3600);

    let field = "spec.volumes[0].projected.sources[0].serviceAccountToken";
    for (token, name) in [
        (json!({"path": ""}), "path"),
        (json!({"path": "../token"}), "path"),
        (
            json!({"path": "t", "expirationSeconds": 599}),
            "expirationSeconds",
        ),
    ] {
        let error = create("bad", token).expect_err("invalid");
        assert_eq!(fields(&error), [format!("{field}.{name}")]);
    }
}

const RBAC: &str = "rbac.authorization.k8s.io";

fn policy(plural: &str, namespace: Option<&str>) -> Scope {
    Scope {
        resource: Resource::find(RBAC, plural).expect("resource"),
        namespace: namespace.map(str::to_owned),
    }
}

#[test]
fn default_roles_are_repaired_unless_turned_off() {
    let fixture = Fixture::new();
    let roles = policy("clusterroles", None);
    let rules = |fixture: &Fixture, name: &str| {
        let role = fixture.registry.get(&roles, name).expect("role");
        role["rules"].as_array().expect("rules").len()
    };
    let count = rules(&fixture, "system:basic-user");
    assert!(count > 1);
    let patch = json!({"rules": [{"apiGroups": [""], "resources": ["x"], "verbs": ["get"]}]});
    fixture
        .merge(&roles, "system:basic-user", &patch)
        .expect("patch");
    let mut patch = json!({"rules": []});
    patch["metadata"]["annotations"]["rbac.authorization.kubernetes.io/autoupdate"] =
        "false".into();
    fixture
        .merge(&roles, "system:discovery", &patch)
        .expect("patch");
    let fixture = fixture.restart();
    // The additional rule stays.
    assert_eq!(rules(&fixture, "system:basic-user"), count + 1);
    assert_eq!(rules(&fixture, "system:discovery"), 0);
    let revision = fixture.registry.store().revision();
    let fixture = fixture.restart();
    assert_eq!(fixture.registry.store().revision(), revision);
}

#[test]
fn roles_and_bindings_are_checked() {
    let fixture = Fixture::new();
    let roles = policy("roles", Some("default"));
    let bindings = policy("rolebindings", Some("default"));
    let rule = json!({"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]});
    let role = |name: &str, rule: Value| json!({"metadata": {"name": name}, "rules": [rule]});
    let created = fixture.create(&roles, role("Team:reader", rule));
    assert_eq!(created["metadata"]["name"], "Team:reader");
    for (name, rule, field) in [
        (
            "a/b",
            json!({"apiGroups": [""], "resources": ["x"], "verbs": ["get"]}),
            "metadata.name",
        ),
        (
            "a",
            json!({"apiGroups": [""], "resources": ["x"]}),
            "rules[0].verbs",
        ),
        (
            "a",
            json!({"resources": ["x"], "verbs": ["get"]}),
            "rules[0].apiGroups",
        ),
        (
            "a",
            json!({"nonResourceURLs": ["/x"], "verbs": ["get"]}),
            "rules[0].nonResourceURLs",
        ),
    ] {
        let error = fixture
            .try_create(&roles, role(name, rule))
            .expect_err("invalid");
        assert_eq!(fields(&error), [field]);
    }

    let binding = |kind: &str, subject: Value| {
        json!({
            "metadata": {"name": "team"},
            "roleRef": {"kind": kind, "name": "Team:reader"},
            "subjects": [subject],
        })
    };
    for (kind, subject, field) in [
        (
            "Other",
            json!({"kind": "User", "name": "jane"}),
            "roleRef.kind",
        ),
        (
            "Role",
            json!({"kind": "ServiceAccount", "name": "a"}),
            "subjects[0].namespace",
        ),
        (
            "Role",
            json!({"kind": "Robot", "name": "a"}),
            "subjects[0].kind",
        ),
    ] {
        let error = fixture
            .try_create(&bindings, binding(kind, subject))
            .expect_err("invalid");
        assert_eq!(fields(&error), [field]);
    }
    let created = fixture.create(
        &bindings,
        binding("Role", json!({"kind": "User", "name": "j"})),
    );
    assert_eq!(created["roleRef"]["apiGroup"], RBAC);
    assert_eq!(created["subjects"][0]["apiGroup"], RBAC);
    let patch = json!({"roleRef": {"name": "other"}});
    let error = fixture
        .merge(&bindings, "team", &patch)
        .expect_err("immutable");
    assert_eq!(fields(&error), ["roleRef"]);
}

#[test]
fn ingresses_get_the_default_class() {
    let fixture = Fixture::new();
    let classes = scope("ingressclasses", None);
    let ingresses = scope("ingresses", Some("default"));
    let backend = json!({"service": {"name": "web", "port": {"number": 80}}});
    let ingress = |name: &str| {
        json!({
            "metadata": {"name": name},
            "spec": {
                "defaultBackend": backend,
                "rules": [{"host": "a.example"}, {"host": "b.example"}],
                "tls": [{"hosts": ["a.example"]}],
            },
        })
    };
    let created = fixture.create(&ingresses, ingress("early"));
    assert!(created["spec"].get("ingressClassName").is_none());
    assert_eq!(created["status"], json!({"loadBalancer": {}}));

    let key = "ingressclass.kubernetes.io/is-default-class";
    let class = json!({
        "metadata": {"name": "main", "annotations": {key: "true"}},
        "spec": {
            "controller": "example.com/controller",
            "parameters": {"kind": "Settings", "name": "a"},
        },
    });
    let class = fixture.create(&classes, class);
    assert_eq!(class["spec"]["parameters"]["scope"], "Cluster");
    let change = json!({"spec": {"controller": "example.com/other"}});
    let error = fixture
        .merge(&classes, "main", &change)
        .expect_err("immutable");
    assert_eq!(fields(&error), ["spec.controller"]);

    let created = fixture.create(&ingresses, ingress("late"));
    assert_eq!(created["spec"]["ingressClassName"], "main");
    let mut both = ingress("both");
    both["metadata"]["annotations"] = json!({"kubernetes.io/ingress.class": "other"});
    both["spec"]["ingressClassName"] = "main".into();
    let error = fixture.try_create(&ingresses, both).expect_err("conflict");
    assert_eq!(fields(&error), ["annotations.kubernetes.io/ingress.class"]);

    let cells = |scope: &Scope, object| {
        let table = table(scope.resource, &[object], json!({}), RowObject::Nothing);
        table["rows"][0]["cells"].clone()
    };
    let row = cells(&ingresses, created);
    let expected = json!(["late", "main", "a.example,b.example", "", "80, 443"]);
    assert_eq!(
        row.as_array().expect("cells")[..5],
        expected.as_array().expect("cells")[..]
    );
    let row = cells(&classes, class);
    assert_eq!(row[0], "main (default)");
    assert_eq!(row[2], "Settings/a");
}

#[test]
fn addresses_and_networks_of_services_are_objects() {
    let fixture = Fixture::new().restart();
    let networks = scope("servicecidrs", None);
    let network = fixture
        .registry
        .get(&networks, "kubernetes")
        .expect("network");
    assert_eq!(network["spec"]["cidrs"], json!(["10.43.0.0/16"]));
    assert_eq!(network["status"]["conditions"][0]["status"], "True");
    let other = json!({"metadata": {"name": "other"}, "spec": {"cidrs": ["10.50.0.0/16"]}});
    fixture
        .try_create(&networks, other)
        .expect_err("unsupported");

    let addresses = scope("ipaddresses", None);
    let address = |name: &str| {
        let parent = json!({"resource": "services", "namespace": "default", "name": "web"});
        json!({"metadata": {"name": name}, "spec": {"parentRef": parent}})
    };
    fixture.create(&addresses, address("fe80::42:1dff:fe84:f9e2"));
    fixture.create(&addresses, address("192.0.2.1"));
    for name in ["web", "FE80::1", "192.0.2.01", "fe80:0::1"] {
        let error = fixture
            .try_create(&addresses, address(name))
            .expect_err("not an address");
        assert_eq!(fields(&error), ["metadata.name"]);
    }
    let change = json!({"spec": {"parentRef": {"name": "other"}}});
    fixture
        .merge(&addresses, "192.0.2.1", &change)
        .expect_err("immutable");
}

#[test]
fn runtime_classes_are_checked_and_applied() {
    let fixture = Fixture::new();
    let classes = Scope {
        resource: Resource::find("node.k8s.io", "runtimeclasses").expect("resource"),
        namespace: None,
    };
    let class = |name: &str, handler: &str| json!({"metadata": {"name": name}, "handler": handler});
    for handler in ["", "Not Valid"] {
        let error = fixture
            .try_create(&classes, class("bad", handler))
            .expect_err("invalid");
        assert_eq!(fields(&error), ["handler"]);
    }
    let mut special = class("special", "runc");
    let toleration = json!({"key": "special", "operator": "Exists"});
    special["overhead"] = json!({"podFixed": {"cpu": "10m", "memory": "1Mi"}});
    special["scheduling"] =
        json!({"nodeSelector": {"runtime": "special"}, "tolerations": [toleration]});
    fixture.create(&classes, special);
    fixture.create(&classes, class("plain", "runc"));
    let error = fixture
        .merge(&classes, "special", &json!({"handler": "other"}))
        .expect_err("immutable");
    assert_eq!(fields(&error), ["handler"]);

    let create = |name: &str, spec: Value| {
        let mut pod = pod(name);
        for (key, value) in spec.as_object().expect("object") {
            pod["spec"][key] = value.clone();
        }
        fixture.try_create(&pods("default"), pod)
    };
    let pod = create(
        "a",
        json!({
            "runtimeClassName": "special",
            "nodeSelector": {"disk": "fast"},
            "overhead": {"cpu": "0.01", "memory": "1Mi"},
            "tolerations": [toleration],
        }),
    )
    .expect("pod");
    let spec = &pod["spec"];
    assert_eq!(spec["overhead"], json!({"cpu": "10m", "memory": "1Mi"}));
    assert_eq!(
        spec["nodeSelector"],
        json!({"disk": "fast", "runtime": "special"})
    );
    assert_eq!(spec["tolerations"], json!([toleration]));
    let pod = create("b", json!({"runtimeClassName": "plain"})).expect("pod");
    assert!(pod["spec"]["overhead"].is_null() && pod["spec"]["nodeSelector"].is_null());
    for spec in [
        json!({"runtimeClassName": "missing"}),
        json!({"overhead": {"cpu": "1"}}),
        json!({"runtimeClassName": "plain", "overhead": {"cpu": "1"}}),
        json!({"runtimeClassName": "special", "overhead": {"cpu": "10m"}}),
        json!({"runtimeClassName": "special", "nodeSelector": {"runtime": "other"}}),
    ] {
        assert_eq!(create("c", spec).expect_err("refused").code, 403);
    }
}

#[test]
fn profiles_of_containers_are_checked() {
    let fixture = Fixture::new();
    let local = |path: &str| json!({"type": "Localhost", "localhostProfile": path});
    let create = |name: &str, key: &str, profile: Value| {
        let mut pod = pod(name);
        pod["spec"]["containers"][0]["securityContext"] = json!({key: profile});
        fixture.try_create(&pods("default"), pod)
    };
    let field = |key: &str, field: &str| format!("spec.containers[0].securityContext.{key}{field}");
    for (key, profile, wrong) in [
        ("seccompProfile", json!({"type": "Other"}), ".type"),
        (
            "seccompProfile",
            json!({"type": "Localhost"}),
            ".localhostProfile",
        ),
        ("seccompProfile", local("../../a"), ".localhostProfile"),
        ("seccompProfile", local("/etc/a"), ".localhostProfile"),
        (
            "appArmorProfile",
            json!({"type": "RuntimeDefault", "localhostProfile": "a"}),
            ".localhostProfile",
        ),
        ("appArmorProfile", local(" "), ".localhostProfile"),
        ("procMount", json!("Unmasked"), ""),
    ] {
        let error = create("bad", key, profile).expect_err("refusal");
        assert_eq!(fields(&error), [field(key, wrong)]);
    }
    create("one", "seccompProfile", local("a/b.json")).expect("a relative path");
    create("two", "appArmorProfile", local("kubelik-web")).expect("a name");
}

#[test]
fn ephemeral_containers_can_only_be_added() {
    let fixture = Fixture::new();
    let scope = pods("default");
    let debug = |name: &str| json!({"name": name, "image": "busybox"});
    let with = |containers: Value| json!({"spec": {"ephemeralContainers": containers}});
    let mut early = pod("early");
    early["spec"]["ephemeralContainers"] = json!([debug("a")]);
    let error = fixture.try_create(&scope, early).expect_err("too early");
    assert_eq!(fields(&error), ["spec.ephemeralContainers"]);

    fixture.create(&scope, pod("web"));
    let patch = |part: Part, patch: &Value| {
        let kind = PatchType::Strategic;
        let validation = FieldValidation::Strict;
        fixture
            .registry
            .patch(&scope, "web", part, kind, patch, validation)
            .map(|written| written.object)
    };
    let part = Part::EphemeralContainers;
    let changed = patch(part, &with(json!([debug("a")]))).expect("add");
    let added = &changed["spec"]["ephemeralContainers"][0];
    assert_eq!(added["imagePullPolicy"], "Always");
    assert_eq!(changed["metadata"]["generation"], 2);
    // Only these containers can change here, and nowhere else.
    let other = json!({"metadata": {"labels": {"a": "b"}}, "spec": {"hostNetwork": true}});
    let same = patch(part, &other).expect("ignored");
    assert_eq!(same, changed);
    assert!(patch(Part::Main, &with(json!([debug("b")]))).is_err());
    let changed = patch(part, &with(json!([debug("b")]))).expect("add");
    let list = changed["spec"]["ephemeralContainers"].as_array();
    assert_eq!(list.map(Vec::len), Some(2));

    let main = changed["spec"]["containers"][0]["name"].clone();
    let mut wrong = vec![
        json!({"name": "a", "image": "other"}),
        json!({"name": main, "image": "busybox"}),
    ];
    for (key, value) in [
        ("targetContainerName", json!("missing")),
        ("ports", json!([{"containerPort": 80}])),
        ("resources", json!({"limits": {"cpu": "1"}})),
    ] {
        let mut container = debug("c");
        container[key] = value;
        wrong.push(container);
    }
    for container in wrong {
        let error = patch(part, &with(json!([container]))).expect_err("invalid");
        assert_eq!(error.code, 422, "{container}");
    }
    let mut empty = changed.clone();
    empty["spec"]["ephemeralContainers"] = json!([]);
    let validation = FieldValidation::Strict;
    let removed = fixture
        .registry
        .update(&scope, "web", part, &empty, validation);
    assert_eq!(removed.expect_err("removed").code, 422);
}

#[test]
fn containers_are_resized_through_their_subresource() {
    let fixture = Fixture::new();
    let scope = pods("default");
    let mut web = pod("web");
    web["spec"]["containers"][0]["resources"] = json!({"requests": {"cpu": "100m"}});
    web["spec"]["containers"][0]["resizePolicy"] =
        json!([{"resourceName": "memory", "restartPolicy": "RestartContainer"}]);
    let created = fixture.create(&scope, web);
    assert_eq!(created["metadata"]["generation"], 1);
    let patch = |part: Part, patch: &Value| {
        let kind = PatchType::Strategic;
        let validation = FieldValidation::Strict;
        fixture
            .registry
            .patch(&scope, "web", part, kind, patch, validation)
            .map(|written| written.object)
    };
    let resources = |resources: Value| json!({"spec": {"containers": [{"name": "main", "resources": resources}]}});
    let grown = json!({"requests": {"cpu": "200m"}, "limits": {"cpu": "500m", "memory": "1Gi"}});
    assert!(patch(Part::Main, &resources(grown.clone())).is_err());
    let resized = patch(Part::Resize, &resources(grown)).expect("resize");
    let container = &resized["spec"]["containers"][0];
    assert_eq!(container["resources"]["limits"]["cpu"], "500m");
    // Limits without requests mean the same requests.
    assert_eq!(container["resources"]["requests"]["memory"], "1Gi");
    assert_eq!(resized["metadata"]["generation"], 2);

    // Nothing else changes here.
    let other = json!({"metadata": {"labels": {"a": "b"}}, "spec": {"hostNetwork": true}});
    assert_eq!(patch(Part::Resize, &other).expect("ignored"), resized);
    let causes = |patch_body: Value| {
        let error = patch(Part::Resize, &patch_body).expect_err("refused");
        assert_eq!(error.code, 422, "{patch_body}");
        fields(&error)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let removed = json!({"limits": {"cpu": null}});
    assert_eq!(
        causes(resources(removed)),
        ["spec.containers[0].resources.limits"]
    );
    let disk = json!({"limits": {"cpu": "500m", "memory": "1Gi", "ephemeral-storage": "1Gi"}});
    assert_eq!(causes(resources(disk)), ["spec"]);
    // Equal requests and limits would make the Pod Guaranteed.
    let guaranteed = json!({"requests": {"cpu": "500m"}});
    assert_eq!(causes(resources(guaranteed)), ["spec"]);
    let policy = json!({"spec": {"containers": [{"name": "main", "resizePolicy": []}]}});
    assert_eq!(causes(policy), ["spec"]);
    let renamed = json!({"spec": {"containers": [{"$patch": "replace"}, {"name": "other", "image": "nginx:1"}]}});
    assert!(causes(renamed).contains(&"spec.containers[0].name".to_owned()));
}

#[test]
fn upstream_resizes_are_accepted() {
    let fixture = Fixture::new();
    let scope = pods("default");
    let container = |name: &str, resources: Value| {
        json!({"name": name, "image": "busybox:1", "command": ["/bin/sh"], "args": ["-c", "sleep 1d"],
               "resources": resources,
               "securityContext": {"allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]},
                                   "runAsNonRoot": true, "runAsUser": 1000, "seccompProfile": {"type": "RuntimeDefault"}}})
    };
    let web = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "web"},
        "spec": {"os": {"name": "linux"}, "restartPolicy": "OnFailure", "terminationGracePeriodSeconds": 0,
                 "containers": [container("c1", json!({"requests": {"cpu": "100m"}})),
                                container("c2", json!({"requests": {"memory": "100Mi"}}))]}});
    fixture.create(&scope, web);
    let patch = json!({"spec": {"$setElementOrder/containers": [{"name": "c1"}, {"name": "c2"}],
        "containers": [{"name": "c1", "resources": {"limits": {"cpu": "300m"}, "requests": {"cpu": "200m"}}},
                       {"name": "c2", "resources": {"limits": {"memory": "200Mi"}, "requests": {"memory": "50Mi"}}}]}});
    let result = fixture.registry.patch(
        &scope,
        "web",
        Part::Resize,
        PatchType::Strategic,
        &patch,
        FieldValidation::Strict,
    );
    let old = fixture.registry.get(&scope, "web").expect("get");
    if let Err(error) = &result {
        panic!("{error:?}\n{}", old["spec"]);
    }
    let mut replaced = result.expect("resize").object;
    replaced["spec"]["containers"][0]["resources"] =
        json!({"requests": {"cpu": "250m"}, "limits": {"cpu": "300m"}});
    fixture
        .registry
        .update(
            &scope,
            "web",
            Part::Resize,
            &replaced,
            FieldValidation::Strict,
        )
        .expect("replace");
}

#[test]
fn resize_policies_are_checked() {
    let fixture = Fixture::new();
    let scope = pods("default");
    let with = |policy: Value, restart: &str| {
        let mut web = pod("web");
        web["spec"]["restartPolicy"] = restart.into();
        web["spec"]["containers"][0]["resizePolicy"] = policy;
        fixture.try_create(&scope, web)
    };
    let error = with(
        json!([{"resourceName": "disk", "restartPolicy": "NotRequired"}]),
        "Always",
    )
    .expect_err("unknown resource");
    assert_eq!(fields(&error), ["spec.containers[0].resizePolicy"]);
    let restart = json!([{"resourceName": "cpu", "restartPolicy": "RestartContainer"}]);
    let error = with(restart.clone(), "Never").expect_err("never restarts");
    assert_eq!(fields(&error), ["spec.containers[0].resizePolicy"]);
    with(restart, "Always").expect("valid");
}

#[test]
fn pod_templates_get_defaults_and_are_checked() {
    let fixture = Fixture::new();
    let templates = Scope {
        resource: Resource::find("", "podtemplates").expect("resource"),
        namespace: Some("default".to_owned()),
    };
    let spec = pod("a")["spec"].clone();
    let template = json!({"metadata": {"labels": {"app": "web"}}, "spec": spec});
    let created = fixture.create(
        &templates,
        json!({"metadata": {"name": "web"}, "template": template}),
    );
    assert_eq!(created["template"]["spec"]["restartPolicy"], "Always");
    let error = fixture
        .try_create(
            &templates,
            json!({"metadata": {"name": "empty"}, "template": {"spec": {"containers": []}}}),
        )
        .expect_err("invalid");
    assert_eq!(fields(&error), ["template.spec.containers"]);
}

#[test]
fn priority_classes_are_checked_and_applied() {
    let fixture = Fixture::new();
    let classes = Scope {
        resource: Resource::find("scheduling.k8s.io", "priorityclasses").expect("resource"),
        namespace: None,
    };
    assert!(fixture.exists(&classes, "system-node-critical"));
    let class = |name: &str, value: i64| json!({"metadata": {"name": name}, "value": value});
    for (name, value, field) in [
        ("system-mine", 5, "metadata.name"),
        ("large", 1_000_000_001, "value"),
    ] {
        let error = fixture
            .try_create(&classes, class(name, value))
            .expect_err("invalid");
        assert_eq!(fields(&error), [field]);
    }
    fixture.create(&classes, class("high", 1000));
    let error = fixture
        .merge(&classes, "high", &json!({"value": 5}))
        .expect_err("immutable");
    assert_eq!(fields(&error), ["value"]);

    let create = |name: &str, spec: Value| {
        let mut pod = pod(name);
        for (key, value) in spec.as_object().expect("object") {
            pod["spec"][key] = value.clone();
        }
        fixture.try_create(&pods("default"), pod)
    };
    let pod = create("a", json!({})).expect("pod");
    assert_eq!(pod["spec"]["priority"], 0);
    assert_eq!(pod["spec"]["preemptionPolicy"], "PreemptLowerPriority");
    let pod = create("b", json!({"priorityClassName": "high"})).expect("pod");
    assert_eq!(pod["spec"]["priority"], 1000);
    for spec in [
        json!({"priorityClassName": "missing"}),
        json!({"priority": 7}),
        json!({"priorityClassName": "high", "priority": 7}),
    ] {
        assert_eq!(create("c", spec).expect_err("refused").code, 403);
    }
    let mut default = class("normal", 100);
    default["globalDefault"] = true.into();
    fixture.create(&classes, default);
    let pod = create("d", json!({})).expect("pod");
    assert_eq!(pod["spec"]["priority"], 100);
    assert_eq!(pod["spec"]["priorityClassName"], "normal");

    // The class of a Pod in a template only counts when the Pod is created.
    let deployments = Scope {
        resource: Resource::find("apps", "deployments").expect("resource"),
        namespace: Some("default".to_owned()),
    };
    let created = fixture.create(&deployments, deployment("web"));
    assert!(created["spec"]["template"]["spec"]["priority"].is_null());
}

#[test]
fn limit_ranges_complete_and_check_pods() {
    let fixture = Fixture::new();
    let ranges = scope("limitranges", Some("default"));
    let range = |limit: Value| json!({"metadata": {"name": "small"}, "spec": {"limits": [limit]}});
    let error = fixture
        .try_create(
            &ranges,
            range(
                json!({"type": "Pod", "min": {"cpu": "2"}, "max": {"cpu": "1"},
                "default": {"cpu": "1"}}),
            ),
        )
        .expect_err("invalid");
    assert_eq!(
        fields(&error),
        [
            "spec.limits[0].default[cpu]",
            "spec.limits[0].min[cpu]",
            "spec.limits[0].min[cpu]"
        ]
    );
    let range = fixture.create(
        &ranges,
        range(json!({
            "type": "Container",
            "min": {"cpu": "100m"},
            "max": {"cpu": "1", "memory": "1Gi"},
            "defaultRequest": {"cpu": "200m"},
            "maxLimitRequestRatio": {"cpu": 5},
        })),
    );
    // The maximum is also the default.
    assert_eq!(range["spec"]["limits"][0]["default"]["memory"], "1Gi");

    let created = fixture.create(&pods("default"), pod("defaults"));
    let resources = &created["spec"]["containers"][0]["resources"];
    let expected = json!({
        "limits": {"cpu": "1", "memory": "1Gi"},
        "requests": {"cpu": "200m", "memory": "1Gi"},
    });
    assert_eq!(resources, &expected);

    let create = |resources: Value| {
        let mut pod = pod("web");
        pod["spec"]["containers"][0]["resources"] = resources;
        fixture.try_create(&pods("default"), pod)
    };
    // A limit is also a request, and takes precedence over defaults.
    let created = create(json!({"limits": {"cpu": "500m"}})).expect("create");
    let resources = &created["spec"]["containers"][0]["resources"];
    assert_eq!(resources["requests"]["cpu"], "500m");
    for (resources, message) in [
        (
            json!({"requests": {"cpu": "50m"}, "limits": {"cpu": "200m"}}),
            "minimum cpu usage per Container is 100m, but request is 50m",
        ),
        (
            json!({"limits": {"memory": "2Gi"}}),
            "maximum memory usage per Container is 1Gi, but limit is 2Gi",
        ),
        (
            json!({"requests": {"cpu": "100m"}}),
            "cpu max limit to request ratio per Container is 5, but provided ratio is 10.000000",
        ),
    ] {
        let error = create(resources).expect_err("not allowed");
        assert_eq!(error.code, 403);
        assert!(error.message.ends_with(message), "{}", error.message);
    }
}

#[test]
fn resizes_stay_within_quotas_and_limit_ranges() {
    let fixture = Fixture::new();
    let quotas = scope("resourcequotas", Some("default"));
    let quota = json!({"metadata": {"name": "cpu"}, "spec": {"hard": {"requests.cpu": "1"}}});
    fixture.create(&quotas, quota);
    let ranges = scope("limitranges", Some("default"));
    let range = json!({"metadata": {"name": "memory"}, "spec": {"limits": [
        {"type": "Container", "max": {"memory": "1Gi"}},
    ]}});
    fixture.create(&ranges, range);
    let mut web = pod("web");
    web["spec"]["containers"][0]["resources"] = json!({"requests": {"cpu": "100m"}});
    fixture.create(&pods("default"), web);
    let resize = |resources: Value| {
        let patch = json!({"spec": {"containers": [{"name": "main", "resources": resources}]}});
        let (kind, validation) = (PatchType::Strategic, FieldValidation::Strict);
        let scope = pods("default");
        fixture
            .registry
            .patch(&scope, "web", Part::Resize, kind, &patch, validation)
    };
    let error = resize(json!({"requests": {"cpu": "2"}})).expect_err("over the quota");
    assert_eq!(error.code, 403, "{}", error.message);
    let error = resize(json!({"limits": {"memory": "2Gi"}})).expect_err("over the range");
    assert_eq!(error.code, 403, "{}", error.message);
    resize(json!({"requests": {"cpu": "900m"}})).expect("within both");
}

#[test]
fn quotas_limit_what_a_namespace_uses() {
    let fixture = Fixture::new();
    let quotas = scope("resourcequotas", Some("default"));
    let quota = |name: &str, spec: Value| json!({"metadata": {"name": name}, "spec": spec});
    let hard = json!({"requests.cpu": "1", "pods": "2", "count/configmaps": "1",
        "services.nodeports": 1});
    fixture.create(&quotas, quota("all", json!({"hard": hard})));
    // This one is only about other Pods.
    let hard = json!({"hard": {"pods": "0"}, "scopes": ["Terminating"]});
    fixture.create(&quotas, quota("jobs", hard));

    let create = |name: &str, cpu: Value| {
        let mut pod = pod(name);
        pod["spec"]["containers"][0]["resources"] = json!({"requests": cpu});
        fixture.try_create(&pods("default"), pod)
    };
    let refused = |result: Result<Value, ApiError>, message: &str| {
        let error = result.expect_err("refused");
        assert_eq!(error.code, 403);
        assert!(error.message.ends_with(message), "{}", error.message);
    };
    refused(
        create("web", json!({})),
        "failed quota: all: must specify requests.cpu for: main",
    );
    create("first", json!({"cpu": "600m"})).expect("create");
    refused(
        create("web", json!({"cpu": "500m"})),
        "exceeded quota: all, requested: requests.cpu=500m, used: requests.cpu=600m, limited: \
         requests.cpu=1",
    );
    create("second", json!({"cpu": "400m"})).expect("create");
    refused(
        create("third", json!({"cpu": "0"})),
        "requested: pods=1, used: pods=2, limited: pods=2",
    );
    // Finished Pods do not count.
    let done = json!({"status": {"phase": "Succeeded"}});
    let (part, kind) = (Part::Status, PatchType::Merge);
    fixture
        .registry
        .patch(
            &pods("default"),
            "second",
            part,
            kind,
            &done,
            FieldValidation::Ignore,
        )
        .expect("patch");
    create("third", json!({"cpu": "400m"})).expect("create");

    let maps = scope("configmaps", Some("default"));
    let map = |name: &str| json!({"metadata": {"name": name}});
    fixture.create(&maps, map("one"));
    assert_eq!(
        fixture
            .try_create(&maps, map("two"))
            .expect_err("quota")
            .code,
        403
    );
    let other = scope("configmaps", Some("kube-system"));
    fixture.create(&other, map("two"));

    // Changing the type of a Service needs ports.
    let services = scope("services", Some("default"));
    fixture.create(&services, service("one", json!({"type": "NodePort"})));
    fixture.create(&services, service("two", json!({})));
    let change = json!({"spec": {"type": "NodePort"}});
    let error = fixture.merge(&services, "two", &change).expect_err("quota");
    assert_eq!(error.code, 403);
    let change = json!({"metadata": {"labels": {"a": "b"}}});
    fixture
        .merge(&services, "one", &change)
        .expect("unrelated change");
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

fn storage_class(name: &str, is_default: bool) -> Value {
    json!({
        "metadata": {
            "name": name,
            "annotations": {
                "storageclass.kubernetes.io/is-default-class": is_default.to_string(),
            },
        },
        "provisioner": "example.com/disk",
        "allowVolumeExpansion": is_default,
    })
}

#[test]
fn claims_get_the_default_class_and_can_grow() {
    let fixture = Fixture::new();
    let claims = scope("persistentvolumeclaims", Some("default"));
    let classes = scope("storageclasses", None);
    let created = fixture.create(&claims, claim("before", "1Gi"));
    assert_eq!(created["spec"]["storageClassName"], Value::Null);
    assert_eq!(created["spec"]["volumeMode"], "Filesystem");
    assert_eq!(created["status"]["phase"], "Pending");
    assert_eq!(
        created["metadata"]["finalizers"],
        json!(["kubernetes.io/pvc-protection"])
    );
    let class = fixture.create(&classes, storage_class("fast", true));
    assert_eq!(class["reclaimPolicy"], "Delete");
    assert_eq!(class["volumeBindingMode"], "Immediate");
    fixture.create(&classes, storage_class("slow", false));
    let mut none = claim("none", "1Gi");
    none["spec"]["storageClassName"] = "".into();
    let mut slow = claim("slow", "1Gi");
    slow["spec"]["storageClassName"] = "slow".into();
    for (document, expected) in [(claim("a", "1Gi"), "fast"), (none, ""), (slow, "slow")] {
        let created = fixture.create(&claims, document);
        assert_eq!(created["spec"]["storageClassName"], expected);
    }

    let larger = json!({"spec": {"resources": {"requests": {"storage": "2Gi"}}}});
    let error = fixture.merge(&claims, "a", &larger).expect_err("not bound");
    assert_eq!(fields(&error), ["spec.resources.requests.storage"]);
    for name in ["a", "slow"] {
        let status = json!({"phase": "Bound", "capacity": {"storage": "1Gi"}});
        let mut bound = fixture.registry.get(&claims, name).expect("get");
        bound["status"] = status;
        fixture.update(&claims, Part::Status, &bound).expect("bind");
    }
    fixture.merge(&claims, "a", &larger).expect("grow");
    let error = fixture.merge(&claims, "slow", &larger).expect_err("class");
    assert_eq!(error.code, 403);

    let error = fixture
        .merge(&classes, "fast", &json!({"reclaimPolicy": "Retain"}))
        .expect_err("immutable");
    assert_eq!(fields(&error), ["reclaimPolicy"]);
}

#[test]
fn storage_has_limits() {
    let fixture = Fixture::new();
    let claims = scope("persistentvolumeclaims", Some("default"));
    fixture.create(&scope("storageclasses", None), storage_class("fast", true));
    let limit = json!({
        "type": "PersistentVolumeClaim",
        "min": {"storage": "1Gi"},
        "max": {"storage": "5Gi"},
    });
    fixture.create(
        &scope("limitranges", Some("default")),
        json!({"metadata": {"name": "sizes"}, "spec": {"limits": [limit]}}),
    );
    for (size, word) in [("1Mi", "minimum"), ("6Gi", "maximum")] {
        let error = fixture.try_create(&claims, claim("a", size));
        let error = error.expect_err("limit");
        let expected = format!("{word} storage usage per PersistentVolumeClaim is");
        assert!(error.message.contains(&expected), "{}", error.message);
        assert!(error.message.ends_with(&format!("but request is {size}")));
    }

    let hard = json!({
        "requests.storage": "6Gi",
        "fast.storageclass.storage.k8s.io/requests.storage": "4Gi",
        "slow.storageclass.storage.k8s.io/persistentvolumeclaims": "0",
    });
    fixture.create(
        &scope("resourcequotas", Some("default")),
        json!({"metadata": {"name": "all"}, "spec": {"hard": hard}}),
    );
    fixture.create(&claims, claim("a", "3Gi"));
    let try_class = |class: &str, size: &str| {
        let mut claim = claim("b", size);
        claim["spec"]["storageClassName"] = class.into();
        let error = fixture.try_create(&claims, claim);
        error.expect_err("quota").message
    };
    assert!(try_class("fast", "2Gi").contains("limited: fast.storageclass"));
    assert!(try_class("other", "4Gi").contains("limited: requests.storage=6Gi"));
    assert!(try_class("slow", "1Gi").contains("persistentvolumeclaims=0"));

    // Growing counts as well.
    let mut bound = fixture.registry.get(&claims, "a").expect("get");
    bound["status"] = json!({"phase": "Bound", "capacity": {"storage": "3Gi"}});
    fixture.update(&claims, Part::Status, &bound).expect("bind");
    let grow = |size: &str| {
        let patch = json!({"spec": {"resources": {"requests": {"storage": size}}}});
        fixture.merge(&claims, "a", &patch)
    };
    assert_eq!(grow("5Gi").expect_err("quota").code, 403);
    grow("4Gi").expect("grow");
}

#[test]
fn storage_has_tables() {
    let fixture = Fixture::new();
    let classes = scope("storageclasses", None);
    let claims = scope("persistentvolumeclaims", Some("default"));
    let volumes = scope("persistentvolumes", None);
    let cells = |scope: &Scope, object: Value| {
        let table = table(scope.resource, &[object], Value::Null, RowObject::Nothing);
        let columns = table["columnDefinitions"]
            .as_array()
            .expect("columns")
            .len();
        let mut cells = table["rows"][0]["cells"].as_array().expect("cells").clone();
        assert_eq!(cells.len(), columns);
        cells.retain(|cell| cell != "0s");
        Value::from(cells)
    };
    let class = fixture.create(&classes, storage_class("fast", true));
    assert_eq!(
        cells(&classes, class),
        json!([
            "fast (default)",
            "example.com/disk",
            "Delete",
            "Immediate",
            true
        ])
    );
    let mut claim = fixture.create(&claims, claim("a", "1Gi"));
    claim["spec"]["volumeName"] = "b".into();
    claim["metadata"]["annotations"]["kubelik.dev/used"] = "12Mi".into();
    claim["status"] = json!({
        "phase": "Bound",
        "accessModes": ["ReadWriteOnce", "ReadOnlyMany"],
        "capacity": {"storage": "2Gi"},
    });
    assert_eq!(
        cells(&claims, claim),
        json!([
            "a",
            "Bound",
            "b",
            "2Gi",
            "RWO,ROX",
            "fast",
            "<unset>",
            "Filesystem",
            "12Mi"
        ])
    );
    let volume = fixture.create(
        &volumes,
        json!({"metadata": {"name": "b"}, "spec": {
            "accessModes": ["ReadWriteOncePod"],
            "capacity": {"storage": "2Gi"},
            "claimRef": {"namespace": "default", "name": "a"},
            "hostPath": {"path": "/data"},
        }}),
    );
    assert_eq!(volume["spec"]["persistentVolumeReclaimPolicy"], "Retain");
    let expected = json!([
        "b",
        "2Gi",
        "RWOP",
        "Retain",
        "Pending",
        "default/a",
        "",
        "<unset>",
        "",
        "Filesystem"
    ]);
    assert_eq!(cells(&volumes, volume), expected);
}

#[test]
fn documents_that_nobody_could_read_are_refused() {
    let fixture = Fixture::new();
    let maps = scope("configmaps", Some("default"));
    fixture.create(&maps, json!({"metadata": {"name": "a"}}));
    let nested = (0..60).fold(json!(1), |value, _| json!([value]));
    let patch = json!([
        {"op": "add", "path": "/x", "value": nested},
        {"op": "replace", "path": format!("/x{}", "/0".repeat(60)), "value": nested},
    ]);
    let (part, kind) = (Part::Main, PatchType::Json);
    let result = fixture
        .registry
        .patch(&maps, "a", part, kind, &patch, FieldValidation::Ignore);
    assert_eq!(result.err().map(|error| error.code), Some(422));
    let store = fixture.registry.store();
    let key = ResourceKey::new("", "configmaps", "default", "b");
    let deep = (0..101).fold(json!(1), |value, _| json!([value]));
    for value in [json!("x".repeat(4 << 20)), deep] {
        assert!(store.create(&key, value).is_err());
    }
}

#[test]
fn an_endless_grace_period_is_possible() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["spec"]["terminationGracePeriodSeconds"] = i64::MAX.into();
    document["spec"]["nodeName"] = "node-1".into();
    fixture.create(&pods("default"), document);
    for options in [DeleteOptions::default(), grace(i64::MAX - 1), grace(1)] {
        fixture
            .registry
            .delete(&pods("default"), "web", &options)
            .expect("delete");
    }
}

#[test]
fn scheduling_gates_can_only_be_removed() {
    let fixture = Fixture::new();
    let mut document = pod("web");
    document["spec"]["schedulingGates"] = json!([{"name": "a.io/x"}, {"name": "a.io/y"}]);
    document["spec"]["nodeSelector"] = json!({"a": "1"});
    let mut current = fixture.create(&pods("default"), document);
    let mut added = current.clone();
    added["spec"]["schedulingGates"] = json!([{"name": "a.io/x"}, {"name": "a.io/z"}]);
    assert!(
        fixture
            .update(&pods("default"), Part::Main, &added)
            .is_err()
    );
    current["spec"]["nodeSelector"] = json!({"a": "1", "b": "2"});
    current["spec"]["schedulingGates"] = json!([{"name": "a.io/y"}]);
    let mut current = fixture
        .update(&pods("default"), Part::Main, &current)
        .expect("remove one");
    current["spec"]["schedulingGates"] = json!([]);
    let mut current = fixture
        .update(&pods("default"), Part::Main, &current)
        .expect("remove all");
    current["spec"]["nodeSelector"] = json!({"a": "1", "b": "2", "c": "3"});
    assert!(
        fixture
            .update(&pods("default"), Part::Main, &current)
            .is_err()
    );
}

/// Applies as another manager.
struct Applier<'a> {
    fixture: &'a Fixture,
    manager: &'a str,
}

impl Applier<'_> {
    fn apply(&self, scope: &Scope, config: &Value, force: bool) -> Result<Value, ApiError> {
        self.apply_part(scope, Part::Main, config, force)
    }

    fn apply_part(
        &self,
        scope: &Scope,
        part: Part,
        config: &Value,
        force: bool,
    ) -> Result<Value, ApiError> {
        let name = config["metadata"]["name"].as_str().expect("name");
        let kind = PatchType::Apply { force };
        let registry = self.fixture.registry.for_manager(self.manager);
        registry
            .patch(scope, name, part, kind, config, FieldValidation::Strict)
            .map(|written| written.object)
    }
}

/// The names of managers with the fields that they own.
fn owners(object: &Value) -> Value {
    let entries = object["metadata"]["managedFields"].as_array();
    let entries = entries.into_iter().flatten().map(|entry| {
        let name = format!(
            "{} {}{}",
            entry["manager"].as_str().expect("manager"),
            entry["operation"].as_str().expect("operation"),
            entry["subresource"]
                .as_str()
                .map(|name| format!(" {name}"))
                .unwrap_or_default(),
        );
        (name, entry["fieldsV1"].clone())
    });
    entries.collect::<serde_json::Map<_, _>>().into()
}

fn workload(replicas: Option<i64>, containers: &Value) -> Value {
    let mut result = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web"},
        "spec": {
            "selector": {"matchLabels": {"app": "web"}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": containers},
            },
        },
    });
    if let Some(replicas) = replicas {
        result["spec"]["replicas"] = replicas.into();
    }
    result
}

#[test]
fn applied_fields_have_owners() {
    let fixture = Fixture::new();
    let scope = scope("deployments", Some("default"));
    let [one, two] = ["one", "two"].map(|manager| Applier {
        fixture: &fixture,
        manager,
    });
    let main = json!({"name": "main", "image": "a", "ports": [{"containerPort": 80}]});
    let config = workload(Some(2), &json!([main]));
    let created = one.apply(&scope, &config, false).expect("create");
    assert_eq!(created["spec"]["revisionHistoryLimit"], 10, "defaults");
    let container = json!({
        ".": {},
        "f:name": {},
        "f:image": {},
        "f:ports": {"k:{\"containerPort\":80,\"protocol\":\"TCP\"}": {
            ".": {},
            "f:containerPort": {},
        }},
    });
    let fields = json!({"f:spec": {
        "f:replicas": {},
        "f:selector": {},
        "f:template": {
            "f:metadata": {"f:labels": {"f:app": {}}},
            "f:spec": {"f:containers": {"k:{\"name\":\"main\"}": container}},
        },
    }});
    assert_eq!(owners(&created), json!({"one Apply": fields}));

    // Nothing is written if nothing changes, also with a template of a client.
    let mut template = config.clone();
    template["metadata"]["creationTimestamp"] = Value::Null;
    template["spec"]["selector"] = config["spec"]["selector"].clone();
    let again = one.apply(&scope, &template, false).expect("again");
    assert_eq!(again, created);

    // Another value is a conflict, and the same value has two owners.
    let error = two
        .apply(&scope, &workload(Some(3), &json!([main])), false)
        .expect_err("conflict");
    assert_eq!((error.code, error.reason), (409, "Conflict"));
    assert_eq!(
        error.message,
        "Apply failed with 1 conflict: conflict with \"one\": .spec.replicas"
    );
    let causes = &error.details.expect("details")["causes"];
    assert_eq!(causes[0]["reason"], "FieldManagerConflict");
    assert_eq!(causes[0]["field"], ".spec.replicas");
    let shared = two.apply(&scope, &config, false).expect("same values");
    assert_eq!(owners(&shared)["two Apply"], fields);

    // One can stop to manage a field without a change, because the other one still wants it.
    let less = workload(None, &json!([main]));
    let shared = one.apply(&scope, &less, false).expect("less");
    assert_eq!(shared["spec"]["replicas"], 2);
    let forced = two
        .apply(&scope, &workload(Some(4), &json!([main])), true)
        .expect("no conflict");
    assert_eq!(forced["spec"]["replicas"], 4);
    // Nobody wants the field after this. It gets its default again.
    let last = two.apply(&scope, &less, false).expect("last");
    assert_eq!(last["spec"]["replicas"], 1);
}

#[test]
fn appliers_and_other_writers_work_together() {
    let fixture = Fixture::new();
    let scope = scope("deployments", Some("default"));
    let helm = Applier {
        fixture: &fixture,
        manager: "helm",
    };
    let main = json!({"name": "main", "image": "a"});
    let config = workload(Some(1), &json!([main]));
    helm.apply(&scope, &config, false).expect("create");

    // Somebody adds a container, and an autoscaler changes the size.
    let change = json!({"spec": {"template": {"spec": {
        "containers": [{"name": "proxy", "image": "b"}],
    }}}});
    let injector = fixture.registry.for_manager("injector");
    let validation = FieldValidation::Strict;
    let kind = PatchType::Strategic;
    injector
        .patch(&scope, "web", Part::Main, kind, &change, validation)
        .expect("add container");
    let status = json!({"status": {"replicas": 1}});
    let kind = PatchType::Merge;
    let object = injector
        .patch(&scope, "web", Part::Status, kind, &status, validation)
        .expect("status")
        .object;
    let owned = owners(&object);
    assert_eq!(
        owned["injector Update status"],
        json!({"f:status": {"f:replicas": {}}})
    );
    let containers = &owned["injector Update"]["f:spec"]["f:template"]["f:spec"]["f:containers"];
    assert_eq!(containers["k:{\"name\":\"proxy\"}"]["f:image"], json!({}));

    // The other container and the status stay, also when a container is removed.
    let two = json!([main, {"name": "second", "image": "c"}]);
    helm.apply(&scope, &workload(Some(1), &two), false)
        .expect("add");
    let object = helm.apply(&scope, &config, false).expect("remove");
    let names: Vec<_> = object["spec"]["template"]["spec"]["containers"]
        .as_array()
        .expect("containers")
        .iter()
        .map(|container| container["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"main") && names.contains(&"proxy"));
    assert_eq!(object["status"]["replicas"], 1);

    let scaled = json!({"spec": {"replicas": 5}});
    injector
        .patch(&scope, "web", Part::Main, kind, &scaled, validation)
        .expect("scale");
    let error = helm.apply(&scope, &config, false).expect_err("conflict");
    assert!(
        error
            .message
            .contains("conflict with \"injector\" using apps/v1: .spec.replicas"),
        "{}",
        error.message
    );
    // Without the field there is no conflict, and the size stays.
    let config = workload(None, &json!([main]));
    let object = helm.apply(&scope, &config, false).expect("apply");
    assert_eq!(object["spec"]["replicas"], 5);
}

#[test]
fn client_side_applies_continue_on_the_server() {
    const LAST: &str = "kubectl.kubernetes.io/last-applied-configuration";
    let fixture = Fixture::new();
    let scope = scope("configmaps", Some("default"));
    let map = |data: Value| json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "a"}, "data": data});
    let mut first = map(json!({"a": "1", "b": "1"}));
    first["metadata"]["annotations"] = json!({LAST: first.to_string()});
    let client = fixture.registry.for_manager("kubectl-client-side-apply");
    client
        .create(&scope, first, FieldValidation::Strict)
        .expect("create");
    let other = Applier {
        fixture: &fixture,
        manager: "other",
    };
    let new = map(json!({"a": "2"}));
    assert_eq!(other.apply(&scope, &new, false).expect_err("a").code, 409);
    let kubectl = Applier {
        fixture: &fixture,
        manager: "kubectl",
    };
    let applied = kubectl.apply(&scope, &new, false).expect("take over");
    assert_eq!(applied["data"], json!({"a": "2", "b": "1"}));
    let last = applied["metadata"]["annotations"][LAST]
        .as_str()
        .expect("annotation");
    let last: Value = serde_json::from_str(last).expect("JSON");
    assert_eq!(last["data"], new["data"]);

    // Somebody else changed it since.
    fixture
        .merge(&scope, "a", &json!({"data": {"a": "3"}}))
        .expect("patch");
    assert_eq!(kubectl.apply(&scope, &new, false).expect_err("a").code, 409);
}

#[test]
fn wrong_applies_are_refused() {
    let fixture = Fixture::new();
    let maps = scope("configmaps", Some("default"));
    let applier = Applier {
        fixture: &fixture,
        manager: "test",
    };
    let deployments = scope("deployments", Some("default"));
    let container = json!({"name": "a", "image": "a"});
    let twice = workload(None, &json!([container, container]));
    let error = applier
        .apply(&deployments, &twice, false)
        .expect_err("twice");
    assert_eq!(error.code, 400);
    assert!(error.message.contains("duplicate"), "{}", error.message);

    let map = |metadata: Value| json!({"metadata": metadata});
    let refused = |metadata: Value, code: u16| {
        let error = applier.apply(&maps, &map(metadata), false);
        assert_eq!(error.expect_err("refused").code, code);
    };
    refused(json!({"name": "a", "uid": "b"}), 409);
    refused(json!({"name": "a", "managedFields": []}), 400);
    let part = applier.apply_part(&maps, Part::Status, &map(json!({"name": "a"})), false);
    assert_eq!(part.expect_err("does not exist").code, 404);

    applier
        .apply(&maps, &map(json!({"name": "a"})), false)
        .expect("create");
    refused(json!({"name": "a", "resourceVersion": "1"}), 409);
}

#[test]
fn owners_can_be_removed_but_not_damaged() {
    let fixture = Fixture::new();
    let maps = scope("configmaps", Some("default"));
    let map = json!({"metadata": {"name": "a"}, "data": {"a": "1"}});
    let mut map = fixture.create(&maps, map);
    let managed = map["metadata"]["managedFields"].clone();
    assert_eq!(
        owners(&map)["kubelik Update"],
        json!({"f:data": {".": {}, "f:a": {}}})
    );
    for wrong in [Value::Null, json!("text"), json!([{"manager": "a"}])] {
        map["metadata"]["managedFields"] = wrong;
        let Ok(updated) = fixture.update(&maps, Part::Main, &map) else {
            continue;
        };
        assert_eq!(updated["metadata"]["managedFields"], managed);
    }
    map["metadata"]["managedFields"] = json!([]);
    let updated = fixture.update(&maps, Part::Main, &map).expect("reset");
    assert!(updated["metadata"].get("managedFields").is_none());
    // Nothing is tracked until somebody applies.
    let change = json!({"data": {"a": "2"}});
    let updated = fixture.merge(&maps, "a", &change).expect("patch");
    assert!(updated["metadata"].get("managedFields").is_none());
    let applier = Applier {
        fixture: &fixture,
        manager: "test",
    };
    let config = json!({"metadata": {"name": "a"}, "data": {"b": "1"}});
    let applied = applier.apply(&maps, &config, false).expect("apply");
    assert_eq!(
        owners(&applied),
        json!({
            "before-first-apply Update": {"f:data": {".": {}, "f:a": {}}},
            "test Apply": {"f:data": {"f:b": {}}},
        })
    );
}

#[test]
fn many_writers_share_an_entry() {
    let fixture = Fixture::new();
    let maps = scope("configmaps", Some("default"));
    let map = json!({"metadata": {"name": "a"}, "data": {"key": "1"}});
    let mut object = fixture.create(&maps, map);
    for number in 0..15 {
        let registry = fixture.registry.for_manager(&format!("writer-{number}"));
        let change = json!({"data": {format!("key-{number}"): "1"}});
        let (kind, validation) = (PatchType::Merge, FieldValidation::Strict);
        object = registry
            .patch(&maps, "a", Part::Main, kind, &change, validation)
            .expect("patch")
            .object;
    }
    let owned = owners(&object);
    let owned = owned.as_object().expect("owners");
    assert_eq!(owned.len(), 10);
    assert!(owned.contains_key("ancient-changes Update"));
}

#[test]
fn helm_charts_are_checked() {
    let fixture = Fixture::new();
    let scope = scope("helmcharts", Some("default"));
    let chart = json!({
        "apiVersion": "helm.kubelik.dev/v1",
        "kind": "HelmChart",
        "metadata": {"name": "web"},
        "spec": {
            "chart": "web",
            "repository": "https://charts.example.com",
            "values": {"replicas": 2, "any": {"thing": [1, null]}},
        },
    });
    let mut created = fixture.create(&scope, chart.clone());
    let spec = &created["spec"];
    assert_eq!(spec["targetNamespace"], "default");
    assert_eq!(spec["timeoutSeconds"], 300);
    assert_eq!(spec["values"], chart["spec"]["values"]);
    let row = table(
        scope.resource,
        std::slice::from_ref(&created),
        Value::Null,
        RowObject::Nothing,
    );
    assert_eq!(row["rows"][0]["cells"][1], "web");

    created["spec"]["targetNamespace"] = "other".into();
    let error = fixture.update(&scope, Part::Main, &created);
    assert_eq!(error.expect_err("immutable").code, 422);
    let mut wrong = chart;
    wrong["metadata"]["name"] = "a".repeat(54).into();
    wrong["spec"]["unknown"] = 1.into();
    assert_eq!(
        fixture
            .try_create(&scope, wrong.clone())
            .expect_err("field")
            .code,
        400
    );
    wrong["spec"]
        .as_object_mut()
        .expect("spec")
        .remove("unknown");
    assert_eq!(
        fixture.try_create(&scope, wrong).expect_err("name").code,
        422
    );
}

#[test]
fn autoscalers_keep_their_metrics_in_the_older_version() {
    let fixture = Fixture::new();
    let types = fixture.registry.types();
    let found = types.find("autoscaling", "v1", "horizontalpodautoscalers");
    let older = Scope {
        resource: found.expect("autoscaling/v1"),
        namespace: Some("default".to_owned()),
    };
    let newer = scope("horizontalpodautoscalers", Some("default"));
    let target = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"});
    let autoscaler = json!({
        "apiVersion": "autoscaling/v1",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "web"},
        "spec": {"scaleTargetRef": target, "maxReplicas": 0},
    });
    let error = fixture.try_create(&older, autoscaler.clone());
    assert_eq!(
        fields(&error.expect_err("no replicas")),
        ["spec.maxReplicas"]
    );

    let mut autoscaler = autoscaler;
    autoscaler["spec"]["maxReplicas"] = 4.into();
    autoscaler["spec"]["targetCPUUtilizationPercentage"] = 50.into();
    let created = fixture.create(&older, autoscaler);
    assert_eq!(created["apiVersion"], "autoscaling/v1");
    assert_eq!(created["spec"]["minReplicas"], 1);
    assert_eq!(created["spec"]["targetCPUUtilizationPercentage"], 50);
    let stored = fixture.registry.get(&newer, "web").expect("get");
    let cpu = &stored["spec"]["metrics"][0]["resource"];
    assert_eq!(cpu["target"]["averageUtilization"], 50);

    let pods = json!({
        "type": "Pods",
        "pods": {
            "metric": {"name": "requests"},
            "target": {"type": "AverageValue", "averageValue": "10"},
        },
    });
    let metrics = json!([stored["spec"]["metrics"][0], pods]);
    let patch = json!({"spec": {"metrics": metrics}});
    fixture.merge(&newer, "web", &patch).expect("add a metric");
    let mut shown = fixture.registry.get(&older, "web").expect("get");
    let annotation = &shown["metadata"]["annotations"]["autoscaling.alpha.kubernetes.io/metrics"];
    assert!(
        annotation.as_str().expect("metrics").contains("requests"),
        "{shown}"
    );

    // Clients of the older version send the annotations back, and lose nothing.
    shown["spec"]["maxReplicas"] = 6.into();
    let updated = fixture.update(&older, Part::Main, &shown).expect("update");
    assert_eq!(updated["metadata"]["generation"], 3);
    let stored = fixture.registry.get(&newer, "web").expect("get");
    assert_eq!(stored["spec"]["maxReplicas"], 6);
    assert_eq!(stored["spec"]["metrics"].as_array().map(Vec::len), Some(2));
    assert!(stored["metadata"]["annotations"].is_null(), "{stored}");
    assert_eq!(fixture.names(&older, "", ""), ["web"]);
    // Owners in both versions stay.
    let managed = stored["metadata"]["managedFields"]
        .as_array()
        .expect("managed");
    let mut versions: Vec<_> = managed.iter().map(|entry| &entry["apiVersion"]).collect();
    versions.sort_by_key(|version| version.as_str());
    versions.dedup();
    assert_eq!(
        versions,
        ["autoscaling/v1", "autoscaling/v2"],
        "{managed:?}"
    );
}

#[test]
fn each_part_of_an_older_autoscaler_stays_with_its_subresource() {
    let fixture = Fixture::new();
    let types = fixture.registry.types();
    let older = Scope {
        resource: types
            .find("autoscaling", "v1", "horizontalpodautoscalers")
            .expect("autoscaling/v1"),
        namespace: Some("default".to_owned()),
    };
    let newer = scope("horizontalpodautoscalers", Some("default"));
    let pods = json!({
        "type": "Pods",
        "pods": {
            "metric": {"name": "requests"},
            "target": {"type": "AverageValue", "averageValue": "10"},
        },
    });
    let condition = json!({"type": "AbleToScale", "status": "True", "reason": "Ready"});
    let created = fixture.create(
        &newer,
        json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {
                "name": "web",
                // Only conversions write these.
                "annotations": {"autoscaling.alpha.kubernetes.io/conditions": "[]"},
            },
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
                "maxReplicas": 4,
                "metrics": [pods],
            },
        }),
    );
    assert!(created["metadata"]["annotations"].is_null(), "{created}");
    let mut status = created.clone();
    status["status"] =
        json!({"currentReplicas": 1, "desiredReplicas": 1, "conditions": [condition]});
    fixture
        .update(&newer, Part::Status, &status)
        .expect("status");
    let stored = fixture.registry.get(&newer, "web").expect("get");
    assert_eq!(
        stored["status"]["conditions"],
        json!([condition]),
        "{stored}"
    );

    // A status without the annotations of the spec.
    let mut shown = fixture.registry.get(&older, "web").expect("get");
    let mut only_status = shown.clone();
    only_status["metadata"]["annotations"] = json!({});
    only_status["status"]["desiredReplicas"] = 2.into();
    fixture
        .update(&older, Part::Status, &only_status)
        .expect("status");
    let stored = fixture.registry.get(&newer, "web").expect("get");
    assert_eq!(stored["spec"]["metrics"], json!([pods]));
    assert_eq!(stored["status"]["desiredReplicas"], 2);
    // The status is what the request says, as upstream.
    assert!(stored["status"]["conditions"].is_null(), "{stored}");
    let mut status = stored;
    status["status"]["conditions"] = json!([condition]);
    fixture
        .update(&newer, Part::Status, &status)
        .expect("status");
    let stored = fixture.registry.get(&newer, "web").expect("get");

    // A replacement without the annotations of the status.
    shown["metadata"]["annotations"] = json!({
        "autoscaling.alpha.kubernetes.io/metrics": "[]",
        "autoscaling.alpha.kubernetes.io/conditions": "[]",
    });
    shown["metadata"]["resourceVersion"] = stored["metadata"]["resourceVersion"].clone();
    shown["spec"]["maxReplicas"] = 5.into();
    fixture.update(&older, Part::Main, &shown).expect("update");
    let stored = fixture.registry.get(&newer, "web").expect("get");
    assert_eq!(stored["status"]["conditions"], json!([condition]));
    assert_eq!(stored["spec"]["maxReplicas"], 5);
    assert_eq!(stored["spec"]["metrics"][0]["resource"]["name"], "cpu");
}

#[test]
fn an_apply_can_move_to_the_newer_version_of_autoscalers() {
    let fixture = Fixture::new();
    let types = fixture.registry.types();
    let older = Scope {
        resource: types
            .find("autoscaling", "v1", "horizontalpodautoscalers")
            .expect("autoscaling/v1"),
        namespace: Some("default".to_owned()),
    };
    let newer = scope("horizontalpodautoscalers", Some("default"));
    let registry = fixture.registry.for_manager("kubectl");
    let apply = |scope: &Scope, document: &Value| {
        let (kind, validation) = (PatchType::Apply { force: false }, FieldValidation::Strict);
        let result = registry.patch(scope, "web", Part::Main, kind, document, validation);
        result.map(|written| written.object)
    };
    let target = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"});
    let first = json!({
        "apiVersion": "autoscaling/v1",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "web"},
        "spec": {"scaleTargetRef": target, "maxReplicas": 3},
    });
    apply(&older, &first).expect("apply");
    let second = json!({
        "apiVersion": "autoscaling/v2",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "web"},
        "spec": {"scaleTargetRef": target, "maxReplicas": 6},
    });
    let applied = apply(&newer, &second).expect("apply in the newer version");
    assert_eq!(applied["spec"]["maxReplicas"], 6);
    let managed = applied["metadata"]["managedFields"]
        .as_array()
        .expect("managed");
    let applies: Vec<_> = managed
        .iter()
        .filter(|entry| entry["operation"] == "Apply")
        .map(|entry| &entry["apiVersion"])
        .collect();
    assert_eq!(applies, ["autoscaling/v2"], "{managed:?}");
}
