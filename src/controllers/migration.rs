//! StorageVersionMigrations: objects of a custom type that are stored in an older version are
//! written again, so that they are stored in the current storage version of their type.
//!
//! A pass writes a limited number of objects, so that other controllers do not wait for a large
//! migration. Objects that have the current version already are not written: for them, a write
//! changes nothing, and it would only ask webhooks again.

use serde_json::{Value, json};
use time::Duration;

use super::{Pass, condition, name, scope_of};
use crate::api::document::{at, format_time, is_deleting, items, parse_timestamp, text};
use crate::api::migration::{FAILED, RUNNING, SUCCEEDED};
use crate::api::{ApiError, FieldValidation, Part, Resource, STORAGE_VERSION_MIGRATIONS};

/// Objects that one pass writes at most.
const BATCH: usize = 100;
/// How long a type can be missing after the migration was created, because its definition can
/// come later, as in upstream.
const GRACE: Duration = Duration::minutes(1);
const IN_PROGRESS: &str = "StorageVersionMigrationInProgress";
const SUCCESS: &str = "StorageVersionMigrationSucceeded";
const FAILURE: &str = "StorageVersionMigrationFailed";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let migrations = pass.list(&STORAGE_VERSION_MIGRATIONS)?;
    let has_ended = |migration: &Value| {
        [SUCCEEDED, FAILED].into_iter().any(|kind| {
            condition(migration, kind).is_some_and(|condition| condition["status"] == "True")
        })
    };
    for migration in migrations
        .iter()
        .filter(|migration| !is_deleting(migration) && !has_ended(migration))
    {
        let result = migrate(pass, migration);
        pass.check(migration, result);
    }
    Ok(())
}

/// What a migration has to do.
enum Target {
    /// A custom type, in the version in which its objects are stored.
    Custom(&'static Resource),
    /// A type of the server itself, whose objects always have the current version.
    Server,
    /// A type of another API server, which stores its objects itself.
    Remote,
    Missing,
}

fn target(pass: &Pass, group: &str, plural: &str) -> Target {
    let types = pass.registry.types();
    let custom = types
        .definitions()
        .iter()
        .map(|definition| definition.stored());
    if let Some(resource) = custom
        .into_iter()
        .find(|resource| resource.group == group && resource.plural == plural)
    {
        return Target::Custom(resource);
    }
    let versions = types.versions(group);
    if versions
        .iter()
        .any(|version| types.remote(group, version).is_some())
    {
        return Target::Remote;
    }
    if Resource::find(group, plural).is_some() {
        return Target::Server;
    }
    Target::Missing
}

fn migrate(pass: &mut Pass, migration: &Value) -> Result<(), ApiError> {
    let group = text(migration, &["spec", "resource", "group"]);
    let plural = text(migration, &["spec", "resource", "resource"]);
    let resource = match target(pass, group, plural) {
        Target::Custom(resource) => resource,
        Target::Server => {
            let revision = pass.registry.store().revision().to_string();
            let message = "objects of this type are always stored in the current version";
            return finish(
                pass,
                migration,
                SUCCEEDED,
                SUCCESS,
                message,
                Some(&revision),
            );
        }
        Target::Remote => {
            let message = "another API server stores the objects of this type";
            return finish(pass, migration, FAILED, FAILURE, message, None);
        }
        Target::Missing => {
            let created = text(migration, &["metadata", "creationTimestamp"]);
            let created = parse_timestamp(created).unwrap_or(pass.now);
            if pass.now < created + GRACE {
                pass.wake_at(created + GRACE);
                return Ok(());
            }
            let message = "resource does not exist in discovery";
            return finish(pass, migration, FAILED, FAILURE, message, None);
        }
    };
    if text(migration, &["status", "resourceVersion"]).is_empty() {
        // Writing the status causes the next pass, which starts with the objects.
        return start(pass, migration);
    }
    let version = resource.api_version();
    let stale: Vec<Value> = pass
        .registry
        .list_stored(resource)?
        .into_iter()
        .filter(|object| object["apiVersion"] != version.as_str() && !is_deleting(object))
        .collect();
    for object in stale.iter().take(BATCH) {
        let scope = scope_of(resource, object);
        // In the version in which it is stored, which the write then keeps.
        let result = pass.registry.get(&scope, name(object)).and_then(|current| {
            let validation = FieldValidation::Ignore;
            pass.registry
                .update(&scope, name(object), Part::Main, &current, validation)
        });
        match result {
            Ok(_) => {}
            // Somebody else wrote or deleted the object meanwhile, which stored it in the current
            // version as well. A refusal with the same code leaves the object as it was.
            Err(error) if [404, 409].contains(&error.code) && has_changed(pass, &scope, object) => {
            }
            Err(error) if error.code >= 500 || error.code == 429 => return Err(error),
            // The object does not fit the current version, or an admission check refuses it.
            // Trying again would not change that.
            Err(error) => {
                let message = format!("{} {}: {}", resource.kind, name(object), error.message);
                return finish(pass, migration, FAILED, FAILURE, &message, None);
            }
        }
    }
    if stale.len() > BATCH {
        pass.wake_at(pass.now);
        return Ok(());
    }
    let message = "all objects are stored in the current version";
    finish(pass, migration, SUCCEEDED, SUCCESS, message, None)
}

/// Whether an object is gone or has another revision than when it was listed.
fn has_changed(pass: &Pass, scope: &crate::api::Scope, listed: &Value) -> bool {
    let revision = text(listed, &["metadata", "resourceVersion"]);
    match pass.registry.get(scope, name(listed)) {
        Ok(current) => text(&current, &["metadata", "resourceVersion"]) != revision,
        Err(error) => error.code == 404,
    }
}

/// Note the revision from which on all objects are going to be in the current version.
fn start(pass: &Pass, migration: &Value) -> Result<(), ApiError> {
    let revision = pass.registry.store().revision().to_string();
    let running = new_condition(pass, RUNNING, "True", IN_PROGRESS, "");
    let conditions = with_conditions(migration, vec![running]);
    let status = json!({"resourceVersion": revision, "conditions": conditions});
    write_status(pass, migration, status)
}

fn finish(
    pass: &Pass,
    migration: &Value,
    kind: &str,
    reason: &str,
    message: &str,
    revision: Option<&str>,
) -> Result<(), ApiError> {
    let mut changed = vec![new_condition(pass, kind, "True", reason, message)];
    if condition(migration, RUNNING).is_some() {
        changed.push(new_condition(pass, RUNNING, "False", reason, message));
    }
    let mut status = json!({"conditions": with_conditions(migration, changed)});
    if let Some(revision) = revision
        && text(migration, &["status", "resourceVersion"]).is_empty()
    {
        status["resourceVersion"] = revision.into();
    }
    write_status(pass, migration, status)
}

fn new_condition(pass: &Pass, kind: &str, status: &str, reason: &str, message: &str) -> Value {
    json!({
        "type": kind,
        "status": status,
        "reason": reason,
        "message": message,
        "lastTransitionTime": format_time(pass.now),
    })
}

/// The conditions of the migration, with these ones replaced or added.
fn with_conditions(migration: &Value, changed: Vec<Value>) -> Vec<Value> {
    let mut conditions: Vec<Value> = items(at(migration, &["status", "conditions"])).to_vec();
    for new in changed {
        match conditions
            .iter_mut()
            .find(|condition| condition["type"] == new["type"])
        {
            Some(old) => *old = new,
            None => conditions.push(new),
        }
    }
    conditions
}

/// Write the status if nobody else changed the migration since it was read, so that no other
/// condition is lost.
fn write_status(pass: &Pass, migration: &Value, status: Value) -> Result<(), ApiError> {
    let version = text(migration, &["metadata", "resourceVersion"]);
    let patch = json!({"metadata": {"resourceVersion": version}, "status": status});
    pass.patch(&STORAGE_VERSION_MIGRATIONS, migration, Part::Status, patch)
        .map(drop)
}
