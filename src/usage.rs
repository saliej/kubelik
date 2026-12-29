//! How much CPU time and memory the node and its containers use.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use time::{Duration, OffsetDateTime};

/// Older measurements say nothing about the present, for example while containerd does not answer.
const MAX_AGE: Duration = Duration::seconds(90);

/// What the kernel reports at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counter {
    /// When it was read, in nanoseconds.
    pub time: i64,
    /// The CPU time since the start, in nanoseconds.
    pub cpu: u64,
    /// The memory that cannot be freed easily, in bytes.
    pub memory: u64,
}

/// A container that was running at the time of a reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerCounter {
    /// Differs after each restart.
    pub id: String,
    /// The UID of the Pod.
    pub pod: String,
    pub name: String,
    pub counter: Counter,
}

#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub node: Option<Counter>,
    pub containers: Vec<ContainerCounter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// In billionths of a CPU.
    pub cpu: u64,
    /// In bytes.
    pub memory: u64,
}

/// The usage between two readings.
#[derive(Debug, Clone)]
pub struct Measurement {
    pub time: OffsetDateTime,
    pub window: Duration,
    pub node: Option<Usage>,
    /// Containers by the UID of their Pod and by their name. Pods are missing until all of their
    /// containers were measured, because a part would look like a sudden change.
    pub pods: HashMap<String, BTreeMap<String, Usage>>,
}

/// Compares readings, and keeps the last result.
#[derive(Default)]
pub struct Meter {
    previous: Mutex<Option<(OffsetDateTime, Reading)>>,
    latest: RwLock<Option<Arc<Measurement>>>,
}

impl Meter {
    /// Add a new reading.
    pub fn record(&self, now: OffsetDateTime, reading: Reading) {
        let mut previous = self.previous.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((before, old)) = &*previous {
            let window = now - *before;
            // The time also passes while the machine sleeps, but nothing runs then.
            let measurement =
                (window <= MAX_AGE).then(|| Arc::new(compare(old, &reading, now, window)));
            let mut latest = self.latest.write().unwrap_or_else(PoisonError::into_inner);
            *latest = measurement;
        }
        *previous = Some((now, reading));
    }

    /// The last reading, unless it is too old.
    pub(crate) fn reading(&self, now: OffsetDateTime) -> Option<Reading> {
        let previous = self.previous.lock().unwrap_or_else(PoisonError::into_inner);
        let (time, reading) = previous.as_ref()?;
        (now - *time <= MAX_AGE).then(|| reading.clone())
    }

    /// The last measurement, unless it is too old.
    pub fn latest(&self, now: OffsetDateTime) -> Option<Arc<Measurement>> {
        let latest = self.latest.read().unwrap_or_else(PoisonError::into_inner);
        latest.clone().filter(|latest| now - latest.time <= MAX_AGE)
    }
}

fn compare(old: &Reading, new: &Reading, time: OffsetDateTime, window: Duration) -> Measurement {
    let before: HashMap<_, _> = old
        .containers
        .iter()
        .map(|container| (container.id.as_str(), container.counter))
        .collect();
    let mut pods: HashMap<String, Option<BTreeMap<String, Usage>>> = HashMap::new();
    for container in &new.containers {
        let usage = before
            .get(container.id.as_str())
            .and_then(|old| difference(*old, container.counter));
        let pod = pods
            .entry(container.pod.clone())
            .or_insert_with(|| Some(BTreeMap::new()));
        match (usage, pod.as_mut()) {
            (Some(usage), Some(containers)) => {
                containers.insert(container.name.clone(), usage);
            }
            _ => *pod = None,
        }
    }
    Measurement {
        time,
        window,
        node: old
            .node
            .zip(new.node)
            .and_then(|(old, new)| difference(old, new)),
        pods: pods
            .into_iter()
            .filter_map(|(uid, containers)| Some((uid, containers?)))
            .collect(),
    }
}

fn difference(old: Counter, new: Counter) -> Option<Usage> {
    let time = u64::try_from(new.time.checked_sub(old.time)?).ok()?;
    let cpu = u128::from(new.cpu.saturating_sub(old.cpu)) * 1_000_000_000;
    Some(Usage {
        cpu: u64::try_from(cpu.checked_div(time.into())?).ok()?,
        memory: new.memory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000_000;

    fn container(id: &str, name: &str, time: i64, cpu: u64) -> ContainerCounter {
        let counter = Counter {
            time,
            cpu,
            memory: 4096,
        };
        ContainerCounter {
            id: id.to_owned(),
            pod: "pod".to_owned(),
            name: name.to_owned(),
            counter,
        }
    }

    #[test]
    fn usage_is_the_difference_between_readings() {
        let meter = Meter::default();
        let start = OffsetDateTime::UNIX_EPOCH;
        let read = |containers| Reading {
            node: None,
            containers,
        };
        meter.record(start, read(vec![container("1", "a", 0, 100)]));
        assert!(meter.latest(start).is_none());

        // Half a CPU in two seconds.
        let later = start + Duration::seconds(2);
        let half = container("1", "a", 2 * SECOND, 100 + 1_000_000_000);
        meter.record(later, read(vec![half.clone()]));
        let found = meter.latest(later).expect("measurement");
        let usage = found.pods["pod"]["a"];
        assert_eq!((usage.cpu, usage.memory), (500_000_000, 4096));
        assert_eq!(found.window, Duration::seconds(2));

        // A second container is not known yet, so that the Pod is incomplete.
        let new = container("2", "b", 4 * SECOND, 5);
        meter.record(later, read(vec![half.clone(), new.clone()]));
        assert!(meter.latest(later).expect("measurement").pods.is_empty());

        // Without a time difference there is no result either.
        meter.record(later, read(vec![half, new]));
        assert!(meter.latest(later).expect("measurement").pods.is_empty());
        assert!(meter.latest(later + Duration::seconds(91)).is_none());

        // The machine was suspended.
        let morning = later + Duration::hours(8);
        let time = 8 * 3600 * SECOND;
        meter.record(
            morning,
            read(vec![container("1", "a", time, 2_000_000_000)]),
        );
        assert!(meter.latest(morning).is_none());
    }
}
