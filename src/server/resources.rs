//! Requests for resources: `/api/v1/...` and `/apis/...`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Query, Request, State};
use axum::handler::Handler;
use axum::http::header::{ACCEPT, CONTENT_TYPE, USER_AGENT, WARNING};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{Value, json};

use super::http::{AppState, blocking};
use super::{aggregation, json, protobuf, proxy, reviews, streams, usage, watch};
use crate::api::{
    ApiError, CERTIFICATE_SIGNING_REQUESTS, DeleteOptions, Deleted, FieldValidation, Filter,
    Listed, NAMESPACES, PODS, Page, Part, PatchType, Propagation, Registry, Requester, Resource,
    RowObject, SERVICE_ACCOUNTS, ScaleChange, Scope, Types, Written, event, table,
};
use crate::audit::Notes;
use crate::auth::Identity;
use crate::auth::access::{self as auth, Action};
use crate::datastore::Revision;
use crate::yaml;

type Parameters = HashMap<String, String>;

/// What a path refers to.
struct Target {
    scope: Scope,
    /// The type that the client sees. It can differ from the stored one.
    shown: &'static Resource,
    name: Option<String>,
    subresource: Option<String>,
    /// What follows after `proxy`, for the server that gets the request.
    rest: Option<String>,
}

/// The representation that the client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Object,
    /// The version is the one of the table.
    Table(RowObject, &'static str),
}

pub(super) async fn handle(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    if let Some((review, namespace)) = reviews::find(request.uri().path()) {
        return reviews::respond(state, review, namespace, request).await;
    }
    if let Some(question) = usage::find(request.uri().path()) {
        return usage::respond(state, question, request).await;
    }
    let types = state.registry.types();
    // These need the connection itself.
    if let Some(Target {
        scope,
        name: Some(name),
        subresource: Some(subresource),
        rest,
        shown: _,
    }) = parse_path(&types, request.uri().path())
        && scope.resource.has_connections(&subresource)
    {
        if subresource == "proxy" {
            return proxy::respond(state, scope, name, rest, request).await;
        }
        return streams::respond(state, scope, name, &subresource, request).await;
    }
    let target = parse_path(&types, request.uri().path());
    let warning = target.and_then(|target| target.shown.warning());
    let mut response = Handler::call(handle_objects, request, state).await;
    if let Some(warning) = warning {
        warn(&mut response, warning);
    }
    Ok(response)
}

/// What a request does, as far as permissions are concerned.
pub(super) fn action(types: &Types, method: &Method, uri: &Uri) -> Action {
    if let Some(action) = aggregation::action(types, method, uri) {
        return action;
    }
    let path = uri.path();
    let lower = method.as_str().to_ascii_lowercase();
    if let Some((review, namespace)) = reviews::find(path) {
        return Action {
            verb: if method == Method::POST {
                "create".to_owned()
            } else {
                lower
            },
            target: auth::Target::Resource {
                group: review.group.to_owned(),
                resource: review.plural.to_owned(),
                namespace,
                name: String::new(),
            },
        };
    }
    if let Some(question) = usage::find(path) {
        return question.action(method);
    }
    let Some(target) = parse_path(types, path) else {
        let target = auth::Target::Path(path.to_owned());
        return Action {
            verb: lower,
            target,
        };
    };
    let resource = target.shown;
    // Invalid parameters are refused later.
    let parameters = Query::<Parameters>::try_from_uri(uri).map(|Query(all)| all);
    let parameters = parameters.unwrap_or_default();
    let subresource = target.subresource.as_deref();
    let is_session = resource.is(&PODS)
        && subresource.is_some_and(|name| ["attach", "exec", "portforward"].contains(&name));
    let is_read = [Method::GET, Method::HEAD].contains(method);
    let mut name = target.name.unwrap_or_default();
    let verb = match lower.as_str() {
        // Reading is not enough to run commands, although some clients use GET for it.
        _ if is_session => "create",
        _ if is_read && !name.is_empty() => "get",
        _ if is_read => {
            if let Ok(filter) = filter(resource, &parameters) {
                filter.name().unwrap_or_default().clone_into(&mut name);
            }
            if is_true(&parameters, "watch") {
                "watch"
            } else {
                "list"
            }
        }
        "post" => "create",
        "put" => "update",
        "delete" if name.is_empty() => "deletecollection",
        other => other,
    };
    let namespace = if resource.is(&NAMESPACES) {
        // Roles in a namespace can allow to use the namespace itself.
        name.clone()
    } else {
        target.scope.namespace.unwrap_or_default()
    };
    let plural = resource.plural;
    Action {
        verb: verb.to_owned(),
        target: auth::Target::Resource {
            group: resource.group.to_owned(),
            resource: subresource.map_or(plural.to_owned(), |name| format!("{plural}/{name}")),
            namespace,
            name,
        },
    }
}

/// The registry for the user who sends a request.
pub(super) fn client(state: &AppState, request: &Request) -> Arc<Registry> {
    let identity = request.extensions().get::<Arc<Identity>>();
    let requester = Requester {
        identity: identity.map_or_else(|| Arc::new(Identity::anonymous()), Arc::clone),
        authorizer: state.authorizer.clone(),
        notes: request.extensions().get().cloned().unwrap_or_default(),
        is_internal: false,
    };
    Arc::new(state.registry.for_client("", requester))
}

async fn handle_objects(
    State(mut state): State<AppState>,
    (Extension(identity), Extension(notes)): (Extension<Arc<Identity>>, Extension<Notes>),
    uri: Uri,
    Query(parameters): Query<Parameters>,
    method: Method,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let types = state.registry.types();
    let target = parse_path(&types, uri.path()).ok_or_else(ApiError::unknown_path)?;
    let format = format(&headers, &parameters)?;
    let body = body.map_err(|error| {
        let code = error.status().as_u16();
        let reason = if code == 413 {
            "RequestEntityTooLarge"
        } else {
            "BadRequest"
        };
        ApiError::new(code, reason, error.body_text())
    })?;
    if let Some(value) = parameters.get("dryRun") {
        check_dry_run(value)?;
        state.registry = Arc::new(state.registry.dry_run());
    }

    let Target {
        scope,
        shown,
        name,
        subresource,
        rest: _,
    } = target;
    let manager = field_manager(&headers, &parameters)?;
    let requester = Requester {
        identity: identity.clone(),
        authorizer: state.authorizer.clone(),
        notes,
        is_internal: false,
    };
    state.registry = Arc::new(state.registry.for_client(&manager, requester));
    let part = match subresource.as_deref() {
        None => Part::Main,
        Some("status") if scope.resource.has_status => Part::Status,
        Some("approval") if scope.resource.is(&CERTIFICATE_SIGNING_REQUESTS) => Part::Approval,
        Some("finalize") if scope.resource.is(&NAMESPACES) => {
            if method != Method::PUT {
                return Err(ApiError::method_not_allowed());
            }
            Part::Finalizers
        }
        Some("ephemeralcontainers") if scope.resource.is(&PODS) => Part::EphemeralContainers,
        Some("resize") if scope.resource.is(&PODS) => Part::Resize,
        Some("binding") if scope.resource.is(&PODS) => {
            let name = name.unwrap_or_default();
            if method != Method::POST {
                return Err(ApiError::method_not_allowed());
            }
            let binding = parse_object(&headers, &body)?;
            blocking(move || state.registry.bind(&scope, &name, &binding)).await?;
            return Ok((StatusCode::CREATED, Json(success(None))).into_response());
        }
        Some("eviction") if scope.resource.is(&PODS) => {
            if method != Method::POST {
                return Err(ApiError::method_not_allowed());
            }
            let eviction = parse(&headers, &body, "Eviction")?;
            let options = &eviction["deleteOptions"];
            let registry = registry_for(state.registry, options)?;
            let options = parse_delete_options(&parameters, options)?;
            let name = name.unwrap_or_default();
            blocking(move || registry.evict(&scope, &name, &options)).await?;
            return Ok((StatusCode::CREATED, Json(success(None))).into_response());
        }
        Some("token") if scope.resource.is(&SERVICE_ACCOUNTS) => {
            if method != Method::POST {
                return Err(ApiError::method_not_allowed());
            }
            let mut request = parse(&headers, &body, "TokenRequest")?;
            request["apiVersion"] = "authentication.k8s.io/v1".into();
            request["kind"] = "TokenRequest".into();
            let name = name.unwrap_or_default();
            let answer = blocking(move || {
                let request = state
                    .registry
                    .admit("CREATE", &scope, &name, "token", request)?;
                reviews::issue(&state, &scope, &name, &request)
            })
            .await?;
            return Ok((StatusCode::CREATED, Json(answer)).into_response());
        }
        Some("scale") if scope.resource.is_scalable() => Part::Main,
        Some(_) => return Err(ApiError::unknown_path()),
    };
    let is_scale = subresource.as_deref() == Some("scale");

    let registry = state.registry.clone();
    let authorizer = state.authorizer.clone();
    let guard = {
        let registry = registry.clone();
        // An apply also creates objects, which is another permission.
        let creation = (method == Method::PATCH).then(|| Action {
            verb: "create".to_owned(),
            ..action(&types, &method, &uri)
        });
        move |new: &Value, old: Option<&Value>| {
            if let (Some(creation), None) = (&creation, old) {
                authorizer.check(&registry, &identity, creation)?;
            }
            authorizer.check_escalation(&registry, &identity, new, old)
        }
    };
    let Some(name) = name else {
        return match method {
            Method::GET if is_true(&parameters, "watch") => {
                watch::respond(state, scope, shown, format, &parameters).await
            }
            Method::GET => list(state, scope, shown, format, &parameters).await,
            // Objects are created in a specific namespace.
            Method::POST if scope.namespace.is_some() == scope.resource.namespaced => {
                let mut document = parse_object(&headers, &body)?;
                let validation = field_validation(&parameters)?;
                let registry = with_duplicates(registry, &headers, &body, validation);
                if shown.is_new_event() {
                    event::check_new(&document)?;
                    document = event::from_new(&document)?;
                }
                let written =
                    blocking(move || registry.create_if(&scope, document, validation, &guard))
                        .await?;
                Ok(written_response(
                    StatusCode::CREATED,
                    shown,
                    format,
                    written,
                ))
            }
            // Like upstream, only in one namespace.
            Method::DELETE
                if scope.namespace.is_some() == scope.resource.namespaced
                    && scope.resource.can_delete_all() =>
            {
                let options = delete_options(&headers, &body)?;
                let registry = registry_for(registry, &options)?;
                let options = parse_delete_options(&parameters, &options)?;
                let filter = filter(shown, &parameters)?;
                let (items, revision) =
                    blocking(move || registry.delete_all(&scope, &filter, &options)).await?;
                let list = Listed {
                    items,
                    revision,
                    next: None,
                    remaining: None,
                };
                Ok(list_response(shown, format, list))
            }
            _ => Err(ApiError::method_not_allowed()),
        };
    };

    if is_scale {
        let answer = match method {
            Method::GET => blocking(move || registry.scale(&scope, &name)).await?,
            Method::PUT | Method::PATCH => {
                let is_patch = method == Method::PATCH;
                let kind = is_patch.then(|| patch_type(&headers, &parameters));
                let kind = kind.transpose()?;
                let body = if is_patch {
                    parse_body(&body)?
                } else {
                    parse_object(&headers, &body)?
                };
                blocking(move || {
                    let change = match kind {
                        Some(kind) => ScaleChange::Patch(kind, &body),
                        None => ScaleChange::Replace(&body),
                    };
                    registry.change_scale(&scope, &name, &change, &guard)
                })
                .await?
            }
            _ => return Err(ApiError::method_not_allowed()),
        };
        return Ok(Json(answer).into_response());
    }

    let resource = shown;
    match method {
        Method::GET => {
            let document = blocking(move || state.registry.get(&scope, &name)).await?;
            Ok(Json(represent(resource, format, document)).into_response())
        }
        Method::PUT => {
            let mut document = parse_object(&headers, &body)?;
            if shown.is_new_event() {
                document = event::from_new(&document)?;
            }
            let validation = field_validation(&parameters)?;
            let registry = with_duplicates(registry, &headers, &body, validation);
            let written = blocking(move || {
                registry.update_if(&scope, &name, part, &document, validation, &guard)
            })
            .await?;
            Ok(written_response(StatusCode::OK, resource, format, written))
        }
        Method::PATCH => {
            let patch_type = patch_type(&headers, &parameters)?;
            if shown.is_custom() && patch_type == PatchType::Strategic {
                return Err(unsupported_media_type(
                    media_type(&headers),
                    "application/json-patch+json, application/merge-patch+json, \
                     application/apply-patch+yaml",
                ));
            }
            let patch = parse_patch(patch_type, &body)?;
            let validation = field_validation(&parameters)?;
            let registry = with_duplicates(registry, &headers, &body, validation);
            let written = blocking(move || {
                let patch = (patch_type, &patch);
                if shown.is_new_event() {
                    return registry.patch_new_event(&scope, &name, patch, validation, &guard);
                }
                registry.patch_if(&scope, &name, part, patch, validation, &guard)
            })
            .await?;
            let code = if written.is_new {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            Ok(written_response(code, resource, format, written))
        }
        Method::DELETE if part == Part::Main => {
            let options = delete_options(&headers, &body)?;
            let registry = registry_for(registry, &options)?;
            let options = parse_delete_options(&parameters, &options)?;
            let deleted = blocking(move || registry.delete(&scope, &name, &options)).await?;
            Ok(Json(match deleted {
                Deleted::Terminating(document) => represent(resource, format, document),
                Deleted::Removed(document) => success(Some(json!({
                    "name": document["metadata"]["name"],
                    "group": resource.group,
                    "kind": resource.plural,
                    "uid": document["metadata"]["uid"],
                }))),
            })
            .into_response())
        }
        _ => Err(ApiError::method_not_allowed()),
    }
}

async fn list(
    state: AppState,
    scope: Scope,
    shown: &'static Resource,
    format: Format,
    parameters: &Parameters,
) -> Result<Response, ApiError> {
    let filter = filter(shown, parameters)?;
    let page = page(parameters)?;
    let list = blocking(move || state.registry.list_page(&scope, &filter, &page)).await?;
    Ok(list_response(shown, format, list))
}

fn page(parameters: &Parameters) -> Result<Page, ApiError> {
    let get = |name: &str| parameters.get(name).map_or("", String::as_str);
    let token = get("continue");
    let revision = start_revision(parameters)?;
    if revision.is_some() && !token.is_empty() {
        return Err(ApiError::bad_request(
            "specifying resource version is not allowed when using continue",
        ));
    }
    let mut oldest = None;
    let is_limited = !["", "0"].contains(&get("limit"));
    let revision = match (get("resourceVersionMatch"), revision) {
        ("Exact", Some(revision)) => Some(revision),
        // This is how it was before the other parameter existed.
        ("", Some(revision)) if is_limited => Some(revision),
        ("" | "NotOlderThan", revision) => {
            oldest = revision;
            None
        }
        ("Exact", None) => {
            return Err(ApiError::bad_request(
                "resourceVersionMatch=Exact needs a resourceVersion other than 0",
            ));
        }
        (other, _) => {
            return Err(ApiError::bad_request(format!(
                "resourceVersionMatch {other:?} is not one of Exact, NotOlderThan"
            )));
        }
    };
    let page = Page::new(get("limit"), token, revision)?;
    Ok(page.not_before(oldest))
}

fn list_response(resource: &Resource, format: Format, list: Listed) -> Response {
    let mut metadata = json!({"resourceVersion": list.revision.to_string()});
    if let Some(next) = list.next {
        metadata["continue"] = next.into();
    }
    if let Some(remaining) = list.remaining {
        metadata["remainingItemCount"] = remaining.into();
    }
    Json(match format {
        Format::Table(..) => to_table(resource, format, &list.items, metadata),
        Format::Object => json!({
            "kind": resource.list_kind(),
            "apiVersion": resource.api_version(),
            "metadata": metadata,
            "items": show(resource, list.items),
        }),
    })
    .into_response()
}

/// Split a path like `/api/v1/namespaces/default/pods/web`. `None` if it does not refer to a known
/// resource.
fn parse_path(types: &Types, path: &str) -> Option<Target> {
    // Only the server that gets the request knows what the rest means.
    let parts: Vec<_> = path.splitn(9, '/').collect();
    let (path, rest) = match parts.as_slice() {
        [
            "",
            "api",
            "v1",
            "namespaces",
            _,
            "pods" | "services",
            _,
            "proxy",
            rest,
        ] => (
            &path[..path.len() - rest.len() - 1],
            Some((*rest).to_owned()),
        ),
        _ => (path, None),
    };
    let segments: Vec<_> = path.strip_prefix('/')?.split('/').collect();
    let (group, version, segments) = match segments.as_slice() {
        ["api", "v1", rest @ ..] => ("", "v1", rest),
        // The core group has no path of this form.
        ["apis", group, version, rest @ ..] if !group.is_empty() => (*group, *version, rest),
        _ => return None,
    };
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    let (namespace, segments) = match segments {
        ["namespaces", namespace, rest @ ..]
            if rest
                .first()
                .and_then(|plural| types.find(group, version, plural))
                // Otherwise the third part is a subresource of the namespace itself.
                .is_some_and(|resource| resource.namespaced) =>
        {
            (Some((*namespace).to_owned()), rest)
        }
        all => (None, all),
    };
    let (plural, name, subresource) = match segments {
        [plural] => (plural, None, None),
        [plural, name] => (plural, Some(*name), None),
        [plural, name, subresource] => (plural, Some(*name), Some(*subresource)),
        _ => return None,
    };
    let resource = types.find(group, version, plural)?;
    if resource.namespaced && namespace.is_none() && name.is_some() {
        return None;
    }
    Some(Target {
        scope: Scope {
            resource: resource.stored(),
            namespace,
        },
        shown: resource,
        name: name.map(str::to_owned),
        subresource: subresource.map(str::to_owned),
        rest,
    })
}

/// The type that a path refers to.
pub(super) fn shown(types: &Types, path: &str) -> Option<&'static Resource> {
    if aggregation::remote(types, path).is_some() {
        return None;
    }
    parse_path(types, path).map(|target| target.shown)
}

/// Choose the first representation in the `Accept` header that the server supports.
pub(super) fn format(headers: &HeaderMap, parameters: &Parameters) -> Result<Format, ApiError> {
    let Some(accept) = headers.get(ACCEPT) else {
        return Ok(Format::Object);
    };
    let row_object = match parameters.get("includeObject").map(String::as_str) {
        Some("None") => RowObject::Nothing,
        Some("Object") => RowObject::Full,
        _ => RowObject::Metadata,
    };
    for range in accept.to_str().unwrap_or_default().split(',') {
        let mut parts = range.split(';').map(str::trim);
        if !matches!(
            parts.next(),
            Some("application/json" | "application/*" | "*/*")
        ) {
            continue;
        }
        let parts: HashMap<_, _> = parts.filter_map(|part| part.split_once('=')).collect();
        match (parts.get("as"), parts.get("g"), parts.get("v")) {
            (None, _, _) => return Ok(Format::Object),
            (Some(&"Table"), Some(&"meta.k8s.io"), Some(&"v1")) => {
                return Ok(Format::Table(row_object, "meta.k8s.io/v1"));
            }
            (Some(&"Table"), Some(&"meta.k8s.io"), Some(&"v1beta1")) => {
                return Ok(Format::Table(row_object, "meta.k8s.io/v1beta1"));
            }
            _ => {}
        }
    }
    Err(ApiError::new(
        406,
        "NotAcceptable",
        "only the following media types are accepted: application/json",
    ))
}

/// Convert one object to the requested representation.
pub(super) fn represent(resource: &Resource, format: Format, document: Value) -> Value {
    match format {
        Format::Object => show(resource, vec![document]).remove(0),
        Format::Table(..) => {
            let metadata = json!({"resourceVersion": document["metadata"]["resourceVersion"]});
            to_table(resource, format, &[document], metadata)
        }
    }
}

/// Convert stored objects to the type that the client sees.
fn show(resource: &Resource, objects: Vec<Value>) -> Vec<Value> {
    if resource.is_new_event() {
        objects.iter().map(event::to_new).collect()
    } else {
        objects
    }
}

fn to_table(resource: &Resource, format: Format, objects: &[Value], metadata: Value) -> Value {
    let Format::Table(row_object, version) = format else {
        return Value::Null;
    };
    let mut table = table(resource, objects, metadata, row_object);
    table["apiVersion"] = version.into();
    for row in table["rows"].as_array_mut().into_iter().flatten() {
        match row_object {
            RowObject::Nothing => {}
            RowObject::Metadata => row["object"]["apiVersion"] = version.into(),
            RowObject::Full if resource.is_new_event() => {
                row["object"] = event::to_new(&row["object"]);
            }
            RowObject::Full => {}
        }
    }
    table
}

fn written_response(
    code: StatusCode,
    resource: &Resource,
    format: Format,
    written: Written,
) -> Response {
    let mut response = (code, Json(represent(resource, format, written.object))).into_response();
    for warning in &written.warnings {
        warn(&mut response, warning);
    }
    response
}

pub(super) fn warn(response: &mut Response, warning: &str) {
    // 299 is the code for miscellaneous warnings.
    let text = warning.replace('\\', "\\\\").replace('"', "\\\"");
    if let Ok(value) = HeaderValue::from_str(&format!("299 - \"{text}\"")) {
        response.headers_mut().append(WARNING, value);
    }
}

fn success(details: Option<Value>) -> Value {
    let mut status = json!({
        "kind": "Status",
        "apiVersion": "v1",
        "metadata": {},
        "status": "Success",
    });
    match details {
        Some(details) => status["details"] = details,
        None => status["code"] = 201.into(),
    }
    status
}

fn media_type(headers: &HeaderMap) -> &str {
    let value = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    value.split(';').next().unwrap_or_default().trim()
}

fn unsupported_media_type(media_type: &str, supported: &str) -> ApiError {
    ApiError::new(
        415,
        "UnsupportedMediaType",
        format!(
            "the body of the request was in an unsupported format ({media_type:?}); accepted: {supported}"
        ),
    )
}

/// Parse a body in any of the supported formats.
fn parse_object(headers: &HeaderMap, body: &[u8]) -> Result<Value, ApiError> {
    match media_type(headers) {
        "" | "application/json" => parse_body(body),
        protobuf::MEDIA_TYPE => protobuf::decode(body),
        other => {
            let supported = format!("application/json, {}", protobuf::MEDIA_TYPE);
            Err(unsupported_media_type(other, &supported))
        }
    }
}

/// Parse an object of a certain type.
pub(super) fn parse(headers: &HeaderMap, body: &[u8], kind: &str) -> Result<Value, ApiError> {
    let document = parse_object(headers, body)?;
    match document["kind"].as_str() {
        None => Ok(document),
        Some(actual) if actual == kind => Ok(document),
        Some(actual) => Err(ApiError::bad_request(format!(
            "the object has kind {actual:?}, but the request needs {kind:?}"
        ))),
    }
}

/// Applies can be in YAML. Most clients send JSON nevertheless, which is much faster to read.
fn parse_patch(patch_type: PatchType, body: &[u8]) -> Result<Value, ApiError> {
    let result = parse_body(body);
    if result.is_ok() || !matches!(patch_type, PatchType::Apply { .. }) {
        return result;
    }
    let text = std::str::from_utf8(body).map_err(|error| error.to_string());
    text.and_then(yaml::parse)
        .map_err(|error| ApiError::bad_request(format!("the body is not valid YAML: {error}")))
}

/// Tell the registry which fields the body has more than once, if anybody wants to know.
fn with_duplicates(
    registry: Arc<Registry>,
    headers: &HeaderMap,
    body: &[u8],
    validation: FieldValidation,
) -> Arc<Registry> {
    let media_type = media_type(headers);
    // The operations of a JSON patch are not the fields of an object.
    let is_object = !["application/json-patch+json", protobuf::MEDIA_TYPE].contains(&media_type);
    if validation == FieldValidation::Ignore || !is_object {
        return registry;
    }
    let duplicates = json::duplicates(body);
    if duplicates.is_empty() {
        return registry;
    }
    Arc::new(registry.with_duplicates(duplicates))
}

fn parse_body(body: &[u8]) -> Result<Value, ApiError> {
    serde_json::from_slice(body)
        .map_err(|error| ApiError::bad_request(format!("the body is not valid JSON: {error}")))
}

fn patch_type(headers: &HeaderMap, parameters: &Parameters) -> Result<PatchType, ApiError> {
    let media_type = media_type(headers);
    let invalid = |detail| {
        let message = format!("PatchOptions.meta.k8s.io \"\" is invalid: {detail}");
        Err(ApiError::new(422, "Invalid", message))
    };
    if media_type == "application/apply-patch+yaml" {
        if parameters.get("fieldManager").is_none_or(String::is_empty) {
            return invalid("fieldManager: Required value: is required for apply patch");
        }
        let force = is_true(parameters, "force");
        return Ok(PatchType::Apply { force });
    }
    if parameters.contains_key("force") {
        return invalid("force: Forbidden: may not be specified for non-apply patch");
    }
    match media_type {
        "application/json-patch+json" => Ok(PatchType::Json),
        "application/merge-patch+json" => Ok(PatchType::Merge),
        "application/strategic-merge-patch+json" => Ok(PatchType::Strategic),
        other => Err(unsupported_media_type(
            other,
            "application/json-patch+json, application/merge-patch+json, \
             application/strategic-merge-patch+json, application/apply-patch+yaml",
        )),
    }
}

/// The name under which `managedFields` contains the changes of a request.
fn field_manager(headers: &HeaderMap, parameters: &Parameters) -> Result<String, ApiError> {
    const MAX_LENGTH: usize = 128;
    let is_printable = |character: char| !character.is_control();
    if let Some(name) = parameters
        .get("fieldManager")
        .filter(|name| !name.is_empty())
    {
        if name.len() > MAX_LENGTH || !name.chars().all(is_printable) {
            return Err(ApiError::new(
                422,
                "Invalid",
                format!("fieldManager must have at most {MAX_LENGTH} printable characters"),
            ));
        }
        return Ok(name.clone());
    }
    let agent = headers
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok());
    let name = agent.unwrap_or_default().split('/').next();
    // Header values that are text only contain ASCII.
    let name = name.unwrap_or_default().chars().take(MAX_LENGTH);
    let name: String = name.filter(|character| is_printable(*character)).collect();
    Ok(if name.is_empty() {
        "unknown".to_owned()
    } else {
        name
    })
}

fn field_validation(parameters: &Parameters) -> Result<FieldValidation, ApiError> {
    match parameters.get("fieldValidation").map_or("", String::as_str) {
        "" | "Warn" => Ok(FieldValidation::Warn),
        "Ignore" => Ok(FieldValidation::Ignore),
        "Strict" => Ok(FieldValidation::Strict),
        other => Err(ApiError::bad_request(format!(
            "fieldValidation {other:?} is not one of Ignore, Warn, Strict"
        ))),
    }
}

fn check_dry_run(value: &str) -> Result<(), ApiError> {
    if value == "All" {
        return Ok(());
    }
    let message = format!("dryRun {value:?} is not supported; the only possible value is \"All\"");
    Err(ApiError::bad_request(message))
}

/// Get the registry for a request with a body that can ask for a dry run.
fn registry_for(registry: Arc<Registry>, options: &Value) -> Result<Arc<Registry>, ApiError> {
    let values = options["dryRun"].as_array().map_or(&[][..], Vec::as_slice);
    for value in values {
        check_dry_run(value.as_str().unwrap_or_default())?;
    }
    if values.is_empty() {
        return Ok(registry);
    }
    Ok(Arc::new(registry.dry_run()))
}

/// The options of a deletion, which are optional.
fn delete_options(headers: &HeaderMap, body: &[u8]) -> Result<Value, ApiError> {
    if body.is_empty() {
        Ok(Value::Null)
    } else {
        parse_object(headers, body)
    }
}

/// Options can be in the query or in the body. The body takes precedence.
fn parse_delete_options(
    parameters: &Parameters,
    options: &Value,
) -> Result<DeleteOptions, ApiError> {
    let grace_period_seconds = match (
        &options["gracePeriodSeconds"],
        parameters.get("gracePeriodSeconds"),
    ) {
        (Value::Null, None) => None,
        (Value::Null, Some(text)) => Some(text.parse().map_err(|_| {
            ApiError::bad_request(format!("gracePeriodSeconds {text:?} is not a number"))
        })?),
        (value, _) => Some(value.as_i64().ok_or_else(|| {
            ApiError::bad_request(format!("gracePeriodSeconds {value} is not a number"))
        })?),
    };
    let propagation = options["propagationPolicy"]
        .as_str()
        .or(parameters.get("propagationPolicy").map(String::as_str));
    let propagation = match propagation {
        None | Some("Background") => Propagation::Background,
        Some("Foreground") => Propagation::Foreground,
        Some("Orphan") => Propagation::Orphan,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "propagationPolicy {other:?} is not one of Background, Foreground, Orphan"
            )));
        }
    };
    let precondition = |name: &str| options["preconditions"][name].as_str().map(str::to_owned);
    Ok(DeleteOptions {
        propagation,
        grace_period_seconds,
        uid: precondition("uid"),
        resource_version: precondition("resourceVersion"),
    })
}

pub(super) fn filter(
    resource: &'static Resource,
    parameters: &Parameters,
) -> Result<Filter, ApiError> {
    let get = |name: &str| parameters.get(name).map_or("", String::as_str);
    let labels = get("labelSelector");
    if resource.is_new_event() {
        let fields = event::translate_selector(get("fieldSelector"));
        return Filter::parse(resource.stored(), labels, &fields);
    }
    Filter::parse(resource, labels, get("fieldSelector"))
}

pub(super) fn is_true(parameters: &Parameters, name: &str) -> bool {
    parameters
        .get(name)
        .is_some_and(|value| ["", "1", "true"].contains(&value.as_str()))
}

/// The revision to start after. `None` means the current state.
pub(super) fn start_revision(parameters: &Parameters) -> Result<Option<Revision>, ApiError> {
    match parameters.get("resourceVersion").map_or("", String::as_str) {
        "" | "0" => Ok(None),
        text => text
            .parse()
            .map(Some)
            .map_err(|_| ApiError::bad_request(format!("invalid resource version {text:?}"))),
    }
}
