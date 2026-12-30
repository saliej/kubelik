//! Turns the text of an expression into a tree.

use std::sync::Arc;

use super::value::Value;
use super::{MAX_DEPTH, Problem};

/// A part of an expression.
#[derive(Debug, Clone)]
pub(super) struct Expr {
    pub kind: Kind,
    /// Where it is, in characters from the start.
    pub at: usize,
    pub depth: usize,
}

#[derive(Debug, Clone)]
pub(super) enum Kind {
    Literal(Value),
    Name(Arc<str>),
    /// A field of an object. With `optional`, the result says whether it exists.
    Field {
        object: Box<Expr>,
        name: Arc<str>,
        optional: bool,
    },
    /// Whether a field exists.
    Has {
        object: Box<Expr>,
        name: Arc<str>,
    },
    Call {
        name: Arc<str>,
        /// The object before the point, for example `text` in `text.size()`.
        target: Option<Box<Expr>>,
        arguments: Vec<Expr>,
    },
    /// `&&` or `||` between all parts.
    Logic {
        is_and: bool,
        parts: Vec<Expr>,
    },
    Choice(Box<[Expr; 3]>),
    /// The second value tells whether an item is only present if it has a value.
    List(Vec<(Expr, bool)>),
    Map(Vec<(Expr, Expr, bool)>),
    /// An object of a type with a name.
    Object(Arc<str>, Vec<(Arc<str>, Expr, bool)>),
    Loop(Box<Loop>),
    /// `cel.bind(name, value, body)`
    Bind {
        name: Arc<str>,
        value: Box<Expr>,
        body: Box<Expr>,
    },
    /// `value.optMap(name, body)`, or `optFlatMap` if the body itself is optional.
    MapOptional {
        name: Arc<str>,
        value: Box<Expr>,
        body: Box<Expr>,
        is_flat: bool,
    },
}

/// Something that is done with each item of a list or each key of a map.
#[derive(Debug, Clone)]
pub(super) struct Loop {
    pub kind: LoopKind,
    pub range: Expr,
    /// The second one is for the value of a key, or for an item that follows its index.
    pub names: (Arc<str>, Option<Arc<str>>),
    pub filter: Option<Expr>,
    pub body: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoopKind {
    All,
    Exists,
    ExistsOne,
    Filter,
    /// Also for `transformList`.
    Map,
    TransformMap,
    TransformEntries,
    SortBy,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Name(Arc<str>),
    Literal(Value),
    Symbol(&'static str),
    End,
}

/// Longer ones come first.
const SYMBOLS: [&str; 26] = [
    "&&", "||", "==", "!=", "<=", ">=", "<", ">", "+", "-", "*", "/", "%", "!", "?", ":", ".", ",",
    "(", ")", "[", "]", "{", "}", "=", "`",
];
/// Names that cannot be used for variables.
pub(super) const RESERVED: [&str; 17] = [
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
/// The functions with names like these belong to a library instead of a value.
const COMPARISONS: [(&str, &str); 7] = [
    ("==", "_==_"),
    ("!=", "_!=_"),
    ("<=", "_<=_"),
    (">=", "_>=_"),
    ("<", "_<_"),
    (">", "_>_"),
    ("in", "@in"),
];

fn syntax(at: usize, message: impl std::fmt::Display) -> Problem {
    Problem {
        at,
        message: format!("Syntax error: {message}"),
    }
}

struct Lexer<'a> {
    text: &'a [char],
    at: usize,
}

impl Lexer<'_> {
    fn peek(&self, offset: usize) -> char {
        self.text.get(self.at + offset).copied().unwrap_or('\0')
    }

    fn take_while(&mut self, accept: impl Fn(char) -> bool) -> String {
        let rest = self.text[self.at..].iter().copied();
        let taken: String = rest.take_while(|character| accept(*character)).collect();
        self.at += taken.chars().count();
        taken
    }

    fn next(&mut self) -> Result<(Token, usize), Problem> {
        loop {
            self.take_while(|character| " \t\r\n\u{c}".contains(character));
            if (self.peek(0), self.peek(1)) != ('/', '/') {
                break;
            }
            self.take_while(|character| character != '\n');
        }
        let start = self.at;
        let Some(first) = self.text.get(start) else {
            return Ok((Token::End, start));
        };
        if first.is_ascii_digit() || *first == '.' && self.peek(1).is_ascii_digit() {
            return Ok((self.number()?, start));
        }
        if let Some(value) = self.quoted()? {
            return Ok((Token::Literal(value), start));
        }
        if first.is_ascii_alphabetic() || *first == '_' {
            let name = self.take_while(|other| other.is_ascii_alphanumeric() || other == '_');
            let token = match name.as_str() {
                "true" => Token::Literal(Value::Bool(true)),
                "false" => Token::Literal(Value::Bool(false)),
                "null" => Token::Literal(Value::Null),
                "in" => Token::Symbol("in"),
                name => Token::Name(name.into()),
            };
            return Ok((token, start));
        }
        let symbol = SYMBOLS.iter().find(|symbol| {
            let mut characters = symbol.chars().enumerate();
            characters.all(|(offset, character)| self.peek(offset) == character)
        });
        match symbol {
            // Users who compare with a single one get the message of upstream.
            Some(&"=") | None => {
                let rest: String = self.text[start..].iter().take(2).collect();
                let message = format!("token recognition error at: '{rest}'");
                Err(syntax(start, message))
            }
            Some(symbol) => {
                self.at += symbol.len();
                Ok((Token::Symbol(symbol), start))
            }
        }
    }

    fn number(&mut self) -> Result<Token, Problem> {
        let start = self.at;
        let invalid = |kind: &str| syntax(start, format!("invalid {kind} literal"));
        if self.peek(0) == '0' && "xX".contains(self.peek(1)) {
            self.at += 2;
            let digits = self.take_while(|character| character.is_ascii_hexdigit());
            let number = u64::from_str_radix(&digits, 16).map_err(|_| invalid("int"))?;
            return self.integer(number, start);
        }
        let mut digits = self.take_while(|character| character.is_ascii_digit());
        let mut is_double = false;
        if self.peek(0) == '.' && self.peek(1).is_ascii_digit() {
            self.at += 1;
            is_double = true;
            digits.push('.');
            digits += &self.take_while(|character| character.is_ascii_digit());
        }
        let sign = usize::from("+-".contains(self.peek(1)));
        if "eE".contains(self.peek(0)) && self.peek(1 + sign).is_ascii_digit() {
            is_double = true;
            digits.push('e');
            if sign == 1 {
                digits.push(self.peek(1));
            }
            self.at += 1 + sign;
            digits += &self.take_while(|character| character.is_ascii_digit());
        }
        if is_double {
            let number = digits.parse::<f64>().ok();
            let number = number.filter(|number| number.is_finite());
            return Ok(Token::Literal(Value::Double(
                number.ok_or_else(|| invalid("double"))?,
            )));
        }
        let number = digits.parse().map_err(|_| invalid("int"))?;
        self.integer(number, start)
    }

    fn integer(&mut self, number: u64, start: usize) -> Result<Token, Problem> {
        if "uU".contains(self.peek(0)) {
            self.at += 1;
            return Ok(Token::Literal(Value::Uint(number)));
        }
        match i64::try_from(number) {
            Ok(number) => Ok(Token::Literal(Value::Int(number))),
            // Only the smallest number has this many digits, and its sign was read before.
            Err(_) if number == 1 << 63 && start > 0 && self.text[start - 1] == '-' => {
                Ok(Token::Literal(Value::Int(i64::MIN)))
            }
            Err(_) => Err(syntax(start, "invalid int literal")),
        }
    }

    /// A text or bytes, if one begins here.
    fn quoted(&mut self) -> Result<Option<Value>, Problem> {
        let start = self.at;
        let (mut is_raw, mut is_bytes, mut length) = (false, false, 0);
        loop {
            match self.peek(length) {
                'r' | 'R' if !is_raw => is_raw = true,
                'b' | 'B' if !is_bytes => is_bytes = true,
                '"' | '\'' => break,
                _ => return Ok(None),
            }
            length += 1;
        }
        self.at += length;
        let quote = self.peek(0);
        let is_long = self.peek(1) == quote && self.peek(2) == quote;
        let count = if is_long { 3 } else { 1 };
        self.at += count;
        let mut bytes = Vec::new();
        loop {
            let character = self.peek(0);
            if self.at >= self.text.len() || !is_long && "\r\n".contains(character) {
                let rest: String = self.text[start..self.at].iter().collect();
                let message = format!("token recognition error at: '{rest}'");
                return Err(syntax(start, message));
            }
            if (0..count).all(|offset| self.peek(offset) == quote) {
                self.at += count;
                break;
            }
            let mut encoded = [0; 4];
            if character == '\\' && is_raw && self.at + 1 < self.text.len() {
                bytes.push(b'\\');
                self.at += 1;
                bytes.extend(self.peek(0).encode_utf8(&mut encoded).as_bytes());
                self.at += 1;
                continue;
            }
            self.at += 1;
            if character != '\\' {
                bytes.extend(character.encode_utf8(&mut encoded).as_bytes());
                continue;
            }
            self.escape(is_bytes, &mut bytes)?;
        }
        if is_bytes {
            return Ok(Some(Value::Bytes(bytes.into())));
        }
        let text = String::from_utf8(bytes).map_err(|_| syntax(start, "invalid text"))?;
        Ok(Some(Value::text(text)))
    }

    /// Read what follows a backslash.
    fn escape(&mut self, is_bytes: bool, bytes: &mut Vec<u8>) -> Result<(), Problem> {
        let start = self.at - 1;
        let invalid = || syntax(start, "invalid escape sequence");
        let kind = self.peek(0);
        self.at += 1;
        let (digits, base) = match kind {
            'x' | 'X' => (2, 16),
            'u' if !is_bytes => (4, 16),
            'U' if !is_bytes => (8, 16),
            '0'..='3' => {
                self.at -= 1;
                (3, 8)
            }
            _ => {
                bytes.push(match kind {
                    'a' => 7,
                    'b' => 8,
                    'f' => 12,
                    'n' => b'\n',
                    'r' => b'\r',
                    't' => b'\t',
                    'v' => 11,
                    '\\' | '\'' | '"' | '`' | '?' => u8::try_from(kind).map_err(|_| invalid())?,
                    _ => return Err(invalid()),
                });
                return Ok(());
            }
        };
        let text: String = (0..digits).map(|offset| self.peek(offset)).collect();
        self.at += digits;
        let code = u32::from_str_radix(&text, base).map_err(|_| invalid())?;
        if is_bytes {
            bytes.push(u8::try_from(code).map_err(|_| invalid())?);
        } else {
            let character = char::from_u32(code).ok_or_else(invalid)?;
            bytes.extend(character.encode_utf8(&mut [0; 4]).as_bytes());
        }
        Ok(())
    }
}

struct Parser {
    tokens: Vec<(Token, usize)>,
    next: usize,
    /// How many expressions are open, because each one needs memory on the stack.
    open: usize,
}

pub(super) fn parse(text: &str) -> Result<Expr, Problem> {
    let characters: Vec<_> = text.chars().collect();
    let mut lexer = Lexer {
        text: &characters,
        at: 0,
    };
    let mut tokens = Vec::new();
    loop {
        let token = lexer.next()?;
        let is_end = token.0 == Token::End;
        tokens.push(token);
        if is_end {
            break;
        }
    }
    let mut parser = Parser {
        tokens,
        next: 0,
        open: 0,
    };
    let expression = parser.expression()?;
    match parser.peek() {
        Token::End => Ok(expression),
        _ => Err(parser.unexpected("<EOF>")),
    }
}

impl Expr {
    fn new(kind: Kind, at: usize) -> Result<Self, Problem> {
        let mut depth = 0;
        kind.each(&mut |part| depth = depth.max(part.depth + 1));
        if depth > MAX_DEPTH {
            return Err(Problem {
                at,
                message: "the expression has too many levels".to_owned(),
            });
        }
        Ok(Self { kind, at, depth })
    }

    /// Whether this or a part of it is a variable with this name.
    pub(super) fn uses(&self, name: &str) -> bool {
        if matches!(&self.kind, Kind::Name(own) if &**own == name) {
            return true;
        }
        let mut is_used = false;
        self.kind.each(&mut |part| is_used |= part.uses(name));
        is_used
    }

    /// The name of a library or type with points, such as `google.protobuf.Timestamp`.
    pub(super) fn qualified_name(&self) -> Option<String> {
        match &self.kind {
            Kind::Name(name) => Some(name.to_string()),
            Kind::Field {
                object,
                name,
                optional: false,
            } => Some(format!("{}.{name}", object.qualified_name()?)),
            _ => None,
        }
    }
}

impl Kind {
    fn each<'a>(&'a self, visit: &mut dyn FnMut(&'a Expr)) {
        match self {
            Self::Literal(_) | Self::Name(_) => {}
            Self::Field { object, .. } | Self::Has { object, .. } => visit(object),
            Self::Call {
                target, arguments, ..
            } => target
                .as_deref()
                .into_iter()
                .chain(arguments)
                .for_each(visit),
            Self::Logic { parts, .. } => parts.iter().for_each(visit),
            Self::Choice(parts) => parts.iter().for_each(visit),
            Self::List(parts) => parts.iter().for_each(|(part, _)| visit(part)),
            Self::Map(parts) => parts.iter().for_each(|(key, value, _)| {
                visit(key);
                visit(value);
            }),
            Self::Object(_, parts) => parts.iter().for_each(|(_, part, _)| visit(part)),
            Self::Loop(parts) => {
                let filter = parts.filter.iter();
                filter.chain([&parts.range, &parts.body]).for_each(visit);
            }
            Self::Bind { value, body, .. } | Self::MapOptional { value, body, .. } => {
                visit(value);
                visit(body);
            }
        }
    }
}

fn call(name: &str, arguments: Vec<Expr>, at: usize) -> Result<Expr, Problem> {
    let kind = Kind::Call {
        name: name.into(),
        target: None,
        arguments,
    };
    Expr::new(kind, at)
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.next].0
    }

    fn at(&self) -> usize {
        self.tokens[self.next].1
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if token != Token::End {
            self.next += 1;
        }
        token
    }

    fn accept(&mut self, symbol: &'static str) -> bool {
        let is_next = *self.peek() == Token::Symbol(symbol);
        self.next += usize::from(is_next);
        is_next
    }

    fn expect(&mut self, symbol: &'static str) -> Result<(), Problem> {
        if self.accept(symbol) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{symbol}'")))
        }
    }

    fn unexpected(&self, expected: &str) -> Problem {
        let found = match self.peek() {
            Token::Name(name) => name.to_string(),
            Token::Symbol(symbol) => (*symbol).to_owned(),
            Token::Literal(value) => value.describe(),
            Token::End => "<EOF>".to_owned(),
        };
        let message = format!("mismatched input '{found}' expecting {expected}");
        syntax(self.at(), message)
    }

    fn expression(&mut self) -> Result<Expr, Problem> {
        self.open += 1;
        if self.open > MAX_DEPTH {
            return Err(Problem {
                at: self.at(),
                message: "the expression has too many levels".to_owned(),
            });
        }
        let condition = self.logic(false)?;
        let at = self.at();
        let result = if self.accept("?") {
            let first = self.logic(false)?;
            self.expect(":")?;
            let second = self.expression()?;
            Expr::new(Kind::Choice(Box::new([condition, first, second])), at)
        } else {
            Ok(condition)
        };
        self.open -= 1;
        result
    }

    fn logic(&mut self, is_and: bool) -> Result<Expr, Problem> {
        let part = |parser: &mut Self| match is_and {
            true => parser.comparison(),
            false => parser.logic(true),
        };
        let symbol = if is_and { "&&" } else { "||" };
        let first = part(self)?;
        let at = self.at();
        let mut parts = vec![first];
        while self.accept(symbol) {
            parts.push(part(self)?);
        }
        if parts.len() == 1 {
            return Ok(parts.remove(0));
        }
        Expr::new(Kind::Logic { is_and, parts }, at)
    }

    fn comparison(&mut self) -> Result<Expr, Problem> {
        let mut left = self.binary(0)?;
        loop {
            let at = self.at();
            let found = COMPARISONS.iter().find(|(symbol, _)| self.accept(symbol));
            let Some((_, name)) = found else {
                return Ok(left);
            };
            left = call(name, vec![left, self.binary(0)?], at)?;
        }
    }

    fn binary(&mut self, level: usize) -> Result<Expr, Problem> {
        const LEVELS: [&[(&str, &str)]; 2] = [
            &[("+", "_+_"), ("-", "_-_")],
            &[("*", "_*_"), ("/", "_/_"), ("%", "_%_")],
        ];
        let Some(operators) = LEVELS.get(level) else {
            return self.unary();
        };
        let mut left = self.binary(level + 1)?;
        loop {
            let at = self.at();
            let found = operators.iter().find(|(symbol, _)| self.accept(symbol));
            let Some((_, name)) = found else {
                return Ok(left);
            };
            left = call(name, vec![left, self.binary(level + 1)?], at)?;
        }
    }

    fn unary(&mut self) -> Result<Expr, Problem> {
        let at = self.at();
        for (symbol, name) in [("!", "!_"), ("-", "-_")] {
            let mut count = 0;
            while self.accept(symbol) {
                count += 1;
            }
            if count == 0 {
                continue;
            }
            // The sign belongs to the number, so that the smallest one can be written.
            if name == "-_"
                && let Token::Literal(number @ (Value::Int(_) | Value::Double(_))) = self.peek()
            {
                let number = match number {
                    Value::Double(number) => Value::Double(-number),
                    Value::Int(number) => Value::Int(number.checked_neg().unwrap_or(*number)),
                    other => other.clone(),
                };
                let index = self.next;
                self.tokens[index].0 = Token::Literal(number);
                count -= 1;
            }
            let operand = self.member()?;
            // Two of them have no effect.
            return match count % 2 {
                0 => Ok(operand),
                _ => call(name, vec![operand], at),
            };
        }
        self.member()
    }

    fn field_name(&mut self) -> Result<Arc<str>, Problem> {
        if self.accept("`") {
            // The lexer has split the name, whose parts are next to each other.
            let mut name = String::new();
            loop {
                match self.advance() {
                    Token::Symbol("`") if !name.is_empty() => return Ok(name.into()),
                    Token::Name(part) => name += &part,
                    Token::Symbol(part @ ("." | "-" | "/" | "in")) => name += part,
                    Token::Literal(Value::Int(part)) => name += &part.to_string(),
                    _ => return Err(self.unexpected("a name in backticks")),
                }
            }
        }
        match self.peek().clone() {
            Token::Name(name) => {
                self.next += 1;
                Ok(name)
            }
            _ => Err(self.unexpected("IDENTIFIER")),
        }
    }

    fn member(&mut self) -> Result<Expr, Problem> {
        let mut object = self.primary()?;
        loop {
            let at = self.at();
            if self.accept(".") {
                let optional = self.accept("?");
                let name = self.field_name()?;
                if !optional && self.accept("(") {
                    let arguments = self.arguments(")")?;
                    object = member_call(object, name, arguments, at)?;
                    continue;
                }
                let kind = Kind::Field {
                    object: Box::new(object),
                    name,
                    optional,
                };
                object = Expr::new(kind, at)?;
            } else if self.accept("[") {
                let optional = self.accept("?");
                let index = self.expression()?;
                self.expect("]")?;
                let name = if optional { "_[?_]" } else { "_[_]" };
                object = call(name, vec![object, index], at)?;
            } else if *self.peek() == Token::Symbol("{")
                && let Some(name) = object.qualified_name()
            {
                self.next += 1;
                object = self.object(name.into(), at)?;
            } else {
                return Ok(object);
            }
        }
    }

    fn object(&mut self, name: Arc<str>, at: usize) -> Result<Expr, Problem> {
        let mut fields = Vec::new();
        while !self.accept("}") {
            let optional = self.accept("?");
            let field = self.field_name()?;
            self.expect(":")?;
            fields.push((field, self.expression()?, optional));
            if !self.accept(",") {
                self.expect("}")?;
                break;
            }
        }
        Expr::new(Kind::Object(name, fields), at)
    }

    fn arguments(&mut self, end: &'static str) -> Result<Vec<Expr>, Problem> {
        let mut arguments = Vec::new();
        if self.accept(end) {
            return Ok(arguments);
        }
        loop {
            arguments.push(self.expression()?);
            if !self.accept(",") {
                self.expect(end)?;
                return Ok(arguments);
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, Problem> {
        let at = self.at();
        if self.accept("(") {
            let inner = self.expression()?;
            self.expect(")")?;
            return Ok(inner);
        }
        if self.accept("[") {
            let mut parts = Vec::new();
            while !self.accept("]") {
                let optional = self.accept("?");
                parts.push((self.expression()?, optional));
                if !self.accept(",") {
                    self.expect("]")?;
                    break;
                }
            }
            return Expr::new(Kind::List(parts), at);
        }
        if self.accept("{") {
            let mut parts = Vec::new();
            while !self.accept("}") {
                let optional = self.accept("?");
                let key = self.expression()?;
                self.expect(":")?;
                parts.push((key, self.expression()?, optional));
                if !self.accept(",") {
                    self.expect("}")?;
                    break;
                }
            }
            return Expr::new(Kind::Map(parts), at);
        }
        // Names can say that they are not relative to anything.
        self.accept(".");
        match self.peek().clone() {
            Token::Literal(value) => {
                self.next += 1;
                Expr::new(Kind::Literal(value), at)
            }
            Token::Name(name) => {
                self.next += 1;
                if RESERVED.contains(&&*name) {
                    return Err(syntax(at, format!("reserved identifier: {name}")));
                }
                if !self.accept("(") {
                    return Expr::new(Kind::Name(name), at);
                }
                let mut arguments = self.arguments(")")?;
                if &*name != "has" {
                    return call(&name, arguments, at);
                }
                match (arguments.pop(), arguments.is_empty()) {
                    (
                        Some(Expr {
                            kind:
                                Kind::Field {
                                    object,
                                    name,
                                    optional: false,
                                },
                            ..
                        }),
                        true,
                    ) => Expr::new(Kind::Has { object, name }, at),
                    _ => Err(syntax(at, "invalid argument to has() macro")),
                }
            }
            _ => Err(self.unexpected("an expression")),
        }
    }
}

/// Calls that look like functions, but evaluate their arguments differently.
fn member_call(
    target: Expr,
    name: Arc<str>,
    mut arguments: Vec<Expr>,
    at: usize,
) -> Result<Expr, Problem> {
    let count = arguments.len();
    let variable = |argument: Expr| match argument.kind {
        Kind::Name(name) => Ok(name),
        _ => Err(Problem {
            at: argument.at,
            message: "argument must be a simple name".to_owned(),
        }),
    };
    let is_library = |library: &str| matches!(&target.kind, Kind::Name(own) if &**own == library);
    if &*name == "bind" && count == 3 && is_library("cel") {
        let body = Box::new(arguments.remove(2));
        let value = Box::new(arguments.remove(1));
        let name = variable(arguments.remove(0))?;
        return Expr::new(Kind::Bind { name, value, body }, at);
    }
    if ["optMap", "optFlatMap"].contains(&&*name) && count == 2 {
        let is_flat = &*name == "optFlatMap";
        let body = Box::new(arguments.remove(1));
        let kind = Kind::MapOptional {
            name: variable(arguments.remove(0))?,
            value: Box::new(target),
            body,
            is_flat,
        };
        return Expr::new(kind, at);
    }
    let found = match (&*name, count) {
        ("all", 2 | 3) => Some((LoopKind::All, count == 3, false)),
        ("exists", 2 | 3) => Some((LoopKind::Exists, count == 3, false)),
        ("exists_one" | "existsOne", 2 | 3) => Some((LoopKind::ExistsOne, count == 3, false)),
        ("filter", 2) => Some((LoopKind::Filter, false, false)),
        ("map", 2 | 3) => Some((LoopKind::Map, false, count == 3)),
        ("sortBy", 2) => Some((LoopKind::SortBy, false, false)),
        ("transformList", 3 | 4) => Some((LoopKind::Map, true, count == 4)),
        ("transformMap", 3 | 4) => Some((LoopKind::TransformMap, true, count == 4)),
        ("transformMapEntry", 3 | 4) => Some((LoopKind::TransformEntries, true, count == 4)),
        _ => None,
    };
    let Some((kind, has_two_names, has_filter)) = found else {
        let kind = Kind::Call {
            name,
            target: Some(Box::new(target)),
            arguments,
        };
        return Expr::new(kind, at);
    };
    let mut arguments = arguments.into_iter();
    // The count was checked above.
    let mut next = || {
        arguments
            .next()
            .ok_or_else(|| syntax(at, "missing argument"))
    };
    let first = variable(next()?)?;
    let second = match has_two_names {
        true => Some(variable(next()?)?),
        false => None,
    };
    if second.as_ref() == Some(&first) {
        return Err(syntax(at, "both variables have the same name"));
    }
    let filter = match has_filter {
        true => Some(next()?),
        false => None,
    };
    let body = next()?;
    let parts = Loop {
        kind,
        range: target,
        names: (first, second),
        filter,
        body,
    };
    Expr::new(Kind::Loop(Box::new(parts)), at)
}
