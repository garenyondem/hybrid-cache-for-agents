# Reliability and DX sprint — triage and fix ownership

Date: 2026-12-23. Source reports: `docs/reviews/core-disk-audit.md`, `daemon-client-mcp-audit.md`, `security-audit.md`, `dx-audit.md`. Authoritative behavior after this update: `docs/v0.1-spec.md` (already amended for the contract changes below).

## Rule

Fix confirmed correctness, data-safety, security, and developer-experience bugs with the smallest change that keeps the code easy to understand. Add regression tests that fail before the fix and pass after. Do not add features outside the spec, do not relax fresh-only defaults, loopback binding, bearer auth, exclusive locks, generation barriers, or the MCP 5-tool allowlist.

## Agent work packages (non-overlapping file ownership)

### P1 — Core and disk (`crates/agentcache-core/**`, `crates/agentcache-disk/**` only)

- F-01 blob writes/cleanups/`recover` serialized under one store lock; failure cleanup removes only unreferenced blobs. Remove the unneeded preexisting-blob tracking complexity.
- F-02 timestamps: saturate SQLite integer columns at `i64::MAX` (never wrap negative), remove `prune_all`, filter preselected `prune_expired` candidates with exact `u64` timestamp comparisons from `meta`.
- F-03 `delete(expected_version)`: current L1 (generation-valid, inside fresh or stale window) takes precedence over disk; expired/invalid L1 never matches. Update tests that asserted cross-instance disk authority to spec behavior.
- Memory-only `set` (spec §3.3): must fit L1 (`policy_violation` otherwise, before touching disk) and deletes any older disk row for that key on success so stale disk values cannot resurface. Add regression tests for resurrection, L1 disabled memory-only, and restricted-auto memory-only.
- Single-flight (F-04/F-05/F-06/F-10): store the flight outcome (`Result<GetResult, CacheError>`) in `Flight` so waiters get the leader's result directly (same value/version for non-retained memory-only results; no N² cache lookups). Bounded retry: at most one retry after a failed/expired-outcome flight (at most 2 flight attempts per caller). Re-check current time so an already-expired entry is never labeled `Fresh`. Reject same-thread re-entrant calls on a key led by the same thread with `InvalidInput`. Add a private flight wait timeout (default e.g. 30s; unit tests can override internally) so hung loaders cannot block a key forever. Keep `load_attempts`/`load_coalesced` semantics per updated spec. Keep the 2-caller retry-after-error behavior working.
- Generation F-07: `bump_lock` writer mutex separate from read `state` lock; never hold `state` across `save_generation`. Keep existing partial multi-tag failure semantics (and its test) intact.
- Disk F-08: remove expired-row deletion from `recover()` (`removed_expired_entries` stays in struct set to 0 for compatibility; update docs). Quota eviction wall-clock approximation documented.
- Disk F-09/F-12 + security F4/F5 quarantine: enforce 128-record cap at runtime, remove unpaired `.blob.bin` in `recover()`, increment `quarantined` only when a record was actually written, write quarantine files outside `inner` mutex (under a separate quarantine lock after DB row deletion commits), and purge matching quarantine records on `delete`, `delete_subjects`, and `delete_namespace`.
- F-11: on identity (`key_hash`/namespace/disk_id) mismatch in core disk load, delete the bad disk row best-effort under `mutation_lock` before returning miss.
- Key F-10/F-13 + Sec F8: compute JCS once per resolve; `KeySpec` serde deserialization checks shape, raw/schema string bounds, and duplicate JSON keys in `components` (recursive visitor), without running JCS; JCS size runs in `validate()`/`resolve()` returning `TooLarge` so HTTP maps to 413 `too_large`. Update core serde test for oversized JCS to assert `validate()` fails `TooLarge`.
- F-14: validate `namespace_quotas` scope keys at `open` (`validate_namespace_scope`) -> `invalid_input`.
- Security F2 defense-in-depth: persist `encryption_mode` in `meta` (`none` default; set `enabled` when keyring present, never reverted). Also detect pre-existing encrypted rows on DBs without the key and treat mode as `enabled`. If mode is `enabled` and `config.keyring` is `None`, fail at `open` with `policy_violation` **before** `recover()` or any row operations; never quarantine/delete rows or write plaintext. Add round-trip test: write encrypted -> close -> keyless open fails -> reopen with keyring reads original values with zero corruptions.
- Security F3 Unix permissions: on Unix set `cache_dir`, `blobs/`, `quarantine/` to `0700` on open and files to `0600` best-effort.

### P2 — Protocol, daemon, Rust client (`crates/agentcache-protocol/**`, `crates/agentcache-daemon/**`, `crates/agentcache-client/**` only)

- Protocol `DaemonInfo`: manual `Debug` redacting token (Sec F9).
- Config tokens: only printable non-space ASCII `0x21..=0x7e` (Sec F7).
- `daemon-mode.json`: write `<home>/daemon-mode.json` atomically on every start (`{"version":1,"config_path":"<absolute or null>","encryption_enabled":bool}`), kept after shutdown, private permissions.
- Daemon graceful shutdown (D F-04): bounded 5s grace after shutdown signal (drop remaining server connections on timeout) then run cleanup; handle Windows Ctrl-Break (`tokio::signal::windows::ctrl_break()`). A partial-body trickle connection must not wedge `stop`/Ctrl-C.
- Daemon blocking I/O (D F-05): run `cache.get/set/delete/invalidate/erase/prune/stats` calls in `tokio::task::spawn_blocking` (clone `Arc<HybridCache>` and owned args into closure); never hold `leases` mutex across `cache.set` (validate/extract under lock, release, run set, then compare-and-remove same lease id); `/health` never locks cache/leases.
- Leases (D F-07 server side): implement late-owner completion and bounded grace retention per spec §5 (`set` with lease_id accepts an unreplaced lease record of the same caller whose generations still match even if `expires_at_ms` elapsed; acquire replaces expired records; purge expired records past grace `max(lease_ms, 60s)`). Keep cross-principal lease theft/release blocked and lease caps.
- DoS / body/auth handling (Sec F1, D F-09):
  * Per-endpoint body limits: `set` formula; key-only (`get`, `delete`, `lease/acquire`) 1 MiB; small (`invalidate`, `erase`, `lease/release`, `prune`) 128 KiB.
  * Parse JSON body once into `Value` (move fields out rather than cloning large values).
  * Scope check first from `namespace` before touching `components`: out-of-scope `get` -> miss, out-of-scope write/lease -> 403 without canonicalization.
  * Before `KeySpec`/JCS, measure `components` compact JSON with `serde_json::to_writer` into a counting `io::Write` that aborts after 128 KiB; >128 KiB -> 413 `too_large`.
  * JCS size errors from core now surface via `to_core_request` as `TooLarge` -> 413 `too_large` (do not convert `to_core_request` `CacheError` into generic `invalid_input`—only serde shape errors are 400). Add daemon test for >64 KiB JCS -> 413 `too_large`.
  * On 401 in auth middleware, drain/discard request body stream chunks (up to e.g. 32 MiB without buffering it) before returning 401 JSON so wrong-token 4 MiB uploads get clean HTTP 401 instead of TCP RST. Keep body limit checks.
  * `invalidate` with empty `tags` -> 400 `invalid_input`. Check existing tests before changing.
- Rust `CacheClient` (`crates/agentcache-client`):
  * Token pairing (D F-02): never borrow a token from `daemon.json` when resolved URL comes from explicit `base_url` or `AGENTCACHE_URL` and does not match `daemon.json`'s URL (trailing slash ignored); return clear `invalid_input` asking for token. Keep loopback URL enforcement.
  * `transport.rs` handle `1xx` interim responses (`100 Continue`, etc.) by reading the next header block until non-1xx response (D F-16). Handle `100 Continue` in tests.
  * Keep-alive connection reuse (D F-18): keep one idle `TcpStream` per client instance (guarded by a `Mutex`), send `Connection: keep-alive`, close/drop stream if server responds `Connection: close` or HTTP/1.0 without keep-alive, reconnect once if writing/reading on a reused idle stream fails before any response bytes. Never reuse a stream with unread bytes after an error. Add tests with a keep-alive mock server and daemon.

### P3 — MCP and CLI (`crates/agentcache-mcp/**`, `crates/agentcache-cli/**` only)

- `McpOptions` adds `config: Option<PathBuf>` (manual Debug redacts token; update all literals in MCP tests); CLI `mcp` adds `--config`. Auto-start passes `--config` resolved per spec §7 from options > `daemon-mode.json` > `<home>/config.json` > none, refusing encrypted home without resolvable config.
- MCP discovery/auto-start rewrite (keep simple, preserve Windows `StdHandleInheritGuard` verbatim and `CREATE_NO_WINDOW`):
  * Explicit URL = `--url` only (plus `AGENTCACHE_URL` when `--home` is not supplied). Explicit URL never auto-starts.
  * Home mode reads `<home>/daemon.json` directly; never lets `CacheClient::discover` see `AGENTCACHE_URL`.
  * If `/health` on the recorded URL succeeds: a daemon is running—never spawn another. Authenticate with token override (`--token`/`AGENTCACHE_TOKEN`) else `daemon.json` token via non-mutating `get` probe on namespace `__agentcache_probe__`. On auth failure return clear Fatal error (do not start replacement daemon).
  * Only auto-start when `/health` on recorded URL fails (or no `daemon.json`). Poll until 10s deadline even if spawned child exits early (concurrent `mcp` starters lose `daemon.lock` and must connect to the winner—fixes 75% failure rate). Ignore `AGENTCACHE_URL` during home polls. On timeout kill spawned child only if still this process's child and no healthy daemon responds; remove stale `daemon.json` when no healthy daemon responds and its recorded PID is not alive.
  * Add/extend tests: 4 concurrent MCP processes or simulated concurrent auto-starts on one home all succeed; encrypted home with `daemon-mode.json` auto-starts with its config; encrypted home with missing config file refuses without touching data; `AGENTCACHE_URL` dead port + `--home` ignored and does not trigger self-sabotage; stale tokenless `daemon.json` from dead daemon recovers when running `--config` or starts default on previously default home; wrong token against running daemon fails clearly without spawning.
- MCP tools (`tools.rs`): `value_encoding` omitted -> infer `utf8` for string `value`, `json` for non-string; explicit `base64` still decodes base64. `cache_get` `structuredContent` adds top-level `"text"` when value bytes are valid UTF-8 (keep `entry.value` base64 unchanged). Input schemas describe key choice with `anyOf` `[{"required":["key"]},{"required":["schema","components"]}]`; remove `maxLength` schema values that disagree with UTF-8 byte limits on provenance strings (runtime still validates). Update MCP unit tests and `crates/agentcache-mcp/README.md`.
- CLI (`crates/agentcache-cli`):
  * Global `--url` flag (`--url` > `AGENTCACHE_URL` > `daemon.json`) passed into `CacheClient::discover`.
  * `mcp --config` passes `config` into `McpOptions`.
  * `stop` idempotent when discovery fails or `/health` unreachable: print `daemon not running` and exit 0; when daemon is reachable, call shutdown—401/403 remains exit 1 (preserves wrong-token test).
  * `doctor` checks real lock state using `File::try_lock` on `daemon.lock` (unlocked immediately if acquired) and cross-checks with health; format paths with `PathBuf::join` + `.display()`.

### P4 — Python client (`clients/python/**` only)

- Transport: use stdlib `http.client.HTTPConnection` persistent keep-alive connection with a lock (reconnect once on stale-socket disconnect before response; close on `Connection: close`/HTTP/1.0 or on error). Never follow redirects (HTTPConnection does not follow them—do not add redirect logic). Enforce loopback HTTP URL only (`http://127.0.0.1`, `http://localhost`, `http://[::1]`). Validate single consistent `Content-Length` when present and bound responses. `timeout` seconds `> 0`.
- Discovery, token pairing, restart recovery, and redaction per spec §6 shared rules (`AGENTCACHE_URL`/`AGENTCACHE_TOKEN`, never borrow token from mismatched `daemon.json`, re-resolve once on `connection_error` or discovered-token 401). Redact token in server error messages.
- Local validation and keys: sentinel `_UNSET` for `components` (`schema` requires explicit `components`, `components=None` explicit allowed); local `invalid_input` `AgentCacheError(status=0)` for bad key/ttl/components/tags/provenance; `invalidate` non-empty; reject NaN/Infinity. No serde `expected u64` leakage for locally-checkable errors.
- `get_or_load`: add `content_type` keyword, MIME-pattern tuple check (`('a','b')` stays JSON, `('x','text/plain')` wrapper), `loaded: bool` on `GetResult` (True only when this call ran loader and stored; False on lease hit; also False on `get`), enforce `wait_timeout_ms` across HTTP calls, bounded backoff retries on `lease_invalid`.
- Models and packaging: `py.typed` + `[tool.setuptools.package-data]`; `builtins.bytes` type annotation fix; `SetResult.entry: EntryMeta`; recursive JSON-safe `to_dict()` and `to_wire()` on `_ModelMapping`; update `clients/python/README.md`. Update unit tests expecting `ValueError` to expect `AgentCacheError` per spec, and add new unit + live tests.

### P5 — TypeScript client (`clients/ts/**` only)

- Config/discovery/transport: loopback HTTP URLs only; `redirect: "manual"` or `"error"` (never follow redirects with credentials); `AGENTCACHE_URL`/`AGENTCACHE_TOKEN` parity; explicit URL token pairing rule (never borrow from mismatched `daemon.json`); one-time re-resolve on `connection_error`/discovered-token 401; token redaction in error messages/stacks.
- Value types and wrappers: `set` value and `Loader` accept `unknown` so `interface Answer` compiles; `withContentType` returns a branded wrapper (non-enumerable symbol/class) and plain `{value, contentType}` JSON objects are cached as JSON (update unit tests to use `withContentType`); reject `NaN`/`Infinity`/unsupported JSON values (`invalid_input`); default string content type `"text/plain; charset=utf-8"`.
- `stats()`: return wire snake_case object directly (no camelCase duplicates) with accurate wire-field interfaces for `CoreStats`/`DiskStats`/`ServerStats` (verify against `crates/agentcache-core/src/stats.rs` and `agentcache-protocol/src/wire.rs` ServerStats). Update unit test fixtures and `clients/ts/README.md` (suite A expects snake_case `encryption_enabled`, `blob_files`).
- Exported option interfaces: camelCase only (remove snake_case fields from public interfaces; keep runtime tolerance for JS via internal types); `SetOptions`/`GetOrLoadOptions` require `ttlMs` in TS type.
- `getOrLoad`: enforce `waitTimeoutMs` across HTTP calls and loader start; bounded `lease_invalid` retries (max e.g. 5 retries within deadline) with small backoff (25–200ms) so an always-409 mock cannot trigger >20 loader calls; clear error codes. Keep `loaded` semantics.
- Packaging: `prepack` build with cross-platform clean `dist` (`node -e "fs.rmSync('dist',{recursive:true,force:true})" && tsc -p tsconfig.json`), `files: ["dist"]`, `sourceMap: false`, `declarationMap: false`; rebuild `dist` cleanly and verify `npm pack --dry-run` contents.
- Update tests (including interface compilation fixtures) and `clients/ts/README.md`.

## Items intentionally deferred (documented, not silent bugs)

- L2 quota eviction leaving still-fresh L1 entries (layered cache behavior).
- Non-admin `cache_stats` 403 and out-of-scope `get` returning miss (intended non-disclosure/admin rules).
- CLI plain-text `get` human format adding newline (use `--json` in scripts, documented in README).
- Metadata rollback editing requiring DB file write access (outside local threat model); ciphertext row-swap is already rejected by AEAD (verified).
- Package renames for PyPI (`agentcache` on PyPI is an unrelated product; README warns and shows local path/PYTHONPATH only).
- Manual lease methods kept for advanced callers, de-emphasized in docs.
