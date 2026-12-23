# AgentCache v0.1 Local HTTP Protocol

Protocol version `1`, server `0.1.0`. HTTP, discovery, config, and stats reference. Contract: [v0.1-spec.md](v0.1-spec.md) §5.

## 1. Transport and conventions

- Binds `http://127.0.0.1:<port>` only (no TLS); padded base64 values. Bodies JSON objects (empty/`{}` ok on prune/shutdown); unknown fields 400 (after scope on keyed endpoints, section 3).
- JSON parsed ignoring `Content-Type`; `parse_json_strict` rejects duplicate keys at any depth and non-object/deep nesting (400). Parsed once into `Map`, fields moved out.
- Per-endpoint body limits (`DefaultBodyLimit`, after bearer auth):

| Endpoints | Body limit | Over limit |
| --- | --- | --- |
| `/v1/set` | `ceil(max_entry_bytes*4/3)+1 MiB` (`max_request_body_bytes`), max 64 MiB (default `23,418,198` B). | 413 `too_large` |
| Key-only: `/v1/get`, `/v1/delete`, `/v1/lease/acquire` | 1 MiB (1,048,576 B) | 413 `too_large` |
| Small: `/v1/invalidate`, `/v1/erase`, `/v1/lease/release`, `/v1/prune`, `/v1/admin/shutdown` | 128 KiB (131,072 B) | 413 `too_large` |

`GET /v1/stats` has no body extractor. Over-limit message `request body exceeds the <limit> byte limit` (truncated 400). 401 drains unbuffered (`max(set limit, 32 MiB)` cap, 5 s); incomplete drain adds `Connection: close`.

- Unknown non-`/v1` paths -> 404 `not_found` (no auth); unknown `/v1/*` -> auth then 404. Wrong method on `/v1/*` -> 401 unauthenticated, else router 405 (empty body).
- Cache calls run in `spawn_blocking`. `/health` is lock-free (§7.1); bounded shutdown after signal (§7.11).

## 2. Home directory and discovery

Home: `--home`/`home` > non-empty `AGENTCACHE_HOME` > `~/.agentcache`. Files: `daemon.lock` (`try_lock`), `daemon.json`, `daemon-mode.json` (kept), `cache/` (`cache.lock`). Lock files kept; Unix `<home>` `0700` best-effort.

### 2.1 `daemon.json`

Atomic write after bind (after `daemon-mode.json`) via `0600` Unix temp + `sync_all` + rename (5 tries):

```json
{
  "version": 1,
  "url": "http://127.0.0.1:41234",
  "port": 41234,
  "pid": 12345,
  "token": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "started_at_ms": 1798000000000,
  "cache_dir": "C:\\Users\\you\\.agentcache\\cache"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `version` | integer | Protocol `1` (defaults to `1` when omitted on read). |
| `url` | string | Base URL `http://127.0.0.1:<port>`. |
| `port` | integer | Bound TCP port. |
| `pid` | integer | Daemon PID. |
| `token` | string, optional | Generated admin token only without `--config`; omitted in config mode. |
| `started_at_ms` | integer | Start Unix time (ms). |
| `cache_dir` | string | Absolute cache directory. |

- Removed on graceful shutdown only if equal to own `DaemonInfo`. Lock files and `daemon-mode.json` kept.
- `Debug` shows `token: Some("<redacted>")`/`None` (JSON keeps token). Unknown fields ignored on read. Written after bind; absent on failed start.

### 2.2 `daemon-mode.json`

Atomic write each start before `daemon.json`, **kept after shutdown**, read by MCP auto-start (no secrets):

```json
{"version":1,"config_path":null,"encryption_enabled":false}
```

- `version` `1` (MCP ignores); `config_path` absolute `--config` or `null` (default `None`); `encryption_enabled` bool (key ring present, default `false`). Bad JSON fails auto-start pre-spawn.
- Via `0600` temp + `sync_all` + rename. Overwritten each start; never removed by shutdown/`stop`; reused by MCP (§10, [security.md](security.md) §11).

### 2.3 Client discovery and token pairing

Applies to Python, TS, Rust `discover`, and CLI (MCP in §10):

- Precedence: URL `base_url`/`baseUrl`/`--url` > `AGENTCACHE_URL` > `daemon.json`; token `token`/`--token` > `AGENTCACHE_TOKEN` > `daemon.json`.
- **Token pairing (all four):** borrow `daemon.json` `token` only if its `url` matches base URL (`/` trimmed). Explicit/`AGENTCACHE_URL` URL lacking both explicit/env and matching file token -> local `invalid_input` pre-network (Python/TS `status=0`, Rust `status=None`, CLI exit 1).
- Home `daemon.json` without `token`: Python/TS omit `Authorization` (401); Rust/CLI fail locally `invalid_input`.
- **Loopback HTTP only (all four, incl. file URLs):** only `http://127.0.0.1`, `localhost`, `[::1]` (port `1..=65535`, default 80). Reject other schemes/hosts, userinfo, non-root path, query, fragment locally `invalid_input`.
- **No credential redirects:** Python `http.client` and Rust TCP never follow redirects; TS uses `redirect: "manual"`. Redirect targets are never fetched.
- **Restart recovery:** Python re-reads `daemon.json` once (retries once if URL/token changed) on `connection_error` (discovery URL) or 401 (discovery token); URL changes only for discovery URLs.
  TS needs discovery URL for both. Explicit URLs never switch; re-read URLs loopback-checked. Rust client and CLI never re-read on failure.
- **Redaction/local errors:** Python/TS use `[redacted]` and `status=0` on non-HTTP `AgentCacheError`; Rust `<redacted>` and `status=None`.
  Local Python/TS `invalid_input` (`status=0`) on bad key/`ttl_ms`, missing `components` (`null` ok), empty `invalidate`, `NaN`/`Infinity`. Rust `invalidate([])` gets 400.
- **Transport:** Rust reuses idle `TcpStream` (`1xx` skipped, stale retry, 64 MiB cap, 30 s timeout). Python locked `HTTPConnection` (`timeout` s). TS `fetch` (`timeoutMs` default 30,000). SDKs never auto-start.

## 3. Authentication and authorization

- `GET /health` is open. All `/v1/*` (incl. unknown paths) need `Authorization: Bearer <token>` (case-insensitive scheme, non-empty token without internal whitespace/control chars).
- Bad/missing token -> **401 `unauthorized`** with `WWW-Authenticate: Bearer` after §1 drain. Never reflected.
- **Generated mode:** `local-admin`, scopes `["*"]`, `admin: true`, random 64-hex token in `daemon.json`. **Config mode:** config `principals` only; omitted/empty -> zero principals (all `/v1/*` 401).
- Runtime `Principal` stores SHA-256 digest only; `find_principal` compares digests for all principals in constant time with no early exit (`Debug` redacts).
- Scopes: `"*"`, exact namespace, or `<prefix>/*` (`<prefix>/...`, not bare `<prefix>`). `admin: true` bypasses scope checks (not namespace syntax).

Keyed endpoints (`get`, `set`, `delete`, `invalidate`, `lease/acquire`) check in order:

1. Bearer auth (401) -> body limit (413 over §1 limit) -> `parse_json_strict` (bad JSON/duplicate keys/non-object -> 400).
2. `namespace` string passing `validate_namespace` -> else 400 `invalid_input` (even if out of scope).
3. `namespace_allowed` **before** unknown-field, key-shape, compact-size, JCS, `ttl_ms`/`lease_ms`, or base64 checks:
   - Out-of-scope `get` -> 200 `{"state":"miss"}` (even with bad key), no core call (`core.gets`/`misses` unchanged).
   - Out-of-scope `set`/`delete`/`invalidate`/`lease/acquire` -> 403 `forbidden` without JCS/base64 (`forbidden` and `errors` + 1).

Admin endpoints need `admin: true` (else 403): `prune`/`stats`/`admin/shutdown` check `admin` pre-body; `erase` after JSON parse before `namespace`. `lease/release` needs auth only.

## 4. Errors

Envelope `{"error":{"code":"...","message":"..."}}` on daemon errors (router 405 has empty body):

```json
{"error":{"code":"rate_limited","message":"too many active load leases"}}
```

| HTTP | Code | Typical trigger |
| ---: | --- | --- |
| 400 | `invalid_input` | Bad JSON, dup keys any depth, non-object, unknown/missing field, key/namespace/tag/subject/provenance/TTL/lease_ms bounds, erase selector, empty `tags`, bad base64, truncated body |
| 401 | `unauthorized` | Missing, malformed, or unknown bearer token |
| 403 | `forbidden` | Out-of-scope write/delete/invalidate/lease acquire, or non-admin on admin endpoint |
| 404 | `not_found` | Unknown non-`/v1` path (no auth), or unknown `/v1` path (after auth) |
| 409 | `lease_invalid` | Lease missing/consumed/released/purged/replaced, wrong `lease_id`, other owner, or generation mismatch (expiry alone not fatal while unreplaced) |
| 413 | `too_large` | Body over endpoint limit, value > `max_entry_bytes`, compact `components` > 128 KiB pre-JCS, or JCS > 64 KiB |
| 422 | `policy_violation` | `restricted` + `disk` persistence without encryption, or memory-only `set` failing L1 fit |
| 429 | `rate_limited` | New lease creation when 10,000 active unexpired leases exist (`MAX_LEASES`) |
| 507 | `quota_exceeded` | Entry alone exceeds global/namespace quota (`max_bytes`/`max_entries`) even after eviction (`QuotaExceeded`) |
| 500 | `storage_error` | SQLite/blob I/O, `save_generation`, lock/flush, `delete` identity mismatch, bad `meta_json` on prune |
| 500 | `internal` | OS RNG failure, generation overflow, `spawn_blocking` join/panic, `CacheError::Internal` |

Codes match [v0.1-spec.md](v0.1-spec.md) §5 and `ErrorCode`. Both 500 codes share HTTP 500 - branch on `code`.

**Startup `policy_violation` is non-HTTP:** keyless `open` of `encryption_mode="enabled"` DB fails pre-`recover()`/writes. `serve` exits non-zero (`policy_violation` stderr, no tokens) pre-bind/metadata. Clients get connection/MCP failure, never HTTP 422.

Non-envelope fallback (`fallback_code_for_status`, Python mirrors): 400 `invalid_input`, 401 `unauthorized`, 403 `forbidden`, 404 `not_found`, 409 `lease_invalid`, 413 `too_large`, 422 `policy_violation`, 429 `rate_limited`, 3xx `invalid_response`, 5xx `internal`. TS: 422 `invalid_input`, 507 `quota_exceeded`, other non-3xx `http_error`.

## 5. Common input rules

### 5.1 Namespace

1..=128 UTF-8 bytes; starts ASCII alphanumeric; charset `A-Z a-z 0-9 . _ : / -`; no `..`, trailing `/`, or `*`. Scopes (`*`, exact, `prefix/*` with valid prefix) are for config principals and `namespace_quotas` only.

### 5.2 Key wire shape

- Canonical serialization uses nested `key`; string `key` and top-level `schema`/`components` also accepted. Valid fragments shown as array (send fields of one object):

```json
[
  { "key": { "key": "greeting" } },
  { "key": { "schema": "qa.v1", "components": { "q": "hi", "n": 2 } } },
  { "key": "greeting" },
  { "schema": "qa.v1", "components": { "q": "hi", "n": 2 } }
]
```

Rules:

- One form only: raw `key` or `schema`+`components` (both/missing 400). Nested `key` has only its form fields.
- Raw key 1..=1024 UTF-8 bytes; `schema` 1..=128 bytes of `A-Z a-z 0-9 . _ : / -` (else 400).
- `components`: any JSON value incl. `null` (missing 400). `NaN`/`Infinity` 400. Dup keys any depth -> 400 (pre-JCS serde).
- Size limits (after scope, §3):
  1. Pre-JCS (HTTP): compact `components` via `to_writer` to 128 KiB-capped writer -> over 128 KiB **413 `too_large`** before JCS.
  2. JCS: `validate()`/`resolve()` compute JCS once/call; > 64 KiB -> `TooLarge` -> **413 `too_large`** (not 400). Key bounds -> 400.
- Property order is irrelevant (`{"a":1,"b":2}` equals `{"b":2,"a":1}`).

### 5.3 Tags, subjects, content type, provenance, persistence

| Input | Rules |
| --- | --- |
| `tags` | Array of up to `max_tags` (32) strings before dedup. Each 1..=128 bytes of `A-Z a-z 0-9 . _ : / -`. Dedup preserves first occurrence. |
| `subjects` | Array of up to `max_subjects` (32) strings before dedup. Each 1..=128 UTF-8 bytes, no control chars. Dedup preserves first occurrence. |
| `content_type` | 1..=256 UTF-8 bytes, no control chars. Default `application/octet-stream`. |
| `provenance` | Optional: `source` <=256 B, `producer` <=128 B, `uri` <=512 B, `retrieved_at_ms` u64, `trust` (`trusted`/`internal`/`external`/`untrusted`, default `untrusted`), `sensitivity` (`public`/`internal`/`confidential`/`restricted`, default `internal`). Unknown fields 400. |
| `persistence` | `auto` (default), `memory`, or `disk` (`memory_only` alias accepted for `memory`). |

Persistence resolution:

| Requested | Sensitivity | Encryption disabled | Encryption enabled |
| --- | --- | --- | --- |
| `memory` | any | memory only (`persisted: false`) | memory only (`persisted: false`) |
| `auto` | non-restricted | disk | disk |
| `auto` | `restricted` | memory only (`persisted: false`) | disk |
| `disk` | non-restricted | disk | disk |
| `disk` | `restricted` | 422 `policy_violation` | disk |

Memory-only rules (`memory`, or `auto` with `restricted` and no encryption):

- **Must fit L1** (`max_memory_bytes > 0`, value `<= max_memory_bytes`) else **422 `policy_violation`** pre-lock/L1/disk (`sets` unchanged); never dropped by admission.
- **Deletes older disk row first:** `disk.delete` under `mutation_lock` (error -> **500 `storage_error`**, fail closed, L1 unchanged); never `disk.save`. Returns `persisted: false` (L1-only until eviction/expiry/invalidation/restart).
- Disk entries over `max_memory_bytes` (or L1 off) persist on disk (`persisted: true`) and read from L2; not in L1.

## 6. Wire objects

### 6.1 `EntryWire`

Returned by `get` hits and `lease/acquire` hits.

```json
{
  "value": "aGVsbG8=",
  "content_type": "text/plain; charset=utf-8",
  "size_bytes": 5,
  "created_at_ms": 1798000000000,
  "fresh_until_ms": 1798000060000,
  "stale_until_ms": 1798000090000,
  "version": "8f14e45fceea167a5a36dedd4bea2543",
  "checksum": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
  "tags": ["greeting"],
  "subjects": ["user:42"],
  "provenance": {
    "source": "app",
    "producer": "agent-1",
    "trust": "internal",
    "sensitivity": "internal"
  },
  "persisted": true
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `value` | string | Standard base64 (with padding) of plaintext value bytes. |
| `content_type` | string | Media type. |
| `size_bytes` | integer | Plaintext value length in bytes. |
| `created_at_ms` | integer | Write time in Unix milliseconds. |
| `fresh_until_ms` | integer | Exclusive end of freshness. |
| `stale_until_ms` | integer or null | Exclusive end of the stale window, or `null` when there is none. |
| `version` | string | 32 lowercase hex characters; regenerated on every write. |
| `checksum` | string | 64 lowercase hex characters: SHA-256 of the plaintext value. |
| `tags` | array of string | Deduplicated tags. |
| `subjects` | array of string | Deduplicated subjects. |
| `provenance` | object | Provenance fields; `null`-valued optional fields are omitted. |
| `persisted` | boolean | True when this write persisted to disk; false for memory-only. Stored metadata flag (later L2 eviction does not change it on L1 copies). |

### 6.2 `EntryMetaWire`

`EntryMetaWire` is identical to `EntryWire` without `value`. It is returned in `entry` of `set` responses. `stale_until_ms` is `null` when no stale window exists.

### 6.3 `GenerationSnapshot`

```json
{
  "namespace_generation": 0,
  "tag_generations": { "greeting": 1 },
  "subject_generations": { "user:7": 1 }
}
```

All three fields are present. Missing counters are 0. Tag and subject maps are sorted by name in JSON output.

## 7. Endpoints

Shared limits/scope/JSON rules: §1, §3. Cache calls in `spawn_blocking`.

| Method and path | Auth | Admin | Body |
| --- | --- | --- | --- |
| `GET /health` | none | no | none |
| `POST /v1/get` | bearer | no | `GetRequestWire` |
| `POST /v1/set` | bearer | no | `SetRequestWire` |
| `POST /v1/delete` | bearer | no | `DeleteRequestWire` |
| `POST /v1/invalidate` | bearer | no | `InvalidateRequestWire` |
| `POST /v1/erase` | bearer | yes | `EraseRequestWire` |
| `POST /v1/prune` | bearer | yes | empty/`{}` |
| `GET /v1/stats` | bearer | yes | none |
| `POST /v1/lease/acquire` | bearer | no | `LeaseAcquireRequest` |
| `POST /v1/lease/release` | bearer | no | `LeaseReleaseRequest` |
| `POST /v1/admin/shutdown` | bearer | yes | empty/`{}` |

### 7.1 `GET /health`

Unauthenticated, lock-free liveness (returns `HealthResponse::ok()` with no locks or L1/SQLite access; stays up during slow disk; not in `server.requests`):

```json
{"status":"ok","name":"agentcache","version":"0.1.0","protocol":1}
```

Does not verify disk health or auth.

### 7.2 `POST /v1/get`

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | string | yes | Valid namespace. |
| `key` | key object/string/flattened | yes | Key spec (§5.2). |
| `allow_stale` | boolean | no, default `false` | Serve stale window. |

- Scope §3. Bad bounds 400; compact >128 KiB or JCS >64 KiB -> 413. Fresh always; stale with `allow_stale`. L1 miss (`mutation_lock`): disk `Err` -> `disk_errors`+1 `miss`; corrupt `Ok(None)` -> `miss`; mismatch -> `disk_errors`+1 and best-effort `disk.delete` `miss`. Promote serveable hit if admitted.

Hit:

```json
{
  "state": "fresh",
  "entry": {"value": "aGVsbG8=", "content_type": "text/plain; charset=utf-8", "size_bytes": 5, "created_at_ms": 1798000000000, "fresh_until_ms": 1798000060000, "stale_until_ms": null, "version": "8f14e45fceea167a5a36dedd4bea2543", "checksum": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824", "tags": [], "subjects": [], "provenance": {"trust": "untrusted", "sensitivity": "internal"}, "persisted": true}
}
```

Miss: `{"state":"miss"}`. Core `get` errors only on invalid namespace/key request.

### 7.3 `POST /v1/set`

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | string | yes | In scope. |
| `key` | key object/string/flattened | yes | Key spec. |
| `value` | string | yes | Padded base64 value. |
| `content_type` | string | no | Default `application/octet-stream`. |
| `ttl_ms` | integer | yes | `1..=max_ttl_ms`. |
| `stale_ms` | integer | no, default 0 | `0..=max_stale_ms`. |
| `tags` | array of string | no | `<= max_tags` pre-dedup. |
| `subjects` | array of string | no | `<= max_subjects` pre-dedup. |
| `provenance` | object | no | §5.3. |
| `persistence` | string | no, default `auto` | `auto`/`memory`/`disk` (`memory_only` alias). |
| `lease_id` | string | no | Lease id; omitted/`null` = plain set. |

Request example:

```json
{
  "namespace": "tenant:acme",
  "key": { "key": "greeting" },
  "value": "aGVsbG8=",
  "content_type": "text/plain; charset=utf-8",
  "ttl_ms": 60000,
  "stale_ms": 30000,
  "tags": ["greeting"],
  "subjects": ["user:42"],
  "provenance": {"source": "app", "trust": "internal", "sensitivity": "internal"},
  "persistence": "auto"
}
```

Response 200:

```json
{
  "stored": true,
  "persisted": true,
  "entry": {"content_type": "text/plain; charset=utf-8", "size_bytes": 5, "created_at_ms": 1798000000000, "fresh_until_ms": 1798000060000, "stale_until_ms": 1798000090000, "version": "8f14e45fceea167a5a36dedd4bea2543", "checksum": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824", "tags": ["greeting"], "subjects": ["user:42"], "provenance": {"source": "app", "trust": "internal", "sensitivity": "internal"}, "persisted": true}
}
```

- `stored` always `true` on success; `persisted` (`entry.persisted`) true iff written to disk.
- `version` fresh 32-hex/write; `checksum` recomputed. Memory-only rules §5.3; `lease_id` validation §8.3.
- Errors: §4 (413 body/value/compact/JCS, 422 policy/L1 fit, 409 `lease_id`, 507 quota; `storage_error` leaves L1 unchanged).

### 7.4 `POST /v1/delete`

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | string | yes | In scope. |
| `key` | key object/string/flattened | yes | Key spec. |
| `expected_version` | string | no | Version precondition (`null`/absent = none). |

Response 200: `{"deleted": true}` or `{"deleted": false}`. Runs under `mutation_lock` in `spawn_blocking`.

- `expected_version`: current L1 first (`l1.current_version`, fresh/stale window any `allow_stale`); L1 beats disk. Else disk `version` (not expiry-filtered). Mismatch -> `{"deleted": false}`.
- On match/absent: `disk.delete` then `l1.remove` (`deleted` if either removed). Disk check/delete error or identity mismatch -> **500 `storage_error`**, L1 unchanged.

### 7.5 `POST /v1/invalidate`

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | string | yes | In scope. |
| `tags` | array of string | yes | Non-empty; `<= max_tags` pre-dedup. |

Response 200:

```json
{"generations":{"greeting":2}}
```

- Scope needed (403 early); **empty `tags` -> 400 `invalid_input`**. Python/TS local `invalid_input` (`status=0`); CLI exit 2 (0 tags); MCP tool error; Rust client gets server 400. Core `invalidate_tags([])` counts `invalidates` and returns `{}`.
- Under `barrier` + `mutation_lock` (`spawn_blocking`): persist `save_generation` before memory per tag (`state` released across write). Invalid L1 purged; rows kept; `tags_invalidated` per bump.
- Disk failure -> **500 `storage_error`** (`disk_errors` + 1): bumps already done stay on disk/memory, failing tag unchanged in memory, `invalidates` unchanged, invalid L1 purged if any bumped.

### 7.6 `POST /v1/erase`

Admin (body JSON, `admin`, then `namespace`: non-admin bad/oversized JSON gets 400/413 before 403). `all`/`subjects` `null` = absent.

One selector (`max_subjects` pre-dedup): `all: true` without non-null `subjects`, or non-empty `subjects` with `all` absent/false/`null`; else 400.

Response 200: `{"erased_entries": 3}` (**disk rows only**; `core.entries_erased` adds same only on full success; L1/quarantine removals excluded).

- Subject erase: `bump_subject` each (persist then memory, `subjects_erased` per bump), purge invalid L1, `disk.delete_subjects` (rows, blobs, quarantine purge).
- Namespace erase: `bump_namespace` (`ns`, `"*"`), `l1.purge_namespace` (all ns L1), then `disk.delete_namespace` (rows, blobs, namespace quarantine purge).
- Failure -> **500 `storage_error`**: completed bumps/L1 purges stay effective. `subject_erasures`/`namespace_erasures`/`entries_erased` only on full success.

### 7.7 `POST /v1/prune`

Admin (403 pre-body); 128 KiB empty/`{}`. `erased_entries` = L1 removed + disk rows past both windows. Under `mutation_lock` (no `barrier`): L1 prune, then `disk.prune_expired(now)` exact `u64` filter (no blind `DELETE`). Disk error -> 500 after L1 prune stays.

### 7.8 `GET /v1/stats`

Admin required (403 otherwise, checked first). Zero-state sample (request itself counted in `server.requests`):

```json
{
  "core": {
    "gets": 0, "fresh_hits": 0, "stale_hits": 0, "misses": 0,
    "l1_hits": 0, "disk_loads": 0, "sets": 0, "persisted_sets": 0,
    "memory_only_sets": 0, "deletes": 0, "invalidates": 0, "tags_invalidated": 0,
    "subject_erasures": 0, "subjects_erased": 0, "namespace_erasures": 0, "entries_erased": 0,
    "prunes": 0, "l1_pruned": 0, "l1_evictions": 0, "l1_entries": 0,
    "l1_bytes": 0, "disk_errors": 0, "load_attempts": 0, "load_coalesced": 0,
    "load_errors": 0 },
  "disk": {
    "engine": "sqlite", "sqlite_version": "3.55.0", "entries": 0, "bytes": 0,
    "blob_files": 0, "blob_bytes": 0, "reads": 0, "writes": 0,
    "deletes": 0, "evictions": 0, "corruptions": 0, "quarantined": 0,
    "encryption_enabled": false },
  "server": {
    "requests": 1, "errors": 0, "unauthorized": 0, "forbidden": 0,
    "rate_limited": 0, "leases_acquired": 0, "lease_waits": 0, "lease_releases": 0,
    "active_leases": 0 }
}
```

`core` (all cumulative counters except gauges `l1_entries`, `l1_bytes`):

| Field | Meaning |
| --- | --- |
| `gets` | Core `lookup_prepared` calls = `fresh_hits + stale_hits + misses` (no early HTTP scope misses). |
| `fresh_hits`, `stale_hits`, `misses` | Lookup outcomes (`misses` incl. disk `Err`, disallowed/expired/invalid). |
| `l1_hits`, `disk_loads` | L1-served lookups; matching-identity disk rows loaded. |
| `sets`, `persisted_sets`, `memory_only_sets` | Successful sets (disk vs memory). |
| `deletes` | Key `delete` with `deleted=true` (disk or L1 removed). |
| `invalidates`, `tags_invalidated` | Full-success invalidates; tag bumps (incl. partial). |
| `subject_erasures`, `subjects_erased` | Full-success subject erases (+ core empty no-op); subject bumps. |
| `namespace_erasures`, `entries_erased` | Full-success namespace erases; disk rows erased on success. |
| `prunes`, `l1_pruned` | Full-success prunes; L1 entries pruned (counted even on disk error). |
| `l1_evictions` | Cumulative L1 budget evictions (expired/invalid or LRU). |
| `l1_entries`, `l1_bytes` | L1 entry count and value bytes (gauges). |
| `disk_errors` | Failed disk ops (`Err`/gen write/mismatch; not quarantine). |
| `load_attempts`, `load_errors` | Loader runs after recheck miss; loader/key/`store` failures. |
| `load_coalesced` | Served from another flight's outcome without own loader. |

`disk`:

| Field | Meaning |
| --- | --- |
| `engine`, `sqlite_version` | `"sqlite"`; bundled version. |
| `entries`, `bytes` | Live rows; sum of `accounted_bytes` (no WAL/quarantine). |
| `blob_files`, `blob_bytes` | Distinct referenced blob names and bytes once per name. |
| `reads`, `writes` | `load` row hits; `save`/`save_generation` successes. |
| `deletes`, `evictions` | Rows deleted/erased/pruned; rows quota-evicted. |
| `corruptions` | Corrupt entries detected on `load`. |
| `quarantined` | Corrupt entries with `.json` written (`<= corruptions`). |
| `encryption_enabled` | Key ring configured. |

`server` (counters since start; `active_leases` gauge):

| Field | Meaning |
| --- | --- |
| `requests` | `/v1/*` at auth middleware (not `/health`). |
| `errors` | `/v1/*` 4xx/5xx responses. |
| `unauthorized`, `forbidden`, `rate_limited` | 401s, 403s, 429s. |
| `leases_acquired`, `lease_waits` | Granted leases; `wait` responses (`hit` neither). |
| `lease_releases` | Owner release (incl. grace-expired) or `set` consume. |
| `active_leases` | Unexpired leases after `purge_expired` (gauge). |

All counters reset on restart.

### 7.9 `POST /v1/lease/acquire`

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | string | yes | In scope. |
| `key` | key object/string/flattened | yes | Key spec. |
| `allow_stale` | boolean | no, default `false` | Stale as hit. |
| `lease_ms` | integer | no, default 30000 | `1..=300000` ms. |

Three HTTP 200 shapes (only matching fields serialized). Hit:

```json
{
  "status": "hit",
  "state": "fresh",
  "entry": {"value": "aGVsbG8=", "content_type": "text/plain; charset=utf-8", "size_bytes": 5, "created_at_ms": 1798000000000, "fresh_until_ms": 1798000060000, "stale_until_ms": null, "version": "8f14e45fceea167a5a36dedd4bea2543", "checksum": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824", "tags": [], "subjects": [], "provenance": {"trust": "untrusted", "sensitivity": "internal"}, "persisted": true}
}
```

Acquired:

```json
{
  "status": "acquired",
  "lease_id": "9f2c4e1a7b3d40568a1e2f3b4c5d6e7f",
  "expires_at_ms": 1798000030000,
  "generations": {
    "namespace_generation": 0,
    "tag_generations": {},
    "subject_generations": {}
  }
}
```

Wait:

```json
{
  "status": "wait",
  "retry_after_ms": 50,
  "expires_at_ms": 1798000030000
}
```

- 1 MiB body; scope before key/`lease_ms` (403 early). `lease_ms` `1..=300000` default 30000 (else 400).
- In one `run_blocking` closure holds `barrier` (serializes with lease-backed `set`, replacement, and invalidate/erase), computes `disk_id`, and runs `cache.get` (`allow_stale`): hit -> `hit` (no lease). Only on miss under `barrier` captures `namespace_snapshot` and checked `expires_at_ms`, then locks `leases`. Lock order `barrier` -> cache -> `leases`. One record per `(ns, disk_id)`; `lease_id` 32 hex from 16 random bytes. `retry_after_ms` = 50.
- Under `leases`: `purge_expired` past grace (§8.4). Active record -> `wait` (50 ms) for any principal (`lease_waits`+1). Expired record replaced on insert.
- Cap 10,000 active unexpired leases (grace excluded), checked after `hit`/`wait` (still 200 at cap). New lease at cap -> 429 `rate_limited`.
- Replacement and lease-backed `set` share `barrier`: a contender never grants a second lease from a pre-commit stale miss. Granted sets `leases_acquired` + 1, returns `lease_id`/`expires_at_ms`/`generations`. Errors: 400 `invalid_input`, 401, 403, 413 `too_large`, 429 `rate_limited`, 500 `internal`.

### 7.10 `POST /v1/lease/release`

Request `{"lease_id": "<non-empty string>"}` (128 KiB, only `lease_id` field; else 400). Response 200: `{"released": true}` if record exists with `lease.principal == principal.name`, else `false`.

- Under `leases` (`purge_expired` first): removes own record without expiry check, so own expired grace-retained record also releases `true`.
- `false` for unknown/consumed/past-grace/other owner (never removes another's; 200 no error). `lease_releases` only on `true`. No scope check (any authenticated principal).

### 7.11 `POST /v1/admin/shutdown`

Admin (403 pre-body); 128 KiB empty/`{}` body. Signals shutdown and returns 200 `{"ok": true}` during drain.

1. **Triggers:** admin shutdown, Ctrl-C, Windows Ctrl-Break (`ctrl_break()`), Windows close (`ctrl_close()`), Unix `SIGTERM`, or `serve_with_shutdown` future (one shared path).
2. **5 s drain after signal:** signal -> `grace_tx` -> axum graceful shutdown (stop accepting, drain). `GRACEFUL_DRAIN_TIMEOUT` (5 s) starts **after signal**, never at server start.
3. **Force-close:** at 5 s `force_close()` makes remaining streams yield read EOF, then waits up to 500 ms (`FORCE_CLOSE_WAIT`) for active count 0.
4. **Cleanup:** remove `daemon.json` only if equal to own record (keep `daemon-mode.json`, locks); `disk.flush()` (`wal_checkpoint(TRUNCATE)`); release locks.
5. **Exit:** `server` error exits 1 after locks release; a busy `flush` checkpoint on shutdown only logs a warning (clean close still exits 0).

SIGKILL skips cleanup (next start replays WAL). `stop` CLI: `connection_error` -> `daemon not running` exit 0; bad token -> exit 1 without stopping; returns before drain ends.

## 8. Load lease and single-flight semantics

### 8.1 Lease lifecycle

Python `get_or_load` / TS `getOrLoad` (manual lease calls skip retries/budgets):

1. `lease/acquire` (`lease_ms` default 30,000): `hit` -> entry; `wait` -> sleep `retry_after_ms`, re-acquire.
2. `acquired` -> check budget, run loader, `set` with `lease_id` (never fail locally on `expires_at_ms`). Success consumes lease.
3. Loader or non-`lease_invalid` `set` error -> release best effort and rethrow (no `connection_error` loop).

- **Budget:** `wait_timeout_ms`/`waitTimeoutMs` (default 30,000, int `>= 0`) clamps acquire, sleep, and `set` HTTP timeouts to remaining budget.
  Loader never starts at/after deadline and budget is re-checked before `set` (TS also after loader). Deadline abort releases best effort -> `timeout` (`status=0`); running loader not preempted.
- **`lease_invalid`:** max **5 retries** (6 loader runs) within budget. Python releases best effort, sleeps `min(0.05*n, 0.2)` s (50-200 ms); TS sleeps `10,25,50,100,200` ms (no release). Sleeps cap to budget. Cap hit with budget left -> `lease_invalid` (`status=409`); deadline first -> `timeout` (`status=0`).
- **Results:** `loaded=True` only on own loader store (`state="fresh"`); `hit`/`get` -> `loaded=False` (Python `hit=True` on hits). String default `text/plain; charset=utf-8`. `content_type` kwarg / `contentType` / `withContentType` or `(value, "type/subtype")` tuple sets content type. Local `ttl_ms`/`lease_ms` >= 1 (TS `leaseMs` <= 300,000).

In-process `get_or_load` differs ([architecture.md](architecture.md) §10).

### 8.2 Generation barriers and lease invalidation

Lease `generations` = `namespace_snapshot` (namespace gen plus all stored tag/subject gens, sorted maps; missing = 0).

- `barrier` is held across lease check + `cache.set` and across `invalidate`/`erase`, blocking bumps mid-store.
- Any tag/subject/namespace bump in that namespace invalidates held leases there (even unrelated tags); other namespaces and plain `set`/`delete` do not. Mismatch -> 409 `lease_invalid`, stores nothing.

### 8.3 Lease-backed `set` validation

After standard `set` checks, one `run_blocking` closure locks `barrier` then `leases` and reads `leases.get` **without purging or expiry checks**:

- `Valid` (record exists, exact `lease_id`, `lease.principal == principal.name`, namespace/`disk_id` match, `generations == current_snapshot`): **expired-but-unreplaced records pass**; proceed to store.
- `Invalid` (missing/consumed/released/purged, wrong/replaced `lease_id`, wrong owner): 409 `lease_invalid` `"lease is missing, consumed, or does not match this request"`. Removes **no** record.
- `StaleSnapshot` (id/owner match, snapshot differs): `remove_if_matches` id, 409 `lease_invalid` `"lease was invalidated by a generation change"`, stores nothing.

Drop `leases` (keep `barrier`) before `cache.set` (`leases` never across store). Store error keeps lease for retry. Success `remove_if_matches` exact id (`lease_releases` + 1 iff removed).

### 8.4 Expiry and limits

- `lease_ms` default `30,000`, `1..=300000` (`0`, larger, non-int, or `expires_at_ms` overflow -> 400 `invalid_input`). Active = `expires_at_ms > now`; `active_count`/`active_leases` count unexpired only.
- Past grace = `now > expires_at_ms + max(lease_ms, 60_000)`. `purge_expired` runs on `acquire`/`release`/`stats` only (not `set`): minimum retention, not a `set` cutoff.
- `acquire` replaces expired records (even in grace) with a new `lease_id`. Cap 10,000 counts active leases only (`hit`/`wait` still 200 at cap; new create at cap -> 429).
- Leases RAM-only (restart clears them; gens persist), non-reentrant, advisory (`set` without `lease_id` ignores them). Fencing: [security.md](security.md) §6.

## 9. Configuration file (`--config`)

`serve --config <FILE>` reads a JSON object (`deny_unknown_fields` everywhere). Config mode never generates tokens; empty `principals` -> all `/v1/*` 401.

### 9.1 Example

```json
{
  "port": 0,
  "limits": {
    "max_entry_bytes": 16777216,
    "max_ttl_ms": 604800000,
    "max_stale_ms": 86400000,
    "max_memory_bytes": 67108864,
    "max_tags": 32,
    "max_subjects": 32
  },
  "max_disk_bytes": 1073741824,
  "blob_threshold_bytes": 65536,
  "principals": [
    {
      "name": "admin",
      "token": "replace-with-a-long-random-admin-token",
      "namespaces": ["*"],
      "admin": true
    },
    {
      "name": "tenant-acme",
      "token": "replace-with-a-long-random-tenant-token",
      "namespaces": ["tenant:acme/*"],
      "admin": false
    }
  ],
  "namespace_quotas": {
    "tenant:acme/*": { "max_bytes": 10485760, "max_entries": 1000 }
  },
  "encryption": {
    "enabled": true,
    "active_key": "k1",
    "keys": {
      "k1": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    }
  }
}
```

Hex key above is a placeholder - use 64 random hex chars (32 bytes) and keep config ACLs private (operator responsibility; daemon never chmods/ACLs `--config` files).

### 9.2 Fields and defaults

| Field | Type | Default | Rules |
| --- | --- | --- | --- |
| `port` | integer `0..=65535` | `0` | `--port` overrides; `0` ephemeral. |
| `limits` | object | defaults | Partial object; unknown fields fail config validation. |
| `limits.max_entry_bytes` | integer | `16777216` (16 MiB) | Must be `> 0`. |
| `limits.max_ttl_ms` | integer | `604800000` (7 days) | Must be `> 0`. |
| `limits.max_stale_ms` | integer | `86400000` (1 day) | `0` allowed. |
| `limits.max_memory_bytes` | integer | `67108864` (64 MiB) | `0` disables L1 (memory-only sets then 422). |
| `limits.max_tags` | integer | `32` | Max tags before dedup. |
| `limits.max_subjects` | integer | `32` | Max subjects before dedup. |
| `max_entry_bytes` | integer | alias | Top-level alias; overrides nested value. |
| `max_ttl_ms` | integer | alias | Overrides `limits.max_ttl_ms`. |
| `max_stale_ms` | integer | alias | Overrides `limits.max_stale_ms`. |
| `max_memory_bytes` | integer | alias | Overrides `limits.max_memory_bytes`. |
| `max_disk_bytes` | integer | `1073741824` (1 GiB) | Global disk accounted-bytes budget. |
| `blob_threshold_bytes` | integer | `65536` (64 KiB) | Payloads `<=` this inline, else blob. |
| `principals` | array | generated admin only without `--config`; else `[]` | Requires `name`, `token`, `namespaces`, `admin`. |
| `namespace_quotas` | object | none | Keys pass `validate_namespace_scope`; `{max_bytes?, max_entries?}`; smallest matching bound per dimension. |
| `encryption` | object | disabled | `enabled`, `active_key`, `keys`; unknown fields rejected. |

Only those 4 top-level aliases exist (`max_tags`/`max_subjects` in `limits` only); aliases override `limits`. Quota keys pass `validate_namespace_scope` in config and disk `open`.

- `name` non-empty, no control chars (`char::is_control`), unique across principals.
- `token` non-empty, every byte in **`0x21..=0x7e`** (no space, controls, DEL, non-ASCII). Unique by SHA-256 digest; errors name `name` only.
- `namespaces` array of `validate_namespace_scope` patterns (empty valid, grants no scopes unless `admin`). `admin` bool bypasses scopes and unlocks admin endpoints.

- `enabled` default `false`: when false/absent, `active_key`/`keys` values ignored (unknown fields inside `encryption` still rejected first by `deny_unknown_fields`).
- `enabled: true` requires `active_key` and `keys` (64 hex chars each; `active_key` in `keys`). Extra keys read old rows. Errors/`Debug` omit key bytes and tokens (`KeyRing` `Debug` lists ids only).

- Config validates first in `serve_internal` (before `<home>`/locks/cache); failure exits non-zero on stderr (`invalid configuration: ...`, no secrets).
- Valid config can still fail pre-publish on locks, keyless `policy_violation` (§4), generation load, or bind. `encryption_mode="enabled"` blocks keyless start.

## 10. MCP surface summary

`agentcache mcp` bridges stdio JSON-RPC 2.0 to this HTTP API. Full rules: [MCP README](../crates/agentcache-mcp/README.md) and [security.md](security.md) §11.

- **Transport/eras:** newline JSON-RPC stdio (stdout JSON-RPC only); EOF exit 0; notifications silent. Parse `-32700`, batch `-32600`, unknown method `-32601`, bad params `-32602`. Modern `2026-07-28` (`server/discover` or `_meta`; bad `_meta` `-32602`, version `-32022`) and legacy `initialize` (`<2025-11-25`, sticky legacy) supported.
- **Tools (fixed order, `additionalProperties: false`):** `cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, `cache_stats`. Key `anyOf` groups; untrusted-data text; no byte-string char `maxLength`.
- **`value_encoding`:** `base64`/`utf8`/`json`; omitted infers `utf8` (string) or `json` (non-string), never base64 default. Defaults `text/plain; charset=utf-8`, `application/octet-stream`, `application/json`; `content_type` overrides. `ttl_ms` >0; `allow_stale` false default; `cache_invalidate` non-empty `tags`.
- **Results:** `{content:[{type:"text",text:"<json>"}], structuredContent:<same>, isError:false}` (`cache_get` adds `"text"` UTF-8 string in both when valid, keeps base64 `value`). Errors `isError: true`, no `structuredContent`.
- **Resources:** only `agentcache://policy` (default limits) and `agentcache://stats` (errors incl. 403 -> `-32603` text error). Non-admin `cache_stats` -> `isError: true`. `mcp` flags `--home`/`--url`/`--token`/`--config` (`McpOptions.config`; `Debug` redacts token).

Auto-start summary (canonical rules in [security.md](security.md) §11):

- **Explicit URL mode:** `--url`, or `AGENTCACHE_URL` only without `--home`. Token `--token`/`AGENTCACHE_TOKEN` only (never `daemon.json`), required. Lazy connect; never auto-starts.
- **Home mode:** reads `daemon.json` directly (ignores `AGENTCACHE_URL`). Token order **`--token` > `daemon.json` token > `AGENTCACHE_TOKEN` fallback**. `/health` ok -> **never spawn**; verify with `POST /v1/get` on `agentcache-probe` (`200` ok); bad/missing token -> startup error. Auto-start only if `/health` fails.
- **Auto-start:** config `mcp --config` > `daemon-mode.json` `config_path` (null + `encryption_enabled: true` refuses pre-spawn before `<home>/config.json` in code) > `<home>/config.json` > none. Spawns detached `serve --home` (+ `--config`), log `daemon-auto.log` (Windows `StdHandleInheritGuard` + `CREATE_NO_WINDOW`). Polls ~75 ms to 10 s ignoring `AGENTCACHE_URL`; healthy 401 fails fast. Failure cleanup kills/waits only our live child and removes only our dead child's verified `daemon.json` (never winner/lock/mode files). Daemon outlives MCP.
