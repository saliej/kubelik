//! Controllers and the scheduler.
//!
//! Every controller is a pass over the current objects that moves them closer to the desired state.
//! Passes do not keep state, so that they can be repeated at any time. A pass that has nothing to
//! do does not write, which ends the sequence of passes that a change causes.

mod api_groups;
mod api_service;
mod autoscaler;
mod certificates;
mod cluster_role;
mod cron_job;
mod custom_metrics;
mod daemon_set;
mod deployment;
mod disruption;
mod endpoints;
#[cfg(test)]
pub(crate) mod fuzz;
mod garbage;
mod job;
mod migration;
mod pods;
mod quota;
mod recorder;
mod replica_set;
mod revisions;
mod scheduler;
mod service_account;
mod stateful_set;
mod taints;
mod timer;
mod volumes;

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::watch::Receiver;
use tokio::time::sleep;
use tracing::{error, warn};

pub use autoscaler::Autoscaling;
pub use custom_metrics::Source as MetricSource;
pub(crate) use recorder::{EventKind, record, record_once};
pub(crate) use revisions::short_hash;
pub(crate) use scheduler::{host_ports, is_everywhere, is_tolerated, tolerates};
pub(crate) use volumes::{
    NODE_ANNOTATION, PROVISIONED_ANNOTATION, PROVISIONER_ANNOTATION, claims_of, is_owned_by,
};

use crate::addons;
use crate::api::document::{at, items, name, parse_timestamp, text};
use crate::api::{
    ApiError, EVENTS, FieldValidation, Filter, LEASES, Part, PatchType, Registry, Resource, Scope,
};
use crate::auth::Authority;
use crate::config::AddonsConfig;
use crate::datastore::{Event, EventType, Revision, StoreError, Watch};
use crate::telemetry::Telemetry;

/// Time until a failed operation is tried again if nothing else happens.
const RETRY: Duration = Duration::seconds(5);
/// Changes of these types never require action, but happen all the time.
const UNWATCHED: [&Resource; 2] = [&EVENTS, &LEASES];

/// The types whose changes can require action. Garbage collection looks at all of them.
fn watched(registry: &Registry) -> Vec<&'static Resource> {
    let mut resources = registry.types().stored();
    resources.retain(|resource| {
        !UNWATCHED
            .iter()
            .any(|other| std::ptr::eq(*other, *resource))
    });
    resources
}

/// What the controllers need to know about the server.
#[derive(Clone)]
pub struct Settings {
    pub authority: Authority,
    /// The certificate authority for servers that extend the API.
    pub front_ca: Receiver<Arc<str>>,
    /// The port of the API server.
    pub api_port: u16,
    /// `None` if add-ons cannot run here. They stay as they are.
    pub addons: Option<AddonsConfig>,
    pub autoscaling: Autoscaling,
    pub telemetry: Arc<Telemetry>,
    /// Issues certificates for approved requests. `None` if nobody may.
    pub signer: Option<crate::pki::Signer>,
}

/// Collects when the next pass is necessary even if nothing changes.
pub struct Pass<'a> {
    registry: &'a Registry,
    now: OffsetDateTime,
    wake: Option<OffsetDateTime>,
    /// A failure that is the fault of the server and not of an object.
    failure: Option<ApiError>,
}

impl Pass<'_> {
    fn wake_at(&mut self, time: OffsetDateTime) {
        self.wake = Some(self.wake.map_or(time, |wake| wake.min(time)));
    }

    /// Log a failure and try again later. Conflicts and missing objects are normal: somebody else
    /// changed the object, which causes another pass anyway. Nothing can be created in a namespace
    /// that is being deleted, and the owners disappear as well.
    fn check(&mut self, object: &Value, result: Result<(), ApiError>) {
        if let Err(error) = result {
            if error.is_namespace_terminating() {
                return;
            }
            if ![404, 409].contains(&error.code) {
                let kind = text(object, &["kind"]);
                warn!(
                    "{kind} {}/{}: {}",
                    namespace(object),
                    name(object),
                    error.message
                );
            }
            self.wake_at(self.now + RETRY);
            if error.code >= 500 {
                self.failure = Some(error);
            }
        }
    }

    fn list(&self, resource: &'static Resource) -> Result<Vec<Value>, ApiError> {
        let scope = Scope {
            resource,
            namespace: None,
        };
        Ok(self.registry.list(&scope, &Filter::default())?.0)
    }

    /// Apply a JSON merge patch if the object is still the same one.
    fn patch(
        &self,
        resource: &'static Resource,
        object: &Value,
        part: Part,
        mut patch: Value,
    ) -> Result<Value, ApiError> {
        patch["metadata"]["uid"] = object["metadata"]["uid"].clone();
        let written = self.registry.patch(
            &scope_of(resource, object),
            name(object),
            part,
            PatchType::Merge,
            &patch,
            FieldValidation::Ignore,
        )?;
        Ok(written.object)
    }
}

type Controller = fn(&mut Pass, &Settings) -> Result<(), ApiError>;

/// All controllers, in the order in which they run.
const CONTROLLERS: [(&str, Controller); 21] = [
    ("garbage", |pass, _| garbage::collect(pass)),
    // Before Pods can start, because they need the certificate authority.
    ("service accounts", |pass, settings| {
        service_account::reconcile(pass, &settings.authority)
    }),
    ("the API", |pass, settings| {
        api_service::reconcile(pass, settings.api_port)
    }),
    ("groups of the API", |pass, settings| {
        let front_ca = settings.front_ca.borrow().clone();
        api_groups::reconcile(pass, &settings.authority.ca_certificate, &front_ca)
    }),
    ("add-ons", |pass, settings| {
        if let Some(config) = &settings.addons {
            for (object, error) in addons::reconcile(pass.registry, config) {
                pass.check(&object, Err(error));
            }
        }
        Ok(())
    }),
    ("cluster roles", |pass, _| cluster_role::reconcile(pass)),
    ("cron jobs", |pass, _| cron_job::reconcile(pass)),
    ("jobs", |pass, _| job::reconcile(pass)),
    ("autoscalers", |pass, settings| {
        autoscaler::reconcile(pass, &settings.autoscaling)
    }),
    ("deployments", |pass, _| deployment::reconcile(pass)),
    ("replica sets", |pass, _| replica_set::reconcile(pass)),
    ("stateful sets", |pass, _| stateful_set::reconcile(pass)),
    ("daemon sets", |pass, _| daemon_set::reconcile(pass)),
    ("taints", |pass, _| taints::reconcile(pass)),
    ("volumes", |pass, _| volumes::reconcile(pass)),
    ("scheduling", |pass, _| scheduler::schedule(pass)),
    ("endpoints", |pass, _| endpoints::reconcile(pass)),
    ("disruption budgets", |pass, _| disruption::reconcile(pass)),
    ("quotas", |pass, _| quota::reconcile(pass)),
    ("storage version migrations", |pass, _| {
        migration::reconcile(pass)
    }),
    ("certificate signing requests", |pass, settings| {
        certificates::reconcile(pass, settings.signer.as_ref())
    }),
];

/// Run every controller once. Returns when to run them again even if nothing changes.
pub fn reconcile(
    registry: &Registry,
    settings: &Settings,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, ApiError> {
    let mut pass = Pass {
        registry,
        now,
        wake: None,
        failure: None,
    };
    let mut result = Ok(());
    // An error or a mistake in one controller must not stop the others.
    for (name, controller) in CONTROLLERS {
        let work = AssertUnwindSafe(|| controller(&mut pass, settings));
        let outcome = catch_unwind(work).unwrap_or_else(|_| {
            let message = format!("the controller for {name} panicked");
            Err(ApiError::internal(&io::Error::other(message)))
        });
        let failure = pass.failure.take();
        let outcome = outcome.and(failure.map_or(Ok(()), Err));
        if let Err(mut error) = outcome {
            warn!("{name}: {}", error.message);
            settings.telemetry.count_error(name);
            error.message = format!("{name}: {}", error.message);
            result = Err(error);
        }
    }
    result.map(|()| pass.wake)
}

/// Run the controllers whenever something changes.
pub async fn run(registry: Arc<Registry>, settings: Settings) {
    let telemetry = settings.telemetry.clone();
    let mut front_ca = settings.front_ca.clone();
    let mut revisions = registry.store().revisions();
    let mut position = *revisions.borrow_and_update();
    loop {
        let (worker, settings) = (registry.clone(), settings.clone());
        let work = move || reconcile(&worker, &settings, OffsetDateTime::now_utc());
        let start = Instant::now();
        let result = tokio::task::spawn_blocking(work).await;
        telemetry.count_pass(start.elapsed());
        let result = match result {
            Ok(Ok(wake)) => Ok(wake),
            Ok(Err(error)) => Err(error.message),
            Err(error) => Err(error.to_string()),
        };
        telemetry.report("controllers", result.clone().map(drop));
        let wake = result.unwrap_or_else(|error| {
            error!("controllers failed: {error}");
            Some(OffsetDateTime::now_utc() + RETRY)
        });
        let timer = async {
            let Some(wake) = wake else {
                return std::future::pending().await;
            };
            if let Err(error) = timer::sleep_until(wake).await {
                error!("cannot set a timer: {error}");
                let delay = wake - OffsetDateTime::now_utc();
                sleep(StdDuration::try_from(delay).unwrap_or_default()).await;
            }
        };
        tokio::pin!(timer);
        loop {
            let registry = registry.clone();
            let after = position;
            let check = move || changed_since(&registry, &watched(&registry), after);
            match tokio::task::spawn_blocking(check).await {
                Ok(Ok((is_relevant, current))) => {
                    position = current;
                    if is_relevant {
                        break;
                    }
                }
                // A new pass looks at everything and does not need the history.
                _ => {
                    position = *revisions.borrow_and_update();
                    break;
                }
            }
            tokio::select! {
                changed = revisions.changed() => if changed.is_err() {
                    return;
                },
                () = &mut timer => break,
                Ok(()) = front_ca.changed() => break,
            }
        }
    }
}

/// Whether an object of these types changed, and the revision up to which this was checked.
pub(crate) fn changed_since(
    registry: &Registry,
    resources: &[&'static Resource],
    after: Revision,
) -> Result<(bool, Revision), StoreError> {
    let current = registry.store().revision();
    for resource in resources {
        let scope = Scope {
            resource,
            namespace: None,
        };
        let mut watch: Watch = registry.store().watch(scope.selector(), after)?;
        while let Some(event) = watch.next(StdDuration::ZERO)? {
            if !resource.is_custom() || concerns_others(&event) {
                return Ok((true, current));
            }
        }
    }
    Ok((false, current))
}

/// Whether a change of a custom object can require action. Only garbage collection looks at them, and
/// their own controllers can change them all the time.
fn concerns_others(event: &Event) -> bool {
    let Some(previous) = &event.previous else {
        return true;
    };
    let is_new =
        |key| at(previous, &["metadata", key]) != at(&event.object.value, &["metadata", key]);
    event.event_type == EventType::Deleted
        || ["ownerReferences", "finalizers", "deletionTimestamp"]
            .into_iter()
            .any(is_new)
}

fn namespace(object: &Value) -> &str {
    text(object, &["metadata", "namespace"])
}

fn uid(object: &Value) -> &str {
    text(object, &["metadata", "uid"])
}

fn scope_of(resource: &'static Resource, object: &Value) -> Scope {
    let namespace = resource.namespaced.then(|| namespace(object).to_owned());
    Scope {
        resource,
        namespace,
    }
}

fn number(object: &Value, path: &[&str]) -> i64 {
    at(object, path).as_i64().unwrap_or(0)
}

/// The UID of the object that manages this one.
fn controller_uid(object: &Value) -> Option<&str> {
    items(at(object, &["metadata", "ownerReferences"]))
        .iter()
        .find(|owner| owner["controller"] == true)
        .map(|owner| text(owner, &["uid"]))
}

fn owner_reference(owner: &Value) -> Value {
    json!({
        "apiVersion": owner["apiVersion"],
        "kind": owner["kind"],
        "name": owner["metadata"]["name"],
        "uid": owner["metadata"]["uid"],
        "controller": true,
        "blockOwnerDeletion": true,
    })
}

/// Find a condition by its type.
pub(crate) fn condition<'a>(object: &'a Value, kind: &str) -> Option<&'a Value> {
    items(at(object, &["status", "conditions"]))
        .iter()
        .find(|condition| condition["type"] == kind)
}

fn is_ready(pod: &Value) -> bool {
    condition(pod, "Ready").is_some_and(|condition| condition["status"] == "True")
}

/// Whether a Pod is available now. If it is going to be, this also plans the next pass.
fn is_available(pass: &mut Pass, pod: &Value, min_ready_seconds: i64) -> bool {
    match available_at(pod, min_ready_seconds) {
        Some(time) if time > pass.now => {
            pass.wake_at(time);
            false
        }
        time => time.is_some(),
    }
}

/// When a Pod counts as available: after being ready for `min_ready_seconds`.
fn available_at(pod: &Value, min_ready_seconds: i64) -> Option<OffsetDateTime> {
    let ready = condition(pod, "Ready").filter(|condition| condition["status"] == "True")?;
    let since = parse_timestamp(text(ready, &["lastTransitionTime"]));
    let since = since.unwrap_or(OffsetDateTime::UNIX_EPOCH);
    Some(since.saturating_add(Duration::seconds(min_ready_seconds)))
}
