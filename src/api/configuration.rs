//! ConfigMaps and Secrets.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::Value;

use super::document::{at, object_mut, set_default, text};
use super::error::Cause;

/// The largest size of all values together, as in upstream Kubernetes.
const MAX_SIZE: usize = 1024 * 1024;
const KEY_RULE: &str = "must consist of at most 253 alphanumeric characters, '-', '_' or '.', and \
                        must not be '.' or start with '..'";
/// The type of Secrets that get a token.
pub(crate) const SECRET_TOKEN: &str = "kubernetes.io/service-account-token";
/// The annotation that names the ServiceAccount of such a Secret.
pub(crate) const SECRET_TOKEN_ACCOUNT: &str = "kubernetes.io/service-account.name";

/// Whether `key` can name an entry. Keys become file names in volumes.
pub(super) fn is_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 253
        && key != "."
        && !key.starts_with("..")
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

pub(super) fn check_key(key: &Value, field: String, causes: &mut Vec<Cause>) {
    match key.as_str().unwrap_or_default() {
        "" => causes.push(Cause::required(field, "")),
        text if !is_key(text) => causes.push(Cause::invalid(field, key, KEY_RULE)),
        _ => {}
    }
}

/// The value of an entry in a ConfigMap or Secret.
pub(crate) fn entry(object: &Value, key: &str) -> Option<Vec<u8>> {
    let decode = |list: &str| BASE64.decode(object[list][key].as_str()?).ok();
    if object["kind"] == "Secret" {
        return decode("data");
    }
    match object["data"][key].as_str() {
        Some(text) => Some(text.as_bytes().to_vec()),
        None => decode("binaryData"),
    }
}

/// All entries of a ConfigMap or Secret.
pub(crate) fn entries(object: &Value) -> BTreeMap<&str, Vec<u8>> {
    ["data", "binaryData"]
        .into_iter()
        .filter_map(|list| object[list].as_object())
        .flat_map(|list| list.keys())
        .filter_map(|key| Some((key.as_str(), entry(object, key)?)))
        .collect()
}

pub(super) fn count(object: &Value) -> usize {
    ["data", "binaryData"]
        .iter()
        .filter_map(|list| object[list].as_object())
        .map(serde_json::Map::len)
        .sum()
}

pub(super) fn set_secret_defaults(secret: &mut Value) {
    set_default(secret, "type", "Opaque");
    // Clients can write plain text here, but it is never returned.
    let plain = secret
        .as_object_mut()
        .and_then(|fields| fields.remove("stringData"));
    let plain = plain.as_ref().and_then(Value::as_object);
    if let Some(plain) = plain.filter(|plain| !plain.is_empty())
        && let Some(data) = object_mut(secret, "data")
    {
        for (key, value) in plain {
            let value = value.as_str().unwrap_or_default();
            data.insert(key.clone(), BASE64.encode(value).into());
        }
    }
}

pub(super) fn validate(object: &Value, causes: &mut Vec<Cause>) {
    for list in ["data", "binaryData"] {
        for key in object[list]
            .as_object()
            .into_iter()
            .flat_map(|list| list.keys())
        {
            let field = format!("{list}[{key}]");
            if !is_key(key) {
                let key = Value::from(key.as_str());
                causes.push(Cause::invalid(field, &key, KEY_RULE));
            } else if list == "binaryData" && !object["data"][key].is_null() {
                causes.push(Cause::duplicate(field, key));
            }
        }
    }
    let size: usize = entries(object).values().map(Vec::len).sum();
    if size > MAX_SIZE {
        causes.push(Cause {
            field: "data".to_owned(),
            reason: "FieldValueTooLong",
            message: format!("Too long: must have at most {MAX_SIZE} bytes"),
        });
    }
}

/// The rules for ConfigMaps, and those for the special types.
pub(super) fn validate_secret(secret: &Value, causes: &mut Vec<Cause>) {
    validate(secret, causes);
    let mut require = |key: &str| {
        if secret["data"][key].is_null() {
            causes.push(Cause::required(format!("data[{key}]"), ""));
        }
    };
    let config = match text(secret, &["type"]) {
        "kubernetes.io/tls" => {
            require("tls.crt");
            require("tls.key");
            return;
        }
        "kubernetes.io/ssh-auth" => return require("ssh-privatekey"),
        "kubernetes.io/basic-auth" => {
            if secret["data"]["password"].is_null() {
                require("username");
            }
            return;
        }
        SECRET_TOKEN => {
            let name = SECRET_TOKEN_ACCOUNT;
            if text(secret, &["metadata", "annotations", name]).is_empty() {
                let field = format!("metadata.annotations[{name}]");
                causes.push(Cause::required(field, ""));
            }
            return;
        }
        "kubernetes.io/dockerconfigjson" => ".dockerconfigjson",
        "kubernetes.io/dockercfg" => ".dockercfg",
        _ => return,
    };
    require(config);
    // The value itself must not appear in the message.
    if let Some(contents) = entry(secret, config)
        && serde_json::from_slice::<Value>(&contents).is_err()
    {
        let field = format!("data[{config}]");
        let hidden = Value::from("<secret contents redacted>");
        causes.push(Cause::invalid(field, &hidden, "must be valid JSON"));
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["type"] != old["type"] {
        causes.push(Cause::invalid("type", &new["type"], "field is immutable"));
    }
    if old["immutable"] != true {
        return;
    }
    let detail = "field is immutable when `immutable` is set";
    if new["immutable"] != true {
        causes.push(Cause::forbidden("immutable", detail));
    }
    for list in ["data", "binaryData"] {
        if at(new, &[list]) != at(old, &[list]) {
            causes.push(Cause::forbidden(list, detail));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn keys_are_safe_file_names() {
        for key in ["a", "app.conf", ".hidden", "A_b-c", "a..b"] {
            assert!(is_key(key), "{key}");
        }
        for key in ["", ".", "..", "..data", "a/b", "a b", &"a".repeat(254)] {
            assert!(!is_key(key), "{key}");
        }
    }

    #[test]
    fn entries_are_decoded() {
        let map = json!({
            "kind": "ConfigMap", "data": {"a": "eA=="}, "binaryData": {"b": "eA=="},
        });
        let all = entries(&map);
        assert_eq!(all["a"], b"eA==");
        assert_eq!(all["b"], b"x");
        let secret = json!({"kind": "Secret", "data": {"a": "eA=="}});
        assert_eq!(entry(&secret, "a"), Some(b"x".to_vec()));
        assert_eq!(entry(&secret, "b"), None);
    }
}
