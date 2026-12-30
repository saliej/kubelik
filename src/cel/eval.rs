//! Evaluates expressions.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::library;
use super::syntax::{Expr, Kind, Loop, LoopKind};
use super::value::{Key, List, Value};
use super::{Failure, LIST_COST, MAP_COST, Meter, OBJECT_COST};

pub(super) struct Evaluator<'a, 'b> {
    pub meter: &'a mut Meter<'b>,
    pub scope: Vec<(Arc<str>, Value)>,
}

type Evaluated = Result<Value, Failure>;

fn wrong() -> Failure {
    Failure::new("no such overload")
}

fn bool_of(value: &Value) -> Result<bool, Failure> {
    match value {
        Value::Bool(value) => Ok(*value),
        _ => Err(wrong()),
    }
}

impl Evaluator<'_, '_> {
    pub fn evaluate(&mut self, expression: &Expr) -> Evaluated {
        match &expression.kind {
            Kind::Literal(value) => Ok(value.clone()),
            Kind::Name(name) => {
                self.meter.charge(1)?;
                let mut scope = self.scope.iter().rev();
                let found = scope.find(|(own, _)| own == name);
                let found = found.map(|(_, value)| value.clone());
                found.ok_or_else(|| Failure::new(format!("no such attribute: {name}")))
            }
            Kind::Field {
                object,
                name,
                optional,
            } => {
                let object = self.evaluate(object)?;
                self.meter.charge(1)?;
                field(&object, name, *optional)
            }
            Kind::Has { object, name } => {
                let object = self.evaluate(object)?;
                let object = match &object {
                    Value::Optional(None) => return Ok(Value::Bool(false)),
                    Value::Optional(Some(inner)) => inner,
                    other => other,
                };
                match object {
                    Value::Map(_) => Ok(Value::Bool(object.field(name).is_some())),
                    // The type of the object says which fields it has.
                    Value::Host(_) => Ok(Value::Bool(true)),
                    _ => Err(wrong()),
                }
            }
            Kind::Call {
                name,
                target,
                arguments,
            } => self.call(name, target.as_deref(), arguments),
            Kind::Logic { is_and, parts } => self.logic(*is_and, parts),
            Kind::Choice(parts) => {
                let [condition, first, second] = &**parts;
                let condition = self.evaluate(condition)?;
                self.evaluate(if bool_of(&condition)? { first } else { second })
            }
            Kind::List(parts) => {
                self.meter.charge(LIST_COST)?;
                let mut items = Vec::with_capacity(parts.len());
                for (part, optional) in parts {
                    items.extend(present(self.evaluate(part)?, *optional)?);
                }
                Ok(Value::list(items))
            }
            Kind::Map(parts) => self.map(parts),
            Kind::Object(_, parts) => {
                self.meter.charge(OBJECT_COST)?;
                let mut entries = BTreeMap::new();
                for (name, part, optional) in parts {
                    if let Some(value) = present(self.evaluate(part)?, *optional)? {
                        entries.insert(Key::Text(name.clone()), value);
                    }
                }
                Ok(Value::Map(Arc::new(entries)))
            }
            Kind::Loop(parts) => self.repeat(parts),
            Kind::Bind { name, value, body } => {
                self.meter.charge(LIST_COST)?;
                let value = self.evaluate(value)?;
                self.with(name, value, body)
            }
            Kind::MapOptional {
                name,
                value,
                body,
                is_flat,
            } => {
                self.meter.charge(LIST_COST)?;
                let value = match self.evaluate(value)? {
                    Value::Optional(None) => return Ok(Value::Optional(None)),
                    Value::Optional(Some(value)) => (*value).clone(),
                    _ => return Err(wrong()),
                };
                match self.with(name, value, body)? {
                    optional @ Value::Optional(_) if *is_flat => Ok(optional),
                    _ if *is_flat => Err(wrong()),
                    other => Ok(Value::some(other)),
                }
            }
        }
    }

    /// Evaluate something with one more variable.
    fn with(&mut self, name: &Arc<str>, value: Value, body: &Expr) -> Evaluated {
        self.scope.push((name.clone(), value));
        let result = self.evaluate(body);
        self.scope.pop();
        result
    }

    /// A part that decides the result makes up for errors in the others.
    fn logic(&mut self, is_and: bool, parts: &[Expr]) -> Evaluated {
        let mut problem = None;
        for part in parts {
            let result = self.evaluate(part);
            match result.and_then(|value| bool_of(&value)) {
                Ok(value) if value == is_and => {}
                Ok(value) => return Ok(Value::Bool(value)),
                Err(Failure::Limit) => return Err(Failure::Limit),
                Err(other) => problem = problem.or(Some(other)),
            }
        }
        match problem {
            Some(problem) => Err(problem),
            None => Ok(Value::Bool(is_and)),
        }
    }

    fn map(&mut self, parts: &[(Expr, Expr, bool)]) -> Evaluated {
        self.meter.charge(MAP_COST)?;
        let mut entries = BTreeMap::new();
        for (key, value, optional) in parts {
            let key = self.evaluate(key)?;
            let value = self.evaluate(value)?;
            let own = Key::new(&key).ok_or_else(|| Failure::new("unsupported key type"))?;
            if let Some(value) = present(value, *optional)?
                && entries.insert(own, value).is_some()
            {
                let message = format!("insert failed: key {} already exists", key.describe());
                return Err(Failure::new(message));
            }
        }
        Ok(Value::Map(Arc::new(entries)))
    }

    fn call(&mut self, name: &str, target: Option<&Expr>, arguments: &[Expr]) -> Evaluated {
        let is_member = target.is_some();
        if let (Some(target), "or" | "orValue", [other]) = (target, name, arguments) {
            let value = self.evaluate(target)?;
            self.meter.charge(1)?;
            return match value {
                Value::Optional(None) => self.evaluate(other),
                Value::Optional(Some(value)) if name == "orValue" => Ok((*value).clone()),
                value @ Value::Optional(_) => Ok(value),
                _ => Err(wrong()),
            };
        }
        let mut values = Vec::with_capacity(arguments.len() + 1);
        for argument in target.into_iter().chain(arguments) {
            values.push(self.evaluate(argument)?);
        }
        if let Some(run) = library::comparison(name) {
            let cost = library::Cost::Shorter.amount(&sizes(&values, false), 1);
            self.meter.charge(cost)?;
            return run(self.meter, &values);
        }
        let mut forms = library::find(name, is_member).iter();
        let form = forms.find(|form| {
            let mut pairs = form.parameters.iter().zip(&values);
            form.parameters.len() == values.len()
                && pairs.all(|(parameter, value)| parameter.fits(value))
        });
        let form = form.ok_or_else(wrong)?;
        // Most costs are known before, which prevents the work.
        let sizes = sizes(&values, matches!(form.cost, library::Cost::Contents(_)));
        self.meter.check(form.cost.amount(&sizes, 0))?;
        let result = (form.run)(self.meter, &values)?;
        let cost = form.cost.amount(&sizes, result.size());
        self.meter.charge(cost)?;
        Ok(result)
    }

    /// Evaluate a part of a loop for one item.
    fn step(&mut self, parts: &Loop, body: &Expr, item: &(Value, Option<Value>)) -> Evaluated {
        let depth = self.scope.len();
        self.scope.push((parts.names.0.clone(), item.0.clone()));
        if let (Some(name), Some(value)) = (&parts.names.1, &item.1) {
            self.scope.push((name.clone(), value.clone()));
        }
        let result = self.evaluate(body);
        self.scope.truncate(depth);
        result
    }

    fn repeat(&mut self, parts: &Loop) -> Evaluated {
        let range = self.evaluate(&parts.range)?;
        let (start, step) = parts.kind.costs();
        self.meter.charge(start)?;
        let has_two = parts.names.1.is_some();
        // One after another, because the first one can be enough.
        let items: Box<dyn Iterator<Item = (Value, Option<Value>)>> = match &range {
            Value::List(list) => {
                let items = list.items.iter().cloned();
                if has_two {
                    let index = |index| i64::try_from(index).unwrap_or(i64::MAX);
                    let pairs = items.enumerate();
                    Box::new(pairs.map(move |(at, item)| (Value::Int(index(at)), Some(item))))
                } else {
                    Box::new(items.map(|item| (item, None)))
                }
            }
            Value::Map(entries) => {
                let entries = entries.iter();
                Box::new(entries.map(|(key, value)| (key.value(), Some(value.clone()))))
            }
            _ => return Err(wrong()),
        };
        match parts.kind {
            LoopKind::All | LoopKind::Exists => {
                let is_all = parts.kind == LoopKind::All;
                let mut problem = None;
                for item in items {
                    self.meter.charge(step)?;
                    let result = self.step(parts, &parts.body, &item);
                    match result.and_then(|value| bool_of(&value)) {
                        Ok(value) if value == is_all => {}
                        Ok(value) => return Ok(Value::Bool(value)),
                        Err(Failure::Limit) => return Err(Failure::Limit),
                        Err(other) => problem = problem.or(Some(other)),
                    }
                }
                problem.map_or(Ok(Value::Bool(is_all)), Err)
            }
            LoopKind::ExistsOne => {
                let mut count = 0;
                for item in items {
                    self.meter.charge(step)?;
                    let result = self.step(parts, &parts.body, &item)?;
                    count += u64::from(bool_of(&result)?);
                }
                Ok(Value::Bool(count == 1))
            }
            LoopKind::Filter => {
                let mut kept = Vec::new();
                for item in items {
                    // Only an item that is kept makes the list longer.
                    self.meter.charge(1)?;
                    if bool_of(&self.step(parts, &parts.body, &item)?)? {
                        self.meter.charge(step - 1)?;
                        kept.push(item.0);
                    }
                }
                Ok(match &range {
                    Value::List(list) => Value::List(Arc::new(List {
                        items: kept,
                        merge: list.merge.clone(),
                    })),
                    _ => Value::list(kept),
                })
            }
            LoopKind::Map => {
                let mut results = Vec::new();
                for item in items {
                    if self.is_kept(parts, &item)? {
                        self.meter.charge(step)?;
                        results.push(self.step(parts, &parts.body, &item)?);
                    }
                }
                Ok(Value::list(results))
            }
            LoopKind::TransformMap | LoopKind::TransformEntries => {
                let mut entries = BTreeMap::new();
                for item in items {
                    if !self.is_kept(parts, &item)? {
                        continue;
                    }
                    self.meter.charge(step)?;
                    let result = self.step(parts, &parts.body, &item)?;
                    let new = match (parts.kind, &result) {
                        (LoopKind::TransformEntries, Value::Map(entries)) => {
                            let entries = entries.iter();
                            entries
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect()
                        }
                        (LoopKind::TransformEntries, _) => return Err(wrong()),
                        _ => vec![(Key::new(&item.0).ok_or_else(wrong)?, result)],
                    };
                    for (key, value) in new {
                        self.meter.charge(1)?;
                        let name = key.value().describe();
                        if entries.insert(key, value).is_some() {
                            let message = format!("insert failed: key {name} already exists");
                            return Err(Failure::new(message));
                        }
                    }
                }
                Ok(Value::Map(Arc::new(entries)))
            }
            LoopKind::SortBy => {
                let mut pairs = Vec::new();
                for item in items {
                    self.meter.charge(step)?;
                    pairs.push((self.step(parts, &parts.body, &item)?, item.0));
                }
                library::sort_by(self.meter, pairs)
            }
        }
    }

    fn is_kept(&mut self, parts: &Loop, item: &(Value, Option<Value>)) -> Result<bool, Failure> {
        match &parts.filter {
            Some(filter) => {
                self.meter.charge(1)?;
                bool_of(&self.step(parts, filter, item)?)
            }
            None => Ok(true),
        }
    }
}

/// The sizes of values and of their items, on average. The second one is only there if the cost
/// depends on it, because it needs time.
fn sizes(values: &[Value], with_items: bool) -> Vec<(u64, u64)> {
    let of_items = |value: &Value| match value {
        Value::List(list) if with_items && !list.items.is_empty() => {
            let texts = list.items.iter().map(|item| match item {
                Value::Text(..) | Value::Bytes(_) => item.size(),
                _ => 0,
            });
            texts.sum::<u64>() / list.items.len() as u64
        }
        _ => 0,
    };
    let values = values.iter();
    values
        .map(|value| (value.size(), of_items(value)))
        .collect()
}

/// The value of a part that can be missing.
fn present(value: Value, optional: bool) -> Result<Option<Value>, Failure> {
    match value {
        value if !optional => Ok(Some(value)),
        Value::Optional(value) => Ok(value.map(|value| (*value).clone())),
        _ => Err(wrong()),
    }
}

fn field(object: &Value, name: &Arc<str>, optional: bool) -> Evaluated {
    let missing = || Failure::new(format!("no such key: {name}"));
    let (object, is_chain) = match object {
        Value::Optional(None) => return Ok(Value::Optional(None)),
        Value::Optional(Some(inner)) => (&**inner, true),
        other => (other, false),
    };
    let found = match object {
        Value::Map(_) => object.field(name).cloned(),
        Value::Host(host) => Some(host.field(name)?),
        _ => return Err(wrong()),
    };
    if optional || is_chain {
        return Ok(Value::Optional(found.map(Arc::new)));
    }
    found.ok_or_else(missing)
}
