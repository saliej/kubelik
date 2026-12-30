//! Label and field selectors.

use std::borrow::Cow;

use serde_json::{Value, json};

use super::ApiError;
use super::document::{at, items, text};
use super::resource::{PODS, Resource};
use super::validation::{is_label_value, is_qualified_name};

/// Conditions on labels and fields. All of them must hold.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    labels: Vec<LabelRequirement>,
    fields: Vec<FieldRequirement>,
}

#[derive(Debug, Clone)]
struct LabelRequirement {
    key: String,
    operator: Operator,
}

#[derive(Debug, Clone)]
enum Operator {
    Exists,
    Missing,
    In(Vec<String>),
    NotIn(Vec<String>),
}

#[derive(Debug, Clone)]
struct FieldRequirement {
    path: Vec<String>,
    value: String,
    equal: bool,
}

impl Filter {
    /// Parse the `labelSelector` and `fieldSelector` parameters. Empty strings select everything.
    pub fn parse(resource: &Resource, labels: &str, fields: &str) -> Result<Self, ApiError> {
        Ok(Self {
            labels: split_requirements(labels)
                .map(parse_label)
                .collect::<Result<_, _>>()
                .map_err(|error| {
                    ApiError::bad_request(format!(
                        "unable to parse label selector {labels:?}: {error}"
                    ))
                })?,
            fields: fields
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| parse_field(resource, part))
                .collect::<Result<_, _>>()?,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.fields.is_empty()
    }

    /// The name, if only the object with this name can match.
    pub(crate) fn name(&self) -> Option<&str> {
        let mut fields = self.fields.iter();
        let field = fields.find(|field| field.equal && field.path == ["metadata", "name"]);
        field.map(|field| field.value.as_str())
    }

    pub fn matches(&self, document: &Value) -> bool {
        let labels = at(document, &["metadata", "labels"]);
        self.labels.iter().all(|requirement| {
            let value = labels.get(&requirement.key).and_then(Value::as_str);
            match &requirement.operator {
                Operator::Exists => value.is_some(),
                Operator::Missing => value.is_none(),
                Operator::In(values) => value.is_some_and(|value| contains(values, value)),
                // As in Kubernetes, objects without the label match as well.
                Operator::NotIn(values) => !value.is_some_and(|value| contains(values, value)),
            }
        }) && self.fields.iter().all(|requirement| {
            let path: Vec<_> = requirement.path.iter().map(String::as_str).collect();
            let actual = match at(document, &path) {
                Value::String(text) => text.clone(),
                Value::Null if path == ["spec", "unschedulable"] => "false".to_owned(),
                // Events of newer clients only have a controller.
                Value::Null if path == ["source", "component"] => {
                    text(document, &["reportingComponent"]).to_owned()
                }
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (actual == requirement.value) == requirement.equal
        })
    }
}

/// The selector of a workload. In ReplicationControllers, it consists only of labels.
pub(crate) fn selector_of(workload: &Value) -> Cow<'_, Value> {
    let selector = at(workload, &["spec", "selector"]);
    if workload["kind"] == "ReplicationController" {
        Cow::Owned(json!({"matchLabels": selector}))
    } else {
        Cow::Borrowed(selector)
    }
}

/// Convert a label selector in the form of a text to a `LabelSelector` object. Nothing matches an
/// empty one.
pub(crate) fn parse_selector(text: &str) -> Result<Value, ApiError> {
    let filter = Filter::parse(&PODS, text, "")?;
    let expressions = filter.labels.into_iter().map(|requirement| {
        let (operator, values) = match requirement.operator {
            Operator::Exists => ("Exists", Vec::new()),
            Operator::Missing => ("DoesNotExist", Vec::new()),
            Operator::In(values) => ("In", values),
            Operator::NotIn(values) => ("NotIn", values),
        };
        json!({"key": requirement.key, "operator": operator, "values": values})
    });
    let expressions: Vec<_> = expressions.collect();
    if expressions.is_empty() {
        return Err(ApiError::bad_request("the selector is empty"));
    }
    Ok(json!({"matchExpressions": expressions}))
}

/// Evaluate a `LabelSelector` object, as used by workloads.
pub(crate) fn matches_labels(selector: &Value, labels: &Value) -> Result<bool, String> {
    let actual = |key: &str| labels.get(key).and_then(Value::as_str);
    let wanted = selector["matchLabels"].as_object();
    let mut matches = wanted
        .into_iter()
        .flatten()
        .all(|(key, value)| actual(key).is_some_and(|actual| value == actual));
    for expression in items(&selector["matchExpressions"]) {
        let value = actual(text(expression, &["key"]));
        let values = items(&expression["values"]);
        let is_listed = value.is_some_and(|value| values.iter().any(|item| item == value));
        let operator = text(expression, &["operator"]);
        if ["In", "NotIn"].contains(&operator) == values.is_empty() {
            return Err(format!(
                "`values` must be specified for the operators In and NotIn only, not for {operator:?}"
            ));
        }
        matches &= match operator {
            "In" => is_listed,
            "NotIn" => !is_listed,
            "Exists" => value.is_some(),
            "DoesNotExist" => value.is_none(),
            _ => {
                return Err(format!(
                    "{operator:?} is not a valid label selector operator"
                ));
            }
        };
    }
    Ok(matches)
}

/// Format a `LabelSelector` object like a selector on the command line.
pub(super) fn format_selector(selector: &Value) -> String {
    let labels = selector["matchLabels"].as_object().into_iter().flatten();
    let labels = labels.map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default()));
    let expressions = items(&selector["matchExpressions"])
        .iter()
        .map(|expression| {
            let key = text(expression, &["key"]);
            let values: Vec<_> = items(&expression["values"])
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let values = values.join(",");
            match text(expression, &["operator"]) {
                "In" => format!("{key} in ({values})"),
                "NotIn" => format!("{key} notin ({values})"),
                "DoesNotExist" => format!("!{key}"),
                _ => key.to_owned(),
            }
        });
    labels.chain(expressions).collect::<Vec<_>>().join(",")
}

fn contains(values: &[String], value: &str) -> bool {
    values.iter().any(|candidate| candidate == value)
}

/// Split at commas that are not inside parentheses.
fn split_requirements(selector: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0;
    selector
        .split(move |character| {
            match character {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            character == ',' && depth == 0
        })
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

fn parse_label(text: &str) -> Result<LabelRequirement, String> {
    let (key, operator) = if let Some(key) = text.strip_prefix('!') {
        (key, Operator::Missing)
    } else if let Some((key, value)) = text.split_once("!=") {
        (key, Operator::NotIn(vec![value.trim().to_owned()]))
    } else if let Some((key, value)) = text.split_once("==").or_else(|| text.split_once('=')) {
        (key, Operator::In(vec![value.trim().to_owned()]))
    } else if let Some((key, rest)) = text.split_once(char::is_whitespace) {
        let rest = rest.trim();
        let (values, is_in) = match (rest.strip_prefix("in"), rest.strip_prefix("notin")) {
            (_, Some(values)) => (values, false),
            (Some(values), _) => (values, true),
            _ => return Err(format!("unknown operator in {text:?}")),
        };
        let values = values
            .trim()
            .strip_prefix('(')
            .and_then(|values| values.strip_suffix(')'))
            .ok_or_else(|| format!("expected a list in parentheses in {text:?}"))?
            .split(',')
            .map(|value| value.trim().to_owned())
            .collect();
        let operator = if is_in { Operator::In } else { Operator::NotIn };
        (key, operator(values))
    } else {
        (text, Operator::Exists)
    };

    let key = key.trim();
    if !is_qualified_name(key) {
        return Err(format!("invalid label key {key:?}"));
    }
    if let Operator::In(values) | Operator::NotIn(values) = &operator
        && let Some(value) = values.iter().find(|value| !is_label_value(value))
    {
        return Err(format!("invalid label value {value:?}"));
    }
    Ok(LabelRequirement {
        key: key.to_owned(),
        operator,
    })
}

fn parse_field(resource: &Resource, text: &str) -> Result<FieldRequirement, ApiError> {
    let (path, value, equal) = if let Some((path, value)) = text.split_once("!=") {
        (path, value, false)
    } else if let Some((path, value)) = text.split_once("==").or_else(|| text.split_once('=')) {
        (path, value, true)
    } else {
        return Err(ApiError::bad_request(format!(
            "invalid field selector {text:?}"
        )));
    };
    let path = path.trim();
    let is_supported = path == "metadata.name"
        || (path == "metadata.namespace" && resource.namespaced)
        || resource.selectable_fields.contains(&path);
    if !is_supported {
        return Err(ApiError::bad_request(format!(
            "field label not supported: {path}"
        )));
    }
    let path = match path {
        // Events have an old name for this.
        "source" => "source.component",
        path => path,
    };
    Ok(FieldRequirement {
        path: path.split('.').map(str::to_owned).collect(),
        value: value.trim().to_owned(),
        equal,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::resource::PODS;

    fn matches(labels: &str, fields: &str) -> bool {
        let pod = json!({
            "metadata": {"name": "web", "labels": {"app": "web", "example.com/tier": "front"}},
            "spec": {"nodeName": "node-1"},
        });
        Filter::parse(&PODS, labels, fields)
            .expect("valid selector")
            .matches(&pod)
    }

    #[test]
    fn label_selectors_follow_kubernetes_syntax() {
        for selector in [
            "",
            "app",
            "app=web",
            "app == web",
            "app!=db",
            "other!=x",
            "!other",
            "app in (db, web)",
            "app in (web),example.com/tier notin (back,middle)",
            "other notin (x)",
        ] {
            assert!(matches(selector, ""), "{selector}");
        }
        for selector in [
            "other",
            "app=db",
            "app!=web",
            "!app",
            "app in (db)",
            "app notin (web)",
            "app,other",
        ] {
            assert!(!matches(selector, ""), "{selector}");
        }
    }

    #[test]
    fn field_selectors_compare_text() {
        for selector in [
            "metadata.name=web",
            "spec.nodeName==node-1",
            "spec.nodeName!=",
            "status.phase=",
        ] {
            assert!(matches("", selector), "{selector}");
        }
        for selector in [
            "metadata.name!=web",
            "spec.nodeName=",
            "metadata.name=web,status.phase=Running",
        ] {
            assert!(!matches("", selector), "{selector}");
        }
    }

    #[test]
    fn invalid_selectors_are_rejected() {
        for selector in ["a b", "a in x", "a in (x", "-a=b", "a=b c", "=x"] {
            assert!(Filter::parse(&PODS, selector, "").is_err(), "{selector}");
        }
        for selector in ["spec.other=x", "metadata.name"] {
            assert!(Filter::parse(&PODS, "", selector).is_err(), "{selector}");
        }
    }
}
