//! Keeps the Service through which Pods find the API.

use serde_json::{Value, json};

use super::Pass;
use crate::api::document::{is_deleting, name};
use crate::api::service::API_ADDRESS;
use crate::api::{
    ApiError, ENDPOINT_SLICES, ENDPOINTS, FieldValidation, Part, Resource, SERVICES, Scope,
};

const NAME: &str = "kubernetes";
const PORT: u16 = 443;

pub(super) fn reconcile(pass: &mut Pass, api_port: u16) -> Result<(), ApiError> {
    let labels = json!({"component": "apiserver", "provider": "kubernetes"});
    let service = json!({
        "metadata": {"name": NAME, "labels": labels},
        "spec": {
            "type": "ClusterIP",
            "clusterIP": API_ADDRESS.to_string(),
            "sessionAffinity": "None",
            "ports": [{
                "name": "https",
                "protocol": "TCP",
                "port": PORT,
                "targetPort": api_port,
            }],
        },
    });
    let ports = json!([{"name": "https", "protocol": "TCP", "port": api_port}]);
    // The slice is written here as well, instead of being a copy of the Endpoints.
    let endpoints = json!({
        "metadata": {
            "name": NAME,
            "labels": {"endpointslice.kubernetes.io/skip-mirror": "true"},
        },
        "subsets": [{"addresses": [{"ip": API_ADDRESS.to_string()}], "ports": ports}],
    });
    let slice = json!({
        "metadata": {"name": NAME, "labels": {"kubernetes.io/service-name": NAME}},
        "addressType": "IPv4",
        "ports": ports,
        "endpoints": [{
            "addresses": [API_ADDRESS.to_string()],
            "conditions": {"ready": true},
        }],
    });
    for (resource, object) in [
        (&SERVICES, service),
        (&ENDPOINTS, endpoints),
        (&ENDPOINT_SLICES, slice),
    ] {
        let result = write(pass, resource, &object);
        pass.check(&object, result);
    }
    Ok(())
}

/// Create an object, or restore the fields that matter.
fn write(pass: &Pass, resource: &'static Resource, object: &Value) -> Result<(), ApiError> {
    let scope = Scope {
        resource,
        namespace: Some("default".to_owned()),
    };
    match pass.registry.get(&scope, name(object)) {
        Ok(old) if is_deleting(&old) => Ok(()),
        Ok(old) => pass
            .patch(resource, &old, Part::Main, object.clone())
            .map(drop),
        Err(error) if error.code == 404 => pass
            .registry
            .create(&scope, object.clone(), FieldValidation::Ignore)
            .map(drop),
        Err(error) => Err(error),
    }
}
