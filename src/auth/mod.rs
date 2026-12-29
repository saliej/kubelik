//! Who sends a request.

pub(crate) mod access;
pub mod tokens;

use serde_json::{Value, json};
use std::sync::Arc;

pub use tokens::Issuer;

pub(crate) const AUTHENTICATED: &str = "system:authenticated";
const UNAUTHENTICATED: &str = "system:unauthenticated";
const SERVICE_ACCOUNTS_GROUP: &str = "system:serviceaccounts";

/// What the cluster uses to prove identities.
#[derive(Clone)]
pub struct Authority {
    /// Clients check the certificate of the API server with it.
    pub ca_certificate: Arc<str>,
    pub tokens: Arc<Issuer>,
    /// The port of the API server.
    pub api_port: u16,
}

/// The user of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) user: String,
    /// Empty if the user has none.
    pub(crate) uid: String,
    pub(crate) groups: Vec<String>,
    /// More information about the credentials, as an object of lists.
    pub(crate) extra: Value,
}

impl Identity {
    pub(crate) fn new(user: String, groups: Vec<String>) -> Self {
        Self {
            user,
            uid: String::new(),
            groups,
            extra: json!({}),
        }
    }

    pub(crate) fn anonymous() -> Self {
        Self::new(
            "system:anonymous".to_owned(),
            vec![UNAUTHENTICATED.to_owned()],
        )
    }

    pub(crate) fn service_account(namespace: &str, name: &str) -> Self {
        let groups = vec![
            SERVICE_ACCOUNTS_GROUP.to_owned(),
            format!("{SERVICE_ACCOUNTS_GROUP}:{namespace}"),
            AUTHENTICATED.to_owned(),
        ];
        Self::new(service_account_user(namespace, name), groups)
    }

    pub(crate) fn is_in(&self, group: &str) -> bool {
        self.groups.iter().any(|name| name == group)
    }

    pub(crate) fn is_anonymous(&self) -> bool {
        !self.is_in(AUTHENTICATED)
    }

    /// The form of `UserInfo` in the API.
    pub(crate) fn to_json(&self) -> Value {
        let mut user = json!({"username": self.user, "groups": self.groups});
        if !self.uid.is_empty() {
            user["uid"] = self.uid.as_str().into();
        }
        if self.extra != json!({}) {
            user["extra"] = self.extra.clone();
        }
        user
    }
}

pub(crate) fn service_account_user(namespace: &str, name: &str) -> String {
    format!("system:serviceaccount:{namespace}:{name}")
}
