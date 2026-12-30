//! The Common Expression Language, in which users write rules for objects.
//!
//! Expressions come from users, so that the types and the possible costs are checked before, and the
//! real costs are limited while they are evaluated. The functions, the costs, and the messages are
//! those of upstream.

mod check;
mod eval;
mod library;
mod syntax;
mod text;
mod types;
mod value;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use regex::Regex;

pub(crate) use types::{Field, Item, Merge, Object, Type, UNKNOWN};
pub(crate) use value::{Host, Value};

/// Parts of an expression can be in each other this many times.
const MAX_DEPTH: usize = 100;
/// The type of the steps of a JSON patch.
pub(crate) const PATCH: &str = "JSONPatch";
const LIST_COST: u64 = 10;
const MAP_COST: u64 = 30;
const OBJECT_COST: u64 = 40;
/// How much one evaluation can cost.
pub(crate) const CALL_LIMIT: u64 = 1_000_000;

/// What is wrong with an expression, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    at: usize,
    message: String,
}

impl Problem {
    /// The message with the line of the expression.
    fn describe(&self, source: &str) -> String {
        let before: Vec<_> = source.chars().take(self.at).collect();
        let line = before
            .iter()
            .filter(|character| **character == '\n')
            .count();
        let column = before
            .iter()
            .rev()
            .take_while(|character| **character != '\n')
            .count();
        let text = source.lines().nth(line).unwrap_or_default();
        format!(
            "ERROR: <input>:{}:{}: {}\n | {}\n | {}^",
            line + 1,
            column + 1,
            self.message,
            text.replace('\t', " "),
            ".".repeat(column)
        )
    }
}

/// Why an evaluation has no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// It would cost too much.
    Limit,
    Error(String),
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self::Error(message.into())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit => formatter.write_str("operation cancelled: actual cost limit exceeded"),
            Self::Error(message) => formatter.write_str(message),
        }
    }
}

/// Counts the costs of an evaluation.
struct Meter<'a> {
    cost: u64,
    limit: u64,
    known: &'a HashMap<String, Regex>,
    /// Patterns that depend on values.
    patterns: HashMap<String, Regex>,
}

impl Meter<'_> {
    fn check(&self, cost: u64) -> Result<(), Failure> {
        if self.cost.saturating_add(cost) > self.limit {
            return Err(Failure::Limit);
        }
        Ok(())
    }

    fn charge(&mut self, cost: u64) -> Result<(), Failure> {
        self.cost = self.cost.saturating_add(cost);
        self.check(0)
    }

    fn pattern(&mut self, text: &str) -> Result<&Regex, Failure> {
        if let Some(pattern) = self.known.get(text) {
            return Ok(pattern);
        }
        if !self.patterns.contains_key(text) {
            // This takes much longer than using it.
            self.charge(1000 + 10 * text.len() as u64)?;
            let pattern = library::pattern(text).map_err(Failure::new)?;
            self.patterns.insert(text.to_owned(), pattern);
        }
        Ok(&self.patterns[text])
    }
}

/// What expressions can use.
#[derive(Debug, Clone, Default)]
pub(crate) struct Environment {
    pub variables: Vec<(&'static str, Type)>,
    /// The first parts of the names of types whose objects can be written down.
    pub objects: &'static [&'static str],
}

/// An expression that can be evaluated.
#[derive(Debug)]
pub(crate) struct Program {
    expression: syntax::Expr,
    /// The type of the result.
    pub kind: Type,
    /// The most that it can cost.
    pub cost: u64,
    patterns: HashMap<String, Regex>,
}

impl Program {
    /// Read an expression and check its types.
    pub fn compile(source: &str, environment: &Environment) -> Result<Self, String> {
        let result = (|| {
            let mut expression = syntax::parse(source)?;
            let scope = environment.variables.iter();
            let mut checker = check::Checker {
                environment,
                scope: scope
                    .map(|(name, kind)| ((*name).into(), kind.clone()))
                    .collect(),
                patterns: HashMap::new(),
                is_mixed: false,
            };
            let (kind, cost) = checker.check(&mut expression)?;
            Ok(Self {
                expression,
                kind,
                cost,
                patterns: checker.patterns,
            })
        })();
        result.map_err(|problem: Problem| problem.describe(source))
    }

    /// How many levels the expression has. Each one needs memory on the stack.
    pub fn depth(&self) -> usize {
        self.expression.depth
    }

    /// Whether the expression uses a variable.
    pub fn uses(&self, name: &str) -> bool {
        self.expression.uses(name)
    }

    /// Evaluate the expression. Also returns what this cost.
    pub fn evaluate(
        &self,
        variables: &[(&str, Value)],
        limit: u64,
    ) -> (Result<Value, Failure>, u64) {
        let mut meter = Meter {
            cost: 0,
            limit: limit.min(CALL_LIMIT),
            known: &self.patterns,
            patterns: HashMap::new(),
        };
        let scope = variables.iter();
        let scope: Vec<(Arc<str>, Value)> = scope
            .map(|(name, value)| ((*name).into(), value.clone()))
            .collect();
        let mut evaluator = eval::Evaluator {
            meter: &mut meter,
            scope,
        };
        let result = evaluator.evaluate(&self.expression);
        (result, meter.cost)
    }
}

#[cfg(test)]
mod fuzz;
#[cfg(test)]
mod tests;
