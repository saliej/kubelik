//! Requests that stream data from and to containers.
//!
//! containerd speaks the protocols of kubectl for commands and ports. The server only checks the
//! request, and then passes everything on without looking at it.

use std::convert::Infallible;

use axum::body::{Body, to_bytes};
use axum::extract::{Query, Request};
use axum::http::header::{CONNECTION, CONTENT_TYPE, HOST, UPGRADE};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::stream::unfold;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::io::copy_bidirectional;
use tracing::debug;

use super::http::{AppState, blocking};
use super::resources::client;
use super::websocket;
use crate::agent::{Access, LogOptions, Session, Streams};
use crate::api::document::parse_timestamp;
use crate::api::{ApiError, Scope};

/// Headers that belong to the protocol between kubectl and containerd.
const PROTOCOL_HEADERS: [&str; 5] = [
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
    "x-stream-protocol-version",
];
const MAX_ERROR: usize = 64 * 1024;

/// Unlike in other requests, parameters can be repeated.
struct Parameters(Vec<(String, String)>);

impl Parameters {
    fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        let entries = self.0.iter();
        entries.filter_map(move |(key, value)| (key == name).then_some(value.as_str()))
    }

    fn get(&self, name: &str) -> &str {
        self.all(name).next().unwrap_or_default()
    }

    fn is_true(&self, name: &str) -> bool {
        ["1", "true"].contains(&self.get(name))
    }

    fn number(&self, name: &str) -> Result<Option<u64>, ApiError> {
        match self.get(name) {
            "" => Ok(None),
            text => text.parse().map(Some).map_err(|_| {
                ApiError::bad_request(format!("{name} {text:?} must be a number of at least 0"))
            }),
        }
    }
}

pub(super) async fn respond(
    state: AppState,
    scope: Scope,
    name: String,
    subresource: &str,
    request: Request,
) -> Result<Response, ApiError> {
    if ![Method::GET, Method::POST].contains(request.method())
        || (subresource == "log" && request.method() != Method::GET)
    {
        return Err(ApiError::method_not_allowed());
    }
    let parameters = Query::<Vec<(String, String)>>::try_from_uri(request.uri());
    let parameters = parameters.map_err(|error| ApiError::bad_request(error.body_text()))?;
    let parameters = Parameters(parameters.0);
    let registry = client(&state, &request);
    let options = options(subresource, &parameters)?;
    let part = subresource.to_owned();
    let pod = blocking(move || {
        let pod = registry.get(&scope, &name)?;
        if let Some(options) = options {
            registry.admit("CONNECT", &scope, &name, &part, options)?;
        }
        Ok(pod)
    })
    .await?;
    let access = state
        .access
        .clone()
        .ok_or_else(|| ApiError::new(503, "ServiceUnavailable", "this server does not run pods"))?;

    let container = parameters.get("container").to_owned();
    let streams = Streams {
        stdin: parameters.is_true("stdin"),
        stdout: parameters.is_true("stdout"),
        // A terminal has only one output.
        stderr: parameters.is_true("stderr") && !parameters.is_true("tty"),
        tty: parameters.is_true("tty"),
    };
    let session = match subresource {
        "log" => return logs(state, &access, &pod, &container, &parameters, request).await,
        "portforward" => Session::PortForward,
        _ if !(streams.stdin || streams.stdout || streams.stderr) => {
            let message = "you must specify at least one of stdin, stdout, stderr";
            return Err(ApiError::bad_request(message));
        }
        "attach" => Session::Attach { container, streams },
        _ => Session::Exec {
            container,
            command: parameters.all("command").map(str::to_owned).collect(),
            streams,
        },
    };
    if matches!(&session, Session::Exec { command, .. } if command.is_empty()) {
        return Err(ApiError::bad_request("you must specify a command"));
    }
    if !request.headers().contains_key(UPGRADE) {
        return Err(ApiError::bad_request("this request needs an upgrade"));
    }
    tunnel(&access, &pod, session, request).await
}

/// Describe a session for webhooks. Reading logs is not a connection.
fn options(subresource: &str, parameters: &Parameters) -> Result<Option<Value>, ApiError> {
    let kind = match subresource {
        "exec" => "PodExecOptions",
        "attach" => "PodAttachOptions",
        "portforward" => "PodPortForwardOptions",
        _ => return Ok(None),
    };
    let mut options = json!({"apiVersion": "v1", "kind": kind});
    if subresource == "portforward" {
        let ports = parameters.all("ports").flat_map(|ports| ports.split(','));
        let ports = ports.map(|port| {
            let message = || ApiError::bad_request(format!("{port:?} is not a valid port"));
            port.parse::<u16>().map_err(|_| message())
        });
        options["ports"] = ports.collect::<Result<Vec<_>, _>>()?.into();
        return Ok(Some(options));
    }
    for key in ["stdin", "stdout", "stderr", "tty"] {
        if parameters.is_true(key) {
            options[key] = true.into();
        }
    }
    if !parameters.get("container").is_empty() {
        options["container"] = parameters.get("container").into();
    }
    if subresource == "exec" {
        options["command"] = parameters.all("command").collect();
    }
    Ok(Some(options))
}

async fn logs(
    state: AppState,
    access: &Access,
    pod: &Value,
    container: &str,
    parameters: &Parameters,
    request: Request,
) -> Result<Response, ApiError> {
    let since = match (
        parameters.number("sinceSeconds")?,
        parameters.get("sinceTime"),
    ) {
        (None, "") => None,
        (Some(seconds), "") => {
            let seconds = Duration::seconds(i64::try_from(seconds).unwrap_or(i64::MAX));
            OffsetDateTime::now_utc().checked_sub(seconds)
        }
        (None, time) => Some(parse_timestamp(time).ok_or_else(|| {
            ApiError::bad_request(format!("sinceTime {time:?} is not a timestamp"))
        })?),
        (Some(_), _) => {
            let message = "at most one of sinceTime and sinceSeconds may be specified";
            return Err(ApiError::bad_request(message));
        }
    };
    let options = LogOptions {
        follow: parameters.is_true("follow"),
        previous: parameters.is_true("previous"),
        timestamps: parameters.is_true("timestamps"),
        tail_lines: parameters.number("tailLines")?,
        since,
        limit_bytes: parameters.number("limitBytes")?,
    };
    let pieces = access.logs(pod, container, options, state.stopping).await?;
    if websocket::is_wanted(&request) {
        return websocket::send(request, pieces);
    }
    let body = Body::from_stream(unfold(pieces, |mut pieces| async {
        let piece = pieces.recv().await?;
        Some((Ok::<_, Infallible>(piece), pieces))
    }));
    Ok(([(CONTENT_TYPE, "text/plain")], body).into_response())
}

/// Repeat the request at containerd, and connect both sides if it accepts.
async fn tunnel(
    access: &Access,
    pod: &Value,
    session: Session,
    mut request: Request,
) -> Result<Response, ApiError> {
    let failed = |error: hyper::Error| ApiError::internal(&error);
    let (connection, path) = access.open(pod, session).await?;
    let mut forwarded = Request::builder()
        .method(request.method())
        .uri(path)
        .header(HOST, "localhost")
        .header(CONNECTION, "Upgrade");
    for name in [UPGRADE.as_str()].into_iter().chain(PROTOCOL_HEADERS) {
        for value in request.headers().get_all(name) {
            forwarded = forwarded.header(name, value);
        }
    }
    let forwarded = forwarded
        .body(Body::empty())
        .map_err(|error| ApiError::internal(&error))?;

    let (mut sender, connection) = http1::handshake(TokioIo::new(connection))
        .await
        .map_err(failed)?;
    tokio::spawn(async move {
        if let Err(error) = connection.with_upgrades().await {
            debug!("connection to containerd failed: {error}");
        }
    });
    let mut response = sender.send_request(forwarded).await.map_err(failed)?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        // kubectl tries another protocol after some of these.
        let code = response.status().as_u16();
        let body = to_bytes(Body::new(response.into_body()), MAX_ERROR).await;
        let message = String::from_utf8_lossy(&body.unwrap_or_default()).into_owned();
        return Err(ApiError::new(code, "BadRequest", message.trim()));
    }

    splice(&mut request, &mut response);
    Ok(response.map(|_| Body::empty()))
}

/// Connect a client with a server after both agreed to use another protocol.
pub(super) fn splice(request: &mut Request, response: &mut hyper::Response<Incoming>) {
    let container = hyper::upgrade::on(response);
    let client = hyper::upgrade::on(request);
    tokio::spawn(async move {
        // The client gets the response first. Its side is ready afterwards.
        let (container, client) = match tokio::try_join!(container, client) {
            Ok(both) => both,
            Err(error) => return debug!("cannot switch protocols: {error}"),
        };
        let (mut container, mut client) = (TokioIo::new(container), TokioIo::new(client));
        if let Err(error) = copy_bidirectional(&mut client, &mut container).await {
            debug!("a session ended: {error}");
        }
    });
}
