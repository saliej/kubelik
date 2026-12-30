use std::collections::BTreeMap;

use serde_json::json;

use super::*;

pub(super) fn environment() -> Environment {
    let field = |name: &str, kind| {
        let name = name.to_owned();
        (name.clone().into(), Field { name, kind })
    };
    let object = |name: &str, fields: Vec<_>| {
        Type::Object(Arc::new(Object {
            name: name.to_owned(),
            fields: fields.into_iter().collect::<BTreeMap<_, _>>(),
        }))
    };
    let item = |merge| Item {
        kind: Type::Text(10),
        merge,
    };
    let own = object(
        "object",
        vec![
            field("text", Type::Text(100)),
            field("number", Type::Int),
            field("ratio", Type::Double),
            field("numbers", Type::list(Type::Int, 1000)),
            field("names", Type::list_of(item(Merge::Set), 10)),
            field("time", Type::Timestamp),
            field("wait", Type::Duration),
            field("any", Type::Any(100)),
            field(
                "labels",
                Type::Map(Arc::new(Type::Text(20)), Arc::new(Type::Text(20)), 10),
            ),
        ],
    );
    Environment {
        variables: vec![("self", own), ("any", Type::Any(UNKNOWN))],
        objects: &["Object"],
    }
}

pub(super) fn variables() -> Vec<(&'static str, Value)> {
    let environment = environment();
    let own = json!({
        "text": "Hello, \u{e4}pfel", "number": 3, "ratio": 2, "numbers": [1, 2, 3],
        "names": ["b", "a"], "time": "2026-01-02T03:04:05.5Z", "wait": "1h30m",
        "any": "20%", "labels": {"app": "web", "a/b": "c"},
    });
    let any = json!({"spec": {"replicas": 2, "items": [{"name": "x"}]}, "none": null});
    vec![
        ("self", Value::typed(&own, &environment.variables[0].1)),
        ("any", Value::from_json(&any)),
    ]
}

fn evaluate(source: &str) -> Result<Value, String> {
    let program = Program::compile(source, &environment())?;
    let (result, cost) = program.evaluate(&variables(), CALL_LIMIT);
    let value = result.map_err(|error| error.to_string())?;
    // The estimate does not count the insides of lists that are compared.
    assert!(
        cost <= program.cost.saturating_add(1000),
        "{source}: {cost} instead of at most {}",
        program.cost
    );
    assert!(
        program.kind.fits(&value),
        "{source}: {value:?} is no {}",
        program.kind
    );
    Ok(value)
}

/// Each of these is true.
#[test]
fn expressions_have_results() {
    for source in [
        // Operators.
        "1 + 2 * 3 == 7 && (1 + 2) * 3 == 9",
        "7 / 2 == 3 && 7 % 4 == 3 && -7 / 2 == -3",
        "10 - 3 - 2 == 5",
        "1.5 + 1.5 == 3.0 && 2u + 3u == 5u",
        "'a' + 'b' == 'ab' && b'a' + b'b' == b'ab'",
        "[1] + [2, 3] == [1, 2, 3]",
        "1 < 2 && 2 <= 2 && 'a' < 'b' && 1 < 1.5 && 3u > 2 && !(2 >= 2.5)",
        "!false && !!true && - -1 == 1",
        "true ? 1 == 1 : false",
        "false ? false : true ? true : false",
        "1 in [1, 2] && 'app' in self.labels && !('x' in self.labels)",
        "-9223372036854775808 < 0 && 0x10 == 16 && 1e3 == 1000.0 && .5 == 0.5",
        "9007199254740993 != dyn(double(9007199254740992)) && 1 == dyn(1.0)",
        // One side decides, whatever the other one is.
        "true || 1 / 0 == 1",
        "1 / 0 == 1 || true",
        "!(1 / 0 == 1 && false)",
        // Texts.
        r#"'\x41\u00e4\n' == "A\u00e4\n" && r'\d' == '\\d' && '''a'b''' == "a'b""#,
        "self.text.size() == 12 && size(self.text) == 12 && size('') == 0",
        "self.text.startsWith('Hello') && self.text.endsWith('pfel')",
        "self.text.contains('lo,') && self.text.matches('^H.*l$')",
        "matches('abc', 'b') && 'a1b22'.findAll('[0-9]+') == ['1', '22']",
        "'a1b22'.findAll('[0-9]+', 1) == ['1'] && 'a1'.find('x') == ''",
        "'tacocat'.charAt(3) == 'o' && 'abc'.charAt(3) == ''",
        "'hello mellow'.indexOf('ello') == 1 && 'hello mellow'.indexOf('ello', 2) == 7",
        "'hello mellow'.lastIndexOf('ello') == 7 && 'hello mellow'.lastIndexOf('ello', 6) == 1",
        "'hello'.indexOf('') == 0 && 'hello'.lastIndexOf('') == 5 && 'a'.indexOf('ab') == -1",
        "'a,b,c'.split(',') == ['a', 'b', 'c'] && 'a,b,c'.split(',', 2) == ['a', 'b,c']",
        "'abc'.split('') == ['a', 'b', 'c'] && 'abc'.split('', 2) == ['a', 'bc']",
        "['a', 'b'].join() == 'ab' && ['a', 'b'].join('-') == 'a-b'",
        "'aXbX'.replace('X', '-') == 'a-b-' && 'aXbX'.replace('X', '-', 1) == 'a-bX'",
        "'tacocat'.substring(4) == 'cat' && 'tacocat'.substring(0, 4) == 'taco'",
        "' a '.trim() == 'a' && 'aB'.lowerAscii() == 'ab' && 'aB'.upperAscii() == 'AB'",
        "strings.quote('a\"b') == '\"a\\\\\"b\"'",
        // The table is from the tests of cel-go.
        "'%s is %d, %.2f, %x, %b, %o'.format(['a', 5, 1.5, 255, 5, -11]) \
         == 'a is 5, 1.50, ff, 101, -13'",
        r"'%e %.1e'.format([1052.032911275, 0.0012])
         == '1.052033\u202f\u00d7\u202f10\u2070\u00b3 1.2\u202f\u00d7\u202f10\u207b\u2070\u00b3'",
        r"'%f %f %f'.format(['NaN', '-Infinity', -1234567.5]) == 'NaN -\u221e -1,234,567.500000'",
        "'%.0f %.1f %f'.format([999.0, 1000.0, 0.5]) == '999 1,000.0 0.500000'",
        "'%s %s %%'.format([[1, 'a'], {'k': true}]) == '[1, \"a\"] {\"k\":true} %'",
        r#"'%s'.format([['abc', 3.14, null, [9], timestamp('2023-02-03T23:31:20Z')]])
         == '["abc", 3.140000, null, [9], timestamp("2023-02-03T23:31:20Z")]'"#,
        r#"'%s'.format([{'key1': b'xyz', 'key5': null, 'key2': duration('2h'), 'a': 'b\n\u00e4\x01'}])
         == '{"a":"b\\n\u00e4\\x01", "key1":b"xyz", "key2":duration("7200s"), "key5":null}'"#,
        r#"'%s %s'.format([double('NaN'), [double('-Inf')]]) == 'NaN ["-Inf"]'"#,
        // Conversions.
        "int('5') == 5 && string(5) == '5' && double('1.5') == 1.5 && uint(3) == 3u",
        "int(2.9) == 2 && int(-2.9) == -2 && bool('true')",
        "string(1234567.0) == '1.234567e+06' && string(123456.0) == '123456'",
        "string(1.0) == '1' && string(1e6) == '1e+06' && string(0.00001) == '1e-05'",
        "string(123456.5) == '123456.5' && string(true) == 'true'",
        "type(1) == int && type('a') == string && type(self.time) == google.protobuf.Timestamp",
        "type(self.any) == string && dyn(1) != dyn('a')",
        // Lists and maps.
        "self.numbers[0] == 1 && self.labels['app'] == 'web' && self.labels.app == 'web'",
        "{'a': 1}.a == 1 && {1: 'x'}[1] == 'x' && {'a': 1, 'b': 2} == {'b': 2, 'a': 1}",
        "has(self.text) && has(any.spec.replicas) && !has(any.spec.other)",
        "self.numbers.all(x, x > 0) && self.numbers.exists(x, x == 2)",
        "self.numbers.exists_one(x, x > 2) && !self.numbers.exists_one(x, x > 1)",
        "self.numbers.map(x, x * 2) == [2, 4, 6] && self.numbers.map(x, x > 1, x) == [2, 3]",
        "self.numbers.filter(x, x != 2) == [1, 3] && self.labels.all(k, k.size() < 5)",
        "self.numbers.all(i, v, v == i + 1) && self.labels.exists(k, v, v == 'web')",
        "[1, 2].transformList(i, v, i + v) == [1, 3]",
        "[1, 2].transformMap(i, v, v > 1, v * 2) == {1: 4}",
        "{'a': 'b'}.transformMapEntry(k, v, {v: k}) == {'b': 'a'}",
        "[0, 1].exists(x, 1 / x == 1) && ![0, 1].all(x, 1 / x == 2)",
        "self.numbers.isSorted() && self.numbers.sum() == 6 && [1.5].sum() == 1.5",
        "[3, 1].min() == 1 && [3, 1].max() == 3 && [1, 2, 1].lastIndexOf(1) == 2",
        "[1.5].filter(x, x > 2.0).sum() == 0.0",
        "[1, 2, 3].includes(2) && 'a'.includes('a')",
        "[1, 2, 3].slice(1, 3) == [2, 3] && [[1], [2, 3]].flatten() == [1, 2, 3]",
        "[3, 1, 2].sort() == [1, 2, 3] && [1, 2].reverse() == [2, 1]",
        "[1, 2, 1].distinct() == [1, 2] && lists.range(3) == [0, 1, 2]",
        "['aa', 'b'].sortBy(x, x.size()) == ['b', 'aa']",
        "sets.contains([1, 2], [1]) && sets.equivalent([1, 2], [2, 1, 1])",
        "sets.intersects([1, 2], [2, 3]) && !sets.intersects([1], [])",
        // The order of a set has no meaning.
        "self.names == ['b', 'a'] && self.names + ['a'] == self.names",
        "cel.bind(x, 5, x + x) == 10",
        // Optional values.
        "any.?spec.?other.orValue(5) == 5 && any.spec.?replicas.value() == 2",
        "any.?spec.replicas.hasValue() && !any.?a.b.c.hasValue()",
        "self.numbers[?9].orValue(7) == 7 && self.labels[?'app'].hasValue()",
        "optional.none().or(optional.of(1)).value() == 1",
        "optional.of(2).optMap(x, x * 2).value() == 4",
        "optional.of(2).optFlatMap(x, optional.of(x + 1)).value() == 3",
        "!optional.ofNonZeroValue('').hasValue()",
        "[?optional.none(), 1] == [1] && {?'a': optional.none()} == {}",
        "optional.unwrap([optional.of(1), optional.none()]) == [1]",
        "[1, 2].first().value() == 1 && ![].last().hasValue()",
        // Times.
        "self.time.getFullYear() == 2026 && self.time.getMonth() == 0 && self.time.getDate() == 2",
        "self.time.getDayOfMonth() == 1 && self.time.getDayOfWeek() == 5",
        "self.time.getHours('+02:00') == 5 && self.time.getHours('Europe/Berlin') == 4",
        "self.time.getMilliseconds() == 500 && self.time.getHours('-04:00') == 23",
        "self.wait == duration('90m') && self.wait.getMinutes() == 90",
        "string(duration('1h1.5s')) == '3601.5s' && duration('-1.5h') < duration('0')",
        "string(timestamp('2026-01-02T03:04:05Z') + duration('1h')) == '2026-01-02T04:04:05Z'",
        "timestamp('2026-01-02T00:00:00Z') - timestamp('2026-01-01T00:00:00Z') == duration('24h')",
        // Kubernetes.
        "url('https://example.com/path#frag').getEscapedPath() == '/path'",
        "url('https://example.com/a?a=b&a=c+d&e#frag').getQuery() == {'a': ['b', 'c d'], 'e': ['']}",
        "isURL('https://example.com/path with spaces/') && !isURL('https://example.com#frag')",
        "url('https://example.com/a b/').getEscapedPath() == '/a%20b/'",
        r"url('/\u00e4/(b)').getEscapedPath() == '/%C3%A4/%28b%29' && url('/(b)%2F').getEscapedPath() == '/(b)%2F'",
        "!isURL('http://[::1') && !isURL('http://a:b/') && !isURL('http://a b/') && !isURL('/%zz')",
        "url('https://u:p@[::1]:80/').getHost() == '[::1]:80' && isURL('mailto:a') && !isURL('a/b')",
        "url('https://u:p@[::1]:80/').getHostname() == '::1' && url('//a/b').getHost() == 'a'",
        "!isURL('http://%41.com/') && isURL('http://%C3%A4.com:/') && !isURL('http://::1/')",
        "semver('v01.2', true) == semver('1.2.0') && semver('1.2.00-a', true) == semver('1.2.0-a')",
        "!isSemver('1.2-beta', true) && !isSemver(' 1.2.3', true) && !isSemver('1..2', true)",
        "sign(quantity('-1')) == -1 && quantity('1').sign() == 1",
        "format.dns1123LabelPrefix().validate('-').hasValue()",
        "!format.dns1123LabelPrefix().validate('ab-').hasValue()",
        "quantity('1Ki') == quantity('1024') && quantity('100m').isLessThan(quantity('1'))",
        "quantity('1').add(quantity('500m')).asApproximateFloat() == 1.5",
        "isQuantity('1G') && !isQuantity('1x') && quantity('2k').asInteger() == 2000",
        "quantity('5').sub(2).compareTo(quantity('3')) == 0 && quantity('-1').sign() == -1",
        "semver('1.2.3').isLessThan(semver('1.10.0')) && semver('v1.2', true).minor() == 2",
        "isSemver('1.0.0') && !isSemver('1.0')",
        "ip('10.0.0.1').family() == 4 && isIP('::1') && !isIP('10.0.0')",
        "ip('127.0.0.1').isLoopback() && string(ip('::1')) == '::1' && ip.isCanonical('::1')",
        "cidr('10.0.0.0/8').containsIP('10.1.2.3') && !cidr('10.0.0.0/8').containsIP(ip('11.0.0.1'))",
        "cidr('10.0.0.0/8').containsCIDR('10.1.0.0/16') && cidr('0.0.0.0/0').prefixLength() == 0",
        "string(cidr('10.1.2.3/8').masked()) == '10.0.0.0/8' && cidr('::/0').ip().family() == 6",
        "url('https://example.org:80/a%20b?x=1&x=2').getHost() == 'example.org:80'",
        "url('https://[::1]:80/').getHostname() == '::1' && url('https://a:80').getPort() == '80'",
        "url('https://a/b?x=1&x=2').getQuery() == {'x': ['1', '2']} && !isURL('a b')",
        "!format.dns1123Label().validate('web').hasValue()",
        "format.named('uuid').value().validate('x').value().size() == 1",
        // The value can have any type.
        "type(self.any) == string ? self.any.replace('%', '') == '20' : self.any < 5",
        "any.spec.replicas + 1 == 3 && any.spec.items.all(i, i.name == 'x') && any.none == null",
        "Object{a: 1, ?b: optional.none()}.a == 1",
        "jsonpatch.escapeKey('k8s.io/my~label') == 'k8s.io~1my~0label'",
        "(true ? [] : ['a']) + ['b'] == ['b']",
        "// The rule.\n true",
    ] {
        assert_eq!(evaluate(source), Ok(Value::Bool(true)), "{source}");
    }
}

#[test]
fn evaluations_fail() {
    for (source, expected) in [
        ("1 / 0 == 1", "division by zero"),
        ("9223372036854775807 + 1 == 0", "integer overflow"),
        ("self.numbers[5] == 1", "index out of bounds: 5"),
        ("self.labels['x'] == 'a'", "no such key: x"),
        ("any.a.b == 1", "no such key: a"),
        ("any.spec.replicas + 'a' == 'b'", "no such overload"),
        ("int('a') == 1", "cannot convert the string to int"),
        (
            "optional.none().value() == 1",
            "optional.none() dereference",
        ),
        ("[].filter(x, x > 0).max() == 1", "max called on empty list"),
        ("'abc'.substring(5) == ''", "index out of range: 5"),
        ("{'a': 1, 'a': 2}.a == 1", "already exists"),
        (
            "'%d'.format(['a']) == ''",
            "decimal clause can only be used on integers, was given string",
        ),
        ("self.text.matches('(' + self.text)", "invalid pattern"),
    ] {
        let error = evaluate(source).expect_err(source);
        assert!(error.contains(expected), "{source}: {error}");
    }
}

#[test]
fn expressions_are_checked() {
    for (source, expected) in [
        (
            "self = 42",
            ":1:6: Syntax error: token recognition error at: '= '",
        ),
        ("1 +", "Syntax error: mismatched input '<EOF>'"),
        ("(1", "Syntax error"),
        ("a.b c", "mismatched input 'c' expecting <EOF>"),
        ("'a", "token recognition error"),
        (
            "self.z == 100",
            ":1:5: undefined field 'z'\n | self.z == 100\n | ....^",
        ),
        ("has(self.z)", "undefined field 'z'"),
        (
            "other == 1",
            "undeclared reference to 'other' (in container '')",
        ),
        ("foo(1)", "undeclared reference to 'foo'"),
        (
            "self.number + 'a' == 1",
            "found no matching overload for '_+_' applied to '(int, string)'",
        ),
        ("self.number == 'a'", "'_==_' applied to '(int, string)'"),
        ("self.number.size() == 1", "'size' applied to 'int.()'"),
        ("self.text < 1", "'_<_' applied to '(string, int)'"),
        (
            "self.number && true",
            "expected type 'bool' but found 'int'",
        ),
        ("[1, 'a'] == []", "expected type 'int' but found 'string'"),
        (
            "self.number.all(x, true)",
            "cannot be range of a comprehension",
        ),
        (
            "self.numbers.all(1, true)",
            "argument must be a simple name",
        ),
        (
            "self.numbers.filter(x, x)",
            "expected type 'bool' but found 'int'",
        ),
        ("self.text.matches('(')", "invalid pattern"),
        ("Other{a: 1} == 1", "undeclared reference to 'Other'"),
        ("true ? 1 : 'a'", "'_?_:_' applied to '(bool, int, string)'"),
        (
            "\n  x",
            ":2:3: undeclared reference to 'x' (in container '')\n |   x\n | ..^",
        ),
    ] {
        let error = Program::compile(source, &environment()).expect_err(source);
        assert!(error.contains(expected), "{source}: {error}");
    }
    let deep = format!("{}1{}", "(".repeat(200), ")".repeat(200));
    let long = vec!["1"; 5000].join(" + ");
    for source in [deep, long, "[".repeat(10_000), "-".repeat(10_000)] {
        assert!(Program::compile(&source, &environment()).is_err());
    }
    // Many conditions are usual.
    let conditions = vec!["self.number > 1"; 1000].join(" && ");
    assert_eq!(evaluate(&conditions), Ok(Value::Bool(true)));
}

/// The deepest possible expression fits on the stack of a thread.
#[test]
fn deep_expressions_are_evaluated() {
    let deep = format!("{}1{}", "[".repeat(90), "]".repeat(90));
    assert!(evaluate(&format!("{deep} == {deep}")).is_ok());
    let sum = vec!["1"; 99].join(" + ");
    assert_eq!(evaluate(&sum), Ok(Value::Int(99)));
    let choices = format!("{}true", "false ? false : ".repeat(90));
    assert_eq!(evaluate(&choices), Ok(Value::Bool(true)));
}

#[test]
fn costs_are_limited() {
    let cost = |source: &str| {
        let program = Program::compile(source, &environment());
        program.expect(source).cost
    };
    // These are the numbers of upstream.
    assert_eq!(cost("self.number == 1"), 2);
    assert_eq!(cost("self.numbers.all(x, x == 1)"), 2 + 1 + 1000 * 4);
    assert_eq!(cost("self.text.contains('ab')"), 2 + 10);
    assert_eq!(cost("self.text.matches('^a*$')"), 2 + 11);
    assert!(cost("self == self") < 10);
    assert_eq!(cost("any.a.b.all(x, x == 1)"), u64::MAX);

    for source in [
        "lists.range(100000).all(x, lists.range(100000).all(y, x != -y - 1))",
        "lists.range(1000000000).size() == 1",
        "cel.bind(a, lists.range(9), a.all(b, a.all(c, a.all(d, a.all(e, a.all(f, a.all(g, \
         a.all(h, true))))))))",
        // Texts and lists that double in each step.
        "lists.range(1000).map(x, 'aaaaaaaaaaaaaaaa').join().replace('a', \
         lists.range(1000).map(x, 'aaaaaaaaaaaaaaaa').join()).size() == 1",
    ] {
        let error = evaluate(source).expect_err(source);
        assert_eq!(error, "operation cancelled: actual cost limit exceeded");
    }
    let mut doubled = "x0 == x0".to_owned();
    for index in (0..40).rev() {
        let value = match index {
            0 => "[1]".to_owned(),
            _ => format!("[x{0}, x{0}]", index - 1),
        };
        doubled = doubled.replace("x0 == x0", "x39 == x39");
        doubled = format!("cel.bind(x{index}, {value}, {doubled})");
    }
    let error = evaluate(&doubled).expect_err("too large");
    assert_eq!(error, "operation cancelled: actual cost limit exceeded");
}

#[test]
fn time_follows_the_cost() {
    let environment = Environment {
        variables: vec![("self", Type::Any(UNKNOWN))],
        objects: &[],
    };
    // Each of these did much more than it counted.
    for (value, source) in [
        (
            json!(vec![1; 60_000]),
            "self.all(x, self.exists(y, true)) && self.all(x, x == 1)",
        ),
        (
            json!("a".repeat(1_000_000)),
            "lists.range(9000).all(i, self.charAt(size(self) - 1) == 'a')",
        ),
        (
            json!("\u{e4}".repeat(1_000_000)),
            "lists.range(9000).all(i, self.charAt(size(self) - 1) == 'a')",
        ),
        (
            json!(vec!["a"; 60_000]),
            "lists.range(60000).all(i, size(self) > 0 && self[0] == 'a')",
        ),
        (
            json!(format!(
                "/?{}",
                (0..200_000).map(|n| format!("{n}&")).collect::<String>()
            )),
            "url(self).getQuery().size() > 0",
        ),
    ] {
        let value = Value::from_json(&value);
        let program = Program::compile(source, &environment).expect(source);
        let start = std::time::Instant::now();
        let _ = program.evaluate(&[("self", value)], CALL_LIMIT);
        let time = start.elapsed();
        assert!(
            time < std::time::Duration::from_secs(10),
            "{source}: {time:?}"
        );
    }
}
