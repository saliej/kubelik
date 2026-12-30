//! Labels of a namespace that limit its Pods.

use kubelik::api::{
    ApiError, DEPLOYMENTS, FieldValidation, NAMESPACES, PODS, Part, PatchType, Registry, Resource,
    Scope, Written,
};
use kubelik::datastore::Store;
use serde_json::{Value, json};

struct Fixture {
    registry: Registry,
    _dir: tempfile::TempDir,
}

fn scope(resource: &'static Resource) -> Scope {
    Scope {
        resource,
        namespace: resource.namespaced.then(|| "a".to_owned()),
    }
}

impl Fixture {
    /// The namespace has these labels.
    fn new(labels: &Value) -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let fixture = Self {
            registry,
            _dir: dir,
        };
        let namespace = json!({"metadata": {"name": "a", "labels": prefixed(labels)}});
        fixture.create(&NAMESPACES, namespace).expect("create");
        fixture
    }

    fn create(&self, resource: &'static Resource, object: Value) -> Result<Written, ApiError> {
        let validation = FieldValidation::Strict;
        self.registry.create(&scope(resource), object, validation)
    }

    fn patch(
        &self,
        resource: &'static Resource,
        (name, part): (&str, Part),
        patch: &Value,
    ) -> Result<Written, ApiError> {
        let (kind, validation) = (PatchType::Strategic, FieldValidation::Strict);
        self.registry
            .patch(&scope(resource), name, part, kind, patch, validation)
    }

    fn label(&self, labels: &Value) -> Result<Vec<String>, ApiError> {
        let patch = json!({"metadata": {"labels": prefixed(labels)}});
        let written = self.patch(&NAMESPACES, ("a", Part::Main), &patch);
        written.map(|written| written.warnings)
    }
}

fn prefixed(labels: &Value) -> Value {
    let labels = labels.as_object().expect("labels").iter();
    labels
        .map(|(key, value)| (format!("pod-security.kubernetes.io/{key}"), value.clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn pod(name: &str, changes: &Value) -> Value {
    let mut spec = json!({"containers": [{"name": "c", "image": "one"}]});
    for (key, value) in changes.as_object().expect("changes") {
        spec[key] = value.clone();
    }
    json!({"metadata": {"name": name}, "spec": spec})
}

#[test]
fn pods_that_violate_the_policy_are_refused() {
    let fixture = Fixture::new(&json!({"enforce": "baseline", "warn": "restricted"}));
    let error = fixture.create(&PODS, pod("bad", &json!({"hostPID": true})));
    let error = error.expect_err("refusal");
    assert_eq!((error.code, error.reason), (403, "Forbidden"));
    assert_eq!(
        error.message,
        "pods \"bad\" is forbidden: violates PodSecurity \"baseline:latest\": host namespaces \
         (hostPID=true)"
    );
    let written = fixture
        .create(&PODS, pod("good", &json!({})))
        .expect("create");
    let [warning] = &*written.warnings else {
        panic!("{:?}", written.warnings);
    };
    let expected = "would violate PodSecurity \"restricted:latest\": allowPrivilegeEscalation";
    assert!(warning.starts_with(expected), "{warning}");
}

#[test]
fn templates_only_cause_warnings() {
    let fixture = Fixture::new(&json!({"enforce": "baseline"}));
    let deployment = json!({
        "metadata": {"name": "web"},
        "spec": {
            "selector": {"matchLabels": {"app": "web"}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": pod("web", &json!({"hostNetwork": true}))["spec"],
            },
        },
    });
    let written = fixture.create(&DEPLOYMENTS, deployment).expect("create");
    let expected = "would violate PodSecurity \"baseline:latest\": host namespaces \
                    (hostNetwork=true)";
    assert_eq!(written.warnings, [expected]);
    let scale = json!({"spec": {"replicas": 2}});
    let written = fixture.patch(&DEPLOYMENTS, ("web", Part::Scale), &scale);
    assert_eq!(written.expect("scale").warnings, [""; 0]);
}

#[test]
fn only_significant_changes_of_pods_are_checked() {
    let fixture = Fixture::new(&json!({}));
    let created = fixture.create(&PODS, pod("old", &json!({"hostIPC": true})));
    assert_eq!(created.expect("create").warnings, [""; 0]);
    let warnings = fixture
        .label(&json!({"enforce": "baseline"}))
        .expect("label");
    let expected = [
        "existing pods in namespace \"a\" violate the new PodSecurity enforce level \
         \"baseline:latest\"",
        "old: host namespaces",
    ];
    assert_eq!(warnings, expected);

    let change = |part, patch| fixture.patch(&PODS, ("old", part), &patch);
    let label = json!({"metadata": {"labels": {"a": "b"}}});
    change(Part::Main, label).expect("a label is not significant");
    let image = json!({"spec": {"containers": [{"name": "c", "image": "two"}]}});
    let error = change(Part::Main, image).expect_err("a new image");
    assert_eq!(error.code, 403, "{}", error.message);
    let container = json!({"spec": {"ephemeralContainers": [{"name": "debug", "image": "x"}]}});
    let error = change(Part::EphemeralContainers, container).expect_err("a new container");
    assert_eq!(error.code, 403, "{}", error.message);
    let status = json!({"status": {"phase": "Running"}});
    change(Part::Status, status).expect("the status is not significant");
}

#[test]
fn labels_of_namespaces_are_checked() {
    let fixture = Fixture::new(&json!({}));
    let wrong = json!({"enforce": "strict"});
    let namespace = json!({"metadata": {"name": "b", "labels": prefixed(&wrong)}});
    let error = fixture.create(&NAMESPACES, namespace).expect_err("refusal");
    assert_eq!(error.code, 422);
    assert_eq!(
        error.message,
        "Namespace \"b\" is invalid: metadata.labels[pod-security.kubernetes.io/enforce]: Invalid \
         value: \"strict\": must be one of privileged, baseline, restricted"
    );
    assert_eq!(fixture.label(&wrong).expect_err("refusal").code, 422);
    for name in ["one", "three", "two"] {
        fixture
            .create(&PODS, pod(name, &json!({"hostPID": true})))
            .expect("create");
    }
    let warnings = fixture
        .label(&json!({"enforce": "baseline"}))
        .expect("label");
    assert_eq!(warnings[1..], ["one (and 2 other pods): host namespaces"]);
    let relaxed = json!({"enforce": "privileged"});
    assert_eq!(fixture.label(&relaxed).expect("label"), [""; 0]);
}

#[test]
fn another_system_does_not_avoid_the_policy() {
    let fixture = Fixture::new(&json!({"enforce": "restricted"}));
    let container =
        |security: Value| json!([{"name": "c", "image": "one", "securityContext": security}]);
    let windows = |security: Value| {
        json!({
            "os": {"name": "windows"},
            "securityContext": {"runAsNonRoot": true},
            "containers": container(security),
        })
    };
    let security =
        json!({"allowPrivilegeEscalation": true, "capabilities": {"add": ["SYS_ADMIN"]}});
    let error = fixture.create(&PODS, pod("bad", &windows(security)));
    let error = error.expect_err("refusal").message;
    for key in ["allowPrivilegeEscalation", "capabilities"] {
        let text = format!(
            "spec.containers[0].securityContext.{key}: Forbidden: cannot be set for a windows pod"
        );
        assert!(error.contains(&text), "{error}");
    }
    let good = fixture.create(&PODS, pod("good", &windows(json!({}))));
    good.expect("without settings for Linux");
    let mut other = windows(json!({}));
    other["os"]["name"] = "plan9".into();
    let error = fixture.create(&PODS, pod("other", &other));
    assert_eq!(error.expect_err("refusal").code, 422);
}
