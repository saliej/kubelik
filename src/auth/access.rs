//! Decides what a user may do, from Roles and their bindings (RBAC).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

use super::{Identity, service_account_user};
use crate::api::document::{items, name, text};
use crate::api::{
    ApiError, CLUSTER_ROLE_BINDINGS, CLUSTER_ROLES, Filter, ROLE_BINDINGS, ROLES, Registry,
    Resource, Scope,
};
use crate::controllers::changed_since;
use crate::datastore::Revision;

/// Members may do everything, so that nobody can lock out the administrator.
pub(crate) const MASTERS: &str = "system:masters";
const POLICY: [&Resource; 4] = [
    &CLUSTER_ROLES,
    &CLUSTER_ROLE_BINDINGS,
    &ROLES,
    &ROLE_BINDINGS,
];

/// Something that a user wants to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Action {
    pub(crate) verb: String,
    pub(crate) target: Target,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Resource {
        group: String,
        /// With the subresource, for example `pods/log`.
        resource: String,
        /// Empty for all namespaces, and for resources without namespaces.
        namespace: String,
        /// Empty if the action is not about a single object.
        name: String,
    },
    Path(String),
}

impl Default for Target {
    fn default() -> Self {
        Self::Path(String::new())
    }
}

impl Action {
    pub(crate) fn on(verb: &str, resource: &Resource, namespace: &str, name: &str) -> Self {
        Self {
            verb: verb.to_owned(),
            target: Target::Resource {
                group: resource.group.to_owned(),
                resource: resource.plural.to_owned(),
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
        }
    }

    /// The same action on a part of the object.
    pub(crate) fn with_subresource(mut self, subresource: &str) -> Self {
        if let Target::Resource { resource, .. } = &mut self.target
            && !subresource.is_empty()
        {
            *resource = format!("{resource}/{subresource}");
        }
        self
    }

    fn namespace(&self) -> &str {
        match &self.target {
            Target::Resource { namespace, .. } => namespace,
            Target::Path(_) => "",
        }
    }

    /// The answer to a user who may not do this.
    pub(crate) fn forbidden(&self, user: &str) -> ApiError {
        let verb = &self.verb;
        let message = match &self.target {
            Target::Path(path) => format!("forbidden: User {user:?} cannot {verb} path {path:?}"),
            Target::Resource {
                group,
                resource,
                namespace,
                name,
            } => {
                let plural = resource.split('/').next().unwrap_or_default();
                let mut subject = plural.to_owned();
                if !group.is_empty() {
                    subject = format!("{subject}.{group}");
                }
                if !name.is_empty() {
                    subject = format!("{subject} {name:?}");
                }
                let place = match namespace.as_str() {
                    "" => "at the cluster scope".to_owned(),
                    namespace => format!("in the namespace {namespace:?}"),
                };
                format!(
                    "{subject} is forbidden: User {user:?} cannot {verb} resource {resource:?} in \
                     API group {group:?} {place}"
                )
            }
        };
        ApiError::new(403, "Forbidden", message)
    }
}

/// Whether a list in a rule contains a value, or everything.
fn contains(list: &Value, value: &str) -> bool {
    items(list).iter().any(|item| item == "*" || item == value)
}

fn covers_resource(rule: &Value, resource: &str) -> bool {
    contains(&rule["resources"], resource)
        || resource.split_once('/').is_some_and(|(_, subresource)| {
            let wanted = format!("*/{subresource}");
            items(&rule["resources"]).iter().any(|item| *item == wanted)
        })
}

fn covers_path(rule: &Value, path: &str) -> bool {
    let mut patterns = items(&rule["nonResourceURLs"])
        .iter()
        .filter_map(Value::as_str);
    patterns.any(|pattern| match pattern.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => path == pattern,
    })
}

/// Whether a rule allows an action.
fn allows(rule: &Value, action: &Action) -> bool {
    contains(&rule["verbs"], &action.verb)
        && match &action.target {
            Target::Path(path) => covers_path(rule, path),
            Target::Resource {
                group,
                resource,
                name,
                ..
            } => {
                let names = items(&rule["resourceNames"]);
                contains(&rule["apiGroups"], group)
                    && covers_resource(rule, resource)
                    && (names.is_empty() || (!name.is_empty() && names.iter().any(|n| n == name)))
            }
        }
}

/// Split a rule into the smallest actions that it allows. `*` stays as it is, so that only a rule
/// with `*` covers it.
fn actions(rule: &Value) -> Vec<Action> {
    let texts =
        |key: &str| -> Vec<&str> { items(&rule[key]).iter().filter_map(Value::as_str).collect() };
    let mut names = texts("resourceNames");
    if names.is_empty() {
        names.push("");
    }
    let mut actions = Vec::new();
    for verb in texts("verbs") {
        let mut add = |target| {
            let verb = verb.to_owned();
            actions.push(Action { verb, target });
        };
        for path in texts("nonResourceURLs") {
            add(Target::Path(path.to_owned()));
        }
        for group in texts("apiGroups") {
            for resource in texts("resources") {
                for name in &names {
                    add(Target::Resource {
                        group: group.to_owned(),
                        resource: resource.to_owned(),
                        namespace: String::new(),
                        name: (*name).to_owned(),
                    });
                }
            }
        }
    }
    actions
}

fn is_subject(subject: &Value, namespace: &str, identity: &Identity) -> bool {
    let name = text(subject, &["name"]);
    match text(subject, &["kind"]) {
        "User" => identity.user == name,
        "Group" => identity.is_in(name),
        "ServiceAccount" => {
            let namespace = match text(subject, &["namespace"]) {
                "" => namespace,
                namespace => namespace,
            };
            !namespace.is_empty() && identity.user == service_account_user(namespace, name)
        }
        _ => false,
    }
}

/// All roles and bindings at one point in time.
#[derive(Default)]
struct Policy {
    /// The rules of each role, by namespace and name. The namespace of a ClusterRole is empty.
    roles: HashMap<(String, String), Value>,
    cluster_bindings: Vec<Value>,
    /// By namespace.
    bindings: HashMap<String, Vec<Value>>,
}

impl Policy {
    fn load(registry: &Registry) -> Result<Self, ApiError> {
        let list = |resource| {
            let scope = Scope {
                resource,
                namespace: None,
            };
            registry
                .list(&scope, &Filter::default())
                .map(|(list, _)| list)
        };
        let mut policy = Self::default();
        for role in list(&CLUSTER_ROLES)?.into_iter().chain(list(&ROLES)?) {
            let namespace = text(&role, &["metadata", "namespace"]).to_owned();
            let key = (namespace, name(&role).to_owned());
            policy.roles.insert(key, role["rules"].clone());
        }
        policy.cluster_bindings = list(&CLUSTER_ROLE_BINDINGS)?;
        for binding in list(&ROLE_BINDINGS)? {
            let namespace = text(&binding, &["metadata", "namespace"]).to_owned();
            policy.bindings.entry(namespace).or_default().push(binding);
        }
        Ok(policy)
    }

    /// The rules of the role that a binding in `namespace` refers to. `None` if it does not exist.
    fn role(&self, namespace: &str, reference: &Value) -> Option<&Value> {
        let namespace = match text(reference, &["kind"]) {
            "Role" => namespace,
            _ => "",
        };
        let name = text(reference, &["name"]);
        self.roles.get(&(namespace.to_owned(), name.to_owned()))
    }

    /// Everything that applies to a user in a namespace.
    fn rules<'a>(
        &'a self,
        identity: &'a Identity,
        namespace: &'a str,
    ) -> impl Iterator<Item = &'a Value> {
        let local = self
            .bindings
            .get(namespace)
            .filter(|_| !namespace.is_empty());
        let cluster = self.cluster_bindings.iter().map(|binding| ("", binding));
        let local = local
            .into_iter()
            .flatten()
            .map(move |binding| (namespace, binding));
        cluster
            .chain(local)
            .filter(move |(namespace, binding)| {
                let mut subjects = items(&binding["subjects"]).iter();
                subjects.any(|subject| is_subject(subject, namespace, identity))
            })
            .filter_map(|(namespace, binding)| self.role(namespace, &binding["roleRef"]))
            .flat_map(items)
    }
}

/// Answers questions about access. Remembers the policy until it changes.
#[derive(Default)]
pub(crate) struct Authorizer(Mutex<Option<(Revision, Arc<Policy>)>>);

impl Authorizer {
    fn policy(&self, registry: &Registry) -> Result<Arc<Policy>, ApiError> {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((revision, policy)) = cache.as_mut() {
            if *revision == registry.store().revision() {
                return Ok(policy.clone());
            }
            // Fails if the history is too short. Then everything is read again.
            if let Ok((false, current)) = changed_since(registry, &POLICY, *revision) {
                *revision = current;
                return Ok(policy.clone());
            }
        }
        // Read first: what changes in the meantime causes another look.
        let revision = registry.store().revision();
        let policy = Arc::new(Policy::load(registry)?);
        *cache = Some((revision, policy.clone()));
        Ok(policy)
    }

    pub(crate) fn is_allowed(
        &self,
        registry: &Registry,
        identity: &Identity,
        action: &Action,
    ) -> Result<bool, ApiError> {
        if identity.is_in(MASTERS) {
            return Ok(true);
        }
        let policy = self.policy(registry)?;
        let mut rules = policy.rules(identity, action.namespace());
        Ok(rules.any(|rule| allows(rule, action)))
    }

    /// Fail if a user may not do something.
    pub(crate) fn check(
        &self,
        registry: &Registry,
        identity: &Identity,
        action: &Action,
    ) -> Result<(), ApiError> {
        if self.is_allowed(registry, identity, action)? {
            Ok(())
        } else {
            Err(action.forbidden(&identity.user))
        }
    }

    /// All rules for a user, for resources and for paths.
    pub(crate) fn rules(
        &self,
        registry: &Registry,
        identity: &Identity,
        namespace: &str,
    ) -> Result<(Vec<Value>, Vec<Value>), ApiError> {
        if identity.is_in(MASTERS) {
            return Ok((
                vec![json!({"apiGroups": ["*"], "resources": ["*"], "verbs": ["*"]})],
                vec![json!({"nonResourceURLs": ["*"], "verbs": ["*"]})],
            ));
        }
        let policy = self.policy(registry)?;
        let rules = policy.rules(identity, namespace).cloned();
        Ok(rules.partition(|rule| items(&rule["nonResourceURLs"]).is_empty()))
    }

    /// Prevent that users give permissions to somebody, or to themselves, that they do not have.
    /// `old` is the present version of the object if there is one.
    pub(crate) fn check_escalation(
        &self,
        registry: &Registry,
        identity: &Identity,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), ApiError> {
        let kind = text(new, &["kind"]);
        // Users can define types with the same kinds in other groups.
        let resource = POLICY
            .into_iter()
            .find(|resource| resource.kind == kind && new["apiVersion"] == resource.api_version());
        let Some(resource) = resource.filter(|_| !identity.is_in(MASTERS)) else {
            return Ok(());
        };
        let is_same = |key: &str| old.is_some_and(|old| old[key] == new[key]);
        let namespace = text(new, &["metadata", "namespace"]);
        let policy = self.policy(registry)?;

        let wanted = if resource.kind.ends_with("Binding") {
            if is_same("roleRef") && is_same("subjects") {
                return Ok(());
            }
            let reference = &new["roleRef"];
            let is_local = reference["kind"] == "Role";
            let role = if is_local { &ROLES } else { &CLUSTER_ROLES };
            let role_name = text(reference, &["name"]);
            let bind = Action::on("bind", role, namespace, role_name);
            if self.is_allowed(registry, identity, &bind)? {
                return Ok(());
            }
            let rules = policy.role(namespace, reference);
            rules
                .ok_or_else(|| ApiError::not_found(role, role_name))?
                .clone()
        } else {
            if is_same("rules") && is_same("aggregationRule") {
                return Ok(());
            }
            let escalate = Action::on("escalate", resource, namespace, name(new));
            if self.is_allowed(registry, identity, &escalate)? {
                return Ok(());
            }
            if new["aggregationRule"].is_null() {
                new["rules"].clone()
            } else {
                // Its rules can become anything.
                json!([
                    {"apiGroups": ["*"], "resources": ["*"], "verbs": ["*"]},
                    {"nonResourceURLs": ["*"], "verbs": ["*"]},
                ])
            }
        };
        let own: Vec<_> = policy.rules(identity, namespace).collect();
        let actions = items(&wanted).iter().flat_map(actions);
        let mut missing = actions.filter(|action| !own.iter().any(|rule| allows(rule, action)));
        let Some(first) = missing.next() else {
            return Ok(());
        };
        let what = match &first.target {
            Target::Path(path) => format!("{} path {path:?}", first.verb),
            Target::Resource {
                group, resource, ..
            } => format!("{} {resource:?} in API group {group:?}", first.verb),
        };
        let others = match missing.count() {
            0 => String::new(),
            count => format!(" and {count} more"),
        };
        let detail = format!(
            "user {:?} is attempting to grant RBAC permissions not currently held: {what}{others}",
            identity.user
        );
        Err(ApiError::forbidden(resource, name(new), &detail))
    }
}

/// The user that the headers of a request ask for, and what `identity` needs to be allowed for it.
pub(crate) fn impersonate(user: &str, uid: &str, groups: Vec<String>) -> (Identity, Vec<Action>) {
    let action = |group: &str, resource: &str, namespace: &str, name: &str| Action {
        verb: "impersonate".to_owned(),
        target: Target::Resource {
            group: group.to_owned(),
            resource: resource.to_owned(),
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        },
    };
    let account = user
        .strip_prefix("system:serviceaccount:")
        .and_then(|rest| rest.split_once(':'));
    let mut needed = vec![match account {
        Some((namespace, name)) => action("", "serviceaccounts", namespace, name),
        None => action("", "users", "", user),
    }];
    needed.extend(groups.iter().map(|group| action("", "groups", "", group)));
    let mut identity = match account {
        Some((namespace, name)) if groups.is_empty() => Identity::service_account(namespace, name),
        _ => Identity::new(user.to_owned(), groups),
    };
    let is_anonymous = user == Identity::anonymous().user || identity.is_in(super::UNAUTHENTICATED);
    let group = if is_anonymous {
        super::UNAUTHENTICATED
    } else {
        super::AUTHENTICATED
    };
    if !identity.is_in(group) {
        identity.groups.push(group.to_owned());
    }
    if !uid.is_empty() {
        needed.push(action("authentication.k8s.io", "uids", "", uid));
        uid.clone_into(&mut identity.uid);
    }
    (identity, needed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(verb: &str, resource: &str, name: &str) -> Action {
        Action {
            verb: verb.to_owned(),
            target: Target::Resource {
                group: String::new(),
                resource: resource.to_owned(),
                namespace: "default".to_owned(),
                name: name.to_owned(),
            },
        }
    }

    #[test]
    fn rules_allow_only_what_they_name() {
        let rule = |resources: Value, names: Value| json!({"apiGroups": [""], "resources": resources, "verbs": ["get"], "resourceNames": names});
        for (resources, names, resource, name, expected) in [
            (json!(["pods"]), json!([]), "pods", "web", true),
            (json!(["pods"]), json!([]), "pods/log", "web", false),
            (json!(["pods/log"]), json!([]), "pods", "web", false),
            (json!(["*/log"]), json!([]), "pods/log", "web", true),
            (json!(["*"]), json!([]), "pods/log", "web", true),
            (json!(["pods"]), json!(["web"]), "pods", "web", true),
            (json!(["pods"]), json!(["web"]), "pods", "other", false),
            // A list would also return other objects.
            (json!(["pods"]), json!(["web"]), "pods", "", false),
        ] {
            let rule = rule(resources, names);
            let is_allowed = allows(&rule, &action("get", resource, name));
            assert_eq!(is_allowed, expected, "{rule} {resource} {name}");
            assert!(!allows(&rule, &action("list", resource, name)));
        }
        let mut other = action("get", "pods", "web");
        if let Target::Resource { group, .. } = &mut other.target {
            "apps".clone_into(group);
        }
        assert!(!allows(&rule(json!(["*"]), json!([])), &other));
    }

    #[test]
    fn paths_can_end_with_a_wildcard() {
        let rule = json!({"nonResourceURLs": ["/api", "/openapi/*"], "verbs": ["get"]});
        for (path, expected) in [
            ("/api", true),
            ("/api/v1", false),
            ("/openapi/v3", true),
            ("/openapi", false),
        ] {
            let target = Target::Path(path.to_owned());
            let verb = "get".to_owned();
            assert_eq!(allows(&rule, &Action { verb, target }), expected, "{path}");
        }
    }

    #[test]
    fn only_wildcards_cover_wildcards() {
        let wanted = json!({"apiGroups": [""], "resources": ["pods"], "verbs": ["*"]});
        let few = json!({"apiGroups": [""], "resources": ["*"], "verbs": ["get", "list"]});
        let all = json!({"apiGroups": ["*"], "resources": ["pods"], "verbs": ["*"]});
        assert!(actions(&wanted).iter().all(|action| allows(&all, action)));
        assert!(!actions(&wanted).iter().any(|action| allows(&few, action)));
        // A rule for one name does not cover a rule for all of them.
        let named = json!({"apiGroups": [""], "resources": ["pods"], "verbs": ["*"], "resourceNames": ["web"]});
        assert!(!actions(&wanted).iter().any(|action| allows(&named, action)));
        assert!(actions(&named).iter().all(|action| allows(&wanted, action)));
    }

    #[test]
    fn impersonated_users_get_their_groups() {
        let (identity, needed) = impersonate("jane", "", vec!["dev".to_owned()]);
        assert_eq!(identity.groups, ["dev", "system:authenticated"]);
        assert_eq!(needed.len(), 2);
        let (identity, needed) = impersonate("system:serviceaccount:demo:web", "", Vec::new());
        assert!(identity.is_in("system:serviceaccounts:demo"));
        let Target::Resource {
            namespace,
            resource,
            ..
        } = &needed[0].target
        else {
            panic!("not a resource");
        };
        assert_eq!(
            (namespace.as_str(), resource.as_str()),
            ("demo", "serviceaccounts")
        );
        let (identity, _) = impersonate("system:anonymous", "", Vec::new());
        assert!(identity.is_anonymous());
    }
}
