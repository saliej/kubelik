//! Rules in schemas that are expressions (`x-kubernetes-validations`).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use super::document::{items, text};
use super::error::Cause;
use super::structural::{IDENTITY, Kind, Merge, Others, Schema};
use crate::cel::{self, CALL_LIMIT, Environment, Failure, Field, Item, Object, Program, Type};

const RULES: &str = "x-kubernetes-validations";
/// The largest request, which limits how much an object can contain.
const MAX_REQUEST: u64 = 3 * 1024 * 1024;
/// How much a rule may cost at most, for all places in an object together.
const RULE_LIMIT: u64 = 10_000_000;
/// How much the rules of a schema may cost at most.
const SCHEMA_LIMIT: u64 = 100_000_000;
/// How much the rules may really cost for one object.
const OBJECT_LIMIT: u64 = 10_000_000;
const MAX_MESSAGE: usize = 5 * 1024;

/// A rule for a value and everything in it.
#[derive(Debug)]
struct Rule {
    program: Program,
    /// Compares the value with its old one, so that it only applies to updates.
    uses_old: bool,
    /// The rule wants to know as well if there is no old value.
    is_old_optional: bool,
    text: String,
    message: String,
    message_program: Option<Program>,
    reason: &'static str,
    /// The field that is wrong, instead of the value itself.
    field: String,
}

/// The rules of a part of a schema.
#[derive(Debug)]
pub(super) struct Rules {
    rules: Vec<Rule>,
    kind: Type,
}

/// The type of a part, and how many characters it needs at least.
struct Declared {
    kind: Type,
    least: u64,
}

struct Compiler<'a> {
    causes: &'a mut Vec<Cause>,
    total: u64,
}

/// Where a part of a schema is.
#[derive(Clone)]
struct Place {
    path: String,
    /// How often it can occur in an object. `None` if nothing limits this.
    count: Option<u64>,
    /// The list whose items have no old values.
    uncorrelated: Option<String>,
    is_object: bool,
}

/// Compile all rules of a schema, and collect what is wrong with them.
pub(super) fn compile(schema: &mut Schema, source: &Value, path: &str, causes: &mut Vec<Cause>) {
    if !contains_rules(source) {
        return;
    }
    let place = Place {
        path: path.to_owned(),
        count: Some(1),
        uncorrelated: None,
        is_object: true,
    };
    let mut compiler = Compiler { causes, total: 0 };
    compiler.visit(schema, source, &place);
    if compiler.total > SCHEMA_LIMIT {
        let detail = too_expensive(
            "x-kubernetes-validations estimated rule cost total for entire OpenAPIv3 schema",
            compiler.total,
            SCHEMA_LIMIT,
        );
        causes.push(Cause::forbidden(path, &detail));
    }
}

/// Whether a schema or a part of it has rules.
fn contains_rules(source: &Value) -> bool {
    let has_own = !items(&source[RULES]).is_empty();
    has_own
        || contains_rules_in(&source["items"])
        || contains_rules_in(&source["additionalProperties"])
        || source["properties"]
            .as_object()
            .is_some_and(|properties| properties.values().any(contains_rules))
}

fn contains_rules_in(source: &Value) -> bool {
    source.is_object() && contains_rules(source)
}

fn too_expensive(name: &str, cost: u64, limit: u64) -> String {
    let factor = cost / limit;
    let factor = match factor {
        101.. => "more than 100x".to_owned(),
        2.. => format!("{factor}x"),
        _ => {
            #[expect(clippy::cast_precision_loss, reason = "this is only shown")]
            let factor = cost as f64 / limit as f64;
            format!("{factor:.1}x")
        }
    };
    format!(
        "{name} exceeds budget by factor of {factor} (try simplifying the rule, or adding maxItems, \
         maxProperties, and maxLength where arrays, maps, and strings are declared)"
    )
}

impl Compiler<'_> {
    /// Compile the rules of a part and of everything in it. Returns its type, if there is one.
    fn visit(&mut self, schema: &mut Schema, source: &Value, place: &Place) -> Option<Declared> {
        let limits = schema.limits();
        let multiply = |count: Option<u64>, most: Option<u64>| Some(count?.saturating_mul(most?));
        let mut fields = BTreeMap::new();
        // An object is at least written as {}.
        let mut least = 2;
        for (name, property) in &mut schema.properties {
            let place = Place {
                path: format!("{}.properties[{name}]", place.path),
                is_object: property.is_embedded,
                ..place.clone()
            };
            let source = &source["properties"][name];
            let Some(declared) = self.visit(property, source, &place) else {
                continue;
            };
            let is_required = limits.required.contains(name);
            if is_required && property.default.is_none() {
                least += name.len() as u64 + declared.least + 4;
            }
            if let Some(escaped) = escape(name) {
                let name = name.clone();
                let kind = declared.kind;
                fields.insert(escaped.into(), Field { name, kind });
            }
        }
        let others = match &mut schema.others {
            Others::Schema(others) => {
                let place = Place {
                    path: format!("{}.additionalProperties", place.path),
                    count: multiply(place.count, limits.properties),
                    is_object: others.is_embedded,
                    ..place.clone()
                };
                Some(self.visit(others, &source["additionalProperties"], &place))
            }
            _ => None,
        };
        let is_by_key = matches!(schema.merge, Merge::By(_));
        let item = schema.items.as_mut().map(|item| {
            let own = || (!is_by_key).then(|| place.path.clone());
            let place = Place {
                path: format!("{}.items", place.path),
                count: multiply(place.count, limits.items),
                uncorrelated: place.uncorrelated.clone().or_else(own),
                is_object: item.is_embedded,
            };
            self.visit(item, &source["items"], &place)
        });

        let characters = MAX_REQUEST - 2;
        let declared = if schema.is_int_or_string {
            let most = limits.length.map(|most| most.saturating_mul(4));
            Some((Type::Any(most.unwrap_or(characters)), 1))
        } else {
            match schema.kind {
                Kind::Any => None,
                Kind::Boolean => Some((Type::Bool, 4)),
                Kind::Integer => Some((Type::Int, 1)),
                Kind::Number => Some((Type::Double, 1)),
                Kind::String => Some(match limits.format.as_str() {
                    "byte" => (Type::Bytes(limits.length.unwrap_or(characters)), 2),
                    "duration" => (Type::Duration, 3),
                    "date" => (Type::Timestamp, 12),
                    "date-time" => (Type::Timestamp, 21),
                    _ => {
                        let most = limits.length.map(|most| most.saturating_mul(4));
                        (Type::Text(most.or(limits.option).unwrap_or(characters)), 2)
                    }
                }),
                Kind::Array => item.flatten().map(|item| {
                    let most = limits.items.unwrap_or(characters / (item.least + 1));
                    let merge = match &schema.merge {
                        Merge::Set => cel::Merge::Set,
                        Merge::By(keys) => {
                            let keys = keys.iter().filter_map(|key| Some(escape(key)?.into()));
                            cel::Merge::By(keys.collect())
                        }
                        _ => cel::Merge::Atomic,
                    };
                    let kind = item.kind;
                    (Type::list_of(Item { kind, merge }, most), 2)
                }),
                Kind::Object => match others {
                    Some(others) => others.map(|value| {
                        let most = limits.properties.unwrap_or(characters / (value.least + 6));
                        // Upstream does not count the length of keys.
                        let key = Arc::new(Type::Text(0));
                        (Type::Map(key, Arc::new(value.kind), most), 2)
                    }),
                    None => {
                        if place.is_object {
                            add_identity(&mut fields);
                        }
                        let name = "object".to_owned();
                        Some((Type::Object(Arc::new(Object { name, fields })), least))
                    }
                },
            }
        };
        let declared = declared.map(|(kind, least)| Declared { kind, least });
        let rules = items(&source[RULES]);
        if !rules.is_empty() {
            let field = format!("{}.{RULES}", place.path);
            match &declared {
                Some(declared) => {
                    let own = rules.iter().enumerate().filter_map(|(index, rule)| {
                        let path = format!("{field}[{index}]");
                        self.read(schema, declared, rule, &path, place)
                    });
                    schema.rules = Some(Box::new(Rules {
                        rules: own.collect(),
                        kind: declared.kind.clone(),
                    }));
                }
                None => {
                    let detail = "failed to convert to declType for CEL validation rules";
                    self.causes
                        .push(Cause::invalid(field, &source[RULES], detail));
                }
            }
        }
        declared
    }

    fn read(
        &mut self,
        schema: &Schema,
        declared: &Declared,
        rule: &Value,
        path: &str,
        place: &Place,
    ) -> Option<Rule> {
        let at = |field: &str| format!("{path}.{field}");
        let get = |field: &str| text(rule, &[field]).trim().to_owned();
        let (source, message) = (get("rule"), get("message"));
        if source.is_empty() {
            let detail = "rule is not specified";
            self.causes.push(Cause::required(at("rule"), detail));
            return None;
        }
        let refuse = |field: &str, detail: &str| Cause::invalid(at(field), &rule[field], detail);
        if rule["message"].is_string() && message.is_empty() {
            let detail = "message must be non-empty if specified";
            self.causes.push(refuse("message", detail));
        } else if message.contains('\n') {
            let detail = "message must not contain line breaks";
            self.causes.push(refuse("message", detail));
        } else if message.is_empty() && source.contains('\n') {
            let detail = "message must be specified if rule contains line breaks";
            self.causes.push(Cause::required(at("message"), detail));
        }
        let reasons = [
            "FieldValueRequired",
            "FieldValueForbidden",
            "FieldValueInvalid",
            "FieldValueDuplicate",
        ];
        let reason = get("reason");
        let known = reasons.iter().find(|known| **known == reason);
        if known.is_none() && !reason.is_empty() {
            let cause = Cause::unsupported(at("reason"), &reason, &reasons);
            self.causes.push(cause);
        }
        let field = match find_field(&get("fieldPath"), schema) {
            Ok(field) => field,
            Err(error) => {
                let detail = format!("fieldPath must be a valid path: {error}");
                self.causes.push(refuse("fieldPath", &detail));
                String::new()
            }
        };
        let is_old_optional = rule["optionalOldSelf"] == true;
        let own = declared.kind.clone();
        let old = match is_old_optional {
            true => Type::Optional(Arc::new(own.clone())),
            false => own.clone(),
        };
        let environment = Environment {
            variables: vec![("self", own), ("oldSelf", old)],
            objects: &[],
        };
        let program = match Program::compile(&source, &environment) {
            Ok(program) if matches!(program.kind, Type::Bool) => program,
            result => {
                let detail = match result {
                    Ok(_) => "cel expression must evaluate to a bool".to_owned(),
                    Err(error) => format!("compilation failed: {error}"),
                };
                self.causes.push(Cause::invalid(at("rule"), rule, &detail));
                return None;
            }
        };
        self.count_cost(&program, declared, place, ("rule", &at("rule")));
        let uses_old = program.uses("oldSelf");
        if uses_old && let Some(list) = &place.uncorrelated {
            let detail = format!(
                "oldSelf cannot be used on the uncorrelatable portion of the schema within {list}"
            );
            self.causes
                .push(Cause::invalid(at("rule"), &rule["rule"], &detail));
        }
        if !uses_old && !rule["optionalOldSelf"].is_null() {
            let detail = "may not be set if oldSelf is not used in rule";
            self.causes.push(refuse("optionalOldSelf", detail));
        }
        let expression = get("messageExpression");
        let message_program = if expression.is_empty() {
            None
        } else {
            let name = "messageExpression";
            match Program::compile(&expression, &environment) {
                Ok(program) if matches!(program.kind, Type::Text(_)) => {
                    self.count_cost(&program, declared, place, (name, &at(name)));
                    Some(program)
                }
                result => {
                    let detail = match result {
                        Ok(_) => "messageExpression must evaluate to a string".to_owned(),
                        Err(error) => format!("messageExpression compilation failed: {error}"),
                    };
                    self.causes.push(Cause::invalid(at(name), rule, &detail));
                    None
                }
            }
        };
        Some(Rule {
            program,
            uses_old,
            is_old_optional,
            text: source,
            message,
            message_program,
            reason: known.copied().unwrap_or("FieldValueInvalid"),
            field,
        })
    }

    fn count_cost(
        &mut self,
        program: &Program,
        declared: &Declared,
        place: &Place,
        (name, field): (&str, &str),
    ) {
        let count = place.count.unwrap_or(MAX_REQUEST / (declared.least + 1));
        let cost = program.cost.saturating_mul(count);
        self.total = self.total.saturating_add(cost);
        if cost > RULE_LIMIT {
            let detail = too_expensive(&format!("estimated {name} cost"), cost, RULE_LIMIT);
            self.causes.push(Cause::forbidden(field, &detail));
        }
    }
}

/// Rules can always use these fields, even if the schema does not contain them.
fn add_identity(fields: &mut BTreeMap<Arc<str>, Field>) {
    let texts = |names: &[&str], most: u64| {
        let fields = names.iter().map(|name| {
            let name = (*name).to_owned();
            let kind = Type::Text(most);
            (name.clone().into(), Field { name, kind })
        });
        fields.collect::<BTreeMap<_, _>>()
    };
    fields.extend(texts(&IDENTITY[..2], MAX_REQUEST - 2));
    let object = Object {
        name: "object".to_owned(),
        // Four bytes for each character of the longest name.
        fields: texts(&["name", "generateName"], 4 * 253),
    };
    let name = IDENTITY[2].to_owned();
    let kind = Type::Object(Arc::new(object));
    fields.insert(name.clone().into(), Field { name, kind });
}

/// Words that cannot be names in expressions.
pub(super) const RESERVED: [&str; 21] = [
    "true",
    "false",
    "null",
    "in",
    "as",
    "break",
    "const",
    "continue",
    "else",
    "for",
    "function",
    "if",
    "import",
    "let",
    "loop",
    "package",
    "namespace",
    "return",
    "var",
    "void",
    "while",
];

/// The name of a field in expressions. `None` if they cannot use it.
pub(super) fn escape(name: &str) -> Option<String> {
    if RESERVED.contains(&name) {
        return Some(format!("__{name}__"));
    }
    let is_possible = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|other| other.is_ascii_alphanumeric() || "_-./".contains(other));
    is_possible.then(|| {
        name.replace("__", "__underscores__")
            .replace('.', "__dot__")
            .replace('-', "__dash__")
            .replace('/', "__slash__")
    })
}

/// Read a path like `.spec.map['a key']`, whose fields have to be in the schema. Returns it in the
/// form of error messages.
fn find_field(path: &str, schema: &Schema) -> Result<String, String> {
    let mut schema = schema;
    let mut result = String::new();
    let mut rest = path;
    while !rest.is_empty() {
        let name;
        if let Some(tail) = rest.strip_prefix("['") {
            let mut parsed = String::new();
            let mut characters = tail.char_indices();
            loop {
                match characters.next() {
                    Some((index, '\'')) => {
                        rest = &tail[index + 1..];
                        break;
                    }
                    Some((_, '\\')) => match characters.next() {
                        Some((_, other @ ('\'' | '\\'))) => parsed.push(other),
                        _ => return Err("invalid string literal".to_owned()),
                    },
                    Some((_, other)) => parsed.push(other),
                    None => return Err("unexpected end of JSON path".to_owned()),
                }
            }
            rest = rest
                .strip_prefix(']')
                .ok_or_else(|| format!("expected ] but got {rest}"))?;
            name = parsed;
        } else if let Some(tail) = rest.strip_prefix('.') {
            let end = tail.find(['.', '[']).unwrap_or(tail.len());
            name = tail[..end].to_owned();
            rest = &tail[end..];
        } else {
            return Err(format!("expected [ or . but got: {rest}"));
        }
        let missing = || "does not refer to a valid field".to_owned();
        if let Some(property) = schema.properties.get(&name) {
            if !result.is_empty() {
                result.push('.');
            }
            result += &name;
            schema = property;
        } else if let (Others::Schema(others), true) =
            (&schema.others, schema.properties.is_empty())
        {
            result += &format!("[{name}]");
            schema = others;
        } else {
            return Err(missing());
        }
    }
    Ok(result)
}

/// Check an object with all rules of its schema. The object already fits to the rest of the schema.
pub(super) fn validate(
    schema: &Schema,
    value: &Value,
    old: Option<&Value>,
    causes: &mut Vec<Cause>,
) {
    if schema.has_rules {
        let mut validator = Validator {
            causes,
            budget: OBJECT_LIMIT,
        };
        // It ends early if there is nothing left to spend.
        let _ = validator.visit(schema, value, old, "", false);
    }
}

struct Validator<'a> {
    causes: &'a mut Vec<Cause>,
    budget: u64,
}

/// No further rules can be evaluated.
struct Exhausted;

impl Validator<'_> {
    /// Check a part of an object. In parts that did not change, only rules that compare with the old
    /// value matter.
    fn visit(
        &mut self,
        schema: &Schema,
        value: &Value,
        old: Option<&Value>,
        path: &str,
        is_unchanged: bool,
    ) -> Result<(), Exhausted> {
        if !schema.has_rules || value.is_null() {
            return Ok(());
        }
        let old = old.filter(|old| !old.is_null());
        let is_unchanged = is_unchanged || old == Some(value);
        if let Some(rules) = &schema.rules {
            self.evaluate(rules, value, old, path, is_unchanged)?;
        }
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    let is_declared = schema.properties.contains_key(name);
                    if let Some(schema) = schema.field(name).0 {
                        let old = old.and_then(|old| old.get(name));
                        let path = if is_declared {
                            super::structural::join(path, name)
                        } else {
                            format!("{path}[{name}]")
                        };
                        self.visit(schema, value, old, &path, is_unchanged)?;
                    }
                }
            }
            Value::Array(list) => {
                if let Some(schema_of_items) = &schema.items {
                    let old = old.map(|old| schema.correlate(items(old)));
                    for (index, item) in list.iter().enumerate() {
                        let old = old
                            .as_ref()
                            .and_then(|old| old.get(&schema.identity(item)?));
                        let path = format!("{path}[{index}]");
                        self.visit(schema_of_items, item, old.copied(), &path, is_unchanged)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn refuse(&mut self, path: &str, reason: &'static str, shown: &Value, detail: &str) {
        let field = if path.is_empty() { "<nil>" } else { path };
        let mut cause = match reason {
            "FieldValueForbidden" => Cause::forbidden(field, detail),
            "FieldValueRequired" => Cause::required(field, detail),
            "FieldValueDuplicate" => Cause::duplicate(field, &shown.to_string()),
            _ => Cause::invalid(field, shown, detail),
        };
        cause.reason = reason;
        self.causes.push(cause);
    }

    fn evaluate(
        &mut self,
        rules: &Rules,
        value: &Value,
        old: Option<&Value>,
        path: &str,
        is_unchanged: bool,
    ) -> Result<(), Exhausted> {
        let shown = match value {
            Value::Object(_) => "object".into(),
            Value::Array(_) => "array".into(),
            other => other.clone(),
        };
        let invalid = "FieldValueInvalid";
        let own = cel::Value::typed(value, &rules.kind);
        let old = old.map(|old| cel::Value::typed(old, &rules.kind));
        for rule in &rules.rules {
            let is_needed = if rule.uses_old {
                old.is_some() || rule.is_old_optional
            } else {
                !is_unchanged
            };
            if !is_needed {
                continue;
            }
            let old = match (rule.is_old_optional, &old) {
                (true, Some(old)) => cel::Value::some(old.clone()),
                (true, None) => cel::Value::Optional(None),
                (false, old) => old.clone().unwrap_or(cel::Value::Null),
            };
            let variables = [("self", own.clone()), ("oldSelf", old)];
            let (result, cost) = rule.program.evaluate(&variables, CALL_LIMIT);
            let exhausted = "validation failed due to running out of cost budget, no further \
                             validation rules will be run";
            if cost > self.budget {
                self.refuse(path, invalid, &shown, exhausted);
                return Err(Exhausted);
            }
            self.budget -= cost;
            match result {
                Ok(cel::Value::Bool(true)) => {}
                Err(Failure::Limit) => {
                    let detail = format!(
                        "'{}': no further validation rules will be run due to call cost exceeds \
                         limit for rule: {}",
                        Failure::Limit,
                        rule.text
                    );
                    self.refuse(path, invalid, &shown, &detail);
                    return Err(Exhausted);
                }
                Err(Failure::Error(error)) => {
                    let detail = if error.starts_with("no such overload") {
                        format!(
                            "'{error}': call arguments did not match a supported operator, \
                             function or macro signature for rule: {}",
                            rule.text
                        )
                    } else {
                        format!("{error} evaluating rule: {}", rule.text)
                    };
                    self.refuse(path, invalid, &shown, &detail);
                }
                Ok(_) => {
                    let message = self.message(rule, &variables);
                    let path = match (path, rule.field.as_str()) {
                        (path, "") => path.to_owned(),
                        ("", field) => field.to_owned(),
                        (path, field) if field.starts_with('[') => format!("{path}{field}"),
                        (path, field) => format!("{path}.{field}"),
                    };
                    self.refuse(&path, rule.reason, &shown, &message);
                }
            }
        }
        Ok(())
    }

    /// What to tell the user about a violated rule.
    fn message(&mut self, rule: &Rule, variables: &[(&str, cel::Value)]) -> String {
        if let Some(program) = &rule.message_program {
            let (result, cost) = program.evaluate(variables, self.budget);
            self.budget = self.budget.saturating_sub(cost);
            if let Ok(cel::Value::Text(message, _)) = result {
                let message = message.trim();
                let is_usable =
                    !message.is_empty() && message.len() <= MAX_MESSAGE && !message.contains('\n');
                if is_usable {
                    return message.to_owned();
                }
            }
        }
        if rule.message.is_empty() {
            format!("failed rule: {}", rule.text)
        } else {
            rule.message.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::structural;
    use super::*;

    /// The estimated cost of a rule for a schema.
    fn cost(mut schema: Value, rule: &str) -> u64 {
        schema[RULES] = json!([{"rule": rule}]);
        let mut causes = Vec::new();
        let mut parsed = structural::parse(&schema, "", &mut causes);
        let place = Place {
            path: String::new(),
            count: Some(1),
            uncorrelated: None,
            is_object: false,
        };
        let mut compiler = Compiler {
            causes: &mut causes,
            total: 0,
        };
        compiler.visit(&mut parsed, &schema, &place);
        parsed.rules.expect(rule).rules[0].program.cost
    }

    /// The schema of one of these types, with a limit for its length.
    fn schema(kind: &str, limit: Option<u64>) -> Value {
        let (outer, inner) = kind.split_once(' ').unwrap_or((kind, ""));
        let mut result = match outer {
            "array" => json!({"type": "array", "items": schema(inner, None)}),
            "map" => json!({"type": "object", "additionalProperties": schema(inner, None)}),
            "object" => json!({
                "type": "object",
                "required": ["required"],
                "properties": {"required": {"type": "string"}, "optional": {"type": "string"}},
            }),
            // Both have the limit.
            "texts" => {
                json!({"type": "object", "additionalProperties": schema("string", limit)})
            }
            "text-list" => json!({"type": "array", "items": schema("string", limit)}),
            "int-or-string" => json!({"x-kubernetes-int-or-string": true}),
            "duration" | "date" | "date-time" | "byte" => {
                json!({"type": "string", "format": outer})
            }
            "enum" => json!({"type": "string", "enum": ["A", "B", "C", "LongValue"]}),
            other => json!({"type": other}),
        };
        let key = match outer {
            "array" | "text-list" => "maxItems",
            "map" | "texts" => "maxProperties",
            _ => "maxLength",
        };
        if let Some(limit) = limit {
            result[key] = limit.into();
        }
        result
    }

    #[test]
    fn rules_cost_as_much_as_in_upstream() {
        // From `TestCostEstimation` of upstream: without a limit, the limit, and with it. Upstream
        // counts one more for a comparison of a number that `.name` selects from a map.
        for (kind, rule, without, limit, with) in [
            ("array number", "self.all(x, true)", 4_718_591, 10, 32),
            ("array string", "self.all(x, true)", 3_145_727, 20, 62),
            ("array boolean", "self.all(x, true)", 1_887_437, 5, 17),
            (
                "array array number",
                "self.all(x, true)",
                3_145_727,
                100,
                302,
            ),
            ("array object", "self.all(x, true)", 555_128, 50, 152),
            ("map number", "self.all(x, true)", 1_348_169, 10, 32),
            ("map number", "has(self.x)", 1, 100, 1),
            ("map string", "self.all(x, true)", 1_179_647, 3, 11),
            ("map boolean", "self.all(x, true)", 943_718, 100, 302),
            ("string", "self.contains('test')", 314_574, 10, 5),
            ("string", "self.startsWith('test')", 2, 15, 2),
            ("string", "self.endsWith('test')", 2, 30, 2),
            (
                "string",
                "size(self + 'hello') > size('hello')",
                314_578,
                4,
                7,
            ),
            ("array number", "self[1] == 0.0", 2, 5000, 2),
            ("array string", "self[1] == self[1]", 314_577, 8, 314_577),
            ("string", "self.matches('x')", 314_574, 50, 22),
            (
                "string",
                "''.matches('(((((((((())))))))))[0-9]')",
                7,
                10,
                7,
            ),
            ("string", "self.matches('')", 1, 100, 1),
            (
                "texts",
                "self.all(x, x.contains(self[x]))",
                2_752_507,
                10,
                72,
            ),
            ("map number", "self['x'] == 0.0", 2, 0, 2),
            ("string", "self == 'x'", 2, 0, 1),
            ("byte", "self == b'x'", 2, 0, 1),
            (
                "array number",
                "self.all(x, x == 0.0)",
                6_291_454,
                6_291_456,
                25_165_826,
            ),
            (
                "array map object",
                "self.all(x, x['y'].required == 'z')",
                7_340_027,
                10,
                72,
            ),
            (
                "array int-or-string",
                "self.all(x, true)",
                4_718_591,
                10,
                32,
            ),
            ("array int-or-string", "self[0] == 5", 3, 10, 3),
            ("array boolean", "self[0] == false", 2, 25, 2),
            ("array object", "self[0] == null", 2, 422, 2),
            ("array array number", "self[0][0] == -1.0", 3, 51, 3),
            ("array map number", "self[0].x > 2.0", 4, 3000, 4),
            ("array duration", "self.all(x, true)", 2_359_295, 5, 17),
            ("array duration", "self[0].getHours() == 2", 4, 525, 4),
            ("array date", "self.all(x, true)", 725_936, 15, 47),
            ("array date", "self[2].getDayOfMonth() == 13", 4, 42, 4),
            ("array date-time", "self.all(x, true)", 428_963, 25, 77),
            ("map int-or-string", "self.all(x, true)", 1_348_169, 15, 47),
            ("map object", "self.all(x, true)", 428_963, 20, 62),
            ("map map number", "self.all(x, true)", 1_179_647, 10, 32),
            ("map array number", "self.all(x, true)", 1_179_647, 25, 77),
            ("map duration", "self.all(x, true)", 1_048_577, 5, 17),
            ("map date", "self.all(x, true)", 524_288, 10, 32),
            ("map date-time", "self.all(x, true)", 349_526, 25, 77),
            ("string", "self.find('[0-9]+') == ''", 629_147, 10, 11),
            (
                "text-list",
                "self.join(' ') == 'aa bb'",
                329_853_068_905,
                10,
                43,
            ),
            (
                "text-list",
                "self.isSorted() == true",
                329_854_432_052,
                10,
                52,
            ),
            ("string", "self.lowerAscii() == 'lower!'", 314_575, 10, 6),
            ("map integer", "oldSelf.size() == self.size()", 5, 10, 5),
            ("map date-time", "self['a'] == self['b']", 8, 7, 8),
            ("map duration", "self['c'] == self['d']", 8, 42, 8),
            ("enum", "self.contains('A')", 2, 1000, 401),
            ("int-or-string", "isQuantity(self)", 314_574, 20, 9),
        ] {
            assert_eq!(cost(schema(kind, None), rule), without, "{kind}: {rule}");
            assert_eq!(
                cost(schema(kind, Some(limit)), rule),
                with,
                "{kind}: {rule}"
            );
        }
        for rule in [
            "self.all(x, self.all(y, true))",
            "self.all(x, self.all(y, self.all(z, true)))",
        ] {
            assert!(cost(schema("array number", None), rule) > RULE_LIMIT);
        }
        assert_eq!(
            cost(
                schema("array number", Some(10)),
                "self.all(x, self.all(y, true))"
            ),
            352
        );
    }

    #[test]
    fn fields_can_have_reserved_names() {
        let object = json!({
            "type": "object",
            "properties": {"namespace": {"type": "string", "maxLength": 9}},
        });
        for rule in [
            "has(self.namespace)",
            "self.namespace == ''",
            "self.__namespace__ == ''",
            "self == oldSelf",
        ] {
            assert!(cost(object.clone(), rule) < 9, "{rule}");
        }
    }
}
