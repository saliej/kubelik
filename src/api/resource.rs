//! The resource types that the API serves.

use std::sync::LazyLock;

use k8s_openapi::api::admissionregistration::v1::{
    MutatingAdmissionPolicy, MutatingAdmissionPolicyBinding, MutatingWebhookConfiguration,
    ValidatingAdmissionPolicy, ValidatingAdmissionPolicyBinding, ValidatingWebhookConfiguration,
};
use k8s_openapi::api::apps::v1::{
    ControllerRevision, DaemonSet, Deployment, ReplicaSet, StatefulSet,
};
use k8s_openapi::api::autoscaling::v1::HorizontalPodAutoscaler as HorizontalPodAutoscalerV1;
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::certificates::v1::{
    CertificateSigningRequest, ClusterTrustBundle, PodCertificateRequest,
};
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::{
    ConfigMap, Endpoints, Event, LimitRange, Namespace, Node, PersistentVolume,
    PersistentVolumeClaim, Pod, PodTemplate, ReplicationController, ResourceQuota, Secret, Service,
    ServiceAccount,
};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::api::flowcontrol::v1::{FlowSchema, PriorityLevelConfiguration};
use k8s_openapi::api::networking::v1::{
    IPAddress, Ingress, IngressClass, NetworkPolicy, ServiceCIDR,
};
use k8s_openapi::api::node::v1::RuntimeClass;
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::api::rbac::v1::{ClusterRole, ClusterRoleBinding, Role, RoleBinding};
use k8s_openapi::api::resource::v1::{
    DeviceClass, DeviceTaintRule, ResourceClaim, ResourceClaimTemplate, ResourceSlice,
};
use k8s_openapi::api::scheduling::v1::PriorityClass;
use k8s_openapi::api::storage::v1::{
    CSIDriver, CSINode, CSIStorageCapacity, StorageClass, VolumeAttachment, VolumeAttributesClass,
};
use k8s_openapi::api::storagemigration::v1::StorageVersionMigration;
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use k8s_openapi::kube_aggregator::pkg::apis::apiregistration::v1::APIService;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::custom::{self, Custom};
use super::error::Cause;
use super::{
    aggregation, autoscaling, autoscaling_v1, batch, certificates, configuration, devices,
    disruption, event, flow_control, helm, lease, limits, migration, namespace, networking, node,
    pod, pod_certificates, policies, priority, quota, rbac, registration, runtime_class, service,
    storage, workload,
};

/// The group with the usage of nodes and Pods, which are measured and not stored.
pub const USAGE_GROUP: &str = "metrics.k8s.io";

/// How one resource type behaves. Everything else is the same for all types.
#[derive(Debug)]
pub struct Resource {
    /// Empty for the core group.
    pub group: &'static str,
    pub kind: &'static str,
    pub plural: &'static str,
    pub singular: &'static str,
    pub short_names: &'static [&'static str],
    pub categories: &'static [&'static str],
    pub namespaced: bool,
    pub has_status: bool,
    /// Converts a document to the Kubernetes type and back, which drops unknown fields.
    pub(super) decode: fn(&Value) -> Result<Value, String>,
    /// Sets the initial state of a new object.
    pub(super) prepare: fn(&mut Value),
    pub(super) set_defaults: fn(&mut Value),
    pub(super) validate: fn(&Value, &mut Vec<Cause>),
    /// Checks a change: the new object, then the old one.
    pub(super) validate_update: fn(&Value, &Value, &mut Vec<Cause>),
    /// Checks a change of the status: the new object, then the old one.
    pub(super) validate_status_update: fn(&Value, &Value, &mut Vec<Cause>),
    /// Paths that field selectors support, besides the name and the namespace.
    pub(super) selectable_fields: &'static [&'static str],
    /// Whether `metadata.generation` counts changes of `spec`.
    pub(super) has_generation: bool,
    /// Only for types that users define.
    pub(super) custom: Option<Custom>,
    /// Only for versions of types of the server whose objects are stored in another version.
    pub(super) conversion: Option<&'static Conversion>,
}

/// How objects of a type of the server are stored in another version.
#[derive(Debug)]
pub(super) struct Conversion {
    pub stored: &'static Resource,
    pub version: &'static str,
    /// Brings an object of this version, as it is checked, into the stored version.
    pub to_stored: fn(Value) -> Value,
    pub from_stored: fn(Value) -> Value,
}

/// Values for everything that a type does not define itself.
const BASE: Resource = Resource {
    group: "",
    kind: "",
    plural: "",
    singular: "",
    short_names: &[],
    categories: &[],
    namespaced: true,
    has_status: true,
    decode: |document| Ok(document.clone()),
    prepare: |_| {},
    set_defaults: |_| {},
    validate: |_, _| {},
    validate_update: |_, _, _| {},
    validate_status_update: |_, _, _| {},
    selectable_fields: &[],
    has_generation: false,
    custom: None,
    conversion: None,
};

pub static NAMESPACES: Resource = Resource {
    kind: "Namespace",
    plural: "namespaces",
    singular: "namespace",
    short_names: &["ns"],
    namespaced: false,
    decode: decode::<Namespace>,
    prepare: namespace::prepare,
    set_defaults: namespace::set_defaults,
    selectable_fields: &["status.phase"],
    ..BASE
};

pub static NODES: Resource = Resource {
    kind: "Node",
    plural: "nodes",
    singular: "node",
    short_names: &["no"],
    namespaced: false,
    decode: decode::<Node>,
    set_defaults: node::set_defaults,
    validate: node::validate,
    selectable_fields: &["spec.unschedulable"],
    ..BASE
};

pub static PODS: Resource = Resource {
    kind: "Pod",
    plural: "pods",
    singular: "pod",
    short_names: &["po"],
    categories: &["all"],
    decode: decode::<Pod>,
    prepare: pod::prepare,
    set_defaults: pod::set_defaults,
    validate: pod::validate,
    validate_update: pod::validate_update,
    selectable_fields: &[
        "spec.nodeName",
        "spec.restartPolicy",
        "spec.schedulerName",
        "spec.serviceAccountName",
        "status.phase",
        "status.podIP",
    ],
    has_generation: true,
    ..BASE
};

pub static POD_TEMPLATES: Resource = Resource {
    kind: "PodTemplate",
    plural: "podtemplates",
    singular: "podtemplate",
    has_status: false,
    decode: decode::<PodTemplate>,
    set_defaults: workload::set_template_defaults,
    validate: workload::validate_pod_template,
    ..BASE
};

pub static CONFIG_MAPS: Resource = Resource {
    kind: "ConfigMap",
    plural: "configmaps",
    singular: "configmap",
    short_names: &["cm"],
    has_status: false,
    decode: decode::<ConfigMap>,
    validate: configuration::validate,
    validate_update: configuration::validate_update,
    ..BASE
};

pub static LIMIT_RANGES: Resource = Resource {
    kind: "LimitRange",
    plural: "limitranges",
    singular: "limitrange",
    short_names: &["limits"],
    has_status: false,
    decode: decode::<LimitRange>,
    set_defaults: limits::set_defaults,
    validate: limits::validate,
    ..BASE
};

pub static RESOURCE_QUOTAS: Resource = Resource {
    kind: "ResourceQuota",
    plural: "resourcequotas",
    singular: "resourcequota",
    short_names: &["quota"],
    decode: decode::<ResourceQuota>,
    validate: quota::validate,
    validate_update: quota::validate_update,
    ..BASE
};

pub static SECRETS: Resource = Resource {
    kind: "Secret",
    plural: "secrets",
    singular: "secret",
    has_status: false,
    decode: decode::<Secret>,
    set_defaults: configuration::set_secret_defaults,
    validate: configuration::validate_secret,
    validate_update: configuration::validate_update,
    selectable_fields: &["type"],
    ..BASE
};

pub static ENDPOINTS: Resource = Resource {
    kind: "Endpoints",
    plural: "endpoints",
    singular: "endpoints",
    short_names: &["ep"],
    has_status: false,
    decode: decode::<Endpoints>,
    validate: service::validate_endpoints,
    ..BASE
};

pub static SERVICES: Resource = Resource {
    kind: "Service",
    plural: "services",
    singular: "service",
    short_names: &["svc"],
    categories: &["all"],
    decode: decode::<Service>,
    prepare: |service| service["status"] = json!({"loadBalancer": {}}),
    set_defaults: service::set_defaults,
    validate: service::validate,
    validate_update: service::validate_update,
    selectable_fields: &["spec.clusterIP", "spec.type"],
    ..BASE
};

pub static SERVICE_ACCOUNTS: Resource = Resource {
    kind: "ServiceAccount",
    plural: "serviceaccounts",
    singular: "serviceaccount",
    short_names: &["sa"],
    has_status: false,
    decode: decode::<ServiceAccount>,
    ..BASE
};

pub static EVENTS: Resource = Resource {
    kind: "Event",
    plural: "events",
    singular: "event",
    short_names: &["ev"],
    has_status: false,
    decode: decode::<Event>,
    set_defaults: event::set_defaults,
    validate: event::validate,
    selectable_fields: &[
        "involvedObject.apiVersion",
        "involvedObject.fieldPath",
        "involvedObject.kind",
        "involvedObject.name",
        "involvedObject.namespace",
        "involvedObject.uid",
        "reason",
        "reportingComponent",
        "source",
        "type",
    ],
    ..BASE
};

/// The same events with other names of the fields. The server converts them, so that this type is
/// not one of [`RESOURCES`].
pub static NEW_EVENTS: Resource = Resource {
    group: "events.k8s.io",
    kind: "Event",
    plural: "events",
    singular: "event",
    short_names: &["ev"],
    has_status: false,
    ..BASE
};

pub static CONTROLLER_REVISIONS: Resource = Resource {
    group: "apps",
    kind: "ControllerRevision",
    plural: "controllerrevisions",
    singular: "controllerrevision",
    has_status: false,
    decode: decode::<ControllerRevision>,
    validate_update: workload::validate_revision_update,
    ..BASE
};

pub static DAEMON_SETS: Resource = Resource {
    group: "apps",
    kind: "DaemonSet",
    plural: "daemonsets",
    singular: "daemonset",
    short_names: &["ds"],
    categories: &["all"],
    decode: decode::<DaemonSet>,
    prepare: |set| {
        set["status"] = json!({
            "currentNumberScheduled": 0,
            "desiredNumberScheduled": 0,
            "numberMisscheduled": 0,
            "numberReady": 0,
        });
    },
    set_defaults: workload::set_daemon_set_defaults,
    validate: workload::validate_daemon_set,
    validate_update: workload::validate_update,
    has_generation: true,
    ..BASE
};

pub static DEPLOYMENTS: Resource = Resource {
    group: "apps",
    kind: "Deployment",
    plural: "deployments",
    singular: "deployment",
    short_names: &["deploy"],
    categories: &["all"],
    decode: decode::<Deployment>,
    prepare: |deployment| deployment["status"] = json!({}),
    set_defaults: workload::set_deployment_defaults,
    validate: workload::validate_deployment,
    validate_update: workload::validate_update,
    has_generation: true,
    ..BASE
};

/// The predecessor of ReplicaSets.
pub static REPLICATION_CONTROLLERS: Resource = Resource {
    kind: "ReplicationController",
    plural: "replicationcontrollers",
    singular: "replicationcontroller",
    short_names: &["rc"],
    categories: &["all"],
    decode: decode::<ReplicationController>,
    prepare: |set| set["status"] = json!({"replicas": 0}),
    set_defaults: workload::set_replication_controller_defaults,
    validate: workload::validate,
    selectable_fields: &["status.replicas"],
    has_generation: true,
    ..BASE
};

pub static REPLICA_SETS: Resource = Resource {
    group: "apps",
    kind: "ReplicaSet",
    plural: "replicasets",
    singular: "replicaset",
    short_names: &["rs"],
    categories: &["all"],
    decode: decode::<ReplicaSet>,
    prepare: |set| set["status"] = json!({"replicas": 0}),
    set_defaults: workload::set_defaults,
    validate: workload::validate,
    validate_update: workload::validate_update,
    selectable_fields: &["status.replicas"],
    has_generation: true,
    ..BASE
};

pub static STATEFUL_SETS: Resource = Resource {
    group: "apps",
    kind: "StatefulSet",
    plural: "statefulsets",
    singular: "statefulset",
    short_names: &["sts"],
    categories: &["all"],
    decode: decode::<StatefulSet>,
    prepare: |set| set["status"] = json!({"replicas": 0}),
    set_defaults: workload::set_stateful_set_defaults,
    validate: workload::validate_stateful_set,
    validate_update: workload::validate_stateful_set_update,
    has_generation: true,
    ..BASE
};

pub static CRON_JOBS: Resource = Resource {
    group: "batch",
    kind: "CronJob",
    plural: "cronjobs",
    singular: "cronjob",
    short_names: &["cj"],
    categories: &["all"],
    decode: decode::<CronJob>,
    prepare: |cron_job| cron_job["status"] = json!({}),
    set_defaults: batch::set_cron_job_defaults,
    validate: batch::validate_cron_job,
    has_generation: true,
    ..BASE
};

pub static JOBS: Resource = Resource {
    group: "batch",
    kind: "Job",
    plural: "jobs",
    singular: "job",
    categories: &["all"],
    decode: decode::<Job>,
    prepare: batch::prepare_job,
    set_defaults: batch::set_job_defaults,
    validate: batch::validate_job,
    validate_update: batch::validate_job_update,
    has_generation: true,
    ..BASE
};

pub static LEASES: Resource = Resource {
    group: "coordination.k8s.io",
    kind: "Lease",
    plural: "leases",
    singular: "lease",
    has_status: false,
    decode: decode::<Lease>,
    validate: lease::validate,
    ..BASE
};

pub static ENDPOINT_SLICES: Resource = Resource {
    group: "discovery.k8s.io",
    kind: "EndpointSlice",
    plural: "endpointslices",
    singular: "endpointslice",
    has_status: false,
    decode: decode::<EndpointSlice>,
    validate: service::validate_slice,
    validate_update: service::validate_slice_update,
    ..BASE
};

pub static INGRESSES: Resource = Resource {
    group: networking::GROUP,
    kind: "Ingress",
    plural: "ingresses",
    singular: "ingress",
    short_names: &["ing"],
    decode: decode::<Ingress>,
    prepare: |ingress| ingress["status"] = json!({"loadBalancer": {}}),
    validate: networking::validate_ingress,
    has_generation: true,
    ..BASE
};

pub static INGRESS_CLASSES: Resource = Resource {
    group: networking::GROUP,
    kind: "IngressClass",
    plural: "ingressclasses",
    singular: "ingressclass",
    namespaced: false,
    has_status: false,
    decode: decode::<IngressClass>,
    set_defaults: networking::set_class_defaults,
    validate: networking::validate_class,
    validate_update: networking::validate_class_update,
    has_generation: true,
    ..BASE
};

pub static NETWORK_POLICIES: Resource = Resource {
    group: networking::GROUP,
    kind: "NetworkPolicy",
    plural: "networkpolicies",
    singular: "networkpolicy",
    short_names: &["netpol"],
    has_status: false,
    decode: decode::<NetworkPolicy>,
    set_defaults: networking::set_policy_defaults,
    validate: networking::validate_policy,
    has_generation: true,
    ..BASE
};

pub static SERVICE_CIDRS: Resource = Resource {
    group: networking::GROUP,
    kind: "ServiceCIDR",
    plural: "servicecidrs",
    singular: "servicecidr",
    namespaced: false,
    decode: decode::<ServiceCIDR>,
    prepare: networking::prepare_service_network,
    validate: networking::validate_service_network,
    ..BASE
};

pub static IP_ADDRESSES: Resource = Resource {
    group: networking::GROUP,
    kind: "IPAddress",
    plural: "ipaddresses",
    singular: "ipaddress",
    short_names: &["ip"],
    namespaced: false,
    has_status: false,
    decode: decode::<IPAddress>,
    validate: networking::validate_address,
    validate_update: networking::validate_address_update,
    ..BASE
};

pub static RUNTIME_CLASSES: Resource = Resource {
    group: "node.k8s.io",
    kind: "RuntimeClass",
    plural: "runtimeclasses",
    singular: "runtimeclass",
    namespaced: false,
    has_status: false,
    decode: decode::<RuntimeClass>,
    validate: runtime_class::validate,
    validate_update: runtime_class::validate_update,
    ..BASE
};

pub static CUSTOM_RESOURCE_DEFINITIONS: Resource = Resource {
    group: custom::GROUP,
    kind: "CustomResourceDefinition",
    plural: "customresourcedefinitions",
    singular: "customresourcedefinition",
    short_names: &["crd", "crds"],
    categories: &["api-extensions"],
    namespaced: false,
    decode: decode::<CustomResourceDefinition>,
    prepare: custom::prepare,
    set_defaults: custom::set_defaults,
    validate: custom::validate,
    validate_update: custom::validate_update,
    has_generation: true,
    ..BASE
};

pub static CLUSTER_ROLE_BINDINGS: Resource = Resource {
    group: rbac::GROUP,
    kind: "ClusterRoleBinding",
    plural: "clusterrolebindings",
    singular: "clusterrolebinding",
    namespaced: false,
    has_status: false,
    decode: decode::<ClusterRoleBinding>,
    set_defaults: rbac::set_binding_defaults,
    validate: rbac::validate_binding,
    validate_update: rbac::validate_binding_update,
    ..BASE
};

pub static CLUSTER_ROLES: Resource = Resource {
    group: rbac::GROUP,
    kind: "ClusterRole",
    plural: "clusterroles",
    singular: "clusterrole",
    namespaced: false,
    has_status: false,
    decode: decode::<ClusterRole>,
    set_defaults: rbac::set_role_defaults,
    validate: rbac::validate_cluster_role,
    ..BASE
};

pub static ROLE_BINDINGS: Resource = Resource {
    group: rbac::GROUP,
    kind: "RoleBinding",
    plural: "rolebindings",
    singular: "rolebinding",
    has_status: false,
    decode: decode::<RoleBinding>,
    set_defaults: rbac::set_binding_defaults,
    validate: rbac::validate_binding,
    validate_update: rbac::validate_binding_update,
    ..BASE
};

pub static ROLES: Resource = Resource {
    group: rbac::GROUP,
    kind: "Role",
    plural: "roles",
    singular: "role",
    has_status: false,
    decode: decode::<Role>,
    set_defaults: rbac::set_role_defaults,
    validate: rbac::validate_role,
    ..BASE
};

pub static PRIORITY_CLASSES: Resource = Resource {
    group: "scheduling.k8s.io",
    kind: "PriorityClass",
    plural: "priorityclasses",
    singular: "priorityclass",
    short_names: &["pc"],
    namespaced: false,
    has_status: false,
    decode: decode::<PriorityClass>,
    set_defaults: priority::set_defaults,
    validate: priority::validate,
    validate_update: priority::validate_update,
    ..BASE
};

pub static HORIZONTAL_POD_AUTOSCALERS: Resource = Resource {
    group: autoscaling::GROUP,
    kind: "HorizontalPodAutoscaler",
    plural: "horizontalpodautoscalers",
    singular: "horizontalpodautoscaler",
    short_names: &["hpa"],
    categories: &["all"],
    decode: decode::<HorizontalPodAutoscaler>,
    set_defaults: autoscaling::set_defaults,
    validate: autoscaling::validate,
    has_generation: true,
    ..BASE
};

/// The older version of autoscalers, which clients still use.
pub static HORIZONTAL_POD_AUTOSCALERS_V1: Resource = Resource {
    decode: decode::<HorizontalPodAutoscalerV1>,
    set_defaults: autoscaling_v1::set_defaults,
    validate: autoscaling_v1::validate,
    conversion: Some(&HORIZONTAL_POD_AUTOSCALERS_V1_CONVERSION),
    group: autoscaling::GROUP,
    kind: "HorizontalPodAutoscaler",
    plural: "horizontalpodautoscalers",
    singular: "horizontalpodautoscaler",
    short_names: &["hpa"],
    categories: &["all"],
    has_generation: true,
    ..BASE
};

static HORIZONTAL_POD_AUTOSCALERS_V1_CONVERSION: Conversion = Conversion {
    stored: &HORIZONTAL_POD_AUTOSCALERS,
    version: autoscaling_v1::VERSION,
    to_stored: autoscaling_v1::to_stored,
    from_stored: autoscaling_v1::from_stored,
};

/// Versions of types of the server besides the one in which objects are stored. They are not in
/// [`RESOURCES`].
pub(super) static OTHER_VERSIONS: [&Resource; 1] = [&HORIZONTAL_POD_AUTOSCALERS_V1];

pub static HELM_CHARTS: Resource = Resource {
    group: helm::GROUP,
    kind: "HelmChart",
    plural: "helmcharts",
    singular: "helmchart",
    decode: decode::<helm::HelmChart>,
    prepare: helm::prepare,
    set_defaults: helm::set_defaults,
    validate: helm::validate,
    validate_update: helm::validate_update,
    has_generation: true,
    ..BASE
};

pub static POD_DISRUPTION_BUDGETS: Resource = Resource {
    group: "policy",
    kind: "PodDisruptionBudget",
    plural: "poddisruptionbudgets",
    singular: "poddisruptionbudget",
    short_names: &["pdb"],
    decode: decode::<PodDisruptionBudget>,
    prepare: disruption::prepare,
    validate: disruption::validate,
    has_generation: true,
    ..BASE
};

pub static PERSISTENT_VOLUMES: Resource = Resource {
    kind: "PersistentVolume",
    plural: "persistentvolumes",
    singular: "persistentvolume",
    short_names: &["pv"],
    namespaced: false,
    decode: decode::<PersistentVolume>,
    prepare: storage::prepare_volume,
    set_defaults: storage::set_volume_defaults,
    validate: storage::validate_volume,
    validate_update: storage::validate_volume_update,
    ..BASE
};

pub static PERSISTENT_VOLUME_CLAIMS: Resource = Resource {
    kind: "PersistentVolumeClaim",
    plural: "persistentvolumeclaims",
    singular: "persistentvolumeclaim",
    short_names: &["pvc"],
    decode: decode::<PersistentVolumeClaim>,
    prepare: storage::prepare_claim,
    set_defaults: storage::set_claim_defaults,
    validate: storage::validate_claim,
    validate_update: storage::validate_claim_update,
    ..BASE
};

pub static CSI_DRIVERS: Resource = Resource {
    group: storage::GROUP,
    kind: "CSIDriver",
    plural: "csidrivers",
    singular: "csidriver",
    namespaced: false,
    has_status: false,
    decode: decode::<CSIDriver>,
    set_defaults: storage::set_driver_defaults,
    validate: storage::validate_driver,
    ..BASE
};

pub static CSI_NODES: Resource = Resource {
    group: storage::GROUP,
    kind: "CSINode",
    plural: "csinodes",
    singular: "csinode",
    namespaced: false,
    has_status: false,
    decode: decode::<CSINode>,
    validate: storage::validate_node,
    ..BASE
};

pub static CSI_STORAGE_CAPACITIES: Resource = Resource {
    group: storage::GROUP,
    kind: "CSIStorageCapacity",
    plural: "csistoragecapacities",
    singular: "csistoragecapacity",
    has_status: false,
    decode: decode::<CSIStorageCapacity>,
    validate: storage::validate_capacity,
    validate_update: storage::validate_capacity_update,
    ..BASE
};

pub static STORAGE_CLASSES: Resource = Resource {
    group: storage::GROUP,
    kind: "StorageClass",
    plural: "storageclasses",
    singular: "storageclass",
    short_names: &["sc"],
    namespaced: false,
    has_status: false,
    decode: decode::<StorageClass>,
    set_defaults: storage::set_class_defaults,
    validate: storage::validate_class,
    validate_update: storage::validate_class_update,
    ..BASE
};

pub static VOLUME_ATTACHMENTS: Resource = Resource {
    group: storage::GROUP,
    kind: "VolumeAttachment",
    plural: "volumeattachments",
    singular: "volumeattachment",
    namespaced: false,
    decode: decode::<VolumeAttachment>,
    prepare: storage::prepare_attachment,
    validate: storage::validate_attachment,
    validate_update: storage::validate_attachment_update,
    ..BASE
};

pub static VOLUME_ATTRIBUTES_CLASSES: Resource = Resource {
    group: storage::GROUP,
    kind: "VolumeAttributesClass",
    plural: "volumeattributesclasses",
    singular: "volumeattributesclass",
    short_names: &["vac"],
    namespaced: false,
    has_status: false,
    decode: decode::<VolumeAttributesClass>,
    validate: storage::validate_attributes_class,
    validate_update: storage::validate_attributes_class_update,
    ..BASE
};

pub static CERTIFICATE_SIGNING_REQUESTS: Resource = Resource {
    group: certificates::GROUP,
    kind: "CertificateSigningRequest",
    plural: "certificatesigningrequests",
    singular: "certificatesigningrequest",
    short_names: &["csr"],
    namespaced: false,
    decode: decode::<CertificateSigningRequest>,
    validate: certificates::validate,
    validate_update: certificates::validate_update,
    validate_status_update: certificates::validate_status_update,
    selectable_fields: &["spec.signerName"],
    ..BASE
};

pub static CLUSTER_TRUST_BUNDLES: Resource = Resource {
    group: certificates::GROUP,
    kind: "ClusterTrustBundle",
    plural: "clustertrustbundles",
    singular: "clustertrustbundle",
    namespaced: false,
    has_status: false,
    decode: decode::<ClusterTrustBundle>,
    validate: certificates::validate_bundle,
    validate_update: certificates::validate_bundle_update,
    selectable_fields: &["spec.signerName"],
    ..BASE
};

pub static POD_CERTIFICATE_REQUESTS: Resource = Resource {
    group: certificates::GROUP,
    kind: "PodCertificateRequest",
    plural: "podcertificaterequests",
    singular: "podcertificaterequest",
    decode: decode::<PodCertificateRequest>,
    prepare: pod_certificates::prepare,
    set_defaults: pod_certificates::set_defaults,
    validate: pod_certificates::validate,
    validate_update: pod_certificates::validate_update,
    validate_status_update: pod_certificates::validate_status_update,
    selectable_fields: &["spec.signerName", "spec.podName", "spec.nodeName"],
    ..BASE
};

pub static DEVICE_CLASSES: Resource = Resource {
    group: devices::GROUP,
    kind: "DeviceClass",
    plural: "deviceclasses",
    singular: "deviceclass",
    namespaced: false,
    has_status: false,
    decode: decode::<DeviceClass>,
    set_defaults: devices::set_class_defaults,
    validate: devices::validate_class,
    has_generation: true,
    ..BASE
};

pub static RESOURCE_CLAIMS: Resource = Resource {
    group: devices::GROUP,
    kind: "ResourceClaim",
    plural: "resourceclaims",
    singular: "resourceclaim",
    decode: decode::<ResourceClaim>,
    prepare: devices::drop_status,
    set_defaults: devices::set_claim_defaults,
    validate: devices::validate_claim,
    validate_update: devices::validate_claim_update,
    validate_status_update: devices::validate_claim_status_update,
    ..BASE
};

pub static RESOURCE_CLAIM_TEMPLATES: Resource = Resource {
    group: devices::GROUP,
    kind: "ResourceClaimTemplate",
    plural: "resourceclaimtemplates",
    singular: "resourceclaimtemplate",
    has_status: false,
    decode: decode::<ResourceClaimTemplate>,
    set_defaults: devices::set_template_defaults,
    validate: devices::validate_template,
    validate_update: devices::validate_template_update,
    ..BASE
};

pub static RESOURCE_SLICES: Resource = Resource {
    group: devices::GROUP,
    kind: "ResourceSlice",
    plural: "resourceslices",
    singular: "resourceslice",
    namespaced: false,
    has_status: false,
    decode: decode::<ResourceSlice>,
    set_defaults: devices::set_slice_defaults,
    validate: devices::validate_slice,
    validate_update: devices::validate_slice_update,
    selectable_fields: &["spec.nodeName", "spec.driver", "spec.pool.name"],
    has_generation: true,
    ..BASE
};

pub static DEVICE_TAINT_RULES: Resource = Resource {
    group: devices::GROUP,
    kind: "DeviceTaintRule",
    plural: "devicetaintrules",
    singular: "devicetaintrule",
    namespaced: false,
    decode: decode::<DeviceTaintRule>,
    prepare: devices::drop_status,
    set_defaults: devices::set_taint_rule_defaults,
    validate: devices::validate_taint_rule,
    has_generation: true,
    ..BASE
};

pub static STORAGE_VERSION_MIGRATIONS: Resource = Resource {
    group: migration::GROUP,
    kind: "StorageVersionMigration",
    plural: "storageversionmigrations",
    singular: "storageversionmigration",
    namespaced: false,
    decode: decode::<StorageVersionMigration>,
    validate: migration::validate,
    validate_update: migration::validate_update,
    validate_status_update: migration::validate_status_update,
    ..BASE
};

pub static MUTATING_WEBHOOKS: Resource = Resource {
    group: registration::GROUP,
    kind: "MutatingWebhookConfiguration",
    plural: "mutatingwebhookconfigurations",
    singular: "mutatingwebhookconfiguration",
    categories: &["api-extensions"],
    namespaced: false,
    has_status: false,
    decode: decode::<MutatingWebhookConfiguration>,
    set_defaults: registration::set_mutating_defaults,
    validate: registration::validate_mutating,
    has_generation: true,
    ..BASE
};

pub static VALIDATING_WEBHOOKS: Resource = Resource {
    group: registration::GROUP,
    kind: "ValidatingWebhookConfiguration",
    plural: "validatingwebhookconfigurations",
    singular: "validatingwebhookconfiguration",
    categories: &["api-extensions"],
    namespaced: false,
    has_status: false,
    decode: decode::<ValidatingWebhookConfiguration>,
    set_defaults: registration::set_validating_defaults,
    validate: registration::validate_validating,
    has_generation: true,
    ..BASE
};

pub static MUTATING_POLICIES: Resource = Resource {
    group: registration::GROUP,
    kind: "MutatingAdmissionPolicy",
    plural: "mutatingadmissionpolicies",
    singular: "mutatingadmissionpolicy",
    categories: &["api-extensions"],
    namespaced: false,
    has_status: false,
    decode: decode::<MutatingAdmissionPolicy>,
    set_defaults: policies::set_policy_defaults,
    validate: policies::validate_mutating,
    has_generation: true,
    ..BASE
};

pub static MUTATING_POLICY_BINDINGS: Resource = Resource {
    group: registration::GROUP,
    kind: "MutatingAdmissionPolicyBinding",
    plural: "mutatingadmissionpolicybindings",
    singular: "mutatingadmissionpolicybinding",
    categories: &["api-extensions"],
    namespaced: false,
    has_status: false,
    decode: decode::<MutatingAdmissionPolicyBinding>,
    set_defaults: policies::set_binding_defaults,
    validate: policies::validate_mutating_binding,
    has_generation: true,
    ..BASE
};

pub static VALIDATING_POLICIES: Resource = Resource {
    group: registration::GROUP,
    kind: "ValidatingAdmissionPolicy",
    plural: "validatingadmissionpolicies",
    singular: "validatingadmissionpolicy",
    categories: &["api-extensions"],
    namespaced: false,
    decode: decode::<ValidatingAdmissionPolicy>,
    set_defaults: policies::set_policy_defaults,
    validate: policies::validate_validating,
    has_generation: true,
    ..BASE
};

pub static VALIDATING_POLICY_BINDINGS: Resource = Resource {
    group: registration::GROUP,
    kind: "ValidatingAdmissionPolicyBinding",
    plural: "validatingadmissionpolicybindings",
    singular: "validatingadmissionpolicybinding",
    categories: &["api-extensions"],
    namespaced: false,
    has_status: false,
    decode: decode::<ValidatingAdmissionPolicyBinding>,
    set_defaults: policies::set_binding_defaults,
    validate: policies::validate_validating_binding,
    has_generation: true,
    ..BASE
};

pub static API_SERVICES: Resource = Resource {
    group: aggregation::GROUP,
    kind: "APIService",
    plural: "apiservices",
    singular: "apiservice",
    categories: &["api-extensions"],
    namespaced: false,
    decode: decode::<APIService>,
    prepare: aggregation::prepare,
    set_defaults: aggregation::set_defaults,
    validate: aggregation::validate,
    ..BASE
};

pub static FLOW_SCHEMAS: Resource = Resource {
    group: flow_control::GROUP,
    kind: "FlowSchema",
    plural: "flowschemas",
    singular: "flowschema",
    namespaced: false,
    decode: decode::<FlowSchema>,
    set_defaults: flow_control::set_schema_defaults,
    validate: flow_control::validate_schema,
    has_generation: true,
    ..BASE
};

pub static PRIORITY_LEVELS: Resource = Resource {
    group: flow_control::GROUP,
    kind: "PriorityLevelConfiguration",
    plural: "prioritylevelconfigurations",
    singular: "prioritylevelconfiguration",
    namespaced: false,
    decode: decode::<PriorityLevelConfiguration>,
    set_defaults: flow_control::set_level_defaults,
    validate: flow_control::validate_level,
    has_generation: true,
    ..BASE
};

/// All types, sorted by group.
pub static RESOURCES: [&Resource; 63] = [
    &CONFIG_MAPS,
    &ENDPOINTS,
    &EVENTS,
    &LIMIT_RANGES,
    &NAMESPACES,
    &NODES,
    &PERSISTENT_VOLUME_CLAIMS,
    &PERSISTENT_VOLUMES,
    &PODS,
    &POD_TEMPLATES,
    &REPLICATION_CONTROLLERS,
    &RESOURCE_QUOTAS,
    &SECRETS,
    &SERVICE_ACCOUNTS,
    &SERVICES,
    &MUTATING_POLICIES,
    &MUTATING_POLICY_BINDINGS,
    &MUTATING_WEBHOOKS,
    &VALIDATING_POLICIES,
    &VALIDATING_POLICY_BINDINGS,
    &VALIDATING_WEBHOOKS,
    &CUSTOM_RESOURCE_DEFINITIONS,
    &API_SERVICES,
    &CONTROLLER_REVISIONS,
    &DAEMON_SETS,
    &DEPLOYMENTS,
    &REPLICA_SETS,
    &STATEFUL_SETS,
    &HORIZONTAL_POD_AUTOSCALERS,
    &CRON_JOBS,
    &JOBS,
    &LEASES,
    &ENDPOINT_SLICES,
    &FLOW_SCHEMAS,
    &PRIORITY_LEVELS,
    &HELM_CHARTS,
    &INGRESSES,
    &INGRESS_CLASSES,
    &NETWORK_POLICIES,
    &SERVICE_CIDRS,
    &IP_ADDRESSES,
    &RUNTIME_CLASSES,
    &POD_DISRUPTION_BUDGETS,
    &CLUSTER_ROLE_BINDINGS,
    &CLUSTER_ROLES,
    &ROLE_BINDINGS,
    &ROLES,
    &PRIORITY_CLASSES,
    &CSI_DRIVERS,
    &CSI_NODES,
    &CSI_STORAGE_CAPACITIES,
    &STORAGE_CLASSES,
    &VOLUME_ATTACHMENTS,
    &VOLUME_ATTRIBUTES_CLASSES,
    &STORAGE_VERSION_MIGRATIONS,
    &DEVICE_CLASSES,
    &RESOURCE_CLAIMS,
    &RESOURCE_CLAIM_TEMPLATES,
    &RESOURCE_SLICES,
    &DEVICE_TAINT_RULES,
    &CERTIFICATE_SIGNING_REQUESTS,
    &CLUSTER_TRUST_BUNDLES,
    &POD_CERTIFICATE_REQUESTS,
];

/// A question to the server. It is answered immediately and not stored.
pub struct Review {
    pub group: &'static str,
    pub kind: &'static str,
    pub plural: &'static str,
    pub namespaced: bool,
}

pub static REVIEWS: [Review; 6] = [
    Review {
        group: "authorization.k8s.io",
        kind: "LocalSubjectAccessReview",
        plural: "localsubjectaccessreviews",
        namespaced: true,
    },
    Review {
        group: "authorization.k8s.io",
        kind: "SelfSubjectAccessReview",
        plural: "selfsubjectaccessreviews",
        namespaced: false,
    },
    Review {
        group: "authorization.k8s.io",
        kind: "SelfSubjectRulesReview",
        plural: "selfsubjectrulesreviews",
        namespaced: false,
    },
    Review {
        group: "authorization.k8s.io",
        kind: "SubjectAccessReview",
        plural: "subjectaccessreviews",
        namespaced: false,
    },
    Review {
        group: "authentication.k8s.io",
        kind: "SelfSubjectReview",
        plural: "selfsubjectreviews",
        namespaced: false,
    },
    Review {
        group: "authentication.k8s.io",
        kind: "TokenReview",
        plural: "tokenreviews",
        namespaced: false,
    },
];

impl Review {
    pub fn in_group(group: &str) -> impl Iterator<Item = &'static Review> {
        REVIEWS.iter().filter(move |review| review.group == group)
    }

    /// The entry for the discovery document of the group.
    pub fn discovery(&self) -> Value {
        json!({
            "name": self.plural,
            "singularName": self.kind.to_lowercase(),
            "namespaced": self.namespaced,
            "kind": self.kind,
            "verbs": ["create"],
        })
    }
}

impl Resource {
    pub fn find(group: &str, plural: &str) -> Option<&'static Resource> {
        Self::in_group(group).find(|resource| resource.plural == plural)
    }

    /// The common part of all types that users define.
    pub(super) const fn custom() -> Self {
        BASE
    }

    /// Whether users defined this type.
    pub fn is_custom(&self) -> bool {
        self.custom.is_some()
    }

    /// What users of the type should know.
    pub fn warning(&'static self) -> Option<&'static str> {
        self.custom.as_ref()?.warning.as_deref()
    }

    /// Whether this is a certain type. Users can define types with the same kind in other groups.
    pub fn is(&self, other: &Self) -> bool {
        (self.group, self.kind) == (other.group, other.kind)
    }

    /// The type in which the objects are stored.
    pub fn stored(&'static self) -> &'static Resource {
        if self.is_new_event() { &EVENTS } else { self }
    }

    pub(crate) fn is_new_event(&self) -> bool {
        self.group == NEW_EVENTS.group
    }

    pub fn in_group(group: &str) -> impl Iterator<Item = &'static Resource> {
        RESOURCES
            .into_iter()
            .chain([&NEW_EVENTS])
            .chain(OTHER_VERSIONS)
            .filter(move |resource| resource.group == group)
    }

    /// The names of all groups except the core group.
    pub fn groups() -> &'static [&'static str] {
        static GROUPS: LazyLock<Vec<&str>> = LazyLock::new(|| {
            let mut groups: Vec<_> = RESOURCES
                .iter()
                .map(|resource| resource.group)
                .chain([NEW_EVENTS.group, USAGE_GROUP])
                .chain(REVIEWS.iter().map(|review| review.group))
                .filter(|group| !group.is_empty())
                .collect();
            groups.sort_unstable();
            groups.dedup();
            groups
        });
        &GROUPS
    }

    /// The version of the type.
    pub fn version(&self) -> &'static str {
        match (&self.custom, self.conversion) {
            (Some(custom), _) => custom.version,
            (None, Some(conversion)) => conversion.version,
            (None, None) => Self::version_of(self.group),
        }
    }

    /// Whether this version of a type of the server is not the stored one.
    pub fn is_converted(&self) -> bool {
        self.conversion.is_some()
    }

    /// Whether the server has this type in more than one version.
    pub(super) fn is_versioned(&self) -> bool {
        self.custom.is_none() && OTHER_VERSIONS.iter().any(|other| other.is(self))
    }

    /// The versions of a type of the server, the stored one first.
    pub(super) fn versions(&'static self) -> Vec<&'static Resource> {
        let stored = self.conversion.map_or(self, |conversion| conversion.stored);
        let others = OTHER_VERSIONS.into_iter().filter(|other| {
            other
                .conversion
                .is_some_and(|conversion| std::ptr::eq(conversion.stored, stored))
        });
        [stored].into_iter().chain(others).collect()
    }

    /// The version of a group of the server. All of them have exactly one.
    pub fn version_of(group: &str) -> &'static str {
        match group {
            autoscaling::GROUP => "v2",
            USAGE_GROUP => "v1beta1",
            _ => "v1",
        }
    }

    /// The value of `apiVersion` for objects in a group.
    pub fn group_version(group: &str) -> String {
        let version = Self::version_of(group);
        if group.is_empty() {
            version.to_owned()
        } else {
            format!("{group}/{version}")
        }
    }

    pub fn api_version(&self) -> String {
        if self.custom.is_none() && self.conversion.is_none() {
            return Self::group_version(self.group);
        }
        format!("{}/{}", self.group, self.version())
    }

    pub fn list_kind(&self) -> String {
        match &self.custom {
            Some(custom) => custom.list_kind.to_owned(),
            None => format!("{}List", self.kind),
        }
    }

    /// Add the group to a name for messages, such as `deployments.apps`.
    pub(super) fn qualify(&self, name: &str) -> String {
        if self.group.is_empty() {
            name.to_owned()
        } else {
            format!("{name}.{}", self.group)
        }
    }

    /// Whether one request can delete all objects. This would be too dangerous for namespaces.
    pub fn can_delete_all(&self) -> bool {
        !self.is(&NAMESPACES)
    }

    /// Whether a subresource passes data to or from containers.
    pub fn has_connections(&self, subresource: &str) -> bool {
        if self.is(&PODS) {
            ["attach", "exec", "log", "portforward", "proxy"].contains(&subresource)
        } else {
            self.is(&SERVICES) && subresource == "proxy"
        }
    }

    /// Whether the objects have the subresource `scale`.
    pub fn is_scalable(&self) -> bool {
        let scalable = [
            &DEPLOYMENTS,
            &REPLICA_SETS,
            &REPLICATION_CONTROLLERS,
            &STATEFUL_SETS,
        ];
        match &self.custom {
            Some(custom) => custom.scale.is_some(),
            None => scalable.iter().any(|other| self.is(other)),
        }
    }

    /// Entries for the discovery document of the group.
    pub fn discovery(&self) -> Vec<Value> {
        let mut verbs = vec![
            "create", "delete", "get", "list", "patch", "update", "watch",
        ];
        if self.can_delete_all() {
            verbs.insert(2, "deletecollection");
        }
        let mut main = json!({
            "name": self.plural,
            "singularName": self.singular,
            "namespaced": self.namespaced,
            "kind": self.kind,
            "verbs": verbs,
        });
        for (key, values) in [
            ("shortNames", self.short_names),
            ("categories", self.categories),
        ] {
            if !values.is_empty() {
                main[key] = json!(values);
            }
        }
        let mut entries = vec![main];
        if self.has_status {
            entries.push(json!({
                "name": format!("{}/status", self.plural),
                "singularName": "",
                "namespaced": self.namespaced,
                "kind": self.kind,
                "verbs": ["get", "patch", "update"],
            }));
        }
        if self.is_scalable() {
            entries.push(json!({
                "name": format!("{}/scale", self.plural),
                "singularName": "",
                "namespaced": self.namespaced,
                "group": "autoscaling",
                "version": "v1",
                "kind": "Scale",
                "verbs": ["get", "patch", "update"],
            }));
        }
        if self.is(&SERVICES) {
            entries.push(json!({
                "name": "services/proxy",
                "singularName": "",
                "namespaced": true,
                "kind": "ServiceProxyOptions",
                "verbs": PROXY_VERBS,
            }));
        }
        if self.is(&CERTIFICATE_SIGNING_REQUESTS) {
            entries.push(json!({
                "name": "certificatesigningrequests/approval",
                "singularName": "",
                "namespaced": false,
                "kind": "CertificateSigningRequest",
                "verbs": ["get", "patch", "update"],
            }));
        }
        if self.is(&SERVICE_ACCOUNTS) {
            entries.push(json!({
                "name": "serviceaccounts/token",
                "singularName": "",
                "namespaced": true,
                "group": "authentication.k8s.io",
                "version": "v1",
                "kind": "TokenRequest",
                "verbs": ["create"],
            }));
        }
        if self.is(&PODS) {
            entries.push(json!({
                "name": "pods/binding",
                "singularName": "",
                "namespaced": true,
                "kind": "Binding",
                "verbs": ["create"],
            }));
            entries.push(json!({
                "name": "pods/eviction",
                "singularName": "",
                "namespaced": true,
                "group": "policy",
                "version": "v1",
                "kind": "Eviction",
                "verbs": ["create"],
            }));
            for (name, kind, verbs) in [
                (
                    "ephemeralcontainers",
                    "Pod",
                    &["get", "patch", "update"][..],
                ),
                ("attach", "PodAttachOptions", &["create", "get"][..]),
                ("resize", "Pod", &["get", "patch", "update"]),
                ("exec", "PodExecOptions", &["create", "get"]),
                ("log", "Pod", &["get"]),
                ("portforward", "PodPortForwardOptions", &["create", "get"]),
                ("proxy", "PodProxyOptions", &PROXY_VERBS),
            ] {
                entries.push(json!({
                    "name": format!("pods/{name}"),
                    "singularName": "",
                    "namespaced": true,
                    "kind": kind,
                    "verbs": verbs,
                }));
            }
        }
        entries
    }
}

const PROXY_VERBS: [&str; 5] = ["create", "delete", "get", "patch", "update"];

/// Copy a document without the fields that have no value. Times get one, because some are required.
fn without_nulls(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter_map(|(key, value)| match value {
                Value::Null if key.ends_with("Time") => Some((key.clone(), EMPTY_TIME.into())),
                Value::Null => None,
                value => Some((key.clone(), without_nulls(value))),
            })
            .collect(),
        Value::Array(items) => items.iter().map(without_nulls).collect(),
        other => other.clone(),
    }
}

/// How Go writes a time without a value where it cannot be null.
const EMPTY_TIME: &str = "0001-01-01T00:00:00Z";

fn decode<T: DeserializeOwned + Serialize>(document: &Value) -> Result<Value, String> {
    let object: T = serde_path_to_error::deserialize(document)
        // Go clients send null for a time without a value, even if the field is required. The
        // document itself stays as it is.
        .or_else(|error| T::deserialize(without_nulls(document)).map_err(|_| error))
        .map_err(|error| format!("{}: {}", error.path(), error.inner()))?;
    serde_json::to_value(object).map_err(|error| error.to_string())
}
