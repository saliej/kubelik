//! Validation rules shared by all resource types.

use std::collections::HashSet;

use serde_json::Value;

use super::document::{at, items, text};
use super::error::Cause;
use super::rbac;
use super::resource::{API_SERVICES, CLUSTER_TRUST_BUNDLES, IP_ADDRESSES, NAMESPACES, Resource};
use super::selector::matches_labels;

const LABEL_RULE: &str = "must consist of at most 63 lower case alphanumeric characters or '-', \
                          and must start and end with an alphanumeric character";
pub(super) const SUBDOMAIN_RULE: &str = "must consist of at most 253 lower case alphanumeric characters, '-' \
                              or '.', and must start and end with an alphanumeric character";
const QUALIFIED_RULE: &str = "must be at most 63 alphanumeric characters, '-', '_' or '.', start \
                              and end with an alphanumeric character, and can have a DNS subdomain \
                              prefix followed by '/'";
pub(super) const MAX_ANNOTATIONS: usize = 256 * 1024;

/// Whether `text` is a DNS label as defined by RFC 1123.
pub(crate) fn is_dns_label(text: &str) -> bool {
    let bytes = text.as_bytes();
    let is_alphanumeric = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    bytes.len() <= 63
        && bytes.first().is_some_and(is_alphanumeric)
        && bytes.last().is_some_and(is_alphanumeric)
        && bytes
            .iter()
            .all(|byte| is_alphanumeric(byte) || *byte == b'-')
}

/// Whether `text` is a DNS subdomain as defined by RFC 1123. Like Kubernetes, this does not limit
/// the length of the single labels.
pub(crate) fn is_dns_subdomain(text: &str) -> bool {
    text.len() <= 253
        && text.split('.').all(|label| {
            let bytes = label.as_bytes();
            let is_alphanumeric = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
            bytes.first().is_some_and(is_alphanumeric)
                && bytes.last().is_some_and(is_alphanumeric)
                && bytes
                    .iter()
                    .all(|byte| is_alphanumeric(byte) || *byte == b'-')
        })
}

/// Whether `text` is valid as a label value or as the last part of a label key.
pub(crate) fn is_label_value(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.is_empty()
        || bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
}

pub(crate) fn is_qualified_name(text: &str) -> bool {
    let (prefix_is_valid, name) = match text.split_once('/') {
        Some((prefix, name)) => (is_dns_subdomain(prefix), name),
        None => (true, text),
    };
    prefix_is_valid && !name.is_empty() && is_label_value(name)
}

pub(super) fn metadata(resource: &Resource, document: &Value, causes: &mut Vec<Cause>) {
    let name = at(document, &["metadata", "name"]);
    match name.as_str().unwrap_or_default() {
        "" => causes.push(Cause::required(
            "metadata.name",
            "name or generateName is required",
        )),
        text if resource.is(&NAMESPACES) && !is_dns_label(text) => {
            causes.push(Cause::invalid("metadata.name", name, LABEL_RULE));
        }
        // The type checks its names itself.
        _ if resource.is(&IP_ADDRESSES)
            || resource.is(&API_SERVICES)
            || resource.is(&CLUSTER_TRUST_BUNDLES) => {}
        text if resource.group == rbac::GROUP => {
            if !rbac::is_name(text) {
                let detail = "must be at most 253 characters without '/' and '%'";
                causes.push(Cause::invalid("metadata.name", name, detail));
            }
        }
        text if !is_dns_subdomain(text) => {
            causes.push(Cause::invalid("metadata.name", name, SUBDOMAIN_RULE));
        }
        _ => {}
    }

    labels(
        at(document, &["metadata", "labels"]),
        "metadata.labels",
        causes,
    );

    let annotations = at(document, &["metadata", "annotations"]);
    for key in annotations
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, _)| key)
    {
        if !is_qualified_name(&key.to_ascii_lowercase()) {
            let key = Value::from(key.as_str());
            causes.push(Cause::invalid("metadata.annotations", &key, QUALIFIED_RULE));
        }
    }
    if annotations_size(annotations) > MAX_ANNOTATIONS {
        causes.push(Cause {
            field: "metadata.annotations".to_owned(),
            reason: "FieldValueTooLong",
            message: format!("Too long: must have at most {MAX_ANNOTATIONS} bytes"),
        });
    }

    for (index, finalizer) in items(at(document, &["metadata", "finalizers"]))
        .iter()
        .enumerate()
    {
        if !finalizer.as_str().is_some_and(is_qualified_name) {
            let field = format!("metadata.finalizers[{index}]");
            causes.push(Cause::invalid(field, finalizer, QUALIFIED_RULE));
        }
    }
}

const LABEL_VALUE_RULE: &str = "must be empty or at most 63 alphanumeric characters, '-', '_' or \
                                '.', and must start and end with an alphanumeric character";

pub(super) fn labels(labels: &Value, field: &str, causes: &mut Vec<Cause>) {
    for (key, value) in labels.as_object().into_iter().flatten() {
        if !is_qualified_name(key) {
            let key = Value::from(key.as_str());
            causes.push(Cause::invalid(field, &key, QUALIFIED_RULE));
        }
        if !value.as_str().is_some_and(is_label_value) {
            causes.push(Cause::invalid(field, value, LABEL_VALUE_RULE));
        }
    }
}

/// Check the keys and values that a selector looks for.
pub(super) fn selector_labels(selector: &Value, field: &str, causes: &mut Vec<Cause>) {
    let expected = at(selector, &["matchLabels"]);
    labels(expected, &format!("{field}.matchLabels"), causes);
    let expressions = items(at(selector, &["matchExpressions"])).iter();
    for (index, expression) in expressions.enumerate() {
        let field = format!("{field}.matchExpressions[{index}]");
        if !is_qualified_name(text(expression, &["key"])) {
            let detail = QUALIFIED_RULE;
            causes.push(Cause::invalid(
                format!("{field}.key"),
                &expression["key"],
                detail,
            ));
        }
        for (index, value) in items(&expression["values"]).iter().enumerate() {
            if !value.as_str().is_some_and(is_label_value) {
                let field = format!("{field}.values[{index}]");
                causes.push(Cause::invalid(field, value, LABEL_VALUE_RULE));
            }
        }
    }
}

/// Check a selector with `matchLabels` and `matchExpressions`. It can be missing.
pub(super) fn validate_selector(selector: &Value, field: &str, causes: &mut Vec<Cause>) {
    selector_labels(selector, field, causes);
    if let Err(error) = matches_labels(selector, &Value::Null) {
        causes.push(Cause::invalid(field, selector, &error));
    }
}

/// Check an optional number.
pub(super) fn not_negative(document: &Value, key: &str, field: &str, causes: &mut Vec<Cause>) {
    let value = &document[key];
    if value.as_i64().is_some_and(|number| number < 0) {
        let detail = "must be greater than or equal to 0";
        causes.push(Cause::invalid(format!("{field}.{key}"), value, detail));
    }
}

/// The size of all annotations together, which has a limit.
pub(super) fn annotations_size(annotations: &Value) -> usize {
    let annotations = annotations.as_object().into_iter().flatten();
    let sizes = annotations.map(|(key, value)| key.len() + value.as_str().map_or(0, str::len));
    sizes.sum()
}

/// Check an optional number that must be positive.
pub(super) fn at_least_one(document: &Value, key: &str, field: &str, causes: &mut Vec<Cause>) {
    let value = &document[key];
    if value.as_i64().is_some_and(|number| number < 1) {
        let detail = "must be greater than 0";
        causes.push(Cause::invalid(format!("{field}.{key}"), value, detail));
    }
}

/// Check an optional field against the allowed values.
pub(super) fn one_of(
    document: &Value,
    path: &[&str],
    field: &str,
    allowed: &[&str],
    causes: &mut Vec<Cause>,
) {
    if at(document, path).is_null() {
        return;
    }
    let value = text(document, path);
    if !allowed.contains(&value) {
        causes.push(Cause::unsupported(field, value, allowed));
    }
}

/// Check that the entries of a list have valid and different names. Returns the names.
pub(super) fn unique_names<'a>(
    list: &'a Value,
    field: &str,
    seen: &mut HashSet<&'a str>,
    causes: &mut Vec<Cause>,
) {
    for (index, item) in items(list).iter().enumerate() {
        let field = format!("{field}[{index}].name");
        let name = text(item, &["name"]);
        if name.is_empty() {
            causes.push(Cause::required(field, ""));
        } else if !is_dns_label(name) {
            causes.push(Cause::invalid(field, &item["name"], LABEL_RULE));
        } else if !seen.insert(name) {
            causes.push(Cause::duplicate(field, name));
        }
    }
}

/// Explain why a path cannot refer to a part of a volume.
pub(crate) fn check_sub_path(path: &str) -> Result<(), &'static str> {
    if path.starts_with('/') {
        Err("must be a relative path")
    } else if path.split('/').any(|part| part == "..") {
        Err("must not contain '..'")
    } else {
        Ok(())
    }
}

/// Parse a Kubernetes quantity such as `100m`, `1.5Gi` or `1e3`.
pub(crate) fn quantity(value: &Value) -> Option<f64> {
    if let Some(number) = value.as_f64() {
        return Some(number);
    }
    let text = value.as_str()?;
    let suffixes = [
        ("Ki", 1024.0),
        ("Mi", 1024f64.powi(2)),
        ("Gi", 1024f64.powi(3)),
        ("Ti", 1024f64.powi(4)),
        ("Pi", 1024f64.powi(5)),
        ("Ei", 1024f64.powi(6)),
        ("n", 1e-9),
        ("u", 1e-6),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
    ];
    let (number, factor) = suffixes
        .iter()
        .find_map(|(suffix, factor)| Some((text.strip_suffix(suffix)?, *factor)))
        .unwrap_or((text, 1.0));
    // Rust also accepts words such as "inf", which are not quantities.
    let is_number = number
        .bytes()
        .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte));
    let number: f64 = number.parse().ok().filter(|_| is_number)?;
    number.is_finite().then_some(number * factor)
}

/// Write an amount of a resource in the usual form, such as `100m` or `1Gi`.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub(crate) fn quantity_text(resource: &str, amount: f64) -> String {
    let whole = amount.round();
    if (amount - whole).abs() > 1e-6 {
        // Like upstream, never less than the real amount.
        return format!("{}m", (amount * 1000.0 - 1e-3).ceil() as i64);
    }
    let whole = whole as i64;
    let is_size = ["memory", "storage", "hugepages"]
        .iter()
        .any(|kind| resource.contains(kind))
        && !resource.starts_with("count/");
    let units = [("Ti", 40), ("Gi", 30), ("Mi", 20), ("Ki", 10)];
    units
        .iter()
        .find(|(_, bits)| is_size && whole > 0 && whole % (1 << bits) == 0)
        .map_or_else(
            || whole.to_string(),
            |(unit, bits)| format!("{}{unit}", whole >> bits),
        )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        check_sub_path, is_dns_label, is_dns_subdomain, is_qualified_name, quantity, quantity_text,
    };

    #[test]
    fn names_follow_the_dns_rules() {
        for name in ["a", "my-pc", "a.b-c.d1", "0"] {
            assert!(is_dns_subdomain(name), "{name}");
        }
        for name in [
            "",
            "My-PC",
            "my_pc",
            "-a",
            "a-",
            "a..b",
            "a.",
            "ä",
            &"a".repeat(254),
        ] {
            assert!(!is_dns_subdomain(name), "{name}");
        }
        assert!(is_dns_label(&"a".repeat(63)));
        assert!(!is_dns_label(&"a".repeat(64)) && !is_dns_label("a.b"));
    }

    #[test]
    fn label_keys_can_have_a_prefix() {
        for name in ["app", "example.com/App_1", "a.b"] {
            assert!(is_qualified_name(name), "{name}");
        }
        for name in ["", "/a", "a/", "a/b/c", "A.com/b", "a b"] {
            assert!(!is_qualified_name(name), "{name}");
        }
    }

    #[test]
    fn quantities_have_units() {
        for (value, expected) in [
            (json!("100m"), Some(0.1)),
            (json!("1.5Gi"), Some(1_610_612_736.0)),
            (json!("1e3"), Some(1000.0)),
            (json!("2E"), Some(2e18)),
            (json!(2), Some(2.0)),
            (json!("inf"), None),
            (json!("1 Gi"), None),
            (json!(""), None),
            (json!("Gi"), None),
        ] {
            assert_eq!(quantity(&value), expected, "{value}");
        }
    }

    #[test]
    fn amounts_are_written_with_units() {
        for (resource, amount, expected) in [
            ("cpu", 1.0, "1"),
            ("cpu", 0.1 + 0.2, "300m"),
            ("limits.cpu", 1.5, "1500m"),
            ("requests.memory", 1_073_741_824.0, "1Gi"),
            ("memory", 1536.0 * 1024.0, "1536Ki"),
            ("memory", 1000.0, "1000"),
            ("memory", 0.0, "0"),
            ("pods", 1024.0, "1024"),
        ] {
            assert_eq!(quantity_text(resource, amount), expected);
        }
    }

    #[test]
    fn sub_paths_must_be_relative() {
        assert_eq!(check_sub_path("a/b..c"), Ok(()));
        for path in ["/a", "a/../b", ".."] {
            assert!(check_sub_path(path).is_err(), "{path}");
        }
    }
}
