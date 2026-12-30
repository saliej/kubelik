//! Webhooks and policies that decide about requests, and change new objects.
//!
//! The registry holds no lock while it waits for an answer, because webhooks can use the API.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tracing::warn;

use super::conditions::{self, AUTHORIZER, Conditions, REQUEST_CHECK, Variables};
use super::document::{at, items, name, new_uid, text};
use super::policies::Policy;
use super::selector::matches_labels;
use super::{
    ApiError, FieldValidation, Filter, MUTATING_POLICIES, MUTATING_POLICY_BINDINGS,
    MUTATING_WEBHOOKS, NAMESPACES, Registry, Resource, Scope, VALIDATING_POLICIES,
    VALIDATING_POLICY_BINDINGS, VALIDATING_WEBHOOKS, patch, registration, set_identity,
};
use crate::audit::Notes;
use crate::auth::Identity;
use crate::auth::access::{self, Action, Authorizer};
use crate::cel;

/// Sends questions to webhooks, and waits for the answers.
pub trait Caller: Send + Sync {
    /// `client` says how to reach the webhook. Fails if there is no valid answer in time.
    fn call(
        &self,
        registry: &Registry,
        client: &Value,
        question: &Value,
        timeout: Duration,
    ) -> Result<Value, String>;
}

/// How many requests of clients can wait for webhooks. Each needs a thread.
const MAX_WAITING: usize = 256;
/// A webhook that fails after this time delays others.
const SLOW: Duration = Duration::from_secs(1);
/// How long parts of the server do not ask such a webhook again.
const PAUSE: Duration = Duration::from_secs(30);

/// Who sends a request.
#[derive(Clone)]
pub(crate) struct Requester {
    pub identity: Arc<Identity>,
    pub authorizer: Arc<Authorizer>,
    /// For the audit log and the client.
    pub notes: Notes,
    /// Whether this is a part of the server itself, which must not wait for the same webhook all the
    /// time.
    pub is_internal: bool,
}

impl Requester {
    /// A part of the server itself.
    pub(super) fn internal(manager: &str) -> Self {
        let groups = vec![
            access::MASTERS.to_owned(),
            crate::auth::AUTHENTICATED.to_owned(),
        ];
        Self {
            identity: Arc::new(Identity::new(format!("system:{manager}"), groups)),
            authorizer: Arc::default(),
            notes: Notes::default(),
            is_internal: true,
        }
    }
}

/// Why there is no answer of a webhook.
pub(super) enum CallError {
    Failed(String),
    /// Too many requests wait already. This says nothing about the webhook.
    Busy(ApiError),
}

impl CallError {
    /// The error for a client.
    pub(super) fn describe(self, failed: impl Fn(String) -> ApiError) -> ApiError {
        match self {
            Self::Failed(error) => failed(error),
            Self::Busy(error) => error,
        }
    }
}

/// One of the requests that wait for a webhook.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Completes an object after a change. With an object from before, this refuses unknown fields that
/// are new.
pub(super) type Finish<'a> = &'a dyn Fn(&mut Value, Option<&Value>) -> Result<(), ApiError>;

/// One webhook of a configuration.
#[derive(Debug)]
struct Hook {
    name: String,
    /// Everything that the configuration says about it.
    source: Value,
    conditions: Conditions,
    can_fail: bool,
    can_repeat: bool,
}

/// All webhooks and policies, in the order in which they are asked.
#[derive(Debug, Default)]
pub(super) struct Hooks {
    mutating: Vec<Hook>,
    validating: Vec<Hook>,
    mutating_policies: Vec<Arc<Policy>>,
    validating_policies: Vec<Arc<Policy>>,
}

impl Hooks {
    /// Read everything. `list` returns the objects of a type.
    fn new(
        list: impl Fn(&'static Resource) -> Result<Vec<Value>, ApiError>,
    ) -> Result<Self, ApiError> {
        let read = |configurations: &[Value]| {
            let mut configurations: Vec<_> = configurations.iter().collect();
            configurations.sort_by_key(|configuration| name(configuration));
            let hooks = configurations
                .into_iter()
                .flat_map(|configuration| items(&configuration["webhooks"]));
            let environment = conditions::environment();
            hooks
                .map(|hook| Hook {
                    name: text(hook, &["name"]).to_owned(),
                    // Problems were found when the configuration was stored.
                    conditions: Conditions::compile(
                        &hook["matchConditions"],
                        &environment,
                        "",
                        &mut Vec::new(),
                    ),
                    can_fail: hook["failurePolicy"] == "Ignore",
                    can_repeat: hook["reinvocationPolicy"] == "IfNeeded",
                    source: hook.clone(),
                })
                .collect()
        };
        let read_policies = |policies, bindings| {
            let (mut policies, bindings) = (list(policies)?, list(bindings)?);
            policies.sort_by(|one, other| name(one).cmp(name(other)));
            let policies = policies.iter();
            let policies = policies.map(|policy| Arc::new(Policy::read(policy, &bindings)));
            Ok::<Vec<_>, ApiError>(policies.collect())
        };
        Ok(Self {
            mutating: read(&list(&MUTATING_WEBHOOKS)?),
            validating: read(&list(&VALIDATING_WEBHOOKS)?),
            mutating_policies: read_policies(&MUTATING_POLICIES, &MUTATING_POLICY_BINDINGS)?,
            validating_policies: read_policies(&VALIDATING_POLICIES, &VALIDATING_POLICY_BINDINGS)?,
        })
    }
}

/// What somebody wants to do.
#[derive(Clone)]
pub(super) struct Attributes<'a> {
    pub operation: &'static str,
    pub scope: &'a Scope,
    pub name: &'a str,
    /// Empty for the object itself.
    pub subresource: &'a str,
    /// The group, the version, and the kind of the object, if it is not of the resource type.
    pub kind: Option<(&'a str, &'a str, &'a str)>,
    pub old: Option<&'a Value>,
}

/// Something that can change an object.
#[derive(Clone, PartialEq)]
pub(super) enum Step {
    /// A policy with a binding and a parameter.
    Policy(String),
    Hook(usize),
}

/// What happened to an object so far.
#[derive(Default)]
pub(super) struct Progress {
    is_changed: bool,
    /// Those that want to see the changes of later ones.
    called: Vec<Step>,
    /// Those that have to look again.
    pub repeated: Vec<Step>,
}

impl Progress {
    pub(super) fn add(&mut self, step: Step, is_different: bool, can_repeat: bool) {
        if is_different {
            self.is_changed = true;
            self.repeated.append(&mut self.called);
        }
        if can_repeat {
            self.called.push(step);
        }
    }
}

/// The answer of a webhook that allows a request.
struct Allowed {
    patch: Option<Value>,
}

/// Why a webhook did not allow a request.
enum Refusal {
    /// There is no valid answer.
    Failed(String),
    Denied(ApiError),
}

/// Reasons that clients know.
const REASONS: [&str; 20] = [
    "AlreadyExists",
    "BadRequest",
    "Conflict",
    "Expired",
    "Forbidden",
    "Gone",
    "InternalError",
    "Invalid",
    "MethodNotAllowed",
    "NotAcceptable",
    "NotFound",
    "RequestEntityTooLarge",
    "ServerTimeout",
    "ServiceUnavailable",
    "StoreReadError",
    "Timeout",
    "TooManyRequests",
    "Unauthorized",
    "UnsupportedMediaType",
    "Unknown",
];

impl Attributes<'_> {
    fn resource(&self) -> &'static Resource {
        self.scope.resource
    }

    /// Requests about a namespace count as requests in it.
    pub(super) fn namespace(&self) -> &str {
        if self.resource().is(&NAMESPACES) {
            return self.name;
        }
        self.scope.namespace.as_deref().unwrap_or_default()
    }

    /// Configurations are exempt, so that a broken one can always be repaired.
    fn is_exempt(&self) -> bool {
        self.resource().group == registration::GROUP
    }

    /// Whether a rule is about this request, if its resource had another version.
    fn matches(&self, rule: &Value, resource: &Resource) -> bool {
        let contains = |key: &str, wanted: &str| {
            let values = items(&rule[key]).iter();
            let mut values = values.filter_map(Value::as_str);
            values.any(|value| value == "*" || value == wanted)
        };
        let is_in_namespace = resource.namespaced && self.scope.namespace.is_some();
        let has_scope = match text(rule, &["scope"]) {
            "Namespaced" => is_in_namespace,
            "Cluster" => !is_in_namespace,
            _ => true,
        };
        let is_resource = |entry: &str| {
            let (plural, subresource) = entry.split_once('/').unwrap_or((entry, ""));
            (plural == "*" || plural == resource.plural)
                && (subresource == "*" || subresource == self.subresource)
        };
        let names = items(&rule["resourceNames"]);
        has_scope
            && (names.is_empty() || names.iter().any(|name| name == self.name))
            && contains("operations", self.operation)
            && contains("apiGroups", resource.group)
            && contains("apiVersions", resource.version())
            && items(&rule["resources"])
                .iter()
                .filter_map(Value::as_str)
                .any(is_resource)
    }

    /// The first version of the resource for which there is a rule.
    pub(super) fn select(
        &self,
        registry: &Registry,
        rules: &Value,
        is_exact: bool,
    ) -> Option<&'static Resource> {
        let rules = items(rules);
        let own = self.resource();
        if rules.iter().any(|rule| self.matches(rule, own)) {
            return Some(own);
        }
        if is_exact {
            return None;
        }
        let types = registry.types();
        let versions = match own.is_custom() {
            true => types.definition(own)?.served(),
            false => own.versions(),
        };
        rules.iter().find_map(|rule| {
            let found = versions.iter().find(|other| self.matches(rule, other));
            found.copied()
        })
    }

    pub(super) fn selects_namespace(
        &self,
        registry: &Registry,
        selector: &Value,
        object: Option<&Value>,
    ) -> Result<bool, ApiError> {
        let namespace = self.namespace();
        if namespace.is_empty() && !self.resource().is(&NAMESPACES) || is_empty(selector) {
            return Ok(true);
        }
        let is_written = self.subresource.is_empty() && self.operation != "DELETE";
        let stored;
        let labels = match object {
            Some(object) if self.resource().is(&NAMESPACES) && is_written => object,
            _ => {
                let scope = Scope {
                    resource: &NAMESPACES,
                    namespace: None,
                };
                stored = registry.get(&scope, namespace)?;
                &stored
            }
        };
        Ok(matches_labels(selector, at(labels, &["metadata", "labels"])).unwrap_or(false))
    }

    pub(super) fn selects_object(&self, selector: &Value, object: Option<&Value>) -> bool {
        let matches = |object: &Value| {
            let labels = at(object, &["metadata", "labels"]);
            matches_labels(selector, labels).unwrap_or(false)
        };
        is_empty(selector) || [object, self.old].into_iter().flatten().any(matches)
    }

    /// The question as the webhook gets it, without the objects.
    pub(super) fn describe(&self, registry: &Registry, resource: &Resource) -> Value {
        let own = self.resource();
        let kind = |resource: &Resource| match self.kind {
            Some((group, version, kind)) => {
                json!({"group": group, "version": version, "kind": kind})
            }
            None => json!({
                "group": resource.group,
                "version": resource.version(),
                "kind": resource.kind,
            }),
        };
        let plural = |resource: &Resource| {
            json!({
                "group": resource.group,
                "version": resource.version(),
                "resource": resource.plural,
            })
        };
        let identity = &registry.requester.identity;
        let is_dry_run = registry.store.is_dry_run();
        let mut request = json!({
            "uid": new_uid(),
            "kind": kind(resource),
            "resource": plural(resource),
            "requestKind": kind(own),
            "requestResource": plural(own),
            "operation": self.operation,
            "userInfo": {"username": identity.user, "groups": identity.groups},
            "dryRun": is_dry_run,
            "object": null,
            "oldObject": null,
            "options": null,
        });
        for (key, value) in [
            ("subResource", self.subresource),
            ("requestSubResource", self.subresource),
            ("name", self.name),
            ("namespace", self.namespace()),
        ] {
            if !value.is_empty() {
                request[key] = value.into();
            }
        }
        if !identity.uid.is_empty() {
            request["userInfo"]["uid"] = identity.uid.as_str().into();
        }
        if identity
            .extra
            .as_object()
            .is_some_and(|extra| !extra.is_empty())
        {
            request["userInfo"]["extra"] = identity.extra.clone();
        }
        let options = match self.operation {
            "CREATE" => "CreateOptions",
            "UPDATE" => "UpdateOptions",
            "DELETE" => "DeleteOptions",
            _ => return request,
        };
        request["options"] = json!({"kind": options, "apiVersion": "meta.k8s.io/v1"});
        if self.operation != "DELETE" {
            request["options"]["fieldManager"] = (&*registry.manager).into();
        }
        if is_dry_run {
            request["options"]["dryRun"] = json!(["All"]);
        }
        request
    }
}

fn is_empty(selector: &Value) -> bool {
    items(&selector["matchExpressions"]).is_empty()
        && selector["matchLabels"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
}

/// Read the answer to a question.
fn read_answer(
    hook: &str,
    question: &Value,
    answer: &Value,
    is_mutating: bool,
    warnings: &mut Vec<String>,
) -> Result<Allowed, Refusal> {
    let invalid =
        |detail: &str| Refusal::Failed(format!("received invalid webhook response: {detail}"));
    let response = &answer["response"];
    if !response.is_object() {
        return Err(invalid("webhook response was absent"));
    }
    let is_strict = question["apiVersion"] == "admission.k8s.io/v1";
    if is_strict {
        let uid = &question["request"]["uid"];
        if response["uid"] != *uid {
            let detail = format!("expected response.uid={uid}, got {}", response["uid"]);
            return Err(invalid(&detail));
        }
        if answer["apiVersion"] != question["apiVersion"] || answer["kind"] != question["kind"] {
            return Err(invalid(
                "expected an AdmissionReview of admission.k8s.io/v1",
            ));
        }
    }
    let texts = items(&response["warnings"]).iter();
    warnings.extend(texts.filter_map(Value::as_str).map(str::to_owned));
    if response["allowed"] != true {
        return Err(Refusal::Denied(denied(hook, &response["status"])));
    }
    let patch = text(response, &["patch"]);
    let kind = &response["patchType"];
    if !is_mutating {
        if !patch.is_empty() || !kind.is_null() {
            return Err(invalid("validating webhook may not return response.patch"));
        }
        return Ok(Allowed { patch: None });
    }
    if is_strict && patch.is_empty() == kind.is_string() {
        return Err(invalid(
            "response.patch and response.patchType belong together",
        ));
    }
    if patch.is_empty() {
        return Ok(Allowed { patch: None });
    }
    if is_strict && kind != "JSONPatch" {
        return Err(invalid(&format!("unsupported patch type {kind}")));
    }
    let patch = STANDARD.decode(patch).ok();
    let patch = patch.and_then(|patch| serde_json::from_slice::<Value>(&patch).ok());
    let patch = patch.ok_or_else(|| invalid("received undecodable patch in webhook response"))?;
    let is_change = patch.as_array().is_none_or(|steps| !steps.is_empty());
    Ok(Allowed {
        patch: is_change.then_some(patch),
    })
}

/// The answer to a client whose request a webhook refused.
fn denied(hook: &str, status: &Value) -> ApiError {
    let prefix = format!("admission webhook {hook:?} denied the request");
    let reason = text(status, &["reason"]);
    let message = match text(status, &["message"]) {
        "" if reason.is_empty() => format!("{prefix} without explanation"),
        "" => format!("{prefix}: {reason}"),
        message => format!("{prefix}: {message}"),
    };
    let code = status["code"]
        .as_u64()
        .and_then(|code| code.try_into().ok());
    let code = code.filter(|code| (400..600).contains(code)).unwrap_or(400);
    let known = REASONS.into_iter().find(|known| *known == reason);
    let mut error = ApiError::new(code, known.unwrap_or_default(), message);
    error.details = Some(status["details"].clone()).filter(Value::is_object);
    error
}

impl Registry {
    /// Let the registry reach webhooks. Until then, all calls fail.
    pub fn set_caller(&self, caller: Arc<dyn Caller>) {
        // There is only one server for a registry.
        let _ = self.locks.caller.set(caller);
    }

    pub(super) fn call(
        &self,
        client: &Value,
        question: &Value,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let failed = |error: &str| CallError::Failed(error.to_owned());
        let caller = self.locks.caller.get();
        let caller = caller.ok_or_else(|| failed("this server cannot reach webhooks"))?;
        let is_internal = self.requester.is_internal;
        let silent = || {
            let silent = self.locks.silent.lock();
            silent.unwrap_or_else(PoisonError::into_inner)
        };
        let key = client.to_string();
        let start = Instant::now();
        if is_internal && silent().get(&key).is_some_and(|end| *end > start) {
            return Err(failed("it did not answer in time a moment ago"));
        }
        let count = self.locks.waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(&self.locks.waiting);
        if count >= MAX_WAITING && !is_internal {
            let message = "too many requests wait for webhooks, please try again later";
            let mut error = ApiError::new(429, "TooManyRequests", message);
            error.details = Some(json!({"retryAfterSeconds": 1}));
            return Err(CallError::Busy(error));
        }
        let result = caller.call(self, client, question, timeout);
        let mut silent = silent();
        if result.is_ok() {
            silent.remove(&key);
        } else if start.elapsed() >= SLOW {
            let now = Instant::now();
            silent.retain(|_, end| *end > now);
            silent.insert(key, now + PAUSE);
        }
        result.map_err(CallError::Failed)
    }

    fn hooks(&self) -> Arc<Hooks> {
        let hooks = self.locks.hooks.read();
        hooks.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Read the configurations of webhooks and the policies again.
    pub(super) fn settle_hooks(&self) -> Result<(), ApiError> {
        if self.store.is_dry_run() {
            return Ok(());
        }
        // Held from the beginning, so that an older state cannot replace a newer one.
        let mut hooks = self
            .locks
            .hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let list = |resource| {
            let scope = Scope {
                resource,
                namespace: None,
            };
            self.list(&scope, &Filter::default()).map(|(list, _)| list)
        };
        *hooks = Arc::new(Hooks::new(list)?);
        Ok(())
    }

    /// Whether webhooks or policies could change something about a request. This is cheap.
    pub(super) fn has_mutating(&self, request: &Attributes) -> bool {
        let hooks = self.hooks();
        self.has_any(request, &hooks.mutating) || self.has_policy(&hooks.mutating_policies, request)
    }

    pub(super) fn has_validating(&self, request: &Attributes) -> bool {
        let hooks = self.hooks();
        self.has_pod_security(request)
            || self.has_any(request, &hooks.validating)
            || self.has_policy(&hooks.validating_policies, request)
    }

    fn has_any(&self, request: &Attributes, hooks: &[Hook]) -> bool {
        !request.is_exempt()
            && hooks.iter().any(|hook| {
                let is_exact = hook.source["matchPolicy"] == "Exact";
                let rules = &hook.source["rules"];
                request.select(self, rules, is_exact).is_some()
            })
    }

    /// Let policies and then webhooks change an object. `finish` completes it after each change.
    /// Returns whether it is different.
    pub(super) fn mutate(
        &self,
        request: &Attributes,
        object: &mut Option<Value>,
        warnings: &mut Vec<String>,
        finish: Finish,
    ) -> Result<bool, ApiError> {
        let hooks = self.hooks();
        let webhooks = match request.is_exempt() {
            true => &[][..],
            false => &hooks.mutating[..],
        };
        let mut progress = Progress::default();
        for is_repetition in [false, true] {
            if is_repetition && progress.repeated.is_empty() {
                break;
            }
            let policies = &hooks.mutating_policies;
            self.mutate_with_policies(
                policies,
                request,
                object.as_mut(),
                (&mut progress, is_repetition),
                finish,
            )?;
            for (index, hook) in webhooks.iter().enumerate() {
                let step = Step::Hook(index);
                if is_repetition && !progress.repeated.contains(&step) {
                    continue;
                }
                let answer = self.ask(hook, request, object.as_ref(), true, warnings)?;
                let Some((resource, answer)) = answer else {
                    continue;
                };
                let is_different = match answer.patch {
                    Some(patch) => {
                        self.change(hook, request, (resource, &patch), object, finish)?
                    }
                    None => false,
                };
                progress.add(step, is_different, hook.can_repeat);
            }
        }
        Ok(progress.is_changed)
    }

    /// Apply the patch of a webhook, which is for the version that it saw.
    fn change(
        &self,
        hook: &Hook,
        request: &Attributes,
        (resource, patch): (&'static Resource, &Value),
        object: &mut Option<Value>,
        finish: Finish,
    ) -> Result<bool, ApiError> {
        let internal = |detail: String| {
            let message = format!("Internal error occurred: {detail}");
            ApiError::new(500, "InternalError", message)
        };
        let Some(object) = object else {
            return Err(internal(format!(
                "admission webhook {:?} attempted to modify the object, which is not supported for \
                 this operation",
                hook.name
            )));
        };
        self.edit(
            request,
            resource,
            object,
            &|object| patch::json(object, patch).map_err(|problem| internal(problem.message)),
            &|object| finish(object, None),
        )
    }

    /// Change an object in one of the versions of its type. Returns whether it is different.
    pub(super) fn edit(
        &self,
        request: &Attributes,
        resource: &'static Resource,
        object: &mut Value,
        change: &dyn Fn(&mut Value) -> Result<(), ApiError>,
        finish: &dyn Fn(&mut Value) -> Result<(), ApiError>,
    ) -> Result<bool, ApiError> {
        let own = request.resource();
        let mut new = self.convert(own, resource, object.clone())?;
        change(&mut new)?;
        let mut new = self.convert(resource, own, new)?;
        if request.kind.is_none() {
            set_identity(request.scope, &mut new)?;
            // They are for the changes of the client.
            let managed = at(object, &["metadata", "managedFields"]).clone();
            match managed {
                Value::Null => super::remove_metadata(&mut new, "managedFields"),
                managed => super::set_metadata(&mut new, "managedFields", managed),
            }
        }
        finish(&mut new)?;
        let is_changed = new != *object;
        *object = new;
        Ok(is_changed)
    }

    /// Bring an object into another version of its type.
    pub(super) fn convert(
        &self,
        from: &'static Resource,
        to: &'static Resource,
        object: Value,
    ) -> Result<Value, ApiError> {
        if std::ptr::eq(from, to) {
            return Ok(object);
        }
        // Types of the server have one version in which they are stored.
        if let Some(conversion) = from.conversion {
            return Ok((conversion.to_stored)(object));
        }
        self.present_one(&self.rules(to)?, object)
    }

    /// Ask Pod Security, policies, and then webhooks whether they allow a request.
    pub(super) fn validate_with_hooks(
        &self,
        request: &Attributes,
        object: Option<&Value>,
        warnings: &mut Vec<String>,
    ) -> Result<(), ApiError> {
        self.secure_pods(request, object, warnings)?;
        let hooks = self.hooks();
        self.enforce(&hooks.validating_policies, request, object, warnings)?;
        if request.is_exempt() {
            return Ok(());
        }
        let mut first = None;
        // Upstream asks all of them, even if one refuses.
        for hook in &hooks.validating {
            if let Err(error) = self.ask(hook, request, object, false, warnings) {
                first.get_or_insert(error);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Ask about something that is not stored, such as a connection to a Pod. Returns the object,
    /// which webhooks can change.
    pub(crate) fn admit(
        &self,
        operation: &'static str,
        scope: &Scope,
        name: &str,
        subresource: &str,
        object: Value,
    ) -> Result<Value, ApiError> {
        let (api_version, kind) = (
            text(&object, &["apiVersion"]).to_owned(),
            text(&object, &["kind"]).to_owned(),
        );
        let (group, version) = api_version.split_once('/').unwrap_or(("", &api_version));
        let request = Attributes {
            operation,
            scope,
            name,
            subresource,
            kind: Some((group, version, &kind)),
            old: None,
        };
        let mut object = Some(object);
        let mut warnings = Vec::new();
        self.mutate(&request, &mut object, &mut warnings, &|_, _| Ok(()))?;
        let result = self.validate_with_hooks(&request, object.as_ref(), &mut warnings);
        self.requester.notes.warn(warnings);
        result?;
        Ok(object.unwrap_or_default())
    }

    /// Ask one webhook. `None` if it does not want to know about the request, or does not answer
    /// and does not have to.
    fn ask(
        &self,
        hook: &Hook,
        request: &Attributes,
        object: Option<&Value>,
        is_mutating: bool,
        warnings: &mut Vec<String>,
    ) -> Result<Option<(&'static Resource, Allowed)>, ApiError> {
        let source = &hook.source;
        let is_exact = source["matchPolicy"] == "Exact";
        let Some(resource) = request.select(self, &source["rules"], is_exact) else {
            return Ok(None);
        };
        let selector = &source["namespaceSelector"];
        if !request.selects_object(&source["objectSelector"], object)
            || !request.selects_namespace(self, selector, object)?
        {
            return Ok(None);
        }
        let own = request.resource();
        let present = |object: Option<&Value>| {
            let object = object.map(|object| self.convert(own, resource, object.clone()));
            object.transpose().map(Option::unwrap_or_default)
        };
        let mut question = request.describe(self, resource);
        let (new, old) = (present(object)?, present(request.old)?);
        if !hook.conditions.is_empty() {
            let variables = self.variables(request, &question, &new, &old);
            match hook.conditions.match_all(&variables) {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(_) if hook.can_fail => return Ok(None),
                Err(error) => return Err(ApiError::forbidden(own, request.name, &error)),
            }
        }
        question["object"] = new;
        question["oldObject"] = old;
        let versions = items(&source["admissionReviewVersions"]).iter();
        let version = versions
            .filter_map(Value::as_str)
            .find(|version| ["v1", "v1beta1"].contains(version));
        let question = json!({
            "kind": "AdmissionReview",
            "apiVersion": format!("admission.k8s.io/{}", version.unwrap_or("v1")),
            "request": question,
        });
        let timeout = Duration::from_secs(source["timeoutSeconds"].as_u64().unwrap_or(10));
        let answer = match self.call(&source["clientConfig"], &question, timeout) {
            Ok(answer) => read_answer(&hook.name, &question, &answer, is_mutating, warnings),
            Err(CallError::Failed(error)) => {
                Err(Refusal::Failed(format!("failed to call webhook: {error}")))
            }
            Err(CallError::Busy(error)) => return Err(error),
        };
        match answer {
            Ok(answer) => Ok(Some((resource, answer))),
            Err(Refusal::Denied(error)) => Err(error),
            Err(Refusal::Failed(error)) => {
                warn!("failed calling webhook {:?}: {error}", hook.name);
                if hook.can_fail {
                    return Ok(None);
                }
                Err(ApiError::new(
                    500,
                    "InternalError",
                    format!(
                        "Internal error occurred: failed calling webhook {:?}: {error}",
                        hook.name
                    ),
                ))
            }
        }
    }

    /// The variables for expressions about a request.
    pub(super) fn variables(
        &self,
        request: &Attributes,
        question: &Value,
        new: &Value,
        old: &Value,
    ) -> Variables {
        let mut described = question.clone();
        if let Some(fields) = described.as_object_mut() {
            for key in ["uid", "object", "oldObject"] {
                fields.remove(key);
            }
        }
        let authorizer = Permissions {
            registry: Arc::new(self.share()),
            requester: self.requester.clone(),
        };
        let check = Check {
            permissions: authorizer.clone(),
            action: Action::on("", request.resource(), request.namespace(), request.name)
                .with_subresource(request.subresource),
        };
        vec![
            ("object", cel::Value::from_json(new)),
            ("oldObject", cel::Value::from_json(old)),
            ("namespaceObject", cel::Value::Null),
            (
                "request",
                cel::Value::typed(&described, &conditions::request_type()),
            ),
            (AUTHORIZER, cel::Value::Host(Arc::new(authorizer))),
            (REQUEST_CHECK, cel::Value::Host(Arc::new(check))),
        ]
    }
}

/// Questions of expressions about the permissions of a user.
#[derive(Clone)]
struct Permissions {
    registry: Arc<Registry>,
    requester: Requester,
}

/// A question about one permission, without the verb.
#[derive(Clone)]
struct Check {
    permissions: Permissions,
    action: Action,
}

#[derive(Debug)]
struct Decision(Result<bool, String>);

impl std::fmt::Debug for Permissions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let user = &self.requester.identity.user;
        formatter.debug_tuple("Permissions").field(user).finish()
    }
}

impl std::fmt::Debug for Check {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Check").field(&self.action).finish()
    }
}

fn first_text(arguments: &[cel::Value]) -> &str {
    match arguments.first() {
        Some(cel::Value::Text(text, _)) => text,
        _ => "",
    }
}

impl cel::Host for Permissions {
    fn type_name(&self) -> &'static str {
        "kubernetes.authorization.Authorizer"
    }

    fn call(&self, function: &str, arguments: &[cel::Value]) -> Result<cel::Value, String> {
        let argument = first_text(arguments);
        let target = match function {
            "path" => access::Target::Path(argument.to_owned()),
            "group" => access::Target::Resource {
                group: argument.to_owned(),
                resource: String::new(),
                namespace: String::new(),
                name: String::new(),
            },
            "serviceAccount" => {
                let account = first_text(arguments.get(1..).unwrap_or_default());
                let user = crate::auth::service_account_user(argument, account);
                let mut permissions = self.clone();
                let (identity, _) = access::impersonate(&user, "", Vec::new());
                permissions.requester.identity = Arc::new(identity);
                return Ok(cel::Value::Host(Arc::new(permissions)));
            }
            _ => return Err(format!("no such overload: {function}")),
        };
        Ok(cel::Value::Host(Arc::new(Check {
            permissions: self.clone(),
            action: Action {
                verb: String::new(),
                target,
            },
        })))
    }
}

impl cel::Host for Check {
    fn type_name(&self) -> &'static str {
        match &self.action.target {
            access::Target::Path(_) => "kubernetes.authorization.PathCheck",
            access::Target::Resource { .. } => "kubernetes.authorization.ResourceCheck",
        }
    }

    fn call(&self, function: &str, arguments: &[cel::Value]) -> Result<cel::Value, String> {
        let argument = first_text(arguments);
        let mut check = self.clone();
        if function == "check" {
            argument.clone_into(&mut check.action.verb);
            let Permissions {
                registry,
                requester,
            } = &check.permissions;
            let result =
                requester
                    .authorizer
                    .is_allowed(registry, &requester.identity, &check.action);
            let result = result.map_err(|error| error.message);
            return Ok(cel::Value::Host(Arc::new(Decision(result))));
        }
        if let access::Target::Resource {
            resource,
            namespace,
            name,
            ..
        } = &mut check.action.target
        {
            match function {
                "resource" => argument.clone_into(resource),
                "subresource" if !argument.is_empty() => {
                    let plural = resource.split('/').next().unwrap_or_default();
                    *resource = format!("{plural}/{argument}");
                }
                "namespace" => argument.clone_into(namespace),
                "name" => argument.clone_into(name),
                // Permissions cannot depend on them.
                _ => {}
            }
        }
        Ok(cel::Value::Host(Arc::new(check)))
    }
}

impl cel::Host for Decision {
    fn type_name(&self) -> &'static str {
        "kubernetes.authorization.Decision"
    }

    fn call(&self, function: &str, _: &[cel::Value]) -> Result<cel::Value, String> {
        Ok(match function {
            "allowed" => cel::Value::Bool(self.0 == Ok(true)),
            "errored" => cel::Value::Bool(self.0.is_err()),
            "error" => cel::Value::text(self.0.as_ref().err().map_or("", String::as_str)),
            _ => cel::Value::text(""),
        })
    }
}

/// Changes do not have to be complete.
pub(super) fn complete_change(
    rules: &super::Rules,
    object: &mut Value,
    before: Option<&Value>,
) -> Result<(), ApiError> {
    let validation = match before {
        Some(_) => FieldValidation::Strict,
        None => FieldValidation::Ignore,
    };
    rules.check(object, before, validation, &[])?;
    rules.set_defaults(object);
    Ok(())
}
