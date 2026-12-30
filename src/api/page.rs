//! Lists in several parts.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::ApiError;
use super::document::{name, text};
use crate::datastore::{Revision, StoreError};

/// Which part of a list a client wants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    /// How many objects there may be. `None` if there is no limit.
    pub(super) limit: Option<usize>,
    /// The state of the list. `None` means the current one.
    pub(super) revision: Option<Revision>,
    /// The state must not be older than this one.
    pub(super) oldest: Option<Revision>,
    /// The namespace and the name of the last object of the part before this one.
    pub(super) after: Option<(String, String)>,
}

/// A list, or a part of it.
#[derive(Debug)]
pub struct Listed {
    pub items: Vec<Value>,
    pub revision: Revision,
    /// What asks for the next part, if there is one.
    pub next: Option<String>,
    /// How many objects the next parts have. Unknown if the list has a filter, as in upstream.
    pub remaining: Option<usize>,
}

impl Page {
    /// `token` comes from the part before. `revision` asks for the state at a certain time.
    pub fn new(limit: &str, token: &str, revision: Option<Revision>) -> Result<Self, ApiError> {
        let limit = if limit.is_empty() {
            0
        } else {
            limit.parse::<i64>().map_err(|_| {
                ApiError::bad_request(format!("the limit {limit:?} is not a number"))
            })?
        };
        let mut page = Self {
            limit: usize::try_from(limit).ok().filter(|limit| *limit > 0),
            revision,
            oldest: None,
            after: None,
        };
        if !token.is_empty() {
            let (revision, after) = parse_token(token)
                .ok_or_else(|| ApiError::bad_request("the continue parameter is not valid"))?;
            page.revision = revision;
            page.after = Some(after);
        }
        Ok(page)
    }

    /// Fail if the state is older than a revision that the client has seen.
    pub fn not_before(self, oldest: Option<Revision>) -> Self {
        Self { oldest, ..self }
    }

    /// Take what belongs to this part from the objects that come after the part before. `missing`
    /// says how many more there are after them, unless the list has a filter.
    pub(super) fn cut(
        &self,
        mut items: Vec<Value>,
        revision: Revision,
        missing: Option<usize>,
    ) -> Listed {
        let limit = self.limit.unwrap_or(usize::MAX);
        let remaining = items.len().saturating_sub(limit) + missing.unwrap_or_default();
        items.truncate(limit);
        let last = items.last().filter(|_| remaining > 0);
        let next = last.map(|last| {
            let namespace = text(last, &["metadata", "namespace"]);
            token(Some(revision), namespace, name(last))
        });
        Listed {
            remaining: (next.is_some() && missing.is_some()).then_some(remaining),
            next,
            items,
            revision,
        }
    }

    /// If the state of the first part is not available anymore, clients can decide to continue
    /// with the current one.
    pub(super) fn explain(&self, error: StoreError) -> ApiError {
        let is_gone = matches!(error, StoreError::Compacted { .. });
        let mut error = ApiError::from(error);
        if let (true, Some((namespace, name))) = (is_gone, &self.after) {
            "The provided continue parameter is too old to display a consistent list result. You \
             can start a new list without the continue parameter, or use the continue token in \
             this response to retrieve the remainder of the results. Continuing with the provided \
             token results in an inconsistent list - objects that were created, modified, or \
             deleted between the time the first chunk was returned and now may show up in the list."
                .clone_into(&mut error.message);
            error.next = Some(token(None, namespace, name));
        }
        error
    }
}

fn token(revision: Option<Revision>, namespace: &str, name: &str) -> String {
    let content = json!({"revision": revision, "namespace": namespace, "name": name});
    URL_SAFE_NO_PAD.encode(content.to_string())
}

fn parse_token(token: &str) -> Option<(Option<Revision>, (String, String))> {
    let content = URL_SAFE_NO_PAD.decode(token).ok()?;
    let content: Value = serde_json::from_slice(&content).ok()?;
    let revision = match &content["revision"] {
        Value::Null => None,
        revision => Some(revision.as_i64().filter(|revision| *revision >= 0)?),
    };
    let get = |key: &str| content[key].as_str().map(str::to_owned);
    Some((revision, (get("namespace")?, get("name")?)))
}
