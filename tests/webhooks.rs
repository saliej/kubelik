//! Webhooks that decide about requests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use kubelik::api::{
    ApiError, CONFIG_MAPS, CUSTOM_RESOURCE_DEFINITIONS, Caller, DEPLOYMENTS, DeleteOptions,
    FieldValidation, Filter, MUTATING_WEBHOOKS, NAMESPACES, PODS, Part, PatchType, Registry,
    Resource, SERVICES, Scope, VALIDATING_WEBHOOKS,
};
use kubelik::datastore::Store;
use serde_json::{Value, json};

type Answer = dyn Fn(&Registry, &Value) -> Result<Value, String> + Send + Sync;

/// Answers questions with a function, and remembers them.
struct Fake {
    answer: Box<Answer>,
    questions: Arc<Mutex<Vec<Value>>>,
}

impl Caller for Fake {
    fn call(
        &self,
        registry: &Registry,
        _: &Value,
        question: &Value,
        _: Duration,
    ) -> Result<Value, String> {
        self.questions.lock().expect("lock").push(question.clone());
        let mut response = (self.answer)(registry, &question["request"])?;
        response["uid"] = question["request"]["uid"].clone();
        if let Some(patch) = response.get_mut("patch") {
            *patch = STANDARD.encode(patch.to_string()).into();
            response["patchType"] = "JSONPatch".into();
        }
        Ok(json!({
            "apiVersion": question["apiVersion"],
            "kind": "AdmissionReview",
            "response": response,
        }))
    }
}

struct Fixture {
    registry: Arc<Registry>,
    questions: Arc<Mutex<Vec<Value>>>,
    _dir: tempfile::TempDir,
}

fn scope(resource: &'static Resource) -> Scope {
    Scope {
        resource,
        namespace: resource.namespaced.then(|| "default".to_owned()),
    }
}

impl Fixture {
    fn new(
        answer: impl Fn(&Registry, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Arc::new(Registry::new(store).expect("create registry"));
        let questions = Arc::<Mutex<Vec<Value>>>::default();
        registry.set_caller(Arc::new(Fake {
            answer: Box::new(answer),
            questions: questions.clone(),
        }));
        Self {
            registry,
            questions,
            _dir: dir,
        }
    }

    fn create(&self, resource: &'static Resource, document: Value) -> Result<Value, ApiError> {
        let validation = FieldValidation::Strict;
        let written = self.registry.create(&scope(resource), document, validation);
        written.map(|written| written.object)
    }

    fn patch(
        &self,
        resource: &'static Resource,
        name: &str,
        part: Part,
        patch: &Value,
    ) -> Result<Value, ApiError> {
        let validation = FieldValidation::Strict;
        let kind = PatchType::Merge;
        self.registry
            .patch(&scope(resource), name, part, kind, patch, validation)
            .map(|written| written.object)
    }

    /// Create a configuration with these webhooks.
    fn configure(&self, resource: &'static Resource, name: &str, hooks: &[Value]) {
        let hooks: Vec<_> = hooks
            .iter()
            .enumerate()
            .map(|(index, hook)| {
                let mut complete = json!({
                    "name": format!("hook{index}.{name}.example.org"),
                    "sideEffects": "None",
                    "admissionReviewVersions": ["v1"],
                    "clientConfig": {"url": "https://example.org"},
                    "rules": [rule(&["CREATE", "UPDATE"], "configmaps")],
                });
                for (key, value) in hook.as_object().expect("object") {
                    complete[key] = value.clone();
                }
                complete
            })
            .collect();
        let document = json!({"metadata": {"name": name}, "webhooks": hooks});
        self.create(resource, document).expect("configuration");
    }

    fn questions(&self) -> Vec<Value> {
        std::mem::take(&mut self.questions.lock().expect("lock"))
    }
}

#[test]
fn webhooks_cannot_prevent_the_start() {
    let fixture = Fixture::new(|_, _| Err("nobody answers".to_owned()));
    let all = [json!({"rules": [rule(&["*"], "*")]})];
    fixture.configure(&VALIDATING_WEBHOOKS, "strict", &all);
    let Fixture {
        registry,
        _dir: dir,
        ..
    } = fixture;
    drop(registry);
    let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
    let registry = Registry::new(store).expect("start again");
    // It still counts for everything else.
    let result = registry.create(&scope(&CONFIG_MAPS), map("a"), FieldValidation::Strict);
    assert_eq!(result.expect_err("refused").code, 500);
}

fn rule(operations: &[&str], resource: &str) -> Value {
    json!({
        "operations": operations,
        "apiGroups": ["*"],
        "apiVersions": ["*"],
        "resources": [resource],
    })
}

fn map(name: &str) -> Value {
    json!({"metadata": {"name": name}, "data": {}})
}

fn allow() -> Result<Value, String> {
    Ok(json!({"allowed": true}))
}

#[test]
fn webhooks_refuse_requests() {
    let fixture = Fixture::new(|_, request| {
        let is_wanted = request["object"]["data"]["a"] != "bad"
            && request["oldObject"]["data"]["keep"].is_null();
        let status = json!({"message": "not this one", "code": 403, "reason": "Forbidden"});
        Ok(json!({"allowed": is_wanted, "status": status, "warnings": ["careful"]}))
    });
    let all = [json!({"rules": [rule(&["*"], "configmaps")]})];
    fixture.configure(&VALIDATING_WEBHOOKS, "a", &all);
    let bad = json!({"metadata": {"name": "a"}, "data": {"a": "bad"}});
    let error = fixture.create(&CONFIG_MAPS, bad).expect_err("denied");
    assert_eq!((error.code, error.reason), (403, "Forbidden"));
    assert_eq!(
        error.message,
        "admission webhook \"hook0.a.example.org\" denied the request: not this one"
    );
    let question = &fixture.questions()[0]["request"];
    assert_eq!(question["operation"], "CREATE");
    assert_eq!(question["resource"]["resource"], "configmaps");
    assert_eq!(question["kind"]["kind"], "ConfigMap");
    assert_eq!(question["namespace"], "default");
    assert_eq!(question["object"]["kind"], "ConfigMap");
    assert_eq!(question["oldObject"], Value::Null);
    assert_eq!(question["options"]["kind"], "CreateOptions");
    assert_eq!(question["dryRun"], false);

    let written = fixture
        .registry
        .create(&scope(&CONFIG_MAPS), map("a"), FieldValidation::Strict);
    assert_eq!(written.expect("create").warnings, ["careful"]);
    let change = json!({"data": {"a": "bad"}});
    let refused = fixture.patch(&CONFIG_MAPS, "a", Part::Main, &change);
    assert_eq!(refused.expect_err("denied").code, 403);
    let change = json!({"data": {"keep": "yes"}});
    let changed = fixture.patch(&CONFIG_MAPS, "a", Part::Main, &change);
    changed.expect("change");
    fixture.questions();

    let options = DeleteOptions::default();
    let delete = || {
        fixture
            .registry
            .delete(&scope(&CONFIG_MAPS), "a", &options)
            .map(drop)
    };
    assert_eq!(delete().expect_err("denied").code, 403);
    let question = &fixture.questions()[0]["request"];
    assert_eq!(question["operation"], "DELETE");
    assert_eq!(question["object"], Value::Null);
    assert_eq!(question["oldObject"]["data"]["keep"], "yes");

    // Webhooks have no say about their own configuration.
    let configurations = scope(&VALIDATING_WEBHOOKS);
    let removed = fixture.registry.delete(&configurations, "a", &options);
    removed.expect("remove the configuration");
    assert_eq!(fixture.questions(), Vec::<Value>::new());
    delete().expect("nobody refuses");
}

#[test]
fn webhooks_change_objects() {
    let fixture = Fixture::new(|_, request| {
        let data = &request["object"]["data"];
        let patch = if data["first"].is_null() {
            json!([{"op": "add", "path": "/data/first", "value": "1"}])
        } else if data["second"].is_null() {
            json!([{"op": "add", "path": "/data/second", "value": "2"}])
        } else {
            return Ok(json!({"allowed": true}));
        };
        Ok(json!({"allowed": true, "patch": patch}))
    });
    let repeated = json!({"reinvocationPolicy": "IfNeeded"});
    fixture.configure(&MUTATING_WEBHOOKS, "a", &[repeated, json!({})]);
    let created = fixture.create(&CONFIG_MAPS, map("a")).expect("create");
    assert_eq!(created["data"], json!({"first": "1", "second": "2"}));
    // The first one is asked again, because the second one changed something.
    let questions = fixture.questions();
    assert_eq!(questions.len(), 3);
    assert_eq!(questions[2]["request"]["object"]["data"]["second"], "2");
    // What webhooks add belongs to nobody.
    let managed = created["metadata"]["managedFields"].to_string();
    assert!(!managed.contains("f:first"), "{managed}");

    let change = json!({"data": {"first": null}});
    let changed = fixture.patch(&CONFIG_MAPS, "a", Part::Main, &change);
    assert_eq!(changed.expect("change")["data"]["first"], "1");
    let missing = fixture.patch(&CONFIG_MAPS, "b", Part::Main, &change);
    assert_eq!(missing.expect_err("missing").code, 404);
}

#[test]
fn changed_objects_are_checked() {
    let fixture = Fixture::new(|_, request| {
        let patch = match request["object"]["metadata"]["name"].as_str() {
            Some("image") => {
                json!([{"op": "replace", "path": "/spec/containers/0/image", "value": "b"}])
            }
            Some("container") => json!([{
                "op": "add",
                "path": "/spec/containers/-",
                "value": {"name": "other", "image": "c"},
            }]),
            Some("wrong") => json!([{"op": "remove", "path": "/spec/containers"}]),
            _ => json!([{"op": "replace", "path": "/metadata/namespace", "value": "other"}]),
        };
        Ok(json!({"allowed": true, "patch": patch}))
    });
    let hook = json!({"rules": [rule(&["CREATE"], "pods")]});
    fixture.configure(&MUTATING_WEBHOOKS, "a", &[hook]);
    let pod = |name: &str| {
        let containers = json!([{"name": "a", "image": "a"}]);
        json!({"metadata": {"name": name}, "spec": {"containers": containers}})
    };
    let created = fixture.create(&PODS, pod("image")).expect("create");
    assert_eq!(created["spec"]["containers"][0]["image"], "b");
    let created = fixture.create(&PODS, pod("container")).expect("create");
    // Defaults also apply to what webhooks add.
    let added = &created["spec"]["containers"][1];
    assert_eq!(added["terminationMessagePath"], "/dev/termination-log");
    assert_eq!(
        fixture.create(&PODS, pod("wrong")).expect_err("wrong").code,
        422
    );
    assert_eq!(
        fixture.create(&PODS, pod("else")).expect_err("else").code,
        400
    );
}

#[test]
fn failures_can_be_ignored() {
    let fixture = Fixture::new(|_, _| Err("nobody is there".to_owned()));
    let ignored = json!({"failurePolicy": "Ignore"});
    fixture.configure(&VALIDATING_WEBHOOKS, "a", std::slice::from_ref(&ignored));
    fixture.configure(&MUTATING_WEBHOOKS, "a", &[ignored]);
    fixture.create(&CONFIG_MAPS, map("a")).expect("create");
    assert_eq!(fixture.questions().len(), 2);
    fixture.configure(&VALIDATING_WEBHOOKS, "b", &[json!({})]);
    let error = fixture.create(&CONFIG_MAPS, map("b")).expect_err("fails");
    assert_eq!((error.code, error.reason), (500, "InternalError"));
    assert!(
        error.message.contains(
            "failed calling webhook \"hook0.b.example.org\": failed to call webhook: nobody"
        ),
        "{}",
        error.message
    );
    let stored = fixture.registry.get(&scope(&CONFIG_MAPS), "b");
    assert_eq!(stored.expect_err("not stored").code, 404);
}

#[test]
fn webhooks_choose_their_requests() {
    let fixture = Fixture::new(|_, _| allow());
    let label = |value: &str| json!({"matchLabels": {"a": value}});
    let condition = |text: &str| json!([{"name": "a", "expression": text}]);
    fixture.configure(
        &VALIDATING_WEBHOOKS,
        "a",
        &[
            json!({"objectSelector": label("x")}),
            json!({"namespaceSelector": label("x")}),
            json!({"matchConditions": condition(
                "object.metadata.name.startsWith('c') && request.operation == 'CREATE' \
                 && authorizer.requestResource.check('create').allowed()",
            )}),
            json!({"rules": [rule(&["UPDATE"], "configmaps")]}),
            json!({"rules": [rule(&["CREATE"], "configmaps/status")]}),
        ],
    );
    let count = |name: &str, labels: Value| {
        let mut document = map(name);
        document["metadata"]["labels"] = labels;
        fixture.create(&CONFIG_MAPS, document).expect("create");
        fixture.questions().len()
    };
    assert_eq!(count("a", json!({})), 0);
    assert_eq!(count("b", json!({"a": "x"})), 1);
    assert_eq!(count("c", json!({})), 1);
    let labels = json!({"metadata": {"labels": {"a": "x"}}});
    let labeled = fixture.patch(&NAMESPACES, "default", Part::Main, &labels);
    labeled.expect("label the namespace");
    assert_eq!(count("d", json!({})), 1);

    // An expression without a result counts as a failure.
    let hook = json!({"matchConditions": condition("object.data.missing == 'a'")});
    fixture.configure(&VALIDATING_WEBHOOKS, "b", &[hook]);
    let error = fixture
        .create(&CONFIG_MAPS, map("e"))
        .expect_err("no result");
    assert_eq!(error.code, 403);
}

#[test]
fn webhooks_can_use_the_api() {
    let fixture = Fixture::new(|registry, request| {
        let name = request["name"].as_str().unwrap_or("none").to_owned();
        for (resource, spec) in [
            (&CONFIG_MAPS, json!({"data": {}})),
            (&SERVICES, json!({"spec": {"ports": [{"port": 80}]}})),
            (&NAMESPACES, json!({})),
        ] {
            let operation = request["operation"].as_str().unwrap_or_default();
            let mut document = spec;
            document["metadata"] =
                json!({"name": format!("by-{name}-{}", operation.to_lowercase())});
            registry
                .create(&scope(resource), document, FieldValidation::Strict)
                .map_err(|error| error.message)?;
        }
        // The deletion of a namespace waits for everybody who creates objects.
        let namespace = Scope {
            resource: &NAMESPACES,
            namespace: None,
        };
        let operation = request["operation"].as_str().unwrap_or_default();
        let own = format!("by-{name}-{}", operation.to_lowercase());
        registry
            .delete(&namespace, &own, &DeleteOptions::default())
            .map_err(|error| error.message)?;
        allow()
    });
    let only = json!([{"name": "a", "expression": "!object.metadata.name.startsWith('by-')"}]);
    let rules = json!([rule(&["CREATE", "UPDATE"], "services")]);
    let hook = json!({"rules": rules, "matchConditions": only});
    fixture.configure(&VALIDATING_WEBHOOKS, "a", &[hook]);
    let service = json!({"metadata": {"name": "web"}, "spec": {"ports": [{"port": 80}]}});
    let created = fixture.create(&SERVICES, service).expect("create");
    let questions = fixture.questions();
    // Webhooks see the address that the Service really gets.
    let address = &questions[0]["request"]["object"]["spec"]["clusterIP"];
    assert!(address.is_string() && *address == created["spec"]["clusterIP"]);
    let change = json!({"spec": {"type": "NodePort"}});
    let changed = fixture.patch(&SERVICES, "web", Part::Main, &change);
    let port = &changed.expect("change")["spec"]["ports"][0]["nodePort"];
    let seen = &fixture.questions()[0]["request"]["object"]["spec"]["ports"][0]["nodePort"];
    assert!(port.is_u64() && port == seen);
}

#[test]
fn parts_have_their_own_rules() {
    let fixture = Fixture::new(|_, request| {
        let patch = match request["subResource"].as_str() {
            Some("scale") => json!([{"op": "replace", "path": "/spec/replicas", "value": 2}]),
            // Changes outside of the part do not count.
            _ => json!([{"op": "replace", "path": "/spec/replicas", "value": 7}]),
        };
        Ok(json!({"allowed": true, "patch": patch}))
    });
    let template = json!({
        "metadata": {"labels": {"app": "a"}},
        "spec": {"containers": [{"name": "a", "image": "a"}]},
    });
    let deployment = json!({
        "metadata": {"name": "a"},
        "spec": {"selector": {"matchLabels": {"app": "a"}}, "template": template},
    });
    fixture.create(&DEPLOYMENTS, deployment).expect("create");
    fixture.configure(
        &MUTATING_WEBHOOKS,
        "a",
        &[json!({"rules": [rule(&["UPDATE"], "deployments/*")]})],
    );
    let change = json!({"status": {"replicas": 1}});
    let changed = fixture.patch(&DEPLOYMENTS, "a", Part::Status, &change);
    assert_eq!(changed.expect("status")["spec"]["replicas"], 1);
    assert_eq!(fixture.questions()[0]["request"]["subResource"], "status");
    // The rule also contains the object itself.
    let change = json!({"spec": {"paused": true}});
    let changed = fixture.patch(&DEPLOYMENTS, "a", Part::Main, &change);
    assert_eq!(changed.expect("main")["spec"]["replicas"], 7);
    assert!(fixture.questions()[0]["request"]["subResource"].is_null());
}

#[test]
fn dry_runs_are_announced() {
    let fixture = Fixture::new(|_, _| allow());
    fixture.configure(&VALIDATING_WEBHOOKS, "a", &[json!({})]);
    let registry = fixture.registry.dry_run();
    let scope = scope(&CONFIG_MAPS);
    let written = registry.create(&scope, map("a"), FieldValidation::Strict);
    written.expect("create");
    let question = &fixture.questions()[0]["request"];
    assert_eq!(question["dryRun"], true);
    assert_eq!(question["options"]["dryRun"], json!(["All"]));
}

const NAME: &str = "widgets.example.org";

/// A type with two versions. The first one has `size`, and the second one `length`.
fn definition(storage: &str) -> Value {
    let version = |name: &str, field: &str| {
        json!({
            "name": name,
            "served": true,
            "storage": name == storage,
            "schema": {"openAPIV3Schema": {
                "type": "object",
                "properties": {field: {"type": "integer", "maximum": 9}},
            }},
        })
    };
    json!({
        "metadata": {"name": NAME},
        "spec": {
            "group": "example.org",
            "scope": "Namespaced",
            "names": {"plural": "widgets", "kind": "Widget"},
            "versions": [version("v1", "size"), version("v2", "length")],
            "conversion": {"strategy": "Webhook", "webhook": {
                "clientConfig": {"url": "https://example.org"},
                "conversionReviewVersions": ["v1"],
            }},
        },
    })
}

/// Converts between the versions of the type above.
struct Converter(Mutex<Vec<usize>>, Mutex<fn(&mut Value)>);

impl Caller for Converter {
    fn call(
        &self,
        _: &Registry,
        _: &Value,
        question: &Value,
        _: Duration,
    ) -> Result<Value, String> {
        let request = &question["request"];
        let wanted = request["desiredAPIVersion"].as_str().unwrap_or_default();
        let mut objects = request["objects"].as_array().cloned().unwrap_or_default();
        self.0.lock().expect("lock").push(objects.len());
        for object in &mut objects {
            assert_ne!(object["apiVersion"], wanted);
            object["apiVersion"] = wanted.into();
            let (from, to) = match wanted {
                "example.org/v1" => ("length", "size"),
                _ => ("size", "length"),
            };
            let fields = object.as_object_mut().expect("object");
            if let Some(value) = fields.remove(from) {
                fields.insert(to.to_owned(), value);
            }
            (self.1.lock().expect("lock"))(object);
        }
        Ok(json!({
            "apiVersion": question["apiVersion"],
            "kind": question["kind"],
            "response": {
                "uid": request["uid"],
                "result": {"status": "Success"},
                "convertedObjects": objects,
            },
        }))
    }
}

#[test]
fn webhooks_convert_objects() {
    let dir = tempfile::tempdir().expect("create temp directory");
    let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
    let registry = Registry::new(store).expect("create registry");
    let converter = Arc::new(Converter(Mutex::default(), Mutex::new(|_| {})));
    registry.set_caller(converter.clone());
    let definitions = scope(&CUSTOM_RESOURCE_DEFINITIONS);
    let strict = FieldValidation::Strict;
    let created = registry.create(&definitions, definition("v1"), strict);
    created.expect("definition");
    let types = registry.types();
    let widgets = |version: &str| {
        let resource = types.find("example.org", version, "widgets").expect("type");
        scope(resource)
    };
    let (old, new) = (widgets("v1"), widgets("v2"));
    let calls = || std::mem::take(&mut *converter.0.lock().expect("lock"));

    for name in ["a", "b"] {
        let object = json!({"metadata": {"name": name}, "size": 3});
        registry.create(&old, object, strict).expect("create");
    }
    assert_eq!(calls(), Vec::<usize>::new());
    let object = registry.get(&new, "a").expect("get");
    assert_eq!(
        (&object["length"], &object["size"]),
        (&json!(3), &Value::Null)
    );
    assert_eq!(calls(), [1]);
    // One question is enough for a list.
    let (list, _) = registry.list(&new, &Filter::default()).expect("list");
    assert!(list.len() == 2 && list.iter().all(|object| object["length"] == 3));
    assert_eq!(calls(), [2]);

    let object = json!({"metadata": {"name": "c"}, "length": 4});
    let created = registry.create(&new, object, strict).expect("create");
    assert_eq!(created.object["length"], 4);
    assert_eq!(registry.get(&old, "c").expect("get")["size"], 4);
    let patch = |scope: &Scope, patch: Value| {
        let (part, kind) = (Part::Main, PatchType::Merge);
        registry.patch(scope, "c", part, kind, &patch, strict)
    };
    let changed = patch(&new, json!({"length": 5})).expect("change");
    assert_eq!(changed.object["length"], 5);
    assert_eq!(registry.get(&old, "c").expect("get")["size"], 5);
    let error = patch(&new, json!({"length": 10})).expect_err("too large");
    assert_eq!(error.code, 422);

    // Only labels and annotations can change besides the fields.
    *converter.1.lock().expect("lock") = |object| {
        object["metadata"] = json!({
            "name": object["metadata"]["name"],
            "namespace": object["metadata"]["namespace"],
            "uid": object["metadata"]["uid"],
            "labels": {"converted": "yes"},
            "finalizers": ["example.org/other"],
        });
    };
    let object = registry.get(&new, "a").expect("get");
    assert_eq!(object["metadata"]["labels"]["converted"], "yes");
    assert_eq!(object["metadata"]["finalizers"], Value::Null);
    assert!(object["metadata"]["creationTimestamp"].is_string());
    *converter.1.lock().expect("lock") = |object| object["metadata"]["name"] = "z".into();
    let error = registry.get(&new, "a").expect_err("another name");
    assert!(
        error.message.contains("must have the same name"),
        "{error:?}"
    );
    // Nobody needs the webhook to delete a type.
    let options = DeleteOptions::default();
    registry.delete(&new, "a", &options).expect("delete");
    let deleted = registry.delete(&definitions, NAME, &options);
    deleted.expect("delete the definition");
    assert!(registry.get(&definitions, NAME).is_err());
}

#[test]
fn slow_webhooks_do_not_delay_the_server_again() {
    let fixture = Fixture::new(|_, _| {
        std::thread::sleep(Duration::from_millis(1100));
        Err("context deadline exceeded".to_owned())
    });
    fixture.configure(&VALIDATING_WEBHOOKS, "a", &[json!({})]);
    let error = fixture.create(&CONFIG_MAPS, map("a")).expect_err("fails");
    assert!(error.message.contains("deadline"), "{error:?}");
    let error = fixture.create(&CONFIG_MAPS, map("a")).expect_err("fails");
    assert!(error.message.contains("a moment ago"), "{error:?}");
    assert_eq!(fixture.questions().len(), 1);
}
