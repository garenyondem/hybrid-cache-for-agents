# agentcache-protocol

Shared wire protocol for AgentCache v0.1. The daemon, Rust client, MCP server,
CLI, and tests use this crate for discovery, errors, and JSON DTOs.

## Constants

`PROTOCOL_VERSION` is `1`. `SERVER_NAME` is `agentcache`. `SERVER_VERSION` is
`0.1.0`. `DEFAULT_CONTENT_TYPE` is `application/octet-stream`.

Other constants: `DEFAULT_AGENTCACHE_HOME_DIR`, `DAEMON_INFO_FILE_NAME`,
`DEFAULT_LEASE_MS` (30000), `MAX_LEASE_MS` (300000), `MIN_RETRY_AFTER_MS` (25),
`MAX_RETRY_AFTER_MS` (100), `MAX_LEASES` (10000), `REQUEST_BODY_OVERHEAD_BYTES`,
`MAX_REQUEST_BODY_BYTES`, `ENV_HOME`, `ENV_URL`, `ENV_TOKEN`.

API path constants: `API_PATH_HEALTH`, `API_PATH_GET`, `API_PATH_SET`,
`API_PATH_DELETE`, `API_PATH_INVALIDATE`, `API_PATH_ERASE`, `API_PATH_PRUNE`,
`API_PATH_STATS`, `API_PATH_LEASE_ACQUIRE`, `API_PATH_LEASE_RELEASE`,
`API_PATH_ADMIN_SHUTDOWN`.

`max_request_body_bytes(max_entry_bytes)` returns `ceil(max_entry_bytes * 4 / 3) + 1 MiB`,
capped at 64 MiB (base64 expansion plus JSON envelope and metadata).

## Discovery

`DaemonInfo` maps to `<home>/daemon.json` with `snake_case` fields: `version`,
`url`, `port`, `pid`, `token`, `started_at_ms`, and `cache_dir`. Its `Debug`
output redacts `token` (`Some("<redacted>")` or `None`).

- `default_home()` uses `AGENTCACHE_HOME`. Otherwise it uses `USERPROFILE` on
  Windows (fallback `HOME`) or `HOME` on other platforms (fallback
  `USERPROFILE`), plus `.agentcache`.
- `daemon_info_path(home)` returns `<home>/daemon.json`.
- `read_daemon_info(home)` returns `io::ErrorKind::NotFound` for a missing file
  and `io::ErrorKind::InvalidData` for corrupt JSON.
- `write_daemon_info_atomic(home, &info)` writes a temporary file and renames
  it. On Unix it creates the file with mode `0600`.
- `remove_daemon_info(home)` removes the file. A missing file is not an error.
- `unix_time_ms()` returns the current Unix time in milliseconds.

## Errors

`ErrorEnvelope { error: ApiErrorBody { code, message } }` is the JSON body for
every non-2xx response. `ErrorCode` holds the wire code strings.

| Error | HTTP status | Wire code |
|---|---|---|
| `CacheError::InvalidInput` | 400 | `invalid_input` |
| `CacheError::Unauthorized` | 401 | `unauthorized` |
| `CacheError::Forbidden` | 403 | `forbidden` |
| `CacheError::NotFound` | 404 | `not_found` |
| `CacheError::LeaseInvalid` | 409 | `lease_invalid` |
| `CacheError::TooLarge` | 413 | `too_large` |
| `CacheError::PolicyViolation` | 422 | `policy_violation` |
| `rate_limited` (daemon lease cap) | 429 | `rate_limited` |
| `CacheError::Storage` | 500 | `storage_error` |
| `CacheError::Internal` | 500 | `internal` |
| `CacheError::QuotaExceeded` | 507 | `quota_exceeded` |

Helpers: `status_for_error(&CacheError)`, `status_for_code(code)`,
`fallback_code_for_status(status)`, and `ErrorEnvelope::from_cache_error`.
`ErrorEnvelope` also has constructors for each code.

## Wire DTOs

Requests: `GetRequestWire`, `SetRequestWire`, `DeleteRequestWire`,
`InvalidateRequestWire`, `EraseRequestWire`, `LeaseAcquireRequest`,
`LeaseReleaseRequest`.

Responses: `GetResponse`, `SetResponse`, `DeleteResponse`,
`InvalidateResponse`, `EraseResponse`, `PruneResponse`, `LeaseAcquireResponse`,
`LeaseReleaseResponse`, `StatsResponse`, `ServerStats`, `HealthResponse`,
`ShutdownResponse`.

Entry types: `EntryWire`, `EntryMetaWire`. Values use standard base64 with
padding. Use `encode_base64`, `decode_base64`, `EntryWire::decode_value`,
`EntryWire::to_entry`, and `EntryWire::to_meta`.

Lease types: `LeaseStatus`, `LeaseAcquireResponse`, and the
`GenerationsSnapshot` alias for `agentcache_core::GenerationSnapshot`.
`LeaseAcquireResponse::hit`, `acquired`, `wait`, and `from_get_result` build
the three response shapes. `LeaseAcquireRequest::resolved_lease_ms` checks
`1..=300000` and defaults to 30000.

Stats: `StatsResponse { core, disk, server }`. `ServerStats` holds `requests`,
`errors`, `unauthorized`, `forbidden`, `rate_limited`, `leases_acquired`,
`lease_waits`, `lease_releases`, and `active_leases`.

Conversions: `From<&core::Entry>` for `EntryWire`, `TryFrom<EntryWire>` for
`Entry`, `From<&core::EntryMeta>` for `EntryMetaWire`, `GetResponse::from_result`,
`SetResponse::from_result`, `From<&GetResult>` and similar conversions for
other results, and `to_core_request()` on request DTOs.

`validate_erase_selector` and `EraseRequestWire::selector` enforce exactly one
erase selector (`all: true` or a non-empty `subjects` list).

## Key wire format

Keyed requests serialize the key as a nested `key` object:

```json
{ "namespace": "app", "key": { "key": "greeting" }, "allow_stale": false }
{ "namespace": "app", "key": { "schema": "prompt:v1", "components": { "q": "hi" } } }
```

For compatibility with the Python and TypeScript clients, keyed request
deserialization also accepts flattened input:

```json
{ "namespace": "app", "key": "greeting" }
{ "namespace": "app", "schema": "prompt:v1", "components": { "q": "hi" } }
```

Serialization always writes the nested form. Payloads that supply both forms
or neither form are rejected.

## Example

```rust
use agentcache_protocol::{
    status_for_error, ErrorEnvelope, HealthResponse, KeySpec, SetRequestWire,
};

let request = SetRequestWire::new("app", KeySpec::raw("greeting"), b"hello", 60_000)
    .with_content_type("text/plain")
    .with_tags(vec!["ui".to_string()]);
let json = serde_json::to_value(&request).unwrap();
assert_eq!(json["key"], serde_json::json!({"key": "greeting"}));
assert_eq!(json["value"], "aGVsbG8=");

let health = HealthResponse::ok();
assert_eq!(health.protocol, 1);

let error = ErrorEnvelope::policy_violation("restricted entries need encryption");
assert_eq!(status_for_error(&agentcache_core::CacheError::PolicyViolation("x".into())), 422);
assert_eq!(error.status(), 422);
```

## Notes for the daemon

1. Deserialize keyed requests with the wire DTOs. They accept nested and
   flattened keys.
2. Map `CacheError` with `ErrorEnvelope::from_cache_error` and
   `status_for_error`.
3. Capture lease generations with
   `cache.generation_tracker().namespace_snapshot(namespace)` and pass the
   result to `LeaseAcquireResponse::acquired`.
4. Use `HealthResponse::ok()` for `/health` and `PruneResponse::from(&result)`
   for `/v1/prune`.
