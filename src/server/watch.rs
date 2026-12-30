//! Streams of changes.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use futures_util::stream::unfold;
use serde_json::{Value, json};
use tokio::sync::watch::Receiver;
use tokio::time::{Instant, sleep_until};

use super::http::{AppState, blocking};
use super::resources::{Format, filter, is_true, represent, start_revision};
use crate::api::{ApiError, Filter, Registry, Resource, Scope, with_revision};
use crate::datastore::{Event, EventType, Revision, Watch};

/// Clients reconnect after this time unless they ask for something else.
const DEFAULT_DURATION: u64 = 30 * 60;
/// Tells idle clients how far they are, so that they can reconnect without listing again.
const BOOKMARK_INTERVAL: Duration = Duration::from_secs(60);
/// Events that are converted at once.
const BATCH_SIZE: usize = 100;

pub(super) async fn respond(
    state: AppState,
    scope: Scope,
    shown: &'static Resource,
    format: Format,
    parameters: &HashMap<String, String>,
) -> Result<Response, ApiError> {
    // Clients that ask for this fall back to a list when they get this error.
    if is_true(parameters, "sendInitialEvents") {
        return Err(ApiError::new(
            422,
            "Invalid",
            "sendInitialEvents is not supported; list the resource first",
        ));
    }
    let seconds = match parameters
        .get("timeoutSeconds")
        .map(|text| (text, text.parse::<u32>()))
    {
        None | Some((_, Ok(0))) => DEFAULT_DURATION,
        Some((_, Ok(seconds))) => u64::from(seconds),
        Some((text, Err(_))) => {
            let message = format!("timeoutSeconds {text:?} is not a number");
            return Err(ApiError::bad_request(message));
        }
    };
    let filter = filter(shown, parameters)?;
    let start = start_revision(parameters)?;
    let revisions = state.registry.store().revisions();

    let resource = scope.resource;
    let registry = state.registry.clone();
    let initial_filter = filter.clone();
    let (initial, watch) = blocking(move || match start {
        Some(revision) => Ok((Vec::new(), registry.watch(&scope, revision)?)),
        None => {
            let (items, revision) = registry.list(&scope, &initial_filter)?;
            Ok((items, registry.watch(&scope, revision)?))
        }
    })
    .await?;

    let mut stream = Stream {
        registry: state.registry,
        stored: resource,
        resource: shown,
        format,
        filter,
        watch: Some(watch),
        lines: VecDeque::new(),
        revisions,
        stopping: state.stopping,
        deadline: Instant::now() + Duration::from_secs(seconds),
        next_bookmark: is_true(parameters, "allowWatchBookmarks")
            .then(|| Instant::now() + BOOKMARK_INTERVAL),
    };
    for document in initial {
        stream.push("ADDED", document);
    }
    let body = Body::from_stream(unfold(stream, |mut stream| async {
        let line = stream.next_line().await?;
        Some((Ok::<_, Infallible>(line), stream))
    }));
    Ok(([(CONTENT_TYPE, "application/json")], body).into_response())
}

/// Bring the objects of events into the version of a type, all at once.
fn present(
    registry: &Registry,
    stored: &'static Resource,
    events: &mut [Event],
) -> Result<(), ApiError> {
    if !stored.is_custom() && !stored.is_converted() {
        return Ok(());
    }
    let mut objects = Vec::new();
    for event in &mut *events {
        objects.push(event.object.value.take());
        objects.extend(event.previous.as_mut().map(Value::take));
    }
    let mut objects = registry.present(stored, objects)?.into_iter();
    for event in events {
        event.object.value = objects.next().unwrap_or_default();
        if let Some(previous) = &mut event.previous {
            *previous = objects.next().unwrap_or_default();
        }
    }
    Ok(())
}

struct Stream {
    registry: Arc<Registry>,
    /// The type of the objects before their conversion to `resource`.
    stored: &'static Resource,
    resource: &'static Resource,
    format: Format,
    filter: Filter,
    /// Missing after an error.
    watch: Option<Watch>,
    /// Lines that were not sent yet.
    lines: VecDeque<Bytes>,
    revisions: Receiver<Revision>,
    stopping: Receiver<bool>,
    deadline: Instant,
    next_bookmark: Option<Instant>,
}

impl Stream {
    /// Wait for the next line. `None` ends the stream.
    async fn next_line(&mut self) -> Option<Bytes> {
        loop {
            if let Some(line) = self.lines.pop_front() {
                return Some(line);
            }
            let mut watch = self.watch.take()?;
            // Marking the revision as seen first makes sure that no later change is missed.
            self.revisions.borrow_and_update();
            let (registry, stored) = (self.registry.clone(), self.stored);
            let result = blocking(move || {
                let mut events = Vec::new();
                while events.len() < BATCH_SIZE
                    && let Some(event) = watch.next(Duration::ZERO)?
                {
                    events.push(event);
                }
                present(&registry, stored, &mut events)?;
                Ok((watch, events))
            })
            .await;
            let (watch, events) = match result {
                Ok(result) => result,
                Err(error) => {
                    // The stream ends, because it cannot leave out a change.
                    self.push_line(&json!({"type": "ERROR", "object": error.to_status()}));
                    continue;
                }
            };
            let position = watch.position();
            self.watch = Some(watch);
            if !events.is_empty() {
                events.into_iter().for_each(|event| self.push_event(event));
                continue;
            }

            let bookmark = self.next_bookmark;
            let stopping = async {
                // Also completes when the server is gone.
                let _ = self.stopping.wait_for(|stopping| *stopping).await;
            };
            tokio::select! {
                changed = self.revisions.changed() => {
                    changed.ok()?;
                    continue;
                }
                () = stopping => return None,
                () = sleep_until(self.deadline) => return None,
                () = sleep_until(bookmark.unwrap_or(self.deadline)), if bookmark.is_some() => {}
            }
            self.next_bookmark = Some(Instant::now() + BOOKMARK_INTERVAL);
            let bookmark = json!({
                "kind": self.resource.kind,
                "apiVersion": self.resource.api_version(),
                "metadata": {"resourceVersion": position.to_string()},
            });
            self.push("BOOKMARK", bookmark);
        }
    }

    /// Translate a change of the object into a change of the filtered view.
    fn push_event(&mut self, event: Event) {
        let revision = event.object.revision;
        let document = event.object.value;
        let matches = event.event_type != EventType::Deleted && self.filter.matches(&document);
        // Without the old document, assume that it matched. The worst case is a deletion of an
        // object that the client does not know.
        let matched = event.event_type != EventType::Added
            && event
                .previous
                .as_ref()
                .is_none_or(|previous| self.filter.matches(previous));
        let (event_type, document) = match (matched, matches) {
            (false, false) => return,
            (false, true) => ("ADDED", document),
            (true, true) => ("MODIFIED", document),
            (true, false) => ("DELETED", event.previous.unwrap_or(document)),
        };
        self.push(event_type, with_revision(document, revision));
    }

    fn push(&mut self, event_type: &str, document: Value) {
        let object = represent(self.resource, self.format, document);
        self.push_line(&json!({"type": event_type, "object": object}));
    }

    fn push_line(&mut self, line: &Value) {
        self.lines.push_back(format!("{line}\n").into());
    }
}
