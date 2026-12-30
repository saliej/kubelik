//! Random objects and changes.

use serde_json::{Map, Value, json};

use super::document::name;
use super::schema::{self, Container, Presence};
use super::selector::parse_selector;
use super::*;
use crate::controllers;
use crate::fuzz::{Random, repeat};

/// Words that fields accept, so that more objects are valid.
const WORDS: [&str; 24] = [
    "Always",
    "Never",
    "OnFailure",
    "TCP",
    "UDP",
    "ClusterIP",
    "NodePort",
    "LoadBalancer",
    "ReadWriteOnce",
    "Delete",
    "Retain",
    "Exists",
    "In",
    "NoSchedule",
    "RollingUpdate",
    "Recreate",
    "Forbid",
    "Utilization",
    "Resource",
    "cpu",
    "memory",
    "Pod",
    "ConfigMap",
    "v1",
];

fn random_scalar(random: &mut Random, kind: &str) -> Value {
    if random.one_in(60) {
        return random.value(1);
    }
    match kind {
        "string" => match random.below(6) {
            0 => random.text().into(),
            1 | 2 => (*random.pick(&WORDS)).into(),
            _ => (*random.pick(&["a", "web", "x"])).into(),
        },
        "int" => random.number().into(),
        "bool" => random.one_in(2).into(),
        "bytes" => "YQ==".into(),
        "quantity" => (*random.pick(&["1", "100m", "1Gi", "-1", "0.5", "1e3"])).into(),
        "intorstring" => match random.below(3) {
            0 => random.number().into(),
            1 => "50%".into(),
            _ => "http".into(),
        },
        "duration" => (*random.pick(&["1s", "5m", "-1h"])).into(),
        "time" => {
            let times = [
                "2026-01-01T00:00:00Z",
                "0001-01-01T00:00:00Z",
                "9999-12-30T21:59:59Z",
            ];
            (*random.pick(&times)).into()
        }
        "microtime" => "2026-01-01T00:00:00.000001Z".into(),
        "float" => json!(1.5),
        _ => random.value(2),
    }
}

/// An object with some of the fields of its type.
fn random_message(random: &mut Random, message: &str, depth: usize) -> Map<String, Value> {
    let mut object = Map::new();
    for field in schema::fields(message).unwrap_or_default() {
        if field.presence == Presence::Inline {
            object.extend(random_message(random, field.kind, depth));
            continue;
        }
        let is_important = [
            "name",
            "containers",
            "selector",
            "template",
            "image",
            "spec",
        ]
        .contains(&field.name)
            || field.presence == Presence::Always;
        if depth == 0 || random.one_in(if is_important { 12 } else { 100 }) == is_important {
            continue;
        }
        let one = |random: &mut Random| match schema::fields(field.kind) {
            Some(_) => random_message(random, field.kind, depth - 1).into(),
            None => random_scalar(random, field.kind),
        };
        let value = match field.container {
            Container::One => one(random),
            Container::List => (0..=random.below(2)).map(|_| one(random)).collect(),
            Container::Map => json!({(random.text()): one(random), "app": one(random)}),
            Container::MapOfLists => json!({"a": [one(random)]}),
        };
        object.insert(field.name.to_owned(), value);
    }
    object
}

/// A valid object, with parts that controllers look at. `Null` if random ones are often valid.
fn sample(resource: &Resource) -> Value {
    let pod = json!({
        "containers": [{
            "name": "main",
            "image": "web:1",
            "command": ["sh", "-c", "$(A)"],
            "ports": [{"name": "http", "containerPort": 80, "hostPort": 8080}],
            "env": [{"name": "A", "value": "1"}],
            "resources": {"requests": {"cpu": "100m", "memory": "1Mi"}, "limits": {"cpu": "1"}},
            "readinessProbe": {"httpGet": {"path": "/", "port": "http"}},
            "securityContext": {"runAsUser": 1, "capabilities": {"drop": ["ALL"]}},
            "volumeMounts": [{"name": "data", "mountPath": "/data"}],
        }],
        "volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": "web"}}],
        "tolerations": [{"key": "a", "operator": "Exists", "effect": "NoSchedule"}],
        "nodeSelector": {},
        "affinity": {"podAntiAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": [{
            "labelSelector": {"matchLabels": {"app": "b"}}, "topologyKey": "kubernetes.io/hostname",
        }]}},
        "topologySpreadConstraints": [{
            "maxSkew": 1,
            "topologyKey": "kubernetes.io/hostname",
            "whenUnsatisfiable": "ScheduleAnyway",
            "labelSelector": {"matchLabels": {"app": "a"}},
        }],
    });
    let labels = json!({"labels": {"app": "a"}});
    let selector = json!({"matchLabels": {"app": "a"}});
    let template = json!({"metadata": labels, "spec": pod});
    let mut once = template.clone();
    once["spec"]["restartPolicy"] = "Never".into();
    let role = json!({"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": "a"});
    let subjects = json!([{"kind": "ServiceAccount", "name": "web", "namespace": "default"}]);
    let policies = json!({"resourceRules": [{
        "operations": ["CREATE", "UPDATE"],
        "apiGroups": [""],
        "apiVersions": ["v1"],
        "resources": ["configmaps"],
    }]});
    let spec = match resource.kind {
        "Pod" => pod,
        "Deployment" => json!({
            "replicas": 2,
            "selector": selector,
            "template": template,
            "strategy": {"rollingUpdate": {"maxSurge": "25%", "maxUnavailable": 1}},
        }),
        "ReplicaSet" => json!({"replicas": 2, "selector": selector, "template": template}),
        "DaemonSet" => json!({"selector": selector, "template": template}),
        "ReplicationController" => {
            json!({"replicas": 2, "selector": {"app": "a"}, "template": template})
        }
        "StatefulSet" => json!({
            "replicas": 2,
            "serviceName": "web",
            "selector": selector,
            "template": template,
            "volumeClaimTemplates": [{"metadata": {"name": "data"}, "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": {"requests": {"storage": "1Gi"}},
            }}],
        }),
        "Job" => json!({
            "completions": 3,
            "parallelism": 2,
            "backoffLimit": 1,
            "completionMode": "Indexed",
            "activeDeadlineSeconds": 1000,
            "ttlSecondsAfterFinished": 100,
            "template": once,
        }),
        "CronJob" => json!({
            "schedule": "*/5 * * * *",
            "timeZone": "Africa/Johannesburg",
            "startingDeadlineSeconds": 100,
            "jobTemplate": {"spec": {"template": once}},
        }),
        "Service" => json!({
            "type": "LoadBalancer",
            "selector": {"app": "a"},
            "ports": [{"name": "http", "port": 80, "targetPort": "http"}],
        }),
        "Ingress" => json!({"rules": [{"host": "a.example.org", "http": {"paths": [{
            "path": "/",
            "pathType": "Prefix",
            "backend": {"service": {"name": "web", "port": {"number": 80}}},
        }]}}]}),
        "PersistentVolumeClaim" => json!({
            "accessModes": ["ReadWriteOnce"],
            "resources": {"requests": {"storage": "1Gi"}},
        }),
        "PersistentVolume" => json!({
            "capacity": {"storage": "1Gi"},
            "accessModes": ["ReadWriteOnce"],
            "hostPath": {"path": "/data"},
            "claimRef": {"namespace": "default", "name": "web"},
        }),
        "HorizontalPodAutoscaler" => json!({
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
            "minReplicas": 1,
            "maxReplicas": 5,
            "metrics": [{"type": "Resource", "resource": {
                "name": "cpu", "target": {"type": "Utilization", "averageUtilization": 50},
            }}],
        }),
        "PodDisruptionBudget" => json!({"minAvailable": "50%", "selector": selector}),
        "LimitRange" => json!({"limits": [{
            "type": "Container",
            "default": {"cpu": "1"},
            "max": {"cpu": "2"},
        }]}),
        "HelmChart" => json!({"chart": "https://example.org/a.tgz", "values": {"a": 1}}),
        "MutatingAdmissionPolicy" => json!({
            "matchConstraints": policies,
            "reinvocationPolicy": "Never",
            "mutations": [{"patchType": "ApplyConfiguration", "applyConfiguration": {
                "expression": "Object{metadata: Object.metadata{labels: {'x': 'y'}}}",
            }}],
        }),
        "ValidatingAdmissionPolicy" => json!({
            "matchConstraints": policies,
            "validations": [{"expression": "object.metadata.name != 'x'"}],
        }),
        "MutatingAdmissionPolicyBinding" => json!({"policyName": "a"}),
        "ValidatingAdmissionPolicyBinding" => {
            json!({"policyName": "a", "validationActions": ["Deny"]})
        }
        "ClusterRoleBinding" | "RoleBinding" => {
            return json!({"roleRef": role, "subjects": subjects});
        }
        "ClusterRole" | "Role" => {
            return json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]});
        }
        "EndpointSlice" => {
            return json!({
                "addressType": "IPv4",
                "endpoints": [{"addresses": ["10.42.0.9"], "conditions": {"ready": true}}],
                "ports": [{"name": "http", "port": 80, "protocol": "TCP"}],
            });
        }
        _ => return Value::Null,
    };
    json!({"spec": spec})
}

fn random_object(random: &mut Random, resource: &Resource) -> Value {
    let message = schema::message_name(resource.group, resource.version(), resource.kind);
    let mut object = match sample(resource) {
        Value::Object(sample) if !random.one_in(4) => sample,
        _ => random_message(random, &message, 7),
    };
    let metadata = json!({
        "name": random.pick(&["a", "web", "x"]),
        "labels": {"app": "a"},
    });
    object.insert("metadata".to_owned(), metadata);
    let mut object = Value::Object(object);
    if random.one_in(4) {
        object["metadata"]["ownerReferences"] = json!([{
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "name": "web",
            "uid": random.text(),
        }]);
    }
    if random.one_in(2) {
        let mut changed = object.clone();
        random.change(&mut changed);
        // Requests with anything else never get here.
        if changed.is_object() {
            object = changed;
        }
    }
    object
}

fn scope(resource: &'static Resource) -> Scope {
    Scope {
        resource,
        namespace: resource.namespaced.then(|| "default".to_owned()),
    }
}

/// Errors of the server itself are never the fault of a client.
fn accept<T>(result: Result<T, ApiError>, input: &Value) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            assert!(error.code < 500, "{error:?} for {input}");
            None
        }
    }
}

fn random_patch(random: &mut Random, resource: &Resource, object: &Value) -> (PatchType, Value) {
    let mut changed = object.clone();
    random.change(&mut changed);
    let message = schema::message_name(resource.group, resource.version(), resource.kind);
    if random.one_in(2)
        && let Some(status) = schema::find(&message, "status")
    {
        let status = random_message(random, status.kind, 5);
        return (PatchType::Merge, json!({"status": status}));
    }
    match random.below(4) {
        0 => {
            let operation = random.pick(&["add", "remove", "replace", "move", "copy", "test"]);
            let paths = [
                "/metadata/labels/app",
                "/spec",
                "/spec/template/spec/containers/0",
                "/spec/template/spec/containers/-",
                "/metadata/name",
                "",
            ];
            let step = json!({
                "op": operation,
                "path": random.pick(&paths),
                "from": random.pick(&paths),
                "value": random.value(2),
            });
            (PatchType::Json, json!([step]))
        }
        1 => (PatchType::Merge, changed),
        2 => (PatchType::Strategic, changed),
        _ => {
            if changed.is_object() {
                changed["apiVersion"] = resource.api_version().into();
                changed["kind"] = resource.kind.into();
            }
            let force = random.one_in(2);
            (PatchType::Apply { force }, changed)
        }
    }
}

#[test]
fn random_objects_do_no_harm() {
    repeat(10, |random| {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let validations = [FieldValidation::Ignore, FieldValidation::Warn];
        for _ in 0..150 {
            let resource = *random.pick(&RESOURCES);
            let scope = scope(resource);
            let input = random_object(random, resource);
            let validation = *random.pick(&validations);
            let created = registry.create(&scope, input.clone(), validation);
            let Some(created) = accept(created, &input) else {
                continue;
            };
            let object = created.object;
            table(
                resource,
                std::slice::from_ref(&object),
                json!({}),
                RowObject::Full,
            );
            let name = name(&object).to_owned();
            for _ in 0..3 {
                let (kind, patch) = random_patch(random, resource, &object);
                let part = *random.pick(&[Part::Main, Part::Status]);
                let result = registry.patch(&scope, &name, part, kind, &patch, validation);
                accept(result, &patch);
            }
            if random.one_in(5) {
                let options = DeleteOptions {
                    grace_period_seconds: Some(random.number()),
                    ..DeleteOptions::default()
                };
                accept(registry.delete(&scope, &name, &options), &Value::Null);
            }
        }
        controllers::fuzz::run(&registry);
    });
}

#[test]
fn small_texts_never_panic() {
    let samples = [
        "a in (b, c), !d, e != f",
        "metadata.name=a,status.phase!=Running",
        "{range .items[*]}{.metadata.name}{end}",
        ".spec.items[?(@.name=='x')].value",
        "*/15 0-6,8 1 jan-dec mon",
        "TZ=Africa/Johannesburg 0 0 * * *",
        "https://user@example.org:443/path?query#x",
        "https://[::1]:8443/a",
        "^[a-z](b|c)*\\p{L}{2,3}$",
        "2026-01-02T03:04:05.678+02:00",
        "1500m",
    ];
    repeat(4000, |random| {
        let sample = *random.pick(&samples);
        let text = random.damage(sample);
        let _ = parse_selector(&text);
        let _ = Filter::parse(&PODS, &text, &text);
        let _ = json_path::JsonPath::parse(&text);
        if let Ok(schedule) = cron::Schedule::parse(&text) {
            let start = Instant::now();
            let _ = schedule.next(1_772_323_199, &jiff::tz::TimeZone::UTC);
            assert!(start.elapsed().as_secs() < 2, "{text}");
        }
        let _ = registration::parse_url(&text);
        let _ = regular::compile(&text);
        let _ = document::parse_timestamp(&text);
    });
}

#[test]
fn random_schemas_do_no_harm() {
    let schema = json!({
        "type": "object",
        "required": ["spec"],
        "properties": {"spec": {
            "type": "object",
            "properties": {
                "size": {"type": "integer", "default": 1, "minimum": 1, "multipleOf": 2},
                "name": {"type": "string", "pattern": "^a+$", "maxLength": 9, "format": "date"},
                "parts": {
                    "type": "array",
                    "x-kubernetes-list-type": "map",
                    "x-kubernetes-list-map-keys": ["name"],
                    "items": {
                        "type": "object",
                        "required": ["name"],
                        "properties": {"name": {"type": "string"}, "on": {"type": "boolean"}},
                    },
                },
                "extra": {"type": "object", "additionalProperties": {"type": "string"}},
                "any": {"x-kubernetes-int-or-string": true},
            },
            "x-kubernetes-validations": [{"rule": "self.size > 0", "message": "too small"}],
        }},
    });
    let sample = json!({"metadata": {"name": "a"}, "spec": {
        "size": 2, "name": "aaa", "parts": [{"name": "x", "on": true}], "extra": {"a": "b"},
        "any": "1",
    }});
    let dir = tempfile::tempdir().expect("create temp directory");
    let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
    let registry = Registry::new(store).expect("create registry");
    let definitions = scope(&CUSTOM_RESOURCE_DEFINITIONS);
    let ignore = FieldValidation::Ignore;
    repeat(400, |random| {
        let mut schema = schema.clone();
        random.change(&mut schema);
        let definition = json!({"metadata": {"name": "boats.example.org"}, "spec": {
            "group": "example.org",
            "scope": "Namespaced",
            "names": {"plural": "boats", "kind": "Boat"},
            "versions": [{
                "name": "v1",
                "served": true,
                "storage": true,
                "schema": {"openAPIV3Schema": schema},
            }],
        }});
        let created = registry.create(&definitions, definition.clone(), ignore);
        if accept(created, &definition).is_none() {
            return;
        }
        let types = registry.types();
        let boats = types.find("example.org", "v1", "boats").expect("type");
        for _ in 0..5 {
            let mut object = sample.clone();
            random.change(&mut object);
            if !object.is_object() {
                continue;
            }
            let created = registry.create(&scope(boats), object.clone(), ignore);
            if let Some(created) = accept(created, &object) {
                let name = name(&created.object).to_owned();
                let (kind, patch) = random_patch(random, boats, &created.object);
                if kind != PatchType::Strategic {
                    let patched =
                        registry.patch(&scope(boats), &name, Part::Main, kind, &patch, ignore);
                    accept(patched, &patch);
                }
                let options = DeleteOptions::default();
                accept(
                    registry.delete(&scope(boats), &name, &options),
                    &Value::Null,
                );
            }
        }
        let options = DeleteOptions::default();
        let deleted = registry.delete(&definitions, "boats.example.org", &options);
        deleted.expect("delete");
        let types = registry.types();
        assert!(types.find("example.org", "v1", "boats").is_none());
    });
}
