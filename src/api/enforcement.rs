//! Applies policies to requests.

use std::sync::Arc;

use serde_json::{Value, json};
use tracing::info;

use super::admission::{Attributes, Finish, Progress, Step};
use super::conditions;
use super::document::{at, items, name, text};
use super::error::Cause;
use super::fields::{self, Shape};
use super::policies::{self, Evaluation, Mutation, PARAMS, Policy};
use super::selector::matches_labels;
use super::{
    ApiError, Filter, MUTATING_POLICIES, MUTATING_POLICY_BINDINGS, NAMESPACES, Part, Registry,
    Resource, Scope, VALIDATING_POLICIES, VALIDATING_POLICY_BINDINGS, patch, schema,
};
use crate::auth::access::{Action, Target};
use crate::cel::{self, Failure};
use crate::datastore::MAX_SIZE;

/// How much the expressions of a policy may cost for one request and one parameter.
const BUDGET: u64 = 10_000_000;
/// Failures of validations in one event of the audit log.
const MAX_AUDITED: usize = 50;
const MAX_MESSAGE: usize = 5 * 1024;
const EXHAUSTED: &str =
    "validation failed due to running out of cost budget, no further validation rules will be run";

/// A policy that applies to a request, because of a binding.
struct Invocation {
    policy: Arc<Policy>,
    binding: usize,
    /// The type in the version that the policy knows.
    resource: &'static Resource,
    /// Null if the policy has no parameters.
    param: Value,
}

/// Why a policy does not allow a request.
struct Refusal {
    policy: String,
    binding: Option<String>,
    message: String,
    /// Empty if the policy itself is wrong.
    reason: &'static str,
}

impl Invocation {
    fn binding(&self) -> &Value {
        &self.policy.bindings[self.binding]
    }

    /// The same for each evaluation of the same policy with the same parameter.
    fn key(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.policy.name,
            name(self.binding()),
            text(&self.param, &["metadata", "namespace"]),
            name(&self.param)
        )
    }

    fn refuse(&self, message: String, reason: &'static str) -> Refusal {
        Refusal {
            policy: self.policy.name.clone(),
            binding: Some(name(self.binding()).to_owned()),
            message,
            reason,
        }
    }
}

/// The refusal because of a wrong configuration, unless the policy may fail.
fn misconfigured(
    policy: &Policy,
    binding: Option<&str>,
    error: &str,
) -> Option<Result<Invocation, Refusal>> {
    let what = binding.map_or("policy", |_| "binding");
    if policy.can_fail {
        info!("cannot use {what} of {:?}: {error}", policy.name);
        return None;
    }
    Some(Err(Refusal {
        policy: policy.name.clone(),
        binding: binding.map(str::to_owned),
        message: format!("failed to configure {what}: {error}"),
        reason: "",
    }))
}

/// The form of a requested object, and its old form, in the version that a policy knows.
struct Subject {
    question: Value,
    new: Value,
    old: Value,
}

/// An error while an expression is evaluated.
fn describe_failure(source: &str, error: &Failure) -> String {
    format!("expression '{source}' resulted in error: {error}")
}

impl Attributes<'_> {
    /// Policies cannot refuse changes of policies, so that a broken one can always be repaired.
    fn is_about_policy(&self) -> bool {
        let resources = [
            &MUTATING_POLICIES,
            &MUTATING_POLICY_BINDINGS,
            &VALIDATING_POLICIES,
            &VALIDATING_POLICY_BINDINGS,
        ];
        resources
            .iter()
            .any(|resource| self.scope.resource.is(resource))
    }

    /// The version of the type in which criteria choose this request, if they do.
    fn choose(
        &self,
        registry: &Registry,
        criteria: &Value,
        object: Option<&Value>,
    ) -> Result<Option<&'static Resource>, ApiError> {
        let own = self.scope.resource;
        if criteria.is_null() {
            return Ok(Some(own));
        }
        let is_exact = criteria["matchPolicy"] == "Exact";
        let select = |rules: &str| self.select(registry, &criteria[rules], is_exact);
        if select("excludeResourceRules").is_some() {
            return Ok(None);
        }
        let selected = match items(&criteria["resourceRules"]) {
            [] => Some(own),
            _ => select("resourceRules"),
        };
        if selected.is_none()
            || !self.selects_object(&criteria["objectSelector"], object)
            || !self.selects_namespace(registry, &criteria["namespaceSelector"], object)?
        {
            return Ok(None);
        }
        Ok(selected)
    }
}

impl Registry {
    /// Whether one of these policies could be about a request. This is cheap.
    pub(super) fn has_policy(&self, policies: &[Arc<Policy>], request: &Attributes) -> bool {
        !request.is_about_policy()
            && policies.iter().any(|policy| {
                let criteria = &policy.spec["matchConstraints"];
                let is_exact = criteria["matchPolicy"] == "Exact";
                let rules = &criteria["resourceRules"];
                !policy.bindings.is_empty() && request.select(self, rules, is_exact).is_some()
            })
    }

    /// Find the policies for a request, with the bindings and parameters that apply.
    fn invocations(
        &self,
        policies: &[Arc<Policy>],
        request: &Attributes,
        object: Option<&Value>,
    ) -> Vec<Result<Invocation, Refusal>> {
        let mut result = Vec::new();
        if request.is_about_policy() {
            return result;
        }
        for policy in policies.iter().filter(|policy| !policy.bindings.is_empty()) {
            let criteria = &policy.spec["matchConstraints"];
            let resource = match request.choose(self, criteria, object) {
                Ok(Some(resource)) => resource,
                Ok(None) => continue,
                Err(error) => {
                    result.extend(misconfigured(policy, None, &error.message));
                    continue;
                }
            };
            let kind = match self.param_type(&policy.spec) {
                Ok(kind) => kind,
                Err(error) => {
                    result.extend(misconfigured(policy, None, &error));
                    continue;
                }
            };
            for (index, binding) in policy.bindings.iter().enumerate() {
                let spec = &binding["spec"];
                let params = match request.choose(self, &spec["matchResources"], object) {
                    Ok(Some(_)) => self.params(kind, &spec["paramRef"], request.namespace()),
                    Ok(None) => continue,
                    Err(error) => Err(error.message),
                };
                match params {
                    Ok(params) => result.extend(params.into_iter().map(|param| {
                        Ok(Invocation {
                            policy: policy.clone(),
                            binding: index,
                            resource,
                            param,
                        })
                    })),
                    Err(error) => {
                        result.extend(misconfigured(policy, Some(name(binding)), &error));
                    }
                }
            }
        }
        result
    }

    /// The type of the parameters of a policy, if it has any.
    fn param_type(&self, spec: &Value) -> Result<Option<&'static Resource>, String> {
        let kind = &spec["paramKind"];
        if kind.is_null() {
            return Ok(None);
        }
        let (api_version, kind) = (text(kind, &["apiVersion"]), text(kind, &["kind"]));
        let found = self.types().find_kind(api_version, kind);
        let missing = || {
            format!("failed to find resource referenced by paramKind: '{api_version}, Kind={kind}'")
        };
        found.map(Some).ok_or_else(missing)
    }

    /// The parameters that a binding refers to. A null stands for no parameters.
    fn params(
        &self,
        kind: Option<&'static Resource>,
        reference: &Value,
        namespace: &str,
    ) -> Result<Vec<Value>, String> {
        let Some(resource) = kind.filter(|_| !reference.is_null()) else {
            return Ok(vec![Value::Null]);
        };
        let wanted = text(reference, &["namespace"]);
        let namespace = match (resource.namespaced, wanted, namespace) {
            (true, "", "") => {
                return Err(
                    "cannot use namespaced paramRef in policy binding that matches cluster-scoped \
                     resources"
                        .to_owned(),
                );
            }
            (true, "", own) => Some(own.to_owned()),
            (true, wanted, _) => Some(wanted.to_owned()),
            (false, "", _) => None,
            (false, ..) => {
                return Err(
                    "paramRef.namespace must not be provided for a cluster-scoped `paramKind`"
                        .to_owned(),
                );
            }
        };
        let scope = Scope {
            resource,
            namespace,
        };
        let name = text(reference, &["name"]);
        let params = if name.is_empty() {
            let (mut list, _) = self
                .list(&scope, &Filter::default())
                .map_err(|error| error.message)?;
            let selector = &reference["selector"];
            list.retain(|param| {
                let labels = at(param, &["metadata", "labels"]);
                matches_labels(selector, labels).unwrap_or(false)
            });
            list
        } else {
            match self.get(&scope, name) {
                Ok(param) => vec![param],
                Err(error) if error.code == 404 => Vec::new(),
                Err(error) => return Err(error.message),
            }
        };
        if params.is_empty() && reference["parameterNotFoundAction"] == "Deny" {
            return Err(
                "no params found for policy binding with `Deny` parameterNotFoundAction".to_owned(),
            );
        }
        Ok(params)
    }

    fn subject(
        &self,
        request: &Attributes,
        resource: &'static Resource,
        object: Option<&Value>,
    ) -> Result<Subject, String> {
        let present = |object: Option<&Value>| match object {
            Some(object) => self
                .convert(request.scope.resource, resource, object.clone())
                .map_err(|error| format!("failed to convert object version: {}", error.message)),
            None => Ok(Value::Null),
        };
        Ok(Subject {
            question: request.describe(self, resource),
            new: present(object)?,
            old: present(request.old)?,
        })
    }

    /// Prepare the evaluation of a policy. `None` if its conditions are not true, which only
    /// matter in the beginning.
    fn prepare(
        &self,
        invocation: &Invocation,
        request: &Attributes,
        subject: &Subject,
        (namespace, is_beginning): (&cel::Value, bool),
    ) -> Result<Option<Evaluation>, String> {
        let policy = &invocation.policy;
        if let Some(problem) = &policy.problem {
            return Err(problem.clone());
        }
        let mut variables = self.variables(request, &subject.question, &subject.new, &subject.old);
        if !policy.spec["paramKind"].is_null() {
            variables.push((PARAMS, cel::Value::from_json(&invocation.param)));
        }
        if is_beginning && !policy.conditions.match_all(&variables)? {
            return Ok(None);
        }
        for (name, value) in &mut variables {
            if *name == "namespaceObject" {
                value.clone_from(namespace);
            }
        }
        Ok(Some(Evaluation::new(policy, variables, BUDGET)))
    }

    /// The namespace of a request in the form for expressions.
    fn namespace_of(&self, request: &Attributes) -> Result<cel::Value, ApiError> {
        let namespace = request.namespace();
        if namespace.is_empty() || request.scope.resource.is(&NAMESPACES) {
            return Ok(cel::Value::Null);
        }
        let scope = Scope {
            resource: &NAMESPACES,
            namespace: None,
        };
        let namespace = self.get(&scope, namespace)?;
        Ok(cel::Value::typed(&namespace, &conditions::namespace_type()))
    }

    /// Add the annotations of a policy to the audit log. Returns errors, which matter even without
    /// a log.
    fn annotate(&self, policy: &Policy, evaluation: &Evaluation) -> Vec<String> {
        let notes = &self.requester.notes;
        if policy.can_fail && !notes.is_used() {
            return Vec::new();
        }
        let mut errors = Vec::new();
        for (key, program) in &policy.annotations {
            match evaluation.evaluate(program) {
                Ok(cel::Value::Text(text, _)) if !text.trim().is_empty() => {
                    notes.append(format!("{}/{key}", policy.name), text.trim());
                }
                Ok(_) => {}
                Err(error) => errors.push(describe_failure(key, &error)),
            }
        }
        if policy.can_fail {
            errors.clear();
        }
        errors
    }

    /// Ask validating policies whether they allow a request.
    pub(super) fn enforce(
        &self,
        policies: &[Arc<Policy>],
        request: &Attributes,
        object: Option<&Value>,
        warnings: &mut Vec<String>,
    ) -> Result<(), ApiError> {
        let invocations = self.invocations(policies, request, object);
        if invocations.is_empty() {
            return Ok(());
        }
        let namespace = self.namespace_of(request)?;
        let (mut first, mut audited) = (None, Vec::new());
        for invocation in invocations {
            let invocation = match invocation {
                Ok(invocation) => invocation,
                Err(refusal) => {
                    first.get_or_insert(refusal);
                    continue;
                }
            };
            let subject = self.subject(request, invocation.resource, object);
            let evaluation = subject.and_then(|subject| {
                self.prepare(&invocation, request, &subject, (&namespace, true))
            });
            let (failures, broken) = match evaluation {
                Ok(None) => continue,
                Ok(Some(evaluation)) => (
                    find_failures(&invocation.policy, &evaluation),
                    self.annotate(&invocation.policy, &evaluation),
                ),
                Err(error) if invocation.policy.can_fail => {
                    info!("policy {:?} failed: {error}", invocation.policy.name);
                    continue;
                }
                Err(error) => (vec![(0, error, "Invalid")], Vec::new()),
            };
            let (policy, binding) = (&invocation.policy.name, name(invocation.binding()));
            let actions = items(&invocation.binding()["spec"]["validationActions"]);
            for (index, message, reason) in failures {
                let warning = format!(
                    "Validation failed for ValidatingAdmissionPolicy '{policy}' with binding \
                     '{binding}': {message}"
                );
                if actions.iter().any(|action| action == "Audit") {
                    info!("{warning}");
                    audited.push(json!({
                        "message": message,
                        "policy": policy,
                        "binding": binding,
                        "expressionIndex": index,
                        "validationActions": actions,
                    }));
                }
                if actions.iter().any(|action| action == "Warn") {
                    warnings.push(warning);
                }
                if actions.iter().any(|action| action == "Deny") {
                    first.get_or_insert_with(|| invocation.refuse(message, reason));
                }
            }
            for error in broken {
                first.get_or_insert_with(|| invocation.refuse(error, "Invalid"));
            }
        }
        if !audited.is_empty() {
            // Too many would not fit.
            audited.truncate(MAX_AUDITED);
            let failures = Value::from(audited).to_string();
            let key = "validation.policy.admission.k8s.io/validation_failure";
            self.requester.notes.annotate(key, failures);
        }
        let Some(refusal) = first else {
            return Ok(());
        };
        let Refusal {
            policy, message, ..
        } = refusal;
        let message = match refusal.binding {
            Some(binding) => format!(
                "ValidatingAdmissionPolicy '{policy}' with binding '{binding}' denied request: \
                 {message}"
            ),
            None => format!("ValidatingAdmissionPolicy '{policy}' denied request: {message}"),
        };
        let mut error = ApiError::forbidden(request.scope.resource, request.name, &message);
        (error.code, error.reason) = match refusal.reason {
            "Forbidden" => (403, "Forbidden"),
            "Unauthorized" => (401, "Unauthorized"),
            "RequestEntityTooLarge" => (413, "RequestEntityTooLarge"),
            _ => (422, "Invalid"),
        };
        if let Some(details) = &mut error.details {
            details["causes"] = json!([{"message": message}]);
        }
        Err(error)
    }

    /// Let policies change an object.
    pub(super) fn mutate_with_policies(
        &self,
        policies: &[Arc<Policy>],
        request: &Attributes,
        object: Option<&mut Value>,
        (progress, is_repetition): (&mut Progress, bool),
        finish: Finish,
    ) -> Result<(), ApiError> {
        let Some(object) = object else {
            return Ok(());
        };
        let mut refusals = Vec::new();
        for invocation in self.invocations(policies, request, Some(object)) {
            let invocation = match invocation {
                Ok(invocation) => invocation,
                Err(refusal) => {
                    refusals.push(refusal);
                    continue;
                }
            };
            let step = Step::Policy(invocation.key());
            if is_repetition && !progress.repeated.contains(&step) {
                continue;
            }
            let (is_different, others) =
                self.mutate_with_policy(&invocation, request, object, finish)?;
            refusals.extend(others);
            progress.add(step, is_different, invocation.policy.can_repeat);
        }
        refused(request, &refusals)
    }

    /// Let a policy change an object. Returns whether it is different, and what went wrong.
    fn mutate_with_policy(
        &self,
        invocation: &Invocation,
        request: &Attributes,
        object: &mut Value,
        finish: Finish,
    ) -> Result<(bool, Vec<Refusal>), ApiError> {
        let policy = &invocation.policy;
        let namespace = self.namespace_of(request)?;
        let mut is_changed = false;
        let mut refusals = Vec::new();
        let mut refuse = |error: String| {
            info!("policy {:?} failed: {error}", policy.name);
            if !policy.can_fail {
                refusals.push(invocation.refuse(error, "Invalid"));
            }
        };
        if let Some(problem) = &policy.problem {
            refuse(problem.clone());
            return Ok((false, refusals));
        }
        for (index, mutation) in policy.mutations.iter().enumerate() {
            let subject = self.subject(request, invocation.resource, Some(object));
            let context = (&namespace, index == 0);
            let evaluation =
                subject.and_then(|subject| self.prepare(invocation, request, &subject, context));
            let evaluation = match evaluation {
                Ok(Some(evaluation)) => evaluation,
                Ok(None) => break,
                Err(error) => {
                    refuse(error);
                    break;
                }
            };
            let result = evaluate_mutation(mutation, &evaluation).and_then(|change| {
                let target = (request, invocation.resource);
                self.apply_mutation(target, (mutation, &change), object, finish)
            });
            match result {
                Ok(is_different) => is_changed |= is_different,
                Err(error) => refuse(error),
            }
        }
        Ok((is_changed, refusals))
    }

    fn apply_mutation(
        &self,
        (request, resource): (&Attributes, &'static Resource),
        (mutation, change): (&Mutation, &Value),
        object: &mut Value,
        finish: Finish,
    ) -> Result<bool, String> {
        let apply = |object: &mut Value| match mutation {
            Mutation::Apply(_) => self.merge_configuration(request, resource, object, change),
            Mutation::Patch(_) => match patch::json(object, change) {
                // The policy does not want to change such an object.
                Err(problem) if problem.is_test => Ok(()),
                other => other.map_err(|problem| format!("JSON Patch: {}", problem.message)),
            },
        };
        let before = object.clone();
        let result = self.edit(
            request,
            resource,
            object,
            &|object| apply(object).map_err(ApiError::bad_request),
            // The policy is not responsible for unknown fields that were there before.
            &|object| finish(object, Some(&before)),
        );
        result.map_err(|error| error.message)
    }

    /// Put the fields that a policy wants into an object.
    fn merge_configuration(
        &self,
        request: &Attributes,
        resource: &'static Resource,
        object: &mut Value,
        config: &Value,
    ) -> Result<(), String> {
        let rules = self.rules(resource).map_err(|error| error.message)?;
        let shape = match (request.kind, rules.schema()) {
            (None, Some(schema)) => Some(Shape::Custom(schema, true)),
            (None, None) => Shape::root(&schema::message_name(
                resource.group,
                resource.version(),
                resource.kind,
            )),
            (Some((group, version, kind)), _) => {
                Shape::root(&schema::message_name(group, version, kind))
            }
        };
        let shape = shape.ok_or("the type of the object is unknown")?;
        let atomic = fields::find_atomic(shape, config)
            .map_err(|error| format!("failed to convert patch object to typed object: {error}"))?;
        if !atomic.is_empty() {
            return Err(format!(
                "invalid ApplyConfiguration: may not mutate atomic arrays, maps or structs: {}",
                atomic.join(", ")
            ));
        }
        let merged = fields::merge(shape, object, config);
        *object = merged.map_err(|error| format!("error applying patch: {error}"))?;
        Ok(())
    }

    /// Whoever writes a policy or binding decides with it about the content of its parameters, so
    /// that this is only possible for those who may read them.
    pub(super) fn check_param_access(
        &self,
        resource: &Resource,
        new: &Value,
        old: Option<&Value>,
        causes: &mut Vec<Cause>,
    ) -> Result<(), ApiError> {
        let is_binding = if resource.is(&VALIDATING_POLICIES) || resource.is(&MUTATING_POLICIES) {
            false
        } else if resource.is(&VALIDATING_POLICY_BINDINGS) || resource.is(&MUTATING_POLICY_BINDINGS)
        {
            true
        } else {
            return Ok(());
        };
        let key = if is_binding { "paramRef" } else { "paramKind" };
        let wanted = &new["spec"][key];
        let is_known = old.is_some_and(|old| {
            old["spec"][key] == *wanted && old["spec"]["policyName"] == new["spec"]["policyName"]
        });
        if wanted.is_null() || is_known {
            return Ok(());
        }
        let policy;
        let spec = if is_binding {
            let resource = if resource.is(&VALIDATING_POLICY_BINDINGS) {
                &VALIDATING_POLICIES
            } else {
                &MUTATING_POLICIES
            };
            let scope = Scope {
                resource,
                namespace: None,
            };
            policy = match self.get(&scope, text(new, &["spec", "policyName"])) {
                Ok(policy) => policy,
                Err(error) if error.code == 404 => Value::Null,
                Err(error) => return Err(error),
            };
            &policy["spec"]
        } else {
            &new["spec"]
        };
        let (verb, namespace, name) = match (is_binding, text(wanted, &["name"])) {
            (true, "") => ("list", text(wanted, &["namespace"]), ""),
            (true, name) => ("get", text(wanted, &["namespace"]), name),
            (false, _) => ("get", "", ""),
        };
        let action = match self.param_type(spec) {
            Ok(Some(kind)) => Action::on(verb, kind, namespace, name),
            // Everything is possible, because the type can exist later.
            _ => Action {
                verb: verb.to_owned(),
                target: Target::Resource {
                    group: "*".to_owned(),
                    resource: "*".to_owned(),
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                },
            },
        };
        let requester = &self.requester;
        let user = &requester.identity.user;
        if !requester
            .authorizer
            .is_allowed(self, &requester.identity, &action)?
        {
            let detail = match is_binding {
                true => format!(
                    "user {user} does not have {verb:?} permission on the object referenced by \
                     paramRef"
                ),
                false => format!(
                    "user {user} must have {verb:?} permission on all objects of the referenced \
                     paramKind"
                ),
            };
            causes.push(Cause::forbidden(format!("spec.{key}"), &detail));
        }
        Ok(())
    }

    /// Say in the status of a policy whether its expressions fit the types that it is about.
    pub(super) fn describe_policy(&self, resource: &Resource, part: Part, policy: &mut Value) {
        if !resource.is(&VALIDATING_POLICIES) || part != Part::Main {
            return;
        }
        let warnings = policies::check_types(&policy["spec"], &self.types());
        let generation = policy["metadata"]["generation"].clone();
        if !policy["status"].is_object() {
            policy["status"] = json!({});
        }
        policy["status"]["observedGeneration"] = generation;
        policy["status"]["typeChecking"] = match warnings.is_empty() {
            true => json!({}),
            false => json!({"expressionWarnings": warnings}),
        };
    }
}

/// Evaluate the validations of a policy. Returns the number, a message, and a reason for each that
/// fails.
fn find_failures(policy: &Policy, evaluation: &Evaluation) -> Vec<(usize, String, &'static str)> {
    let mut failures = Vec::new();
    for (index, validation) in policy.validations.iter().enumerate() {
        match evaluation.evaluate(&validation.program) {
            Ok(cel::Value::Bool(true)) => {}
            Err(_) if policy.can_fail => {}
            Err(Failure::Limit) if evaluation.is_exhausted() => {
                return vec![(index, EXHAUSTED.to_owned(), "Invalid")];
            }
            Err(error) => {
                let message = describe_failure(&validation.expression, &error);
                failures.push((index, message, "Invalid"));
            }
            Ok(_) => {
                let program = validation.message_program.as_ref();
                let own = program.and_then(|program| match evaluation.evaluate(program) {
                    Ok(cel::Value::Text(text, _)) => Some(text.trim().to_owned()),
                    _ => None,
                });
                let is_usable = |text: &String| text.len() <= MAX_MESSAGE && !text.contains('\n');
                let message = [own.filter(is_usable), Some(validation.message.clone())]
                    .into_iter()
                    .flatten()
                    .find(|message| !message.is_empty());
                let message = message
                    .unwrap_or_else(|| format!("failed expression: {}", validation.expression));
                failures.push((index, message, validation.reason));
            }
        }
    }
    failures
}

fn evaluate_mutation(mutation: &Mutation, evaluation: &Evaluation) -> Result<Value, String> {
    let (Mutation::Apply(program) | Mutation::Patch(program)) = mutation;
    let result = evaluation.evaluate(program);
    let json = result.and_then(|value| value.to_json(&mut MAX_SIZE.clone()));
    json.map_err(|error| match evaluation.is_exhausted() {
        true => EXHAUSTED.to_owned(),
        false => format!("the expression resulted in error: {error}"),
    })
}

/// The answer to a client whose request mutating policies refused.
fn refused(request: &Attributes, refusals: &[Refusal]) -> Result<(), ApiError> {
    let Some(first) = refusals.first() else {
        return Ok(());
    };
    let messages = refusals.iter().map(|refusal| {
        let Refusal {
            policy, message, ..
        } = refusal;
        match &refusal.binding {
            Some(binding) => {
                format!("policy '{policy}' with binding '{binding}' denied request: {message}")
            }
            None => format!("policy {policy:?} denied request: {message}"),
        }
    });
    let messages: Vec<_> = messages.collect();
    let mut error = ApiError::forbidden(request.scope.resource, request.name, "");
    error.message.clone_from(&messages[0]);
    if !first.reason.is_empty() {
        error.reason = first.reason;
    }
    if let Some(details) = &mut error.details {
        let causes = messages.iter().map(|message| json!({"message": message}));
        details["causes"] = causes.collect();
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::super::Requester;
    use super::super::{CLUSTER_ROLE_BINDINGS, CLUSTER_ROLES};
    use super::*;
    use crate::api::FieldValidation;
    use crate::audit::Notes;
    use crate::auth::Identity;
    use crate::datastore::Store;

    #[test]
    fn writers_can_read_the_parameters() {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let create = |registry: &Registry, resource, document| {
            let scope = Scope {
                resource,
                namespace: None,
            };
            registry.create(&scope, document, FieldValidation::Strict)
        };
        let requester = Requester {
            identity: Arc::new(Identity::new("jane".to_owned(), Vec::new())),
            authorizer: Arc::default(),
            notes: Notes::default(),
            is_internal: false,
        };
        let jane = registry.for_client("test", requester);
        let policy = json!({
            "metadata": {"name": "a"},
            "spec": {
                "paramKind": {"apiVersion": "v1", "kind": "Secret"},
                "matchConstraints": {"resourceRules": [{
                    "operations": ["*"],
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods"],
                }]},
                "validations": [{"expression": "true"}],
            },
        });
        let binding = |name: &str| {
            json!({
                "metadata": {"name": name},
                "spec": {
                    "policyName": "a",
                    "validationActions": ["Deny"],
                    "paramRef": {
                        "name": "b",
                        "namespace": "default",
                        "parameterNotFoundAction": "Allow",
                    },
                },
            })
        };
        let error = create(&jane, &VALIDATING_POLICIES, policy.clone()).expect_err("policy");
        assert!(
            error
                .message
                .contains("spec.paramKind: Forbidden: user jane must have")
        );
        create(&registry, &VALIDATING_POLICIES, policy).expect("policy");
        let error = create(&jane, &VALIDATING_POLICY_BINDINGS, binding("a"));
        let error = error.expect_err("binding");
        assert!(
            error
                .message
                .contains("spec.paramRef: Forbidden: user jane does not have")
        );

        let role = json!({
            "metadata": {"name": "secrets"},
            "rules": [{"apiGroups": [""], "resources": ["secrets"], "verbs": ["get"]}],
        });
        create(&registry, &CLUSTER_ROLES, role).expect("role");
        let grant = json!({
            "metadata": {"name": "secrets"},
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "secrets",
            },
            "subjects": [{
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "User",
                "name": "jane",
            }],
        });
        create(&registry, &CLUSTER_ROLE_BINDINGS, grant).expect("role binding");
        create(&jane, &VALIDATING_POLICY_BINDINGS, binding("a")).expect("binding");
    }

    #[test]
    fn policies_write_to_the_audit_log() {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let notes = Notes::new(true);
        let requester = Requester {
            notes: notes.clone(),
            ..Requester::internal("test")
        };
        let registry = registry.for_client("test", requester);
        let create = |resource, spec: &Value| {
            let scope = Scope {
                resource,
                namespace: None,
            };
            let document = json!({"metadata": {"name": "a"}, "spec": spec});
            registry.create(&scope, document, FieldValidation::Strict)
        };
        let policy = json!({
            "matchConstraints": {"resourceRules": [{
                "operations": ["CREATE"],
                "apiGroups": [""],
                "apiVersions": ["v1"],
                "resources": ["namespaces"],
            }]},
            "validations": [
                {"expression": "true"},
                {"expression": "false", "message": "no more namespaces"},
            ],
            "auditAnnotations": [
                {"key": "name", "valueExpression": "'is ' + object.metadata.name"},
                {"key": "nothing", "valueExpression": "null"},
            ],
        });
        create(&VALIDATING_POLICIES, &policy).expect("policy");
        let binding = json!({"policyName": "a", "validationActions": ["Audit"]});
        create(&VALIDATING_POLICY_BINDINGS, &binding).expect("binding");
        notes.take();
        create(&NAMESPACES, &json!({})).expect("namespace");
        let (name, annotations) = notes.take();
        assert_eq!(name, "a");
        assert_eq!(annotations["a/name"], "is a");
        assert!(!annotations.contains_key("a/nothing"));
        let failure = &annotations["validation.policy.admission.k8s.io/validation_failure"];
        let failure: Value = serde_json::from_str(failure).expect("JSON");
        let expected = json!([{
            "message": "no more namespaces",
            "policy": "a",
            "binding": "a",
            "expressionIndex": 1,
            "validationActions": ["Audit"],
        }]);
        assert_eq!(failure, expected);
    }
}
