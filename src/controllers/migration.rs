//! StorageVersionMigrations: every object of a type is written again, so that it is stored in the
//! current storage version of its type.

use serde_json::{Value, json};

use super::{Pass, condition, name, scope_of};
use crate::api::document::{at, format_time, is_deleting, items, text};
use crate::api::migration::{FAILED, RUNNING, SUCCEEDED};
use crate::api::{ApiError, FieldValidation, Filter, Part, STORAGE_VERSION_MIGRATIONS, Scope};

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

/// Write all objects of the type again. Objects that are already stored in the current version
/// stay as they are.
fn migrate(pass: &Pass, migration: &Value) -> Result<(), ApiError> {
    let group = text(migration, &["spec", "resource", "group"]);
    let plural = text(migration, &["spec", "resource", "resource"]);
    let types = pass.registry.types();
    let stored = types.stored();
    let Some(resource) = stored
        .into_iter()
        .find(|resource| resource.group == group && resource.plural == plural)
    else {
        let message = "resource does not exist in discovery";
        return finish(pass, migration, FAILED, "ResourceNotFound", message, None);
    };
    let scope = Scope {
        resource,
        namespace: None,
    };
    let (objects, revision) = pass.registry.list(&scope, &Filter::default())?;
    for object in &objects {
        let scope = scope_of(resource, object);
        let written = pass.registry.update(
            &scope,
            name(object),
            Part::Main,
            object,
            FieldValidation::Ignore,
        );
        match written {
            // Somebody else wrote or deleted the object meanwhile, which stored it in the current
            // version as well.
            Err(error) if [404, 409].contains(&error.code) => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
    let message = format!(
        "all {} objects are stored in the current version",
        objects.len()
    );
    let revision = revision.to_string();
    finish(
        pass,
        migration,
        SUCCEEDED,
        "MigrationSucceeded",
        &message,
        Some(&revision),
    )
}

fn finish(
    pass: &Pass,
    migration: &Value,
    kind: &str,
    reason: &str,
    message: &str,
    revision: Option<&str>,
) -> Result<(), ApiError> {
    let now = format_time(pass.now);
    let ending = json!({
        "type": kind,
        "status": "True",
        "reason": reason,
        "message": message,
        "lastTransitionTime": now,
    });
    let running = json!({
        "type": RUNNING,
        "status": "False",
        "reason": reason,
        "message": message,
        "lastTransitionTime": now,
    });
    let old = items(at(migration, &["status", "conditions"])).iter();
    let others = old.filter(|condition| ![kind, RUNNING].contains(&text(condition, &["type"])));
    let conditions: Vec<Value> = others.cloned().chain([running, ending]).collect();
    let mut status = json!({"conditions": conditions});
    if let Some(revision) = revision {
        status["resourceVersion"] = revision.into();
    }
    let patch = json!({"status": status});
    pass.patch(&STORAGE_VERSION_MIGRATIONS, migration, Part::Status, patch)
        .map(drop)
}
