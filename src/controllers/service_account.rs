//! Prepares namespaces for ServiceAccounts, and issues the tokens in Secrets.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::{Pass, namespace, scope_of, uid};
use crate::api::configuration::{SECRET_TOKEN, SECRET_TOKEN_ACCOUNT, entry};
use crate::api::document::{at, is_deleting, name, text};
use crate::api::service_account::{CA_MAP, DEFAULT};
use crate::api::{
    ApiError, CONFIG_MAPS, DeleteOptions, FieldValidation, NAMESPACES, Part, Resource, SECRETS,
    SERVICE_ACCOUNTS, Scope,
};
use crate::auth::Authority;
use crate::auth::tokens::Grant;

const ACCOUNT_UID: &str = "kubernetes.io/service-account.uid";

pub(super) fn reconcile(pass: &mut Pass, authority: &Authority) -> Result<(), ApiError> {
    let namespaces = pass.list(&NAMESPACES)?;
    for object in namespaces.iter().filter(|object| !is_deleting(object)) {
        let result = prepare(pass, name(object), &authority.ca_certificate);
        pass.check(object, result);
    }
    let secrets = pass.list(&SECRETS)?;
    let is_token = |secret: &&Value| secret["type"] == SECRET_TOKEN && !is_deleting(secret);
    for secret in secrets.iter().filter(is_token) {
        let result = fill(pass, secret, authority);
        pass.check(secret, result);
    }
    Ok(())
}

/// Read an object. `None` if it does not exist.
fn find(
    pass: &Pass,
    resource: &'static Resource,
    namespace: &str,
    name: &str,
) -> Result<Option<Value>, ApiError> {
    let scope = Scope {
        resource,
        namespace: Some(namespace.to_owned()),
    };
    match pass.registry.get(&scope, name) {
        Ok(object) => Ok(Some(object)),
        Err(error) if error.code == 404 => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every namespace has a default ServiceAccount and the certificate authority.
fn prepare(pass: &Pass, namespace: &str, ca_certificate: &str) -> Result<(), ApiError> {
    let create = |resource: &'static Resource, document: Value| {
        let scope = Scope {
            resource,
            namespace: Some(namespace.to_owned()),
        };
        match pass
            .registry
            .create(&scope, document, FieldValidation::Ignore)
        {
            Err(error) if error.reason != "AlreadyExists" => Err(error),
            _ => Ok(()),
        }
    };
    if find(pass, &SERVICE_ACCOUNTS, namespace, DEFAULT)?.is_none() {
        create(&SERVICE_ACCOUNTS, json!({"metadata": {"name": DEFAULT}}))?;
    }
    let data = json!({"ca.crt": ca_certificate});
    match find(pass, &CONFIG_MAPS, namespace, CA_MAP)? {
        None => create(
            &CONFIG_MAPS,
            json!({"metadata": {"name": CA_MAP}, "data": data}),
        ),
        Some(map) if map["data"]["ca.crt"] != data["ca.crt"] => pass
            .patch(&CONFIG_MAPS, &map, Part::Main, json!({"data": data}))
            .map(|_| ()),
        Some(_) => Ok(()),
    }
}

/// Write a token to a Secret that asks for one, or delete the Secret after its ServiceAccount.
fn fill(pass: &Pass, secret: &Value, authority: &Authority) -> Result<(), ApiError> {
    let annotation = |key: &str| text(secret, &["metadata", "annotations", key]);
    let known = annotation(ACCOUNT_UID);
    let account = annotation(SECRET_TOKEN_ACCOUNT);
    let account = find(pass, &SERVICE_ACCOUNTS, namespace(secret), account)?;
    let is_same = |account: &Value| known.is_empty() || known == uid(account);
    let Some(account) = account.filter(is_same) else {
        if known.is_empty() {
            // The ServiceAccount can follow.
            return Ok(());
        }
        let options = DeleteOptions {
            uid: Some(uid(secret).to_owned()),
            ..DeleteOptions::default()
        };
        let scope = scope_of(&SECRETS, secret);
        pass.registry.delete(&scope, name(secret), &options)?;
        return Ok(());
    };
    let grant = Grant {
        account: &account,
        bound: Some(secret),
        node: None,
        audiences: Vec::new(),
        lifetime: None,
    };
    let token = entry(secret, "token").and_then(|token| String::from_utf8(token).ok());
    let is_valid = |token: &String| authority.tokens.is_fresh(token, &grant, pass.now);
    let token = match token.filter(is_valid) {
        Some(token) => token,
        None => authority.tokens.issue(&grant, pass.now)?,
    };
    let patch = json!({
        "metadata": {"annotations": {ACCOUNT_UID: at(&account, &["metadata", "uid"])}},
        "data": {
            "token": STANDARD.encode(token),
            "ca.crt": STANDARD.encode(&*authority.ca_certificate),
            "namespace": STANDARD.encode(namespace(secret)),
        },
    });
    pass.patch(&SECRETS, secret, Part::Main, patch).map(|_| ())
}
