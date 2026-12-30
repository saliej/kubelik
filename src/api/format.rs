//! Formats of texts in schemas, such as `date-time`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use regex::Regex;

use super::document::parse_timestamp;
use super::validation::{is_dns_label, is_dns_subdomain};

/// Formats that are easier to describe than to parse.
static PATTERNS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    let uuid = |version: &str, variant: &str| {
        format!(
            "^(?i)[0-9a-f]{{8}}-?[0-9a-f]{{4}}-?{version}[0-9a-f]{{3}}-?{variant}[0-9a-f]{{3}}-?\
             [0-9a-f]{{12}}$"
        )
    };
    let patterns = [
        ("uuid", uuid("[0-9a-f]", "[0-9a-f]")),
        ("uuid3", uuid("3", "[0-9a-f]")),
        ("uuid4", uuid("4", "[89ab]")),
        ("uuid5", uuid("5", "[89ab]")),
        ("bsonobjectid", "^[0-9a-fA-F]{24}$".to_owned()),
        ("hexcolor", "^#?([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$".to_owned()),
        ("ssn", "^[0-9]{3}[- ]?[0-9]{2}[- ]?[0-9]{4}$".to_owned()),
        (
            "mac",
            "^(?i)([0-9a-f]{2}([:-][0-9a-f]{2}){5}|([0-9a-f]{2}[:-]){7}[0-9a-f]{2}|\
             [0-9a-f]{4}([.][0-9a-f]{4}){2,3})$"
                .to_owned(),
        ),
        ("email", "^[^@\\s<>]+@[^@\\s<>]+$".to_owned()),
        (
            "hostname",
            "^(?i)([a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)([.][a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*[.]?$"
                .to_owned(),
        ),
        // What Go accepts, or the names of units in Scala.
        (
            "duration",
            "^([-+]?(0|([0-9]+([.][0-9]*)?|[.][0-9]+)(ns|us|\u{b5}s|\u{3bc}s|ms|s|m|h))+|\
             [0-9]+([.][0-9]+)? *(ns|nanos?|us|micros?|ms|millis?|s|secs?|seconds?|m|mins?|\
             minutes?|h|hrs?|hours?|d|days?|w|wks?|weeks?))$"
                .to_owned(),
        ),
    ];
    let patterns = patterns.into_iter();
    patterns
        .filter_map(|(name, pattern)| Some((name, Regex::new(&pattern).ok()?)))
        .collect()
});

/// Whether a text has a format. Unknown formats do not mean anything, as in upstream.
pub(crate) fn is_valid(format: &str, text: &str) -> bool {
    if let Some((_, pattern)) = PATTERNS.iter().find(|(name, _)| *name == format) {
        return pattern.is_match(text);
    }
    match format {
        "date-time" | "datetime" => parse_timestamp(text).is_some(),
        "date" => parse_timestamp(&format!("{text}T00:00:00Z")).is_some(),
        "ipv4" => text.parse::<Ipv4Addr>().is_ok(),
        "ipv6" => text.parse::<Ipv6Addr>().is_ok(),
        "cidr" => text.split_once('/').is_some_and(|(address, length)| {
            let most = match address.parse() {
                Ok(IpAddr::V4(_)) => 32,
                Ok(IpAddr::V6(_)) => 128,
                Err(_) => return false,
            };
            length.parse::<u8>().is_ok_and(|length| length <= most)
        }),
        "byte" => BASE64_STANDARD.decode(text).is_ok(),
        "uri" => is_uri(text),
        "k8s-short-name" => is_dns_label(text),
        "k8s-long-name" => is_dns_subdomain(text),
        _ => true,
    }
}

/// An absolute URI, or an absolute path.
fn is_uri(text: &str) -> bool {
    let is_plain = !text
        .chars()
        .any(|character| character.is_ascii_control() || character == ' ');
    let has_scheme = text.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|first: char| first.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|other| other.is_ascii_alphanumeric() || "+-.".contains(other))
    });
    is_plain && (has_scheme || text.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_recognized() {
        assert_eq!(PATTERNS.len(), 11, "all patterns are valid");
        for (format, valid, invalid) in [
            ("date-time", "2026-01-02T03:04:05Z", "2026-01-02"),
            ("date", "2026-01-02", "2026-13-02"),
            ("ipv4", "10.0.0.1", "10.0.0"),
            ("ipv6", "::1", "10.0.0.1"),
            ("cidr", "10.0.0.0/8", "10.0.0.0/33"),
            ("byte", "YQ==", "a"),
            ("uri", "https://example.org/a", "example.org"),
            ("uuid", "0b7a1f3e-0000-4000-8000-000000000000", "0b7a"),
            ("mac", "00:11:22:33:44:55", "00:11"),
            ("hostname", "a.example.org", "-a"),
            ("email", "a@example.org", "a"),
            ("duration", "1h30m", "1 year"),
        ] {
            assert!(is_valid(format, valid), "{format}");
            assert!(!is_valid(format, invalid), "{format}");
        }
        assert!(is_valid("something", "x"));
    }
}
