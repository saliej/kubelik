//! Measures how much the containers and the node use.

use std::convert::Infallible;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::{MissedTickBehavior, interval};
use tracing::warn;

use super::cri::Client;
use crate::telemetry::Telemetry;
use crate::usage::{Counter, Meter, Reading};

/// The same as in the metrics server.
const INTERVAL: Duration = Duration::from_secs(15);
/// The unit of times in `/proc/stat`. It is the same on all architectures that kubelik supports.
const TICK: u64 = 10_000_000;

/// Read all counters regularly.
pub(super) async fn measure(
    client: Client,
    meter: Arc<Meter>,
    telemetry: Arc<Telemetry>,
) -> Infallible {
    let mut works = true;
    let mut ticks = interval(INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        match client.container_usage().await {
            Ok(containers) => {
                let now = OffsetDateTime::now_utc();
                let node = read_node(now);
                meter.record(now, Reading { node, containers });
                works = true;
                telemetry.report("metrics", Ok(()));
            }
            Err(status) => {
                let message = format!("cannot measure containers: {}", status.message());
                if works {
                    warn!("{message}");
                }
                works = false;
                telemetry.report("metrics", Err(message));
            }
        }
    }
}

fn read_node(now: OffsetDateTime) -> Option<Counter> {
    Some(Counter {
        time: i64::try_from(now.unix_timestamp_nanos()).ok()?,
        cpu: cpu_time(&fs::read_to_string("/proc/stat").ok()?)?,
        memory: used_memory(&fs::read_to_string("/proc/meminfo").ok()?)?,
    })
}

/// The time that all CPUs were busy, in nanoseconds.
fn cpu_time(stat: &str) -> Option<u64> {
    let line = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
    let ticks: Vec<u64> = line
        .split_ascii_whitespace()
        .map_while(|field| field.parse().ok())
        .collect();
    // user, nice, system, idle, iowait, irq, softirq, steal. The rest is part of the first two.
    let [user, nice, system, _, _, irq, softirq, ..] = ticks[..] else {
        return None;
    };
    Some((user + nice + system + irq + softirq) * TICK)
}

/// The memory in use without files that were not needed for some time, in bytes. This is how the
/// kubelet computes it.
fn used_memory(meminfo: &str) -> Option<u64> {
    let read = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_ascii_whitespace().next()?.parse().ok()
    };
    let used = read("MemTotal:")?.checked_sub(read("MemFree:")?)?;
    Some(used.saturating_sub(read("Inactive(file):")?) * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_of_the_node_are_understood() {
        let stat = "cpu  10 2 3 1000 50 4 5 6 7 8\ncpu0 1 1 1 1 1 1 1 1 1 1\n";
        assert_eq!(cpu_time(stat), Some(24 * TICK));
        assert_eq!(cpu_time("cpu  1 2"), None);
        let memory = "MemTotal: 1000 kB\nMemFree: 300 kB\nInactive(file):  200 kB\n";
        assert_eq!(used_memory(memory), Some(500 * 1024));
        assert_eq!(used_memory("MemTotal: 1000 kB\n"), None);
        assert!(read_node(OffsetDateTime::now_utc()).is_some());
    }
}
