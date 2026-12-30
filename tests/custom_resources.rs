//! Types that users define, without HTTP.

use konex::api::{
    ApiError, CUSTOM_RESOURCE_DEFINITIONS, DeleteOptions, Deleted, FieldValidation, Filter,
    NAMESPACES, Part, PatchType, Registry, Resource, RowObject, Scope, table,
};
use konex::datastore::Store;
use serde_json::{Value, json};
use tempfile::TempDir;

const GROUP: &str = "example.org";
const NAME: &str = "widgets.example.org";

struct Fixture {
    registry: Registry,
    _dir: TempDir,
}

fn schema() -> Value {
    json!({"openAPIV3Schema": {
        "type": "object",
        "required": ["spec"],
        "properties": {
            "spec": {
                "type": "object",
                "required": ["color"],
                "properties": {
                    "color": {"type": "string", "enum": ["red", "blue"]},
                    "size": {"type": "integer", "default": 1, "minimum": 1},
                    "replicas": {"type": "integer"},
                    "extra": {"type": "object", "x-kubernetes-preserve-unknown-fields": true},
                    "parts": {
                        "type": "array",
                        "x-kubernetes-list-type": "map",
                        "x-kubernetes-list-map-keys": ["name"],
                        "items": {
                            "type": "object",
                            "required": ["name"],
                            "properties": {
                                "name": {"type": "string"},
                                "value": {"type": "string"},
                            },
                        },
                    },
                },
            },
            "status": {
                "type": "object",
                "properties": {
                    "replicas": {"type": "integer"},
                    "phase": {"type": "string"},
                },
            },
        },
    }})
}

fn version(name: &str, storage: bool) -> Value {
    json!({
        "name": name,
        "served": true,
        "storage": storage,
        "schema": schema(),
        "subresources": {
            "status": {},
            "scale": {
                "specReplicasPath": ".spec.replicas",
                "statusReplicasPath": ".status.replicas",
            },
        },
        "selectableFields": [{"jsonPath": ".spec.color"}],
        "additionalPrinterColumns": [
            {"name": "Color", "type": "string", "jsonPath": ".spec.color"},
            {"name": "Size", "type": "integer", "jsonPath": ".spec.size", "priority": 1},
        ],
    })
}

fn definition() -> Value {
    json!({
        "apiVersion": "apiextensions.k8s.io/v1",
        "kind": "CustomResourceDefinition",
        "metadata": {"name": NAME},
        "spec": {
            "group": GROUP,
            "scope": "Namespaced",
            "names": {"plural": "widgets", "kind": "Widget", "shortNames": ["wd"]},
            "versions": [version("v1", true)],
        },
    })
}

fn definitions() -> Scope {
    Scope {
        resource: &CUSTOM_RESOURCE_DEFINITIONS,
        namespace: None,
    }
}

fn widget(name: &str) -> Value {
    json!({"metadata": {"name": name}, "spec": {"color": "red"}})
}

impl Fixture {
    fn empty() -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("konex.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        Self {
            registry,
            _dir: dir,
        }
    }

    fn new() -> Self {
        let fixture = Self::empty();
        let created = fixture.create(&definitions(), definition());
        created.expect("create the definition");
        fixture
    }

    fn resource(&self, version: &str) -> &'static Resource {
        let found = self.registry.types().find(GROUP, version, "widgets");
        found.expect("the type")
    }

    fn widgets(&self, version: &str) -> Scope {
        Scope {
            resource: self.resource(version),
            namespace: Some("default".to_owned()),
        }
    }

    fn create(&self, scope: &Scope, document: Value) -> Result<Value, ApiError> {
        self.registry
            .create(scope, document, FieldValidation::Strict)
            .map(|written| written.object)
    }

    fn patch(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        patch: &Value,
    ) -> Result<Value, ApiError> {
        let validation = FieldValidation::Strict;
        self.registry
            .patch(scope, name, part, PatchType::Merge, patch, validation)
            .map(|written| written.object)
    }

    fn definition(&self) -> Value {
        self.registry.get(&definitions(), NAME).expect("definition")
    }
}

fn condition<'a>(object: &'a Value, kind: &str) -> &'a Value {
    let conditions = object["status"]["conditions"].as_array();
    let mut conditions = conditions.into_iter().flatten();
    let found = conditions.find(|condition| condition["type"] == kind);
    found.map_or(&Value::Null, |condition| &condition["status"])
}

#[test]
fn definitions_create_types() {
    let fixture = Fixture::empty();
    assert!(
        fixture
            .registry
            .types()
            .find(GROUP, "v1", "widgets")
            .is_none()
    );
    let created = fixture.create(&definitions(), definition());
    let created = created.expect("create");
    assert_eq!(created["spec"]["names"]["listKind"], "WidgetList");
    assert_eq!(created["spec"]["conversion"]["strategy"], "None");
    let present = fixture.definition();
    assert_eq!(condition(&present, "Established"), "True");
    assert_eq!(condition(&present, "NamesAccepted"), "True");
    assert_eq!(present["status"]["storedVersions"], json!(["v1"]));
    assert_eq!(present["status"]["acceptedNames"]["singular"], "widget");
    let resource = fixture.resource("v1");
    assert_eq!(resource.api_version(), "example.org/v1");
    assert_eq!(resource.list_kind(), "WidgetList");
    let types = fixture.registry.types();
    assert!(types.groups().contains(&GROUP));
    assert_eq!(types.versions(GROUP), ["v1"]);

    // A second type cannot have the same kind.
    let mut other = definition();
    other["metadata"]["name"] = "gadgets.example.org".into();
    other["spec"]["names"]["plural"] = "gadgets".into();
    other["spec"]["names"]["shortNames"] = Value::Null;
    fixture.create(&definitions(), other).expect("create");
    let types = fixture.registry.types();
    assert!(types.find(GROUP, "v1", "gadgets").is_none());
    let other = fixture.registry.get(&definitions(), "gadgets.example.org");
    assert_eq!(condition(&other.expect("get"), "NamesAccepted"), "False");
    // It gets its name when the first one is gone.
    let options = DeleteOptions::default();
    let deleted = fixture.registry.delete(&definitions(), NAME, &options);
    deleted.expect("delete");
    let types = fixture.registry.types();
    assert!(types.find(GROUP, "v1", "gadgets").is_some());
}

#[test]
fn wrong_definitions_are_refused() {
    let fixture = Fixture::empty();
    let change = |path: &str, value: Value| {
        let mut wrong = definition();
        *wrong.pointer_mut(path).expect(path) = value;
        wrong
    };
    let schema = "/spec/versions/0/schema/openAPIV3Schema/properties/spec";
    for (document, field) in [
        (change("/metadata/name", "w".into()), "metadata.name"),
        (change("/spec/group", "apps".into()), "spec.group"),
        (change("/spec/scope", "Other".into()), "spec.scope"),
        (
            change("/spec/versions/0/storage", false.into()),
            "spec.versions",
        ),
        (
            change("/spec/versions/0/schema", Value::Null),
            "spec.versions[0].schema.openAPIV3Schema",
        ),
        (
            change(&format!("{schema}/type"), Value::Null),
            "spec.versions[0].schema.openAPIV3Schema.properties[spec].type",
        ),
        (
            change(
                "/spec/versions/0/selectableFields/0/jsonPath",
                ".spec.extra".into(),
            ),
            "spec.versions[0].selectableFields[0].jsonPath",
        ),
    ] {
        let error = fixture.create(&definitions(), document);
        let error = error.expect_err(field);
        assert_eq!(error.code, 422, "{}", error.message);
        assert!(error.message.contains(field), "{field}: {}", error.message);
    }
}

#[test]
fn objects_follow_the_schema() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    let created = fixture.create(&scope, widget("a")).expect("create");
    assert_eq!(created["apiVersion"], "example.org/v1");
    assert_eq!(created["kind"], "Widget");
    assert_eq!(created["spec"], json!({"color": "red", "size": 1}));
    assert_eq!(created["metadata"]["generation"], 1);

    let mut wrong = widget("b");
    wrong["spec"] = json!({"color": "green", "size": 0});
    let error = fixture.create(&scope, wrong).expect_err("invalid");
    assert_eq!(error.code, 422);
    for text in [
        "spec.color",
        "spec.size",
        "supported values: \"red\", \"blue\"",
    ] {
        assert!(error.message.contains(text), "{}", error.message);
    }

    // Unknown fields are refused or removed, except where the schema allows them.
    let mut unknown = widget("b");
    unknown["spec"]["colour"] = "red".into();
    unknown["spec"]["extra"] = json!({"any": [1, {"thing": true}]});
    let error = fixture.create(&scope, unknown.clone()).expect_err("strict");
    assert!(
        error.message.contains("unknown field \"spec.colour\""),
        "{}",
        error.message
    );
    let written = fixture
        .registry
        .create(&scope, unknown, FieldValidation::Warn);
    let written = written.expect("create");
    assert_eq!(written.warnings, ["unknown field \"spec.colour\""]);
    assert!(written.object["spec"]["colour"].is_null());
    assert_eq!(written.object["spec"]["extra"]["any"][1]["thing"], true);
}

#[test]
fn the_status_has_its_own_requests() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    let mut document = widget("a");
    document["status"] = json!({"phase": "new"});
    let created = fixture.create(&scope, document).expect("create");
    assert!(created["status"].is_null());
    let patch = json!({"spec": {"size": 5}, "status": {"phase": "ready"}});
    let new = fixture
        .patch(&scope, "a", Part::Status, &patch)
        .expect("patch");
    assert_eq!(
        (&new["spec"]["size"], &new["status"]["phase"]),
        (&json!(1), &json!("ready"))
    );
    assert_eq!(new["metadata"]["generation"], 1);
    let new = fixture
        .patch(&scope, "a", Part::Main, &patch)
        .expect("patch");
    assert_eq!(new["spec"]["size"], 5);
    assert_eq!(new["metadata"]["generation"], 2);
    let patch = json!({"metadata": {"labels": {"a": "b"}}, "status": {"phase": "other"}});
    let new = fixture
        .patch(&scope, "a", Part::Main, &patch)
        .expect("patch");
    assert_eq!(new["status"]["phase"], "ready");
    assert_eq!(new["metadata"]["generation"], 2);

    let scale = fixture.registry.scale(&scope, "a").expect("scale");
    assert_eq!(scale["spec"]["replicas"], 0);
    let patch = json!({"spec": {"replicas": 3}});
    fixture
        .patch(&scope, "a", Part::Main, &patch)
        .expect("patch");
    let scale = fixture.registry.scale(&scope, "a").expect("scale");
    assert_eq!(scale["spec"]["replicas"], 3);
}

#[test]
fn versions_show_the_same_objects() {
    let fixture = Fixture::new();
    let created = fixture.create(&fixture.widgets("v1"), widget("a"));
    created.expect("create");
    let versions = json!([version("v1", false), version("v2", true)]);
    let patch = json!({"spec": {"versions": versions}});
    let changed = fixture.patch(&definitions(), NAME, Part::Main, &patch);
    assert_eq!(
        changed.expect("patch")["status"]["storedVersions"],
        json!(["v1", "v2"])
    );
    assert_eq!(fixture.registry.types().versions(GROUP), ["v2", "v1"]);
    let (old, new) = (fixture.widgets("v1"), fixture.widgets("v2"));
    for (scope, expected) in [(&old, "example.org/v1"), (&new, "example.org/v2")] {
        let object = fixture.registry.get(scope, "a").expect("get");
        assert_eq!(object["apiVersion"], expected);
        let list = fixture
            .registry
            .list(scope, &Filter::default())
            .expect("list");
        assert_eq!(list.0[0]["apiVersion"], expected);
    }

    // Writing an object without a change moves it to the new version.
    let key = konex::datastore::ResourceKey::new(GROUP, "widgets", "default", "a");
    let stored = || {
        let object = fixture.registry.store().get(&key).expect("get");
        object.expect("object").value["apiVersion"].clone()
    };
    assert_eq!(stored(), "example.org/v1");
    let object = fixture.registry.get(&old, "a").expect("get");
    let strict = FieldValidation::Strict;
    let written = fixture
        .registry
        .update(&old, "a", Part::Main, &object, strict);
    assert_eq!(
        written.expect("update").object["apiVersion"],
        "example.org/v1"
    );
    assert_eq!(stored(), "example.org/v2");

    // A version with objects cannot disappear before users say that there are none.
    let patch = json!({"spec": {"versions": [version("v2", true)]}});
    let error = fixture.patch(&definitions(), NAME, Part::Main, &patch);
    assert!(
        error
            .expect_err("in use")
            .message
            .contains("storedVersions")
    );
    let stored = json!({"status": {"storedVersions": ["v2"]}});
    fixture
        .patch(&definitions(), NAME, Part::Status, &stored)
        .expect("patch");
    fixture
        .patch(&definitions(), NAME, Part::Main, &patch)
        .expect("patch");
    let error = fixture.registry.get(&old, "a").expect_err("gone");
    assert_eq!(error.code, 404);
    assert!(fixture.registry.get(&new, "a").is_ok());
}

#[test]
fn stricter_schemas_do_not_break_old_objects() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    fixture.create(&scope, widget("a")).expect("create");
    let mut versions = json!([version("v1", true)]);
    let path = "/0/schema/openAPIV3Schema/properties/spec/properties/color/enum";
    *versions.pointer_mut(path).expect("enum") = json!(["blue"]);
    let patch = json!({"spec": {"versions": versions}});
    fixture
        .patch(&definitions(), NAME, Part::Main, &patch)
        .expect("patch");
    let patch = json!({"spec": {"size": 2}});
    fixture
        .patch(&scope, "a", Part::Main, &patch)
        .expect("the color stays");
    let error = fixture.create(&scope, widget("b")).expect_err("new");
    assert_eq!(error.code, 422);
}

#[test]
fn definitions_delete_their_objects() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    fixture.create(&scope, widget("a")).expect("create");
    let mut kept = widget("b");
    kept["metadata"]["finalizers"] = json!(["example.org/wait"]);
    fixture.create(&scope, kept).expect("create");
    let options = DeleteOptions::default();
    let deleted = fixture.registry.delete(&definitions(), NAME, &options);
    assert!(matches!(deleted, Ok(Deleted::Terminating(_))));
    assert_eq!(condition(&fixture.definition(), "Terminating"), "True");
    let error = fixture
        .create(&scope, widget("c"))
        .expect_err("terminating");
    assert_eq!(error.code, 405);
    assert_eq!(
        fixture.registry.get(&scope, "a").expect_err("gone").code,
        404
    );
    let patch = json!({"metadata": {"finalizers": null}});
    fixture
        .patch(&scope, "b", Part::Main, &patch)
        .expect("patch");
    let error = fixture.registry.get(&definitions(), NAME);
    assert_eq!(error.expect_err("gone").code, 404);
    assert!(
        fixture
            .registry
            .types()
            .find(GROUP, "v1", "widgets")
            .is_none()
    );
    assert_eq!(
        fixture.registry.get(&scope, "b").expect_err("gone").code,
        404
    );
}

#[test]
fn namespaces_delete_custom_objects() {
    let fixture = Fixture::new();
    let namespaces = Scope {
        resource: &NAMESPACES,
        namespace: None,
    };
    let document = json!({"metadata": {"name": "other"}});
    fixture.create(&namespaces, document).expect("create");
    let scope = Scope {
        namespace: Some("other".to_owned()),
        ..fixture.widgets("v1")
    };
    fixture.create(&scope, widget("a")).expect("create");
    let options = DeleteOptions::default();
    let deleted = fixture.registry.delete(&namespaces, "other", &options);
    deleted.expect("delete");
    assert_eq!(
        fixture
            .registry
            .get(&namespaces, "other")
            .expect_err("gone")
            .code,
        404
    );
    assert_eq!(
        fixture.registry.get(&scope, "a").expect_err("gone").code,
        404
    );
}

#[test]
fn managers_own_custom_fields() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    let apply = |manager: &str, spec: Value| {
        let config = json!({
            "apiVersion": "example.org/v1",
            "kind": "Widget",
            "metadata": {"name": "a"},
            "spec": spec,
        });
        let kind = PatchType::Apply { force: false };
        let validation = FieldValidation::Strict;
        let registry = fixture.registry.for_manager(manager);
        registry
            .patch(&scope, "a", Part::Main, kind, &config, validation)
            .map(|written| written.object)
    };
    let part = |name: &str, value: &str| json!({"name": name, "value": value});
    let first = json!({"color": "red", "parts": [part("x", "1")]});
    apply("one", first).expect("apply");
    let new = apply("two", json!({"color": "red", "parts": [part("y", "2")]}));
    let new = new.expect("apply");
    assert_eq!(
        new["spec"]["parts"],
        json!([part("x", "1"), part("y", "2")])
    );
    let error = apply("two", json!({"color": "blue"})).expect_err("conflict");
    assert_eq!(error.code, 409);
    assert!(error.message.contains(".spec.color"), "{}", error.message);
    let new = apply("one", json!({"color": "red"})).expect("apply");
    assert_eq!(new["spec"]["parts"], json!([part("y", "2")]));
}

#[test]
fn users_choose_columns_and_fields() {
    let fixture = Fixture::new();
    let scope = fixture.widgets("v1");
    let object = fixture.create(&scope, widget("a")).expect("create");
    let shown = table(scope.resource, &[object], json!({}), RowObject::Nothing);
    assert_eq!(shown["rows"][0]["cells"], json!(["a", "red", 1]));
    assert_eq!(shown["columnDefinitions"][1]["name"], "Color");
    assert_eq!(shown["columnDefinitions"][2]["priority"], 1);
    for (color, count) in [("red", 1), ("blue", 0)] {
        let filter = Filter::parse(scope.resource, "", &format!("spec.color={color}"));
        let list = fixture.registry.list(&scope, &filter.expect("filter"));
        assert_eq!(list.expect("list").0.len(), count);
    }
    assert!(Filter::parse(scope.resource, "", "spec.size=1").is_err());
}
