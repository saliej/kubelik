//! Credentials for image registries, from the Secrets that a Pod names.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::Value;

use super::cri::v1::AuthConfig;
use super::volumes::Objects;
use crate::api::SECRETS;
use crate::api::configuration::entry;
use crate::api::document::{at, items, text};

/// The names that clients use for the default registry.
const DOCKER_HUB: [&str; 3] = ["docker.io", "index.docker.io", "registry-1.docker.io"];

/// Find the credentials for an image. The most specific ones come first. Also returns the names of
/// Secrets that do not exist.
pub(super) fn find(pod: &Value, objects: &Objects, image: &str) -> (Vec<AuthConfig>, Vec<String>) {
    let image = repository(image);
    let mut found: Vec<(String, AuthConfig)> = Vec::new();
    let mut missing = Vec::new();
    for reference in items(at(pod, &["spec", "imagePullSecrets"])) {
        let name = text(reference, &["name"]);
        let Ok(Some(secret)) = objects.find(&SECRETS, name, &Value::Null) else {
            missing.push(name.to_owned());
            continue;
        };
        for (location, login) in logins(secret) {
            let location = normalize(&location);
            if matches(&location, &image)
                && let Some(login) = parse(&login)
            {
                found.push((location, login));
            }
        }
    }
    found.sort_by_key(|(location, _)| std::cmp::Reverse(location.len()));
    (found.into_iter().map(|(_, login)| login).collect(), missing)
}

/// Read both formats of Docker.
fn logins(secret: &Value) -> Vec<(String, Value)> {
    let read = |key: &str| -> Option<Value> {
        let contents = entry(secret, key)?;
        serde_json::from_slice(&contents).ok()
    };
    let list = match read(".dockerconfigjson") {
        Some(mut config) => config["auths"].take(),
        None => read(".dockercfg").unwrap_or_default(),
    };
    match list {
        Value::Object(list) => list.into_iter().collect(),
        _ => Vec::new(),
    }
}

fn parse(login: &Value) -> Option<AuthConfig> {
    let get = |key: &str| text(login, &[key]).to_owned();
    let mut config = AuthConfig {
        username: get("username"),
        password: get("password"),
        identity_token: get("identitytoken"),
        registry_token: get("registrytoken"),
        ..Default::default()
    };
    let auth = get("auth");
    if config.username.is_empty() && !auth.is_empty() {
        let decoded = STANDARD
            .decode(&auth)
            .or_else(|_| STANDARD_NO_PAD.decode(&auth))
            .ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (username, password) = decoded.split_once(':')?;
        config.username = username.to_owned();
        config.password = password.trim_end_matches('\0').to_owned();
    }
    (config != AuthConfig::default()).then_some(config)
}

/// The full name of an image without its tag and digest.
fn repository(image: &str) -> String {
    let image = image.split('@').next().unwrap_or_default();
    let image = match image.rsplit_once(':') {
        // Otherwise it is the port of the registry.
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => image,
    };
    match image.split_once('/') {
        Some((host, _)) if host.contains(['.', ':']) || host == "localhost" => normalize(image),
        Some(_) => format!("docker.io/{image}"),
        None => format!("docker.io/library/{image}"),
    }
}

/// Remove the parts of a location that do not matter, such as `https://` and `/v1/`.
fn normalize(location: &str) -> String {
    let location = location
        .strip_prefix("https://")
        .or_else(|| location.strip_prefix("http://"))
        .unwrap_or(location)
        .trim_end_matches('/');
    let (host, path) = location.split_once('/').unwrap_or((location, ""));
    let host = if DOCKER_HUB.contains(&host) {
        DOCKER_HUB[0]
    } else {
        host
    };
    match path {
        "" | "v1" | "v2" => host.to_owned(),
        path => format!("{host}/{path}"),
    }
}

/// Whether credentials for a location are meant for an image. A star in the location stands for one
/// part of the host name.
fn matches(location: &str, image: &str) -> bool {
    let split = |name: &str| {
        let (host, path) = name.split_once('/').unwrap_or((name, ""));
        let (host, port) = host.split_once(':').unwrap_or((host, ""));
        [host, port, path].map(str::to_owned)
    };
    let ([host, port, path], [image_host, image_port, image_path]) =
        (split(location), split(image));
    let parts = |host: &str| host.split('.').map(str::to_owned).collect::<Vec<_>>();
    let (host, image_host) = (parts(&host), parts(&image_host));
    let is_same_part = |(pattern, part): (&String, &String)| match pattern.split_once('*') {
        Some((start, end)) => {
            part.len() >= start.len() + end.len() && part.starts_with(start) && part.ends_with(end)
        }
        None => pattern == part,
    };
    let is_inside = |rest: &str| rest.is_empty() || rest.starts_with('/') || path.is_empty();
    host.len() == image_host.len()
        && host.iter().zip(&image_host).all(is_same_part)
        && port == image_port
        && image_path
            .strip_prefix(path.as_str())
            .is_some_and(is_inside)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn locations_select_images() {
        for (location, image) in [
            ("https://index.docker.io/v1/", "nginx"),
            ("docker.io", "user/app:1"),
            ("ghcr.io", "ghcr.io/user/app@sha256:12"),
            ("ghcr.io/user", "ghcr.io/user/app:1"),
            ("*.example.com", "eu.example.com/app"),
            ("localhost:5000", "localhost:5000/app"),
            ("http://localhost:5000/v2/", "localhost:5000/a/b:1"),
        ] {
            assert!(
                matches(&normalize(location), &repository(image)),
                "{location} {image}"
            );
        }
        // Credentials must never go to somebody else.
        for (location, image) in [
            ("ghcr.io", "nginx"),
            ("ghcr.io", "ghcr.io.example.com/app"),
            ("ghcr.io/user", "ghcr.io/username/app"),
            ("*.example.com", "example.com/app"),
            ("*.example.com", "a.b.example.com/app"),
            ("localhost:5000", "localhost:5001/app"),
            ("example.com", "example.com:5000/app"),
        ] {
            assert!(
                !matches(&normalize(location), &repository(image)),
                "{location} {image}"
            );
        }
    }

    #[test]
    fn credentials_are_read_from_secrets() {
        let config = json!({"auths": {
            "ghcr.io": {"auth": STANDARD.encode("me:a:b")},
            "ghcr.io/team": {"username": "team", "password": "c"},
            "other.io": {"auth": "invalid"},
        }});
        let data = STANDARD.encode(config.to_string());
        let secret = json!({"kind": "Secret", "data": {".dockerconfigjson": data}});
        let old = STANDARD.encode(r#"{"old.io": {"username": "old", "password": "d"}}"#);
        let old = json!({"kind": "Secret", "data": {".dockercfg": old}});
        let objects = Objects::from([("Secret", "new", secret), ("Secret", "old", old)]);
        let pod = json!({"spec": {"imagePullSecrets": [
            {"name": "new"}, {"name": "gone"}, {"name": "old"},
        ]}});
        let users = |image: &str| {
            let (logins, missing) = find(&pod, &objects, image);
            assert_eq!(missing, ["gone"]);
            let logins = logins.into_iter();
            logins
                .map(|login| format!("{}:{}", login.username, login.password))
                .collect::<Vec<_>>()
        };
        assert_eq!(users("ghcr.io/team/app:1"), ["team:c", "me:a:b"]);
        assert_eq!(users("ghcr.io/app"), ["me:a:b"]);
        assert_eq!(users("old.io/app"), ["old:d"]);
        assert_eq!(users("other.io/app"), [""; 0]);
        assert_eq!(users("nginx"), [""; 0]);
    }
}
