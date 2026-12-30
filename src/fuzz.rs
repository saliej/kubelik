//! Random input for tests of everything that reads what somebody else wrote.
//!
//! The input is the same in each run. `KUBELIK_FUZZ_ROUNDS` multiplies the number of rounds, and
//! `KUBELIK_FUZZ_SEED` starts with another one, for example to repeat the round that failed.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use serde_json::{Map, Value, json};

/// Values at the limits of numbers.
const NUMBERS: [i64; 12] = [
    0,
    1,
    -1,
    2,
    7,
    65_535,
    65_536,
    2_147_483_647,
    -2_147_483_648,
    4_294_967_296,
    i64::MAX,
    i64::MIN,
];
/// Texts that are special somewhere.
const TEXTS: [&str; 34] = [
    "",
    "a",
    "web",
    "default",
    "*",
    "a.b/c",
    "a=b",
    "-1",
    "0",
    "100%",
    "101%",
    "10Mi",
    "1e30",
    "0.0000000001",
    "9223372036854775807",
    "99999999999999999999999",
    "NaN",
    "*/5 * * * *",
    "0 0 31 2 *",
    "2026-02-30T00:00:00Z",
    "9999-12-31T23:59:59.999999999Z",
    "-292277022399-01-01T00:00:00Z",
    "1h",
    "10.43.0.0/16",
    "::ffff:1.2.3.4",
    "fd00::/8",
    "$(A)$$(B)",
    "/../../etc",
    "~1~0",
    "{.a[?(@.b=='c')]}",
    "\u{0}",
    "\u{e4}\u{1f600}",
    "\"'\\",
    "TCP",
];

/// A small generator (xorshift), so that rounds can be repeated.
pub(crate) struct Random(u64);

impl Random {
    pub(crate) fn new(seed: u64) -> Self {
        // Zero would stay zero.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11
    }

    pub(crate) fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next()).unwrap_or(0) % limit.max(1)
    }

    /// True once in `count` calls, on average.
    pub(crate) fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }

    pub(crate) fn pick<'a, T>(&mut self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }

    pub(crate) fn number(&mut self) -> i64 {
        match self.below(3) {
            0 => *self.pick(&NUMBERS),
            _ => i64::try_from(self.below(10)).unwrap_or(0),
        }
    }

    pub(crate) fn text(&mut self) -> String {
        let text = *self.pick(&TEXTS);
        match self.below(8) {
            0 => text.repeat(self.below(300)),
            1 => self.damage(text),
            _ => text.to_owned(),
        }
    }

    pub(crate) fn value(&mut self, depth: usize) -> Value {
        match self.below(if depth == 0 { 5 } else { 7 }) {
            0 => Value::Null,
            1 => self.one_in(2).into(),
            2 => self.number().into(),
            3 => json!(1.5e10),
            4 => self.text().into(),
            5 => (0..self.below(3)).map(|_| self.value(depth - 1)).collect(),
            _ => {
                let fields = (0..self.below(3)).map(|_| (self.text(), self.value(depth - 1)));
                Value::Object(fields.collect::<Map<_, _>>())
            }
        }
    }

    /// Change a few characters of a text.
    pub(crate) fn damage(&mut self, text: &str) -> String {
        let mut letters: Vec<char> = text.chars().collect();
        for _ in 0..=self.below(4) {
            let at = self.below(letters.len() + 1);
            match self.below(4) {
                0 if at < letters.len() => {
                    letters.remove(at);
                }
                1 => {
                    let other = *self.pick(&['(', ')', '[', '{', '"', '\'', '.', '0', '\u{e4}']);
                    letters.insert(at, other);
                }
                2 => {
                    // Repeat a part.
                    let end = (at + self.below(8)).min(letters.len());
                    let part = letters[at..end].to_vec();
                    letters.splice(at..at, part);
                }
                _ => {
                    let part = self.pick(&TEXTS).chars();
                    letters.splice(at..at, part);
                }
            }
        }
        letters.into_iter().collect()
    }

    /// Change bytes, or cut some off.
    pub(crate) fn damage_bytes(&mut self, bytes: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            let at = self.below(bytes.len());
            match self.below(3) {
                0 => bytes.truncate(at),
                1 if !bytes.is_empty() => bytes[at] = self.next().to_le_bytes()[0],
                _ if !bytes.is_empty() => bytes[at] ^= 1 << self.below(8),
                _ => {}
            }
        }
    }

    /// Change a few values inside of a document.
    pub(crate) fn change(&mut self, document: &mut Value) {
        for _ in 0..=self.below(3) {
            self.change_one(document);
        }
    }

    fn change_one(&mut self, target: &mut Value) {
        let is_here = self.one_in(6);
        match target {
            Value::Object(fields) if !fields.is_empty() => {
                let at = self.below(fields.len());
                if !is_here {
                    let value = fields.values_mut().nth(at).expect("field");
                    return self.change_one(value);
                }
                if self.one_in(2) {
                    let key = fields.keys().nth(at).expect("field").clone();
                    let value = fields.remove(&key);
                    if self.one_in(2) {
                        fields.insert(self.text(), value.unwrap_or_default());
                    }
                    return;
                }
            }
            Value::Array(entries) if !entries.is_empty() => {
                let at = self.below(entries.len());
                if !is_here {
                    return self.change_one(&mut entries[at]);
                }
                if self.one_in(2) {
                    let entry = entries[at].clone();
                    entries.push(entry);
                    return;
                }
            }
            _ => {}
        }
        *target = self.value(2);
    }
}

/// Run a test many times with other input.
pub(crate) fn repeat(rounds: u64, test: impl Fn(&mut Random)) {
    let read = |name: &str| std::env::var(name).ok().and_then(|text| text.parse().ok());
    let factor: u64 = read("KUBELIK_FUZZ_ROUNDS").unwrap_or(1);
    let first: u64 = read("KUBELIK_FUZZ_SEED").unwrap_or(0);
    for seed in first..first + rounds * factor {
        let result = catch_unwind(AssertUnwindSafe(|| test(&mut Random::new(seed))));
        if let Err(panic) = result {
            eprintln!("this was the round with KUBELIK_FUZZ_SEED={seed}");
            resume_unwind(panic);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::config::{ConfigOverrides, resolve_config};
    use crate::datastore::{ResourceKey, Store};
    use crate::yaml;

    #[test]
    fn configurations_are_refused_or_complete() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let path = directory.path().join("config.json");
        let overrides = ConfigOverrides {
            config_path: Some(path.clone()),
            ..ConfigOverrides::default()
        };
        let environment = BTreeMap::from([("HOME".to_owned(), "/home/a".to_owned())]);
        let example = include_str!("../config.example.json");
        let document: Value = serde_json::from_str(example).expect("example");
        repeat(2000, |random| {
            let mut document = document.clone();
            random.change(&mut document);
            let mut text = document.to_string();
            if random.one_in(4) {
                text = random.damage(&text);
            }
            fs::write(&path, text).expect("write");
            let Ok(resolved) = resolve_config(&overrides, &environment) else {
                return;
            };
            // What `kbk config show` prints has the same meaning.
            let shown = serde_json::to_string(&resolved.effective).expect("JSON");
            fs::write(&path, &shown).expect("write");
            let again = resolve_config(&overrides, &environment).expect("round trip");
            assert_eq!(
                serde_json::to_string(&again.effective).expect("JSON"),
                shown
            );
        });
    }

    #[test]
    fn yaml_never_panics() {
        let text = "a: [1, {b: 'c'}]\nd: &x |\n  text\ne: *x\n---\n- !!str 1\n? k\n: v\n";
        repeat(5000, |random| {
            let _ = yaml::parse(&random.damage(text));
        });
    }

    #[test]
    fn damaged_datastores_are_found_or_consistent() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let source = directory.path().join("source.db");
        let value = |number: usize| json!({"number": number, "text": "a".repeat(700)});
        let key = |number: usize| ResourceKey::new("", "configmaps", "a", &format!("map-{number}"));
        let store = Store::open(&source).expect("open");
        for number in 0..60 {
            store.create(&key(number), value(number)).expect("create");
        }
        let copy = directory.path().join("copy.db");
        store.snapshot(&copy).expect("snapshot");
        let log_of = |path: &std::path::Path| {
            let mut name = path.as_os_str().to_owned();
            name.push("-wal");
            std::path::PathBuf::from(name)
        };
        // While the store is open, the log has the changes.
        let parts = [
            fs::read(&source).expect("read"),
            fs::read(log_of(&source)).expect("read"),
        ];
        let whole = fs::read(&copy).expect("read");
        repeat(300, |random| {
            let path = tempfile::tempdir_in(directory.path()).expect("directory");
            let path = path.path().join("kubelik.db");
            if random.one_in(2) {
                // Only the last writes can be missing after a power failure.
                let mut log = parts[1].clone();
                let start = log.len() / 2;
                let mut end = log.split_off(start);
                random.damage_bytes(&mut end);
                log.append(&mut end);
                fs::write(&path, &parts[0]).expect("write");
                fs::write(log_of(&path), log).expect("write");
                let store = Store::open(&path).expect("the log can end anywhere");
                let present = (0..60).map(|number| store.get(&key(number)).expect("get"));
                let present: Vec<_> = present.collect();
                let count = present.iter().flatten().count();
                assert!(present[..count].iter().all(Option::is_some));
                for (number, object) in present.iter().flatten().enumerate() {
                    assert_eq!(object.value, value(number));
                }
                return;
            }
            let mut content = whole.clone();
            random.damage_bytes(&mut content);
            fs::write(&path, content).expect("write");
            let Ok(store) = Store::open(&path) else {
                return;
            };
            for number in 0..60 {
                let _ = store.get(&key(number));
            }
            let _ = store.create(&key(100), value(100));
        });
    }
}
