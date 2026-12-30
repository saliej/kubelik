//! Kubernetes API semantics on top of the datastore, independent of HTTP.
//!
//! All calls block, like those of the datastore.

mod admission;
pub(crate) mod aggregation;
mod autoscaling;
mod autoscaling_v1;
mod batch;
pub(crate) mod certificates;
mod conditions;
pub(crate) mod configuration;
mod conversion;
pub(crate) mod cron;
pub(crate) mod custom;
pub(crate) mod devices;
mod disruption;
pub(crate) mod document;
mod enforcement;
mod error;
pub(crate) mod event;
mod fields;
mod flow_control;
pub(crate) mod format;
#[cfg(test)]
mod fuzz;
mod helm;
mod json_path;
mod lease;
mod limits;
mod managed;
pub(crate) mod migration;
mod namespace;
mod networking;
mod node;
mod page;
mod patch;
pub(crate) mod pod;
pub(crate) mod pod_certificates;
mod pod_security;
mod policies;
mod priority;
mod quota;
pub(crate) mod rbac;
pub(crate) mod registration;
pub(crate) mod regular;
mod resource;
mod rules;
mod runtime_class;
mod scale;
pub(crate) mod schema;
mod schema_types;
mod selector;
pub(crate) mod service;
pub(crate) mod service_account;
pub(crate) mod storage;
mod structural;
mod table;
pub(crate) mod validation;
mod validations;
mod workload;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tracing::warn;

pub use admission::Caller;
pub(crate) use admission::Requester;
pub(crate) use autoscaling::rules as scaling_rules;
pub(crate) use custom::Types;
pub(crate) use disruption::protects;
pub use error::{ApiError, Cause};
pub use page::{Listed, Page};
pub(crate) use pod::{reserved, totals};
pub(crate) use quota::describe as describe_usage;
pub use resource::{
    API_SERVICES, CERTIFICATE_SIGNING_REQUESTS, CLUSTER_ROLE_BINDINGS, CLUSTER_ROLES,
    CLUSTER_TRUST_BUNDLES, CONFIG_MAPS, CONTROLLER_REVISIONS, CRON_JOBS, CSI_DRIVERS, CSI_NODES,
    CSI_STORAGE_CAPACITIES, CUSTOM_RESOURCE_DEFINITIONS, DAEMON_SETS, DEPLOYMENTS, DEVICE_CLASSES,
    DEVICE_TAINT_RULES, ENDPOINT_SLICES, ENDPOINTS, EVENTS, FLOW_SCHEMAS, HELM_CHARTS,
    HORIZONTAL_POD_AUTOSCALERS, INGRESS_CLASSES, INGRESSES, IP_ADDRESSES, JOBS, LEASES,
    LIMIT_RANGES, MUTATING_POLICIES, MUTATING_POLICY_BINDINGS, MUTATING_WEBHOOKS, NAMESPACES,
    NETWORK_POLICIES, NEW_EVENTS, NODES, PERSISTENT_VOLUME_CLAIMS, PERSISTENT_VOLUMES,
    POD_CERTIFICATE_REQUESTS, POD_DISRUPTION_BUDGETS, POD_TEMPLATES, PODS, PRIORITY_CLASSES,
    PRIORITY_LEVELS, REPLICA_SETS, REPLICATION_CONTROLLERS, RESOURCE_CLAIM_TEMPLATES,
    RESOURCE_CLAIMS, RESOURCE_QUOTAS, RESOURCE_SLICES, RESOURCES, REVIEWS, ROLE_BINDINGS, ROLES,
    RUNTIME_CLASSES, Resource, Review, SECRETS, SERVICE_ACCOUNTS, SERVICE_CIDRS, SERVICES,
    STATEFUL_SETS, STORAGE_CLASSES, STORAGE_VERSION_MIGRATIONS, USAGE_GROUP, VALIDATING_POLICIES,
    VALIDATING_POLICY_BINDINGS, VALIDATING_WEBHOOKS, VOLUME_ATTACHMENTS, VOLUME_ATTRIBUTES_CLASSES,
};
pub(crate) use scale::{Change as ScaleChange, replicas, selector};
pub use selector::Filter;
pub(crate) use selector::{format_selector, matches_labels, parse_selector, selector_of};
pub(crate) use table::short_duration;
pub use table::{RowObject, table};
pub(crate) use validation::{check_sub_path, is_dns_subdomain, quantity, quantity_text};
pub(crate) use workload::{share, with_claims};

use crate::datastore::{Object, ResourceKey, Revision, Selector, Store, StoreError, Watch};
use document::{
    at, has_finalizers, is_deleting, items, name, new_uid, now_timestamp, object_mut,
    random_suffix, remove_metadata, set_metadata, text, timestamp, unknown_fields,
};

use admission::{Attributes, Hooks};
use managed::Writer;
use rules::Rules;

const CLASSES: Scope = Scope {
    resource: &STORAGE_CLASSES,
    namespace: None,
};

/// How often a generated name is replaced when it is already taken.
const NAME_ATTEMPTS: usize = 8;

/// A resource type in one namespace, in all namespaces, or without namespaces.
#[derive(Clone)]
pub struct Scope {
    pub resource: &'static Resource,
    pub namespace: Option<String>,
}

impl Scope {
    fn key(&self, name: &str) -> ResourceKey {
        let namespace = self.namespace.as_deref().unwrap_or_default();
        ResourceKey::new(self.resource.group, self.resource.plural, namespace, name)
    }

    pub(crate) fn selector(&self) -> Selector {
        Selector::new(
            self.resource.group,
            self.resource.plural,
            self.namespace.as_deref(),
        )
    }
}

/// What to do with fields that the resource type does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldValidation {
    Ignore,
    Warn,
    Strict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchType {
    /// A list of operations (RFC 6902).
    Json,
    Merge,
    Strategic,
    /// The fields that a manager wants. Other managers keep theirs, unless `force` is set.
    Apply {
        force: bool,
    },
}

/// Which part of an object a request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Everything except the status and the containers for debugging.
    Main,
    Status,
    /// The containers for debugging in a Pod.
    EphemeralContainers,
    /// The number of replicas.
    Scale,
    /// What keeps a deleted namespace.
    Finalizers,
    /// The decision about a request for a certificate.
    Approval,
    /// The resources of the containers of a Pod.
    Resize,
}

/// A stored object and warnings for the client.
#[derive(Debug)]
pub struct Written {
    pub object: Value,
    pub warnings: Vec<String>,
    /// The object did not exist before.
    pub is_new: bool,
}

impl Written {
    /// Add the warnings about fields that are no longer in the object.
    fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        for warning in warnings {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
        self
    }
}

/// What a request makes of an object.
enum Edit {
    /// Contains who owns which field.
    Applied(Value),
    Other(Value),
}

/// Keeps an object until its dependents are gone.
pub(crate) const FOREGROUND_FINALIZER: &str = "foregroundDeletion";
/// Keeps an object until its dependents no longer refer to it.
pub(crate) const ORPHAN_FINALIZER: &str = "orphan";

/// What happens to the objects that belong to a deleted object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Propagation {
    /// They are deleted afterwards.
    #[default]
    Background,
    /// They are deleted first.
    Foreground,
    /// They stay.
    Orphan,
}

#[derive(Debug, Clone, Default)]
pub struct DeleteOptions {
    pub propagation: Propagation,
    pub grace_period_seconds: Option<i64>,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
}

#[derive(Debug)]
pub enum Deleted {
    /// The object is gone. Contains its last state.
    Removed(Value),
    /// The object is marked and is removed later.
    Terminating(Value),
}

/// Decides about the final form of an object before it is stored. Gets the new and the old version.
pub(crate) type Guard<'a> = &'a dyn Fn(&Value, Option<&Value>) -> Result<(), ApiError>;

const NO_GUARD: Guard = &|_, _| Ok(());

/// Reads and writes API objects.
pub struct Registry {
    store: Store,
    locks: Arc<Locks>,
    /// Who makes the changes, for `managedFields`.
    manager: Arc<str>,
    /// Who sends the requests, for webhooks.
    requester: Requester,
    /// Fields that occur more than once in the request.
    duplicates: Arc<[String]>,
}

#[derive(Default)]
struct Locks {
    /// Creating an object in a namespace takes a read lock, and removing a namespace takes the
    /// write lock. This prevents objects without a namespace.
    namespaces: RwLock<()>,
    /// Held while a Service is written, so that no two of them get the same address or port.
    services: Mutex<()>,
    /// Held while an object is compared with the quotas of its namespace.
    quotas: Mutex<()>,
    /// Held while definitions of types are compared with each other.
    definitions: Mutex<()>,
    /// All types. Changes together with their definitions.
    types: RwLock<Arc<Types>>,
    /// All webhooks. Changes together with their configurations.
    hooks: RwLock<Arc<Hooks>>,
    /// Reaches webhooks. Missing until the server runs.
    caller: OnceLock<Arc<dyn Caller>>,
    /// Webhooks that did not answer in time, and how long parts of the server do not ask them.
    silent: Mutex<HashMap<String, Instant>>,
    /// How many requests wait for webhooks.
    waiting: AtomicUsize,
    /// Groups and kinds of custom types that existed since the start and are gone.
    ended: Mutex<HashSet<(String, String)>>,
}

impl Registry {
    /// Create the system namespaces and continue interrupted namespace deletions.
    pub fn new(store: Store) -> Result<Self, ApiError> {
        let registry = Self {
            store,
            locks: Arc::default(),
            manager: "kubelik".into(),
            requester: Requester::internal("kubelik"),
            duplicates: Arc::default(),
        };
        let scope = Scope {
            resource: &NAMESPACES,
            namespace: None,
        };
        for name in namespace::PROTECTED {
            let document = json!({"metadata": {"name": name}});
            match registry.create(&scope, document, FieldValidation::Strict) {
                Err(error) if error.reason != "AlreadyExists" => return Err(error),
                _ => {}
            }
        }
        let classes = Scope {
            resource: &PRIORITY_CLASSES,
            namespace: None,
        };
        for class in priority::system_classes() {
            match registry.create(&classes, class, FieldValidation::Strict) {
                Err(error) if error.reason != "AlreadyExists" => return Err(error),
                _ => {}
            }
        }
        let levels = flow_control::levels().map(|level| (&PRIORITY_LEVELS, level));
        let schemas = flow_control::schemas().map(|schema| (&FLOW_SCHEMAS, schema));
        for (resource, object) in levels.into_iter().chain(schemas) {
            let scope = Scope {
                resource,
                namespace: None,
            };
            match registry.create(&scope, object, FieldValidation::Strict) {
                Err(error) if error.reason != "AlreadyExists" => return Err(error),
                _ => {}
            }
        }
        let networks = Scope {
            resource: &SERVICE_CIDRS,
            namespace: None,
        };
        let network = networking::service_network();
        match registry.create(&networks, network, FieldValidation::Strict) {
            Err(error) if error.reason != "AlreadyExists" => return Err(error),
            _ => {}
        }
        registry.ensure_policy()?;
        registry.settle_definitions()?;
        // Not before the objects above exist: nothing can reach webhooks yet, and one that has to
        // agree would prevent the start.
        registry.settle_hooks()?;
        for definition in registry.types().definitions() {
            if let Err(error) = registry.finish_definition(&definition.name) {
                warn!("cannot delete {}: {}", definition.name, error.message);
            }
        }
        for namespace in registry.list(&scope, &Filter::default())?.0 {
            // One namespace must not prevent the start. Another change in it tries again.
            if let Err(error) = registry.finish_namespace(name(&namespace)) {
                warn!(
                    "cannot delete namespace {}: {}",
                    name(&namespace),
                    error.message
                );
            }
        }
        Ok(registry)
    }

    /// The same registry for requests that are checked and answered, but change nothing.
    pub fn dry_run(&self) -> Self {
        Self {
            store: self.store.dry_run(),
            ..self.share()
        }
    }

    /// Another handle for the same registry.
    fn share(&self) -> Self {
        Self {
            store: self.store.clone(),
            locks: self.locks.clone(),
            manager: self.manager.clone(),
            requester: self.requester.clone(),
            duplicates: self.duplicates.clone(),
        }
    }

    /// The same registry for the changes of another part of the server.
    pub fn for_manager(&self, manager: &str) -> Self {
        Self {
            manager: manager.into(),
            requester: Requester::internal(manager),
            ..self.share()
        }
    }

    /// The same registry for the changes of a client.
    pub(crate) fn for_client(&self, manager: &str, requester: Requester) -> Self {
        Self {
            manager: manager.into(),
            requester,
            ..self.share()
        }
    }

    /// The same registry for one request, in which these fields occur more than once.
    pub fn with_duplicates(&self, duplicates: Vec<String>) -> Self {
        Self {
            duplicates: duplicates.into(),
            ..self.share()
        }
    }

    fn writer<'a>(&'a self, rules: &'a Rules, part: Part) -> Writer<'a> {
        Writer {
            resource: rules.resource,
            manager: &self.manager,
            part,
            schema: rules.schema(),
        }
    }

    /// All types that the server has at the moment.
    pub fn types(&self) -> Arc<Types> {
        let types = self.locks.types.read();
        types.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn rules(&self, resource: &'static Resource) -> Result<Rules, ApiError> {
        Rules::new(resource, &self.types())
    }

    /// Decide about the names in all definitions of types, and let the server use them.
    fn settle_definitions(&self) -> Result<(), ApiError> {
        if self.store.is_dry_run() {
            return Ok(());
        }
        let _guard = self.locks.definitions.lock();
        let scope = Scope {
            resource: &CUSTOM_RESOURCE_DEFINITIONS,
            namespace: None,
        };
        let mut objects = self.store.list(&scope.selector())?.items;
        // Those that have their names already keep them.
        objects.sort_by_key(|object| {
            let created = text(&object.value, &["metadata", "creationTimestamp"]);
            let is_accepted = custom::has_condition(&object.value, "NamesAccepted");
            (!is_accepted, created.to_owned())
        });
        let mut all: Vec<_> = objects.iter().map(|object| object.value.clone()).collect();
        // Whoever sees that a type is established can use it immediately: from the first change on,
        // everybody else has to wait for the new types.
        let mut locked = None;
        let lock = || {
            let types = self.locks.types.write();
            types.unwrap_or_else(PoisonError::into_inner)
        };
        for (index, mut object) in objects.into_iter().enumerate() {
            loop {
                let mut new = object.value.clone();
                custom::settle(&mut new, &all);
                if new == object.value {
                    all[index] = new;
                    break;
                }
                locked.get_or_insert_with(lock);
                match self.store.update(&object.key, object.revision, new) {
                    Ok(object) => {
                        all[index] = object.value;
                        break;
                    }
                    Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                    Err(error) => return Err(error.into()),
                }
                // Changed in the meantime. Decide again.
                let Some(latest) = self.store.get(&object.key)? else {
                    all[index] = Value::Null;
                    break;
                };
                object = latest;
            }
        }
        let services = Scope {
            resource: &API_SERVICES,
            namespace: None,
        };
        let services = self.store.list(&services.selector())?.items.into_iter();
        let services: Vec<_> = services.map(|object| object.value).collect();
        let previous = match &locked {
            Some(types) => Arc::clone(types),
            None => self.types(),
        };
        let types = Arc::new(Types::new(&all, &services, &previous));
        *locked.unwrap_or_else(lock) = types;
        Ok(())
    }

    /// Delete the objects of a type whose definition is being deleted, and the definition itself
    /// once there are none.
    fn finish_definition(&self, name: &str) -> Result<(), ApiError> {
        let scope = Scope {
            resource: &CUSTOM_RESOURCE_DEFINITIONS,
            namespace: None,
        };
        let key = scope.key(name);
        let is_ending = |object: &Option<Object>| {
            object
                .as_ref()
                .is_some_and(|object| is_deleting(&object.value))
        };
        if !is_ending(&self.store.get(&key)?) {
            return Ok(());
        }
        let mut namespaces = HashSet::new();
        {
            // Nobody creates objects from here on.
            let guard = self.locks.namespaces.write();
            let _guard = guard.unwrap_or_else(PoisonError::into_inner);
            self.settle_definitions()?;
            let types = self.types();
            let definition = types.definitions().iter().find(|other| other.name == name);
            let mut remaining = 0;
            if let Some(definition) = definition {
                let stored = definition.stored();
                let kind = (stored.group.to_owned(), stored.kind.to_owned());
                let ended = self.locks.ended.lock();
                ended.unwrap_or_else(PoisonError::into_inner).insert(kind);
                let contents = Scope {
                    resource: definition.stored(),
                    namespace: None,
                };
                for object in self.store.list(&contents.selector())?.items {
                    let (namespace, name) = (object.key.namespace, object.key.name);
                    let contents = Scope {
                        resource: contents.resource,
                        namespace: Some(namespace.clone()).filter(|name| !name.is_empty()),
                    };
                    match self.mark_or_remove(&contents, &name, &DeleteOptions::default()) {
                        Ok(Deleted::Removed(_)) => {
                            namespaces.insert(namespace);
                        }
                        Ok(Deleted::Terminating(_)) => remaining += 1,
                        Err(error) if error.code == 404 => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            while remaining == 0
                && let Some(object) = self.store.get(&key)?
                && is_deleting(&object.value)
            {
                let mut new = object.value.clone();
                let mut finalizers = items(at(&new, &["metadata", "finalizers"])).to_vec();
                finalizers.retain(|entry| entry != custom::CLEANUP_FINALIZER);
                let result = if finalizers.is_empty() {
                    self.store.delete(&key, Some(object.revision))
                } else {
                    set_metadata(&mut new, "finalizers", finalizers);
                    if new == object.value {
                        break;
                    }
                    self.store.update(&key, object.revision, new)
                };
                match result {
                    Ok(_) | Err(StoreError::NotFound(_)) => break,
                    Err(StoreError::Conflict { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            self.settle_definitions()?;
        }
        for namespace in namespaces.iter().filter(|name| !name.is_empty()) {
            self.finish_namespace(namespace)?;
        }
        Ok(())
    }

    /// Whether there was a custom type, but its definition and all its objects are gone.
    pub(crate) fn has_ended(&self, group: &str, kind: &str) -> bool {
        let is_same = |resource: &Resource| resource.group == group && resource.kind == kind;
        let types = self.types();
        if types
            .definitions()
            .iter()
            .any(|definition| is_same(definition.stored()))
        {
            return false;
        }
        let ended = self.locks.ended.lock();
        let ended = ended.unwrap_or_else(PoisonError::into_inner);
        ended.contains(&(group.to_owned(), kind.to_owned()))
    }

    /// Continue the deletions that can wait for an object that is gone now.
    fn finish_others(&self, scope: &Scope) -> Result<(), ApiError> {
        if scope.resource.custom.is_some()
            && let Some(definition) = self.types().definition(scope.resource)
            && definition.is_ending
        {
            self.finish_definition(&definition.name)?;
        }
        match &scope.namespace {
            Some(namespace) => self.finish_namespace(namespace),
            None => Ok(()),
        }
    }

    /// Create the default roles and bindings, and add what is missing in existing ones, unless the
    /// administrator turned this off.
    fn ensure_policy(&self) -> Result<(), ApiError> {
        let roles = rbac::cluster_roles().into_iter();
        let bindings = rbac::cluster_role_bindings().into_iter();
        let roles = roles.map(|role| (&CLUSTER_ROLES, "rules", role));
        let bindings = bindings.map(|binding| (&CLUSTER_ROLE_BINDINGS, "subjects", binding));
        for (resource, list, wanted) in roles.chain(bindings) {
            let scope = Scope {
                resource,
                namespace: None,
            };
            let name = name(&wanted).to_owned();
            let Some(object) = self.store.get(&scope.key(&name))? else {
                self.create(&scope, wanted, FieldValidation::Strict)?;
                continue;
            };
            let auto_update = ["metadata", "annotations", rbac::AUTO_UPDATE];
            // The controller fills combined roles.
            if text(&object.value, &auto_update) != "true" || !wanted["aggregationRule"].is_null() {
                continue;
            }
            let mut entries = items(&object.value[list]).to_vec();
            for entry in items(&wanted[list]) {
                if !entries.contains(entry) {
                    entries.push(entry.clone());
                }
            }
            let patch = json!({list: entries});
            let validation = FieldValidation::Ignore;
            self.patch(
                &scope,
                &name,
                Part::Main,
                PatchType::Merge,
                &patch,
                validation,
            )?;
        }
        Ok(())
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn get(&self, scope: &Scope, name: &str) -> Result<Value, ApiError> {
        let rules = self.rules(scope.resource)?;
        self.present_one(&rules, to_document(self.find(scope, name)?))
    }

    /// Return the matching objects and the revision of the list.
    pub fn list(&self, scope: &Scope, filter: &Filter) -> Result<(Vec<Value>, Revision), ApiError> {
        let rules = self.rules(scope.resource)?;
        let list = self.store.list(&scope.selector())?;
        let documents = list.items.into_iter().map(to_document).collect();
        let documents = self.present_with(&rules, documents)?;
        Ok((
            documents
                .into_iter()
                .filter(|document| filter.matches(document))
                .collect(),
            list.revision,
        ))
    }

    /// Return all objects as they are stored, which can be in any version.
    pub(crate) fn list_stored(&self, resource: &'static Resource) -> Result<Vec<Value>, ApiError> {
        let scope = Scope {
            resource,
            namespace: None,
        };
        let objects = self.store.list(&scope.selector())?.items;
        Ok(objects.into_iter().map(to_document).collect())
    }

    /// Get the objects whose names start with this text.
    pub(crate) fn list_prefix(&self, scope: &Scope, prefix: &str) -> Result<Vec<Value>, ApiError> {
        let rules = self.rules(scope.resource)?;
        let objects = self.store.list_prefix(&scope.selector(), prefix)?;
        self.present_with(&rules, objects.into_iter().map(to_document).collect())
    }

    /// Get a part of a list, or the list as of an earlier revision.
    pub fn list_page(
        &self,
        scope: &Scope,
        filter: &Filter,
        page: &Page,
    ) -> Result<Listed, ApiError> {
        let rules = self.rules(scope.resource)?;
        if let Some(oldest) = page.oldest {
            self.store.check_exists(oldest)?;
        }
        let after = page.after.as_ref();
        let after = after.map_or(("", ""), |(namespace, name)| (namespace, name));
        // Only the filter knows how many objects it needs.
        let limit = page.limit.filter(|_| filter.is_empty());
        let (list, missing) = self
            .store
            .list_part(&scope.selector(), page.revision, after, limit)
            .map_err(|error| page.explain(error))?;
        let documents = list.items.into_iter().map(to_document).collect();
        let documents = self.present_with(&rules, documents)?.into_iter();
        let documents = documents.filter(|document| filter.matches(document));
        let remaining = filter.is_empty().then_some(missing);
        Ok(page.cut(documents.collect(), list.revision, remaining))
    }

    pub fn watch(&self, scope: &Scope, after: Revision) -> Result<Watch, ApiError> {
        Ok(self.store.watch(scope.selector(), after)?)
    }

    pub fn create(
        &self,
        scope: &Scope,
        document: Value,
        validation: FieldValidation,
    ) -> Result<Written, ApiError> {
        self.create_if(scope, document, validation, NO_GUARD)
    }

    pub(crate) fn create_if(
        &self,
        scope: &Scope,
        document: Value,
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        self.create_edit(scope, Edit::Other(document), validation, guard)
    }

    fn create_edit(
        &self,
        scope: &Scope,
        edit: Edit,
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        let resource = scope.resource;
        let rules = self.rules(resource)?;
        let (mut document, is_applied) = match edit {
            Edit::Applied(document) => (document, true),
            Edit::Other(document) => (document, false),
        };
        set_identity(scope, &mut document)?;
        let has_revision = !text(&document, &["metadata", "resourceVersion"]).is_empty();
        let mut warnings = rules.check(&mut document, None, validation, &self.duplicates)?;

        let prefix = text(&document, &["metadata", "generateName"]).to_owned();
        let generated = name(&document).is_empty() && !prefix.is_empty();
        if !is_applied {
            // What the server adds later belongs to nobody.
            remove_metadata(&mut document, "managedFields");
            let mut complete = document.clone();
            rules.set_defaults(&mut complete);
            let managed = self.writer(&rules, Part::Main).after_creation(&complete);
            if !managed.is_null() {
                set_metadata(&mut document, "managedFields", managed);
            }
        }
        self.complete_new(scope, &mut document)?;
        let requested = name(&document).to_owned();
        let request = Attributes {
            operation: "CREATE",
            scope,
            name: &requested,
            subresource: "",
            kind: None,
            old: None,
        };
        if self.has_mutating(&request) {
            rules.set_defaults(&mut document);
            let mut object = Some(document);
            let finish = |object: &mut Value, before: Option<&Value>| {
                admission::complete_change(&rules, object, before)
            };
            let is_changed = self.mutate(&request, &mut object, &mut warnings, &finish)?;
            document = object.unwrap_or_default();
            if is_changed {
                // For example, a webhook can choose another ServiceAccount.
                self.complete_new(scope, &mut document)?;
            }
        }
        for key in [
            "resourceVersion",
            "selfLink",
            "deletionTimestamp",
            "deletionGracePeriodSeconds",
            "generation",
        ] {
            remove_metadata(&mut document, key);
        }
        set_metadata(&mut document, "uid", new_uid());
        set_metadata(&mut document, "creationTimestamp", now_timestamp());
        if resource.has_generation || resource.custom.is_some() {
            set_metadata(&mut document, "generation", 1);
        }

        let is_asking = self.has_validating(&request);
        let is_converted = self.needs_webhook(&rules);
        let mut is_admitted = false;
        let mut converted = None;
        let mut attempt = 0;
        loop {
            // Held until the object is stored, so that the namespace cannot disappear in between.
            let namespaces = self.lock_namespaces();
            if resource.custom.is_some() {
                let present = self.rules(resource)?.definition;
                if present.is_some_and(|definition| definition.is_ending) {
                    return Err(ApiError::new(
                        405,
                        "MethodNotAllowed",
                        "create not allowed while custom resource definition is terminating",
                    ));
                }
                if resource.has_status
                    && let Some(fields) = document.as_object_mut()
                {
                    fields.remove("status");
                }
            }
            let services = self.lock_services(resource);
            if generated && !is_admitted {
                attempt += 1;
                set_metadata(
                    &mut document,
                    "name",
                    format!("{prefix}{}", random_suffix()),
                );
            }
            rules.set_defaults(&mut document);
            (resource.prepare)(&mut document);
            if resource.is(&CERTIFICATE_SIGNING_REQUESTS) {
                certificates::set_requester(&mut document, &self.requester.identity);
                self.check_subject(&document)?;
            }
            self.describe_policy(resource, Part::Main, &mut document);
            let mut causes = self.allocate(resource, &mut document, None)?;
            self.check_param_access(resource, &document, None, &mut causes)?;
            validation::metadata(resource, &document, &mut causes);
            rules.validate(&document, None, &mut causes);
            if resource.is(&CERTIFICATE_SIGNING_REQUESTS) {
                certificates::validate_new(&document, &mut causes);
            }
            if resource.is(&INGRESSES) {
                networking::validate_new_ingress(&document, &mut causes);
            }
            if resource.is(&PODS) {
                pod::validate_new(at(&document, &["spec"]), "spec", &mut causes);
                pod::validate_new_pod(at(&document, &["spec"]), &mut causes);
            }
            let name = name(&document).to_owned();
            if !causes.is_empty() {
                // The message should be the same in every attempt of a controller.
                let shown = if generated { &prefix } else { &name };
                return Err(ApiError::invalid(resource, shown, causes));
            }
            if resource.is(&CLUSTER_TRUST_BUNDLES) {
                self.check_attest(&document, None)?;
            }
            self.check_namespace(scope, if generated { &prefix } else { &name })?;
            guard(&document, None)?;
            if (is_asking || is_converted) && !is_admitted {
                // Webhooks can use the API, so that they must not wait for this request. The checks
                // are repeated afterwards.
                drop(services);
                drop(namespaces);
                let request = Attributes {
                    name: &name,
                    ..request.clone()
                };
                self.validate_with_hooks(&request, Some(&document), &mut warnings)?;
                if is_converted {
                    converted = Some(self.to_stored(&rules, document.clone())?);
                }
                is_admitted = true;
                continue;
            }
            // Users who may not do this at all should not see this error.
            if has_revision {
                return Err(ApiError::bad_request(
                    "resourceVersion should not be set on objects to be created",
                ));
            }
            let quotas = self.lock_quotas(scope)?;
            if quotas.is_some() {
                self.check_quotas(scope, &document, None)?;
            }
            let stored = match converted.take() {
                Some(stored) => stored,
                None => self.to_stored(&rules, document.clone())?,
            };
            match self.store.create(&scope.key(&name), stored) {
                Ok(object) => {
                    self.requester.notes.set_name(&name);
                    if resource.is(&CUSTOM_RESOURCE_DEFINITIONS) || resource.is(&API_SERVICES) {
                        self.settle_definitions()?;
                    } else if is_configuration(resource) {
                        self.settle_hooks()?;
                    }
                    // Another webhook call must not keep others waiting.
                    drop((quotas, services, namespaces));
                    return Ok(Written {
                        object: self.present_one(&rules, to_document(object))?,
                        warnings,
                        is_new: true,
                    });
                }
                Err(StoreError::AlreadyExists(_)) if generated && attempt < NAME_ATTEMPTS => {
                    is_admitted = false;
                }
                Err(StoreError::AlreadyExists(_)) => {
                    return Err(ApiError::already_exists(resource, &name));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Add what other objects say about a new one.
    fn complete_new(&self, scope: &Scope, document: &mut Value) -> Result<(), ApiError> {
        let resource = scope.resource;
        if resource.is(&PODS) {
            self.apply_service_account(scope, document)?;
            let classes = Scope {
                resource: &PRIORITY_CLASSES,
                namespace: None,
            };
            let (classes, _) = self.list(&classes, &Filter::default())?;
            priority::apply(document, &classes)
                .map_err(|error| ApiError::forbidden(&PODS, name(document), &error))?;
            self.apply_runtime_class(document)?;
            let ranges = Scope {
                resource: &LIMIT_RANGES,
                namespace: scope.namespace.clone(),
            };
            let (ranges, _) = self.list(&ranges, &Filter::default())?;
            if !ranges.is_empty() {
                // What the Pod says itself takes precedence, including what follows from it.
                (resource.set_defaults)(document);
                limits::apply(document, &ranges);
                limits::check(document, &ranges)
                    .map_err(|error| ApiError::forbidden(&PODS, name(document), &error))?;
            }
        }

        if resource.is(&INGRESSES) {
            let classes = Scope {
                resource: &INGRESS_CLASSES,
                namespace: None,
            };
            let (classes, _) = self.list(&classes, &Filter::default())?;
            networking::apply_class(document, &classes);
        }

        if resource.is(&PERSISTENT_VOLUME_CLAIMS) {
            if storage::wants_default_class(document) && document["spec"].is_object() {
                let classes = self.list(&CLASSES, &Filter::default())?.0;
                if let Some(class) = storage::default_class(&classes) {
                    document["spec"]["storageClassName"] = class.into();
                }
            }
            self.check_claim_limits(scope, document)?;
        }
        Ok(())
    }

    /// Replace an object. With a `resourceVersion`, only if it has not changed since then.
    pub fn update(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        document: &Value,
        validation: FieldValidation,
    ) -> Result<Written, ApiError> {
        self.update_if(scope, name, part, document, validation, NO_GUARD)
    }

    pub(crate) fn update_if(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        document: &Value,
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        self.modify(scope, name, part, validation, guard, |_| {
            let mut new = document.clone();
            set_identity(scope, &mut new)?;
            Ok(Edit::Other(new))
        })
    }

    pub fn patch(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        patch_type: PatchType,
        patch: &Value,
        validation: FieldValidation,
    ) -> Result<Written, ApiError> {
        self.patch_if(scope, name, part, (patch_type, patch), validation, NO_GUARD)
    }

    pub(crate) fn patch_if(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        (patch_type, patch): (PatchType, &Value),
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        if let PatchType::Apply { force } = patch_type {
            return self.apply(scope, name, part, (patch, force), validation, guard);
        }
        self.modify(scope, name, part, validation, guard, |old| {
            let mut new = old.clone();
            patch::apply(&mut new, patch_type, patch)?;
            set_identity(scope, &mut new)?;
            Ok(Edit::Other(new))
        })
    }

    /// Give an object the fields that a manager wants, and create it if it does not exist.
    fn apply(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        (config, force): (&Value, bool),
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        let mut config = config.clone();
        set_identity(scope, &mut config)?;
        // The types have to be right before fields can be merged.
        let rules = self.rules(scope.resource)?;
        let warnings = match validation {
            FieldValidation::Strict => {
                let unknown = rules.check(&mut config, None, FieldValidation::Warn, &[])?;
                check_applied(scope, name, &unknown)?;
                Vec::new()
            }
            _ => rules.check(&mut config, None, validation, &[])?,
        };
        let writer = self.writer(&rules, part);
        loop {
            let written = self.modify(scope, name, part, validation, guard, |old| {
                let mut new = writer.apply(old, &config, force)?;
                set_identity(scope, &mut new)?;
                Ok(Edit::Applied(new))
            });
            let is_missing = matches!(&written, Err(error) if error.code == 404);
            if !is_missing || part != Part::Main {
                return written.map(|written| written.with_warnings(warnings));
            }
            match document::name(&config) {
                "" => set_metadata(&mut config, "name", name),
                other if other == name => {}
                other => return Err(wrong_name(name, other)),
            }
            if !text(&config, &["metadata", "uid"]).is_empty() {
                let detail = "the object does not exist, but the request contains a UID";
                return Err(ApiError::conflict(scope.resource, name, detail));
            }
            let new = writer.apply(&json!({}), &config, force)?;
            match self.create_edit(scope, Edit::Applied(new), validation, guard) {
                // Somebody else was faster.
                Err(error) if error.reason == "AlreadyExists" => {}
                result => return result.map(|written| written.with_warnings(warnings)),
            }
        }
    }

    /// Assign a Pod to a node.
    pub fn bind(&self, scope: &Scope, name: &str, binding: &Value) -> Result<(), ApiError> {
        let mut binding = binding.clone();
        for (key, value) in [("apiVersion", "v1"), ("kind", "Binding")] {
            binding[key] = value.into();
        }
        let binding = &self.admit("CREATE", scope, name, "binding", binding)?;
        let node = text(binding, &["target", "name"]);
        if node.is_empty() {
            let cause = Cause::required("target.name", "");
            return Err(ApiError::invalid(&PODS, name, vec![cause]));
        }
        loop {
            let object = self.find(scope, name)?;
            let mut pod = object.value;
            let assigned = text(&pod, &["spec", "nodeName"]);
            if is_deleting(&pod) {
                let detail = "the pod is being deleted and cannot be assigned to a node";
                return Err(ApiError::conflict(&PODS, name, detail));
            }
            if !assigned.is_empty() {
                let detail = format!("the pod is already assigned to node {assigned:?}");
                return Err(ApiError::conflict(&PODS, name, &detail));
            }
            pod["spec"]["nodeName"] = node.into();
            if let Some(status) = object_mut(&mut pod, "status") {
                status.remove("nominatedNodeName");
            }
            let conditions = json!({"status": {"conditions": [{
                "type": "PodScheduled",
                "observedGeneration": pod["metadata"]["generation"],
                "status": "True",
                "lastProbeTime": null,
                "lastTransitionTime": now_timestamp(),
            }]}});
            patch::strategic(&mut pod, &conditions).map_err(ApiError::bad_request)?;
            match self.store.update(&object.key, object.revision, pod) {
                Ok(_) => return Ok(()),
                // Changed in the meantime. Decide again.
                Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn delete(
        &self,
        scope: &Scope,
        name: &str,
        options: &DeleteOptions,
    ) -> Result<Deleted, ApiError> {
        if scope.resource.is(&NAMESPACES) && namespace::PROTECTED.contains(&name) {
            let detail = "this namespace may not be deleted";
            return Err(ApiError::forbidden(scope.resource, name, detail));
        }
        match self.admit_deletion(scope, name, options)? {
            Some(options) => self.delete_admitted(scope, name, &options),
            None => self.delete_admitted(scope, name, options),
        }
    }

    /// Delete an object after webhooks agreed.
    fn delete_admitted(
        &self,
        scope: &Scope,
        name: &str,
        options: &DeleteOptions,
    ) -> Result<Deleted, ApiError> {
        let rules = self.rules(scope.resource)?;
        let deleted = self.mark_or_remove(scope, name, options)?;
        if scope.resource.is(&NAMESPACES) {
            self.finish_namespace(name)?;
        } else if scope.resource.is(&CUSTOM_RESOURCE_DEFINITIONS) {
            self.finish_definition(name)?;
        } else if scope.resource.is(&API_SERVICES) {
            self.settle_definitions()?;
        } else if is_configuration(scope.resource) {
            self.settle_hooks()?;
        } else if matches!(deleted, Deleted::Removed(_)) {
            self.finish_others(scope)?;
        }
        // It is too late for an error.
        let present = |document: Value| {
            let presented = self.present_one(&rules, document.clone());
            presented.unwrap_or(document)
        };
        Ok(match deleted {
            Deleted::Removed(document) => Deleted::Removed(present(document)),
            Deleted::Terminating(document) => Deleted::Terminating(present(document)),
        })
    }

    /// Ask webhooks about a deletion. If there are any, the result makes sure that the object is
    /// still the one that they saw.
    fn admit_deletion(
        &self,
        scope: &Scope,
        name: &str,
        options: &DeleteOptions,
    ) -> Result<Option<DeleteOptions>, ApiError> {
        let mut request = Attributes {
            operation: "DELETE",
            scope,
            name,
            subresource: "",
            kind: None,
            old: None,
        };
        let is_mutating = self.has_mutating(&request);
        if !is_mutating && !self.has_validating(&request) {
            return Ok(None);
        }
        let old = self.get(scope, name)?;
        request.old = Some(&old);
        let mut warnings = Vec::new();
        self.mutate(&request, &mut None, &mut warnings, &|_, _| Ok(()))?;
        let result = self.validate_with_hooks(&request, None, &mut warnings);
        self.requester.notes.warn(warnings);
        result?;
        let mut options = options.clone();
        let uid = || text(&old, &["metadata", "uid"]).to_owned();
        options.uid.get_or_insert_with(uid);
        Ok(Some(options))
    }

    /// Delete all objects that match a filter. Returns them as they were before.
    pub fn delete_all(
        &self,
        scope: &Scope,
        filter: &Filter,
        options: &DeleteOptions,
    ) -> Result<(Vec<Value>, Revision), ApiError> {
        let (objects, revision) = self.list(scope, filter)?;
        let has_conditions = options.uid.is_some() || options.resource_version.is_some();
        for object in &objects {
            // A new object with the same name does not have to match the filter.
            let uid = text(object, &["metadata", "uid"]).to_owned();
            let options = DeleteOptions {
                uid: options.uid.clone().or(Some(uid)),
                ..options.clone()
            };
            match self.delete(scope, text(object, &["metadata", "name"]), &options) {
                Ok(_) => {}
                Err(error) if error.code == 404 || (error.code == 409 && !has_conditions) => {}
                Err(error) => return Err(error),
            }
        }
        Ok((objects, revision))
    }

    /// Remove events that happened more than an hour before `now`.
    pub fn expire_events(&self, now: OffsetDateTime) -> Result<(), ApiError> {
        let scope = Scope {
            resource: &EVENTS,
            namespace: None,
        };
        for object in self.store.list(&scope.selector())?.items {
            if !event::is_expired(&object.value, now) {
                continue;
            }
            match self.store.delete(&object.key, Some(object.revision)) {
                // It happened again or somebody else removed it.
                Ok(_) | Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Remove an object, or mark it if something else has to finish first.
    fn mark_or_remove(
        &self,
        scope: &Scope,
        name: &str,
        options: &DeleteOptions,
    ) -> Result<Deleted, ApiError> {
        let resource = scope.resource;
        loop {
            let object = self.find(scope, name)?;
            let (key, revision) = (object.key.clone(), object.revision);
            let mut document = to_document(object);
            let unexpected = |wanted: &Option<String>, field| {
                wanted
                    .as_deref()
                    .is_some_and(|wanted| wanted != text(&document, &["metadata", field]))
            };
            if unexpected(&options.uid, "uid")
                || unexpected(&options.resource_version, "resourceVersion")
            {
                let detail = "the precondition of the request does not match the object";
                return Err(ApiError::conflict(resource, name, detail));
            }

            let finalizer = match options.propagation {
                // Garbage collection does not look at them.
                _ if resource.is(&EVENTS) => None,
                Propagation::Background => None,
                Propagation::Foreground => Some(FOREGROUND_FINALIZER),
                Propagation::Orphan => Some(ORPHAN_FINALIZER),
            };
            // Later requests cannot change how a deletion treats the dependents.
            if let Some(finalizer) = finalizer
                && !is_deleting(&document)
            {
                let mut finalizers = items(at(&document, &["metadata", "finalizers"])).to_vec();
                finalizers
                    .retain(|entry| *entry != FOREGROUND_FINALIZER && *entry != ORPHAN_FINALIZER);
                finalizers.push(finalizer.into());
                set_metadata(&mut document, "finalizers", finalizers);
            }

            let is_pod = resource.is(&PODS);
            let was_deleting = is_deleting(&document);
            if resource.is(&CUSTOM_RESOURCE_DEFINITIONS) && !was_deleting {
                // Anybody can remove it before, but the objects have to go first.
                custom::protect(&mut document);
            }
            let grace = if is_pod {
                pod_grace_period(&document, options.grace_period_seconds)
            } else {
                0
            };
            let result = if grace == 0 && !has_finalizers(&document) && !resource.is(&NAMESPACES) {
                self.store
                    .delete(&key, Some(revision))
                    .map(|object| Deleted::Removed(to_document(object)))
            } else {
                let previous = at(&document, &["metadata", "deletionGracePeriodSeconds"]).as_i64();
                // Repeating a deletion can only make it faster.
                if was_deleting && (!is_pod || previous.is_some_and(|previous| previous <= grace)) {
                    return Ok(Deleted::Terminating(document));
                }
                let deadline = timestamp(Duration::seconds(grace));
                set_metadata(&mut document, "deletionTimestamp", deadline);
                set_metadata(&mut document, "deletionGracePeriodSeconds", grace);
                let has_generation = resource.has_generation || resource.custom.is_some();
                if has_generation && !was_deleting {
                    increase_generation(&mut document);
                }
                if resource.is(&NAMESPACES)
                    && let Some(status) = object_mut(&mut document, "status")
                {
                    status.insert("phase".to_owned(), "Terminating".into());
                }
                remove_metadata(&mut document, "resourceVersion");
                self.store
                    .update(&key, revision, document)
                    .map(|object| Deleted::Terminating(to_document(object)))
            };
            match result {
                Ok(deleted) => return Ok(deleted),
                // Changed in the meantime. Decide again.
                Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Delete the contents of a terminating namespace, and the namespace itself once it is empty.
    ///
    /// Called whenever something happens that can complete a deletion.
    fn finish_namespace(&self, name: &str) -> Result<(), ApiError> {
        let scope = Scope {
            resource: &NAMESPACES,
            namespace: None,
        };
        let key = scope.key(name);
        let is_terminating = |object: &Option<Object>| {
            object
                .as_ref()
                .is_some_and(|object| is_deleting(&object.value))
        };
        // Usually the namespace is not terminating. Find out without blocking others.
        if !is_terminating(&self.store.get(&key)?) {
            return Ok(());
        }

        let _guard = self
            .locks
            .namespaces
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut remaining = namespace::Remaining::default();
        // Helm needs what it stored about a release to remove it. Running programs can need the
        // other objects until the end, such as NetworkPolicies. Jobs keep their Pods until they are
        // deleted themselves.
        let step = |resource: &Resource| {
            if resource.is(&HELM_CHARTS) {
                0
            } else if resource.is(&PODS) || resource.is(&JOBS) {
                1
            } else {
                2
            }
        };
        let mut resources = self.types().stored();
        resources.retain(|resource| resource.namespaced);
        resources.sort_by_key(|resource| step(resource));
        let mut present = 0;
        for resource in resources {
            if step(resource) != present {
                if !remaining.is_empty() {
                    break;
                }
                present = step(resource);
            }
            let contents = Scope {
                resource,
                namespace: Some(name.to_owned()),
            };
            for object in self.store.list(&contents.selector())?.items {
                let options = DeleteOptions::default();
                match self.mark_or_remove(&contents, &object.key.name, &options) {
                    Ok(Deleted::Removed(_)) => {}
                    Ok(Deleted::Terminating(object)) => remaining.add(resource, &object),
                    Err(error) if error.reason == "NotFound" => {}
                    Err(error) => return Err(error),
                }
            }
        }
        while let Some(object) = self.store.get(&key)?
            && is_deleting(&object.value)
        {
            let mut new = object.value.clone();
            remaining.describe(&mut new);
            let is_done = remaining.is_empty()
                && !has_finalizers(&object.value)
                && !namespace::has_finalizers(&object.value);
            let result = if is_done {
                self.store.delete(&key, Some(object.revision))
            } else if new != object.value {
                self.store.update(&key, object.revision, new)
            } else {
                break;
            };
            match result {
                Ok(_) | Err(StoreError::NotFound(_)) => break,
                Err(StoreError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Change an object. Repeats `change` with the latest version if there is a conflict, unless
    /// the client asked for a specific version.
    fn modify(
        &self,
        scope: &Scope,
        name: &str,
        part: Part,
        validation: FieldValidation,
        guard: Guard,
        change: impl Fn(&Value) -> Result<Edit, ApiError>,
    ) -> Result<Written, ApiError> {
        let resource = scope.resource;
        let mut services = self.lock_services(resource);
        loop {
            let rules = self.rules(resource)?;
            let object = self.find(scope, name)?;
            let (key, revision) = (object.key.clone(), object.revision);
            let is_current = rules.is_current(&object.value);
            let old = self.present_one(&rules, to_document(object))?;
            let (mut changed, is_applied) = match change(&old)? {
                Edit::Applied(document) => (document, true),
                Edit::Other(document) => (document, false),
            };

            let requested = text(&changed, &["metadata", "resourceVersion"]);
            if !requested.is_empty() && requested != revision.to_string() {
                return Err(ApiError::changed(resource, name));
            }
            let uid = text(&changed, &["metadata", "uid"]);
            if !uid.is_empty() && uid != text(&old, &["metadata", "uid"]) {
                let detail = "the UID in the request does not match the UID of the object";
                return Err(ApiError::conflict(resource, name, detail));
            }
            let requested_name = document::name(&changed);
            if !requested_name.is_empty() && requested_name != name {
                return Err(wrong_name(name, requested_name));
            }
            let mut warnings =
                rules.check(&mut changed, Some(&old), validation, &self.duplicates)?;

            let requested = at(&changed, &["metadata", "managedFields"]).clone();
            let mut new = combine(&rules, part, &old, changed);
            let managed = if is_applied {
                requested
            } else {
                let writer = self.writer(&rules, part);
                writer.after_update(&old, &new, &requested)
            };
            if managed.is_null() {
                remove_metadata(&mut new, "managedFields");
            } else {
                set_metadata(&mut new, "managedFields", managed);
            }
            let request = Attributes {
                operation: "UPDATE",
                scope,
                name,
                subresource: managed::subresource(part),
                kind: None,
                old: Some(&old),
            };
            if self.has_mutating(&request) {
                drop(services.take());
                new = self.mutate_change(&rules, &request, part, new, &mut warnings)?;
                services = self.lock_services(resource);
            }
            self.describe_policy(resource, part, &mut new);
            let mut causes = match part {
                Part::Main | Part::Scale => self.allocate(resource, &mut new, Some(&old))?,
                Part::Status
                | Part::Approval
                | Part::EphemeralContainers
                | Part::Finalizers
                | Part::Resize => Vec::new(),
            };
            validation::metadata(resource, &new, &mut causes);
            rules.validate(&new, Some(&old), &mut causes);
            self.check_param_access(resource, &new, Some(&old), &mut causes)?;
            match part {
                Part::Main | Part::Scale => (resource.validate_update)(&new, &old, &mut causes),
                Part::Status | Part::Approval => {
                    (resource.validate_status_update)(&new, &old, &mut causes);
                }
                Part::Finalizers => {}
                Part::EphemeralContainers => {
                    pod::validate_ephemeral_update(&new, &old, &mut causes);
                }
                Part::Resize => pod::validate_resize(&new, &old, &mut causes),
            }
            if !causes.is_empty() {
                return Err(ApiError::invalid(resource, name, causes));
            }
            if resource.is(&CERTIFICATE_SIGNING_REQUESTS) {
                self.check_signer_access(part, &new, &old)?;
            }
            if resource.is(&CLUSTER_TRUST_BUNDLES) {
                self.check_attest(&new, Some(&old))?;
            }
            if resource.is(&POD_CERTIFICATE_REQUESTS) && part == Part::Status {
                self.check_pod_certificate_access(&new, &old)?;
            }
            // Writing an object again is how users change the version in which it is stored.
            let is_same = managed::is_unchanged(&old, &new) && is_current;
            if !is_same {
                guard(&new, Some(&old))?;
            }
            if self.has_validating(&request) {
                drop(services.take());
                self.validate_change(&request, part, &new, &mut warnings)?;
                services = self.lock_services(resource);
                // Somebody else can have the same port now.
                let causes = match part {
                    Part::Main => self.allocate(resource, &mut new, Some(&old))?,
                    _ => Vec::new(),
                };
                if !causes.is_empty() {
                    return Err(ApiError::invalid(resource, name, causes));
                }
            }
            if is_same {
                return Ok(Written {
                    object: old,
                    warnings,
                    is_new: false,
                });
            }
            let is_claim = resource.is(&PERSISTENT_VOLUME_CLAIMS) && part == Part::Main;
            if is_claim && storage::is_expansion(&new, &old) {
                self.check_expansion(&new)?;
                self.check_claim_limits(scope, &new)?;
            }
            if part == Part::Resize {
                self.check_resize_limits(scope, &new)?;
            }
            // Other objects cannot need more later.
            let can_grow = is_claim
                || resource.is(&SERVICES) && part == Part::Main
                || resource.is(&PODS) && part == Part::Resize;
            let quotas = can_grow.then(|| self.lock_quotas(scope)).transpose()?;
            let quotas = quotas.flatten();
            if quotas.is_some() {
                self.check_quotas(scope, &new, Some(&old))?;
            }

            remove_metadata(&mut new, "resourceVersion");
            let new = self.to_stored(&rules, new)?;
            // Removing the last finalizer completes a deletion.
            let grace = at(&new, &["metadata", "deletionGracePeriodSeconds"]);
            let is_done = !resource.is(&NAMESPACES)
                && is_deleting(&new)
                && !has_finalizers(&new)
                && grace.as_i64().unwrap_or(0) == 0;
            let result = if is_done {
                self.store.delete(&key, Some(revision))
            } else {
                self.store.update(&key, revision, new)
            };
            match result {
                Ok(object) => {
                    // Creating an object takes the lock of the namespaces before these.
                    drop(services.take());
                    drop(quotas);
                    if resource.is(&NAMESPACES) {
                        self.finish_namespace(name)?;
                    } else if resource.is(&CUSTOM_RESOURCE_DEFINITIONS) {
                        self.settle_definitions()?;
                        self.finish_definition(name)?;
                    } else if resource.is(&API_SERVICES) {
                        self.settle_definitions()?;
                    } else if is_configuration(resource) {
                        self.settle_hooks()?;
                    } else if is_done {
                        self.finish_others(scope)?;
                    }
                    return Ok(Written {
                        object: self.present_one(&rules, to_document(object))?,
                        warnings,
                        is_new: false,
                    });
                }
                Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Let webhooks change an update. They see the part that the request is about.
    fn mutate_change(
        &self,
        rules: &Rules,
        request: &Attributes,
        part: Part,
        new: Value,
        warnings: &mut Vec<String>,
    ) -> Result<Value, ApiError> {
        let old = request.old.unwrap_or(&Value::Null);
        if part == Part::Scale {
            let old_scale = scale::describe(rules.resource, old);
            let mut scale = Some(scale::describe(rules.resource, &new));
            let request = Attributes {
                kind: Some(scale::KIND),
                old: Some(&old_scale),
                ..request.clone()
            };
            if !self.mutate(&request, &mut scale, warnings, &|_, _| Ok(()))? {
                return Ok(new);
            }
            return scale::apply(rules.resource, &new, &scale.unwrap_or_default());
        }
        let mut object = Some(new);
        let finish = |object: &mut Value, before: Option<&Value>| {
            admission::complete_change(rules, object, before)
        };
        let is_changed = self.mutate(request, &mut object, warnings, &finish)?;
        let new = object.unwrap_or_default();
        if !is_changed {
            return Ok(new);
        }
        let managed = at(&new, &["metadata", "managedFields"]).clone();
        let mut new = combine(rules, part, old, new);
        if !managed.is_null() {
            set_metadata(&mut new, "managedFields", managed);
        }
        Ok(new)
    }

    /// Ask webhooks whether they allow an update.
    fn validate_change(
        &self,
        request: &Attributes,
        part: Part,
        new: &Value,
        warnings: &mut Vec<String>,
    ) -> Result<(), ApiError> {
        if part != Part::Scale {
            return self.validate_with_hooks(request, Some(new), warnings);
        }
        let resource = request.scope.resource;
        let old = request.old.map(|old| scale::describe(resource, old));
        let request = Attributes {
            kind: Some(scale::KIND),
            old: old.as_ref(),
            ..request.clone()
        };
        self.validate_with_hooks(&request, Some(&scale::describe(resource, new)), warnings)
    }

    /// Give a new Pod the settings and the token of its ServiceAccount. Without it, the Pod is
    /// refused.
    fn apply_service_account(&self, scope: &Scope, pod: &mut Value) -> Result<(), ApiError> {
        let account_name = service_account::name_of(pod).to_owned();
        let accounts = Scope {
            resource: &SERVICE_ACCOUNTS,
            namespace: scope.namespace.clone(),
        };
        let mut account = self.get(&accounts, &account_name);
        if matches!(&account, Err(error) if error.code == 404)
            && account_name == service_account::DEFAULT
        {
            // The controller did not have time yet to prepare the namespace.
            let document = json!({"metadata": {"name": account_name}});
            account = match self.create(&accounts, document, FieldValidation::Ignore) {
                Err(error) if error.reason == "AlreadyExists" => self.get(&accounts, &account_name),
                result => result.map(|written| written.object),
            };
        }
        match account {
            Ok(account) => {
                service_account::apply(pod, &account);
                Ok(())
            }
            Err(error) if error.code == 404 && account_name != service_account::DEFAULT => {
                let namespace = scope.namespace.as_deref().unwrap_or_default();
                let detail = format!(
                    "error looking up service account {namespace}/{account_name}: {}",
                    error.message
                );
                Err(ApiError::forbidden(&PODS, name(pod), &detail))
            }
            Err(error) => Err(error),
        }
    }

    fn apply_runtime_class(&self, pod: &mut Value) -> Result<(), ApiError> {
        let forbidden = |detail: &str| ApiError::forbidden(&PODS, name(pod), detail);
        let class_name = text(pod, &["spec", "runtimeClassName"]);
        let class = if class_name.is_empty() {
            None
        } else {
            let classes = Scope {
                resource: &RUNTIME_CLASSES,
                namespace: None,
            };
            match self.get(&classes, class_name) {
                Err(error) if error.code == 404 => {
                    let detail = format!("pod rejected: RuntimeClass {class_name:?} not found");
                    return Err(forbidden(&detail));
                }
                result => Some(result?),
            }
        };
        let name = name(pod).to_owned();
        runtime_class::apply(pod, class.as_ref())
            .map_err(|error| ApiError::forbidden(&PODS, &name, &error))
    }

    /// A resized Pod has to stay within the limit ranges of its namespace, as a new one.
    fn check_resize_limits(&self, scope: &Scope, pod: &Value) -> Result<(), ApiError> {
        let ranges = Scope {
            resource: &LIMIT_RANGES,
            namespace: scope.namespace.clone(),
        };
        let (ranges, _) = self.list(&ranges, &Filter::default())?;
        limits::check(pod, &ranges).map_err(|error| ApiError::forbidden(&PODS, name(pod), &error))
    }

    /// Compare a claim with the LimitRanges of its namespace.
    fn check_claim_limits(&self, scope: &Scope, claim: &Value) -> Result<(), ApiError> {
        let ranges = Scope {
            resource: &LIMIT_RANGES,
            namespace: scope.namespace.clone(),
        };
        let (ranges, _) = self.list(&ranges, &Filter::default())?;
        limits::check_claim(claim, &ranges)
            .map_err(|error| ApiError::forbidden(scope.resource, name(claim), &error))
    }

    /// Whether a claim can become larger depends on its class.
    fn check_expansion(&self, claim: &Value) -> Result<(), ApiError> {
        let class = text(claim, &["spec", "storageClassName"]);
        let is_allowed = match self.get(&CLASSES, class) {
            Ok(class) => class["allowVolumeExpansion"] == true,
            Err(error) if error.code == 404 => false,
            Err(error) => return Err(error),
        };
        if is_allowed {
            return Ok(());
        }
        let detail = "only dynamically provisioned pvc can be resized and the storageclass that \
                      provisions the pvc must support resize";
        Err(ApiError::forbidden(
            &PERSISTENT_VOLUME_CLAIMS,
            name(claim),
            detail,
        ))
    }

    /// Quotas only work if nothing is created between the check and the creation. `None` if the
    /// namespace has no quotas.
    fn lock_quotas(&self, scope: &Scope) -> Result<Option<MutexGuard<'_, ()>>, ApiError> {
        if !scope.resource.namespaced || scope.resource.is(&EVENTS) {
            return Ok(None);
        }
        let guard = self
            .locks
            .quotas
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let quotas = Scope {
            resource: &RESOURCE_QUOTAS,
            namespace: scope.namespace.clone(),
        };
        let (quotas, _) = self.list(&quotas, &Filter::default())?;
        Ok((!quotas.is_empty()).then_some(guard))
    }

    fn lock_namespaces(&self) -> RwLockReadGuard<'_, ()> {
        let guard = self.locks.namespaces.read();
        guard.unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_services(&self, resource: &Resource) -> Option<MutexGuard<'_, ()>> {
        let guard = || {
            self.locks
                .services
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        (resource.is(&SERVICES)).then(guard)
    }

    /// Give a Service the numbers that no other one may have. Returns what is wrong with requested
    /// ones. The caller holds the lock until the Service is stored.
    fn allocate(
        &self,
        resource: &Resource,
        document: &mut Value,
        old: Option<&Value>,
    ) -> Result<Vec<Cause>, ApiError> {
        if !resource.is(&SERVICES) {
            return Ok(Vec::new());
        }
        let scope = Scope {
            resource: &SERVICES,
            namespace: None,
        };
        let (all, _) = self.list(&scope, &Filter::default())?;
        Ok(service::allocate(document, old, &all))
    }

    fn find(&self, scope: &Scope, name: &str) -> Result<Object, ApiError> {
        self.store
            .get(&scope.key(name))?
            .ok_or_else(|| ApiError::not_found(scope.resource, name))
    }

    /// The `uid` of an object, without a conversion to another version.
    pub(crate) fn stored_uid(&self, scope: &Scope, name: &str) -> Result<Option<String>, ApiError> {
        let object = self.store.get(&scope.key(name))?;
        Ok(object.map(|object| text(&object.value, &["metadata", "uid"]).to_owned()))
    }

    /// Change a value in the metadata of a custom object, without a conversion to another version.
    /// Fails if it is not the same as `seen` any more.
    pub(crate) fn change_stored(
        &self,
        scope: &Scope,
        seen: &Value,
        key: &str,
        value: Value,
    ) -> Result<(), ApiError> {
        let name = name(seen);
        let object = self.find(scope, name)?;
        if object.revision.to_string() != text(seen, &["metadata", "resourceVersion"]) {
            let detail = "the object has been modified";
            return Err(ApiError::conflict(scope.resource, name, detail));
        }
        let mut new = object.value;
        if value == json!([]) {
            remove_metadata(&mut new, key);
        } else {
            set_metadata(&mut new, key, value);
        }
        if is_deleting(&new) && !has_finalizers(&new) {
            self.store.delete(&object.key, Some(object.revision))?;
            return self.finish_others(scope);
        }
        self.store.update(&object.key, object.revision, new)?;
        Ok(())
    }

    fn check_namespace(&self, scope: &Scope, name: &str) -> Result<(), ApiError> {
        let Some(namespace) = &scope.namespace else {
            return Ok(());
        };
        let key = ResourceKey::new("", NAMESPACES.plural, "", namespace);
        match self.store.get(&key)? {
            None => Err(ApiError::not_found(&NAMESPACES, namespace)),
            Some(object) if is_deleting(&object.value) => {
                let detail = format!(
                    "unable to create new content in namespace {namespace} because it is being \
                     terminated"
                );
                let mut error = ApiError::forbidden(scope.resource, name, &detail);
                if let Some(details) = &mut error.details {
                    details["causes"] = json!([{
                        "reason": error::NAMESPACE_TERMINATING,
                        "message": format!("namespace {namespace} is being terminated"),
                        "field": "metadata.namespace",
                    }]);
                }
                Err(error)
            }
            Some(_) => Ok(()),
        }
    }
}

/// Add the revision, which is not part of the stored document. New objects of a dry run have none.
pub(crate) fn to_document(object: Object) -> Value {
    with_revision(object.value, object.revision)
}

pub(crate) fn with_revision(mut document: Value, revision: Revision) -> Value {
    if revision != 0 {
        set_metadata(&mut document, "resourceVersion", revision.to_string());
    }
    document
}

fn wrong_name(expected: &str, actual: &str) -> ApiError {
    ApiError::bad_request(format!(
        "the name of the object ({actual}) does not match the name on the URL ({expected})"
    ))
}

/// Whether objects of a type tell the server about webhooks and policies.
fn is_configuration(resource: &Resource) -> bool {
    resource.group == registration::GROUP
}

/// Check that type and namespace fit the request, and fill them in.
fn set_identity(scope: &Scope, document: &mut Value) -> Result<(), ApiError> {
    let resource = scope.resource;
    if !document.is_object() || object_mut(document, "metadata").is_none() {
        return Err(ApiError::bad_request(
            "the body must be a Kubernetes object",
        ));
    }
    let api_version = resource.api_version();
    for (field, expected) in [
        ("apiVersion", api_version.as_str()),
        ("kind", resource.kind),
    ] {
        let actual = &document[field];
        if !actual.is_null() && actual != expected {
            return Err(ApiError::bad_request(format!(
                "the object has {field} {actual}, but the request needs {expected:?}"
            )));
        }
        document[field] = expected.into();
    }
    let namespace = text(document, &["metadata", "namespace"]);
    match &scope.namespace {
        Some(expected) if namespace.is_empty() || namespace == expected => {
            set_metadata(document, "namespace", expected.as_str());
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "the namespace of the provided object does not match the namespace sent on the \
                 request",
            ));
        }
        None => remove_metadata(document, "namespace"),
    }
    Ok(())
}

/// The form in which a new object would be stored, apart from the values that the server assigns.
pub(crate) fn complete(resource: &Resource, document: &Value) -> Result<Value, ApiError> {
    check_fields(resource, document, None, FieldValidation::Ignore, &[])?;
    let mut document = document.clone();
    (resource.set_defaults)(&mut document);
    Ok(document)
}

/// Check the types of all fields, and handle unknown ones. Unknown fields that the object already
/// had are accepted. The request has some fields more than once.
fn check_fields(
    resource: &Resource,
    document: &Value,
    old: Option<&Value>,
    validation: FieldValidation,
    duplicates: &[String],
) -> Result<Vec<String>, ApiError> {
    let version = resource.version();
    let decode = |document: &Value| {
        (resource.decode)(document).map_err(|error| {
            ApiError::bad_request(format!(
                "{} in version {version:?} cannot be handled as a {}: {error}",
                resource.kind, resource.kind
            ))
        })
    };
    let known = decode(document)?;
    if validation == FieldValidation::Ignore {
        return Ok(Vec::new());
    }
    let existing: HashSet<_> = match old {
        Some(old) => unknown_fields(old, &decode(old)?).into_iter().collect(),
        None => HashSet::new(),
    };
    let unknown = unknown_fields(document, &known).into_iter();
    let unknown = unknown.filter(|field| !existing.contains(field)).collect();
    report_fields(resource, unknown, validation, duplicates)
}

/// Refuse unknown fields in a server-side apply, with the message of upstream.
fn check_applied(scope: &Scope, name: &str, unknown: &[String]) -> Result<(), ApiError> {
    if unknown.is_empty() {
        return Ok(());
    }
    let fields = unknown.iter().map(|warning| {
        let field = warning.strip_prefix("unknown field ").unwrap_or(warning);
        format!(".{}: field not declared in schema", field.trim_matches('"'))
    });
    let fields: Vec<_> = fields.collect();
    let namespace = scope.namespace.as_deref().unwrap_or_default();
    Err(ApiError::bad_request(format!(
        "failed to create typed patch object ({namespace}/{name}; {}, Kind={}): {}",
        scope.resource.api_version(),
        scope.resource.kind,
        fields.join(", ")
    )))
}

/// Warn about fields that are unknown or occur more than once, or refuse them.
fn report_fields(
    resource: &Resource,
    unknown: Vec<String>,
    validation: FieldValidation,
    duplicates: &[String],
) -> Result<Vec<String>, ApiError> {
    if validation == FieldValidation::Ignore {
        return Ok(Vec::new());
    }
    let warnings: Vec<_> = unknown
        .into_iter()
        .map(|field| format!("unknown field {field:?}"))
        .chain(
            duplicates
                .iter()
                .map(|field| format!("duplicate field {field:?}")),
        )
        .collect();
    if validation == FieldValidation::Strict && !warnings.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{} in version {:?} cannot be handled as a {}: strict decoding error: {}",
            resource.kind,
            resource.version(),
            resource.kind,
            warnings.join(", ")
        )));
    }
    Ok(warnings)
}

/// Build the new object from the parts that the request may change.
fn combine(rules: &Rules, part: Part, old: &Value, mut changed: Value) -> Value {
    let resource = rules.resource;
    // Annotations of older versions hold parts of both the spec and the status, so the parts are
    // only separate in the stored version.
    if let Some(conversion) = resource.conversion {
        let stored = Rules {
            resource: conversion.stored,
            definition: None,
        };
        let (old, changed) = (
            (conversion.to_stored)(old.clone()),
            (conversion.to_stored)(changed),
        );
        return (conversion.from_stored)(combine(&stored, part, &old, changed));
    }
    if resource.is(&CERTIFICATE_SIGNING_REQUESTS) && matches!(part, Part::Status | Part::Approval) {
        let mut new = old.clone();
        new["status"] = certificates::combine_status(old, &changed, part == Part::Approval);
        for key in ["labels", "annotations"] {
            match at(&changed, &["metadata", key]) {
                Value::Null => remove_metadata(&mut new, key),
                value => set_metadata(&mut new, key, value.clone()),
            }
        }
        return new;
    }
    // As upstream, a request keeps its spec on updates, which clients may send without the fields
    // that the server set.
    if resource.is(&CERTIFICATE_SIGNING_REQUESTS) && part == Part::Main {
        changed["spec"] = old["spec"].clone();
    }
    if part == Part::Status {
        let mut new = old.clone();
        new["status"] = changed["status"].take();
        if resource.custom.is_some() {
            if new["status"].is_null()
                && let Some(fields) = new.as_object_mut()
            {
                fields.remove("status");
            }
            rules.set_defaults(&mut new);
            return new;
        }
        // As in upstream, these can change together with the status.
        for key in ["labels", "annotations"] {
            match at(&changed, &["metadata", key]) {
                Value::Null => remove_metadata(&mut new, key),
                value => set_metadata(&mut new, key, value.clone()),
            }
        }
        if resource.is(&HORIZONTAL_POD_AUTOSCALERS) {
            autoscaling_v1::take_round_trip(&mut new);
        }
        return new;
    }
    if part == Part::Finalizers {
        let mut new = old.clone();
        new["spec"]["finalizers"] = changed["spec"]["finalizers"].take();
        return new;
    }
    if part == Part::Resize {
        let mut new = pod::with_resize(old, &changed);
        // Limits without requests mean the same requests, as on creation.
        rules.set_defaults(&mut new);
        if new["spec"] != old["spec"] {
            increase_generation(&mut new);
        }
        return new;
    }
    if part == Part::EphemeralContainers {
        let mut new = pod::with_ephemeral(old, &changed);
        if new != *old {
            increase_generation(&mut new);
        }
        return new;
    }
    match old.get("status") {
        // Custom types without the subresource have it as an ordinary field.
        _ if resource.custom.is_some() && !resource.has_status => {}
        Some(status) => changed["status"] = status.clone(),
        None => {
            if let Some(fields) = changed.as_object_mut() {
                fields.remove("status");
            }
        }
    }
    for key in [
        "name",
        "generateName",
        "uid",
        "resourceVersion",
        "creationTimestamp",
        "generation",
        "deletionTimestamp",
        "deletionGracePeriodSeconds",
    ] {
        match at(old, &["metadata", key]) {
            Value::Null => remove_metadata(&mut changed, key),
            value => set_metadata(&mut changed, key, value.clone()),
        }
    }
    if resource.is(&NAMESPACES) {
        // They have their own subresource.
        changed["spec"] = old["spec"].clone();
    }
    if resource.is(&NODES) {
        node::keep_times(&mut changed, old);
    }
    remove_metadata(&mut changed, "selfLink");
    rules.set_defaults(&mut changed);
    if rules.is_new_generation(&changed, old) {
        increase_generation(&mut changed);
    }
    changed
}

/// Mark that the wanted state of an object changed.
fn increase_generation(document: &mut Value) {
    let generation = at(document, &["metadata", "generation"]).as_i64();
    set_metadata(document, "generation", generation.unwrap_or(0) + 1);
}

/// How long a Pod may take to stop. Pods that do not run are removed immediately.
fn pod_grace_period(pod: &Value, requested: Option<i64>) -> i64 {
    let is_finished = ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]));
    if is_finished || text(pod, &["spec", "nodeName"]).is_empty() {
        return 0;
    }
    let default = at(pod, &["spec", "terminationGracePeriodSeconds"]).as_i64();
    match requested.or(default).unwrap_or(30) {
        // Kubernetes treats negative values like this as well.
        negative if negative < 0 => 1,
        seconds => seconds,
    }
}
