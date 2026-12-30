//! Questions about metrics to servers that extend the API.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::runtime::Handle;

use super::aggregation::Aggregator;
use crate::controllers::MetricSource;

/// How long an answer can be used. Shorter than the time between two evaluations, so that each of
/// them gets a new one.
const MAX_AGE: Duration = Duration::from_secs(10);

/// What is known about one question.
#[derive(Default)]
struct State {
    is_asked: bool,
    answer: Option<(Instant, Result<Value, String>)>,
}

pub(super) struct Questions {
    aggregator: Arc<Aggregator>,
    runtime: Handle,
    states: Arc<Mutex<HashMap<String, State>>>,
}

impl Questions {
    pub(super) fn new(aggregator: Arc<Aggregator>) -> Self {
        Self {
            aggregator,
            runtime: Handle::current(),
            states: Arc::default(),
        }
    }
}

impl MetricSource for Questions {
    fn ask(&self, group: &str, path: &str) -> Option<Result<Value, String>> {
        let types = self.aggregator.registry.types();
        let mut remotes = types.versions(group).into_iter();
        let remote = remotes.find_map(|version| types.remote(group, version));
        let Some(remote) = remote.cloned() else {
            return Some(Err(format!("no server for {group} is installed")));
        };
        let path = format!("{}/{path}", remote.path());
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let is_recent = |state: &State| {
            let mut answers = state.answer.iter();
            answers.any(|(time, _)| time.elapsed() < MAX_AGE)
        };
        // Nobody asks some of the questions again.
        states.retain(|_, state| state.is_asked || is_recent(state));
        let state = states.entry(path.clone()).or_default();
        if let Some((_, answer)) = &state.answer {
            return Some(answer.clone());
        }
        if !state.is_asked {
            state.is_asked = true;
            let (aggregator, all) = (self.aggregator.clone(), self.states.clone());
            self.runtime.spawn(async move {
                let answer = aggregator.ask(&remote, &path).await;
                let answer = answer.map_err(|error| error.to_string());
                let state = State {
                    is_asked: false,
                    answer: Some((Instant::now(), answer)),
                };
                let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
                all.insert(path, state);
            });
        }
        None
    }
}
