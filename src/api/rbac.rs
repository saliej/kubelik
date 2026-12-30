//! Roles, their bindings, and the ones that every cluster has.

use serde_json::{Value, json};

use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::resource::USAGE_GROUP;

pub(crate) const GROUP: &str = "rbac.authorization.k8s.io";
/// Marks objects that get missing entries back when the server starts.
pub(super) const AUTO_UPDATE: &str = "rbac.authorization.kubernetes.io/autoupdate";

/// Names of roles can contain more characters than other names, for example `system:basic-user`.
pub(super) fn is_name(name: &str) -> bool {
    !["", ".", ".."].contains(&name) && name.len() <= 253 && !name.contains(['/', '%'])
}

pub(super) fn set_role_defaults(role: &mut Value) {
    set_default(role, "rules", json!([]));
}

pub(super) fn set_binding_defaults(binding: &mut Value) {
    if let Some(role) = binding.get_mut("roleRef") {
        set_default(role, "apiGroup", GROUP);
    }
    let subjects = binding.get_mut("subjects").and_then(Value::as_array_mut);
    for subject in subjects.into_iter().flatten() {
        let group = if subject["kind"] == "ServiceAccount" {
            ""
        } else {
            GROUP
        };
        set_default(subject, "apiGroup", group);
    }
}

pub(super) fn validate_role(role: &Value, causes: &mut Vec<Cause>) {
    validate_rules(role, true, causes);
}

pub(super) fn validate_cluster_role(role: &Value, causes: &mut Vec<Cause>) {
    validate_rules(role, false, causes);
    let selectors = at(role, &["aggregationRule", "clusterRoleSelectors"]);
    if !role["aggregationRule"].is_null() && items(selectors).is_empty() {
        let field = "aggregationRule.clusterRoleSelectors";
        causes.push(Cause::required(field, "at least one is required"));
    }
}

fn validate_rules(role: &Value, is_namespaced: bool, causes: &mut Vec<Cause>) {
    for (index, rule) in items(&role["rules"]).iter().enumerate() {
        let field = |name: &str| format!("rules[{index}].{name}");
        let is_empty = |name: &str| items(&rule[name]).is_empty();
        if is_empty("verbs") {
            let detail = "verbs must contain at least one value";
            causes.push(Cause::required(field("verbs"), detail));
        }
        if !is_empty("nonResourceURLs") {
            if is_namespaced {
                let detail = "namespaced rules cannot apply to non-resource URLs";
                let paths = &rule["nonResourceURLs"];
                causes.push(Cause::invalid(field("nonResourceURLs"), paths, detail));
            }
            let others = ["apiGroups", "resources", "resourceNames"];
            if others.iter().any(|name| !is_empty(name)) {
                let detail = "rules cannot apply to both regular resources and non-resource URLs";
                let paths = &rule["nonResourceURLs"];
                causes.push(Cause::invalid(field("nonResourceURLs"), paths, detail));
            }
            continue;
        }
        for (name, detail) in [
            (
                "apiGroups",
                "resource rules must supply at least one api group",
            ),
            (
                "resources",
                "resource rules must supply at least one resource",
            ),
        ] {
            if is_empty(name) {
                causes.push(Cause::required(field(name), detail));
            }
        }
    }
}

pub(super) fn validate_binding(binding: &Value, causes: &mut Vec<Cause>) {
    let role = &binding["roleRef"];
    let kinds: &[&str] = if binding["kind"] == "RoleBinding" {
        &["Role", "ClusterRole"]
    } else {
        &["ClusterRole"]
    };
    if role["apiGroup"] != GROUP {
        let detail = format!("supported values: {GROUP:?}");
        causes.push(Cause::invalid(
            "roleRef.apiGroup",
            &role["apiGroup"],
            &detail,
        ));
    }
    if !kinds.contains(&text(role, &["kind"])) {
        let detail = format!("must be one of: {}", kinds.join(", "));
        causes.push(Cause::invalid("roleRef.kind", &role["kind"], &detail));
    }
    let name = text(role, &["name"]);
    if name.is_empty() {
        causes.push(Cause::required("roleRef.name", ""));
    } else if !is_name(name) {
        let detail = "must be the name of a role";
        causes.push(Cause::invalid("roleRef.name", &role["name"], detail));
    }
    for (index, subject) in items(&binding["subjects"]).iter().enumerate() {
        let field = |name: &str| format!("subjects[{index}].{name}");
        if text(subject, &["name"]).is_empty() {
            causes.push(Cause::required(field("name"), ""));
        }
        let group = match text(subject, &["kind"]) {
            "ServiceAccount" => {
                if text(subject, &["namespace"]).is_empty() {
                    causes.push(Cause::required(field("namespace"), ""));
                }
                ""
            }
            "User" | "Group" => GROUP,
            _ => {
                let detail = "must be one of: ServiceAccount, User, Group";
                causes.push(Cause::invalid(field("kind"), &subject["kind"], detail));
                continue;
            }
        };
        if subject["apiGroup"] != group {
            let detail = format!("must be {group:?}");
            causes.push(Cause::invalid(
                field("apiGroup"),
                &subject["apiGroup"],
                &detail,
            ));
        }
    }
}

pub(super) fn validate_binding_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["roleRef"] != old["roleRef"] {
        let detail = "cannot change roleRef";
        causes.push(Cause::invalid("roleRef", &new["roleRef"], detail));
    }
}

const READ: [&str; 3] = ["get", "list", "watch"];
const WRITE: [&str; 5] = ["create", "delete", "deletecollection", "patch", "update"];

/// The ClusterRoles that every cluster has. `admin`, `edit`, and `view` consist of others, so that
/// extensions can add rules to them.
pub(super) fn cluster_roles() -> Vec<Value> {
    let rule = |group: &str, resources: &[&str], verbs: &[&str]| json!({"apiGroups": [group], "resources": resources, "verbs": verbs});
    let paths = |paths: &[&str]| json!({"nonResourceURLs": paths, "verbs": ["get"]});
    let role = |name: &str, rules: Value| {
        json!({
            "metadata": {
                "name": name,
                "labels": {"kubernetes.io/bootstrapping": "rbac-defaults"},
                "annotations": {AUTO_UPDATE: "true"},
            },
            "rules": rules,
        })
    };
    let everything = json!([
        {"apiGroups": ["*"], "resources": ["*"], "verbs": ["*"]},
        {"nonResourceURLs": ["*"], "verbs": ["*"]},
    ]);
    let identity = "authentication.k8s.io";
    let access = "authorization.k8s.io";
    let questions = ["selfsubjectaccessreviews", "selfsubjectrulesreviews"];
    let mut roles = vec![
        role("cluster-admin", everything),
        role(
            "system:basic-user",
            json!([
                rule(access, &questions, &["create"]),
                rule(identity, &["selfsubjectreviews"], &["create"]),
            ]),
        ),
        role(
            "system:discovery",
            json!([paths(&[
                "/api",
                "/api/*",
                "/apis",
                "/apis/*",
                "/healthz",
                "/livez",
                "/openapi",
                "/openapi/*",
                "/readyz",
                "/version",
                "/version/",
            ])]),
        ),
        role(
            "system:public-info-viewer",
            json!([paths(&[
                "/healthz",
                "/livez",
                "/readyz",
                "/version",
                "/version/"
            ])]),
        ),
        role(
            "system:monitoring",
            json!([paths(&[
                "/healthz",
                "/healthz/*",
                "/livez",
                "/livez/*",
                "/metrics",
                "/readyz",
                "/readyz/*",
            ])]),
        ),
        role(
            "system:service-account-issuer-discovery",
            json!([paths(&[
                "/.well-known/openid-configuration",
                "/.well-known/openid-configuration/",
                "/openid/v1/jwks",
                "/openid/v1/jwks/",
            ])]),
        ),
        role(
            "system:auth-delegator",
            json!([
                rule(identity, &["tokenreviews"], &["create"]),
                rule(access, &["subjectaccessreviews"], &["create"]),
            ]),
        ),
    ];

    let workloads = [
        "daemonsets",
        "deployments",
        "deployments/scale",
        "replicasets",
        "replicasets/scale",
        "statefulsets",
        "statefulsets/scale",
    ];
    let secrets = [
        "pods/attach",
        "pods/exec",
        "pods/portforward",
        "pods/proxy",
        "secrets",
        "services/proxy",
    ];
    let view = json!([
        rule(
            "",
            &[
                "bindings",
                "configmaps",
                "endpoints",
                "events",
                "limitranges",
                "namespaces",
                "namespaces/status",
                "persistentvolumeclaims",
                "persistentvolumeclaims/status",
                "pods",
                "pods/log",
                "pods/status",
                "replicationcontrollers",
                "replicationcontrollers/scale",
                "resourcequotas",
                "resourcequotas/status",
                "serviceaccounts",
                "services",
                "services/status",
            ],
            &READ
        ),
        rule(
            "apps",
            &[&["controllerrevisions"][..], &workloads].concat(),
            &READ
        ),
        rule(
            "apps",
            &[
                "daemonsets/status",
                "deployments/status",
                "replicasets/status",
                "statefulsets/status",
            ],
            &READ
        ),
        rule(
            "autoscaling",
            &[
                "horizontalpodautoscalers",
                "horizontalpodautoscalers/status",
            ],
            &READ
        ),
        rule(
            "batch",
            &["cronjobs", "cronjobs/status", "jobs", "jobs/status"],
            &READ
        ),
        rule("discovery.k8s.io", &["endpointslices"], &READ),
        rule(
            "networking.k8s.io",
            &["ingresses", "ingresses/status", "networkpolicies"],
            &READ
        ),
        rule(
            "policy",
            &["poddisruptionbudgets", "poddisruptionbudgets/status"],
            &READ
        ),
        rule(
            "resource.k8s.io",
            &[
                "resourceclaims",
                "resourceclaims/status",
                "resourceclaimtemplates",
            ],
            &READ
        ),
        rule(USAGE_GROUP, &["nodes", "pods"], &READ),
    ]);
    // Like upstream, without endpoints: they could lead an Ingress around NetworkPolicies of others.
    let edit = json!([
        rule("", &secrets, &READ),
        rule("", &["serviceaccounts"], &["impersonate"]),
        rule(
            "",
            &[
                "configmaps",
                "events",
                "persistentvolumeclaims",
                "pods",
                "replicationcontrollers",
                "replicationcontrollers/scale",
                "secrets",
                "serviceaccounts",
                "services",
            ],
            &WRITE
        ),
        rule(
            "",
            &[
                "pods/attach",
                "pods/exec",
                "pods/portforward",
                "pods/proxy",
                "services/proxy",
            ],
            &WRITE
        ),
        rule("", &["pods/eviction", "serviceaccounts/token"], &["create"]),
        rule("apps", &workloads, &WRITE),
        rule("autoscaling", &["horizontalpodautoscalers"], &WRITE),
        rule("batch", &["cronjobs", "jobs"], &WRITE),
        rule(
            "coordination.k8s.io",
            &["leases"],
            &[&READ[..], &WRITE].concat()
        ),
        rule(
            "networking.k8s.io",
            &["ingresses", "networkpolicies"],
            &WRITE
        ),
        rule("policy", &["poddisruptionbudgets"], &WRITE),
        rule(
            "resource.k8s.io",
            &["resourceclaims", "resourceclaimtemplates"],
            &WRITE
        ),
    ]);
    let admin = json!([
        rule(access, &["localsubjectaccessreviews"], &["create"]),
        rule(
            GROUP,
            &["rolebindings", "roles"],
            &[&READ[..], &WRITE].concat()
        ),
    ]);
    // Each of these also contains the ones before it.
    for (name, rules, next) in [
        ("admin", admin, None),
        ("edit", edit, Some("admin")),
        ("view", view, Some("edit")),
    ] {
        let key = |name: &str| format!("{GROUP}/aggregate-to-{name}");
        let mut part = role(&format!("system:aggregate-to-{name}"), rules);
        part["metadata"]["labels"][key(name)] = "true".into();
        roles.push(part);
        let mut whole = role(name, json!([]));
        if let Some(next) = next {
            whole["metadata"]["labels"][key(next)] = "true".into();
        }
        whole["aggregationRule"] =
            json!({"clusterRoleSelectors": [{"matchLabels": {key(name): "true"}}]});
        roles.push(whole);
    }
    roles
}

/// Who has these roles from the beginning.
pub(super) fn cluster_role_bindings() -> Vec<Value> {
    let authenticated = "system:authenticated";
    [
        ("cluster-admin", &["system:masters"][..]),
        ("system:basic-user", &[authenticated]),
        ("system:discovery", &[authenticated]),
        ("system:monitoring", &["system:monitoring"]),
        (
            "system:public-info-viewer",
            &[authenticated, "system:unauthenticated"],
        ),
        (
            "system:service-account-issuer-discovery",
            &["system:serviceaccounts"],
        ),
    ]
    .into_iter()
    .map(|(name, groups)| {
        let subject = |group: &&str| json!({"kind": "Group", "apiGroup": GROUP, "name": group});
        json!({
            "metadata": {
                "name": name,
                "labels": {"kubernetes.io/bootstrapping": "rbac-defaults"},
                "annotations": {AUTO_UPDATE: "true"},
            },
            "roleRef": {"apiGroup": GROUP, "kind": "ClusterRole", "name": name},
            "subjects": groups.iter().map(subject).collect::<Vec<_>>(),
        })
    })
    .collect()
}
