//! HTTP router and handlers for the AgentCache daemon.

use std::io;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agentcache_core::{compute_disk_id, validate_namespace, CacheError, Persistence, Provenance};
use agentcache_protocol::{
    max_request_body_bytes, status_for_error, unix_time_ms, DeleteRequestWire, DeleteResponse,
    EraseRequestWire, EraseResponse, EraseSelection, ErrorEnvelope, GetRequestWire, GetResponse,
    HealthResponse, InvalidateRequestWire, InvalidateResponse, KeySpec, LeaseAcquireRequest,
    LeaseAcquireResponse, LeaseReleaseRequest, LeaseReleaseResponse, PruneResponse, SetRequestWire,
    SetResponse, ShutdownResponse, StatsResponse, API_PATH_ADMIN_SHUTDOWN, API_PATH_DELETE,
    API_PATH_ERASE, API_PATH_GET, API_PATH_HEALTH, API_PATH_INVALIDATE, API_PATH_LEASE_ACQUIRE,
    API_PATH_LEASE_RELEASE, API_PATH_PRUNE, API_PATH_SET, API_PATH_STATS, MAX_LEASES,
};
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Extension, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth::{bearer_token, find_principal, namespace_allowed, Principal};
use crate::leases::{Lease, LeaseTable};
use crate::state::{lock_unpoisoned, AppState};

/// Retry hint returned to callers that must wait for an active lease.
const LEASE_RETRY_AFTER_MS: u64 = 50;

/// Body limit for key-only endpoints (`get`, `delete`, `lease/acquire`): 1 MiB.
const KEY_BODY_LIMIT: usize = 1024 * 1024;
/// Body limit for small non-key endpoints (`invalidate`, `erase`, `lease/release`, `prune`): 128 KiB.
const SMALL_BODY_LIMIT: usize = 128 * 1024;
/// Compact JSON pre-JCS size bound for canonical `components`: 128 KiB.
const MAX_PRE_JCS_COMPONENTS_BYTES: usize = 128 * 1024;
/// Minimum body bytes drained on a 401 response before returning the error.
const MIN_AUTH_DRAIN_BYTES: usize = 32 * 1024 * 1024;
/// Maximum time spent draining a request body on an unauthenticated request.
const AUTH_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

const GET_FIELDS: &[&str] = &["namespace", "key", "schema", "components", "allow_stale"];
const SET_FIELDS: &[&str] = &[
    "namespace",
    "key",
    "schema",
    "components",
    "value",
    "content_type",
    "ttl_ms",
    "stale_ms",
    "tags",
    "subjects",
    "provenance",
    "persistence",
    "lease_id",
];
const DELETE_FIELDS: &[&str] = &[
    "namespace",
    "key",
    "schema",
    "components",
    "expected_version",
];
const INVALIDATE_FIELDS: &[&str] = &["namespace", "tags"];
const ERASE_FIELDS: &[&str] = &["namespace", "all", "subjects"];
const LEASE_ACQUIRE_FIELDS: &[&str] = &[
    "namespace",
    "key",
    "schema",
    "components",
    "allow_stale",
    "lease_ms",
];
const LEASE_RELEASE_FIELDS: &[&str] = &["lease_id"];
const PROVENANCE_FIELDS: &[&str] = &[
    "source",
    "producer",
    "uri",
    "retrieved_at_ms",
    "trust",
    "sensitivity",
];

/// Non-key fields of `POST /v1/get` after `namespace` and `key` are extracted.
#[derive(Deserialize)]
struct GetRest {
    #[serde(default)]
    allow_stale: bool,
}

/// Non-key fields of `POST /v1/set` after `namespace` and `key` are extracted.
#[derive(Deserialize)]
struct SetRest {
    value: String,
    #[serde(default)]
    content_type: Option<String>,
    ttl_ms: u64,
    #[serde(default)]
    stale_ms: Option<u64>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    subjects: Option<Vec<String>>,
    #[serde(default)]
    provenance: Option<Provenance>,
    #[serde(default)]
    persistence: Option<Persistence>,
    #[serde(default)]
    lease_id: Option<String>,
}

/// Non-key fields of `POST /v1/delete` after `namespace` and `key` are extracted.
#[derive(Deserialize)]
struct DeleteRest {
    #[serde(default)]
    expected_version: Option<String>,
}

/// Non-key fields of `POST /v1/lease/acquire` after `namespace` and `key` are extracted.
#[derive(Deserialize)]
struct LeaseAcquireRest {
    #[serde(default)]
    allow_stale: Option<bool>,
    #[serde(default)]
    lease_ms: Option<u64>,
}

/// Fields of `POST /v1/invalidate` other than `namespace`.
#[derive(Deserialize)]
struct InvalidateTagsRest {
    tags: Vec<String>,
}

/// Fields of `POST /v1/erase` other than `namespace`.
#[derive(Deserialize)]
struct EraseRest {
    #[serde(default)]
    all: Option<bool>,
    #[serde(default)]
    subjects: Option<Vec<String>>,
}

/// Counting `io::Write` that aborts serialization once `limit` bytes are exceeded.
struct CompactSizeCounter {
    bytes: usize,
    limit: usize,
    exceeded: bool,
}

impl io::Write for CompactSizeCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(buf.len()) > self.limit {
            self.exceeded = true;
            return Err(io::Error::other(
                "canonical components exceed compact size limit",
            ));
        }
        self.bytes += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Returns the request body limit in bytes for a cache with `max_entry_bytes`.
///
/// Spec section 5 defines the limit as `ceil(max_entry_bytes * 4 / 3) + 1 MiB`
/// (base64 expansion plus JSON envelope and metadata), capped at 64 MiB.
pub(crate) fn body_limit_bytes(max_entry_bytes: u64) -> usize {
    usize::try_from(max_request_body_bytes(max_entry_bytes)).unwrap_or(usize::MAX)
}

/// An HTTP error response with the protocol error envelope.
#[derive(Debug)]
pub(crate) struct ApiError {
    status: StatusCode,
    envelope: ErrorEnvelope,
}

impl ApiError {
    fn new(status: StatusCode, envelope: ErrorEnvelope) -> Self {
        Self { status, envelope }
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            ErrorEnvelope::invalid_input(message),
        )
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            ErrorEnvelope::unauthorized(message),
        )
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorEnvelope::forbidden(message))
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorEnvelope::not_found(message))
    }

    pub fn lease_invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, ErrorEnvelope::lease_invalid(message))
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorEnvelope::too_large(message),
        )
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorEnvelope::rate_limited(message),
        )
    }
}

impl From<CacheError> for ApiError {
    fn from(error: CacheError) -> Self {
        let status = StatusCode::from_u16(status_for_error(&error))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::new(status, ErrorEnvelope::from_cache_error(&error))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status;
        let mut response = json_response(status, &self.envelope);
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = status;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
        Err(_) => {
            let fallback =
                br#"{"error":{"code":"internal","message":"failed to serialize response"}}"#;
            let mut response = Response::new(Body::from(&fallback[..]));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
    }
}

/// Builds the router with the unauthenticated `/health` route and the
/// authenticated `/v1/*` routes with per-endpoint body limits.
pub(crate) fn build_router(state: Arc<AppState>) -> Router {
    let set_body_limit = state.body_limit;
    let v1 = Router::new()
        .route(
            API_PATH_GET,
            post(handle_get).layer(DefaultBodyLimit::max(KEY_BODY_LIMIT)),
        )
        .route(
            API_PATH_SET,
            post(handle_set).layer(DefaultBodyLimit::max(set_body_limit)),
        )
        .route(
            API_PATH_DELETE,
            post(handle_delete).layer(DefaultBodyLimit::max(KEY_BODY_LIMIT)),
        )
        .route(
            API_PATH_INVALIDATE,
            post(handle_invalidate).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route(
            API_PATH_ERASE,
            post(handle_erase).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route(
            API_PATH_PRUNE,
            post(handle_prune).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route(
            API_PATH_STATS,
            get(handle_stats).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route(
            API_PATH_LEASE_ACQUIRE,
            post(handle_lease_acquire).layer(DefaultBodyLimit::max(KEY_BODY_LIMIT)),
        )
        .route(
            API_PATH_LEASE_RELEASE,
            post(handle_lease_release).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route(
            API_PATH_ADMIN_SHUTDOWN,
            post(handle_shutdown).layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT)),
        )
        .route("/v1", any(handle_unknown_v1))
        .route("/v1/{*rest}", any(handle_unknown_v1))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state);

    Router::new()
        .route(API_PATH_HEALTH, get(handle_health))
        .merge(v1)
        .fallback(handle_unknown_path)
}

/// Authenticates `/v1/*` requests, attaches the principal, and updates counters.
async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    state.counters.requests.fetch_add(1, Ordering::Relaxed);
    let principal = bearer_token(request.headers())
        .and_then(|token| find_principal(&state.principals, &token).cloned());
    let Some(principal) = principal else {
        state.counters.unauthorized.fetch_add(1, Ordering::Relaxed);
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
        // Drain/discard incoming body chunks (without buffering them in memory)
        // before responding so clients receive a clean HTTP 401 rather than a
        // TCP connection reset on Windows loopback.
        let drain_cap = state.body_limit.max(MIN_AUTH_DRAIN_BYTES);
        let drained = matches!(
            tokio::time::timeout(
                AUTH_DRAIN_TIMEOUT,
                drain_body(request.into_body(), drain_cap)
            )
            .await,
            Ok(true)
        );
        let mut response: Response =
            ApiError::unauthorized("missing or invalid bearer token").into_response();
        if !drained {
            response
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        return response;
    };
    request.extensions_mut().insert(principal);
    let response = next.run(request).await;
    if response.status().is_client_error() || response.status().is_server_error() {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
    }
    response
}

/// Consumes a body stream frame by frame without retaining bytes.
///
/// Returns `true` when the stream reached its end, or `false` when it errored
/// or exceeded `max_bytes`.
async fn drain_body(mut body: Body, max_bytes: usize) -> bool {
    let mut total = 0usize;
    loop {
        let frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        match frame {
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    total = total.saturating_add(data.len());
                    if total > max_bytes {
                        return false;
                    }
                }
            }
            Some(Err(_)) => return false,
            None => return true,
        }
    }
}

/// Runs synchronous cache/SQLite work off tokio worker threads.
async fn run_blocking<T, F>(work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        ApiError::from(CacheError::Internal(format!(
            "blocking cache task failed: {error}"
        )))
    })?
}

fn read_body(limit: usize, body: Result<Bytes, BytesRejection>) -> Result<Bytes, ApiError> {
    match body {
        Ok(bytes) => Ok(bytes),
        Err(rejection) => {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                Err(ApiError::too_large(format!(
                    "request body exceeds the {limit} byte limit"
                )))
            } else {
                Err(ApiError::invalid_input(format!(
                    "failed to read request body: {}",
                    rejection.body_text()
                )))
            }
        }
    }
}

/// Rejects unknown body fields and malformed nested key or provenance objects.
fn check_allowed_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    for field in object.keys() {
        if !allowed.contains(&field.as_str()) {
            return Err(ApiError::invalid_input(format!("unknown field '{field}'")));
        }
    }
    if let Some(Value::Object(key_object)) = object.get("key") {
        let keys: Vec<&str> = key_object.keys().map(String::as_str).collect();
        let raw_only = keys.len() == 1 && keys[0] == "key";
        let canonical_only =
            keys.len() == 2 && keys.contains(&"schema") && keys.contains(&"components");
        if !(raw_only || canonical_only) {
            return Err(ApiError::invalid_input(
                "key object must contain either 'key' or 'schema' and 'components'",
            ));
        }
    }
    if let Some(Value::Object(provenance)) = object.get("provenance") {
        for field in provenance.keys() {
            if !PROVENANCE_FIELDS.contains(&field.as_str()) {
                return Err(ApiError::invalid_input(format!(
                    "unknown field 'provenance.{field}'"
                )));
            }
        }
    }
    Ok(())
}

/// Parses the request body once into a JSON object `Value` map.
fn parse_json_object(
    limit: usize,
    body: Result<Bytes, BytesRejection>,
) -> Result<Map<String, Value>, ApiError> {
    let bytes = read_body(limit, body)?;
    let value: Value = agentcache_core::parse_json_strict(&bytes)
        .map_err(|error| ApiError::invalid_input(error.message().to_owned()))?;
    let Value::Object(object) = value else {
        return Err(ApiError::invalid_input(
            "request body must be a JSON object",
        ));
    };
    Ok(object)
}

/// Removes and returns the `namespace` string field without cloning it.
fn take_namespace(object: &mut Map<String, Value>) -> Result<String, ApiError> {
    match object.remove("namespace") {
        Some(Value::String(namespace)) => Ok(namespace),
        _ => Err(ApiError::invalid_input(
            "namespace is required and must be a string",
        )),
    }
}

/// Deserializes remaining fields from an already-parsed JSON object map.
fn parse_rest<T: DeserializeOwned>(object: Map<String, Value>) -> Result<T, ApiError> {
    serde_json::from_value(Value::Object(object))
        .map_err(|error| ApiError::invalid_input(format!("invalid request body: {error}")))
}

/// Measures `components` compact JSON size without building a JCS string.
fn check_components_compact_size(components: &Value) -> Result<(), ApiError> {
    let mut counter = CompactSizeCounter {
        bytes: 0,
        limit: MAX_PRE_JCS_COMPONENTS_BYTES,
        exceeded: false,
    };
    match serde_json::to_writer(&mut counter, components) {
        Ok(()) => Ok(()),
        Err(_) if counter.exceeded => Err(ApiError::from(CacheError::TooLarge(format!(
            "canonical key components compact JSON exceeds {MAX_PRE_JCS_COMPONENTS_BYTES} bytes"
        )))),
        Err(error) => Err(ApiError::from(CacheError::InvalidInput(format!(
            "canonical key components cannot be serialized: {error}"
        )))),
    }
}

/// Extracts and validates `KeySpec` by moving fields out of `object`.
///
/// `components` is moved (never cloned into a second DOM), measured with a
/// bounded writer before any JCS run, and validated through core `KeySpec::validate`
/// so `CacheError::TooLarge` maps to HTTP 413 `too_large` rather than serde 400.
fn extract_key_spec(object: &mut Map<String, Value>) -> Result<KeySpec, ApiError> {
    let spec = if object.contains_key("key") {
        if object.contains_key("schema") || object.contains_key("components") {
            return Err(ApiError::invalid_input(
                "key spec must contain either 'key' or 'schema' and 'components', not both",
            ));
        }
        match object.remove("key") {
            Some(Value::String(raw)) => KeySpec::raw(raw),
            Some(Value::Object(mut key_map)) => {
                let has_key = key_map.contains_key("key");
                let has_schema = key_map.contains_key("schema");
                let has_components = key_map.contains_key("components");
                if has_key && !has_schema && !has_components && key_map.len() == 1 {
                    match key_map.remove("key") {
                        Some(Value::String(raw)) => KeySpec::raw(raw),
                        _ => return Err(ApiError::invalid_input("'key' must be a string")),
                    }
                } else if has_schema && has_components && !has_key && key_map.len() == 2 {
                    let schema = match key_map.remove("schema") {
                        Some(Value::String(schema)) => schema,
                        _ => return Err(ApiError::invalid_input("'schema' must be a string")),
                    };
                    let components = key_map.remove("components").unwrap_or(Value::Null);
                    check_components_compact_size(&components)?;
                    KeySpec::canonical(schema, components)
                } else {
                    return Err(ApiError::invalid_input(
                        "key object must contain either 'key' or 'schema' and 'components'",
                    ));
                }
            }
            _ => {
                return Err(ApiError::invalid_input(
                    "'key' must be a string or a key object",
                ))
            }
        }
    } else {
        let schema = object.remove("schema");
        let components = object.remove("components");
        match (schema, components) {
            (Some(schema_value), Some(components)) => {
                let Value::String(schema) = schema_value else {
                    return Err(ApiError::invalid_input("'schema' must be a string"));
                };
                check_components_compact_size(&components)?;
                KeySpec::canonical(schema, components)
            }
            (Some(_), None) => {
                return Err(ApiError::invalid_input(
                    "key spec with 'schema' must also contain 'components'",
                ));
            }
            (None, Some(_)) => {
                return Err(ApiError::invalid_input(
                    "key spec with 'components' must also contain 'schema'",
                ));
            }
            (None, None) => {
                return Err(ApiError::invalid_input(
                    "key spec must contain either 'key' or 'schema' and 'components'",
                ));
            }
        }
    };
    spec.validate()?;
    Ok(spec)
}

/// Parses a body for endpoints that take `{}` (or an empty body).
fn parse_empty_body(limit: usize, body: Result<Bytes, BytesRejection>) -> Result<(), ApiError> {
    let bytes = read_body(limit, body)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let value: Value = agentcache_core::parse_json_strict(&bytes)
        .map_err(|error| ApiError::invalid_input(error.message().to_owned()))?;
    let Value::Object(object) = value else {
        return Err(ApiError::invalid_input(
            "request body must be a JSON object",
        ));
    };
    if let Some(field) = object.keys().next() {
        return Err(ApiError::invalid_input(format!("unknown field '{field}'")));
    }
    Ok(())
}

async fn handle_health() -> Json<HealthResponse> {
    Json(HealthResponse::ok())
}

async fn handle_unknown_path() -> ApiError {
    ApiError::not_found("not found")
}

async fn handle_unknown_v1() -> ApiError {
    ApiError::not_found("unknown /v1 endpoint")
}

async fn handle_get(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<GetResponse>, ApiError> {
    let mut object = parse_json_object(KEY_BODY_LIMIT, body)?;
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    if !namespace_allowed(&principal, &namespace) {
        // Scope check precedes key shape validation and JCS canonicalization.
        return Ok(Json(GetResponse::miss()));
    }
    check_allowed_fields(&object, GET_FIELDS)?;
    let key = extract_key_spec(&mut object)?;
    let rest: GetRest = parse_rest(object)?;
    let wire = GetRequestWire {
        namespace,
        key,
        allow_stale: rest.allow_stale,
    };
    let core_request = wire.to_core_request();
    let cache = state.cache.clone();
    let result = run_blocking(move || Ok(cache.get(&core_request)?)).await?;
    Ok(Json(GetResponse::from_result(&result)))
}

async fn handle_set(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<SetResponse>, ApiError> {
    let mut object = parse_json_object(state.body_limit, body)?;
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    if !namespace_allowed(&principal, &namespace) {
        return Err(state.forbid("principal is not allowed to write to this namespace"));
    }
    check_allowed_fields(&object, SET_FIELDS)?;
    let key = extract_key_spec(&mut object)?;
    let rest: SetRest = parse_rest(object)?;
    let wire = SetRequestWire {
        namespace,
        key,
        value: rest.value,
        content_type: rest.content_type,
        ttl_ms: rest.ttl_ms,
        stale_ms: rest.stale_ms,
        tags: rest.tags,
        subjects: rest.subjects,
        provenance: rest.provenance,
        persistence: rest.persistence,
        lease_id: rest.lease_id,
    };
    let core_request = wire.to_core_request()?;
    let Some(lease_id) = wire.lease_id.clone() else {
        let cache = state.cache.clone();
        let result = run_blocking(move || Ok(cache.set(&core_request)?)).await?;
        return Ok(Json(SetResponse::from_result(&result)));
    };

    let resolved = wire.key.resolve()?;
    let disk_id = compute_disk_id(&wire.namespace, &resolved.resolved_key);
    let namespace = wire.namespace.clone();
    let principal_name = principal.name.clone();
    let state_for_task = state.clone();

    let response = run_blocking(move || {
        // Runs on a spawn_blocking thread (never holding a std Mutex across
        // an async .await). The barrier serializes lease-backed stores against
        // generation-changing invalidation and erase operations.
        let _barrier = lock_unpoisoned(&state_for_task.barrier);
        let current_snapshot = state_for_task
            .cache
            .generation_tracker()
            .namespace_snapshot(&namespace);

        {
            let mut leases = lock_unpoisoned(&state_for_task.leases);
            enum LeaseCheck {
                Valid,
                Invalid,
                StaleSnapshot,
            }
            // Expiry alone does not reject an unreplaced lease record of this
            // caller while generations still match.
            let check = match leases.get(&namespace, &disk_id) {
                None => LeaseCheck::Invalid,
                Some(lease) if lease.lease_id != lease_id => LeaseCheck::Invalid,
                Some(lease) if lease.principal != principal_name => LeaseCheck::Invalid,
                Some(lease) if lease.namespace != namespace || lease.disk_id != disk_id => {
                    LeaseCheck::Invalid
                }
                Some(lease) if lease.generations != current_snapshot => LeaseCheck::StaleSnapshot,
                Some(_) => LeaseCheck::Valid,
            };
            match check {
                LeaseCheck::Valid => {}
                LeaseCheck::Invalid => {
                    // Never release or evict another holder's lease on a mismatch.
                    return Err(ApiError::lease_invalid(
                        "lease is missing, consumed, or does not match this request",
                    ));
                }
                LeaseCheck::StaleSnapshot => {
                    leases.remove_if_matches(&namespace, &disk_id, &lease_id);
                    return Err(ApiError::lease_invalid(
                        "lease was invalidated by a generation change",
                    ));
                }
            }
        } // Release the leases mutex before executing cache.set.

        let result = state_for_task.cache.set(&core_request)?;

        // Store succeeded: compare-and-remove only that exact lease id. On
        // store failure the lease record remains available for a retry.
        {
            let mut leases = lock_unpoisoned(&state_for_task.leases);
            if leases
                .remove_if_matches(&namespace, &disk_id, &lease_id)
                .is_some()
            {
                state_for_task
                    .counters
                    .lease_releases
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(SetResponse::from_result(&result))
    })
    .await?;
    Ok(Json(response))
}

async fn handle_delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<DeleteResponse>, ApiError> {
    let mut object = parse_json_object(KEY_BODY_LIMIT, body)?;
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    if !namespace_allowed(&principal, &namespace) {
        return Err(state.forbid("principal is not allowed to delete in this namespace"));
    }
    check_allowed_fields(&object, DELETE_FIELDS)?;
    let key = extract_key_spec(&mut object)?;
    let rest: DeleteRest = parse_rest(object)?;
    let wire = DeleteRequestWire {
        namespace,
        key,
        expected_version: rest.expected_version,
    };
    let core_request = wire.to_core_request();
    let cache = state.cache.clone();
    let result = run_blocking(move || Ok(cache.delete(&core_request)?)).await?;
    Ok(Json(DeleteResponse::from(result.deleted)))
}

async fn handle_invalidate(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<InvalidateResponse>, ApiError> {
    let mut object = parse_json_object(SMALL_BODY_LIMIT, body)?;
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    if !namespace_allowed(&principal, &namespace) {
        return Err(state.forbid("principal is not allowed to invalidate in this namespace"));
    }
    check_allowed_fields(&object, INVALIDATE_FIELDS)?;
    let rest: InvalidateTagsRest = parse_rest(object)?;
    let wire = InvalidateRequestWire {
        namespace,
        tags: rest.tags,
    };
    if wire.tags.is_empty() {
        return Err(ApiError::invalid_input("tags must not be empty"));
    }
    let core_request = wire.to_core_request();
    let state_for_task = state.clone();
    let result = run_blocking(move || {
        let _barrier = lock_unpoisoned(&state_for_task.barrier);
        Ok(state_for_task.cache.invalidate_tags(&core_request)?)
    })
    .await?;
    Ok(Json(InvalidateResponse::from(&result)))
}

async fn handle_erase(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<EraseResponse>, ApiError> {
    let mut object = parse_json_object(SMALL_BODY_LIMIT, body)?;
    if !principal.admin {
        return Err(state.forbid("admin principal required"));
    }
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    check_allowed_fields(&object, ERASE_FIELDS)?;
    let rest: EraseRest = parse_rest(object)?;
    let wire = EraseRequestWire {
        namespace,
        all: rest.all,
        subjects: rest.subjects,
    };
    let selection = wire.selector()?;
    let erase_namespace = wire.namespace;
    let subjects = wire.subjects.unwrap_or_default();
    let state_for_task = state.clone();
    let result = run_blocking(move || {
        let _barrier = lock_unpoisoned(&state_for_task.barrier);
        match selection {
            EraseSelection::All => Ok(state_for_task.cache.erase_namespace(&erase_namespace)?),
            EraseSelection::Subjects => Ok(state_for_task
                .cache
                .erase_subjects(&erase_namespace, &subjects)?),
        }
    })
    .await?;
    Ok(Json(EraseResponse::from(result.erased_entries)))
}

async fn handle_prune(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<PruneResponse>, ApiError> {
    if !principal.admin {
        return Err(state.forbid("admin principal required"));
    }
    parse_empty_body(SMALL_BODY_LIMIT, body)?;
    let cache = state.cache.clone();
    let result = run_blocking(move || Ok(cache.prune()?)).await?;
    Ok(Json(PruneResponse::from(&result)))
}

async fn handle_stats(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<StatsResponse>, ApiError> {
    if !principal.admin {
        return Err(state.forbid("admin principal required"));
    }
    let cache = state.cache.clone();
    let snapshot = run_blocking(move || Ok(cache.stats()?)).await?;
    let now_ms = unix_time_ms();
    let active_leases = {
        let mut leases = lock_unpoisoned(&state.leases);
        leases.purge_expired(now_ms);
        leases.active_count(now_ms) as u64
    };
    let server = state.counters.snapshot(active_leases);
    Ok(Json(StatsResponse::from_snapshot(&snapshot, server)))
}

async fn handle_shutdown(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<ShutdownResponse>, ApiError> {
    if !principal.admin {
        return Err(state.forbid("admin principal required"));
    }
    parse_empty_body(SMALL_BODY_LIMIT, body)?;
    state.trigger_shutdown();
    Ok(Json(ShutdownResponse::default()))
}

async fn handle_lease_acquire(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<LeaseAcquireResponse>, ApiError> {
    let mut object = parse_json_object(KEY_BODY_LIMIT, body)?;
    let namespace = take_namespace(&mut object)?;
    validate_namespace(&namespace)?;
    if !namespace_allowed(&principal, &namespace) {
        return Err(state.forbid("principal is not allowed to lease in this namespace"));
    }
    check_allowed_fields(&object, LEASE_ACQUIRE_FIELDS)?;
    let key = extract_key_spec(&mut object)?;
    let rest: LeaseAcquireRest = parse_rest(object)?;
    let wire = LeaseAcquireRequest {
        namespace,
        key,
        allow_stale: rest.allow_stale,
        lease_ms: rest.lease_ms,
    };
    let lease_ms = wire.resolved_lease_ms()?;
    let allow_stale = wire.allow_stale_enabled();

    let get_request = agentcache_core::GetRequest {
        namespace: wire.namespace.clone(),
        key: wire.key.clone(),
        allow_stale,
    };
    let resolve_key = wire.key.clone();
    let namespace = wire.namespace.clone();
    let principal_name = principal.name.clone();
    let state_for_task = state.clone();
    let response = run_blocking(move || -> Result<LeaseAcquireResponse, ApiError> {
        // Hold `barrier` across the cache read AND lease insert/replacement.
        // Without this, a contender can read a miss before the holder commits
        // and then be granted a second lease on the freshly populated key.
        // Lock order: barrier -> cache (mutation_lock / generations) -> leases.
        // Runs on a blocking thread so `barrier` never blocks a tokio worker.
        let _barrier = lock_unpoisoned(&state_for_task.barrier);
        let resolved = resolve_key.resolve()?;
        let disk_id = compute_disk_id(&namespace, &resolved.resolved_key);
        let existing = state_for_task.cache.get(&get_request)?;
        if let Some(hit) = LeaseAcquireResponse::from_get_result(&existing) {
            return Ok(hit);
        }

        // Compute snapshot after cache.get under the same barrier so the lease
        // matches the generations observed during that read.
        let snapshot = state_for_task
            .cache
            .generation_tracker()
            .namespace_snapshot(&namespace);
        let now_ms = unix_time_ms();
        let expires_at_ms = now_ms
            .checked_add(lease_ms)
            .ok_or_else(|| ApiError::invalid_input("lease expiry overflows the timestamp range"))?;

        let mut leases = lock_unpoisoned(&state_for_task.leases);
        leases.purge_expired(now_ms);
        if let Some(active) = leases.get(&namespace, &disk_id) {
            if active.is_active(now_ms) {
                let active_expires = active.expires_at_ms;
                state_for_task
                    .counters
                    .lease_waits
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(LeaseAcquireResponse::wait(
                    LEASE_RETRY_AFTER_MS,
                    active_expires,
                ));
            }
        }
        if leases.active_count(now_ms) >= MAX_LEASES {
            return Err(state_for_task.rate_limit("too many active load leases"));
        }

        let lease_id = generate_lease_id(&leases)?;
        leases.insert(Lease {
            lease_id: lease_id.clone(),
            principal: principal_name,
            namespace,
            disk_id,
            expires_at_ms,
            lease_ms,
            generations: snapshot.clone(),
        });
        state_for_task
            .counters
            .leases_acquired
            .fetch_add(1, Ordering::Relaxed);
        Ok(LeaseAcquireResponse::acquired(
            lease_id,
            expires_at_ms,
            snapshot,
        ))
    })
    .await?;
    Ok(Json(response))
}

async fn handle_lease_release(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<LeaseReleaseResponse>, ApiError> {
    let object = parse_json_object(SMALL_BODY_LIMIT, body)?;
    check_allowed_fields(&object, LEASE_RELEASE_FIELDS)?;
    let wire: LeaseReleaseRequest = parse_rest(object)?;
    if wire.lease_id.is_empty() {
        return Err(ApiError::invalid_input("lease_id must not be empty"));
    }
    let now_ms = unix_time_ms();
    let mut leases = lock_unpoisoned(&state.leases);
    leases.purge_expired(now_ms);
    let owned = leases.is_owned_by(&wire.lease_id, &principal.name);
    let released = owned && leases.remove_by_id(&wire.lease_id).is_some();
    drop(leases);
    if released {
        state
            .counters
            .lease_releases
            .fetch_add(1, Ordering::Relaxed);
    }
    Ok(Json(LeaseReleaseResponse::from(released)))
}

/// Generates a random 32-hex-character lease identifier that is not in use.
fn generate_lease_id(leases: &LeaseTable) -> Result<String, CacheError> {
    for _ in 0..8 {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| CacheError::Internal(format!("OS random source failed: {error}")))?;
        let lease_id = hex::encode(bytes);
        if !leases.contains_id(&lease_id) {
            return Ok(lease_id);
        }
    }
    Err(CacheError::Internal(
        "failed to generate a unique lease id".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_limit_uses_base64_expansion_formula_and_cap() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(body_limit_bytes(0), MIB as usize);
        assert_eq!(body_limit_bytes(1), (2 + MIB) as usize);
        assert_eq!(body_limit_bytes(1024), (1366 + MIB) as usize);
        assert_eq!(body_limit_bytes(16 * MIB), (22_369_622 + MIB) as usize);
        assert_eq!(body_limit_bytes(48 * MIB), (64 * MIB) as usize);
        assert_eq!(body_limit_bytes(64 * MIB), (64 * MIB) as usize);
        assert_eq!(body_limit_bytes(u64::MAX), (64 * MIB) as usize);
    }

    fn object(value: &Value) -> &Map<String, Value> {
        value.as_object().expect("test value is an object")
    }

    #[test]
    fn allowed_fields_accept_known_and_reject_unknown_fields() {
        let valid = serde_json::json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "allow_stale": true
        });
        assert!(check_allowed_fields(object(&valid), GET_FIELDS).is_ok());

        let unknown = serde_json::json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "extra": 1
        });
        let message = check_allowed_fields(object(&unknown), GET_FIELDS)
            .unwrap_err()
            .envelope
            .message()
            .to_string();
        assert!(message.contains("unknown field"));
        assert!(message.contains("extra"));

        let flattened = serde_json::json!({
            "namespace": "ns",
            "schema": "prompt:v1",
            "components": {"q": "hi"}
        });
        assert!(check_allowed_fields(object(&flattened), GET_FIELDS).is_ok());

        let both_forms = serde_json::json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "schema": "s",
            "components": 1
        });
        assert!(check_allowed_fields(object(&both_forms), GET_FIELDS).is_ok());
        // The protocol deserializer rejects mixing forms; the field check only
        // validates the nested key object itself.
    }

    #[test]
    fn nested_key_objects_must_have_exactly_one_shape() {
        for bad_key in [
            serde_json::json!({}),
            serde_json::json!({"schema": "s"}),
            serde_json::json!({"components": 1}),
            serde_json::json!({"key": "k", "schema": "s", "components": 1}),
            serde_json::json!({"key": "k", "extra": 1}),
            serde_json::json!({"schema": "s", "components": 1, "extra": 1}),
            serde_json::json!({"key": "k", "schema": "s"}),
        ] {
            let body = serde_json::json!({"namespace": "ns", "key": bad_key});
            assert!(
                check_allowed_fields(object(&body), GET_FIELDS).is_err(),
                "key object should be rejected: {body}"
            );
        }
        for good_key in [
            serde_json::json!({"key": "k"}),
            serde_json::json!({"schema": "s", "components": {"a": 1}}),
            serde_json::json!({"components": {"a": 1}, "schema": "s"}),
        ] {
            let body = serde_json::json!({"namespace": "ns", "key": good_key});
            assert!(
                check_allowed_fields(object(&body), GET_FIELDS).is_ok(),
                "key object should be accepted: {body}"
            );
        }
        // A string key is validated by the protocol deserializer instead.
        let raw_string = serde_json::json!({"namespace": "ns", "key": "k"});
        assert!(check_allowed_fields(object(&raw_string), GET_FIELDS).is_ok());
    }

    #[test]
    fn provenance_rejects_unknown_fields() {
        let valid = serde_json::json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "value": "eA==",
            "ttl_ms": 1000,
            "provenance": {
                "source": "s",
                "producer": "p",
                "uri": "https://example.test",
                "retrieved_at_ms": 5,
                "trust": "internal",
                "sensitivity": "public"
            }
        });
        assert!(check_allowed_fields(object(&valid), SET_FIELDS).is_ok());

        let invalid = serde_json::json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "value": "eA==",
            "ttl_ms": 1000,
            "provenance": {"source": "s", "bogus": true}
        });
        let message = check_allowed_fields(object(&invalid), SET_FIELDS)
            .unwrap_err()
            .envelope
            .message()
            .to_string();
        assert!(message.contains("provenance.bogus"));
    }

    #[test]
    fn extract_key_spec_enforces_128kib_compact_and_64kib_jcs_as_413() {
        let mut small = serde_json::json!({"key": {"schema": "s", "components": {"q": "hi"}}})
            .as_object()
            .unwrap()
            .clone();
        assert!(extract_key_spec(&mut small).is_ok());

        // >64 KiB JCS but <=128 KiB compact JSON -> 413 TooLarge (not 400).
        let mut jcs_oversize = serde_json::json!({
            "key": {"schema": "s", "components": {"blob": "x".repeat(70_000)}}
        })
        .as_object()
        .unwrap()
        .clone();
        let error = extract_key_spec(&mut jcs_oversize).unwrap_err();
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(error.envelope.code(), "too_large");

        // >128 KiB compact JSON -> rejected before JCS with 413 TooLarge.
        let mut compact_oversize = serde_json::json!({
            "key": {"schema": "s", "components": {"blob": "x".repeat(140_000)}}
        })
        .as_object()
        .unwrap()
        .clone();
        let error = extract_key_spec(&mut compact_oversize).unwrap_err();
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(error.envelope.code(), "too_large");
    }

    struct SlowSaveDisk {
        rows: std::sync::Mutex<std::collections::BTreeMap<String, agentcache_core::StoredEntry>>,
        entered_tx: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl SlowSaveDisk {
        fn key(namespace: &str, disk_id: &str) -> String {
            format!("{namespace}\u{0}{disk_id}")
        }
    }

    impl agentcache_core::DiskStore for SlowSaveDisk {
        fn load(
            &self,
            namespace: &str,
            disk_id: &str,
        ) -> Result<Option<agentcache_core::StoredEntry>, CacheError> {
            let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            let found = rows.get(&Self::key(namespace, disk_id));
            Ok(found.map(|s| agentcache_core::StoredEntry {
                disk_id: s.disk_id.clone(),
                namespace: s.namespace.clone(),
                key_hash: s.key_hash.clone(),
                entry: s.entry.clone(),
            }))
        }

        fn save(&self, stored: &agentcache_core::StoredEntry) -> Result<(), CacheError> {
            if stored.entry.value.starts_with(b"BLOCK_ME") {
                let _ = self
                    .entered_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(());
                let (lock, cvar) = &*self.gate;
                let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*released {
                    released = cvar.wait(released).unwrap_or_else(|e| e.into_inner());
                }
            }
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            rows.insert(
                Self::key(&stored.namespace, &stored.disk_id),
                agentcache_core::StoredEntry {
                    disk_id: stored.disk_id.clone(),
                    namespace: stored.namespace.clone(),
                    key_hash: stored.key_hash.clone(),
                    entry: stored.entry.clone(),
                },
            );
            Ok(())
        }

        fn delete(&self, namespace: &str, disk_id: &str) -> Result<bool, CacheError> {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            Ok(rows.remove(&Self::key(namespace, disk_id)).is_some())
        }

        fn load_generations(&self) -> Result<Vec<agentcache_core::GenerationRecord>, CacheError> {
            Ok(Vec::new())
        }

        fn save_generation(
            &self,
            _record: &agentcache_core::GenerationRecord,
        ) -> Result<(), CacheError> {
            Ok(())
        }

        fn delete_subjects(
            &self,
            _namespace: &str,
            _subjects: &[String],
        ) -> Result<u64, CacheError> {
            Ok(0)
        }

        fn delete_namespace(&self, _namespace: &str) -> Result<u64, CacheError> {
            Ok(0)
        }

        fn prune_expired(&self, _now_ms: u64) -> Result<u64, CacheError> {
            Ok(0)
        }

        fn flush(&self) -> Result<(), CacheError> {
            Ok(())
        }

        fn stats(&self) -> Result<agentcache_core::DiskStats, CacheError> {
            Ok(agentcache_core::DiskStats::default())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn blocking_cache_set_does_not_starve_health_or_hold_leases_mutex() {
        use agentcache_client::{
            CacheClient, ClientConfig, LeaseAcquireRequest, LeaseReleaseRequest,
        };
        use agentcache_core::{DiskStore, HybridCache, Policy, SystemClock};
        use std::future::IntoFuture;

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let disk: Arc<dyn DiskStore> = Arc::new(SlowSaveDisk {
            rows: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            entered_tx: std::sync::Mutex::new(entered_tx),
            gate: Arc::clone(&gate),
        });
        let cache = Arc::new(
            HybridCache::open(disk, Policy::default(), Arc::new(SystemClock)).expect("open cache"),
        );
        let admin = Principal::from_config(&crate::config::ConfiguredPrincipal {
            name: "admin".to_string(),
            token: "admin-tok".to_string(),
            namespaces: vec!["*".to_string()],
            admin: true,
        });
        let (keep_tx, keep_rx) = tokio::sync::oneshot::channel::<()>();
        let state = Arc::new(AppState::new(
            cache,
            vec![admin],
            keep_tx,
            body_limit_bytes(16 * 1024 * 1024),
        ));
        let router = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://127.0.0.1:{}", addr.port());
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).into_future().await.ok();
        });
        let _keep_rx_alive = keep_rx;

        let make_client = || {
            CacheClient::new(
                ClientConfig::new(url.clone(), "admin-tok").with_timeout(Duration::from_secs(5)),
            )
            .unwrap()
        };
        let c1 = make_client();
        let acq1 = c1
            .lease_acquire(&LeaseAcquireRequest::new("ns", KeySpec::raw("slow-key")))
            .unwrap();
        let lease_id_1 = acq1.lease_id.expect("lease 1 id");
        let acq2 = c1
            .lease_acquire(&LeaseAcquireRequest::new("ns", KeySpec::raw("other-key")))
            .unwrap();
        let lease_id_2 = acq2.lease_id.expect("lease 2 id");

        // Start a lease-backed set whose disk.save blocks on our gate.
        let slow_url = url.clone();
        let slow_lease = lease_id_1.clone();
        let slow_handle = tokio::task::spawn_blocking(move || {
            let client = CacheClient::new(
                ClientConfig::new(slow_url, "admin-tok").with_timeout(Duration::from_secs(10)),
            )
            .unwrap();
            client.set(
                &SetRequestWire::new("ns", KeySpec::raw("slow-key"), b"BLOCK_ME value", 60_000)
                    .with_lease_id(slow_lease),
            )
        });

        // Wait until save() is actually inside the blocking disk write.
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("slow disk save entered within 5s");
        })
        .await
        .unwrap();

        // While disk.save is blocked:
        // 1. /health on fresh connections must respond quickly (tokio workers free).
        for _ in 0..3 {
            let health_url = url.clone();
            let elapsed = tokio::task::spawn_blocking(move || {
                let client = CacheClient::new(
                    ClientConfig::new(health_url, "admin-tok").with_timeout(Duration::from_secs(2)),
                )
                .unwrap();
                let start = std::time::Instant::now();
                let health = client.health().expect("health succeeds during slow set");
                assert_eq!(health.status, "ok");
                start.elapsed()
            })
            .await
            .unwrap();
            assert!(
                elapsed < Duration::from_millis(500),
                "/health took {elapsed:?} while disk save was blocked"
            );
        }

        // 2. Lease operations on other keys must not wait for cache.set.
        let release_url = url.clone();
        let release_id = lease_id_2.clone();
        let (released, release_elapsed) = tokio::task::spawn_blocking(move || {
            let client = CacheClient::new(
                ClientConfig::new(release_url, "admin-tok").with_timeout(Duration::from_secs(2)),
            )
            .unwrap();
            let start = std::time::Instant::now();
            let result = client
                .lease_release(&LeaseReleaseRequest::new(release_id))
                .expect("lease release succeeds during slow set");
            (result.released, start.elapsed())
        })
        .await
        .unwrap();
        assert!(released);
        assert!(
            release_elapsed < Duration::from_millis(500),
            "lease release waited {release_elapsed:?} for slow cache.set"
        );

        // Release the disk write and verify the lease-backed set completes once.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        let stored = slow_handle.await.unwrap().expect("slow set completes");
        assert!(stored.stored);

        let got = c1
            .get(&GetRequestWire::new("ns", KeySpec::raw("slow-key")))
            .unwrap();
        assert_eq!(
            got.entry.unwrap().decode_value().unwrap(),
            b"BLOCK_ME value"
        );
        let reuse = c1
            .set(
                &SetRequestWire::new("ns", KeySpec::raw("slow-key"), b"second", 60_000)
                    .with_lease_id(lease_id_1),
            )
            .unwrap_err();
        assert_eq!(reuse.status, Some(409));
        assert_eq!(reuse.code, "lease_invalid");

        server_task.abort();
    }

    #[test]
    fn error_envelopes_map_cache_errors_to_status_codes() {
        let cases = [
            (CacheError::InvalidInput("x".into()), 400, "invalid_input"),
            (
                CacheError::PolicyViolation("x".into()),
                422,
                "policy_violation",
            ),
            (CacheError::TooLarge("x".into()), 413, "too_large"),
            (CacheError::QuotaExceeded("x".into()), 507, "quota_exceeded"),
            (CacheError::Storage("x".into()), 500, "storage_error"),
            (CacheError::Internal("x".into()), 500, "internal"),
            (CacheError::LeaseInvalid("x".into()), 409, "lease_invalid"),
        ];
        for (error, status, code) in cases {
            let api_error = ApiError::from(error);
            assert_eq!(api_error.status.as_u16(), status);
            assert_eq!(api_error.envelope.code(), code);
        }
    }
}
