//! Lets the controllers work on random objects.

use serde_json::json;

use super::*;
use crate::api::NODES;
use crate::auth::Issuer;
use crate::pki;
use crate::usage::Meter;

/// Run a few passes. No controller can fail, whatever users created.
pub(crate) fn run(registry: &Registry) {
    let directory = tempfile::tempdir().expect("create temp directory");
    let (_, key) = pki::token_key(directory.path()).expect("create key");
    let settings = Settings {
        authority: Authority {
            ca_certificate: "authority".into(),
            tokens: Issuer::from_pem(&key).expect("create issuer").into(),
        },
        front_ca: tokio::sync::watch::channel("front".into()).1,
        signer: None,
        api_port: 6443,
        addons: None,
        autoscaling: Autoscaling::new(Arc::new(Meter::default())),
        telemetry: Arc::default(),
    };
    let nodes = Scope {
        resource: &NODES,
        namespace: None,
    };
    let node = json!({"metadata": {"name": "fuzz"}});
    let ignore = FieldValidation::Ignore;
    registry.create(&nodes, node, ignore).expect("node");
    let status = json!({"status": {
        "conditions": [{"type": "Ready", "status": "True"}],
        "allocatable": {"cpu": "20", "memory": "40Gi", "pods": "110"},
    }});
    let kind = PatchType::Merge;
    let changed = registry.patch(&nodes, "fuzz", Part::Status, kind, &status, ignore);
    changed.expect("status");
    let mut now = OffsetDateTime::now_utc();
    for _ in 0..12 {
        if let Err(error) = reconcile(registry, &settings, now) {
            panic!("{}", error.message);
        }
        now += Duration::minutes(7);
    }
}
