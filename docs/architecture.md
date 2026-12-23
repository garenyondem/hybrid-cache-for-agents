# AgentCache v0.1 Architecture

This document describes the implemented v0.1 system: its components, data model, cache tiers, generation barriers, daemon behavior, and request flows. For the wire contract see [protocol.md](protocol.md). For threat assumptions and operational rules see [security.md](security.md). The authoritative functional contract is [v0.1-spec.md](v0.1-spec.md).

## 1. Scope

AgentCache v0.1 is a single-machine, exact-key hybrid cache:

- **L1:** in-process sharded byte-bounded LRU memory tier.
- **L2:** SQLite (WAL) metadata and inline payloads plus checksummed blob files.
- **Daemon:** one loopback HTTP server per home directory, with bearer auth, namespace scopes, and load leases.
- **Clients:** Rust library, CLI, stdio MCP server, Python client, TypeScript client.

It does not include semantic search, remote nodes, a budget ledger, framework adapters, native embedded client bindings, partial streams, or AOP interception.

## 2. Components

| Crate or directory | Role | Key types |
| --- | --- | --- |
| `crates/agentcache-core` | Pure cache logic and contracts | `KeySpec`, `Entry`, `EntryMeta`, `Provenance`, `Policy`, `Limits`, `GenerationTracker`, `HybridCache`, `get_or_load`, `DiskStore` trait, `CoreStats`, `parse_json_strict` |
| `crates/agentcache-disk` | Persistent L2 implementation | `SqliteDiskStore`, `DiskConfig`, `NamespaceQuota`, `KeyRing`, `RecoveryReport` |
| `crates/agentcache-protocol` | Shared wire contract and discovery | Request/response DTOs, `ErrorEnvelope`, `ErrorCode`, `DaemonInfo` (redacted `Debug`), `daemon.json` atomic read/write, `max_request_body_bytes` |
| `crates/agentcache-client` | Blocking Rust loopback HTTP client | `CacheClient`, `ClientConfig`, `ClientError` |
| `crates/agentcache-daemon` | Local HTTP daemon | `serve`, `serve_with_shutdown`, router, auth middleware, config loader, lease table |
| `crates/agentcache-mcp` | Stdio MCP server | `McpServer`, `McpOptions` (redacted `Debug`), tools and resources, daemon auto-start |
| `crates/agentcache-cli` | `agentcache` binary | Subcommands, `doctor`, in-process `bench` |
| `clients/python` | Stdlib-only Python client | `CacheClient`, result models, `get_or_load` lease loop |
| `clients/ts` | ESM TypeScript client | `CacheClient`, types, `getOrLoad` lease loop |

Dependency direction: `agentcache-core` depends on no other workspace crate. `agentcache-disk` implements the `DiskStore` trait from core. `agentcache-protocol` depends on core types. `agentcache-daemon` composes core, disk, protocol, axum, and tokio. `agentcache-client` depends on protocol. CLI, MCP, and tests use the client library.

## 3. System diagram

```
+--------------------------- MCP host (stdio JSON-RPC) ---------------------------+
|  tools: cache_get, cache_set, cache_delete, cache_invalidate, cache_stats        |
|  resources: agentcache://policy, agentcache://stats                              |
+--------------------------------------+-------------------------------------------+
                                       | spawn / stdio
                                       v
+----------+   HTTP    +-------------------------------+          +----------------+
| Python / |<--------->| agentcache mcp                |          | CLI commands   |
| TS client|  loopback | (agentcache-mcp, auto-start)  |          | (Rust client)  |
+----+-----+  HTTP     +---------------+---------------+          +-------+--------+
     |                                   | spawn (serve)                    |
     +---------------------+             v                                |
                           |   loopback HTTP 127.0.0.1                     |
                           v                                              v
+----------------------------------------------------------------------------------+
| agentcache serve (agentcache-daemon)                                             |
|  axum router: /health (open, lock-free)  /v1/* (Bearer auth middleware)          |
|  handlers: namespace + scope check -> pre-JCS cap -> key check -> spawn_blocking |
|  state: Arc<HybridCache>, principals (token digests), leases, barrier, counters   |
+--------------------------------------+-------------------------------------------+
                                       |
                                       v
+----------------------------------------------------------------------------------+
| HybridCache (agentcache-core)                                                    |
|  L1: 16 sharded mutexes, global byte budget, LRU + expiry index, epoch sweeps    |
|  GenerationTracker: bump_lock writers, state map lock, persist before memory     |
|  single-flight: flights map (Arc<Flight>, outcome + Condvar, 30 s wait timeout)  |
|  mutation_lock: serializes store/delete/invalidate/erase/prune and disk promotion|
+--------------------------------------+-------------------------------------------+
                                       | DiskStore trait
                                       v
+----------------------------------------------------------------------------------+
| SqliteDiskStore (agentcache-disk)                                                |
|  inner mutex: SQLite connection (WAL, synchronous=FULL) + all blob I/O           |
|  quarantine_lock: quarantine file writes/pruning/purges outside inner            |
|  blobs/   quarantine/   cache.lock (exclusive process lock)                      |
|  optional XChaCha20-Poly1305 key ring for value payloads                         |
+----------------------------------------------------------------------------------+
```

## 4. Identifiers, keys, and entry model

### 4.1 Namespaces, tags, subjects

| Kind | Rules |
| --- | --- |
| Namespace | 1..=128 UTF-8 bytes; starts with ASCII alphanumeric; only `A-Z a-z 0-9 . _ : / -`; no `..`; no trailing `/`. No `*` in a concrete namespace. |
| Namespace scope pattern | `*`, an exact namespace, or `<prefix>/*` where `<prefix>` is a valid namespace not ending in `/`. `prefix/*` matches `prefix/...` but not the bare `prefix`. |
| Tag | 1..=128 bytes; charset `A-Z a-z 0-9 . _ : / -`. Up to `max_tags` items before deduplication. Duplicates removed preserving first occurrence. |
| Subject | 1..=128 UTF-8 bytes; non-empty; no control characters. Up to `max_subjects` items before deduplication. Duplicates removed preserving first occurrence. |
| Raw key | 1..=1024 UTF-8 bytes. Any UTF-8 characters are allowed. |
| Schema | 1..=128 bytes; charset `A-Z a-z 0-9 . _ : / -`. |
| Content type | 1..=256 UTF-8 bytes; no control characters. Default `application/octet-stream`. |

### 4.2 Key resolution

A `KeySpec` is either raw `{ "key": "<string>" }` or canonical `{ "schema": "<identifier>", "components": <JSON value> }`. Mixed or empty forms are rejected.

```
raw resolved key       = "k:" + key
canonical resolved key = "j:" + hex(SHA-256("agentcache.key.v1\0" + schema + "\0" + JCS(components)))
key_hash               = hex(SHA-256("agentcache.resolved.v1\0" + resolved_key))
disk_id                = hex(SHA-256("agentcache.storage.v1\0" + namespace + "\0" + resolved_key))
```

- `JCS(components)` is RFC 8785 JSON from `serde_jcs` (computed once per `resolve()`). `validate()`/`resolve()` reject JCS over 64 KiB with `CacheError::TooLarge` (`too_large`; HTTP 413 on daemon).
- `KeySpec` serde checks shape/bounds without JCS and rejects duplicate keys at any depth; HTTP caps compact `components` at 128 KiB before JCS.
- `k:`/`j:` prefixes prevent collisions. `disk_id` is storage identity across tiers; `key_hash` is stored on disk rows.

### 4.3 Entry model

`Entry` is `{ meta: EntryMeta, value: Vec<u8> }`. `EntryMeta` contains:

| Field | Meaning |
| --- | --- |
| `content_type` | Media type; default `application/octet-stream`. |
| `size_bytes` | Plaintext value length. |
| `created_at_ms` | Write timestamp from the clock (exact `u64`). |
| `fresh_until_ms` | Exclusive fresh end (`created_at_ms + ttl_ms`, checked `u64`). |
| `stale_until_ms` | Optional exclusive stale end (`fresh_until_ms + stale_ms`, checked `u64`); `None` when `stale_ms == 0`. |
| `version` | 32 lowercase hex characters from 16 OS-random bytes; new on every write. |
| `checksum` | Lowercase hex SHA-256 of the plaintext value; recomputed on every write. |
| `tags`, `subjects` | Deduplicated lists captured at write time. |
| `provenance` | `source`, `producer`, `uri`, `retrieved_at_ms`, `trust` (default `untrusted`), `sensitivity` (default `internal`). |
| `persisted` | Whether this write persisted to disk; later L2 eviction does not alter cached copies. |
| `namespace_generation`, `tag_generations`, `subject_generations` | Generation snapshot captured at write time. Not on the HTTP wire. |

`EntryWire` (get) omits generation fields and adds base64 `value`; `EntryMetaWire` (set) omits `value`. `SetResponse.persisted` = `entry.persisted`.

## 5. Freshness, staleness, and generation barriers

### 5.1 Entry state

State classification in `classify_entry` checks generations first:

| State | Condition | Served? |
| --- | --- | --- |
| `Fresh` | Generations current, `now < fresh_until_ms` | Always |
| `Stale` | Generations current, `fresh_until_ms <= now < stale_until_ms` | Only when `allow_stale` is true |
| `Expired` | Generations current, past fresh and stale windows | Never |
| `Invalid` | Any generation snapshot is lower than current | Never; takes precedence over timestamps |

A snapshot higher than current is not a mismatch. A tag or subject listed in `meta.tags`/`meta.subjects` but missing from its snapshot map counts as snapshot 0.

The default is fresh-only. `allow_stale` defaults to false in core requests, HTTP `get`, lease acquire, CLI `get`, Python and TypeScript `get`, and MCP `cache_get`.

### 5.2 Generation records

Kinds per namespace: `ns` (name `*`), `tag` (name = tag), `subject` (name = subject). Missing records mean generation 0. `GenerationTracker::load` reads all records at `HybridCache::open` (malformed -> `storage_error`). Records survive deletes, prune, recovery, and restarts.

Rules:

1. Every write snapshots `ns` plus its unique tag/subject generations under one `state` lock.
2. A read invalidates when a snapshot is lower than current, or a listed tag/subject lacks a snapshot while its counter exceeds 0. Unrelated counters do not affect an entry.
3. Bump takes `bump_lock`, reads `old` under `state`, drops `state`, persists `save_generation(old + 1)`.
4. `bump_lock` -> `state` order only: `state` never held across `save_generation` (L1 hits skip fsync waits). Then update `state` and `epoch` (failure leaves memory unchanged).

Bumps run under core `mutation_lock` (and daemon `barrier` over HTTP):

| Operation | Counter bumped | Then |
| --- | --- | --- |
| Tag invalidation | Each unique requested tag | Purge generation-invalid L1 entries for the namespace |
| Subject erase | Each unique subject | Purge invalid L1 entries, then `disk.delete_subjects` |
| Namespace erase | `ns` (name `*`) | Remove all namespace entries from L1, then `disk.delete_namespace` |

Tag invalidation deletes no rows or quarantine files (space reclaims on overwrite, erase, eviction, or `prune` once past both windows). Subject and namespace erase delete matching rows and quarantine files (best-effort).

### 5.3 Lease generation snapshots

The daemon lease snapshot is `GenerationTracker::namespace_snapshot(namespace)`:

```json
{"namespace_generation":0,"tag_generations":{"greeting":1},"subject_generations":{"user:7":1}}
```

It holds `namespace_generation` plus all tag/subject records for that namespace (sorted maps). Lease-backed `set` requires exact equality with current snapshot under `barrier`. Any generation bump in that namespace invalidates held leases (even for unrelated tags/subjects); bumps elsewhere or ordinary `set`/`delete` do not.

## 6. L1 memory tier

`L1Cache` lives inside `HybridCache`.

- **Sharding:** 16 independently locked shards selected by 64-bit FNV-1a of `disk_id`.
- **Budget:** global `limits.max_memory_bytes` (default 64 MiB) of plaintext value bytes only. `0` disables L1.
- **Indexes per shard:** map by `disk_id`; LRU map by monotonic tick; expiry set by `(expires_at_ms, disk_id)` (`stale_until_ms` if present, else `fresh_until_ms`).
- **Admission:** disk entries enter L1 when enabled and `value.len() <= max_bytes`; unadmitted disk writes still persist and drop an oversized prior L1 entry. Memory-only writes never drop on admission: `set` fails with `PolicyViolation` up front if L1 cannot fit them (section 9.2).
- **Lookup:** fresh entries touch and return. Stale entries return only with `allow_stale` and stay otherwise. Expired/invalid entries are removed. L1 hits do not take `mutation_lock`.
- **Eviction** (skipping incoming key until step 4): expired entries from expiry index, then generation-invalid entries (one sweep per epoch change), then global LRU, then the incoming entry itself.
- **Purges:** bumps purge invalid namespace entries; namespace erase purges all namespace entries; `prune` removes expired/invalid entries and keeps fresh and stale ones.
- **Promotion:** on L1 miss, a satisfying disk entry is promoted if admitted.

Evictions increment `core.l1_evictions`; prune removals increment `core.l1_pruned`; `l1_entries` and `l1_bytes` are gauges.

## 7. L2 disk tier

`SqliteDiskStore` implements `DiskStore` ([disk README](../crates/agentcache-disk/README.md)).

### 7.1 Layout and open procedure

```
<home>/cache/
  cache.db        SQLite database (WAL mode)
  cache.db-wal    WAL file
  cache.db-shm    shared-memory file
  cache.lock      exclusive process lock (kept on disk)
  blobs/          large payload files
  quarantine/     corrupt-entry .json records and .blob.bin copies
```

1. Validate `keyring` and `namespace_quotas` scopes (`invalid_input` on bad scope).
2. Create `cache_dir`, `blobs/`, `quarantine/`; enforce Unix `0700` (chmod error fails `open`).
3. Open `cache.lock` (`0600`), `try_lock` (busy -> `storage_error`).
4. Keyless open: run guard below before WAL/schema, `recover()`, or writes.
5. Pre-create `cache.db` (`0600`); open SQLite (`journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, 5000 ms busy timeout); verify/create schema 1 (newer -> `storage_error`).
6. Persist `meta.encryption_mode` (`"enabled"` with key ring, else `"none"`); step 4 prevents reverting `enabled`.
7. Run `recover()`.

Keyless guard reads `cache.db` read-only (`immutable=1` if WAL absent/empty, no WAL/SHM created). `encryption_mode="enabled"` or any `encoding=1` row -> `PolicyViolation` (`policy_violation`) without quarantine or plaintext writes. Legacy plaintext rows stay readable with a key ring.

Unix perms: DB/WAL/SHM, `cache.lock`, blobs, quarantine files created `0600` (plus best-effort chmod on DB/WAL/SHM/`cache.lock`); dirs `0700` above.

### 7.2 Schema (version 1)

| Table | Primary key | Contents |
| --- | --- | --- |
| `meta` | `key` | `schema_version = "1"`, `encryption_mode`. |
| `entries` | `(namespace, disk_id)` | `key_hash`, `version`, `meta_json`, `storage_kind` (`0`/`1`), `payload` or `blob_name`/`blob_size`, `encoding` (`0` plaintext, `1` AEAD), `key_id`, `nonce`, timestamps, `accounted_bytes`. |
| `subjects` | `(namespace, subject, disk_id)` | Subject index, `ON DELETE CASCADE` to `entries`. |
| `generations` | `(namespace, kind, name)` | `value` counter (never deleted by row ops). |

`meta_json` holds exact `u64` timestamps; SQL timestamp index columns saturate at `i64::MAX` (never negative); `load` and `prune_expired` use exact `meta_json` `u64`.

### 7.3 Payloads and encryption

- Inline when `<= blob_threshold_bytes` (default 64 KiB); larger in `blobs/`.
- Blob write: temp in `blobs/`, `sync_all`, atomic rename (`0600`; temp unlinked on error; no dir fsync).
- **Under `inner`:** blob writes, failure cleanups, unlinks, and `recover()` scans all run under `inner`; `save` writes blobs before its DB tx.
- **Unreferenced-only unlink:** unlink a blob only with zero committed SQL references (query error skips); rollback never unlinks shared blobs.
- **No key ring:** plaintext `<sha256-hex>.blob`, deduplicated (value equality visible).
- **Key ring:** XChaCha20-Poly1305, fresh 24-byte nonce and `active_key_id` per write, 16-byte tag, unique `e-<32-hex>.blob` names (no dedup).
- **AAD:** `"agentcache.aead.v1"` + `0` byte + u32-LE-length-prefixed `namespace`, `disk_id`, `version`, `key_id`. `meta_json` stays plaintext outside AAD; reads use row `key_id`.
- **Load checks:** metadata/version/kind bounds, safe blob name/size, AEAD/key/nonce on `encoding = 1`, SHA-256 checksum, `size_bytes`.

### 7.4 Accounting, quotas, and eviction

`accounted_bytes` = 256 + metadata/namespace/`disk_id`/`key_hash`/`version` lengths + (64 + len) per subject + (24 + `key_id` len) if encrypted + stored payload bytes. Shared blobs charge per row. `stats.bytes` sums `accounted_bytes`; `blob_bytes` counts each referenced blob once.

Limits: `max_disk_bytes` (default 1 GiB) and `namespace_quotas` (smallest matching bound per dimension).

`save` (under `inner`):
1. Entry alone over budget (`max_bytes` or `max_entries == 0`) -> `QuotaExceeded` before writes (`507 quota_exceeded`).
2. One immediate tx excludes this key's old row, then evicts to fit (namespace breach -> that namespace only; never incoming key). Order: expired, `created_at_ms`, namespace, `disk_id` (wall-clock `i64` FIFO approx.; store has no `Clock`).
3. Commit together; unlink unreferenced old/evicted blobs after commit. `evictions` counts victims; L1 is untouched.

### 7.5 Corruption, quarantine, and recovery

Failed load checks are corruption:

1. Under `inner` commit row delete (`subjects` cascade), unlink unreferenced blob, increment `corruptions` (every corruption).
2. Take `quarantine_lock`, drop `inner` (never take `inner` under `quarantine_lock`). Write `<stem>.blob.bin` then `<stem>.json` (`create_new`, `0600`) with `meta_json` and `payload_hex` (stored bytes: ciphertext for `encoding=1`, else plaintext). `.json` error deletes `.blob.bin`. Prune oldest `.json` > 128 (`MAX_QUARANTINE_FILES`) with `.blob.bin`.
3. Release `quarantine_lock`, re-lock `inner`, increment `quarantined` iff `.json` written (`<= corruptions`). Return `Ok(None)` (`core.disk_errors` unchanged).

Quarantine is outside `max_disk_bytes` (<= 128 `.json` cap kept). Post-commit purge (outside `inner` under `quarantine_lock`, best-effort, removes `.json` + `.blob.bin`): `delete` by `namespace`+`disk_id` (even with no live row); `delete_namespace` by `namespace`; `delete_subjects` by `namespace` and inner `meta_json` `subjects` overlap. Bad `.json` skipped; bad `meta_json` skips subject purge. Invalidate/prune/eviction never purge; `recover()` runs no selector purge (leftovers survive restart until cap eviction).

`recover()` on open: verify schema and remove `*.tmp` in `cache_dir`, `blobs/`, `quarantine/` (`removed_temp_files`) plus unreferenced `blobs/` files (`removed_orphan_blobs`) under `inner`. Then outside `inner` under `quarantine_lock`, prune `.json` > 128 and unpaired `.blob.bin` (no same-stem `.json`) with copies (`removed_quarantine_files`).

`recover()` keeps expired rows (`removed_expired_entries = 0`), generations, and referenced blobs, and never scans payloads (`quarantined_entries = 0`).

`prune_expired(now_ms)` (one tx under `inner`) preselects `fresh_until_ms <= saturating_i64(now_ms)` (no blind `DELETE`) and deletes only exact `meta_json` `u64` matches: `now_ms >= fresh_until_ms` and (`stale_until_ms` `None` or `now_ms >= stale_until_ms`). Bad `meta_json` rolls back `storage_error`; blob cleanup and `disk.deletes` run after commit.

## 8. Daemon

Entry points: `agentcache_daemon::serve`, `serve_with_shutdown` (CLI calls `serve`).

### 8.1 Startup and shutdown procedure

1. Validate `--config` before touching `<home>` (`deny_unknown_fields`, tokens `0x21..=0x7e`). `--port` overrides.
2. Without `--config`: 64-hex `local-admin` (`["*"]`, admin) token in `daemon.json`. With `--config`: config `principals` only (empty -> all 401; no `token` field). Runtime stores SHA-256 digests only.
3. Create `<home>` (Unix `0700` best-effort, errors ignored); `try_lock` `daemon.lock` (busy -> `HomeLocked`). Locks kept on disk.
4. Open `SqliteDiskStore` and `HybridCache::open`. Keyless `enabled` DB fails `open` `policy_violation`: process exits non-zero on stderr before bind/metadata files.
5. Bind `127.0.0.1:<port>` (`0` ephemeral). Bind failure writes no metadata and releases locks.
6. Write `daemon-mode.json` then `daemon.json` (`0600` temp + `sync_all` + rename; `daemon-mode.json` also best-effort `0600` after rename). Log URL to stderr.

`daemon-mode.json` (kept after shutdown, no secrets): `{"version":1,"config_path":null,"encryption_enabled":false}` (absolute `--config` or `null`; key-ring bool).

Shutdown triggers (one path): admin shutdown, Ctrl-C, Windows Ctrl-Break (`ctrl_break()`), Windows close (`ctrl_close()`), Unix SIGTERM, `serve_with_shutdown` future:
1. Signal starts axum `with_graceful_shutdown`; 5 s `GRACEFUL_DRAIN_TIMEOUT` runs **after signal** (never at server start). Admin shutdown replies `{"ok":true}` during drain.
2. At 5 s `connection_control.force_close()` yields read EOF on remaining `ManagedStream`s; wait up to 500 ms (`FORCE_CLOSE_WAIT`) for `active_count == 0`.
3. Remove `daemon.json` only if equal to own record. Keep `daemon-mode.json` and lock files.
4. `disk.flush()` (`wal_checkpoint(TRUNCATE)`), drop state/store (`cache.lock` freed), drop `daemon.lock`. Exit 0 after clean shutdown (busy flush logs warning only); server error exits 1 after locks released.

### 8.2 Router and auth

- `/health` open and lock-free (no cache/lease locks; outside `server.requests`). `auth_middleware` wraps `/v1/*` outside `DefaultBodyLimit` (auth before body limit).
- 401 (`WWW-Authenticate: Bearer`) drains body unbuffered first (`max(set limit, 32 MiB)` cap, 5 s; failed drain adds `Connection: close`).
- Body limits (413 `too_large`): `set` `ceil(max_entry_bytes*4/3)+1 MiB` (cap 64 MiB), key-only 1 MiB, small 128 KiB ([protocol.md](protocol.md) §1; `prune`/`shutdown` allow empty/`{}`).
- `parse_json_strict`: duplicate keys at any depth, non-object, or deep nesting -> 400 `invalid_input`. Parse once, move fields, reject unknown fields.
- Keyed order: valid `namespace` (400) -> scope before field/key/size/JCS/base64. Out-of-scope `get` -> `miss` (no core call); out-of-scope writes/delete/invalidate/lease -> 403 (no JCS).
- Pre-JCS streaming cap: compact `components` > 128 KiB -> 413 `too_large`. JCS > 64 KiB (`TooLarge`) also -> 413 `too_large` (never 400).
- `admin` required: `erase` after JSON before `namespace`; `prune`/`stats`/`admin/shutdown` pre-body. Cache/disk calls run in `tokio::task::spawn_blocking` (never block async workers or `/health`).

### 8.3 Lease table

`Mutex<HashMap<(namespace, disk_id), Lease>>` with one record per key: `lease_id` (32 hex from 16 random bytes), `principal.name`, `namespace`, `disk_id`, `expires_at_ms`, `lease_ms`, `generations`.

- Active = `expires_at_ms > now`. `active_count`/`active_leases` and cap `MAX_LEASES` (10,000 global) count only unexpired records; grace-retained expired ones do not count.
- Past grace = `now > expires_at_ms + max(lease_ms, 60_000)`. Lazy `purge_expired` runs on `acquire`, `release`, `stats` only; `set` neither purges nor checks expiry.
- `lease_ms` default 30,000 (`1..=300000`); `retry_after_ms` 50. `leases` mutex never held across `cache.set` or `.await`.

## 9. Read and write flows

### 9.1 Read (`POST /v1/get` and `HybridCache::get`)

1. Core resolves key, `gets` + 1, checks L1 without `mutation_lock`: fresh (`l1_hits`/`fresh_hits`), stale if `allow_stale` (`l1_hits`/`stale_hits`), disallowed stale (miss, kept), expired/invalid (removed).
2. On L1 miss take `mutation_lock`, re-read clock, `disk.load`:
   - `Err` -> `disk_errors` + 1, `miss` (fail open). `Ok(None)` -> `miss` (no `core.disk_errors`).
   - Identity mismatch (`namespace`/`disk_id`/`key_hash`) -> `disk_errors` + 1, best-effort `disk.delete`, `miss` (no `disk_loads`).
   - Match -> `disk_loads` + 1, classify at current clock.
3. Serveable hit -> `l1.put` if admitted and hit counter; else `miss`. Always `gets = fresh_hits + stale_hits + misses`.

### 9.2 Write (`POST /v1/set` and `HybridCache::set`)

1. Validate base64, `ttl_ms` (`1..=max_ttl_ms`), `stale_ms`, size (`> max_entry_bytes` -> 413 `too_large`), content type, tags/subjects, provenance (400). `lease_id: null` = absent.
2. Persistence: `memory` -> memory only; `auto` -> memory only iff `restricted` and encryption off; `disk` + `restricted` + encryption off -> 422 `policy_violation`.
3. Memory-only fit gate: `max_memory_bytes == 0` or value `> max_memory_bytes` fails 422 `policy_violation` before lock, L1, or disk (`sets` unchanged).
4. Non-lease `set` takes `mutation_lock` (no `barrier`); lease `set` holds `barrier` too (9.6). Compute checked `u64` times (overflow 400), `version`, checksum, snapshot.
5. Disk: `disk.save` first (error -> `disk_errors` + 1, L1 unchanged), then `l1.put` if admitted (oversized persists on disk, drops old L1). `sets`/`persisted_sets` + 1, `persisted: true`.
   Memory-only: `disk.delete` older row first (error -> `disk_errors` + 1, fail closed, L1 unchanged); never `disk.save`. Then `l1.put` (fits by gate, never dropped by admission). `sets`/`memory_only_sets` + 1, `persisted: false`.

### 9.3 Delete (`POST /v1/delete`)

Under `mutation_lock` throughout:
1. With `expected_version`: check `l1.current_version` first (generation-valid, fresh or stale window regardless of `allow_stale`, no LRU touch; expired/invalid L1 removed, never matches). Current L1 beats disk. Else `disk.load` version (not expiry-filtered; `Err` or identity mismatch -> `disk_errors` + 1 and `storage_error`). Missing/mismatch -> `{"deleted": false}`.
2. Match/absent `expected_version`: `disk.delete` then `l1.remove` (`disk.delete` error -> `disk_errors` + 1, L1 unchanged). `deleted` true if either removed (`core.deletes` + 1 iff true).

### 9.4 Tag invalidation (`POST /v1/invalidate`)

1. HTTP rejects empty `tags` (400); core `invalidate_tags([])` counts `invalidates` and returns `{}`.
2. In `spawn_blocking` under `barrier` + `mutation_lock`, `bump_tag` per deduped tag (`tags_invalidated` + 1). Error -> `disk_errors` + 1, purge invalid L1 if bumped, `storage_error` (prior bumps stay; `invalidates` unchanged).
3. Success purges invalid L1, `invalidates` + 1, returns `generations`; rows kept.

### 9.5 Subject erase and namespace erase (`POST /v1/erase`)

Admin only, `spawn_blocking` under `barrier` and `mutation_lock`. One selector: `all: true` without non-null `subjects`, or non-empty `subjects` with `all` false/absent/`null`; else 400 (`all: true` + `subjects: []` is 400).

- Subject: validate/dedup (`max_subjects` pre-dedup), `bump_subject` each (persist then memory, `subjects_erased` + 1), purge invalid L1, `disk.delete_subjects` (rows + quarantine purge).
- Namespace: `bump_namespace` (`ns`, `"*"`), `l1.purge_namespace`, `disk.delete_namespace` (rows + quarantine purge).
- Bumps persist before memory; completed bumps/purges survive later errors. `subject_erasures`/`namespace_erasures` and `entries_erased` (= response `erased_entries`, disk rows only) count full successes only.

### 9.6 Load leases (`POST /v1/lease/acquire`, `/release`, lease-backed `set`)

Acquire:
1. Standard checks and `lease_ms`.
2. In one `run_blocking` closure acquire `barrier` and run `cache.get` (`allow_stale`): hit -> `hit` (no lease, before cap). Under the same `barrier` (only on miss) read `namespace_snapshot` and checked `expires_at_ms`, lock `leases`, `purge_expired` (lock order `barrier` -> cache -> `leases`).
3. Active record -> `lease_waits` + 1 and `wait` (`retry_after_ms: 50`) for any principal (non-reentrant). At 10,000 active -> 429 `rate_limited`.
4. `insert` overwrites expired record (replacement fences old `lease_id`). `leases_acquired` + 1 -> `acquired`.

Release (auth only, non-empty `lease_id`, no scope check): under `leases`, `purge_expired`, remove own if `is_owned_by` (incl. grace-expired own -> `true`, `lease_releases` + 1); else `false` (never another's).

Lease-backed `set` (one `run_blocking` closure, no `.await`):
1. After standard `set` checks, lock `barrier` then `leases`. Read `leases.get` without purge/expiry check against `current_snapshot` (from `barrier`-guarded tracker):
   - `Valid`: exact `lease_id`, `principal.name`, namespace/`disk_id` match, `generations == current_snapshot`. Expired-but-unreplaced passes.
   - `Invalid` (missing/consumed/purged/replaced id, wrong owner): 409 `lease_invalid` (missing/mismatch message), removes nothing.
   - `StaleSnapshot` (id/owner match, snapshot differs): `remove_if_matches` id + 409 `lease_invalid` (generation-change message), stores nothing.
2. Release `leases` (keep `barrier`) and run `cache.set` (`leases` never across store). Store error keeps lease record for retry while matching.
3. Success: `remove_if_matches` exact id (`lease_releases` + 1 iff removed); return `SetResponse`.

`barrier` serializes store vs invalidate/erase (409 strings: [protocol.md](protocol.md) §8.3). `lease/acquire` holds `barrier` across both `cache.get` and lease insert/replacement, and lease-backed `set` holds `barrier` across lease check through `cache.set`. A contender therefore never gets a second lease from a stale pre-commit miss, and once a replacement `acquire` returns a prior holder's `set` has already finished. Non-lease `set` ignores leases.

### 9.7 Prune (`POST /v1/prune`)

Admin only (403 pre-body), `spawn_blocking` under `mutation_lock` (no `barrier`): prune expired/invalid L1 (`l1_pruned`) then `disk.prune_expired(now)` (§7.5; invalid rows within TTL/stale stay). Disk error -> `storage_error` (`disk_errors` + 1, L1 prune stays, `prunes` unchanged). Success -> `prunes` + 1, `{"erased_entries": l1 + disk}`.

## 10. Single-flight: in-process vs daemon leases

| Property | In-process `HybridCache::get_or_load` | Daemon leases + client `get_or_load` |
| --- | --- | --- |
| Scope / map | One `HybridCache`; `flights` `(ns, disk_id)` -> `Arc<Flight>` (`shared` mutex + `Condvar`) | Processes on one daemon; lease table over HTTP |
| Outcome | Leader stores `Result` outcome in `Flight` before waking; waiters get it directly via `serveable_outcome` (same value/version even without L1 retention) | Holder stores via `set` with `lease_id`; others `wait` and re-poll |
| Leader loop | `FnOnce` taken once (`loader.take()`), leader returns without looping; recheck hit skips `load_attempts` | One loader run per acquire-grant round |
| Retry | Waiter retries once (`retried`) after cache recheck on `Err`, unusable `Ok`, or panic (`None`) | Loader error releases best effort and rethrows; `lease_invalid` retries bounded below |
| Re-entrant / hang | Same-thread re-entry on own led key -> `InvalidInput` fast. 30 s `flight_wait_timeout` -> `Internal` for waiter; hung slot kept until leader exits | Non-reentrant (`wait`). Nested calls bounded by `wait_timeout_ms` |
| Panic | `FlightGuard` removes slot before `done` and `notify_all()` on exit or unwind | Expiry replaces lease on next `acquire`; restart clears leases |
| Time check | Leader classifies at post-store clock; waiters via `serveable_outcome` (clock, generations, `allow_stale`); expired never `Fresh` | `get`/`acquire` classify at current clock/generations |
| Wait | `Condvar` up to 30 s; `mutation_lock` never held | Sleep `retry_after_ms` within `wait_timeout_ms`, else `timeout` (`status=0`) |

Wrong loader namespace/`disk_id` -> `InvalidInput` (`load_errors` + 1). After `retried`: unusable `Ok` -> `miss`, `Err` returned, 2nd panic -> `Internal` (~2 waves; retrying waiters keep loader).

Counters: `load_attempts` = loader runs after leader recheck miss; `load_coalesced` = calls served by another flight's outcome via `serveable_outcome` without own loader; `load_errors` = `run_loader` failures (loader `Err`, key mismatch, `store` fail; not expiry-to-miss or timeout). All lookups count in `core.gets`.

Client `get_or_load` ([protocol.md](protocol.md) §8.1): `wait_timeout_ms` (default 30,000) bounds acquire, sleeps, `set` via clamped timeouts; loader never starts at/after deadline (budget checked before `set`); never fails locally on `expires_at_ms`. Max **5 `lease_invalid` retries** (6 loader runs): Python `min(0.05*n, 0.2)` s after best-effort release, TS `10, 25, 50, 100, 200` ms without. Cap left budget -> `lease_invalid` `status=409`; deadline -> `timeout` `status=0`. `loaded=True` only on own loader store. CLI/MCP never call it.

## 11. Concurrency and locking

| Lock | Owner | Protects |
| --- | --- | --- |
| 16 shard mutexes | `L1Cache` | Entries, LRU, expiry indexes, byte totals |
| `mutation_lock` | `HybridCache` | Store, delete, invalidate, erase, prune, disk promotion |
| `flights` / `Flight.shared` + `Condvar` | `HybridCache` / `Flight` | Flight map / `done` and `outcome` |
| `bump_lock` -> `state` | `GenerationTracker` | `bump_lock` serializes writers; `state` guards maps, released before `save_generation` |
| `inner` | `SqliteDiskStore` | SQLite connection, counters, blob I/O/unlinks, `recover` scans |
| `quarantine_lock` | `SqliteDiskStore` | Quarantine file writes, cap prune, purges outside `inner` |
| `leases` | `AppState` | Lease table; never across `cache.set` or `.await` |
| `barrier` | `AppState` | Lease-backed `set` and invalidate/erase serialization (in `spawn_blocking`) |
| `daemon.lock` / `cache.lock` | OS locks | One daemon per home / one disk store per cache dir |

Order: `barrier` -> `leases` (dropped before `cache.set`); `barrier` -> `mutation_lock` -> `bump_lock` -> `state` or `inner`. Never take `inner` under `quarantine_lock`.

Fail policy: reads fail open on disk `Err`; writes/delete/invalidate/erase fail closed (`storage_error` 500, L1 unchanged on save/delete failure).

## 12. Known design boundaries

- **L2 eviction does not remove L1.** Fresh L1 copies survive disk quota eviction and keep `persisted`.
- **Single process, single writer.** `daemon.lock`/`cache.lock` allow one owner; lock files stay on disk.
- **Metadata is plaintext and unauthenticated.** Value bytes only are encrypted; `meta_json` is outside AAD.
- **Sticky encryption mode.** `encryption_mode = enabled` requires a key ring at every `open`.
- **In-memory counters and leases.** Reset on restart; generations and `encryption_mode` persist.
- **Lazy expiry and lease purge.** `recover()` keeps expired rows; lease grace is minimum retention before lazy purge.
- **Quarantine remanence.** <= 128 `.json` outside `max_disk_bytes`; best-effort purge; unencrypted rows quarantine plaintext.
- **Leases are advisory.** `set` without `lease_id` and direct core `set` ignore leases.
- **No live rotation, remote bind, or TLS.** Rotation is config-and-restart; listener is `127.0.0.1` HTTP.
