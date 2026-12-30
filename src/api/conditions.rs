//! Expressions about requests, in webhooks and policies.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use super::document::{items, text};
use super::error::Cause;
use super::validation::is_qualified_name;
use crate::cel::{self, CALL_LIMIT, Environment, Failure, Field, Object, Program, Type, UNKNOWN};

/// How much the conditions of one webhook or policy may cost for a request.
const LIMIT: u64 = 2_500_000;
const MAX_CONDITIONS: usize = 64;

/// The user that sends a request, and may ask about permissions.
pub(super) const AUTHORIZER: &str = "authorizer";
/// The permission check for what the request itself does.
pub(super) const REQUEST_CHECK: &str = "authorizer.requestResource";

/// Something that must be true, so that a webhook or policy applies to a request.
#[derive(Debug)]
struct Condition {
    name: String,
    program: Program,
}

#[derive(Debug, Default)]
pub(super) struct Conditions(Vec<Condition>);

/// The values of the variables in one request.
pub(super) type Variables = Vec<(&'static str, cel::Value)>;

fn object(name: &str, fields: &[(&str, Type)]) -> Type {
    let fields = fields.iter().map(|(name, kind)| {
        let field = Field {
            name: (*name).to_owned(),
            kind: kind.clone(),
        };
        (Arc::from(*name), field)
    });
    Type::Object(Arc::new(Object {
        name: name.to_owned(),
        fields: fields.collect::<BTreeMap<_, _>>(),
    }))
}

const TEXT: Type = Type::Text(UNKNOWN);

fn texts() -> Type {
    Type::list(TEXT, UNKNOWN)
}

fn map(value: Type) -> Type {
    Type::Map(Arc::new(TEXT), Arc::new(value), UNKNOWN)
}

/// What a request says about itself.
pub(super) fn request_type() -> Type {
    let named =
        |name: &str, last: &str| object(name, &[("group", TEXT), ("version", TEXT), (last, TEXT)]);
    let kind = named("kubernetes.GroupVersionKind", "kind");
    let resource = named("kubernetes.GroupVersionResource", "resource");
    let user = object(
        "kubernetes.UserInfo",
        &[
            ("username", TEXT),
            ("uid", TEXT),
            ("groups", texts()),
            ("extra", map(texts())),
        ],
    );
    object(
        "kubernetes.AdmissionRequest",
        &[
            ("kind", kind.clone()),
            ("resource", resource.clone()),
            ("subResource", TEXT),
            ("requestKind", kind),
            ("requestResource", resource),
            ("requestSubResource", TEXT),
            ("name", TEXT),
            ("namespace", TEXT),
            ("operation", TEXT),
            ("userInfo", user),
            ("dryRun", Type::Bool),
            ("options", Type::Any(UNKNOWN)),
        ],
    )
}

pub(super) fn namespace_type() -> Type {
    let condition = object(
        "kubernetes.NamespaceCondition",
        &[
            ("status", TEXT),
            ("type", TEXT),
            ("lastTransitionTime", Type::Timestamp),
            ("message", TEXT),
            ("reason", TEXT),
        ],
    );
    let metadata = object(
        "kubernetes.NamespaceMetadata",
        &[
            ("name", TEXT),
            ("generateName", TEXT),
            ("namespace", TEXT),
            ("labels", map(TEXT)),
            ("annotations", map(TEXT)),
            ("UID", TEXT),
            ("creationTimestamp", Type::Timestamp),
            ("deletionGracePeriodSeconds", Type::Int),
            ("deletionTimestamp", Type::Timestamp),
            ("generation", Type::Int),
            ("resourceVersion", TEXT),
            ("finalizers", texts()),
        ],
    );
    let spec = object("kubernetes.NamespaceSpec", &[("finalizers", texts())]);
    let status = object(
        "kubernetes.NamespaceStatus",
        &[
            ("conditions", Type::list(condition, UNKNOWN)),
            ("phase", TEXT),
        ],
    );
    let fields = [("metadata", metadata), ("spec", spec), ("status", status)];
    object("kubernetes.Namespace", &fields)
}

/// The variables that expressions about requests can use.
pub(super) fn environment() -> Environment {
    Environment {
        variables: vec![
            ("object", Type::Any(UNKNOWN)),
            ("oldObject", Type::Any(UNKNOWN)),
            ("namespaceObject", namespace_type()),
            ("request", request_type()),
            (
                AUTHORIZER,
                Type::Named("kubernetes.authorization.Authorizer"),
            ),
            (
                REQUEST_CHECK,
                Type::Named("kubernetes.authorization.ResourceCheck"),
            ),
        ],
        objects: &[],
    }
}

impl Conditions {
    /// Compile a list of conditions, and collect what is wrong with it.
    pub(super) fn compile(
        list: &Value,
        environment: &Environment,
        path: &str,
        causes: &mut Vec<Cause>,
    ) -> Self {
        let list = items(list);
        if list.len() > MAX_CONDITIONS {
            causes.push(Cause {
                field: path.to_owned(),
                reason: "FieldValueTooMany",
                message: format!(
                    "Too many: {}: must have at most {MAX_CONDITIONS} items",
                    list.len()
                ),
            });
            return Self::default();
        }
        let mut names = HashSet::new();
        let mut conditions = Vec::new();
        for (index, condition) in list.iter().enumerate() {
            let at = |field: &str| format!("{path}[{index}].{field}");
            let source = text(condition, &["expression"]).trim();
            let name = text(condition, &["name"]);
            if source.is_empty() {
                causes.push(Cause::required(at("expression"), ""));
            } else {
                match compile_as(source, environment, "bool", |kind| {
                    matches!(kind, Type::Bool)
                }) {
                    Ok(program) => conditions.push(Condition {
                        name: name.to_owned(),
                        program,
                    }),
                    Err(detail) => {
                        causes.push(Cause::invalid(at("expression"), &source.into(), &detail));
                    }
                }
            }
            if name.is_empty() {
                causes.push(Cause::required(at("name"), ""));
            } else if !is_qualified_name(name) {
                let detail = "must be a name like those of labels";
                causes.push(Cause::invalid(at("name"), &name.into(), detail));
            } else if !names.insert(name) {
                causes.push(Cause::duplicate(at("name"), name));
            }
        }
        Self(conditions)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether all conditions are true. One that is false decides, even if others fail.
    pub(super) fn match_all(&self, variables: &Variables) -> Result<bool, String> {
        let mut budget = LIMIT;
        let mut errors = Vec::new();
        for condition in &self.0 {
            let (result, cost) = condition.program.evaluate(variables, budget);
            budget = budget.saturating_sub(cost);
            match result {
                Ok(cel::Value::Bool(true)) => {}
                Ok(_) => return Ok(false),
                Err(Failure::Limit) if budget == 0 || cost < CALL_LIMIT => {
                    return Err(
                        "validation failed due to running out of cost budget, no further \
                                validation rules will be run"
                            .to_owned(),
                    );
                }
                Err(error) => errors.push(format!("{:?}: {error}", condition.name)),
            }
        }
        match errors.is_empty() {
            true => Ok(true),
            false => Err(errors.join(", ")),
        }
    }
}

/// Compile an expression whose result must have a type.
pub(super) fn compile_as(
    source: &str,
    environment: &Environment,
    wanted: &str,
    is_wanted: fn(&Type) -> bool,
) -> Result<Program, String> {
    match Program::compile(source, environment) {
        Ok(program) if is_wanted(&program.kind) => Ok(program),
        Ok(program) => Err(format!(
            "must evaluate to {wanted} but got {}",
            program.kind
        )),
        Err(error) => Err(format!("compilation failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn compile(list: &Value) -> (Conditions, Vec<Cause>) {
        let mut causes = Vec::new();
        let conditions = Conditions::compile(list, &environment(), "list", &mut causes);
        (conditions, causes)
    }

    #[test]
    fn conditions_are_checked() {
        let expression = "request.userInfo.groups.exists(group, group == 'a') \
                          && object.metadata.name.startsWith('b') \
                          && authorizer.requestResource.check('get').allowed() \
                          && authorizer.group('').resource('pods').check('list').allowed()";
        let (conditions, causes) = compile(&json!([{"name": "a", "expression": expression}]));
        assert_eq!((conditions.0.len(), causes), (1, Vec::new()));
        for (condition, expected) in [
            (
                json!({"name": "a", "expression": " "}),
                "list[0].expression",
            ),
            (json!({"expression": "true"}), "list[0].name"),
            (json!({"name": "a", "expression": "1"}), "but got int"),
            (json!({"name": "a", "expression": "a"}), "undeclared"),
            (
                json!({"name": "a", "expression": "request.a"}),
                "undefined field",
            ),
        ] {
            let causes = compile(&json!([condition])).1;
            let text = format!("{causes:?}");
            assert!(causes.len() == 1 && text.contains(expected), "{text}");
        }
        let same = json!({"name": "a", "expression": "true"});
        assert_eq!(
            compile(&json!([same, same])).1[0].reason,
            "FieldValueDuplicate"
        );
    }

    #[test]
    fn false_decides() {
        let variables: Variables = vec![("object", cel::Value::from_json(&json!({"a": 1})))];
        let result = |expressions: &[&str]| {
            let list = expressions.iter().enumerate();
            let list =
                list.map(|(index, text)| json!({"name": format!("c{index}"), "expression": text}));
            let (conditions, causes) = compile(&list.collect());
            assert_eq!(causes, []);
            conditions.match_all(&variables)
        };
        assert_eq!(result(&["object.a == 1", "true"]), Ok(true));
        assert_eq!(result(&["object.b == 1", "object.a == 2"]), Ok(false));
        assert!(result(&["object.b == 1"]).is_err_and(|error| error.contains("no such key")));
    }
}
