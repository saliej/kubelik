//! What the server knows about its own work.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use time::OffsetDateTime;

/// Upper limits for the buckets of durations, in seconds. A subset of those of upstream.
pub(crate) const BUCKETS: [f64; 8] = [0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 5.0, 30.0];

/// A type of request. The values must come from small sets, because every combination uses memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RequestKind {
    pub(crate) verb: &'static str,
    pub(crate) group: &'static str,
    pub(crate) version: &'static str,
    pub(crate) resource: &'static str,
    pub(crate) subresource: &'static str,
}

/// How long something took.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Durations {
    /// How many were in each bucket, but not in the ones before.
    pub(crate) buckets: [u64; BUCKETS.len()],
    pub(crate) count: u64,
    /// In seconds.
    pub(crate) sum: f64,
}

impl Durations {
    fn add(&mut self, duration: Duration) {
        let seconds = duration.as_secs_f64();
        if let Some(index) = BUCKETS.iter().position(|limit| seconds <= *limit) {
            self.buckets[index] += 1;
        }
        self.count += 1;
        self.sum += seconds;
    }
}

/// The state of a part of the server that works on its own.
pub(crate) type PartState = Result<(), String>;

pub struct Telemetry {
    started: OffsetDateTime,
    parts: Mutex<BTreeMap<&'static str, PartState>>,
    requests: Mutex<BTreeMap<(RequestKind, u16), u64>>,
    durations: Mutex<BTreeMap<RequestKind, Durations>>,
    passes: Mutex<Durations>,
    errors: Mutex<BTreeMap<&'static str, u64>>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            started: OffsetDateTime::now_utc(),
            parts: Mutex::default(),
            requests: Mutex::default(),
            durations: Mutex::default(),
            passes: Mutex::default(),
            errors: Mutex::default(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Telemetry {
    pub(crate) fn started(&self) -> OffsetDateTime {
        self.started
    }

    /// Say whether a part of the server works.
    pub(crate) fn report(&self, part: &'static str, state: PartState) {
        lock(&self.parts).insert(part, state);
    }

    /// The last report of a part, or `None` before the first one.
    pub(crate) fn state(&self, part: &str) -> Option<PartState> {
        lock(&self.parts).get(part).cloned()
    }

    /// Count a request. There is no duration for those that last as long as the client wants.
    pub(crate) fn count_request(&self, kind: RequestKind, code: u16, duration: Option<Duration>) {
        if let Some(duration) = duration {
            let mut durations = lock(&self.durations);
            durations.entry(kind.clone()).or_default().add(duration);
        }
        *lock(&self.requests).entry((kind, code)).or_default() += 1;
    }

    /// Count a pass of the controllers.
    pub(crate) fn count_pass(&self, duration: Duration) {
        lock(&self.passes).add(duration);
    }

    pub(crate) fn count_error(&self, controller: &'static str) {
        *lock(&self.errors).entry(controller).or_default() += 1;
    }

    pub(crate) fn requests(&self) -> BTreeMap<(RequestKind, u16), u64> {
        lock(&self.requests).clone()
    }

    pub(crate) fn durations(&self) -> BTreeMap<RequestKind, Durations> {
        lock(&self.durations).clone()
    }

    pub(crate) fn passes(&self) -> Durations {
        lock(&self.passes).clone()
    }

    pub(crate) fn errors(&self) -> BTreeMap<&'static str, u64> {
        lock(&self.errors).clone()
    }
}
