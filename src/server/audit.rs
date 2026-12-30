//! Writes requests to the audit log.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::Method;
use axum::http::header::USER_AGENT;
use axum::response::Response;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::resources;
use crate::api::document::{new_uid, precise_timestamp};
use crate::api::{ApiError, REVIEWS, Types};
use crate::audit::{Log, Notes};
use crate::auth::Identity;
use crate::auth::access::{Action, Target};
use crate::config::AuditLog;

/// The longest text from a client that has no other limit.
const MAX_TEXT: usize = 1024;
/// Operators write these every few seconds. They say nothing about what somebody wanted.
const NOISE: [&str; 2] = ["events", "leases"];

/// The other end of a connection.
#[derive(Clone, Copy)]
pub(super) struct Peer(pub(super) SocketAddr);

/// The reason of an answer that is an error.
#[derive(Clone)]
pub(super) struct Failure {
    reason: &'static str,
    message: String,
}

impl From<&ApiError> for Failure {
    fn from(error: &ApiError) -> Self {
        Self {
            reason: error.reason,
            message: error.message.clone(),
        }
    }
}

pub(super) struct Audit {
    log: Log,
    includes_reads: bool,
}

/// A request that is not complete yet.
pub(super) struct Entry {
    audit: Arc<Audit>,
    notes: Notes,
    action: Action,
    api_version: &'static str,
    event: Value,
}

impl Audit {
    /// `None` if there is no audit log.
    pub(super) fn open(level: AuditLog, data_dir: &Path) -> std::io::Result<Option<Arc<Self>>> {
        let includes_reads = match level {
            AuditLog::Off => return Ok(None),
            AuditLog::Changes => false,
            AuditLog::All => true,
        };
        let log = Log::open(data_dir)?;
        Ok(Some(Arc::new(Self {
            log,
            includes_reads,
        })))
    }

    pub(super) fn begin(self: &Arc<Self>, types: &Types, request: &Request, notes: Notes) -> Entry {
        let uri = request.uri();
        let peer = request.extensions().get::<Peer>();
        let peers = peer.map(|peer| peer.0.ip().to_canonical().to_string());
        let peers: Vec<_> = peers.into_iter().collect();
        let agent = request.headers().get(USER_AGENT);
        let agent = agent.and_then(|agent| agent.to_str().ok());
        let shorten = |text: &str| text[..text.floor_char_boundary(MAX_TEXT)].to_owned();
        let shown = resources::shown(types, uri.path());
        let api_version = shown.map_or("", |resource| resource.version());
        Entry {
            audit: self.clone(),
            notes,
            action: resources::action(types, request.method(), uri),
            api_version,
            event: json!({
                "kind": "Event",
                "apiVersion": "audit.k8s.io/v1",
                "level": "Metadata",
                "auditID": new_uid(),
                "requestURI": shorten(&uri.to_string()),
                "sourceIPs": peers,
                "userAgent": shorten(agent.unwrap_or_default()),
                "requestReceivedTimestamp": precise_timestamp(OffsetDateTime::now_utc()),
            }),
        }
    }
}

impl Entry {
    /// Write the event unless nobody wants it. The user is `None` if a token is not valid.
    pub(super) fn finish(
        mut self,
        user: Option<&Identity>,
        impersonated: Option<&Identity>,
        response: &Response,
        is_long: bool,
    ) {
        let code = response.status().as_u16();
        // Anybody could fill the log with these.
        let is_unknown = code == 401 && user.is_none_or(Identity::is_anonymous);
        if !(self.audit.includes_reads || code == 403 || self.is_change() && !is_unknown) {
            return;
        }
        let (name, mut annotations) = self.notes.take();
        if user.is_some() {
            let decision = if code == 403 { "forbid" } else { "allow" };
            annotations
                .entry("authorization.k8s.io/decision".to_owned())
                .or_insert_with(|| decision.to_owned());
        }
        let mut status = json!({"metadata": {}, "code": code});
        if let Some(failure) = response.extensions().get::<Failure>() {
            status["status"] = "Failure".into();
            status["reason"] = failure.reason.into();
            // A message can repeat the value of a field.
            if !self.is_secret() {
                status["message"] = failure.message.clone().into();
            }
        }
        let stage = if is_long {
            "ResponseStarted"
        } else {
            "ResponseComplete"
        };
        self.event["stage"] = stage.into();
        self.event["verb"] = self.action.verb.clone().into();
        self.event["user"] = user.map_or_else(|| json!({}), describe);
        if let Some(user) = impersonated {
            self.event["impersonatedUser"] = describe(user);
        }
        if let Some(object) = self.object(&name) {
            self.event["objectRef"] = object;
        }
        self.event["responseStatus"] = status;
        self.event["stageTimestamp"] = precise_timestamp(OffsetDateTime::now_utc()).into();
        self.event["annotations"] = json!(annotations);
        self.audit.log.write(&self.event);
    }

    /// Whether the request could change something, or run something in a container.
    fn is_change(&self) -> bool {
        let Target::Resource { resource, .. } = &self.action.target else {
            return ![Method::GET, Method::HEAD, Method::OPTIONS]
                .iter()
                .any(|method| method.as_str().eq_ignore_ascii_case(&self.action.verb));
        };
        !["get", "list", "watch"].contains(&&*self.action.verb)
            && !NOISE.contains(&&**resource)
            && !REVIEWS.iter().any(|review| review.plural == resource)
    }

    fn is_secret(&self) -> bool {
        let Target::Resource {
            group, resource, ..
        } = &self.action.target
        else {
            return false;
        };
        let plural = resource
            .split_once('/')
            .map_or(&**resource, |(plural, _)| plural);
        group.is_empty() && plural == "secrets"
    }

    fn object(&self, new_name: &str) -> Option<Value> {
        let Target::Resource {
            group,
            resource,
            namespace,
            name,
        } = &self.action.target
        else {
            return None;
        };
        let (plural, subresource) = resource.split_once('/').unwrap_or((resource, ""));
        let name = if name.is_empty() { new_name } else { name };
        let fields = [
            ("resource", plural),
            ("subresource", subresource),
            ("namespace", namespace),
            ("name", name),
            ("apiGroup", group),
            ("apiVersion", self.api_version),
        ];
        let fields = fields.into_iter().filter(|(_, value)| !value.is_empty());
        let fields: Map<_, _> = fields
            .map(|(key, value)| (key.to_owned(), value.into()))
            .collect();
        Some(fields.into())
    }
}

fn describe(user: &Identity) -> Value {
    let mut described = json!({"username": user.user, "groups": user.groups});
    if !user.uid.is_empty() {
        described["uid"] = user.uid.clone().into();
    }
    if user
        .extra
        .as_object()
        .is_some_and(|extra| !extra.is_empty())
    {
        described["extra"] = user.extra.clone();
    }
    described
}
