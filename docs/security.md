# AgentCache v0.1 Security and Threat Model

Controls, deletion guarantees, and known gaps. Contract: [v0.1-spec.md](v0.1-spec.md); [protocol.md](protocol.md); [architecture.md](architecture.md). Evidence: §13.

## 1. Assumptions and scope

AgentCache v0.1 binds `127.0.0.1` HTTP only (no TLS, no remote mode). One trusted OS account owns `<home>` and its clients.

- Principals/scopes separate cooperating apps in one OS account, not hostile users sharing `<home>`. Cache contents are replaceable.

| Threat | Control |
| --- | --- |
| Unauthenticated callers | Bearer tokens on `/v1/*` (SHA-256 digests, constant-time compare); `/health` open |
| Cross-tenant access | Scopes; out-of-scope `get` early `miss`; out-of-scope writes/leases 403 |
| Privileged misuse | `erase`, `prune`, `stats`, `admin/shutdown` need `admin: true` (403) |
| Silent stale reads | Fresh-only default; stale needs write `stale_ms` + `allow_stale`; generations override |
| Restricted plaintext on disk | `restricted` `auto` memory-only (or 422 if L1 unfit); `disk` 422; AEAD when enabled |
| Keyless open of encrypted DB | `encryption_mode` guard fails `open` pre-`recover()`/writes (§5.5) |
| Data surviving deletion | Generation barriers persisted first; lease fencing; best-effort quarantine purge |
| Token exfiltration/leaks | Loopback-only URLs, token pairing, no redirects, redaction (§3.4, §10) |
| Corruption or resource abuse | Checksums/AEAD, byte/TTL/quota/body caps, 10,000 lease cap, 5-tool MCP surface |

- **Out of scope:** compromised host/kernel/admin; operator processes reading `daemon.json`/`--config` or writing `cache.db`.
- **Also out of scope:** proxy/tunnel port exposure, side channels beyond digest compare, deliberate same-account CPU/disk/lease exhaustion, or model correctness.

## 2. Trust boundary and assets

| Asset | Location | Protection |
| --- | --- | --- |
| Tokens | `daemon.json` or `--config` | Runtime digests only; `daemon.json` `0600` on Unix; `--config` ACLs are operator duty |
| Keys | `--config` `encryption.keys` | Plaintext hex in file (protect ACL); RAM while open; `KeyRing` `Debug` ids only |
| Values | L1 RAM; SQLite inline or `blobs/` | Process isolation in L1; AEAD ciphertext (`encoding=1`) or plaintext (`encoding=0`) in L2 |
| Metadata | `meta_json`, `generations` | Plaintext and outside AAD; protect `<cache>` |
| Quarantine | `<cache>/quarantine/` | `0600` `create_new` on Unix; `.json` metadata plaintext; payload plaintext if `encoding=0` (§9) |
| Launch/log files | `daemon-mode.json`, locks, auto log | `daemon-mode.json` no secrets (`0600` temp); locks/`daemon-auto.log` default umask (no secrets) |

Unix perms: `cache_dir`/`blobs`/`quarantine` `0700` on open (chmod error fails `open`); DB/WAL/SHM, `cache.lock`, blobs, quarantine files `0600` best-effort; `<home>` `0700` **best-effort**; `daemon.json`/`daemon-mode.json` `0600`.

Windows daemon sets no DACLs: `<home>` and files inherit parent ACLs (a shared parent like `C:\Users\Public` exposes tokens - audit §4.5).

## 3. Authentication and authorization

### 3.1 Modes

- **Generated-token mode (no `--config`):** `local-admin` (`["*"]`, `admin: true`) gets a random 64-hex token in `daemon.json` (written atomically after bind).
- **Config mode:** tokens come only from config `principals`; `daemon.json` omits `token`. Empty/omitted `principals` -> all `/v1/*` 401 (`/health` 200).

### 3.2 Token handling

- All `/v1/*` need `Authorization: Bearer <token>` (`/health` open). Bad token -> 401 `unauthorized` (`WWW-Authenticate: Bearer`) after bounded unbuffered drain (§8); never reflected.
- Runtime `Principal` holds SHA-256 digest only; `find_principal` constant-time compares all digests without early exit. Rotation = config edit + restart.
- Config `token` bytes must all be in **`0x21..=0x7e`** (no space/controls/DEL/non-ASCII), unique by digest. Errors name principal `name` only.
- `DaemonInfo` `Debug` shows `token: Some("<redacted>")`/`None` (JSON keeps token). `Principal` and `ConfiguredPrincipal` `Debug` redact tokens.

### 3.3 Scopes

Scopes: `"*"`, exact namespace, or `<prefix>/*` (matches `<prefix>/...`, not bare `<prefix>`). `admin: true` bypasses scope (not namespace syntax).

Keyed order (`get`, `set`, `delete`, `invalidate`, `lease/acquire`):
1. Auth (401) -> body limit (413 `too_large`) -> `parse_json_strict` (duplicate keys any depth, non-object, bad JSON -> 400).
2. `validate_namespace` (400 even out of scope).
3. Scope **before** unknown-field, key, compact-size, JCS, TTL, or base64 checks:
   - Out-of-scope `get` -> 200 `{"state":"miss"}` early, no core call.
   - Out-of-scope writes/`delete`/`invalidate`/`lease/acquire` -> 403 `forbidden` without JCS (`forbidden` and `errors` + 1).

Admin routes need `admin: true` (403): `prune`/`stats`/`shutdown` pre-body, `erase` after JSON before `namespace`; `lease/release` needs auth only. Default MCP uses admin token (§12).

### 3.4 Client token pairing and transport safety

For Python, TypeScript, Rust `CacheClient`, and CLI `--url` (MCP in §11):

- **Loopback HTTP only (all four, incl. `daemon.json`):** `http://127.0.0.1`, `localhost`, or `[::1]` (port 1..=65535, default 80), no userinfo/path/query/fragment; else local `invalid_input` pre-network.
- **Token pairing (all four):** borrow `daemon.json` token only if its `url` matches base URL (`/` trimmed).
  Explicit/`AGENTCACHE_URL` URL without explicit/env or matching file token fails locally `invalid_input` pre-network (Python `status=0` init, TS `status=0` lazy, Rust `status=None`, CLI exit 1).
- Home tokenless `daemon.json` (no override): Python/TS omit `Authorization` (401); Rust/CLI local `invalid_input`.
- **Redirects never followed with credentials:** Python `http.client` and Rust TCP never follow; TS `fetch` `redirect: "manual"`. Targets unfetched.
- **Restart recovery (Python/TS only):** re-read `daemon.json` once (retry once on change) on `connection_error` (discovery URL) or 401 (discovery token); switch URL only for discovery URLs. Rust/CLI never re-read (§13).
- Python/TS locally reject empty `invalidate` and `NaN`/`Infinity` (`status=0`); Rust gets server 400 on `[]`.

## 4. Freshness and staleness

- Fresh-only is default (`allow_stale=false` everywhere). Generation-invalid entries are never served, even inside TTL.
- Stale needs write `stale_ms > 0` (`<= max_stale_ms`, default 1 day) and read `allow_stale=true`, only before `stale_until_ms` and until invalidation/erase/overwrite.
- Avoid `allow_stale` for auth, balances, health/finance, secrets, or prompts. `expected_version` delete is a guard, not CAS `set` (§6.1).

## 5. Encryption at rest

### 5.1 What is encrypted

- With key ring: XChaCha20-Poly1305 per write (24-byte nonce, 16-byte tag, `encoding=1`, `key_id`/`nonce`). Reads use row `key_id`; writes `active_key_id`. Unique `e-<32-hex>.blob` names.
- Without key ring: plaintext (`encoding=0`), blobs `<sha256-hex>.blob` deduplicated (equality visible). Legacy `encoding=0` rows stay readable with a key ring until rewritten.
- **AAD:** `"agentcache.aead.v1"` + `0x00` + u32-LE length-prefixed `namespace`, `disk_id`, `version`, `key_id`. Moving ciphertext across these fails AEAD. `meta_json` is outside AAD.

### 5.2 What remains plaintext

- Plaintext always: namespace, `disk_id`, `key_hash`, `version`, timestamps, sizes, `content_type`, `persisted`, `tags`, `subjects`, `provenance`, `generations`.
- Plaintext SHA-256 `checksum` allows offline confirmation guesses on low-entropy data; quarantine `.json` metadata is plaintext (payload rule §9).
- WAL/SHM and backups share these properties (`secure_delete` off leaves free-page plaintext; §6.2).

### 5.3 Without encryption

- `auto` + `restricted` -> memory-only (`persisted: false`, never `disk.save`); `disk` + `restricted` -> **422 `policy_violation`**. Other sensitivities persist unencrypted.
- Memory-only `set` must fit L1 (`max_memory_bytes > 0`, value `<= max_memory_bytes`) else **422 `policy_violation`** pre-L1/disk; never admission-dropped.
- Admitted memory-only `set` runs `disk.delete` first (`mutation_lock`) to remove older row; error fails closed 500 `storage_error` with L1 unchanged.

### 5.4 Configuration and key rotation

Keys are 64 hex chars (32 bytes) in `encryption.keys` (`active_key` must exist). Rotation (config + restart):
1. Add new key id/hex key and keep old keys in `keys`; set `active_key` to new id.
2. Restart daemon: writes use `active_key_id`, reads use row `key_id`.
3. Rewrite/erase old-key rows, remove old keys from `keys`, then restart. Missing `key_id` -> corruption (quarantine + row delete + `miss`).

HTTP-restart rotation was audit-verified (§13). Keys stay in RAM (no KMS/zeroization); `--config` holds plaintext hex.

### 5.5 Database encryption-mode guard

- `meta.encryption_mode` (`"none"`/`"enabled"`): keyring `open` sets `"enabled"` permanently (never reverts); `encoding=1` rows also flag encryption.
- Keyless `open` checks DB **before** WAL/schema, `recover()`, or writes, strictly read-only (`immutable=1` when WAL absent/empty; no WAL/SHM created).
- `encryption_mode == "enabled"` or any `encoding=1` row -> `PolicyViolation` (`policy_violation`) from `open` - no row quarantine/delete, no plaintext write.
- `serve` exits non-zero (`policy_violation` stderr, no token) **before bind and metadata files**: process exit, not HTTP 422. Clients see connection/MCP failure.
- Checks key ring presence, not key correctness (wrong keys pass `open`, fail AEAD on `load`). Backstops MCP auto-start (§11).

## 6. Deletion, erasure, and generation barriers

### 6.1 Operations

| Operation | Effect | Evidence |
| --- | --- | --- |
| Key `delete` | `expected_version` checks L1 `current_version` first (gen-valid fresh/stale window any `allow_stale`; expired/invalid L1 removed, never match). L1 beats disk else disk `version` (unfiltered by expiry; error -> 500). Match -> `disk.delete` + `l1.remove` (error keeps L1); mismatch `false`. | Core `delete` tests, Suite A |
| Tag invalidate | Non-empty `tags` (HTTP 400 empty). Persist `gen+1` before memory per tag under `barrier`+`mutation_lock`; purge invalid L1; rows stay. | Suite B tag barrier, core tests |
| Subject erase | Admin; `bump_subject` each, purge invalid L1, `disk.delete_subjects` (rows, blobs, quarantine purge). | Suite A; barrier in audit |
| Namespace erase | Admin; `bump_namespace` (`ns`, `"*"`), `l1.purge_namespace`, `disk.delete_namespace` (rows, blobs, quarantine purge). | Suite A; barrier in audit |
| Lease invalidation | Tag/subject/ns bump in namespace -> held lease `set` 409 `lease_invalid`, stores nothing. | Suite B (tag), daemon tests |
| Prune | Admin; L1 expired/invalid + exact `u64` `prune_expired` past both windows (`mutation_lock`, no `barrier`). | Suite A, CLI tests |

### 6.2 What deletion does and does not guarantee

- Generation bumps persist **before** memory updates; applied bumps survive later failure. Erase `erased_entries`/`entries_erased` count **disk rows only** on full success.
- Tag invalidation deletes no rows/quarantine (space reclaims on overwrite, `prune` past TTL+stale, erase, or eviction). `recover()` keeps expired rows.
- **Late-owner `set`:** under `barrier` then `leases` reads `leases.get` without purge/expiry check. `Valid` (`lease_id`, owner, `disk_id`, `generations` match) passes **even past `expires_at_ms`**.
- **409 `lease_invalid`:** `Invalid` (missing/consumed/purged/replaced id, wrong owner) removes **no** record (never another's). `StaleSnapshot` -> `remove_if_matches` id. Store error keeps lease; success removes exact id.
- **Grace:** `purge_expired` removes only `now > expires_at_ms + max(lease_ms, 60_000)` on `acquire`/`release`/`stats` (never `set`). Minimum retention, **not a `set` cutoff**: unpurged unreplaced expired records pass.
- **Replacement/release:** `acquire` on expired record overwrites it with new `lease_id` under the same `barrier` lock as lease-backed `set` (fences old id, even in grace). Owner `release` removes own grace-expired record (`true`), never another's.
- **Strict fencing:** `barrier` covers lease check through `cache.set`, `lease/acquire` cache read and replacement, and `invalidate`/`erase`. Once a replacement `acquire` returns, an old holder's `set` has already finished and can never commit afterwards; later old-id `set`s get 409 without removing the new lease.
- Leases are advisory (`set` without `lease_id` and core `set` ignore them), RAM-only (cleared on restart, gens persist), non-reentrant. Client budgets: §8.
- **Remanence:** SQLite free pages (`secure_delete` off), WAL, filesystem/SSD blocks, and backups are outside guarantee - `erase` is not forensic wipe (quarantine §9).

### 6.3 In-process Rust usage caveat

- Core `set`/`delete` use `mutation_lock` in-process but ignore daemon leases. `cache.lock` allows one store owner; coordinate across processes via daemon leases.

### 6.4 L2 quota eviction does not evict L1

- Quota eviction removes disk rows only; fresh L1 (`persisted: true`) keeps serving (triage-deferred). Bound RAM via `max_memory_bytes`; oversized disk rows skip L1.

## 7. Provenance, trust, sensitivity, and cache poisoning

- `provenance` is metadata; only `restricted` + encryption off changes persistence (§5.3). `trust` does not alter auth or serving.
- **Cached values are untrusted data** (may hold prompt injection or tool syntax). MCP labels them untrusted and adds no instructions; hosts must isolate values from instructions.
- Segment trust domains into separate namespaces/principals; check `provenance` before prompt use.
- **Poisoning resistance:** scopes gate writes; JCS/schema/domain-separated keys; dup keys rejected; fresh `version` per write; `expected_version` checks L1 first; generations override freshness.
- **Integrity limits:** AEAD + AAD protects payload and placement only with encryption on. Plaintext SHA-256 `checksum` is forgeable by a file writer.
- `meta_json` and `generations` are outside AAD: DB-write access allows timestamp rollback or tag/subject/generation edits (read at `open`). Out of threat model (triage-deferred).

## 8. Limits, quotas, and availability

| Limit | Default | Enforcement |
| --- | --- | --- |
| `max_entry_bytes` | 16 MiB | Over value cap -> 413 `too_large` |
| `max_ttl_ms` / `max_stale_ms` | 7 days / 1 day | Bad bounds -> 400 (`max_stale_ms` 0 ok) |
| `max_memory_bytes` | 64 MiB | L1 budget (`0` off). Memory-only unfit -> **422 `policy_violation`**; oversized disk rows skip L1 |
| `max_tags` / `max_subjects` | 32 each | Pre-dedup count over -> 400 |
| `max_disk_bytes` / `namespace_quotas` | 1 GiB / none | Expired then FIFO `created_at_ms` L2 eviction; unfit incoming -> **507 `quota_exceeded`**; smallest matching bound |
| Bodies (413 `too_large`) | `set` / key-only / small | `set` `ceil(max_entry_bytes*4/3)+1 MiB` (cap 64 MiB); key-only 1 MiB; small 128 KiB (endpoint lists in [protocol.md](protocol.md) §1; post-auth) |
| Pre-JCS / JCS cap | 128 KiB / 64 KiB | Streaming compact `to_writer` cap -> **413 `too_large`** pre-JCS; JCS >64 KiB -> **413 `too_large`** (not 400) |
| Strict JSON / `tags` | `parse_json_strict` | Duplicate keys any depth or non-object -> **400**; `invalidate` empty `tags` -> **400** |
| `lease_ms` / leases | 30,000 (`1..=300000`) / 10,000 | Bad `lease_ms` -> 400; `MAX_LEASES` unexpired only (grace excluded); `hit`/`wait` 200 at cap; create at cap -> **429 `rate_limited`** |

Failure and availability rules:
- **Reads fail open:** disk `Err` -> `disk_errors`+1 `miss`; quarantine `Ok(None)` -> `miss` (no `core.disk_errors`); identity mismatch -> best-effort row delete + `miss`.
- **Writes fail closed:** 500 `storage_error` on disk error, L1 unchanged on save/delete failure. Full quota returns 507, never evicts incoming entry.
- **Async/locks:** cache/disk calls run in `tokio::task::spawn_blocking` (SQLite waits do not starve async workers or lock-free `/health`). `leases` mutex never across `cache.set`.
- **401 and quarantine bounds:** 401 drains body unbuffered (`max(set limit, 32 MiB)` cap, 5 s; incomplete adds `Connection: close`). Quarantine <= 128 `.json` (+ `.blob.bin`) outside `max_disk_bytes`.
- **Shutdown:** admin shutdown, Ctrl-C, Ctrl-Break (`ctrl_break()`), close (`ctrl_close()`), SIGTERM, or shutdown future. 5 s `GRACEFUL_DRAIN_TIMEOUT` starts **after signal** (never at server start).
  At 5 s `force_close()` yields read EOF on remaining streams and waits up to 500 ms (`FORCE_CLOSE_WAIT`) for active count 0 before unlock - partial bodies cannot wedge shutdown.
- **`wait_timeout` budget:** `wait_timeout_ms`/`waitTimeoutMs` (default 30,000) bounds acquire, sleeps, and `set` via clamped timeouts. No loader start at/after deadline (recheck before `set`); loader not preempted. Deadline -> `timeout` (`status=0`).
- **`lease_invalid` budget:** max **5 retries** (6 loader runs) in budget: Python best-effort release + `min(0.05*n, 0.2)` s sleeps; TS `10,25,50,100,200` ms sleeps (no release). Cap left budget -> `lease_invalid` (409); deadline -> `timeout` (`status=0`).
- Exclusive `try_lock` on `daemon.lock` (one daemon/home) and `cache.lock` (one store/cache dir). No general request rate limiter.

## 9. Corruption, quarantine, and recovery

- **Lazy checks on `load`:** bad `meta_json`/gens, version/encoding/kind error, bad/missing/truncated blob, AEAD/checksum/size failure. `recover()` never scans payloads.
- On corruption (never take `inner` while holding `quarantine_lock`):
  1. Under `inner` commit row delete (`subjects` cascade), unlink unreferenced blob, `corruptions` + 1 always.
  2. Take `quarantine_lock`, drop `inner`: write `.blob.bin` (if blob read) then `.json` (`create_new`, `0600`); `.json` error removes `.blob.bin`.
  3. Drop `quarantine_lock`, re-lock `inner`: `quarantined` + 1 **only if `.json` written** (`<= corruptions`). Return `Ok(None)` (`miss`).
- **Cap/accounting:** <= **128** `.json` files kept (`MAX_QUARANTINE_FILES`, oldest by filename removed with `.blob.bin`) on write and `recover()`; outside `max_disk_bytes` accounting.
- **Plaintext honesty:** `.json` metadata/`meta_json` always plaintext. `payload_hex`/`.blob.bin` hold stored bytes: ciphertext for `encoding=1`, **plaintext** for `encoding=0` or unencrypted rows.
- **Purge on delete/erase** (post-commit best-effort under `quarantine_lock`, removes `.json` + `.blob.bin`): `delete` by `namespace`+`disk_id` (even without live row); `delete_namespace` by `namespace`; `delete_subjects` by `namespace` + `meta_json` `subjects` overlap.
- **Purge gaps:** bad/unreadable `.json` skipped (bad `meta_json` skips subject purge); crash before purge leaves files. Invalidate/prune/eviction never purge.
- **`recover()` and leftovers:** runs **no selector purge** (`*.tmp`, orphan blobs, >128 `.json`, unpaired `.blob.bin` only). Leftovers **survive restart** to cap eviction (manual purge while stopped).
- **Expiry:** `recover()` keeps expired rows (`removed_expired_entries = 0`). `prune_expired(now)` filters exact `u64` `meta_json` rows past both windows (SQL columns saturate at `i64::MAX`; bad `meta_json` -> 500).
- **SQLite/open:** WAL, `synchronous=FULL`, `foreign_keys=ON`, 5 s busy timeout; `wal_checkpoint(TRUNCATE)` at shutdown. Open fails on lock, recovery error, schema > 1, bad quota scope, or keyless guard.

## 10. Logging and output hygiene

- Daemon stderr logs URL and startup errors only. MCP logs stderr only (stdout JSON-RPC only). `daemon-auto.log` appends daemon output (default umask, no tokens).
- **Redaction:** server never echoes tokens. Python/TS redact as `[redacted]` in `AgentCacheError` (`status=0` int locally). Rust `ClientError` uses `<redacted>` (`status=None` locally).
- **`Debug` redaction:** on `DaemonInfo`, `Principal`, `ConfiguredPrincipal`, config types, `KeyRing`, `ClientConfig`/`CacheClient`, `McpOptions` (`McpError` clean). `Serialize` unchanged (`daemon.json` has token).
- **CLI `get` output:** plain `agentcache get` prints `miss` and **exits 0** on miss; on hit prints UTF-8 + newline or base64 + newline. Scripts must use `--json`.
- Avoid `--token` on argv (visible in process listings); never publish quarantine or DB files in reports.

## 11. MCP safety rules

- **Allowlist:** five tools (`cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, `cache_stats`) and resources `agentcache://policy`/`agentcache://stats` only. No erase/prune/enumeration tools; stdio only.
- **Values:** omitted `value_encoding` infers `utf8` (string) or `json` (non-string), never base64 default; `content_type` overrides. `cache_get` keeps base64 `value` and adds `"text"` for UTF-8. Values are untrusted data.
- **Non-admin/resources:** non-admin `cache_stats` -> `isError: true` (intended); `agentcache://stats` errors incl. 403 -> `-32603` text error; `agentcache://policy` shows **default, not effective** limits.
- Tool errors -> `isError: true` (one text item, no `structuredContent`); bad tool/params -> `-32602`.

Canonical auto-start rules (`crates/agentcache-mcp/src/daemon.rs`; [protocol.md](protocol.md) §10 links here):
- **Explicit URL mode:** `--url` (`options.url`), or ambient `AGENTCACHE_URL` only without `--home` (`--home` overrides `AGENTCACHE_URL` even if `AGENTCACHE_HOME` set; `AGENTCACHE_HOME` alone does not).
  Token `--token` or `AGENTCACHE_TOKEN` only (never `daemon.json`, required), loopback HTTP URL check. Lazy connect (no startup probe); never auto-starts.
- **Home mode:** `--home` > `AGENTCACHE_HOME` > default; reads `daemon.json` (`AGENTCACHE_URL` ignored). Token order **`--token` > `daemon.json` token > `AGENTCACHE_TOKEN` fallback** (env never overrides file token).
- **Healthy daemon -> never spawn:** probes `/health` (2 s `PROBE_TIMEOUT`). If `"ok"` **never spawns**: verifies via `POST /v1/get` (`namespace: "agentcache-probe"`, `key: "probe"`, `allow_stale: false`, `200` ok).
- **Bad token on healthy daemon:** missing/bad token or failed probe -> `McpError` on stderr, exit non-zero, **nothing spawned**. Auto-start only on `/health` failure (`Unavailable`). Re-checks home pre-spawn.
- **Config order (pre-spawn checks):**
  1. `mcp --config` (`options.config`): must exist (`.exists()`), else fail pre-spawn.
  2. `daemon-mode.json`: bad JSON fails; non-empty `config_path` must exist. Null/empty `config_path` + `encryption_enabled: true` **refuses pre-spawn** (never unencrypted on encrypted home).
  3. `<home>/config.json` if file (when `daemon-mode.json` absent or non-encrypted without `config_path`); else 4. `None` (generated-token mode).
- **Literal-order nuance:** code's `encryption_enabled: true` refusal precedes `<home>/config.json` (spec §7 order differs) - pass `mcp --config` there. `daemon-mode.json` persists across runs.
- **Spawn:** runs `binary_path`/`current_exe` `serve --home <home>` (+ `--config`) with **no token on argv**, detached (stdin null, append `daemon-auto.log`).
- **Windows guard:** `CREATE_NO_WINDOW` and `StdHandleInheritGuard` around `spawn()` - **never remove guard** (else child holds MCP host stdout pipe open).
- **Poll/races:** polls every ~75 ms to 10 s (`daemon.json`+`/health`+probe), tolerating early child exit (losers join winner). Healthy token rejection (`auth: true`) **fails fast** (`cleanup_failed_start`); `Unavailable` polls to 10 s.
- **Cleanup:** kills+`wait()`s only our `Child` if still running (`try_wait`) - never winners. Removes `daemon.json` only if re-read `pid`/`url` match and `pid` is our child or (Linux) dead via `/proc/<pid>`. Never removes lock/mode files; daemon outlives MCP.
- **Backstop:** forced keyless start on encrypted DB hits §5.5 guard (`policy_violation` pre-bind). `daemon.json` token allows admin HTTP - protect `<home>`.

## 12. Operational recommendations

1. Set private `<home>` ACLs: verify Unix `0700` (daemon chmod best-effort); set Windows DACL explicitly.
2. Set private `--config` ACLs (`0600`): holds plaintext tokens/keys; daemon never chmods or checks it.
3. Never proxy/tunnel/forward the loopback port. Use random 32-byte tokens on a trusted machine.
4. Use config mode with narrow scopes; give agents/MCP non-admin tokens where possible.
5. Enable encryption for sensitive data; keep old keys until rewritten/erased and rehearse rotation.
6. Keep `allow_stale` off by default; use short TTLs and tag/subject invalidation for revocation.
7. Set `max_memory_bytes` independently - disk quota eviction leaves L1 intact.
8. Monitor `disk.corruptions`, `disk.quarantined`, `core.disk_errors`, `evictions`, and 429/413/507 rates (quarantine misses skip `core.disk_errors`). Scrape continuously.
9. For strict decommissioning, stop daemon and delete `<cache>` (DB, WAL, blobs, quarantine) and old keys.
10. Script with `agentcache get --json` (plain `get` exits 0 on miss). Avoid `--token` on shared argv.
11. After moving `--config`, update MCP `--config` instead of stale `daemon-mode.json` paths (fails closed).
12. Treat cached values as untrusted prompt input and keep secrets out of logs/reports.

## 13. Verification evidence and known gaps

**Evidence labels:**
- [Integration verification](verification/v0.1-integration-verification.md) and `docs/benchmarks/v0.1.md` are **2026-12-23 pre-fix snapshots** (counts historical). `docs/reviews/*-audit.md` are pre-fix findings (`triage.md` tracks fixes).
- Earlier doc-drift notes (body-limit helper, `rate_limited` in spec, `AGENTCACHE_HOME` spelling) were fixed pre-audit and are **not open**.
- **Pre-fix verified (historical build):** 401/403/scopes, encrypted canary absence + readback, `restricted` policy, 413 at 23,418,198 B, tag barrier (Suite B) and subject/namespace barriers in audits (R2).
  Audit §4.3 verified HTTP-restart rotation (R3 audit-verified) and AAD row-swap rejection; pre-fix smoke saw HTTP 507 and FIFO eviction with L1 kept (R1).

**Authored tests in tree** (run `AGENTS.md` commands with current `AGENTCACHE_BIN` for fresh counts; Python/TS live tests skip without it, `suite_c.py` defaults to release binary):
- `tests/integration/suite_c.py` (**28 tests**) `test_01`–`10`: uptime, token pairing, redirects, redaction, restart recovery, keyless home guard (`test_10`: fast exit, files unchanged, keyring reopen `corruptions=0`).
- `suite_c.py` `test_11`–`28`: MCP config/race/URL rules, encodings/`"text"`, late commit, retry storm guard, `wait_timeout`, dup keys, caps, 401 drain, shutdown, `expected_version`/memory-only, CLI/SDK.
- Rust daemon tests: `daemon_hardening.rs` (mode file, shutdown, 401 drain, limits/scope order, late leases, dup keys; Unix perms `#[cfg(unix)]`), `daemon_uptime.rs`, `server.rs` lock test.
- Disk/core tests: quarantine cap/purge/unpaired cleanup, `recover` expiry, `u64` prune, keyless guard, L1-first `expected_version`, memory-only gates, single-flight, `bump_lock`/`state`.
- MCP `tests.rs` and Suite B cover healthy-daemon no-spawn, token fail-fast, concurrent auto-start, URL/config precedence, encryption guards, and Windows pipe inheritance.

**Remaining honest gaps and deferred limits:**
1. **No live HTTP 507 in default suites:** mapping and disk `QuotaExceeded` unit-tested; pre-fix smoke saw HTTP 507, but authored suites never fill disk over HTTP.
2. **10,000-cap stress not in default gate:** pre-fix audit script `t1_leases_and_delete.py` saw 10,000 leases (~1.99 s historical), 10,001st 429, `wait` at cap; default tests do not create 10,000.
3. **No live HTTP disk-fault injection:** fail-open/fail-closed storage errors tested via core `DiskStore` mocks, not live disk faults under HTTP.
4. **Console events untested end-to-end:** `ctrl_break()`/`ctrl_close()` wired in `runtime.rs` (F-11 fix), but no default test sends real Windows console events to a child daemon.
5. **Rust client/CLI vs spec §6:** no home restart recovery (`daemon.json` re-read/retry) like Python/TS. Non-HTTP `status` is `0` (int) in Python/TS vs `None` in Rust; Rust `invalidate` uses server 400.
6. **ACL/metadata boundaries:** metadata rollback needs `cache.db` write access (deferred). Secrets need operator ACLs: Windows `<home>` DACLs inherited, `--config` unchecked, Unix `<home>` `0700` best-effort.
7. **Quarantine/remanence:** best-effort purge leaves files across restarts; `encoding=0` rows quarantine plaintext; free pages/WAL keep unencrypted bytes (§6.2, §9).
8. **Triage trade-offs:** L2 eviction keeps L1; out-of-scope `miss` hides existence; non-admin `cache_stats` `isError` vs stats `-32603`; `policy` shows defaults; manual leases exposed; MCP null-config order (§11).
9. **Minor notes:** TS `fetch` response read lacks byte cap (Python `64 MiB + 1024 B`, Rust 64 MiB). `--config` dup keys last-win (requests strict). Clean `stop` can exit 1 after unlock if WAL checkpoint is busy.
