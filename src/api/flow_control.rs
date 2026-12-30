//! Rules about the order of requests (`flowcontrol.apiserver.k8s.io`).
//!
//! This server does not limit requests in this way. Servers that extend the API do, and read the
//! rules before they start to work.

use serde_json::{Value, json};

use super::document::{items, name, set_default, text};
use super::error::Cause;
use super::validation::{is_dns_label, is_dns_subdomain};

pub(super) const GROUP: &str = "flowcontrol.apiserver.k8s.io";
const EXEMPT: &str = "exempt";
const CATCH_ALL: &str = "catch-all";
const VERBS: [&str; 9] = [
    "create",
    "delete",
    "deletecollection",
    "get",
    "list",
    "patch",
    "proxy",
    "update",
    "watch",
];
const MAX_PRECEDENCE: i64 = 10000;
const MAX_QUEUES: i64 = 10_000_000;
/// How many bits of a hash choose the queues of a client.
const HASH_BITS: f64 = 60.0;

/// The levels and schemas that every cluster has.
pub(super) fn levels() -> [Value; 2] {
    let level = |name: &str, spec: Value| json!({"metadata": {"name": name}, "spec": spec});
    let exempt = json!({"nominalConcurrencyShares": 0, "lendablePercent": 0});
    let limited = json!({
        "nominalConcurrencyShares": 5,
        "lendablePercent": 0,
        "limitResponse": {"type": "Reject"},
    });
    [
        level(EXEMPT, json!({"type": "Exempt", "exempt": exempt})),
        level(CATCH_ALL, json!({"type": "Limited", "limited": limited})),
    ]
}

pub(super) fn schemas() -> [Value; 2] {
    let schema = |name: &str, precedence: i64, groups: &[&str]| {
        let subjects = groups.iter();
        let subjects = subjects.map(|group| json!({"kind": "Group", "group": {"name": group}}));
        json!({
            "metadata": {"name": name},
            "spec": {
                "priorityLevelConfiguration": {"name": name},
                "matchingPrecedence": precedence,
                "rules": [{
                    "subjects": subjects.collect::<Vec<_>>(),
                    "resourceRules": [{
                        "verbs": ["*"],
                        "apiGroups": ["*"],
                        "resources": ["*"],
                        "clusterScope": true,
                        "namespaces": ["*"],
                    }],
                    "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}],
                }],
            },
        })
    };
    let everybody = ["system:unauthenticated", "system:authenticated"];
    let mut rest = schema(CATCH_ALL, MAX_PRECEDENCE, &everybody);
    rest["spec"]["distinguisherMethod"] = json!({"type": "ByUser"});
    [schema(EXEMPT, 1, &["system:masters"]), rest]
}

/// Numbers that are zero count as missing.
fn set_number(document: &mut Value, key: &str, value: i64) {
    if document.is_object() && document[key].as_i64().unwrap_or_default() == 0 {
        document[key] = value.into();
    }
}

pub(super) fn set_schema_defaults(schema: &mut Value) {
    if let Some(spec) = schema.get_mut("spec") {
        set_number(spec, "matchingPrecedence", 1000);
    }
}

pub(super) fn set_level_defaults(level: &mut Value) {
    let Some(spec) = level.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    for (key, shares) in [("exempt", 0), ("limited", 30)] {
        if let Some(part) = spec.get_mut(key) {
            set_default(part, "nominalConcurrencyShares", shares);
            set_default(part, "lendablePercent", 0);
        }
    }
    if spec["limited"]["limitResponse"]["queuing"].is_object() {
        let queuing = &mut spec["limited"]["limitResponse"]["queuing"];
        set_number(queuing, "handSize", 8);
        set_number(queuing, "queues", 64);
        set_number(queuing, "queueLengthLimit", 50);
    }
}

/// Collects the problems below one field.
struct Check<'a> {
    causes: &'a mut Vec<Cause>,
    path: String,
}

/// Each condition of the status has another type.
fn validate_conditions(object: &Value, causes: &mut Vec<Cause>) {
    let mut seen = Vec::new();
    for (index, condition) in items(&object["status"]["conditions"]).iter().enumerate() {
        let kind = &condition["type"];
        let path = format!("status.conditions[{index}].type");
        if kind.as_str().unwrap_or_default().is_empty() {
            causes.push(Cause::required(path, ""));
        } else if seen.contains(&kind) {
            causes.push(Cause::invalid(
                path,
                kind,
                "there is another condition with this type",
            ));
        } else {
            seen.push(kind);
        }
    }
}

impl Check<'_> {
    fn at(&mut self, step: &str) -> Check<'_> {
        let separator = if step.starts_with('[') { "" } else { "." };
        Check {
            path: format!("{}{separator}{step}", self.path),
            causes: &mut *self.causes,
        }
    }

    fn invalid(&mut self, value: &Value, detail: &str) {
        let cause = Cause::invalid(self.path.clone(), value, detail);
        self.causes.push(cause);
    }

    fn required(&mut self, detail: &str) {
        let cause = Cause::required(self.path.clone(), detail);
        self.causes.push(cause);
    }

    fn range(&mut self, value: &Value, limits: std::ops::RangeInclusive<i64>) {
        if !limits.contains(&value.as_i64().unwrap_or_default()) {
            let detail = format!("must be between {} and {}", limits.start(), limits.end());
            self.invalid(value, &detail);
        }
    }

    /// Check a list that is not empty, and in which `*` can only be alone.
    fn list(&mut self, values: &Value, check: impl Fn(&str) -> Result<(), &'static str>) {
        let list = items(values);
        if list.is_empty() {
            self.required("must contain at least one value");
        } else if list.iter().any(|value| value == "*") {
            if list.len() > 1 {
                self.invalid(values, "if '*' is present, must not specify other values");
            }
        } else {
            for (index, value) in list.iter().enumerate() {
                if let Err(detail) = check(value.as_str().unwrap_or_default()) {
                    self.at(&format!("[{index}]")).invalid(value, detail);
                }
            }
        }
    }

    /// Check that the fixed objects stay as they are.
    fn fixed(&mut self, object: &Value, all: &[Value], free: &str) {
        let same = all.iter().find(|fixed| name(fixed) == name(object));
        let Some(same) = same else {
            return;
        };
        let without = |object: &Value| {
            let mut spec = object["spec"].clone();
            if let Some(spec) = spec.as_object_mut() {
                spec.remove(free);
            }
            spec
        };
        if without(same) != without(object) {
            self.invalid(&object["spec"], "must equal the fixed value for this name");
        }
    }
}

pub(super) fn validate_schema(schema: &Value, causes: &mut Vec<Cause>) {
    validate_conditions(schema, causes);
    let spec = &schema["spec"];
    let mut check = Check {
        causes,
        path: "spec".to_owned(),
    };
    let precedence = &spec["matchingPrecedence"];
    check
        .at("matchingPrecedence")
        .range(precedence, 1..=MAX_PRECEDENCE);
    if *precedence == 1 && name(schema) != EXEMPT {
        let detail = "only the schema named 'exempt' may have matchingPrecedence 1";
        check.at("matchingPrecedence").invalid(precedence, detail);
    }
    let method = &spec["distinguisherMethod"];
    if !method.is_null() && !["ByNamespace", "ByUser"].contains(&text(method, &["type"])) {
        let detail = "supported values: \"ByNamespace\", \"ByUser\"";
        check
            .at("distinguisherMethod.type")
            .invalid(&method["type"], detail);
    }
    let level = &spec["priorityLevelConfiguration"]["name"];
    match level.as_str().unwrap_or_default() {
        "" => check
            .at("priorityLevelConfiguration.name")
            .required("must reference a priority level"),
        text if !is_dns_subdomain(text) => check
            .at("priorityLevelConfiguration.name")
            .invalid(level, "must be a DNS subdomain"),
        _ => {}
    }
    for (index, rule) in items(&spec["rules"]).iter().enumerate() {
        validate_rule(rule, &mut check.at(&format!("rules[{index}]")));
    }
    check.fixed(schema, &schemas(), "");
}

fn validate_rule(rule: &Value, check: &mut Check) {
    let subjects = items(&rule["subjects"]);
    if subjects.is_empty() {
        let detail = "subjects must contain at least one value";
        check.at("subjects").required(detail);
    }
    for (index, subject) in subjects.iter().enumerate() {
        validate_subject(subject, &mut check.at(&format!("subjects[{index}]")));
    }
    let resources = items(&rule["resourceRules"]);
    let others = items(&rule["nonResourceRules"]);
    if resources.is_empty() && others.is_empty() {
        check.required("at least one of resourceRules and nonResourceRules has to be non-empty");
    }
    let is_verb = |verb: &str| match VERBS.contains(&verb) {
        true => Ok(()),
        false => Err("must be a verb of the API"),
    };
    for (index, rule) in resources.iter().enumerate() {
        let mut check = check.at(&format!("resourceRules[{index}]"));
        check.at("verbs").list(&rule["verbs"], is_verb);
        check.at("apiGroups").list(&rule["apiGroups"], |_| Ok(()));
        check.at("resources").list(&rule["resources"], |_| Ok(()));
        let namespaces = &rule["namespaces"];
        if !items(namespaces).is_empty() || rule["clusterScope"] != true {
            check
                .at("namespaces")
                .list(namespaces, |name| match is_dns_label(name) {
                    true => Ok(()),
                    false => Err("must be '*' or a DNS label"),
                });
        }
    }
    for (index, rule) in others.iter().enumerate() {
        let mut check = check.at(&format!("nonResourceRules[{index}]"));
        check.at("verbs").list(&rule["verbs"], is_verb);
        check
            .at("nonResourceURLs")
            .list(&rule["nonResourceURLs"], check_path);
    }
}

fn check_path(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') {
        return Err("must start with slash");
    }
    if path.contains(' ') {
        return Err("must not contain white-space");
    }
    if path.contains("//") {
        return Err("must not contain double slash");
    }
    let is_suffix = path.matches('*').count() == 1 && path.ends_with("/*");
    if path.contains('*') && !is_suffix {
        return Err("wildcard can only do suffix matching");
    }
    Ok(())
}

fn validate_subject(subject: &Value, check: &mut Check) {
    let kinds = [
        ("Group", "group"),
        ("ServiceAccount", "serviceAccount"),
        ("User", "user"),
    ];
    let kind = text(subject, &["kind"]);
    if !kinds.iter().any(|(name, _)| *name == kind) {
        let detail = "supported values: \"Group\", \"ServiceAccount\", \"User\"";
        check.at("kind").invalid(&subject["kind"], detail);
        return;
    }
    for (name, key) in kinds {
        let value = &subject[key];
        let mut check = check.at(key);
        match (name == kind, value.is_null()) {
            (true, true) => check.required(&format!("required when subject kind is '{kind}'")),
            (false, false) => {
                check.invalid(value, &format!("forbidden when subject kind is '{kind}'"));
            }
            (false, true) => {}
            (true, false) => {
                let own = text(value, &["name"]);
                if own.is_empty() {
                    check.at("name").required("");
                } else if name == "ServiceAccount" && own != "*" && !is_dns_subdomain(own) {
                    let detail = "must be * or the name of a ServiceAccount";
                    check.at("name").invalid(&value["name"], detail);
                }
                if name == "ServiceAccount" && !is_dns_label(text(value, &["namespace"])) {
                    let detail = "must be the namespace of the ServiceAccount";
                    check.at("namespace").invalid(&value["namespace"], detail);
                }
            }
        }
    }
}

pub(super) fn validate_level(level: &Value, causes: &mut Vec<Cause>) {
    validate_conditions(level, causes);
    let spec = &level["spec"];
    let kind = text(spec, &["type"]);
    let mut check = Check {
        causes,
        path: "spec".to_owned(),
    };
    if !["Exempt", "Limited"].contains(&kind) {
        let detail = "supported values: \"Exempt\", \"Limited\"";
        check.at("type").invalid(&spec["type"], detail);
        return;
    }
    if (name(level) == EXEMPT) != (kind == "Exempt") {
        let detail = "must be 'Exempt' if and only if `name` is 'exempt'";
        check.at("type").invalid(&spec["type"], detail);
    }
    let (own, other) = match kind {
        "Exempt" => ("exempt", "limited"),
        _ => ("limited", "exempt"),
    };
    if !spec[other].is_null() {
        let detail = format!("must be nil if the type is {kind}");
        check.at(other).invalid(&spec[other], &detail);
    }
    let part = &spec[own];
    if part.is_null() {
        if kind == "Limited" {
            let detail = "must not be empty when type is Limited";
            check.at(own).required(detail);
        }
    } else {
        let mut check = check.at(own);
        let shares = &part["nominalConcurrencyShares"];
        check
            .at("nominalConcurrencyShares")
            .range(shares, 0..=i64::from(i32::MAX));
        let percent = &part["lendablePercent"];
        check.at("lendablePercent").range(percent, 0..=100);
        if kind == "Limited" {
            validate_limits(part, &mut check);
        }
    }
    let free = if kind == "Exempt" { "exempt" } else { "" };
    check.fixed(level, &levels(), free);
}

fn validate_limits(part: &Value, check: &mut Check) {
    let percent = &part["borrowingLimitPercent"];
    if !percent.is_null() {
        check
            .at("borrowingLimitPercent")
            .range(percent, 0..=i64::from(i32::MAX));
    }
    let response = &part["limitResponse"];
    let queuing = &response["queuing"];
    let mut check = check.at("limitResponse");
    match text(response, &["type"]) {
        "Reject" if queuing.is_null() => {}
        "Reject" => check
            .at("queuing")
            .invalid(queuing, "must be nil if the type is Reject"),
        "Queue" if queuing.is_null() => check
            .at("queuing")
            .required("must not be empty if the type is Queue"),
        "Queue" => {
            let mut check = check.at("queuing");
            let max = i64::from(i32::MAX);
            let length = &queuing["queueLengthLimit"];
            check.at("queueLengthLimit").range(length, 1..=max);
            check.at("queues").range(&queuing["queues"], 1..=MAX_QUEUES);
            let queues = queuing["queues"].as_i64().unwrap_or_default();
            let hand = &queuing["handSize"];
            let size = hand.as_i64().unwrap_or_default();
            if !(1..=queues).contains(&size) {
                let detail = "must be positive and not greater than queues";
                check.at("handSize").invalid(hand, detail);
            } else if bits(queues, size) > HASH_BITS {
                let detail = "too many combinations of queues for a hash of 60 bits";
                check.at("handSize").invalid(hand, detail);
            }
        }
        _ => {
            let detail = "supported values: \"Queue\", \"Reject\"";
            check.at("type").invalid(&response["type"], detail);
        }
    }
}

/// How many bits are necessary to choose `size` queues, with the same estimate as upstream.
#[expect(clippy::cast_precision_loss, reason = "the numbers are small")]
fn bits(queues: i64, size: i64) -> f64 {
    ((queues as f64).log2() * size as f64).ceil()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(validate: fn(&Value, &mut Vec<Cause>), object: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        validate(object, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    #[test]
    fn own_objects_are_valid_and_fixed() {
        for (mut objects, set, validate) in [
            (
                levels(),
                set_level_defaults as fn(&mut Value),
                validate_level as fn(&Value, &mut Vec<Cause>),
            ),
            (schemas(), set_schema_defaults, validate_schema),
        ] {
            for object in &mut objects {
                let before = object.clone();
                set(object);
                assert_eq!(*object, before);
                assert_eq!(fields(validate, object), Vec::<String>::new());
            }
        }
        let [mut exempt, mut other] = levels();
        exempt["spec"]["exempt"]["lendablePercent"] = 50.into();
        assert!(fields(validate_level, &exempt).is_empty());
        other["spec"]["limited"]["lendablePercent"] = 50.into();
        assert_eq!(fields(validate_level, &other), ["spec"]);
    }

    #[test]
    fn levels_have_to_be_consistent() {
        let check = |limited: Value| {
            let mut level = json!({
                "metadata": {"name": "a"},
                "spec": {"type": "Limited", "limited": limited},
            });
            set_level_defaults(&mut level);
            fields(validate_level, &level)
        };
        let queue =
            |queuing: Value| json!({"limitResponse": {"type": "Queue", "queuing": queuing}});
        assert!(check(queue(json!({}))).is_empty());
        assert!(check(json!({"limitResponse": {"type": "Reject"}})).is_empty());
        let path = "spec.limited.limitResponse";
        for (limited, expected) in [
            (json!({}), format!("{path}.type")),
            (queue(Value::Null), format!("{path}.queuing")),
            (
                queue(json!({"queues": 4, "handSize": 5})),
                format!("{path}.queuing.handSize"),
            ),
            (
                queue(json!({"queues": 1000, "handSize": 8})),
                format!("{path}.queuing.handSize"),
            ),
            (
                json!({"limitResponse": {"type": "Reject"}, "lendablePercent": 101}),
                "spec.limited.lendablePercent".to_owned(),
            ),
        ] {
            assert_eq!(check(limited.clone()), [expected], "{limited}");
        }
    }

    #[test]
    fn schemas_have_to_be_consistent() {
        let check = |change: fn(&mut Value)| {
            let [_, mut schema] = schemas();
            schema["metadata"]["name"] = "a".into();
            change(&mut schema["spec"]);
            fields(validate_schema, &schema)
        };
        assert!(check(|_| {}).is_empty());
        let rule = "spec.rules[0]";
        for (change, expected) in [
            (
                (|spec| spec["matchingPrecedence"] = 1.into()) as fn(&mut Value),
                "spec.matchingPrecedence".to_owned(),
            ),
            (
                |spec| spec["priorityLevelConfiguration"]["name"] = "".into(),
                "spec.priorityLevelConfiguration.name".to_owned(),
            ),
            (
                |spec| spec["rules"][0]["subjects"][0]["user"] = json!({"name": "a"}),
                format!("{rule}.subjects[0].user"),
            ),
            (
                |spec| spec["rules"][0]["resourceRules"][0]["verbs"] = json!(["get", "eat"]),
                format!("{rule}.resourceRules[0].verbs[1]"),
            ),
            (
                |spec| spec["rules"][0]["nonResourceRules"][0]["nonResourceURLs"] = json!(["/a*"]),
                format!("{rule}.nonResourceRules[0].nonResourceURLs[0]"),
            ),
        ] {
            assert_eq!(check(change), [expected]);
        }
    }
}
