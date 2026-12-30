//! Policies that decide about requests with expressions.

use kubelik::api::{
    ApiError, CONFIG_MAPS, CUSTOM_RESOURCE_DEFINITIONS, DEPLOYMENTS, DeleteOptions,
    FieldValidation, MUTATING_POLICIES, MUTATING_POLICY_BINDINGS, NAMESPACES, Part, PatchType,
    Registry, Resource, SERVICES, Scope, VALIDATING_POLICIES, VALIDATING_POLICY_BINDINGS,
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
        namespace: resource.namespaced.then(|| "default".to_owned()),
    }
}

/// Replace and add fields of an object.
fn with(mut target: Value, changes: &Value) -> Value {
    for (key, value) in changes.as_object().expect("object") {
        target[key] = value.clone();
    }
    target
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        Self {
            registry: Registry::new(store).expect("create registry"),
            _dir: dir,
        }
    }

    fn try_create(
        &self,
        resource: &'static Resource,
        document: Value,
    ) -> Result<(Value, Vec<String>), ApiError> {
        let validation = FieldValidation::Strict;
        let written = self
            .registry
            .create(&scope(resource), document, validation)?;
        Ok((written.object, written.warnings))
    }

    fn create(&self, resource: &'static Resource, document: Value) -> Value {
        self.try_create(resource, document).expect("create").0
    }

    fn patch(
        &self,
        resource: &'static Resource,
        name: &str,
        patch: &Value,
    ) -> Result<Value, ApiError> {
        let (kind, validation) = (PatchType::Merge, FieldValidation::Strict);
        self.registry
            .patch(&scope(resource), name, Part::Main, kind, patch, validation)
            .map(|written| written.object)
    }

    /// Create a policy for ConfigMaps and a binding with the same name.
    fn validate(&self, name: &str, spec: &Value, binding: &Value) {
        let default = json!({"matchConstraints": {"resourceRules": [rule("configmaps")]}});
        let spec = with(default, spec);
        let document = json!({"metadata": {"name": name}, "spec": spec});
        self.create(&VALIDATING_POLICIES, document);
        let default = json!({"policyName": name, "validationActions": ["Deny"]});
        let spec = with(default, binding);
        let document = json!({"metadata": {"name": name}, "spec": spec});
        self.create(&VALIDATING_POLICY_BINDINGS, document);
    }

    fn mutate(&self, name: &str, spec: &Value, binding: &Value) {
        let default = json!({
            "matchConstraints": {"resourceRules": [with(
                rule("configmaps"),
                &json!({"operations": ["CREATE", "UPDATE"]}),
            )]},
            "reinvocationPolicy": "Never",
        });
        let spec = with(default, spec);
        let document = json!({"metadata": {"name": name}, "spec": spec});
        self.create(&MUTATING_POLICIES, document);
        let spec = with(json!({"policyName": name}), binding);
        let document = json!({"metadata": {"name": name}, "spec": spec});
        self.create(&MUTATING_POLICY_BINDINGS, document);
    }

    /// The message that a new ConfigMap gets.
    fn refusal(&self, document: Value) -> String {
        let result = self.try_create(&CONFIG_MAPS, document);
        result.expect_err("refusal").message
    }
}

fn rule(resource: &str) -> Value {
    json!({
        "operations": ["*"],
        "apiGroups": ["*"],
        "apiVersions": ["*"],
        "resources": [resource],
    })
}

fn map(name: &str, data: &Value) -> Value {
    json!({"metadata": {"name": name}, "data": data})
}

fn apply(expression: &str) -> Value {
    json!({
        "patchType": "ApplyConfiguration",
        "applyConfiguration": {"expression": expression},
    })
}

fn steps(expression: &str) -> Value {
    json!({"patchType": "JSONPatch", "jsonPatch": {"expression": expression}})
}

#[test]
fn policies_refuse_requests() {
    let fixture = Fixture::new();
    let spec = json!({"validations": [
        {
            "expression": "object == null || !has(object.data.a) || object.data.a != '1'",
            "messageExpression": "'a is ' + object.data.a + ' in ' + namespaceObject.metadata.name",
            "message": "not used",
            "reason": "Forbidden",
        },
        {"expression": "request.operation != 'DELETE'", "message": "stays"},
        {"expression": "object == null || !has(object.data.b)"},
    ]});
    fixture.validate("strict", &spec, &json!({}));

    let error = fixture
        .try_create(&CONFIG_MAPS, map("one", &json!({"a": "1"})))
        .expect_err("refusal");
    let expected = "configmaps \"one\" is forbidden: ValidatingAdmissionPolicy 'strict' with \
                    binding 'strict' denied request: a is 1 in default";
    assert_eq!((error.code, error.reason), (403, "Forbidden"));
    assert_eq!(error.message, expected);
    let details = error.details.expect("details");
    assert!(expected.ends_with(details["causes"][0]["message"].as_str().expect("message")));

    let error = fixture
        .try_create(&CONFIG_MAPS, map("one", &json!({"b": "1"})))
        .expect_err("refusal");
    assert_eq!((error.code, error.reason), (422, "Invalid"));
    assert!(
        error
            .message
            .ends_with("failed expression: object == null || !has(object.data.b)")
    );

    fixture.create(&CONFIG_MAPS, map("one", &json!({})));
    let error = fixture
        .patch(&CONFIG_MAPS, "one", &json!({"data": {"a": "1"}}))
        .expect_err("refusal");
    assert_eq!(error.code, 403);
    // Updates without a difference are requests like all others.
    let binding = &VALIDATING_POLICY_BINDINGS;
    let spec = json!({"validations": [{"expression": "request.operation != 'UPDATE'"}]});
    fixture.validate("static", &spec, &json!({}));
    assert!(fixture.patch(&CONFIG_MAPS, "one", &json!({})).is_err());
    let options = DeleteOptions::default();
    let deleted = fixture.registry.delete(&scope(binding), "static", &options);
    deleted.expect("delete binding");
    let delete = || {
        let options = DeleteOptions::default();
        fixture
            .registry
            .delete(&scope(&CONFIG_MAPS), "one", &options)
    };
    assert!(delete().expect_err("refusal").message.ends_with("stays"));

    // Without a binding, the policy has no effect. Changes of policies are always possible.
    fixture
        .registry
        .delete(
            &scope(&VALIDATING_POLICY_BINDINGS),
            "strict",
            &DeleteOptions::default(),
        )
        .expect("delete binding");
    delete().expect("delete");
}

#[test]
fn policies_can_warn() {
    let fixture = Fixture::new();
    let spec = json!({"validations": [{"expression": "false", "message": "careful"}]});
    let binding = json!({"validationActions": ["Warn", "Audit"]});
    fixture.validate("mild", &spec, &binding);
    let created = fixture.try_create(&CONFIG_MAPS, map("one", &json!({})));
    let expected = "Validation failed for ValidatingAdmissionPolicy 'mild' with binding 'mild': \
                    careful";
    assert_eq!(created.expect("create").1, [expected]);
}

#[test]
fn variables_are_evaluated_when_needed() {
    let fixture = Fixture::new();
    let spec = json!({
        "variables": [
            {"name": "data", "expression": "object.data"},
            {"name": "broken", "expression": "variables.data.missing == 'a'"},
            {"name": "count", "expression": "variables.data.size()"},
        ],
        "validations": [
            {"expression": "variables.count < 3 || variables.broken"},
            {"expression": "has(variables.broken)"},
        ],
    });
    fixture.validate("lazy", &spec, &json!({}));
    fixture.create(&CONFIG_MAPS, map("one", &json!({"a": "1"})));
    let error = fixture.refusal(map("two", &json!({"a": "1", "b": "2", "c": "3"})));
    assert!(
        error.contains("composited variable \"broken\" fails to evaluate: no such key: missing"),
        "{error}"
    );
}

#[test]
fn long_chains_of_variables_have_a_limit() {
    let fixture = Fixture::new();
    let chain = |count: usize| {
        let mut variables = vec![json!({"name": "v0", "expression": "1"})];
        for index in 1..count {
            // Each one needs several levels.
            let expression = format!("[[[[[[v0.v{}]]]]]][0][0][0][0][0][0]", index - 1);
            let expression = format!("[variables].map(v0, {expression})[0]");
            variables.push(json!({"name": format!("v{index}"), "expression": expression}));
        }
        let last = format!("variables.v{} == 1", count - 1);
        json!({"variables": variables, "validations": [{"expression": last}]})
    };
    fixture.validate("short", &chain(10), &json!({}));
    fixture.create(&CONFIG_MAPS, map("one", &json!({})));
    fixture.validate("very-long", &chain(300), &json!({}));
    let error = fixture.refusal(map("two", &json!({})));
    assert!(error.contains("depends on too many others"), "{error}");
}

#[test]
fn bindings_choose_parameters() {
    let fixture = Fixture::new();
    let spec = json!({
        "paramKind": {"apiVersion": "v1", "kind": "ConfigMap"},
        "matchConditions": [{
            "name": "not-a-limit",
            "expression": "!object.metadata.name.startsWith('limit')",
        }],
        "validations": [{
            "expression": "params == null || object.data.size() <= int(params.data.most)",
            "messageExpression": "'at most ' + params.data.most",
        }],
    });
    fixture.create(&CONFIG_MAPS, map("limit", &json!({"most": "1"})));
    let mut large = map("limit-large", &json!({"most": "2"}));
    large["metadata"]["labels"] = json!({"size": "large"});
    fixture.create(&CONFIG_MAPS, large);
    let reference = |action: &str, reference: &Value| json!({"paramRef": with(json!({"parameterNotFoundAction": action}), reference)});
    let delete = |name: &str| {
        for resource in [&VALIDATING_POLICY_BINDINGS, &VALIDATING_POLICIES] {
            let options = DeleteOptions::default();
            let result = fixture.registry.delete(&scope(resource), name, &options);
            result.expect("delete");
        }
    };
    let two = map("two", &json!({"a": "1", "b": "2"}));
    let three = map("three", &json!({"a": "1", "b": "2", "c": "3"}));

    fixture.validate(
        "named",
        &spec,
        &reference("Deny", &json!({"name": "limit"})),
    );
    assert!(fixture.refusal(two.clone()).ends_with("at most 1"));
    delete("named");

    let selector = json!({"selector": {"matchLabels": {"size": "large"}}});
    fixture.validate("selected", &spec, &reference("Deny", &selector));
    fixture.create(&CONFIG_MAPS, two);
    assert!(fixture.refusal(three.clone()).ends_with("at most 2"));
    delete("selected");

    let missing = json!({"name": "missing"});
    fixture.validate("strict", &spec, &reference("Deny", &missing));
    let error = fixture.refusal(three.clone());
    assert!(
        error.contains("failed to configure binding: no params found"),
        "{error}"
    );
    delete("strict");
    fixture.validate("missing", &spec, &reference("Allow", &missing));
    fixture.create(&CONFIG_MAPS, three);
    delete("missing");

    // The type of the parameters does not exist.
    let mut other = spec;
    other["paramKind"]["kind"] = "Limit".into();
    fixture.validate("unknown", &other, &json!({}));
    let error = fixture.refusal(map("four", &json!({})));
    assert!(
        error.contains(
            "'unknown' denied request: failed to configure policy: failed to find resource \
             referenced by paramKind: 'v1, Kind=Limit'"
        ),
        "{error}"
    );
}

#[test]
fn failures_can_be_ignored() {
    let fixture = Fixture::new();
    let spec = |policy: &str| {
        json!({
            "failurePolicy": policy,
            "validations": [{"expression": "object.data.missing == 'a'"}],
        })
    };
    fixture.validate("ignored", &spec("Ignore"), &json!({}));
    fixture.create(&CONFIG_MAPS, map("one", &json!({"a": "1"})));
    fixture.validate("fatal", &spec("Fail"), &json!({}));
    let error = fixture.refusal(map("two", &json!({"a": "1"})));
    assert!(
        error.contains(
            "expression 'object.data.missing == 'a'' resulted in error: no such key: missing"
        ),
        "{error}"
    );
}

#[test]
fn policies_have_a_budget() {
    let fixture = Fixture::new();
    // One expression may cost a tenth of the budget.
    let expensive = "[1,2,3,4,5,6,7,8,9,10].all(a, [1,2,3,4,5,6,7,8,9,10].all(b, \
                     [1,2,3,4,5,6,7,8,9,10].all(c, [1,2,3,4,5,6,7,8,9,10].all(d, \
                     [1,2,3,4].all(e, a + b + c + d + e > 0)))))";
    let validations = vec![json!({"expression": expensive}); 60];
    fixture.validate("slow", &json!({"validations": validations}), &json!({}));
    let error = fixture.refusal(map("one", &json!({})));
    assert!(error.contains("running out of cost budget"), "{error}");
}

#[test]
fn policies_choose_their_requests() {
    let fixture = Fixture::new();
    let spec = json!({
        "matchConstraints": {
            "resourceRules": [with(rule("configmaps"), &json!({"resourceNames": ["a", "b"]}))],
            "excludeResourceRules": [with(rule("configmaps"), &json!({"resourceNames": ["b"]}))],
            "objectSelector": {"matchExpressions": [{"key": "free", "operator": "DoesNotExist"}]},
        },
        "validations": [{"expression": "false"}],
    });
    let binding = json!({"matchResources": {
        "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "default"}},
    }});
    fixture.validate("choosy", &spec, &binding);
    fixture.refusal(map("a", &json!({})));
    let mut free = map("a", &json!({}));
    free["metadata"]["labels"] = json!({"free": "yes"});
    fixture.create(&CONFIG_MAPS, free);
    fixture.create(&CONFIG_MAPS, map("b", &json!({})));
    fixture.create(&CONFIG_MAPS, map("c", &json!({})));
    fixture.create(&NAMESPACES, json!({"metadata": {"name": "other"}}));
    let other = Scope {
        resource: &CONFIG_MAPS,
        namespace: Some("other".to_owned()),
    };
    let validation = FieldValidation::Strict;
    let created = fixture
        .registry
        .create(&other, map("a", &json!({})), validation);
    created.expect("create in another namespace");
}

#[test]
fn policies_change_objects() {
    let fixture = Fixture::new();
    let spec = json!({
        "variables": [{"name": "value", "expression": "object.metadata.name + '!'"}],
        "mutations": [
            apply(
                "Object{metadata: Object.metadata{annotations: {'a/b': variables.value}}, \
                 data: {'one': '1'}}",
            ),
            steps(
                "[JSONPatch{op: 'test', path: '/data/one', value: '1'}, \
                 JSONPatch{op: 'add', path: '/metadata/annotations/' + \
                 jsonpatch.escapeKey('c/d'), value: 'x'}]",
            ),
            // The object does not have this value, so that nothing happens.
            steps(
                "[JSONPatch{op: 'test', path: '/data/one', value: '2'}, \
                 JSONPatch{op: 'remove', path: '/data'}]",
            ),
        ],
    });
    fixture.mutate("changes", &spec, &json!({}));
    let created = fixture.create(&CONFIG_MAPS, map("map", &json!({"own": "0"})));
    assert_eq!(created["data"], json!({"own": "0", "one": "1"}));
    let annotations = json!({"a/b": "map!", "c/d": "x"});
    assert_eq!(created["metadata"]["annotations"], annotations);
    // The fields belong to nobody.
    let managed = created["metadata"]["managedFields"].to_string();
    assert!(managed.contains("f:own") && !managed.contains("f:one"));

    let changed = fixture.patch(
        &CONFIG_MAPS,
        "map",
        &json!({"data": {"one": "2", "two": "2"}}),
    );
    let expected = json!({"own": "0", "one": "1", "two": "2"});
    assert_eq!(changed.expect("patch")["data"], expected);
}

#[test]
fn changes_follow_the_schema() {
    let fixture = Fixture::new();
    let rules = |resource: &str| {
        let rule = with(rule(resource), &json!({"operations": ["CREATE"]}));
        json!({"resourceRules": [rule]})
    };
    let sidecar = apply(
        "Object{spec: Object.spec{replicas: 3, template: Object.spec.template{spec: \
         Object.spec.template.spec{containers: \
         [Object.spec.template.spec.containers{name: 'sidecar', image: 'b'}]}}}}",
    );
    let spec = json!({"matchConstraints": rules("deployments"), "mutations": [sidecar]});
    fixture.mutate("sidecar", &spec, &json!({}));
    let deployment = json!({
        "metadata": {"name": "web"},
        "spec": {
            "selector": {"matchLabels": {"a": "b"}},
            "template": {
                "metadata": {"labels": {"a": "b"}},
                "spec": {"containers": [{"name": "web", "image": "a"}]},
            },
        },
    });
    let created = fixture.create(&DEPLOYMENTS, deployment);
    assert_eq!(created["spec"]["replicas"], 3);
    let containers = &created["spec"]["template"]["spec"]["containers"];
    assert_eq!(containers.as_array().map(Vec::len), Some(2));
    // Defaults apply to what policies add.
    let sidecar = containers.as_array().expect("containers").iter();
    let mut sidecar = sidecar.filter(|container| container["name"] == "sidecar");
    assert!(sidecar.next().expect("sidecar")["imagePullPolicy"].is_string());

    for (name, change, expected) in [
        (
            "atomic",
            "Object{spec: Object.spec{selector: {'a': 'b'}, externalIPs: ['1.2.3.4']}}",
            "may not mutate atomic arrays, maps or structs: .spec.externalIPs, .spec.selector",
        ),
        (
            "unknown",
            "Object{spec: Object.spec{size: 1}}",
            ".spec.size: field not declared in schema",
        ),
    ] {
        let spec = json!({
            "matchConstraints": rules("services"),
            "mutations": [apply(change)],
        });
        fixture.mutate(name, &spec, &json!({}));
        let service = json!({"metadata": {"name": name}, "spec": {"ports": [{"port": 80}]}});
        let error = fixture
            .try_create(&SERVICES, service)
            .expect_err("refusal")
            .message;
        assert!(
            error.starts_with(&format!(
                "policy '{name}' with binding '{name}' denied request: "
            )),
            "{error}"
        );
        assert!(error.contains(expected), "{error}");
        let options = DeleteOptions::default();
        let binding = scope(&MUTATING_POLICY_BINDINGS);
        let deleted = fixture.registry.delete(&binding, name, &options);
        deleted.expect("delete");
    }
}

#[test]
fn policies_can_look_again() {
    let fixture = Fixture::new();
    let copy = |policy: &str| {
        json!({
            "reinvocationPolicy": policy,
            "mutations": [apply(
                "Object{metadata: Object.metadata{annotations: \
                 {'seen': string(object.data.size())}}}",
            )],
        })
    };
    fixture.mutate("a", &copy("IfNeeded"), &json!({}));
    let add = json!({"mutations": [apply("Object{data: {'b': '1'}}")]});
    fixture.mutate("b", &add, &json!({}));
    let created = fixture.create(&CONFIG_MAPS, map("one", &json!({"a": "1"})));
    assert_eq!(created["metadata"]["annotations"]["seen"], "2");
    let options = DeleteOptions::default();
    let policies = scope(&MUTATING_POLICIES);
    let patch = json!({"spec": {"reinvocationPolicy": "Never"}});
    fixture
        .patch(&MUTATING_POLICIES, "a", &patch)
        .expect("patch");
    let created = fixture.create(&CONFIG_MAPS, map("two", &json!({"a": "1"})));
    assert_eq!(created["metadata"]["annotations"]["seen"], "1");
    fixture
        .registry
        .delete(&policies, "a", &options)
        .expect("delete");
    let created = fixture.create(&CONFIG_MAPS, map("three", &json!({"a": "1"})));
    assert!(created["metadata"]["annotations"].is_null());
}

#[test]
fn policies_know_custom_types() {
    let fixture = Fixture::new();
    let schema = json!({"type": "object", "properties": {"spec": {
        "type": "object",
        "properties": {
            "size": {"type": "integer"},
            "names": {"type": "array", "items": {"type": "string"}, "x-kubernetes-list-type": "set"},
        },
    }}});
    let definition = json!({
        "metadata": {"name": "things.example.org"},
        "spec": {
            "group": "example.org",
            "names": {"plural": "things", "kind": "Thing"},
            "scope": "Namespaced",
            "versions": [
                {"name": "v1", "served": true, "storage": true, "schema": {"openAPIV3Schema": schema}},
            ],
        },
    });
    fixture.create(&CUSTOM_RESOURCE_DEFINITIONS, definition);
    let types = fixture.registry.types();
    let things = types.find("example.org", "v1", "things").expect("type");
    let rules = json!({"resourceRules": [{
        "operations": ["CREATE"],
        "apiGroups": ["example.org"],
        "apiVersions": ["v1"],
        "resources": ["things"],
    }]});
    let change = "Object{spec: Object.spec{size: 2, names: ['b']}}";
    let spec = json!({"matchConstraints": rules, "mutations": [apply(change)]});
    fixture.mutate("things", &spec, &json!({}));
    let thing = json!({"metadata": {"name": "a"}, "spec": {"names": ["a"]}});
    let created = fixture.create(things, thing);
    assert_eq!(created["spec"], json!({"size": 2, "names": ["a", "b"]}));

    let spec = json!({
        "matchConstraints": rules,
        "validations": [
            {"expression": "object.spec.size > 1"},
            {"expression": "object.spec.size > '1'"},
            {"expression": "object.spec.most > 1"},
        ],
    });
    let policy = json!({"metadata": {"name": "typed"}, "spec": spec});
    let created = fixture.create(&VALIDATING_POLICIES, policy);
    let warnings = &created["status"]["typeChecking"]["expressionWarnings"];
    assert_eq!(warnings.as_array().map(Vec::len), Some(2));
    assert_eq!(warnings[0]["fieldRef"], "spec.validations[1].expression");
    let text = warnings[1]["warning"].as_str().expect("warning");
    assert!(text.starts_with("example.org/v1, Kind=Thing: "), "{text}");
    assert!(text.contains("undefined field 'most'"), "{text}");
}

#[test]
fn the_status_describes_the_types() {
    let fixture = Fixture::new();
    let policy = |expression: &str| {
        json!({
            "metadata": {"name": "typed"},
            "spec": {
                "matchConstraints": {"resourceRules": [{
                    "operations": ["*"],
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                }]},
                "validations": [{
                    "expression": expression,
                    "messageExpression": "'got ' + object.spec.replicas",
                }],
            },
            "status": {"observedGeneration": 7},
        })
    };
    let created = fixture.create(&VALIDATING_POLICIES, policy("object.spec.replicas > 1"));
    let status = &created["status"];
    assert_eq!(status["observedGeneration"], 1);
    let warnings = &status["typeChecking"]["expressionWarnings"];
    assert_eq!(warnings.as_array().map(Vec::len), Some(1));
    let text = warnings[0]["warning"].as_str().expect("warning");
    assert!(
        text.contains("found no matching overload for '_+_' applied to '(string, int)'"),
        "{text}"
    );
    let patch = json!({"spec": {"validations": [{"expression": "object.spec.replicas > 2"}]}});
    let changed = fixture
        .patch(&VALIDATING_POLICIES, "typed", &patch)
        .expect("patch");
    let expected = json!({"observedGeneration": 2, "typeChecking": {}});
    assert_eq!(changed["status"], expected);
}

#[test]
fn wrong_policies_are_refused() {
    let fixture = Fixture::new();
    let constraints = json!({"resourceRules": [rule("pods")]});
    let check = |resource: &'static Resource, spec: &Value| {
        let default = json!({"matchConstraints": constraints});
        let spec = with(default, spec);
        let document = json!({"metadata": {"name": "a"}, "spec": spec});
        let error = fixture.try_create(resource, document).expect_err("refusal");
        let details = error.details.expect("details");
        let causes = details["causes"].as_array().expect("causes").clone();
        let fields = causes.iter().filter_map(|cause| cause["field"].as_str());
        fields.map(str::to_owned).collect::<Vec<_>>()
    };
    let valid = json!([{"expression": "true"}]);
    for (spec, expected) in [
        (json!({}), "spec.validations"),
        (
            json!({"validations": [{"expression": "object"}]}),
            "spec.validations[0].expression",
        ),
        (
            json!({"validations": [{"expression": "params == null"}]}),
            "spec.validations[0].expression",
        ),
        (
            json!({"validations": [{"expression": "variables.a"}]}),
            "spec.validations[0].expression",
        ),
        (
            json!({"validations": [{"expression": "true", "reason": "Gone"}]}),
            "spec.validations[0].reason",
        ),
        (
            json!({"validations": [{
                "expression": "true",
                "messageExpression": "string(authorizer.path('/').check('get').allowed())",
            }]}),
            "spec.validations[0].messageExpression",
        ),
        (
            json!({"validations": valid, "variables": [{"name": "in", "expression": "1"}]}),
            "spec.variables[0].name",
        ),
        (
            json!({"validations": valid, "matchConstraints": {}}),
            "spec.matchConstraints.resourceRules",
        ),
        (
            json!({"validations": valid, "paramKind": {"apiVersion": "a/b/c", "kind": "A"}}),
            "spec.paramKind.apiVersion",
        ),
    ] {
        assert_eq!(check(&VALIDATING_POLICIES, &spec)[0], expected);
    }

    let creates =
        json!({"resourceRules": [with(rule("pods"), &json!({"operations": ["CREATE"]}))]});
    let mutation = |mutation: Value| {
        json!({
            "matchConstraints": creates,
            "reinvocationPolicy": "Never",
            "mutations": [mutation],
        })
    };
    for (spec, expected) in [
        (
            json!({"mutations": [apply("Object{}")], "matchConstraints": creates}),
            "spec.reinvocationPolicy",
        ),
        (
            with(
                mutation(apply("Object{}")),
                &json!({"matchConstraints": {"resourceRules": [
                    with(rule("pods"), &json!({"operations": ["DELETE"]})),
                ]}}),
            ),
            "spec.matchConstraints.resourceRules[0].operations[0]",
        ),
        (
            mutation(apply("{'a': 1}")),
            "spec.mutations[0].applyConfiguration.expression",
        ),
        (
            mutation(apply("Object{spec: Object.wrong{}}")),
            "spec.mutations[0].applyConfiguration.expression",
        ),
        (
            mutation(steps("[JSONPatch{op: 1}]")),
            "spec.mutations[0].jsonPatch.expression",
        ),
        (
            mutation(json!({"patchType": "JSONPatch"})),
            "spec.mutations[0].jsonPatch",
        ),
    ] {
        assert_eq!(check(&MUTATING_POLICIES, &spec), [expected]);
    }

    for (spec, expected) in [
        (json!({}), "spec.validationActions"),
        (
            json!({"validationActions": ["Deny", "Warn"]}),
            "spec.validationActions",
        ),
        (
            json!({"validationActions": ["Deny"], "paramRef": {"parameterNotFoundAction": "Deny"}}),
            "spec.paramRef",
        ),
        (
            json!({"validationActions": ["Deny"], "paramRef": {"name": "a"}}),
            "spec.paramRef.parameterNotFoundAction",
        ),
    ] {
        let spec = with(json!({"policyName": "a"}), &spec);
        let document = json!({"metadata": {"name": "a"}, "spec": spec});
        let error = fixture
            .try_create(&VALIDATING_POLICY_BINDINGS, document)
            .expect_err("refusal");
        let details = error.details.expect("details");
        assert_eq!(details["causes"][0]["field"], expected);
    }
}

#[test]
fn unknown_fields_of_clients_do_not_matter_to_policies() {
    let fixture = Fixture::new();
    let create = |name: &str| {
        let document = json!({"metadata": {"name": name}, "data": {"a": "b"}, "other": 1});
        let maps = scope(&CONFIG_MAPS);
        let ignore = FieldValidation::Ignore;
        fixture.registry.create(&maps, document, ignore)
    };
    create("one").expect("without a policy");
    let expression = "Object{metadata: Object.metadata{labels: {'x': 'y'}}}";
    let mutation = json!({
        "patchType": "ApplyConfiguration",
        "applyConfiguration": {"expression": expression},
    });
    fixture.mutate("labels", &json!({"mutations": [mutation]}), &json!({}));
    let created = create("two").expect("with a policy").object;
    assert_eq!(created["metadata"]["labels"]["x"], "y");
    let patch = json!({"data": {"a": "c"}});
    let changed = fixture.patch(&CONFIG_MAPS, "one", &patch).expect("patch");
    assert_eq!(changed["metadata"]["labels"]["x"], "y");
    // But a policy cannot add one.
    let added = "[JSONPatch{op: 'add', path: '/wrong', value: 'x'}]";
    let mutation = json!({"patchType": "JSONPatch", "jsonPatch": {"expression": added}});
    fixture.mutate("wrong", &json!({"mutations": [mutation]}), &json!({}));
    let error = create("three").expect_err("refusal").message;
    assert!(error.contains("unknown field \"wrong\""), "{error}");
}
