//! Configurations of webhooks that decide about requests.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::conditions::{self, Conditions};
use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::selector::matches_labels;
use super::validation::{is_dns_label, is_dns_subdomain, one_of};

pub(super) const GROUP: &str = "admissionregistration.k8s.io";

const OPERATIONS: [&str; 5] = ["*", "CONNECT", "CREATE", "DELETE", "UPDATE"];
const SIDE_EFFECTS: [&str; 2] = ["None", "NoneOnDryRun"];
const REVIEW_VERSIONS: [&str; 2] = ["v1", "v1beta1"];

pub(super) fn set_validating_defaults(configuration: &mut Value) {
    set_defaults(configuration, false);
}

pub(super) fn set_mutating_defaults(configuration: &mut Value) {
    set_defaults(configuration, true);
}

fn set_defaults(configuration: &mut Value, is_mutating: bool) {
    let hooks = configuration["webhooks"].as_array_mut();
    for hook in hooks.into_iter().flatten().filter(|hook| hook.is_object()) {
        set_default(hook, "failurePolicy", "Fail");
        set_match_defaults(hook);
        set_default(hook, "timeoutSeconds", 10);
        if is_mutating {
            set_default(hook, "reinvocationPolicy", "Never");
        }
        set_rule_defaults(&mut hook["rules"]);
        set_client_defaults(&mut hook["clientConfig"]);
    }
}

/// What selects requests is the same for webhooks and policies.
pub(super) fn set_match_defaults(target: &mut Value) {
    set_default(target, "matchPolicy", "Equivalent");
    set_default(target, "namespaceSelector", json!({}));
    set_default(target, "objectSelector", json!({}));
}

pub(super) fn set_rule_defaults(rules: &mut Value) {
    for rule in rules.as_array_mut().into_iter().flatten() {
        if rule.is_object() {
            set_default(rule, "scope", "*");
        }
    }
}

pub(super) fn set_client_defaults(client: &mut Value) {
    if at(client, &["service"]).is_object() {
        set_default(&mut client["service"], "port", 443);
    }
}

pub(super) fn validate_validating(configuration: &Value, causes: &mut Vec<Cause>) {
    validate(configuration, false, causes);
}

pub(super) fn validate_mutating(configuration: &Value, causes: &mut Vec<Cause>) {
    validate(configuration, true, causes);
}

fn validate(configuration: &Value, is_mutating: bool, causes: &mut Vec<Cause>) {
    let environment = conditions::environment();
    let mut names = HashSet::new();
    for (index, hook) in items(&configuration["webhooks"]).iter().enumerate() {
        let path = format!("webhooks[{index}]");
        let at_field = |field: &str| format!("{path}.{field}");
        let name = text(hook, &["name"]);
        if name.is_empty() {
            causes.push(Cause::required(at_field("name"), ""));
        } else if !is_dns_subdomain(name) || name.split('.').count() < 3 {
            let detail = "should be a domain with at least three segments separated by dots";
            causes.push(Cause::invalid(at_field("name"), &name.into(), detail));
        } else if !names.insert(name) {
            causes.push(Cause::duplicate(at_field("name"), name));
        }
        validate_rules(&hook["rules"], &at_field("rules"), &OPERATIONS, causes);
        let mut choose = |key: &str, allowed: &[&str]| {
            one_of(hook, &[key], &at_field(key), allowed, causes);
        };
        choose("failurePolicy", &["Fail", "Ignore"]);
        choose("matchPolicy", &["Equivalent", "Exact"]);
        choose("sideEffects", &SIDE_EFFECTS);
        if is_mutating {
            choose("reinvocationPolicy", &["IfNeeded", "Never"]);
        }
        if hook["sideEffects"].is_null() {
            let detail = format!("must specify one of {}", SIDE_EFFECTS.join(", "));
            causes.push(Cause::required(at_field("sideEffects"), &detail));
        }
        let timeout = &hook["timeoutSeconds"];
        if timeout
            .as_i64()
            .is_some_and(|seconds| !(1..=30).contains(&seconds))
        {
            let detail = "the timeout value must be between 1 and 30 seconds";
            causes.push(Cause::invalid(at_field("timeoutSeconds"), timeout, detail));
        }
        validate_selectors(hook, &path, causes);
        let versions = (
            &hook["admissionReviewVersions"],
            at_field("admissionReviewVersions"),
        );
        validate_client(&hook["clientConfig"], &at_field("clientConfig"), causes);
        validate_versions(versions.0, &versions.1, &REVIEW_VERSIONS, causes);
        Conditions::compile(
            &hook["matchConditions"],
            &environment,
            &at_field("matchConditions"),
            causes,
        );
    }
}

pub(super) fn validate_selectors(target: &Value, path: &str, causes: &mut Vec<Cause>) {
    for key in ["namespaceSelector", "objectSelector"] {
        if let Err(error) = matches_labels(&target[key], &Value::Null) {
            causes.push(Cause::invalid(
                format!("{path}.{key}"),
                &target[key],
                &error,
            ));
        }
    }
}

pub(super) fn validate_rules(
    rules: &Value,
    path: &str,
    operations: &[&str],
    causes: &mut Vec<Cause>,
) {
    for (index, rule) in items(rules).iter().enumerate() {
        let at_field = |field: &str| format!("{path}[{index}].{field}");
        for (key, what, can_be_empty) in [
            ("operations", "operations", false),
            ("apiGroups", "API groups", true),
            ("apiVersions", "API versions", false),
        ] {
            let field = at_field(key);
            let values = items(&rule[key]);
            if values.is_empty() {
                causes.push(Cause::required(&field, ""));
            }
            if values.len() > 1 && values.iter().any(|value| value == "*") {
                let detail = format!("if '*' is present, must not specify other {what}");
                causes.push(Cause::invalid(&field, &rule[key], &detail));
            }
            for (index, value) in values.iter().enumerate() {
                let field = format!("{field}[{index}]");
                let value = value.as_str().unwrap_or_default();
                if key == "operations" && !operations.contains(&value) {
                    causes.push(Cause::unsupported(field, value, operations));
                } else if value.is_empty() && !can_be_empty {
                    causes.push(Cause::required(field, ""));
                }
            }
        }
        validate_resources(&rule["resources"], &at_field("resources"), causes);
        let scopes = ["*", "Cluster", "Namespaced"];
        one_of(rule, &["scope"], &at_field("scope"), &scopes, causes);
    }
}

fn validate_resources(resources: &Value, path: &str, causes: &mut Vec<Cause>) {
    let all: Vec<_> = items(resources)
        .iter()
        .map(|value| value.as_str().unwrap_or_default())
        .collect();
    if all.is_empty() {
        causes.push(Cause::required(path, ""));
    }
    for (index, resource) in all.iter().enumerate() {
        let field = format!("{path}[{index}]");
        if resource.is_empty() {
            causes.push(Cause::required(field, ""));
            continue;
        }
        let Some((plural, subresource)) = resource.split_once('/') else {
            continue;
        };
        for wide in [format!("{plural}/*"), format!("*/{subresource}")] {
            if all[..index].contains(&wide.as_str()) {
                let detail = format!("if '{wide}' is present, must not specify {resource}");
                causes.push(Cause::invalid(&field, &(*resource).into(), &detail));
            }
        }
    }
    if all.len() > 1 && all.contains(&"*/*") {
        let detail = "if '*/*' is present, must not specify other resources";
        causes.push(Cause::invalid(path, resources, detail));
    }
    let is_plain = |resource: &&str| *resource != "*" && !resource.contains('/');
    if all.contains(&"*") && all.iter().any(is_plain) {
        let detail = "if '*' is present, must not specify other resources without subresources";
        causes.push(Cause::invalid(path, resources, detail));
    }
}

/// Check how the server reaches a webhook.
pub(super) fn validate_client(client: &Value, path: &str, causes: &mut Vec<Cause>) {
    let (url, service) = (&client["url"], &client["service"]);
    if url.is_null() == service.is_null() {
        let detail = "exactly one of url or service is required";
        causes.push(Cause::required(path, detail));
    } else if let Some(url) = url.as_str() {
        if let Err(error) = parse_url(url) {
            let detail = format!("{error}; desired format: https://host[/path]");
            causes.push(Cause::invalid(format!("{path}.url"), &url.into(), &detail));
        }
    } else {
        validate_service(service, &format!("{path}.service"), causes);
    }
}

fn validate_service(service: &Value, path: &str, causes: &mut Vec<Cause>) {
    for key in ["name", "namespace"] {
        if text(service, &[key]).is_empty() {
            causes.push(Cause::required(format!("{path}.{key}"), ""));
        }
    }
    let port = &service["port"];
    if port
        .as_i64()
        .is_some_and(|port| !(1..=65535).contains(&port))
    {
        let detail = "port is not valid: must be between 1 and 65535, inclusive";
        causes.push(Cause::invalid(format!("{path}.port"), port, detail));
    }
    let route = text(service, &["path"]);
    if ["", "/"].contains(&route) {
        return;
    }
    let steps = route.strip_prefix('/').map(|rest| {
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        rest.split('/').all(is_dns_subdomain)
    });
    if steps != Some(true) {
        let detail = "must start with '/', and its parts must consist of lower case \
                      alphanumeric characters, '-' or '.'";
        let route = &service["path"];
        causes.push(Cause::invalid(format!("{path}.path"), route, detail));
    }
}

/// Split the address of a webhook into its host, port, and path.
pub(crate) fn parse_url(url: &str) -> Result<(&str, u16, &str), &'static str> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("'https' is the only allowed URL scheme")?;
    if url.contains('#') {
        return Err("fragments are not permitted in the URL");
    }
    if url.contains('?') {
        return Err("query parameters are not permitted in the URL");
    }
    let is_printable = |byte: u8| byte.is_ascii_graphic();
    if !url.bytes().all(is_printable) {
        return Err("url must be a valid URL");
    }
    let (authority, path) = match rest.find('/') {
        Some(position) => rest.split_at(position),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return Err("user information is not permitted in the URL");
    }
    let (host, port) = match authority.rsplit_once(':') {
        // An IPv6 address without a port.
        Some((_, last)) if last.contains(']') => (authority, 443),
        Some((host, port)) => (host, port.parse().map_err(|_| "the port is not valid")?),
        None => (authority, 443),
    };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err("host must be specified");
    }
    Ok((host, port, path))
}

/// Check which forms of the question a webhook understands. The server knows `accepted`.
pub(super) fn validate_versions(
    versions: &Value,
    path: &str,
    accepted: &[&str],
    causes: &mut Vec<Cause>,
) {
    let list = items(versions);
    if list.is_empty() {
        let detail = format!("must specify one of {}", accepted.join(", "));
        causes.push(Cause::required(path, &detail));
        return;
    }
    for (index, version) in list.iter().enumerate() {
        let field = format!("{path}[{index}]");
        if list[..index].contains(version) {
            causes.push(Cause::invalid(field, version, "duplicate version"));
        } else if !version.as_str().is_some_and(is_dns_label) {
            causes.push(Cause::invalid(field, version, "must be a DNS label"));
        }
    }
    let is_accepted = |version: &Value| accepted.iter().any(|known| version == known);
    if !list.iter().any(is_accepted) {
        let detail = format!("must include at least one of {}", accepted.join(", "));
        causes.push(Cause::invalid(path, versions, &detail));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configuration() -> Value {
        json!({"webhooks": [{
            "name": "a.example.org",
            "sideEffects": "None",
            "admissionReviewVersions": ["v2", "v1"],
            "clientConfig": {"service": {"name": "a", "namespace": "b", "path": "/c/d"}},
            "rules": [{
                "operations": ["CREATE"],
                "apiGroups": [""],
                "apiVersions": ["v1"],
                "resources": ["pods", "pods/status"],
            }],
            "matchConditions": [{"name": "a", "expression": "request.operation == 'CREATE'"}],
        }]})
    }

    fn check(configuration: &Value) -> Vec<Cause> {
        let mut causes = Vec::new();
        validate_mutating(configuration, &mut causes);
        causes
    }

    #[test]
    fn configurations_get_defaults() {
        let mut configuration = configuration();
        set_mutating_defaults(&mut configuration);
        let hook = &configuration["webhooks"][0];
        for (key, expected) in [
            ("failurePolicy", json!("Fail")),
            ("matchPolicy", json!("Equivalent")),
            ("timeoutSeconds", json!(10)),
            ("reinvocationPolicy", json!("Never")),
            ("objectSelector", json!({})),
        ] {
            assert_eq!(hook[key], expected);
        }
        assert_eq!(hook["rules"][0]["scope"], "*");
        assert_eq!(hook["clientConfig"]["service"]["port"], 443);
        assert_eq!(check(&configuration), []);
    }

    #[test]
    fn wrong_configurations_are_refused() {
        let client = "/webhooks/0/clientConfig";
        let rule = "/webhooks/0/rules/0";
        for (path, key, value, field) in [
            ("/webhooks/0", "name", json!("a.b"), "webhooks[0].name"),
            (
                "/webhooks/0",
                "timeoutSeconds",
                json!(31),
                "webhooks[0].timeoutSeconds",
            ),
            (
                "/webhooks/0",
                "sideEffects",
                json!("Some"),
                "webhooks[0].sideEffects",
            ),
            (
                "/webhooks/0",
                "admissionReviewVersions",
                json!(["v2"]),
                "webhooks[0].admissionReviewVersions",
            ),
            (
                client,
                "url",
                json!("https://a"),
                "webhooks[0].clientConfig",
            ),
            (
                rule,
                "operations",
                json!(["GET"]),
                "webhooks[0].rules[0].operations[0]",
            ),
            (
                rule,
                "apiVersions",
                json!(["*", "v1"]),
                "webhooks[0].rules[0].apiVersions",
            ),
            (
                rule,
                "resources",
                json!(["pods/*", "pods/status"]),
                "webhooks[0].rules[0].resources[1]",
            ),
            (
                rule,
                "resources",
                json!(["*", "pods"]),
                "webhooks[0].rules[0].resources",
            ),
        ] {
            let mut configuration = configuration();
            configuration.pointer_mut(path).expect(path)[key] = value;
            let causes = check(&configuration);
            let fields: Vec<_> = causes.iter().map(|cause| cause.field.as_str()).collect();
            assert_eq!(fields, [field]);
        }
    }

    #[test]
    fn urls_have_a_host() {
        assert_eq!(parse_url("https://a.b"), Ok(("a.b", 443, "/")));
        assert_eq!(parse_url("https://a:8443/x/y"), Ok(("a", 8443, "/x/y")));
        assert_eq!(parse_url("https://[::1]:1/"), Ok(("::1", 1, "/")));
        assert_eq!(parse_url("https://[::1]"), Ok(("::1", 443, "/")));
        for url in [
            "http://a",
            "https://",
            "https://a#b",
            "https://a?b",
            "https://a@b",
            "https://a:b",
            "https://a/\r\n",
        ] {
            assert!(parse_url(url).is_err(), "{url}");
        }
    }
}
