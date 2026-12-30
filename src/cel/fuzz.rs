//! Random expressions.

use std::time::{Duration, Instant};

use super::tests::{environment, variables};
use super::*;
use crate::fuzz::repeat;

const SAMPLES: [&str; 20] = [
    "self.text.startsWith('Hello') && self.number > 2",
    "self.numbers.all(x, x > 0) || self.numbers.exists_one(x, x == 2)",
    "self.numbers.map(x, x * 2).filter(y, y > 2).sum() == 10",
    "has(self.text) ? self.text.size() : -1",
    "any.spec.items.exists(i, i.name == 'x')",
    "self.time + duration('1h') > timestamp('2026-01-01T00:00:00Z')",
    "self.time.getFullYear('Africa/Johannesburg') == 2026",
    "self.names.isSorted() || self.names.indexOf('a') == 1",
    "'a,b,c'.split(',', 2).join('-').replace('a', 'b').substring(1, 2)",
    "'x: %s %d %.2f %x'.format(['a', 1, 2.5, 255])",
    "quantity('10Mi').isGreaterThan(quantity('1M'))",
    "url('https://example.org/a?b=c').getHost()",
    "ip('10.0.0.1').family() == 4 && cidr('10.0.0.0/8').containsIP('10.1.1.1')",
    "self.labels.transformMap(k, v, k + v).size() == {'a': 1, 'b': [1u, 2.0]}.size()",
    "cel.bind(x, self.text.find('[a-z]+'), x + x)",
    "self.?other.orValue('none') == 'none'",
    "optional.of(1).optMap(x, x + 1).hasValue()",
    "[1, 2, 3].slice(0, 2).sortBy(x, -x)[0] / 0 == 1 % 0",
    "b'abc' == bytes('abc') && r'\\d' != \"\\u00e4\\n\"",
    "type(1) == int && 9223372036854775807 + 1 > 0 && semver('1.2.3').major() == 1",
];

#[test]
fn random_expressions_end_soon() {
    let (environment, variables) = (environment(), variables());
    repeat(6000, |random| {
        let mut source = (*random.pick(&SAMPLES)).to_owned();
        if random.one_in(3) {
            source = format!("({source}) == ({})", random.pick(&SAMPLES));
        }
        if !random.one_in(8) {
            source = random.damage(&source);
        }
        let start = Instant::now();
        if let Ok(program) = Program::compile(&source, &environment) {
            let _ = program.evaluate(&variables, CALL_LIMIT);
        }
        let time = start.elapsed();
        assert!(time < Duration::from_secs(5), "{time:?} for {source}");
    });
}

#[test]
fn deep_expressions_do_not_need_a_deep_stack() {
    for (start, end) in [
        ("(", ")"),
        ("[", "]"),
        ("!", ""),
        ("-", ""),
        ("1 + (", ")"),
        ("size([", "])"),
        ("true ? 1 : ", ""),
        ("", ".a"),
        ("", " + 1"),
    ] {
        let source = format!("{}1{}", start.repeat(100_000), end.repeat(100_000));
        if let Ok(program) = Program::compile(&source, &environment()) {
            let _ = program.evaluate(&variables(), CALL_LIMIT);
        }
    }
}
