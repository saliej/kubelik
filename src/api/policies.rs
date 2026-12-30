//! Policies for requests, which are expressions instead of webhooks, and their bindings.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};

use super::Resource;
use super::conditions::{self, AUTHORIZER, Conditions, REQUEST_CHECK, Variables, compile_as};
use super::custom::Types;
use super::document::{items, name, set_default, text};
use super::error::Cause;
use super::registration::{
    set_match_defaults, set_rule_defaults, validate_rules, validate_selectors,
};
use super::schema_types::object_type;
use super::selector::matches_labels;
use super::validation::{is_dns_subdomain, is_qualified_name, one_of};
use super::validations::RESERVED;
use crate::cel::{self, Environment, Failure, Field, Object, Program, Type, UNKNOWN};

const OPERATIONS: [&str; 5] = ["*", "CONNECT", "CREATE", "DELETE", "UPDATE"];
/// Only these requests contain an object that can be changed.
const MUTATING_OPERATIONS: [&str; 3] = ["*", "CREATE", "UPDATE"];
const ACTIONS: [&str; 3] = ["Audit", "Deny", "Warn"];
const REASONS: [&str; 4] = [
    "Forbidden",
    "Invalid",
    "RequestEntityTooLarge",
    "Unauthorized",
];
const MAX_ANNOTATIONS: usize = 20;
const MAX_ANNOTATION_EXPRESSION: usize = 5 * 1024;
/// How many types are compared with the expressions of a policy.
const MAX_TYPES: usize = 10;
/// How many levels the variables that need each other can have together. Each level needs memory on
/// the stack.
const MAX_LEVELS: usize = 150;

const VARIABLES: &str = "variables";
pub(super) const PARAMS: &str = "params";
/// The type of the changes that an apply configuration describes.
const OBJECT: &str = "Object";

#[derive(Debug)]
pub(super) struct Validation {
    pub program: Program,
    /// The expression as the user wrote it.
    pub expression: String,
    pub message: String,
    pub message_program: Option<Program>,
    pub reason: &'static str,
}

#[derive(Debug)]
pub(super) enum Mutation {
    /// The result has the form of an object, of which it only contains the changes.
    Apply(Program),
    /// The result is a list of steps.
    Patch(Program),
}

/// A policy with everything that belongs to it.
#[derive(Debug, Default)]
pub(super) struct Policy {
    pub name: String,
    /// Everything that the user wants from it.
    pub spec: Value,
    pub can_fail: bool,
    pub can_repeat: bool,
    pub conditions: Conditions,
    pub definitions: Arc<Definitions>,
    pub validations: Vec<Validation>,
    /// The keys and values of annotations for the audit log.
    pub annotations: Vec<(String, Program)>,
    pub mutations: Vec<Mutation>,
    /// All bindings that refer to the policy.
    pub bindings: Vec<Value>,
    /// Why the policy cannot be used.
    pub problem: Option<String>,
}

/// The variables of a policy, which its expressions can use.
#[derive(Debug, Default)]
pub(super) struct Definitions(BTreeMap<Arc<str>, Program>);

impl Policy {
    /// Read a policy that was stored. The bindings can belong to others.
    pub(super) fn read(object: &Value, bindings: &[Value]) -> Self {
        let mut causes = Vec::new();
        let name = name(object);
        let mut policy = Self::compile(name, &object["spec"], &mut causes);
        // Possible if an earlier version of the server accepted it.
        policy.problem = causes.first().map(|cause| {
            let Cause { field, message, .. } = cause;
            format!("{field}: {message}")
        });
        let own = bindings.iter();
        let own = own.filter(|binding| text(binding, &["spec", "policyName"]) == name);
        policy.bindings = own.cloned().collect();
        policy.bindings.sort_by(|one, other| {
            let key = |binding: &Value| text(binding, &["metadata", "name"]).to_owned();
            key(one).cmp(&key(other))
        });
        policy
    }

    /// Compile all expressions of a policy, and collect what is wrong with them.
    fn compile(name: &str, spec: &Value, causes: &mut Vec<Cause>) -> Self {
        let has_params = !spec["paramKind"].is_null();
        let mut environment = conditions::environment();
        if has_params {
            let params = (PARAMS, Type::Any(UNKNOWN));
            environment.variables.push(params);
        }
        let path = "spec.matchConditions";
        let conditions = Conditions::compile(&spec["matchConditions"], &environment, path, causes);
        environment.objects = &[OBJECT, cel::PATCH];
        let mut own = BTreeMap::new();
        let mut definitions = BTreeMap::new();
        for (index, variable) in items(&spec["variables"]).iter().enumerate() {
            let at = |field: &str| format!("spec.variables[{index}].{field}");
            let name = text(variable, &["name"]);
            if name.trim().is_empty() {
                causes.push(Cause::required(at("name"), "name is not specified"));
            } else if !is_identifier(name) {
                let detail = "must be a valid CEL identifier";
                causes.push(Cause::invalid(at("name"), &name.into(), detail));
            } else if own.contains_key(name) {
                causes.push(Cause::duplicate(at("name"), name));
            }
            let environment = with_variables(&environment, &own);
            let program = compile(
                variable,
                "expression",
                at("expression"),
                (&environment, "any", |_| true),
                causes,
            );
            if let Some(program) = program {
                own.insert(name.into(), program.kind.clone());
                definitions.insert(name.into(), program);
            } else {
                // Do not complain about everything that uses the variable.
                own.insert(name.into(), Type::Any(UNKNOWN));
            }
        }
        let environment = with_variables(&environment, &own);
        Self {
            name: name.to_owned(),
            spec: spec.clone(),
            can_fail: spec["failurePolicy"] == "Ignore",
            can_repeat: spec["reinvocationPolicy"] == "IfNeeded",
            conditions,
            definitions: Arc::new(Definitions(definitions)),
            validations: compile_validations(spec, &environment, causes),
            annotations: compile_annotations(name, spec, &environment, causes),
            mutations: compile_mutations(spec, &environment, causes),
            bindings: Vec::new(),
            problem: None,
        }
    }
}

fn with_variables(environment: &Environment, own: &BTreeMap<Arc<str>, Type>) -> Environment {
    let fields = own.iter().map(|(name, kind)| {
        let field = Field {
            name: name.to_string(),
            kind: kind.clone(),
        };
        (name.clone(), field)
    });
    let kind = Type::Object(Arc::new(Object {
        name: "kubernetes.variables".to_owned(),
        fields: fields.collect(),
    }));
    let mut environment = environment.clone();
    environment.variables.push((VARIABLES, kind));
    environment
}

/// Compile the expression in a field, if there is one.
fn compile(
    owner: &Value,
    key: &str,
    path: String,
    (environment, wanted, is_wanted): (&Environment, &str, fn(&Type) -> bool),
    causes: &mut Vec<Cause>,
) -> Option<Program> {
    let source = text(owner, &[key]);
    if source.trim().is_empty() {
        causes.push(Cause::required(path, &format!("{key} is not specified")));
        return None;
    }
    match compile_as(source, environment, wanted, is_wanted) {
        Ok(program) => Some(program),
        Err(detail) => {
            causes.push(Cause::invalid(path, &source.into(), &detail));
            None
        }
    }
}

fn is_bool(kind: &Type) -> bool {
    matches!(kind, Type::Bool)
}

fn is_text(kind: &Type) -> bool {
    matches!(kind, Type::Text(_))
}

fn is_text_or_null(kind: &Type) -> bool {
    matches!(kind, Type::Text(_) | Type::Null)
}

fn is_object(kind: &Type) -> bool {
    matches!(kind, Type::Created(name) if &**name == OBJECT)
}

fn is_patch(kind: &Type) -> bool {
    match kind {
        Type::List(item, _) => match &item.kind {
            Type::Created(name) => &**name == cel::PATCH,
            // An empty list.
            other => matches!(other, Type::Any(0)),
        },
        _ => false,
    }
}

fn compile_validations(
    spec: &Value,
    environment: &Environment,
    causes: &mut Vec<Cause>,
) -> Vec<Validation> {
    let mut without_authorizer = environment.clone();
    let variables = &mut without_authorizer.variables;
    variables.retain(|(name, _)| ![AUTHORIZER, REQUEST_CHECK].contains(name));
    let mut result = Vec::new();
    for (index, validation) in items(&spec["validations"]).iter().enumerate() {
        let at = |field: &str| format!("spec.validations[{index}].{field}");
        let program = compile(
            validation,
            "expression",
            at("expression"),
            (environment, "bool", is_bool),
            causes,
        );
        let source = &validation["messageExpression"];
        let message_program = match source.as_str() {
            None | Some("") => None,
            Some(text) if text.trim().is_empty() => {
                let detail = "must be non-empty if specified";
                causes.push(Cause::invalid(at("messageExpression"), source, detail));
                None
            }
            Some(_) => compile(
                validation,
                "messageExpression",
                at("messageExpression"),
                (&without_authorizer, "string", is_text),
                causes,
            ),
        };
        let message = text(validation, &["message"]);
        let detail = match message.trim() {
            "" if !message.is_empty() => Some("must be non-empty if specified"),
            text if text.contains(['\n', '\r']) => Some("must not contain line breaks"),
            _ => None,
        };
        if let Some(detail) = detail {
            causes.push(Cause::invalid(at("message"), &message.into(), detail));
        }
        let key = "reason";
        one_of(validation, &[key], &at(key), &REASONS, causes);
        let reason = text(validation, &[key]);
        let reason = REASONS.into_iter().find(|known| *known == reason);
        result.extend(program.map(|program| Validation {
            program,
            expression: text(validation, &["expression"]).trim().to_owned(),
            message: message.trim().to_owned(),
            message_program,
            reason: reason.unwrap_or("Invalid"),
        }));
    }
    result
}

fn compile_annotations(
    policy: &str,
    spec: &Value,
    environment: &Environment,
    causes: &mut Vec<Cause>,
) -> Vec<(String, Program)> {
    let list = &spec["auditAnnotations"];
    let annotations = items(list);
    if annotations.len() > MAX_ANNOTATIONS {
        let detail = format!("must not have more than {MAX_ANNOTATIONS} auditAnnotations");
        causes.push(Cause::invalid("spec.auditAnnotations", list, &detail));
        return Vec::new();
    }
    let mut keys = HashSet::new();
    let mut result = Vec::new();
    for (index, annotation) in annotations.iter().enumerate() {
        let at = |field: &str| format!("spec.auditAnnotations[{index}].{field}");
        let key = text(annotation, &["key"]);
        if !is_qualified_name(&format!("{policy}/{key}")) {
            let detail = "must be a valid name after the name of the policy and '/'";
            causes.push(Cause::invalid(at("key"), &key.into(), detail));
        } else if !keys.insert(key) {
            causes.push(Cause::duplicate(at("key"), key));
        }
        let field = "valueExpression";
        if text(annotation, &[field]).trim().len() > MAX_ANNOTATION_EXPRESSION {
            let detail = format!("must not exceed {MAX_ANNOTATION_EXPRESSION} bytes in length");
            causes.push(Cause::required(at(field), &detail));
            continue;
        }
        let wanted = (
            environment,
            "string or null",
            is_text_or_null as fn(&Type) -> bool,
        );
        let program = compile(annotation, field, at(field), wanted, causes);
        result.extend(program.map(|program| (key.to_owned(), program)));
    }
    result
}

fn compile_mutations(
    spec: &Value,
    environment: &Environment,
    causes: &mut Vec<Cause>,
) -> Vec<Mutation> {
    let mut result = Vec::new();
    for (index, mutation) in items(&spec["mutations"]).iter().enumerate() {
        let at = |field: &str| format!("spec.mutations[{index}].{field}");
        let kind = text(mutation, &["patchType"]);
        let (own, other) = match kind {
            "JSONPatch" => ("jsonPatch", "applyConfiguration"),
            "ApplyConfiguration" => ("applyConfiguration", "jsonPatch"),
            "" => {
                causes.push(Cause::required(at("patchType"), ""));
                continue;
            }
            other => {
                let known = ["ApplyConfiguration", "JSONPatch"];
                causes.push(Cause::unsupported(at("patchType"), other, &known));
                continue;
            }
        };
        if !mutation[other].is_null() {
            let detail = format!("must not be specified when patchType is {kind}");
            causes.push(Cause::invalid(at(other), &mutation[other], &detail));
        }
        if mutation[own].is_null() {
            let detail = format!("must be specified when patchType is {kind}");
            causes.push(Cause::required(at(own), &detail));
            continue;
        }
        let is_apply = kind == "ApplyConfiguration";
        let wanted = match is_apply {
            true => (environment, OBJECT, is_object as fn(&Type) -> bool),
            false => (
                environment,
                "list(JSONPatch)",
                is_patch as fn(&Type) -> bool,
            ),
        };
        let path = format!("{}.expression", at(own));
        let program = compile(&mutation[own], "expression", path, wanted, causes);
        result.extend(program.map(|program| match is_apply {
            true => Mutation::Apply(program),
            false => Mutation::Patch(program),
        }));
    }
    result
}

fn is_identifier(name: &str) -> bool {
    !RESERVED.contains(&name)
        && !name.starts_with(|first: char| first.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(super) fn set_policy_defaults(policy: &mut Value) {
    let spec = &mut policy["spec"];
    if spec.is_object() {
        set_default(spec, "failurePolicy", "Fail");
        set_criteria_defaults(&mut spec["matchConstraints"]);
    }
}

pub(super) fn set_binding_defaults(binding: &mut Value) {
    if binding["spec"].is_object() {
        set_criteria_defaults(&mut binding["spec"]["matchResources"]);
    }
}

fn set_criteria_defaults(criteria: &mut Value) {
    if criteria.is_object() {
        set_match_defaults(criteria);
        set_rule_defaults(&mut criteria["resourceRules"]);
        set_rule_defaults(&mut criteria["excludeResourceRules"]);
    }
}

pub(super) fn validate_validating(policy: &Value, causes: &mut Vec<Cause>) {
    validate(policy, &OPERATIONS, causes);
    let spec = &policy["spec"];
    let lists = ["validations", "auditAnnotations"];
    if lists.iter().all(|key| items(&spec[*key]).is_empty()) {
        let detail = "validations or auditAnnotations must contain at least one item";
        causes.extend(lists.map(|key| Cause::required(format!("spec.{key}"), detail)));
    }
}

pub(super) fn validate_mutating(policy: &Value, causes: &mut Vec<Cause>) {
    validate(policy, &MUTATING_OPERATIONS, causes);
    let spec = &policy["spec"];
    if items(&spec["mutations"]).is_empty() {
        let detail = "mutations must contain at least one item";
        causes.push(Cause::required("spec.mutations", detail));
    }
    let key = "reinvocationPolicy";
    let path = "spec.reinvocationPolicy";
    if text(spec, &[key]).is_empty() {
        causes.push(Cause::required(path, ""));
    } else {
        one_of(spec, &[key], path, &["IfNeeded", "Never"], causes);
    }
}

fn validate(policy: &Value, operations: &[&str], causes: &mut Vec<Cause>) {
    let spec = &policy["spec"];
    let key = "failurePolicy";
    one_of(
        spec,
        &[key],
        "spec.failurePolicy",
        &["Fail", "Ignore"],
        causes,
    );
    if !spec["paramKind"].is_null() {
        validate_param_kind(&spec["paramKind"], causes);
    }
    let path = "spec.matchConstraints";
    if spec["matchConstraints"].is_null() {
        causes.push(Cause::required(path, ""));
    } else {
        validate_criteria(&spec["matchConstraints"], path, operations, causes);
        if items(&spec["matchConstraints"]["resourceRules"]).is_empty() {
            causes.push(Cause::required(format!("{path}.resourceRules"), ""));
        }
    }
    Policy::compile(name(policy), spec, causes);
}

fn validate_param_kind(kind: &Value, causes: &mut Vec<Cause>) {
    let version_path = "spec.paramKind.apiVersion";
    let api_version = &kind["apiVersion"];
    match api_version.as_str() {
        None | Some("") => causes.push(Cause::required(version_path, "")),
        Some(text) => {
            let (group, version) = text.split_once('/').unwrap_or(("", text));
            let is_group = group.is_empty() || is_dns_subdomain(group);
            if !is_group || !is_letter_label(version) {
                let detail = "must be a version, or a group and a version";
                causes.push(Cause::invalid(version_path, api_version, detail));
            }
        }
    }
    match text(kind, &["kind"]) {
        "" => causes.push(Cause::required("spec.paramKind.kind", "")),
        text if !is_letter_label(&text.to_ascii_lowercase()) => {
            let detail = "may have mixed case, but should otherwise be a DNS label";
            causes.push(Cause::invalid("spec.paramKind.kind", &text.into(), detail));
        }
        _ => {}
    }
}

/// Whether a text is a DNS label that starts with a letter.
fn is_letter_label(text: &str) -> bool {
    super::validation::is_dns_label(text)
        && text.starts_with(|first: char| first.is_ascii_lowercase())
}

/// Check which requests somebody chooses.
fn validate_criteria(criteria: &Value, path: &str, operations: &[&str], causes: &mut Vec<Cause>) {
    let policies = ["Equivalent", "Exact"];
    let field = format!("{path}.matchPolicy");
    one_of(criteria, &["matchPolicy"], &field, &policies, causes);
    validate_selectors(criteria, path, causes);
    for (key, operations) in [
        ("resourceRules", operations),
        ("excludeResourceRules", &OPERATIONS[..]),
    ] {
        let path = format!("{path}.{key}");
        validate_rules(&criteria[key], &path, operations, causes);
        for (index, rule) in items(&criteria[key]).iter().enumerate() {
            let mut names = HashSet::new();
            for (position, name) in items(&rule["resourceNames"]).iter().enumerate() {
                let field = format!("{path}[{index}].resourceNames[{position}]");
                let text = name.as_str().unwrap_or_default();
                if !is_path_segment(text) {
                    let detail = "must be the name of an object";
                    causes.push(Cause::invalid(&field, name, detail));
                }
                if !names.insert(text) {
                    causes.push(Cause::duplicate(field, text));
                }
            }
        }
    }
}

fn is_path_segment(text: &str) -> bool {
    !["", ".", ".."].contains(&text) && !text.contains(['/', '%'])
}

pub(super) fn validate_validating_binding(binding: &Value, causes: &mut Vec<Cause>) {
    validate_binding(binding, &OPERATIONS, causes);
    let path = "spec.validationActions";
    let list = &binding["spec"]["validationActions"];
    let actions = items(list);
    if actions.is_empty() {
        let detail = "at least one validation action is required";
        causes.push(Cause::required(path, detail));
    }
    for (index, action) in actions.iter().enumerate() {
        let field = format!("{path}[{index}]");
        let text = action.as_str().unwrap_or_default();
        if !ACTIONS.contains(&text) {
            causes.push(Cause::unsupported(&field, text, &ACTIONS));
        }
        if actions[..index].contains(action) {
            causes.push(Cause::duplicate(field, text));
        }
    }
    if ["Deny", "Warn"]
        .iter()
        .all(|wanted| actions.iter().any(|action| action == wanted))
    {
        let detail = "must not contain both Deny and Warn (repeating the same validation failure \
                      information in the API response and headers serves no purpose)";
        causes.push(Cause::invalid(path, list, detail));
    }
}

pub(super) fn validate_mutating_binding(binding: &Value, causes: &mut Vec<Cause>) {
    validate_binding(binding, &MUTATING_OPERATIONS, causes);
}

fn validate_binding(binding: &Value, operations: &[&str], causes: &mut Vec<Cause>) {
    let spec = &binding["spec"];
    match text(spec, &["policyName"]) {
        "" => causes.push(Cause::required("spec.policyName", "")),
        name if !is_dns_subdomain(name) => {
            let detail = "must be a lower case name like a DNS name";
            causes.push(Cause::invalid("spec.policyName", &name.into(), detail));
        }
        _ => {}
    }
    if !spec["matchResources"].is_null() {
        let criteria = &spec["matchResources"];
        validate_criteria(criteria, "spec.matchResources", operations, causes);
    }
    let params = &spec["paramRef"];
    if params.is_null() {
        return;
    }
    let (name, selector) = (text(params, &["name"]), &params["selector"]);
    if !name.is_empty() && !is_path_segment(name) {
        let detail = "must be the name of an object";
        causes.push(Cause::invalid("spec.paramRef.name", &name.into(), detail));
    }
    match (name.is_empty(), selector.is_null()) {
        (true, true) => {
            let detail = "one of name or selector must be specified";
            causes.push(Cause::required("spec.paramRef", detail));
        }
        (false, false) => {
            let detail = "name and selector are mutually exclusive";
            for key in ["name", "selector"] {
                causes.push(Cause::forbidden(format!("spec.paramRef.{key}"), detail));
            }
        }
        _ => {}
    }
    if let Err(error) = matches_labels(selector, &Value::Null) {
        causes.push(Cause::invalid("spec.paramRef.selector", selector, &error));
    }
    let key = "parameterNotFoundAction";
    let path = "spec.paramRef.parameterNotFoundAction";
    if text(params, &[key]).is_empty() {
        causes.push(Cause::required(path, ""));
    } else {
        one_of(params, &[key], path, &["Allow", "Deny"], causes);
    }
}

/// The types that a policy is about, as far as its rules name them.
fn subjects(spec: &Value, types: &Types) -> Vec<&'static Resource> {
    let mut result: Vec<&'static Resource> = Vec::new();
    for rule in items(&spec["matchConstraints"]["resourceRules"]) {
        let list = |key: &str| {
            let list = items(&rule[key]).iter().filter_map(Value::as_str);
            let mut list: Vec<_> = list.collect();
            list.sort_unstable();
            list
        };
        let (groups, versions) = (list("apiGroups"), list("apiVersions"));
        if groups.contains(&"*") || versions.contains(&"*") {
            continue;
        }
        for group in groups {
            for version in &versions {
                for plural in list("resources") {
                    let found = types.find(group, version, plural);
                    let is_new = |new: &&'static Resource| {
                        !result.iter().any(|known| std::ptr::eq(*known, *new))
                    };
                    if let Some(found) = found.filter(is_new) {
                        result.push(found);
                    }
                    if result.len() == MAX_TYPES {
                        return result;
                    }
                }
            }
        }
    }
    result.sort_by_key(|resource| (resource.group, resource.version(), resource.kind));
    result
}

/// Compare the expressions of a policy with the types that it is about. Returns a warning for each
/// expression that cannot work.
pub(super) fn check_types(spec: &Value, types: &Types) -> Vec<Value> {
    let params = &spec["paramKind"];
    let params = (!params.is_null()).then(|| {
        let found = types.find_kind(text(params, &["apiVersion"]), text(params, &["kind"]));
        let kind = found.and_then(|resource| object_type(resource, types).ok());
        kind.unwrap_or(Type::Any(UNKNOWN))
    });
    let environments: Vec<_> = subjects(spec, types)
        .into_iter()
        .filter_map(|resource| {
            let own = object_type(resource, types).ok()?;
            let mut environment = conditions::environment();
            for (name, kind) in &mut environment.variables {
                if ["object", "oldObject"].contains(name) {
                    kind.clone_from(&own);
                }
            }
            let params = params.iter().map(|kind| (PARAMS, kind.clone()));
            environment.variables.extend(params);
            environment.objects = &[OBJECT, cel::PATCH];
            let mut variables = BTreeMap::new();
            for variable in items(&spec["variables"]) {
                let environment = with_variables(&environment, &variables);
                let program = Program::compile(text(variable, &["expression"]), &environment);
                let kind = program.map_or(Type::Any(UNKNOWN), |program| program.kind);
                variables.insert(text(variable, &["name"]).into(), kind);
            }
            Some((resource, with_variables(&environment, &variables)))
        })
        .collect();
    let mut warnings = Vec::new();
    for (index, validation) in items(&spec["validations"]).iter().enumerate() {
        for key in ["expression", "messageExpression"] {
            let source = text(validation, &[key]);
            if source.trim().is_empty() {
                continue;
            }
            let problems = environments.iter().filter_map(|(resource, environment)| {
                let error = Program::compile(source, environment).err()?;
                let (group, version) = (resource.group, resource.version());
                let kind = resource.kind;
                Some(format!(
                    "{group}/{version}, Kind={kind}: compilation failed: {error}\n"
                ))
            });
            let problems: Vec<_> = problems.collect();
            if !problems.is_empty() {
                warnings.push(json!({
                    "fieldRef": format!("spec.validations[{index}].{key}"),
                    "warning": problems.join("\n"),
                }));
            }
        }
    }
    warnings
}

/// The state of the expressions of a policy for one request.
#[derive(Clone)]
pub(super) struct Evaluation(Arc<Shared>);

struct Shared {
    definitions: Arc<Definitions>,
    /// Everything except the variables of the policy.
    known: Variables,
    progress: Mutex<Progress>,
}

struct Progress {
    /// What the expressions may still cost.
    budget: u64,
    /// Levels of variables that are being evaluated at the moment.
    levels: usize,
    /// Each variable is only evaluated once.
    values: BTreeMap<Arc<str>, Result<cel::Value, Failure>>,
}

impl std::fmt::Debug for Evaluation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Evaluation")
    }
}

impl Evaluation {
    pub(super) fn new(policy: &Policy, known: Variables, budget: u64) -> Self {
        Self(Arc::new(Shared {
            definitions: policy.definitions.clone(),
            known,
            progress: Mutex::new(Progress {
                budget,
                levels: 0,
                values: BTreeMap::new(),
            }),
        }))
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        let progress = self.0.progress.lock();
        progress.unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn is_exhausted(&self) -> bool {
        self.progress().budget == 0
    }

    pub(super) fn evaluate(&self, program: &Program) -> Result<cel::Value, Failure> {
        let budget = self.progress().budget;
        let mut variables = self.0.known.clone();
        variables.push((VARIABLES, cel::Value::Host(Arc::new(self.clone()))));
        let (result, cost) = program.evaluate(&variables, budget);
        let mut progress = self.progress();
        progress.budget = progress.budget.saturating_sub(cost);
        if result == Err(Failure::Limit) && budget < cel::CALL_LIMIT {
            progress.budget = 0;
        }
        result
    }
}

impl cel::Host for Evaluation {
    fn type_name(&self) -> &'static str {
        "kubernetes.variables"
    }

    fn call(&self, function: &str, _: &[cel::Value]) -> Result<cel::Value, String> {
        Err(format!("no such overload: {function}"))
    }

    fn field(&self, name: &str) -> Result<cel::Value, Failure> {
        let missing = || Failure::Error(format!("no such key: {name}"));
        let (name, program) = self
            .0
            .definitions
            .0
            .get_key_value(name)
            .ok_or_else(missing)?;
        let levels = program.depth() + 1;
        {
            let mut progress = self.progress();
            if let Some(value) = progress.values.get(name) {
                return value.clone();
            }
            if progress.levels + levels > MAX_LEVELS {
                let message = format!("variable '{name}' depends on too many others");
                return Err(Failure::Error(message));
            }
            progress.levels += levels;
        }
        let result = self.evaluate(program).map_err(|error| match error {
            Failure::Limit => Failure::Limit,
            Failure::Error(message) => Failure::Error(format!(
                "composited variable \"{name}\" fails to evaluate: {message}"
            )),
        });
        let mut progress = self.progress();
        progress.levels -= levels;
        progress.values.insert(name.clone(), result.clone());
        result
    }
}
