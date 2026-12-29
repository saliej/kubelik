//! Finds fields that occur more than once in an object. Usually, the last one silently wins.

use std::collections::HashSet;
use std::fmt::{self, Write};

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Nobody reads more, and answers must not become huge.
const MAX_FOUND: usize = 100;
const MAX_PATH: usize = 200;

/// The paths of the fields that occur more than once. Empty if the text is not valid.
pub(super) fn duplicates(text: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut path = String::new();
    let search = Search {
        path: &mut path,
        found: &mut found,
    };
    let result = search.deserialize(&mut serde_json::Deserializer::from_slice(text));
    if result.is_err() {
        found.clear();
    }
    found
}

struct Search<'a> {
    path: &'a mut String,
    found: &'a mut Vec<String>,
}

impl Search<'_> {
    /// Search a part, which is at the present path.
    fn part(&mut self) -> Search<'_> {
        Search {
            path: self.path,
            found: self.found,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Search<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Search<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        let length = self.path.len();
        let mut keys = HashSet::new();
        let mut reported = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if length > 0 {
                self.path.push('.');
            }
            self.path.push_str(&key);
            if !keys.contains(&key) {
                keys.insert(key);
                map.next_value_seed(self.part())?;
            } else {
                map.next_value::<IgnoredAny>()?;
                if self.found.len() < MAX_FOUND && reported.insert(key) {
                    self.found.push(self.path.chars().take(MAX_PATH).collect());
                }
            }
            self.path.truncate(length);
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut list: A) -> Result<(), A::Error> {
        let length = self.path.len();
        for index in 0.. {
            // Writing to a text cannot fail.
            let _ = write!(self.path, "[{index}]");
            let is_end = list.next_element_seed(self.part())?.is_none();
            self.path.truncate(length);
            if is_end {
                break;
            }
        }
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_are_found_at_any_depth() {
        let text = br#"{
            "a": 1, "b": {"c": null, "c": true, "c": 2},
            "d": [{"e": "x"}, {"e": -1, "f": 1.5, "e": []}], "a": {"g": 1, "g": 2}
        }"#;
        assert_eq!(duplicates(text), ["b.c", "d[1].e", "a"]);
        assert!(duplicates(br#"{"a": {"b": 1}, "b": {"a": 1}}"#).is_empty());
        assert!(duplicates(br#"{"a": 1, "a": 2"#).is_empty());
    }

    #[test]
    fn many_duplicates_do_not_take_long() {
        let one: Vec<_> = (0..100_000).map(|key| format!("\"{key}\":1")).collect();
        let text = format!("{{{0},{0}}}", one.join(","));
        let start = std::time::Instant::now();
        assert_eq!(duplicates(text.as_bytes()).len(), MAX_FOUND);
        let several: Vec<_> = (0..99).map(|key| format!("\"{key}\":1")).collect();
        let last = ",\"98\":1".repeat(100_000);
        let (long, several) = ("a".repeat(1_000_000), several.join(","));
        let text = format!("{{\"{long}\":{{{several},{several}{last}}}}}");
        let found = duplicates(text.as_bytes());
        assert_eq!(found.len(), 99);
        assert!(found.iter().all(|path| path.len() <= MAX_PATH));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }
}
