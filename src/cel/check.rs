//! Finds the types of expressions and how much they can cost, before they are evaluated.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use regex::Regex;

use super::library::{self, Cost};
use super::syntax::{Expr, Kind, Loop, LoopKind, RESERVED};
use super::types::{Item, Type, UNKNOWN};
use super::value::Value;
use super::{Environment, LIST_COST, MAP_COST, OBJECT_COST, PATCH, Problem};

pub(super) struct Checker<'a> {
    pub environment: &'a Environment,
    /// Variables of the environment and of loops around the expression.
    pub scope: Vec<(Arc<str>, Type)>,
    /// The patterns that do not depend on values.
    pub patterns: HashMap<String, Regex>,
    /// Lists can have items of different types, because they are inside a call of `format`.
    pub is_mixed: bool,
}

/// How many characters a time or a duration has at most.
const MAX_TIME: u64 = 32;

type Checked = Result<(Type, u64), Problem>;

fn problem(at: usize, message: impl Into<String>) -> Problem {
    let message = message.into();
    Problem { at, message }
}

fn is_bool(kind: &Type) -> bool {
    matches!(kind, Type::Bool | Type::Any(_))
}

fn is_number(kind: &Type) -> bool {
    matches!(kind, Type::Int | Type::Uint | Type::Double)
}

/// Whether values of this type have an order.
fn has_order(kind: &Type) -> bool {
    is_number(kind)
        || matches!(
            kind,
            Type::Any(_)
                | Type::Bool
                | Type::Text(_)
                | Type::Bytes(_)
                | Type::Timestamp
                | Type::Duration
        )
}

impl Checker<'_> {
    fn variable(&self, name: &str) -> Option<&Type> {
        let mut scope = self.scope.iter().rev();
        scope.find(|(own, _)| &**own == name).map(|(_, kind)| kind)
    }

    /// Whether the first part of a name with points is no variable.
    fn is_free(&self, name: &str) -> bool {
        let first = name.split('.').next().unwrap_or(name);
        self.variable(first).is_none()
    }

    /// Whether a variable has this name, and no later one hides its first part.
    fn is_variable_with_points(&self, name: &str) -> bool {
        let find = |name: &str| self.scope.iter().rposition(|(own, _)| &**own == name);
        let first = name.split('.').next().unwrap_or(name);
        find(name).is_some_and(|position| find(first).is_none_or(|first| first < position))
    }

    pub fn check(&mut self, expression: &mut Expr) -> Checked {
        let at = expression.at;
        if let Kind::Name(_) | Kind::Field { .. } = &expression.kind
            && let Some(name) = expression.qualified_name()
            && library::is_type_name(&name)
            && self.is_free(&name)
        {
            expression.kind = Kind::Literal(Value::Type(name.into()));
        }
        if let Kind::Field { .. } = &expression.kind
            && let Some(name) = expression.qualified_name()
            && self.is_variable_with_points(&name)
        {
            expression.kind = Kind::Name(name.into());
        }
        match &mut expression.kind {
            Kind::Literal(value) => Ok((type_of(value), 0)),
            Kind::Name(name) => {
                let kind = self.variable(name).cloned();
                let kind = kind.ok_or_else(|| {
                    let message = format!("undeclared reference to '{name}' (in container '')");
                    problem(at, message)
                })?;
                Ok((kind, 1))
            }
            Kind::Field {
                object,
                name,
                optional,
            } => {
                let (kind, cost) = self.check(object)?;
                use_real_name(&kind, name);
                let kind = field(&kind, name, *optional, at)?;
                Ok((kind, cost.saturating_add(1)))
            }
            Kind::Has { object, name } => {
                let (kind, cost) = self.check(object)?;
                use_real_name(&kind, name);
                field(&kind, name, false, at)?;
                Ok((Type::Bool, cost))
            }
            Kind::Call { .. } => self.check_call(expression),
            Kind::Logic { parts, .. } => {
                let mut total = 0_u64;
                for part in parts {
                    let (kind, cost) = self.check(part)?;
                    expect_bool(&kind, part.at)?;
                    total = total.saturating_add(cost);
                }
                Ok((Type::Bool, total))
            }
            Kind::Choice(parts) => {
                let [condition, first, second] = &mut **parts;
                let (kind, cost) = self.check(condition)?;
                expect_bool(&kind, condition.at)?;
                let (first, first_cost) = self.check(first)?;
                let (second, second_cost) = self.check(second)?;
                let kind = first.union(&second).ok_or_else(|| {
                    let message = format!(
                        "found no matching overload for '_?_:_' applied to '(bool, {first}, \
                         {second})'"
                    );
                    problem(at, message)
                })?;
                Ok((kind, cost.saturating_add(first_cost.max(second_cost))))
            }
            Kind::List(parts) => {
                let count = parts.len() as u64;
                let mut item = self.is_mixed.then_some(Type::Any(UNKNOWN));
                let mut total = LIST_COST;
                for (part, optional) in parts {
                    let (kind, cost) = self.check(part)?;
                    let kind = inner(kind, *optional, part.at)?;
                    item = Some(merge(item, kind, part.at)?);
                    total = total.saturating_add(cost);
                }
                Ok((Type::list(item.unwrap_or(Type::Any(0)), count), total))
            }
            Kind::Map(parts) => {
                let count = parts.len() as u64;
                let mut keys = self.is_mixed.then_some(Type::Any(UNKNOWN));
                let mut values = None;
                let mut total = MAP_COST;
                for (key, value, optional) in parts {
                    let (kind, cost) = self.check(key)?;
                    keys = Some(merge(keys, kind, key.at)?);
                    let (kind, value_cost) = self.check(value)?;
                    let kind = inner(kind, *optional, value.at)?;
                    // Values of different types are common in maps.
                    values = Some(match values {
                        None => kind,
                        Some(known) => kind.union(&known).unwrap_or(Type::Any(UNKNOWN)),
                    });
                    total = total.saturating_add(cost).saturating_add(value_cost);
                }
                let [key, value] =
                    [keys, values].map(|kind| Arc::new(kind.unwrap_or(Type::Any(0))));
                Ok((Type::Map(key, value, count), total))
            }
            Kind::Object(name, fields) => {
                let is_known = name
                    .split('.')
                    .next()
                    .is_some_and(|first| self.environment.objects.contains(&first));
                if !is_known {
                    let message = format!("undeclared reference to '{name}' (in container '')");
                    return Err(problem(at, message));
                }
                let mut total = OBJECT_COST;
                for (field, value, optional) in fields {
                    let (kind, cost) = self.check(value)?;
                    let kind = inner(kind, *optional, value.at)?;
                    check_created(name, field, &kind, value.at)?;
                    total = total.saturating_add(cost);
                }
                Ok((Type::Created(name.clone()), total))
            }
            Kind::Loop(parts) => self.check_loop(parts),
            Kind::Bind { name, value, body } => {
                let (kind, cost) = self.check(value)?;
                self.scope.push((name.clone(), kind));
                let result = self.check(body);
                self.scope.pop();
                let (kind, body_cost) = result?;
                // Upstream counts an empty list.
                let cost = cost.saturating_add(body_cost).saturating_add(LIST_COST);
                Ok((kind, cost))
            }
            Kind::MapOptional {
                name,
                value,
                body,
                is_flat,
            } => {
                let (kind, cost) = self.check(value)?;
                let own = inner(kind, true, value.at)?;
                self.scope.push((name.clone(), own));
                let result = self.check(body);
                self.scope.pop();
                let (kind, body_cost) = result?;
                let kind = if *is_flat {
                    match inner(kind.clone(), true, body.at)? {
                        Type::Any(_) if kind.is_any() => kind,
                        _ => kind,
                    }
                } else {
                    Type::Optional(Arc::new(kind))
                };
                Ok((
                    kind,
                    cost.saturating_add(body_cost).saturating_add(LIST_COST),
                ))
            }
        }
    }

    /// Calls of functions in a library look like calls of a function that a variable has.
    fn resolve_library(&self, expression: &mut Expr) {
        let Kind::Call {
            name,
            target: target @ Some(_),
            arguments,
        } = &mut expression.kind
        else {
            return;
        };
        let library = target.as_ref().and_then(|target| target.qualified_name());
        let Some(library) = library.filter(|library| self.is_free(library)) else {
            return;
        };
        let full = format!("{library}.{name}");
        if arguments.is_empty()
            && let Some(constant) = library::format_constant(&full)
        {
            expression.kind = Kind::Literal(constant);
        } else if !library::find(&full, false).is_empty() {
            *name = full.into();
            *target = None;
        }
    }

    fn check_call(&mut self, expression: &mut Expr) -> Checked {
        let at = expression.at;
        self.resolve_library(expression);
        let Kind::Call {
            name,
            target,
            arguments,
        } = &mut expression.kind
        else {
            return self.check(expression);
        };
        let was_mixed = self.is_mixed;
        self.is_mixed |= &**name == "format";
        let is_member = target.is_some();
        let mut kinds = Vec::new();
        let mut sizes = Vec::new();
        let mut total = 0_u64;
        for argument in target
            .as_deref_mut()
            .into_iter()
            .chain(arguments.iter_mut())
        {
            let (kind, cost) = self.check(argument)?;
            sizes.push(size_of(argument, &kind));
            kinds.push(kind);
            total = total.saturating_add(cost);
        }
        self.is_mixed = was_mixed;
        let mismatch = |kinds: &[Type]| {
            let list = |kinds: &[Type]| {
                let kinds: Vec<_> = kinds.iter().map(Type::to_string).collect();
                format!("({})", kinds.join(", "))
            };
            let shown = match kinds {
                [target, rest @ ..] if is_member => format!("{target}.{}", list(rest)),
                kinds => list(kinds),
            };
            let message = format!("found no matching overload for '{name}' applied to '{shown}'");
            problem(at, message)
        };
        if library::comparison(name).is_some() {
            let [one, other] = &kinds[..] else {
                return Err(mismatch(&kinds));
            };
            let is_possible = has_order(one)
                && has_order(other)
                && (is_number(one) && is_number(other) || one.union(other).is_some());
            if !is_possible {
                return Err(mismatch(&kinds));
            }
            let has_length =
                |kind: &Type| matches!(kind, Type::Any(_) | Type::Text(_) | Type::Bytes(_));
            let cost = match has_length(one) && has_length(other) {
                true => Cost::Shorter.amount(&sizes, 1).max(u64::from(one.is_any())),
                false => 1,
            };
            return Ok((Type::Bool, total.saturating_add(cost)));
        }
        if let ("or" | "orValue", true, [Type::Optional(value), other]) =
            (&**name, is_member, &kinds[..])
        {
            let kind = match (&**name, other) {
                ("or", Type::Optional(other)) => value
                    .union(other)
                    .map(|kind| Type::Optional(Arc::new(kind))),
                ("orValue", other) => value.union(other),
                _ => None,
            };
            let kind = kind.ok_or_else(|| mismatch(&kinds))?;
            return Ok((kind, total.saturating_add(1)));
        }
        let forms = library::find(name, is_member);
        if forms.is_empty() && !(is_member && ["or", "orValue"].contains(&&**name)) {
            let message = format!("undeclared reference to '{name}' (in container '')");
            return Err(problem(at, message));
        }
        let mut found: Option<Type> = None;
        let mut most = 0;
        for form in forms {
            if form.parameters.len() != kinds.len() {
                continue;
            }
            let mut letters = BTreeMap::new();
            let mut pairs = form.parameters.iter().zip(&kinds);
            if !pairs.all(|(parameter, kind)| parameter.accepts(kind, &mut letters)) {
                continue;
            }
            let mut kind = form.result.resolve(&letters);
            if let Type::Text(_) | Type::Bytes(_) | Type::List(..) = &kind
                && &**name != "_[_]"
            {
                let size = library::result_size(name, &kinds);
                // Concatenations of lists keep what is known about their items.
                kind = kind.with_size(size);
                if let (Type::List(item, size), "split" | "findAll") = (&kind, &**name)
                    && let Type::Text(_) = item.kind
                {
                    kind = Type::list(Type::Text(kinds[0].size()), *size);
                }
            }
            let form_cost = match &**name {
                // Upstream expects half of the real cost.
                "join" => Cost::Written(1),
                _ => form.cost,
            };
            most = most.max(form_cost.amount(&sizes, kind.size()));
            found = Some(match found {
                None => kind,
                Some(other) => kind.union(&other).unwrap_or(Type::Any(UNKNOWN)),
            });
        }
        // Everything is possible with a value whose type is not known.
        if found.is_none() && forms.is_empty() && kinds.first().is_some_and(Type::is_any) {
            found = Some(Type::Any(UNKNOWN));
            most = 1;
        }
        let kind = found.ok_or_else(|| mismatch(&kinds))?;
        if ["matches", "find", "findAll"].contains(&&**name) {
            let pattern = arguments.get(usize::from(!is_member));
            if let Some(Expr {
                kind: Kind::Literal(Value::Text(text, _)),
                at,
                ..
            }) = pattern
            {
                let (text, at) = (text.to_string(), *at);
                let compiled = library::pattern(&text).map_err(|error| problem(at, error))?;
                self.patterns.insert(text, compiled);
            }
        }
        if let ("sum", [Type::List(item, _)]) = (&**name, &kinds[..]) {
            // The sum of nothing depends on the type.
            let zero = Kind::Literal(library::zero(&item.kind));
            let mut argument = Expr::clone(target.as_deref().ok_or_else(|| mismatch(&kinds))?);
            argument.kind = zero;
            arguments.push(argument);
            *name = "@sum".into();
        }
        Ok((kind, total.saturating_add(most)))
    }

    fn check_loop(&mut self, parts: &mut Loop) -> Checked {
        let at = parts.range.at;
        let (range, range_cost) = self.check(&mut parts.range)?;
        let count = range.size();
        let any = || Type::Any(UNKNOWN);
        let has_two = parts.names.1.is_some();
        let (first, second) = match &range {
            Type::Any(_) => (any(), any()),
            Type::List(item, _) if has_two => (Type::Int, item.kind.clone()),
            Type::List(item, _) => (item.kind.clone(), any()),
            Type::Map(key, value, _) => ((**key).clone(), (**value).clone()),
            other => {
                let message = format!(
                    "expression of type '{other}' cannot be range of a comprehension (must be \
                     list, map, or dynamic)"
                );
                return Err(problem(at, message));
            }
        };
        let depth = self.scope.len();
        self.scope.push((parts.names.0.clone(), first.clone()));
        if let Some(name) = &parts.names.1 {
            self.scope.push((name.clone(), second));
        }
        let result = (|| {
            let filter_cost = match &mut parts.filter {
                Some(filter) => {
                    let (kind, cost) = self.check(filter)?;
                    expect_bool(&kind, filter.at)?;
                    cost
                }
                None => 0,
            };
            let (kind, cost) = self.check(&mut parts.body)?;
            Ok((kind, cost.saturating_add(filter_cost)))
        })();
        self.scope.truncate(depth);
        let (body, body_cost) = result?;
        let result = match parts.kind {
            LoopKind::All | LoopKind::Exists | LoopKind::ExistsOne | LoopKind::Filter => {
                expect_bool(&body, parts.body.at)?;
                match (parts.kind, &range) {
                    (LoopKind::Filter, Type::Map(..) | Type::Any(_)) => Type::list(first, count),
                    (LoopKind::Filter, _) => range.clone(),
                    _ => Type::Bool,
                }
            }
            LoopKind::Map => Type::list(body, count),
            LoopKind::TransformMap => Type::Map(
                Arc::new(match &range {
                    Type::List(..) => Type::Int,
                    _ => first,
                }),
                Arc::new(body),
                count,
            ),
            LoopKind::TransformEntries => match body {
                Type::Map(key, value, _) => Type::Map(key, value, count),
                Type::Any(_) => any(),
                other => {
                    let message = format!("expected type 'map' but found '{other}'");
                    return Err(problem(parts.body.at, message));
                }
            },
            LoopKind::SortBy => {
                if !has_order(&body) {
                    let message = format!("values of type '{body}' have no order");
                    return Err(problem(parts.body.at, message));
                }
                match range.clone() {
                    list @ (Type::List(..) | Type::Any(_)) => list,
                    other => {
                        let message = format!("expected type 'list' but found '{other}'");
                        return Err(problem(at, message));
                    }
                }
            }
        };
        let (start, step) = parts.kind.costs();
        let steps = count.saturating_mul(body_cost.saturating_add(step));
        let cost = range_cost.saturating_add(start).saturating_add(steps);
        Ok((result, cost))
    }
}

/// Expressions can also use words of the language as names of fields, as in `self.namespace`.
fn use_real_name(kind: &Type, name: &mut Arc<str>) {
    let object = match kind {
        Type::Optional(inner) => inner,
        other => other,
    };
    if let Type::Object(object) = object
        && !object.fields.contains_key(name)
        && RESERVED.contains(&&**name)
    {
        *name = format!("__{name}__").into();
    }
}

/// The size of a value and of its items. Upstream does not count values from the schema that have no
/// length.
fn size_of(expression: &Expr, kind: &Type) -> (u64, u64) {
    let is_in_schema = match &expression.kind {
        Kind::Name(_) | Kind::Field { .. } => true,
        Kind::Call { name, .. } => &**name == "_[_]",
        _ => false,
    };
    let (size, item) = sizes(kind);
    let size = match kind {
        Type::Bool | Type::Int | Type::Uint | Type::Double | Type::Null if is_in_schema => 0,
        Type::Timestamp | Type::Duration if is_in_schema => MAX_TIME,
        _ => size,
    };
    (size, item)
}

/// The size of a value and of its items.
fn sizes(kind: &Type) -> (u64, u64) {
    let item = match kind {
        Type::List(item, _) => match &item.kind {
            Type::Text(size) | Type::Bytes(size) => *size,
            _ => 0,
        },
        _ => 1,
    };
    (kind.size(), item)
}

fn expect_bool(kind: &Type, at: usize) -> Result<(), Problem> {
    if is_bool(kind) {
        return Ok(());
    }
    let message = format!("expected type 'bool' but found '{kind}'");
    Err(problem(at, message))
}

/// What an optional value contains, if it has to be one.
fn inner(kind: Type, optional: bool, at: usize) -> Result<Type, Problem> {
    match kind {
        kind if !optional => Ok(kind),
        Type::Optional(inner) => Ok((*inner).clone()),
        Type::Any(size) => Ok(Type::Any(size)),
        other => {
            let message = format!("expected type 'optional_type' but found '{other}'");
            Err(problem(at, message))
        }
    }
}

/// All items of a list have the same type.
fn merge(known: Option<Type>, new: Type, at: usize) -> Result<Type, Problem> {
    let Some(known) = known else {
        return Ok(new);
    };
    known.union(&new).ok_or_else(|| {
        let message = format!("expected type '{known}' but found '{new}'");
        problem(at, message)
    })
}

/// Check a field of an object that the expression writes down.
fn check_created(object: &str, field: &str, kind: &Type, at: usize) -> Result<(), Problem> {
    if object == PATCH {
        return match (field, kind) {
            ("value", _) | ("op" | "path" | "from", Type::Text(_) | Type::Any(_)) => Ok(()),
            ("op" | "path" | "from", other) => {
                let message = format!(
                    "expected type of field '{field}' is 'string' but provided type is '{other}'"
                );
                Err(problem(at, message))
            }
            _ => Err(problem(at, format!("undefined field '{field}'"))),
        };
    }
    // The name of the type says where the object belongs.
    let expected = format!("{object}.{field}");
    let mut kind = kind;
    loop {
        match kind {
            Type::List(item, _) => kind = &item.kind,
            Type::Map(_, value, _) => kind = value,
            Type::Created(name) if **name != expected => {
                let message = format!(
                    "unexpected type name \"{name}\", expected \"{expected}\", which matches \
                     field name path from root Object type"
                );
                return Err(problem(at, message));
            }
            _ => return Ok(()),
        }
    }
}

fn field(kind: &Type, name: &str, optional: bool, at: usize) -> Result<Type, Problem> {
    let result = match kind {
        Type::Any(_) | Type::Created(_) => Type::Any(UNKNOWN),
        Type::Map(_, value, _) => (**value).clone(),
        Type::Object(object) => match object.fields.get(name) {
            Some(field) => field.kind.clone(),
            None => return Err(problem(at, format!("undefined field '{name}'"))),
        },
        Type::Optional(inner) => {
            let inner = field(inner, name, false, at)?;
            return Ok(match inner {
                inner @ Type::Optional(_) => inner,
                other => Type::Optional(Arc::new(other)),
            });
        }
        other => {
            let message = format!("type '{other}' does not support field selection");
            return Err(problem(at, message));
        }
    };
    Ok(if optional {
        Type::Optional(Arc::new(result))
    } else {
        result
    })
}

fn type_of(value: &Value) -> Type {
    match value {
        Value::Null => Type::Null,
        Value::Bool(_) => Type::Bool,
        Value::Int(_) => Type::Int,
        Value::Uint(_) => Type::Uint,
        Value::Double(_) => Type::Double,
        Value::Text(_, count) => Type::Text(*count as u64),
        Value::Bytes(bytes) => Type::Bytes(bytes.len() as u64),
        Value::Type(_) => Type::Kind,
        Value::Duration(_) => Type::Duration,
        Value::Format(_) => Type::Named("kubernetes.NamedFormat"),
        _ => Type::Any(UNKNOWN),
    }
}

impl LoopKind {
    /// The costs of the whole loop and of each step, besides those of its parts. Upstream turns
    /// loops into simpler expressions, whose costs these are.
    pub(super) fn costs(self) -> (u64, u64) {
        match self {
            Self::All => (1, 3),
            Self::Exists => (1, 4),
            Self::ExistsOne => (2, 2),
            Self::Filter => (LIST_COST + 1, 13),
            Self::Map => (LIST_COST + 1, 12),
            Self::TransformMap | Self::TransformEntries => (MAP_COST + 1, 2),
            Self::SortBy => (2 * LIST_COST + 1, 14),
        }
    }
}

impl Type {
    /// The type of a list whose items have an identity.
    pub(crate) fn list_of(item: Item, size: u64) -> Self {
        Self::List(Arc::new(item), size)
    }
}
