//! The JSONPath of `kubectl`, as far as definitions of custom resources use it.

use serde_json::Value;

/// A path to values in an object, such as `.status.conditions[?(@.type=="Ready")].status`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct JsonPath(Vec<Step>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    Field(String),
    /// Counts from the end if it is negative.
    Index(i64),
    All,
    /// Items in which a value has a relation to a text or a number.
    Filter(Vec<Step>, Relation, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Relation {
    Equal,
    Different,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Exists,
}

const RELATIONS: [(&str, Relation); 6] = [
    ("==", Relation::Equal),
    ("!=", Relation::Different),
    ("<=", Relation::LessOrEqual),
    (">=", Relation::GreaterOrEqual),
    ("<", Relation::Less),
    (">", Relation::Greater),
];

impl JsonPath {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let text = text
            .strip_prefix('{')
            .and_then(|text| text.strip_suffix('}'))
            .unwrap_or(text);
        let text = text.strip_prefix('$').unwrap_or(text);
        if !text.starts_with(['.', '[']) {
            return Err("it must start with a dot".to_owned());
        }
        parse_steps(text).map(Self)
    }

    /// The names of the fields, if the path has nothing else.
    pub(super) fn fields(&self) -> Option<Vec<&str>> {
        let fields = self.0.iter().map(|step| match step {
            Step::Field(name) => Some(name.as_str()),
            _ => None,
        });
        fields.collect()
    }

    /// Get all values at this path.
    pub(super) fn find<'a>(&self, value: &'a Value) -> Vec<&'a Value> {
        find(&self.0, value)
    }
}

fn parse_steps(text: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('.') {
            if after.starts_with('.') {
                return Err("recursive descent is not supported".to_owned());
            }
            let (name, after) = parse_name(after);
            match name.as_str() {
                // A dot before a bracket or at the end has no meaning.
                "" => {}
                "*" => steps.push(Step::All),
                _ => steps.push(Step::Field(name)),
            }
            rest = after;
        } else if let Some(after) = rest.strip_prefix('[') {
            let end = closing_bracket(after).ok_or("a bracket is not closed")?;
            steps.push(parse_bracket(after[..end].trim())?);
            rest = &after[end + 1..];
        } else {
            return Err(format!("{rest:?} is unexpected"));
        }
    }
    Ok(steps)
}

/// Read the name of a field, in which a backslash protects dots.
fn parse_name(text: &str) -> (String, &str) {
    let mut name = String::new();
    let mut characters = text.char_indices();
    while let Some((position, character)) = characters.next() {
        match character {
            '\\' => name.extend(characters.next().map(|(_, next)| next)),
            '.' | '[' => return (name, &text[position..]),
            other => name.push(other),
        }
    }
    (name, "")
}

/// Find the end of a bracket that is already open.
fn closing_bracket(text: &str) -> Option<usize> {
    let mut quote = None;
    let mut depth = 0;
    for (position, character) in text.char_indices() {
        match (quote, character) {
            (Some(open), character) => {
                if open == character {
                    quote = None;
                }
            }
            (None, '"' | '\'') => quote = Some(character),
            (None, '[') => depth += 1,
            (None, ']') if depth == 0 => return Some(position),
            (None, ']') => depth -= 1,
            _ => {}
        }
    }
    None
}

fn unquote(text: &str) -> Option<&str> {
    ['"', '\'']
        .into_iter()
        .find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote))
}

fn parse_bracket(text: &str) -> Result<Step, String> {
    if text == "*" {
        return Ok(Step::All);
    }
    if let Some(name) = unquote(text) {
        return Ok(Step::Field(name.to_owned()));
    }
    let Some(condition) = text
        .strip_prefix("?(")
        .and_then(|text| text.strip_suffix(')'))
    else {
        let index = text.parse().map(Step::Index);
        return index.map_err(|_| format!("[{text}] is not supported"));
    };
    let split = RELATIONS.iter().filter_map(|(sign, relation)| {
        let position = condition.find(sign)?;
        Some((position, sign.len(), *relation))
    });
    // Where two signs start at the same place, the longer one is first in the list.
    let split = split.min_by_key(|(position, length, _)| (*position, usize::MAX - length));
    let (path, relation, wanted) = match split {
        Some((position, length, relation)) => (
            &condition[..position],
            relation,
            condition[position + length..].trim(),
        ),
        None => (condition, Relation::Exists, ""),
    };
    let path = path
        .trim()
        .strip_prefix('@')
        .ok_or("a condition must start with @")?;
    let wanted = unquote(wanted).unwrap_or(wanted).to_owned();
    Ok(Step::Filter(parse_steps(path)?, relation, wanted))
}

fn find<'a>(steps: &[Step], value: &'a Value) -> Vec<&'a Value> {
    let mut found = vec![value];
    for step in steps {
        let values = found.into_iter();
        found = values.flat_map(|value| step.apply(value)).collect();
    }
    found
}

impl Step {
    fn apply<'a>(&self, value: &'a Value) -> Vec<&'a Value> {
        let list = value.as_array();
        match self {
            Self::Field(name) => value.get(name).into_iter().collect(),
            Self::Index(index) => {
                let list = list.map(Vec::as_slice).unwrap_or_default();
                let position = if *index < 0 {
                    list.len()
                        .checked_add_signed(isize::try_from(*index).unwrap_or(isize::MIN))
                } else {
                    usize::try_from(*index).ok()
                };
                position
                    .and_then(|position| list.get(position))
                    .into_iter()
                    .collect()
            }
            Self::All => match value {
                Value::Array(list) => list.iter().collect(),
                Value::Object(fields) => fields.values().collect(),
                _ => Vec::new(),
            },
            Self::Filter(path, relation, wanted) => {
                let items = list.into_iter().flatten();
                let matches = |item: &&Value| {
                    let found = find(path, item);
                    found
                        .first()
                        .is_some_and(|value| relation.holds(value, wanted))
                };
                items.filter(matches).collect()
            }
        }
    }
}

impl Relation {
    fn holds(self, value: &Value, wanted: &str) -> bool {
        if self == Self::Exists {
            return true;
        }
        let order = match (value.as_f64(), wanted.parse::<f64>()) {
            (Some(number), Ok(wanted)) => number.partial_cmp(&wanted),
            _ => {
                let text = value.as_str().map_or(value.to_string(), str::to_owned);
                Some(text.as_str().cmp(wanted))
            }
        };
        let Some(order) = order else {
            return false;
        };
        match self {
            Self::Equal => order.is_eq(),
            Self::Different => order.is_ne(),
            Self::Less => order.is_lt(),
            Self::LessOrEqual => order.is_le(),
            Self::Greater => order.is_gt(),
            Self::GreaterOrEqual => order.is_ge(),
            Self::Exists => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn paths_lead_to_values() {
        let object = json!({
            "metadata": {"annotations": {"a.b/c": "x"}},
            "spec": {"ports": [{"port": 80}, {"port": 443}], "list": ["a", "b"]},
            "status": {"conditions": [
                {"type": "Synced", "status": "False"},
                {"type": "Ready", "status": "True"},
            ]},
        });
        for (path, expected) in [
            (".spec.ports[0].port", json!([80])),
            ("{.spec.ports[-1].port}", json!([443])),
            ("$.spec.ports[*].port", json!([80, 443])),
            (".spec.ports[?(@.port > 80)].port", json!([443])),
            (
                ".status.conditions[?(@.type==\"Ready\")].status",
                json!(["True"]),
            ),
            (".status.conditions[?(@.type=='Other')].status", json!([])),
            (".metadata.annotations.a\\.b/c", json!(["x"])),
            (".metadata.annotations['a.b/c']", json!(["x"])),
            (".spec.list[5]", json!([])),
            (".spec.missing.field", json!([])),
        ] {
            let parsed = JsonPath::parse(path).expect(path);
            assert_eq!(json!(parsed.find(&object)), expected, "{path}");
        }
        for path in ["spec", "", "..a", ".a[", ".a[x]", ".a[?(b)]"] {
            assert!(JsonPath::parse(path).is_err(), "{path}");
        }
        let fields = JsonPath::parse(".spec.replicas").expect("path");
        assert_eq!(fields.fields(), Some(vec!["spec", "replicas"]));
    }
}
