//! The open connections: how many there can be, and when they end.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use rustix::process::{Resource, getrlimit, setrlimit};
use tokio::sync::{Notify, watch};
use tokio::time::sleep;

/// How long a connection without requests stays open, as in upstream.
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// The number of connections if the system allows enough files.
const MAX_CONNECTIONS: usize = 1000;

/// All connections of the server.
pub(super) struct Connections {
    limit: usize,
    /// By age.
    open: Mutex<BTreeMap<u64, Arc<Activity>>>,
    ending: watch::Sender<bool>,
}

/// What a connection does at present.
#[derive(Default)]
pub(super) struct Activity {
    requests: AtomicUsize,
    /// Whether the client has a certificate of this cluster.
    is_known: AtomicBool,
    /// A request ended, or the connection has to make room.
    changed: Notify,
    is_unwanted: AtomicBool,
}

/// A connection, until this is dropped.
pub(super) struct Guard {
    connections: Arc<Connections>,
    number: u64,
    pub(super) activity: Arc<Activity>,
    ending: watch::Receiver<bool>,
}

impl Connections {
    pub(super) fn new() -> Arc<Self> {
        Self::with_limit(MAX_CONNECTIONS.min(allow_many_files() / 4))
    }

    fn with_limit(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            open: Mutex::default(),
            ending: watch::Sender::new(false),
        })
    }

    /// Add a connection. If there are too many, the oldest one without requests ends, but not those of
    /// clients with a certificate. `None` if all of them are in use.
    pub(super) fn add(self: &Arc<Self>) -> Option<Guard> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.len() >= self.limit {
            let oldest = open
                .iter()
                .find(|(_, activity)| !activity.is_known() && !activity.is_busy());
            let number = *oldest?.0;
            if let Some(activity) = open.remove(&number) {
                activity.is_unwanted.store(true, Ordering::Release);
                activity.changed.notify_one();
            }
        }
        let number = open.last_key_value().map_or(0, |(last, _)| last + 1);
        let activity = Arc::new(Activity::default());
        open.insert(number, activity.clone());
        Some(Guard {
            connections: self.clone(),
            number,
            activity,
            ending: self.ending.subscribe(),
        })
    }

    /// Ask all connections to end after their present requests, and wait for them.
    pub(super) async fn end(&self) {
        self.ending.send_replace(true);
        self.ending.closed().await;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let open = &self.connections.open;
        let mut open = open.lock().unwrap_or_else(PoisonError::into_inner);
        // An unwanted connection is not there any more, and its number can belong to another one.
        if open
            .get(&self.number)
            .is_some_and(|activity| Arc::ptr_eq(activity, &self.activity))
        {
            open.remove(&self.number);
        }
    }
}

impl Guard {
    /// Wait until the connection has to end: because the server stops, because it had no requests for a
    /// while, or to make room for others.
    pub(super) async fn has_to_end(&mut self) {
        let Self {
            activity, ending, ..
        } = self;
        tokio::select! {
            // Fails if the server is gone.
            _ = ending.wait_for(|is_ending| *is_ending) => {}
            () = activity.is_idle() => {}
        }
    }
}

impl Activity {
    pub(super) fn set_known(&self) {
        self.is_known.store(true, Ordering::Release);
    }

    fn is_known(&self) -> bool {
        self.is_known.load(Ordering::Acquire)
    }

    fn is_busy(&self) -> bool {
        self.requests.load(Ordering::Acquire) > 0
    }

    async fn is_idle(&self) {
        self.is_abandoned(IDLE_TIMEOUT).await;
    }

    /// Wait until there was no request for this time, or others need the place.
    pub(super) async fn is_abandoned(&self, limit: Duration) {
        loop {
            let changed = self.changed.notified();
            if self.is_unwanted.load(Ordering::Acquire) {
                return;
            }
            if self.is_busy() {
                changed.await;
                continue;
            }
            tokio::select! {
                () = changed => {}
                () = sleep(limit) => if !self.is_busy() {
                    return;
                }
            }
        }
    }
}

/// A request, until its answer is complete.
struct Running(Arc<Activity>);

impl Running {
    fn new(activity: Arc<Activity>) -> Self {
        activity.requests.fetch_add(1, Ordering::AcqRel);
        Self(activity)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.requests.fetch_sub(1, Ordering::AcqRel);
        // The time without requests starts again.
        self.0.changed.notify_one();
    }
}

/// Middleware that counts the requests of a connection.
pub(super) async fn count(
    State(activity): State<Arc<Activity>>,
    request: Request,
    next: Next,
) -> Response {
    let running = Running::new(activity);
    let response = next.run(request).await;
    response.map(|body| {
        Body::new(Counted {
            body,
            _running: running,
        })
    })
}

struct Counted {
    body: Body,
    _running: Running,
}

impl HttpBody for Counted {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// Raise the number of files that this process can open as far as possible, and return it. For users,
/// the default is 1024, which is only meant for programs that use `select`.
fn allow_many_files() -> usize {
    let mut limit = getrlimit(Resource::Nofile);
    let before = limit.current;
    limit.current = limit.maximum;
    let allowed = if setrlimit(Resource::Nofile, limit).is_ok() {
        limit.maximum
    } else {
        before
    };
    allowed.map_or(usize::MAX, |allowed| {
        usize::try_from(allowed).unwrap_or(usize::MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ends(guard: &mut Guard) -> bool {
        tokio::time::timeout(IDLE_TIMEOUT / 2, guard.has_to_end())
            .await
            .is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn old_connections_without_requests_make_room() {
        let connections = Connections::with_limit(4);
        let mut known = connections.add().expect("room");
        known.activity.set_known();
        let mut busy = connections.add().expect("room");
        let running = Running::new(busy.activity.clone());
        let mut silent = connections.add().expect("room");
        let mut other = connections.add().expect("room");
        assert!(!ends(&mut silent).await);

        let mut new = connections.add().expect("the silent one ends");
        assert!(ends(&mut silent).await);
        for guard in [&mut known, &mut busy, &mut other, &mut new] {
            assert!(!guard.activity.is_unwanted.load(Ordering::Acquire));
        }
        drop(silent);
        let requests = [&other, &new].map(|guard| Running::new(guard.activity.clone()));
        assert!(connections.add().is_none());
        drop(requests);
        drop(running);
        drop(other);
        assert!(connections.add().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn connections_end_without_requests_or_with_the_server() {
        let connections = Connections::with_limit(4);
        let mut guard = connections.add().expect("room");
        let running = Running::new(guard.activity.clone());
        for _ in 0..4 {
            assert!(!ends(&mut guard).await);
        }
        drop(running);
        assert!(!ends(&mut guard).await);
        guard.has_to_end().await;
        drop(guard);

        let mut guard = connections.add().expect("room");
        let _running = Running::new(guard.activity.clone());
        let end = tokio::spawn(async move { connections.end().await });
        assert!(ends(&mut guard).await);
        drop(guard);
        end.await.expect("no connection is left");
    }
}
