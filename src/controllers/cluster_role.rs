//! Fills ClusterRoles that consist of other ones.

use serde_json::{Value, json};

use super::Pass;
use crate::api::document::{at, items, name};
use crate::api::{ApiError, CLUSTER_ROLES, Part, matches_labels};

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let mut roles = pass.list(&CLUSTER_ROLES)?;
    roles.sort_by(|a, b| name(a).cmp(name(b)));
    for role in roles
        .iter()
        .filter(|role| !role["aggregationRule"].is_null())
    {
        let rules = combine(role, &roles);
        if role["rules"] != rules {
            let patch = json!({"rules": rules});
            let result = pass.patch(&CLUSTER_ROLES, role, Part::Main, patch);
            pass.check(role, result.map(|_| ()));
        }
    }
    Ok(())
}

/// Collect the rules of all roles that the selectors choose.
fn combine(role: &Value, all: &[Value]) -> Value {
    let selectors = items(at(role, &["aggregationRule", "clusterRoleSelectors"]));
    let is_selected = |other: &&Value| {
        let labels = at(other, &["metadata", "labels"]);
        // Selectors that are not valid choose nothing.
        let mut matches = selectors
            .iter()
            .map(|selector| matches_labels(selector, labels));
        name(other) != name(role) && matches.any(|result| result == Ok(true))
    };
    let mut rules: Vec<&Value> = Vec::new();
    for rule in all
        .iter()
        .filter(is_selected)
        .flat_map(|other| items(&other["rules"]))
    {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    json!(rules)
}
