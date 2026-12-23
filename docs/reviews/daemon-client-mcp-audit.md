# Daemon, leases, clients, MCP, and CLI reliability audit

Date: 2026-12-23. Scope: `agentcache-daemon`, `agentcache-client`, `agentcache-protocol`, `agentcache-mcp`, `agentcache-cli`, the Python and TypeScript clients, and daemon-facing core lease/`expected_version` paths. Contract reference: `docs/v0.1-spec.md` sections 5–8, `AGENTS.md`, and `docs/protocol.md` (plus official MCP `2026-07-28` specification pages where noted).

The audit was read-only on product code and repository tests. Test scripts ran from `C:\Users\garen\AppData\Local\Temp\opencode\agentcache-audit\`. Only this report was added to the repository. `npm run test:built` regenerated `clients/ts/dist/`; all four files match a clean build of the unchanged `src/index.ts` (`index.js` and `index.d.ts` SHA-256 identical, source maps identical modulo relative source path).

Environment: Windows (`win32`), 16 logical processors, Python 3.13.14, Node v26.15.1, `tokio 1.55.0`, debug binary `target\debug\agentcache.exe` (`cargo build -p agentcache-cli`). Windows default TCP settings on this host: ephemeral port range 49152–65535 (16,384 ports), `TcpTimedWaitDelay` unset (default 120 s).

## 1. Executive summary

All existing test suites pass, including with a live daemon. The suites do not cover several failure and restart paths below.

Confirmed findings, ranked by severity:

| ID | Severity | Finding | Type |
| --- | --- | --- | --- |
| F-01 | High | MCP auto-start after a config-mode daemon crash starts `serve` without `--config`, drops encryption/ACLs, quarantines encrypted rows as corrupt, and leaves the starting MCP client failing 401 | Confirmed bug |
| F-02 | High | Explicit `base_url` / `AGENTCACHE_URL` without a token borrows the admin token from `daemon.json` and sends it to that different origin; Python and TypeScript also allow non-loopback URLs | Confirmed bug (credential exposure) |
| F-03 | Medium-High | Python `urllib` follows cross-origin `302` redirects, forwards `Authorization` to the redirect target, and converts `POST` to `GET` | Confirmed bug (credential exposure) |
| F-04 | High | One stalled or partial-body HTTP request blocks graceful shutdown indefinitely; `agentcache stop` exits 0 while the daemon, `daemon.json`, and locks stay active | Confirmed bug |
| F-05 | High | Synchronous SQLite calls and `std::sync::Mutex` locks run on tokio worker threads and starve `/health` and L1 cache hits during storage stalls | Confirmed bug |
| F-06 | Medium-High | `expected_version` delete trusts the disk version while `get` serves L1: it can delete a newer version and refuse the current version; `memory` writes over persisted keys resurrect old disk data | Confirmed bug (spec §3.6 violation) |
| F-07 | Medium | TypeScript `getOrLoad` retries `lease_invalid` with zero backoff and no count cap (measured 1,375 loader runs in 500 ms); ignores lease expiry; maps expiry to `timeout` | Confirmed bug / hazard |
| F-08 | Medium | `wait_timeout_ms` is ignored on the first lease acquire and acquired path in both SDKs; Python caps `lease_invalid` retries at 1 and raises inconsistent codes (`lease_invalid` with `status=409` or `None`) instead of documented `timeout` | Confirmed bug / doc divergence |
| F-09 | Medium | `auth_middleware` returns 401 before draining the request body; large uploads get TCP resets and clients report `connection_error` instead of `401 unauthorized` | Confirmed bug |
| F-10 | Medium | MCP auto-start failure handling misclassifies stale tokenless `daemon.json` (or `AGENTCACHE_URL` without token) as fatal and refuses to auto-start; with `AGENTCACHE_URL` set, auto-start kills a healthy spawned daemon after 10 s and leaves a stale `daemon.json` | Confirmed bug |
| F-11 | Medium-Low | Windows `CTRL_BREAK_EVENT` (and `CTRL_CLOSE_EVENT`) is not handled; Ctrl-Break kills the daemon uncleanly (`0xC000013A`) and leaves `daemon.json` behind | Confirmed lifecycle gap |
| F-12 | Medium-Low | `doctor` reports `ok=true` (exit 0, `daemon.running=true`, `lock.state="held"`) for a dead home when its stale URL answers `/health` and `daemon.lock` exists on disk | Confirmed bug |
| F-13 | Medium-Low | `AGENTCACHE_TOKEN` and `AGENTCACHE_URL` are ignored by the Python and TypeScript `CacheClient` classes | Interface inconsistency (`AGENTS.md` vs SDKs) |
| F-14 | Medium-Low | Client response handling diverges: TypeScript accepts corrupt base64 and wrong size/checksum; non-envelope fallback codes differ from `agentcache_protocol` in Python/TS; truncation codes differ; Python treats `fresh` without entry as `miss` and accepts conflicting `Content-Length` | Confirmed inconsistencies (partly intentional leniency) |
| F-15 | Medium-Low | Python and TypeScript do not redact the bearer token from server error messages despite docstrings and READMEs promising no token in messages | Confirmed doc/security-hygiene bug |
| F-16 | Low | Rust HTTP transport ignores the response after a `100 Continue` header block and reports `invalid_input (HTTP 100)` | Confirmed parser bug (not triggered by own daemon) |
| F-17 | Low | MCP tool `inputSchema` omits the key requirement and uses character `maxLength` where runtime enforces UTF-8 byte limits | Confirmed schema/runtime mismatch |
| F-18 | Low-Medium | Rust `CacheClient` and Python `urllib` force `Connection: close` per request (measured +1,833 TIME_WAIT sockets per 2,000 requests); sustained rates above ~136 req/s exhaust Windows ephemeral ports over 120 s | Confirmed resource risk / transport tradeoff |

Section 5 lists verified design tradeoffs and behaviors that match the specification, including items the audit prompt flagged as questions.

## 2. Baseline verification

Commands run before and after probing (product code unchanged):

1. `cargo build -p agentcache-cli` — succeeded (`Finished dev profile ... in 0.11s`).
2. `cargo test --workspace` — all pass: 300 unit/integration tests and 7 doc tests passed, 0 failed.
3. Python live tests: `AGENTCACHE_BIN=D:\Projects\hybrid-cache-for-agents\target\debug\agentcache.exe python -m unittest discover -s tests -v` in `clients/python` — 37 tests passed, 0 skipped.
4. TypeScript tests: `npm run typecheck` (pass) and `AGENTCACHE_BIN=... npm run test:built` in `clients/ts` — 30 passed, 0 skipped (built suite covers live daemon).
5. Black-box suites (with `AGENTCACHE_BIN` pointing at debug `agentcache.exe`):
   - `python tests/integration/suite_a.py` — `total=54 passed=54 failed=0`, `RESULT: PASS`.
   - `python tests/integration/suite_b.py` — `Summary: 29 run, 29 passed, 0 failed` (`RESULT: PASS` semantics via exit 0).

Why suites miss these bugs: suites test happy-path leases, lease holder crash before expiry, tag invalidation on tagged data, generated-token stale `daemon.json` (`suite_b.py:1523` writes `token` into the fake stale file), and config-mode MCP only with a live config-mode daemon or fatal missing token (`suite_b.py` `test_mcp_fails_cleanly_when_daemon_cannot_start`). They do not test memory-only writes over disk-persisted keys, config-mode crashes followed by MCP auto-start with `--token`, `AGENTCACHE_URL` during auto-start, partial-body clients during shutdown, or disk stalls while `/health` runs.

Process isolation: every probe daemon used a unique home under `...\Temp\opencode\agentcache-audit\` and port `0` (or a free port reserved for a specific test). All daemons and mock servers were stopped in `finally` blocks. After testing, a process check confirmed zero remaining debug `agentcache.exe` processes and zero remaining audit scripts. One pre-existing user daemon remained running and was not touched: PID 12264, `target\release\agentcache.exe serve --home C:\Users\garen\.agentcache`.

## 3. Severity guide

- **High**: data loss/corruption, credential exposure to an unintended origin, or loss of service availability (health checks and shutdown hang indefinitely).
- **Medium**: broken spec invariants, wrong error contract under realistic faults, retry storms that multiply expensive loader calls, or restart paths that strand callers.
- **Low**: edge-case protocol/schema mismatches or environment-dependent failure modes with narrow triggers.

## 4. Confirmed findings

All temporary scripts referenced below are in `C:\Users\garen\AppData\Local\Temp\opencode\agentcache-audit\`. Run any script from that directory (for example `python -u C:\Users\garen\AppData\Local\Temp\opencode\agentcache-audit\t6_mcp_autostart.py`).

---

### F-01 (High) — MCP auto-start after config-mode crash boots an unconfigured daemon, destroys encryption/ACL protection, loses encrypted data, and 401s itself

**Type**: Confirmed bug.

**Root cause**:
- `crates/agentcache-mcp/src/daemon.rs:178-184` (`auto_start_args`) hardcodes `["serve", "--home", home]`. MCP cannot pass `--config`. `McpOptions` has no config field and `agentcache mcp` has no `--config` flag (`crates/agentcache-cli/src/main.rs:105-110`).
- `crates/agentcache-mcp/src/daemon.rs:146-164` (`connect_discovered`) checks only unauthenticated `GET /health` (`daemon.rs:154`) and returns `Ok(client)` without checking that the daemon accepts the client's token.
- `crates/agentcache-mcp/src/daemon.rs:261-263` calls `connect_discovered(home, token_override)` during auto-start. `CacheClient::discover` (`crates/agentcache-client/src/client.rs:115-124`) prefers `token_override` over `daemon.json`'s token forever.
- Without `--config`, `runtime.rs:115-120` generates a new random `local-admin` token and writes it to `daemon.json`, while `config.rs:133-142` applies default limits, `keyring: None` (no encryption), and one wildcard admin principal.

**Evidence**: `t6_mcp_autostart.py` section E.
1. Start daemon with `--config` (`encryption.enabled: true`, key `k1`, `max_entry_bytes: 4096`, principals `admin` token `enc-admin-secret-token` and `bob`).
2. Store a `restricted` entry with `persistence="auto"` — HTTP 200 `persisted=True`, `get` state `fresh`.
3. Kill the daemon (`proc.kill()`). `daemon.json` remains without `token`.
4. Start `agentcache mcp --home <home> --token enc-admin-secret-token`.
5. Then run a second MCP without `--token` and read stats over HTTP.

Observed output:
```text
before crash: encrypted set HTTP 200 persisted=True, get state=fresh, daemon config had encryption=true and principals admin+bob
MCP started OK (server/discover resultType=complete), but cache_get -> isError=True text=unauthorized (HTTP 401): missing or invalid bearer token
auto-started daemon.json now has a token (generated mode!): True; MCP is using OLD token 'enc-admin-secret-token' instead of new generated token
Second MCP (no --token) uses new generated admin token: cache_get isError=False structuredContent={'state': 'miss'}
DISK STATS AFTER READ ON UNCONFIGURED AUTO-STARTED DAEMON: corruptions=1 quarantined=1 encryption_enabled=False entries=0
```
The encrypted entry was permanently removed from the active cache database and quarantined. Existing repository test `crates/agentcache-disk/tests/disk_encryption.rs:111-130` confirms why: opening an encrypted store with `keyring: None` treats encrypted rows as corrupt on `load` (`corruptions=1, quarantined=1, entries=0`). Also observe that anyone who can read `daemon.json` now holds a wildcard admin token on a home that previously enforced config principals.

**Smallest KISS fix**:
1. Do not auto-start on a home that has (or had) a config-mode daemon when MCP has no explicit `--config` support. In `resolve_client`, when discovery file exists but has no `token` and health check fails (or is unreachable), return a clear `McpError`: start the daemon explicitly with `agentcache serve --home <home> --config <file>` (or pass `--token` if a daemon is already running). Never spawn `serve` without `--config` on a home with an existing config-mode marker.
2. In `auto_start_daemon`, verify authenticated connectivity before returning `Ok(client)` — for example call `POST /v1/get` (any valid principal gets 200, bad token gets 401) in addition to `/health`. If `/health` is 200 but authenticated call returns 401, keep polling or fail rather than returning an unusable client.
3. Longer-term complete fix (only if config-aware auto-start is desired): add `config_path` to `McpOptions` and `--config` to `agentcache mcp`, pass it to `auto_start_args`, and persist a non-secret hint (or rely on explicit operator invocation) — KISS for v0.1 is option 1: refuse auto-start when config-mode state is detected.

**Regression test**: Black-box test in `tests/integration/suite_b.py` (and unit test for `connect_discovered` with fake server):
- Start config daemon with encryption and two principals; write `restricted` entry; `kill()` daemon.
- Run `agentcache mcp --home <home> --token <cfg-token>` with a probe request; assert MCP exits non-zero with a clear message, does not spawn a replacement `serve`, leaves `daemon.json` unchanged, and leaves `corruptions == 0` when the original config daemon restarts and reads the entry back intact.

---

### F-02 (High) — Clients send the home `daemon.json` admin token to an unrelated explicit `base_url` / `AGENTCACHE_URL` origin

**Type**: Confirmed bug (credential exposure). Affects Python, TypeScript, Rust `CacheClient` (so CLI and MCP too).

**Root cause**:
- Rust: `crates/agentcache-client/src/client.rs:87-91` reads `daemon.json` whenever either URL or token is missing. Lines `120-124` then fill `token` from `info.token` even when `url` came from an explicit `base_url` argument or `AGENTCACHE_URL` (`client.rs:93-96`). Rust `parse_loopback_url` restricts the URL to loopback HTTP (`config.rs:93-197`), so Rust leaks to any local loopback listener.
- Python: `clients/python/agentcache/client.py:238-256` independently picks `base_url` (from explicit arg, else discovery) and `token` (from explicit arg, else `discovered["token"]`). Lines `258-264` accept any `http://` or `https://` host, including remote non-loopback hosts.
- TypeScript: `clients/ts/src/index.ts:1063-1103` fills `token` from `info.token` whenever `token === undefined`, even when `explicitBaseUrl` was given. `normalizeBaseUrl` (`index.ts:449-461`) allows any `http:` or `https:` URL and host.

**Evidence**: `t3_http_clients.py` section 1 and `t3_ts_http.mjs`.
- Python `CacheClient(base_url=mockB.url, home=homeA)` with `token=None` called `get`:
  `Python CacheClient(base_url=mockB, home=homeA): captured Authorization on mockB = Bearer b61e3298...a147 matches daemonA admin token: True`
- CLI `agentcache get ns k --home <homeA>` with env `AGENTCACHE_URL=http://127.0.0.1:54986` (capture server, not daemon A) and no `AGENTCACHE_TOKEN`:
  `cli_rc=0`, capture server received `Authorization: Bearer b61e329829856d6a3e520266dbe3daa4c368050378078c567ffdb590c57b026b` (exact admin token of daemon A).
- MCP `agentcache mcp --home <homeA>` with env `AGENTCACHE_URL=http://127.0.0.1:<mockB>` (no `--token`):
  `MCP --home homeA with AGENTCACHE_URL=mockB: tool result isError = False captured Authorization on /v1/get = [True]`
- TypeScript `new CacheClient({ baseUrl: cap.url, home: homeA })` with `token` omitted:
  `captured Authorization equals daemonA token? true`
- Non-loopback URL acceptance (Python): `Python base_url='https://example.com' accepted` and `Python base_url='http://127.0.0.1:9999/api' accepted`. Because Python and TypeScript attach `Bearer` to explicit URLs, a remote `base_url` combined with a local `home` sends the local admin token off-host over cleartext HTTP.

**Attack scenario**: a local process sets `AGENTCACHE_URL=http://127.0.0.1:<attacker-port>` (or persuades an operator/agent to pass `--url` / `base_url` without a token). User runs `agentcache get ...` or an agent calls `CacheClient(base_url=..., home=...)`. The client reads `~/.agentcache/daemon.json` and hands its admin token to the listener on `<attacker-port>`.

**Smallest KISS fix**: pair URL and token from the same source. Only read `token` from `daemon.json` when the URL itself came from that same `daemon.json` (and no `base_url`/`AGENTCACHE_URL` override was supplied). If caller supplies `base_url` (or `AGENTCACHE_URL`) without a token, either return a missing-token error (`invalid_input`) or allow only unauthenticated `/health`. Also reject non-loopback `http(s)` URLs in Python and TypeScript clients, matching Rust's `parse_loopback_url` (`127.0.0.1`, `localhost`, `[::1]`, `http` only).

**Regression test**: Put a `daemon.json` with token `T` and URL `http://127.0.0.1:portA` in a temp home. Start a capture server on `portB`. Assert Python `CacheClient(base_url="http://127.0.0.1:portB", home=home)` fails locally with `invalid_input` (or sends no `Authorization` header), never `Bearer T`. Add matching Rust (`CacheClient::discover` with `AGENTCACHE_URL` set) and TS unit tests, plus a non-loopback URL rejection test for Python/TS.

---

### F-03 (Medium-High) — Python `urllib` follows cross-origin redirects, forwards `Authorization`, and rewrites `POST` to `GET`

**Type**: Confirmed bug (credential exposure and method/body confusion).

**Root cause**: `clients/python/agentcache/client.py:270` builds `urllib.request.build_opener(urllib.request.ProxyHandler({}))` with the default `HTTPRedirectHandler`. `urllib` strips only body headers on 301/302 POST→GET rewrites and retains caller headers such as `Authorization` on redirects to a different origin.

**Evidence**: `t3_http_clients.py` section 2.
- Mock server A returns `302` with `Location: http://127.0.0.1:<portB>/stolen`. Client calls `c.get("ns", "k")` with token `SECRET-PY-TOKEN`.
  Observed:
  `Python 302 cross-port redirect: target hit method= GET Authorization forwarded: True client returned state= miss`
  Server B received a `GET` (original request was `POST /v1/get`) carrying `Authorization: Bearer SECRET-PY-TOKEN`, and Python returned server B's JSON as a valid `GetResult`.
- Rust comparison (`agentcache mcp --url <A> --token SECRET-RUST-TOKEN` calling `cache_get`):
  `isError=True text='invalid_response (HTTP 302): HTTP 302 response from /v1/get was not an AgentCache error envelope' rust token seen at target=0`.
- TypeScript `fetch` comparison: undici strips `authorization` cross-port (`auth: false` on both 302 and 307). TS still replays a 307 `POST` body cross-port (`bodyLen: 90`, `auth: false`) because `request` (`clients/ts/src/index.ts:1129`) leaves default `redirect: "follow"`.

**Impact**: if a loopback listener (or remote `base_url` allowed by F-02) returns a 302 with `Location: http://<other-host-or-loopback>/...`, Python sends the bearer token there over cleartext and executes a GET to that URL. A daemon/proxy returning a redirect causes silent cross-origin `GET` instead of an error.

**Smallest KISS fix**: disable redirects in the Python opener: subclass `urllib.request.HTTPRedirectHandler` to return `None` from `redirect_request` (or raise `HTTPError` so `_request` surfaces 3xx via `fallback` mapping) and pass an instance to `build_opener`. Set `redirect: "manual"` in TypeScript `fetch` init and reject non-2xx responses (already handled by `!response.ok`, or map 3xx explicitly). Add `"300..=399"` handling to Python `_HTTP_STATUS_FALLBACK_CODES` (`invalid_response`), and align TS 3xx fallback with protocol's `invalid_response` instead of `http_error`.

**Regression test**: Mock server A returns 302/307/308 to mock server B. Assert Python `get` and `set` raise `AgentCacheError` (not follow), and server B records zero requests. Add equivalent test for TS `redirect: "manual"`.

---

### F-04 (High) — Graceful shutdown hangs indefinitely on a partial-body connection while `agentcache stop` exits 0

**Type**: Confirmed bug.

**Root cause**:
- `crates/agentcache-daemon/src/runtime.rs:211-214` uses `axum::serve(listener, router).with_graceful_shutdown(shutdown).await` with no timeout on graceful shutdown and no HTTP request-body read timeout configured.
- Cleanup (`remove_daemon_info_if_ours` at `runtime.rs:216`, `disk.flush()` at `runtime.rs:218`, `drop(home_lock)` at `runtime.rs:221`) runs only after that `.await` returns.
- `wait_for_shutdown` (`runtime.rs:263-299`) multiplexes admin shutdown, external shutdown, and Ctrl-C into the same single graceful-shutdown future. Both `/v1/admin/shutdown` and Ctrl-C wait on the same connection drain.
- `handle_shutdown` (`crates/agentcache-daemon/src/server.rs:502-513`) calls `trigger_shutdown()` and immediately returns `{ "ok": true }`. `command_stop` (`crates/agentcache-cli/src/main.rs:548-557`) prints success and exits 0 without waiting for process exit.

**Evidence**: `t4_daemon_lifecycle.py` section 1. Open one TCP socket and send headers with `Content-Length: 10000` plus only `{"namespace":"ns","key":"slow",`, then keep the socket open. Run `agentcache stop --home <home>` from CLI.

Observed output:
```text
agentcache stop returned rc=0 stdout='shutdown requested (ok=true)' stderr=''
4.0s after stop: daemon process alive=True, daemon.json still present=True
after closing slow socket: daemon exited within 51ms rc=0, daemon.json present=False
```
Once the slow socket closed, the daemon exited cleanly (`rc=0`) in 51 ms. This isolates the cause to connection drain on the unfinished request body. A local caller (or a crashed agent mid-upload, or a slow client on loopback) can block daemon restarts indefinitely. `stop` reports success and exits 0. A supervisor that runs `agentcache stop` then `agentcache serve` will hit `HomeLocked` until it force-kills the old daemon. Interactive Ctrl-C has the same exposure because it drives the same `with_graceful_shutdown` future.

**Smallest KISS fix**: bound graceful shutdown with `tokio::time::timeout` (for example 5 s) around `axum::serve(...).with_graceful_shutdown(shutdown)`. If the timeout expires, drop the serve future (and/or shut down listener state explicitly) so execution proceeds to `remove_daemon_info_if_ours`, `disk.flush()`, and lock release. Consider also calling `state.trigger_shutdown()` in a way that still writes the 200 response (axum already completes in-flight requests before closing, which worked in this test).

**Regression test**: Rust integration test in `crates/agentcache-daemon/tests/` (or `suite_b.py`): open a raw TCP socket and send a partial body with a large `Content-Length`, keep it open, call `POST /v1/admin/shutdown`, and assert the process exits with code 0, removes `daemon.json`, and releases `daemon.lock` within a bounded time (e.g. 8 s) while the socket is still open.

---

### F-05 (High) — Blocking SQLite calls and std Mutex locks on tokio workers starve `/health` and L1 hits during disk stalls

**Type**: Confirmed bug.

**Root cause**:
- `crates/agentcache-daemon/src/server.rs:336-482` defines all cache handlers as `async fn` that call `state.cache.get/set/delete/...` synchronously on the tokio runtime, without `tokio::task::spawn_blocking`. `command_serve` (`crates/agentcache-cli/src/main.rs:317`) builds `new_multi_thread()` with default worker count (`available_parallelism()` = 16 here).
- `HybridCache` takes a `std::sync::Mutex` (`mutation_lock`) across blocking SQLite I/O:
  - `lookup_prepared` locks at `crates/agentcache-core/src/hybrid.rs:270` before `self.disk.load` (`hybrid.rs:272`).
  - `store` locks at `hybrid.rs:386` before `self.disk.save` (`hybrid.rs:432`).
  - `delete` locks at `hybrid.rs:491` before `disk.load`/`disk.delete` (`hybrid.rs:497,526`).
  - `invalidate_tags`, `erase_subjects`, `erase_namespace`, `prune` similarly lock (`hybrid.rs:550,594,646,679`).
  - Disk `BUSY_TIMEOUT_MS` is 5,000 ms (`crates/agentcache-disk/src/store.rs:25,1398`). A worker thread waiting on SQLite's busy handler or on a `std::sync::Mutex` held by such a thread is completely parked; tokio cannot run other tasks on it.
- Extra coupling: `handle_set` holds `state.leases` (`std::sync::Mutex`) across `state.cache.set` (`server.rs:373-412`). A slow disk fsync for one lease-backed `set` also blocks `lease/acquire`, `lease/release`, and `stats` handlers on `state.leases` (compounding worker parking).

**Evidence**: `t4c_lifecycle_precise.py` section 1. Hold an external SQLite write lock (`BEGIN IMMEDIATE` on `<home>/cache/cache.db` from Python `sqlite3`) for exactly 3.0 s, release via a timer thread, and launch 48 concurrent disk-persisted `set` requests from 48 threads. Probe `/health` (including on a persistent keep-alive TCP connection opened before the probes) and an L1-resident `get`.

Observed output:
```text
keep-alive /health baseline median latency: 0.15 ms (min 0.14 max 1.07)
lock held from t=0 to t=3000ms; probe timing (start_offset_s, connect_ms_or_s, time_from_request_send_to_response_ms, status):
  health_new_conn_1: start=+1.164s, connect_delta=0.0000s, send_to_response_ms=1915.1, status=200
  health_new_conn_2: start=+1.165s, connect_delta=0.0000s, send_to_response_ms=1915.1, status=200
  l1hit_new_conn: start=+1.165s, connect_delta=0.0000s, send_to_response_ms=1915.3, status=200
  health_already_connected: start=+1.216s, connect_delta=0.0000s, send_to_response_ms=1864.6, status=200
  miss_new_conn: start=+1.165s, connect_delta=0.0000s, send_to_response_ms=1933.5, status=200
48 sets completed between +3.040s and +3.102s
```
`health_already_connected` used an already-established TCP connection, so TCP accept backlog is ruled out: the request needed ~1.86 s just to get a tokio worker thread after being sent. L1 hits (`l1hit_new_conn`) also stalled for ~1.9 s. All probes returned around t≈3.08 s once storage operations resumed.

**Impact**: external backup tools, disk stalls, long SQLite transactions, or antivirus scanning can hold SQLite locks. During those stalls, `/health` times out. MCP (`daemon.rs:154`) and `doctor` then conclude the daemon is unhealthy. MCP may even try to auto-start a competing daemon (which fails on `daemon.lock`).

**Smallest KISS fix**:
1. Wrap blocking `HybridCache` calls in `tokio::task::spawn_blocking` (e.g. `let cache = state.cache.clone(); spawn_blocking(move || cache.get(&req)).await`), so tokio's async worker threads never block inside SQLite or `std::sync::Mutex`. Use `spawn_blocking` for all cache-mutating and cache-reading handlers, including `get` inside `handle_lease_acquire` and `state.cache.stats()` / `state.cache.prune()`.
2. Do not hold `state.leases` across `state.cache.set`. Replace the lease entry state with a per-lease `in_use`/`consumed` reservation flag (or a per-lease tokio/oneshot guard): atomically mark the lease `consuming` under `leases` lock, drop `leases`, run `cache.set` via `spawn_blocking`, then lock `leases` again to remove on success or clear `consuming` on error (preserving the documented "lease remains available on store failure" behavior).

**Regression test**: Rust integration test holding a blocking fake `DiskStore` (or a SQLite write lock on a test home) inside `cache.set` while issuing concurrent requests: assert `/health` and L1-hit `get` complete within <500 ms while a slow disk write is blocked, and lease operations for other keys are not serialized behind a 2 s slow `set`. Add a unit test with an instrumented `DiskStore` that sleeps on a barrier.

---

### F-06 (Medium-High) — `expected_version` delete breaks `get` version consistency and never-delete-newer-version invariant; memory-only overwrite resurrects old disk value

**Type**: Confirmed bug (violates `docs/v0.1-spec.md` §3.6 and `docs/protocol.md:359`). Classic TOCTOU between check and delete is **not** present for disk-backed entries; the defect is L1-versus-disk authority divergence.

**Root cause**:
- `get` (`crates/agentcache-core/src/hybrid.rs:254-265`) serves L1 first. `store` in `MemoryOnly` mode (`hybrid.rs:455-476`) writes L1 and leaves any older disk row untouched.
- `delete` (`hybrid.rs:489-539`) holds `mutation_lock` (line 491, so no check-then-act race inside one daemon), but lines `497-519` prefer `disk_version` and consult L1 (`peek_version`) only when disk has no row (`None => self.l1.peek_version(...)`).
- After matching `expected_version` against disk, `delete` unconditionally removes L1 too (`self.l1.remove(&prepared.disk_id)` at `hybrid.rs:533`), even when L1 holds a different, newer version. It also deletes the disk row even when `expected_version` matched a different L1 entry (not possible in the disk-first branch, but L1 deletion happens on any version match).
- Secondary: `l1.peek_version` (`crates/agentcache-core/src/l1.rs:279-286`) ignores expiry and generation validity, so expired L1 entries count as existing for `expected_version` delete.

**Evidence**: `t1_leases_and_delete.py` section 4, `t1b_followups.py`, and a targeted check.
1. Concurrent disk-backed stress: 3 writers `set(persistence="disk")` and 6 deleters `get` then `delete(expected_version=observed)` concurrently (540 deletes) produced 0 non-200 errors and no invariant violation — within-process serialization works for disk-backed entries.
2. Memory-only overwrite of a disk-persisted key:
   ```text
   disk set V1 then memory set V2: get value=b'V2-memory', version==V2: True, meta.persisted=False
   delete(expected_version=V2_current): HTTP 200 {'deleted': False}; subsequent get state=fresh
   delete(expected_version=V1_stale_disk_version): HTTP 200 {'deleted': True}; subsequent get state=miss
   ```
   Spec §3.6 line 151 states: "`expected_version` semantics must never delete a newer version." Here `expected_version=V1` deleted V2, and `expected_version=V2` (the exact version `get` serves) failed to delete it.
3. Stale disk value resurrection without any `delete`:
   - Without restart (`max_memory_bytes: 4096`, `t1b_followups.py`): `get(rk)` right after memory overwrite returns `b'NEW-MEM'`; after filling L1 to evict `NEW-MEM`, `get(rk)` returns `b'OLD-DISK'` (`state= fresh`).
   - Across restart: `before restart, get(rk) = b'NEW-MEM-VALUE'` then `AFTER daemon restart, get(rk) = b'OLD-DISK-VALUE' state= fresh`.
   - `docs/protocol.md:346` also claims a non-retained memory-only write leads to a later `get` "miss". With an older disk row, `get` instead returns stale data from disk (both after L1 eviction and after restart).
4. Expired L1 entry: memory-only `set` with `ttl_ms=150`, sleep 0.3 s, call `delete(expected_version)` without a prior `get` -> `200 {'deleted': True}` although `get` would be a `miss` (`docs/protocol.md:364` says no entry -> `deleted: false`).

**Smallest KISS fix**:
- In `HybridCache::store` for `MemoryOnly`, if a disk-persisted entry could exist for that key, either delete/shadow the disk row or track tombstones — deleting disk first conflicts with "memory-only writes never touch a failing disk" (`memory_only_writes_never_touch_a_failing_disk` test). KISS preserving that test: `delete` must determine `current_version` from what `get` would serve: check valid, unexpired L1 first (via a state-aware peek helper or `l1.get(disk_id, true, now, &self.generations)`), and fall back to `disk.load` (also checking expiry/state) only when L1 misses. When deleting a key, remove both disk and L1, and decide whether deletion of L1 entry V2 occurred. With L1-first version check, `expected_version` must equal the current L1 version (if L1 holds an entry); if L1 has no entry, compare against disk's live version. Note: a memory-only entry evicted from L1 can still reveal older disk V1 — that part is inherent to non-destructive memory-only overwrite and should be documented (and `docs/protocol.md:346` corrected from "misses" to "falls back to an older disk row if one exists").
- For `expected_version` on expired L1 entries, ignore expired/invalid L1 versions (do not let `peek_version` match an entry `get` treats as a miss).

**Regression test**: Core test in `crates/agentcache-core/tests/hybrid_cache.rs` and HTTP test in `suite_a.py`/`suite_b.py`:
1. `set(persistence="disk")` V1, then `set(persistence="memory")` V2. Assert `get` returns V2 and `delete(expected_version=V1)` returns `deleted=false` and `get` still returns V2. Assert `delete(expected_version=V2)` returns `deleted=true` and removes both L1 and the shadowed disk row so subsequent `get` returns `miss` (current `delete` already removes both disk and L1 once the version check passes).
2. Assert `delete(expected_version=expired_version)` returns `deleted=false` for an expired L1 entry without a preceding `get`.

---

### F-07 (Medium) — TypeScript `getOrLoad` `lease_invalid` retry storm: zero backoff, unbounded loader calls, ignores lease expiry

**Type**: Confirmed hazard / retry-design defect. Documented in `docs/protocol.md:615` ("TypeScript keeps retrying until the deadline"), but the documented loop has no backoff and no bound on loader invocations.

**Root cause**: `clients/ts/src/index.ts:979-986` catches `lease_invalid` from `setEncoded` and executes `continue` directly to `acquireLease` with no sleep, no retry cap, and no jitter. `getOrLoad` never reads `lease.expiresAtMs` (`index.ts:1276` parses it into `LeaseAcquireResult`, never used). On deadline expiry after `lease_invalid`, `index.ts:983` throws `timeoutError(waitTimeoutMs)` (code `timeout`, status 0), discarding the `lease_invalid` cause. Also `index.ts:980-986` does not call `releaseLeaseQuietly` on `lease_invalid` (doc `docs/protocol.md:615` says it does; harmless today only because the daemon removes the lease before every `lease_invalid` return in `server.rs:401,412`).

**Evidence**: `t2_ts_gol_partb.mjs` sections 3a and 3b.
1. Deterministic mock server returning `status: "acquired"` on `/v1/lease/acquire` and `409 lease_invalid` on every `/v1/set`:
   `always-409 mock with waitTimeoutMs=500: elapsed=500ms, loaderCalls=1375, endpoint counts={"/v1/lease/acquire":1375,"/v1/set":1375}, final error code=timeout status=0`
   In 500 ms, one `getOrLoad` caller invoked `loader` **1,375 times** and made **2,750 HTTP requests** with zero sleep between iterations. With default `waitTimeoutMs=30000`, a tight failure loop runs up to 30 s.
2. Against a real daemon with `leaseMs=500`, a loader sleeping 650 ms, and `waitTimeoutMs=2500`:
   `slow loader 650ms vs leaseMs=500, waitTimeoutMs=2500: loader ran 4 times, final code=timeout status=0 msg=Timed out after 2500 ms waiting for a cache lease on the requested key`
   The loader ran 4 full times (~2.6 s of work) although every result was guaranteed to fail lease validation on expiry.

**Impact**: `loader` in this cache is typically an LLM call, retrieval job, or external API fetch. Invalidation bursts (or any namespace tag bump — see §5 lease tradeoff) cause callers to re-run expensive upstream loads thousands of times per minute. For paid LLM calls, that is a direct cost and rate-limit amplification bug. Combined with F-05 or network queues, many concurrent waiters retrying simultaneously create a retry storm.

**Smallest KISS fix**:
1. Add bounded exponential backoff with jitter on `lease_invalid` retries (for example start at `retry_after_ms` or 25 ms, cap at 250–500 ms, sleep `min(backoff, remaining)`), and cap loader re-runs (e.g. 3–5 `lease_invalid` retries) or a minimum interval between loader runs.
2. Check `Date.now()` against `lease.expiresAtMs` before calling `loader()` (release/continue without running `loader` if already expired), matching Python's pre-check but without Python's hardcoded 1-retry cap.
3. Preserve context on timeout: pass `{ cause: err }` into `timeoutError` (and include `last error code lease_invalid` in the message) or throw the last `lease_invalid` error with `status` retained. Call `releaseLeaseQuietly` on `lease_invalid` only if a lease id might still be active (harmless extra call otherwise; removing the doc/impl mismatch).

**Regression test**: Unit test in `clients/ts/test/` using a mock HTTP server that returns `acquired` then always `409 lease_invalid` on `set`: with `waitTimeoutMs: 300`, assert `loader` is called fewer than 20 times (not ~800+), and each retry sleeps at least the initial backoff. Second test with `leaseMs: 100` and a 300 ms loader: assert `set` is not called with a known-expired lease or loader re-runs are bounded, and timeout error retains cause.

---

### F-08 (Medium) — `wait_timeout_ms` does not bound acquire or load paths; Python 1-retry cap and inconsistent `lease_invalid`/`timeout` codes

**Type**: Confirmed bug / spec-doc divergence. Affects both Python and TypeScript with different failure modes.

**Root cause**:
- Python (`clients/python/agentcache/client.py`):
  - `deadline` (`client.py:600`) is checked only in the `wait` branch (`client.py:642-647`) and inside `handle_invalid_lease` (`client.py:614`). It is never checked before or after `self._lease_acquire(...)` (`client.py:620`), and never checked on the `acquired` path before running `loader()` or `self.set(...)`. `_lease_acquire` uses `self._timeout` (default 30 s) for HTTP timeout, independent of `wait_timeout_ms`.
  - `invalid_lease_retries = 1` (`client.py:601`) is a fixed global counter shared by client-detected expiry and server 409s, independent of `wait_timeout_ms`.
  - `handle_invalid_lease` (`client.py:610-617`) raises the original `error` argument when budget is exhausted. For client-detected expiry, callers construct `AgentCacheError("lease_invalid", ...)` without `status` (`client.py:680-683,697-700`), so `status=None`; for server 409s `status=409`. When `time.monotonic() >= deadline` inside `handle_invalid_lease`, it also raises `lease_invalid` rather than `timeout_error()`. `docs/protocol.md:615` says "Expiry of the deadline raises client error `timeout`" and `clients/python/README.md:127` says "Wait timeout raises `AgentCacheError(code="timeout")`" (README limits this to wait timeout, so README wording is ambiguous; protocol doc is explicit).
- TypeScript (`clients/ts/src/index.ts`):
  - `index.ts:952` checks `if (retrying && Date.now() >= deadline)` — `retrying` is `false` on first iteration, so the first `acquireLease` is unbounded by `waitTimeoutMs`. `acquireLease` uses `this.timeoutMs` (default 30 s).
  - `acquired` branch (`index.ts:959-990`) never checks `deadline` before calling `loader()` or `setEncoded`.

**Evidence**: `t2_py_gol.py` sections 4–5 and `t2b_py_gol_rest.py` section 6; TS in `t2_ts_gol_partb.mjs` sections 3b and 4.
1. Python repeated invalidation during load with `wait_timeout_ms=20000`:
   - `round 0: loader_calls=2 (wait_timeout_ms=20000, elapsed=212ms) -> error code='lease_invalid' status=409`
   - `round 1: loader_calls=2 (... elapsed=211ms) -> code='lease_invalid' status=409`
   - `round 2: loader_calls=2 (... elapsed=224ms) -> code='lease_invalid' status=409`
   Caller allowed 20 s of retries; client gave up after ~0.2 s and 2 attempts. TS under the same condition keeps retrying until deadline (F-07 storm) — opposite extremes, neither matches a bounded retry budget.
2. Python slow loader (`lease_ms=500`, loader sleeps 0.65 s, `wait_timeout_ms=30000`):
   `loader_calls=2, elapsed=1.31s, code='lease_invalid', status=None, msg='Load lease expired before the loader result could be stored'`
   Loader ran twice (guaranteed to fail twice) and raised `lease_invalid` with `status=None` while 28.7 s remained of `wait_timeout_ms`. (By contrast, server-side 409 in Python `get_or_load` retries carries `status=409`, so callers branching on `e.status == 409` behave differently for the same failure.)
3. Deadline ignored on acquired path (both SDKs):
   - Mock delays `/v1/lease/acquire` by 1.5 s then returns a valid `acquired` lease. `wait_timeout_ms=200` (Python):
     `returned state=fresh after 1.50s, loader_calls=1, endpoints called=['/v1/lease/acquire', '/v1/set']` — returned **success** 7.5x past the deadline.
   - Same mock with `waitTimeoutMs: 200` in TS:
     `returned state=fresh loaded=true after 1508ms, loaderCalls=1, endpoints=/v1/lease/acquire,/v1/set`.

**Smallest KISS fix**:
1. Treat `wait_timeout_ms` / `waitTimeoutMs` consistently as the budget for lease acquisition and commit (not for aborting an already-started synchronous user loader callback — document that loader runtime itself cannot be preempted). Pass per-request timeout override into `_lease_acquire` and `set` equal to `max(0.05, deadline - now)` (Python `timeout` param on `_request`; TS `AbortSignal.timeout` per request bounded by remaining `waitTimeoutMs`), and check `time.monotonic() < deadline` / `Date.now() < deadline` immediately before running `loader` and before calling `set`. If deadline passed, release lease best-effort and raise `timeout` (`code="timeout"`, `status=None`/`0`).
2. In Python, replace fixed `invalid_lease_retries = 1` with deadline-bounded retries plus a sane small backoff (e.g. 25–50 ms jittered sleep before re-acquiring on `lease_invalid`) and a generous retry-count ceiling (or keep budget deadline-bounded like TS after F-07 fix). When deadline expires while handling `lease_invalid` or local expiry, raise `timeout_error()` so both client-detected and server-detected paths report `code="timeout"` per `docs/protocol.md:615` (update `handle_invalid_lease` docstring and README line 90–92 to match). Keep `lease_invalid` only when `lease_invalid` is returned before deadline and retry budget is explicitly exhausted — with deadline-only budget, `lease_invalid` is always raised on retry exhaustion before deadline (rare) and `timeout` on deadline. Document and align TS the same way.

**Regression test**: Unit tests in `clients/python/tests/test_client.py` and `clients/ts/test/client.test.mjs` with mock HTTP servers:
- Delayed `lease/acquire` (200 ms delay, `wait_timeout_ms=50`): assert call raises `AgentCacheError` with `code == "timeout"` and elapsed time well under 1 s, and `loader` is never called.
- Repeated `409 lease_invalid` with `wait_timeout_ms=600` and backoff: assert elapsed >= ~500 ms, loader call count is bounded (>2 and <50, proving Python no longer stops at 2 on transient invalidations), and final `code` matches documented behavior (`lease_invalid` if budget exhausts by count, or `timeout` on deadline — assert consistently with updated docs).
- `set` returning `401`/`403`/`400`/`422` during `get_or_load` continues to not retry and preserves `code` and `status` (existing tests already cover this; keep them).

---

### F-09 (Medium) — Early 401 before body drain resets large uploads; clients report `connection_error` instead of `unauthorized`

**Type**: Confirmed bug.

**Root cause**: `auth_middleware` in `crates/agentcache-daemon/src/server.rs:217-236` returns `ApiError::unauthorized(...)` at lines `225-229` without reading or draining the request body. When hyper finishes the response with unread body bytes still arriving from the client, it closes/resets the connection. On Windows loopback this produces TCP RST (`WinError 10053`) during client send/recv, so the client never reads the already-sent 401 response body.
By contrast, `handle_set` (`server.rs:355-358`) parses and consumes the body before checking `namespace_allowed`, so out-of-scope `403` responses return cleanly even for 4 MiB bodies (verified below).

**Evidence**: `t7b_limits_and_early401.py` section A and `t8_extra_checks.py`.
- Python `CacheClient(base_url=d.url, token="wrong-token").set("ns", "k", b"x" * (4 MiB), ttl_ms=60000)`:
  - `size=64 KiB` and `size=1024 KiB` -> `code='unauthorized' status=401`.
  - `size=4096 KiB` and `size=12000 KiB` -> `code='connection_error' status=None msg='Could not reach AgentCache daemon ... [WinError 10053] An established connection was aborted...'`.
  - Three consecutive 4 MiB runs: `['connection_error/None', 'connection_error/None', 'connection_error/None']`.
  - Raw `http.client` manual send of a 4 MiB body with bad token: client wrote only `262,144` of `5,592,471` bytes before `ConnectionAbortedError: [WinError 10053]`, and `getresponse()` received no HTTP response (`read status=None`).
- TypeScript `set` of 4 MiB with wrong token: 3 runs gave `['unauthorized/401 ...', 'connection_error/0 ...', 'connection_error/0 ...']` (earlier run gave `fetch failed (ECONNREFUSED)` — 3 of 4 TS runs lost the 401).
- Out-of-scope `403` control (body read first by `parse_json_body`): `1024 KiB` and `4096 KiB` out-of-scope `set` both cleanly returned `code='forbidden' status=403`.

**Impact**: callers cannot distinguish an authentication failure (permanent — fix token, do not retry) from a network/daemon failure (transient — often retried). Monitoring and retry loops see false `connection_error` spikes instead of `401`.

**Smallest KISS fix**: in `auth_middleware` before returning the 401 response, drain the request body (bounded by `state.body_limit`, or drain all frames without buffering via `http_body_util::BodyExt` while discarding chunks so memory stays flat). Example:
```rust
let mut body = request.into_body();
while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
    if frame.is_err() { break; }
}
```
After draining, send the 401 response; hyper can then close the connection cleanly (`FIN` after all data read, or `Connection: close` header on the 401 so hyper flushes response and closes without RST after drain). Also drain before 413 rejections where practical (our chunked 413 test already returned a clean JSON 413 because `Bytes` extractor read up to the limit and client stopped at limit; very large clients may still get RST on 413 — draining up to `body_limit` or closing gracefully helps there too).

**Regression test**: Black-box test (`crates/agentcache-daemon/tests/` or `suite_a.py`): with wrong token, send a 8 MiB `POST /v1/set` using `http.client` (and Python `CacheClient`) and assert HTTP status 401 and `error.code == "unauthorized"`. Run in a loop of 5 iterations to catch nondeterministic RST.

---

### F-10 (Medium) — MCP auto-start misclassifies stale tokenless files / `AGENTCACHE_URL` and leaves self-inflicted stale `daemon.json`

**Type**: Confirmed bugs in MCP's discovery/auto-start state machine (distinct from F-01). Three concrete sub-bugs share `crates/agentcache-mcp/src/daemon.rs`.

#### F-10a — Stale config-mode `daemon.json` (tokenless) blocks auto-start after a crash

**Root cause**: `CacheClient::discover` (`crates/agentcache-client/src/client.rs:126-140`) returns `ClientError::invalid_input("discovery file ... does not contain a token; pass a token or set AGENTCACHE_TOKEN")` before any health check or PID check when `daemon.json` has `url` but no `token`. `classify_discovery_error` (`daemon.rs:166-174`) checks `error.code == INVALID_INPUT && (message.contains("token") ...)` and returns `DiscoveryFailure::Fatal`. `resolve_client` (`daemon.rs:124`) returns `Err` without trying `auto_start_daemon`.

This conflates two completely different states:
1. "A live config-mode daemon is running, I just don't have its token" (should fail with clear token instruction — good intent, tested by `discovery_without_token_fails_without_auto_start` and README line 171).
2. "A stale `daemon.json` from a crashed/dead config-mode daemon is on disk" (daemon is down, `daemon.lock` is free — should auto-start a fresh daemon per spec §5 line 191: "stale files are ignored/overwritten after health check failure" and `docs/protocol.md:55`).

`classify_discovery_error` never distinguishes them because it never checks whether the daemon is actually alive.

**Evidence**: `t6_mcp_autostart.py` section D. Start config-mode daemon (`principals` configured), `proc.kill()` it, verify `daemon.lock` is free and no process is running, then run `agentcache mcp --home <home>` with empty stdin and no `--token`:
```text
crashed config-mode daemon: stale daemon.json exists=True, tokenless=True
MCP run without --token -> exit code=1, stderr='error: cannot connect to the AgentCache daemon: invalid_input: discovery file ...\\t6-as-stale-cfg\\daemon.json does not contain a token; pass a token or set AGENTCACHE_TOKEN', agentcache processes for home after exit=0 (0 = refused to auto-start!)
```
Compare section C: a stale `daemon.json` from a crashed generated-token daemon (contains a `token` field) auto-started cleanly and `cache_set` succeeded. Recovery behavior depends on whether `daemon.json` happened to contain a token field, not on whether a daemon is running.

#### F-10b — `AGENTCACHE_URL` without token disables auto-start on a brand-new home

**Evidence**: `t6_mcp_autostart.py` section F1. Fresh empty home directory, env `AGENTCACHE_URL=http://127.0.0.1:1` (and no `AGENTCACHE_TOKEN`), run `agentcache mcp --home <fresh-home>`:
`rc=1 stderr='error: cannot connect to the AgentCache daemon: invalid_input: no AgentCache token found: discovery file ... was not found; pass a token or set AGENTCACHE_TOKEN'`.
Because `AGENTCACHE_URL` supplied `url` in `CacheClient::discover` (`client.rs:95`), token resolution failed on missing `daemon.json` token (`client.rs:134`), and string-matching `"token"` in `classify_discovery_error` misclassified it as `Fatal` — MCP refused to auto-start even though no daemon exists and no discovery file exists. Also note: setting `AGENTCACHE_URL` at all means MCP connects to that URL without `--url` on the command line (`options.url` is None, so MCP takes the "no explicit URL -> discovery + auto-start" path in `daemon.rs:122`), an unexpected coupling.

#### F-10c — `AGENTCACHE_URL` overrides polling of auto-started daemon; kills healthy daemon and leaves stale `daemon.json`

**Root cause**: `auto_start_daemon` spawns `serve --home <home>` (which binds ephemeral port and writes `<home>/daemon.json` with URL and new token). Its readiness loop then calls `connect_discovered(home, token_override)` (`daemon.rs:261`), which calls `CacheClient::discover(Some(home), None, token_override)` (`daemon.rs:150`). `CacheClient::discover` prefers `AGENTCACHE_URL` (`ENV_URL`) over `daemon.json`'s URL (`client.rs:80,95-96`). So the loop never polls the daemon it just started; on timeout it calls `terminate(&mut child)` (`daemon.rs:276,287-290`), which calls `child.kill()` (hard kill on Windows). A hard-killed daemon cannot run `remove_daemon_info_if_ours` (`runtime.rs:216`), so the `daemon.json` it just wrote stays on disk pointing to a dead PID.

**Evidence**: `t6_mcp_autostart.py` section F2. Fresh home, env `AGENTCACHE_URL=http://127.0.0.1:1` and `AGENTCACHE_TOKEN=dummy-token`:
```text
F2 AGENTCACHE_URL=127.0.0.1:1 + token -> after 12.6s rc=1, stderr=error: timed out after 10 seconds waiting for the AgentCache daemon to start: daemon health check failed: connection_error: cannot connect to http://127.0.0.1:1: ...
   daemon.json left behind by killed child: exists=True, pid=57420, child still responding=False
```
MCP spawned a healthy daemon, ignored it for 10 s because of `AGENTCACHE_URL`, killed it, and left a stale `daemon.json` on disk itself.

**Smallest KISS fix** (all in `crates/agentcache-mcp/src/daemon.rs`):
1. `classify_discovery_error` should never mark discovery `Fatal` on missing token without checking daemon liveness. Instead:
   - If `daemon.json` is missing (or invalid JSON, or its `url` cannot be health-checked): treat as `Unavailable` (eligible for auto-start) when no live process holds `daemon.lock` and no `/health` answers at the discovered URL. To preserve the existing safety rule ("don't auto-start over a live config-mode daemon just because caller lacks token"): health-check `info.url` directly without needing a token (`ClientConfig::new(info.url, "")` + `health()`, exactly like `doctor.rs:50-51`). If `/health` returns `status == "ok"`, return `Fatal("daemon is running for this home but discovery file has no token; pass --token or set AGENTCACHE_TOKEN")`. If `/health` fails/unreachable, return `Unavailable` so auto-start proceeds. This uses an unauthenticated health check on `info.url` directly rather than `CacheClient::discover`, which avoids the token gate entirely and naturally implements spec §5's stale-file rule.
   - Do not let `AGENTCACHE_URL` silently participate in home-based MCP resolution/auto-start. Only `options.url` (`--url`) should select an explicit URL for MCP (spec §6 `agentcache mcp [--url URL]`, and `daemon.rs:5-6` states explicit `url` skips discovery/auto-start). Call `CacheClient::discover` with environment URL suppressed (e.g. build from `read_daemon_info(home)` directly instead of `discover`, so `AGENTCACHE_URL` is ignored by MCP home resolution). Then `AGENTCACHE_URL` can never redirect auto-start's readiness loop.
2. On auto-start failure timeout, do not `child.kill()` when the child is healthy enough to have written `daemon.json` — first try authenticated admin shutdown with the newly discovered token from `daemon.json`, wait briefly, then kill only if still running. Also remove `daemon.json` on cleanup failure if `read_daemon_info(home)` still has `pid == child.id()` (same ownership check as `remove_daemon_info_if_ours`).

**Regression test**: Black-box tests in `tests/integration/suite_b.py` `DaemonLifecycleTests`:
- Kill config-mode daemon with SIGKILL; run `agentcache mcp --home <home>` with no token. Assert MCP starts, auto-starts a healthy daemon, and serves `server/discover`. (If F-01 KISS fix chooses not to auto-start over config-marked homes without config, assert MCP fails cleanly with a message explaining stale config-mode file and not a generic missing-token error — choose and document one consistent policy.)
- Set `AGENTCACHE_URL=http://127.0.0.1:1` and `AGENTCACHE_TOKEN=x`, run `agentcache mcp --home <fresh-home>` with a valid `server/discover` request. Assert MCP starts and auto-start succeeds using `<home>/daemon.json`'s URL (ignoring `AGENTCACHE_URL`), and no stale `daemon.json` remains.

---

### F-11 (Medium-Low) — Windows `CTRL_BREAK_EVENT` and `CTRL_CLOSE_EVENT` cause unclean termination

**Type**: Confirmed Windows lifecycle gap.

**Root cause**: `wait_for_shutdown` (`crates/agentcache-daemon/src/runtime.rs:275-291`) awaits only `tokio::signal::ctrl_c()` on Windows. In `tokio 1.55.0`, `signal/windows/sys.rs:16` maps `CtrlC` to `console::CTRL_C_EVENT` only. Tokio provides separate `tokio::signal::windows::ctrl_break()` and `ctrl_close()` (`signal/windows.rs:259`); AgentCache registers neither. `#[cfg(unix)]` handles `SIGTERM` (`runtime.rs:280-289`).

Windows process supervisors (NSSM, some service wrappers, Python `send_signal(CTRL_BREAK_EVENT)`, Docker/Taskkill graceful variants) commonly send `CTRL_BREAK_EVENT` to background process groups because Windows ignores `CTRL_C_EVENT` for processes started with `CREATE_NEW_PROCESS_GROUP`.

**Evidence**: `t4b_lifecycle_rest.py` section 6. Spawn `agentcache serve --home <home>` with `creationflags=CREATE_NEW_PROCESS_GROUP`, verify `/health` is 200, call `proc.send_signal(signal.CTRL_BREAK_EVENT)`:
`daemon initially healthy=True; after CTRL_BREAK_EVENT: exit code=3221225786, daemon.json still present=True`
`3221225786` is `0xC000013A` (`STATUS_CONTROL_C_EXIT`, unhandled console control termination). Graceful shutdown returns `main()` `ExitCode::SUCCESS` = `0` (`main.rs:283,303`). Exit code `0xC000013A` plus leftover `daemon.json` proves it bypassed `serve_internal` cleanup (`runtime.rs:216-225`), including `disk.flush()`. `CTRL_CLOSE_EVENT` (closing the console window) is likewise not subscribed in `runtime.rs`.

**Smallest KISS fix**: under `#[cfg(windows)]`, in `wait_for_shutdown`, add `tokio::signal::windows::ctrl_break()` and `tokio::signal::windows::ctrl_close()` streams to the `tokio::select!` alongside `tokio::signal::ctrl_c()`. Keep the 5 s graceful-shutdown timeout from F-04 so Windows console-close 5 s OS kill budget cannot cut off cleanup.

**Regression test**: Windows-only integration test (`#[cfg(windows)]`) spawning `agentcache serve` with `CREATE_NEW_PROCESS_GROUP`, sending `CTRL_BREAK_EVENT` (`std::process` via `Command` or FFI helper), and asserting exit code `0` and `daemon.json` removed within timeout.

**Verification transparency note (Ctrl-C)**: an attempt to deliver `CTRL_C_EVENT` via an `AttachConsole` helper (`GenerateConsoleCtrlEvent(0, 0)`) did not reach a Python control child process either (control child also stayed running), showing a conhost cross-attachment test-harness limitation on this host — not evidence that AgentCache's Ctrl-C handler is broken. We therefore make no claim that interactive Ctrl-C is broken. F-04's shutdown-drain hang applies to Ctrl-C because Ctrl-C feeds the same `with_graceful_shutdown` future.

---

### F-12 (Medium-Low) — `doctor` false positive (`ok=true`, exit 0) on a dead home when its stale port answers `/health`

**Type**: Confirmed bug.

**Root cause**:
- `crates/agentcache-cli/src/doctor.rs:50-55` checks unauthenticated `GET /health` at `info.url` and sets `healthy = response.status == "ok"`. It never checks `info.pid` liveness and never verifies that the responder is the daemon that owns this `home` directory.
- `doctor.rs:136-141` computes `observed_lock = check_lock(&lock_path)` (which actually calls `try_lock()`), then discards `observed_lock` whenever `healthy && lock_path.exists()` and hardcodes `lock_state = "held"`.
- Consequently `ok = healthy && disk.ok && lock.state == "held"` (`doctor.rs:147`) can be true even when `daemon.lock` is completely unlocked (`observed_lock == "free"`).

**Evidence**: `t4c_lifecycle_precise.py` section 2. Create home directory containing an unlocked leftover `daemon.lock` file (exactly what remains after a crash — verified in `t4_daemon_lifecycle.py` section 4: `daemon.lock exists=True` after SIGKILL), a `daemon.json` pointing to a healthy different daemon's URL with an unrelated PID `424242`, and `cache/` dir:
```text
doctor output: exit code=0, report.ok=True, daemon.running=True, daemon.pid=424242, health.ok=True, lock.state=held
```
Reality check: `agentcache serve --home <that home> --port 0` acquired the home lock and started serving (it did not exit with `HomeLocked`), proving no daemon for `home_dead` was running and its lock was free. Earlier (`t4b` section 4, same reused-port setup without `daemon.lock` file present), `doctor` reported `lock.state="missing"`, `daemon.running=True` — showing `lock.state` depends on file existence rather than actual lock ownership.

**Smallest KISS fix**: remove the `if healthy && lock_path.exists() { "held" }` override in `doctor.rs:137-141`; always report `observed_lock` from `check_lock(&lock_path)`. Additionally, mark `daemon.running` true only when `healthy && lock.state == "held"` (and optionally report a warning if `lock.state == "held"` but `health.ok == false`, or `health.ok` true but lock free = "unhealthy/stale discovery: port answered by another process or lock not held"). Check that `info.pid` matches a process or at least report mismatched lock state clearly in `detail`.

**Regression test**: Test in `crates/agentcache-cli/tests/cli.rs` (or `suite_b.py`): write `daemon.lock` (unlocked), `cache/` dir, and `daemon.json` pointing at a mock HTTP server returning `{"status":"ok","name":"agentcache","version":"0.1.0","protocol":1}`. Run `agentcache doctor --home <home> --json` -> assert exit code 1, `ok == false`, and `lock.state == "free"`. Also run real daemon A for home A, then overwrite home B's `daemon.json` with home A's URL and give home B an unlocked `daemon.lock` -> `doctor --home homeB` must fail.

---

### F-13 (Medium-Low) — Python and TypeScript `CacheClient` ignore `AGENTCACHE_TOKEN` and `AGENTCACHE_URL`

**Type**: Interface contract inconsistency (`AGENTS.md` and protocol constants vs Python/TS SDKs and READMEs).

**Root cause**:
- `crates/agentcache-protocol/src/constants.rs:48-52` defines `ENV_URL = "AGENTCACHE_URL"` and `ENV_TOKEN = "AGENTCACHE_TOKEN"`. Rust `CacheClient::discover` uses both (`client.rs:80-82`), so CLI and MCP honor both (`McpOptions` docs `crates/agentcache-mcp/src/lib.rs:78` state "Falls back to `AGENTCACHE_TOKEN`"). `AGENTS.md` says: "config mode omits it, so clients need `--token` or `AGENTCACHE_TOKEN`".
- Python `CacheClient.__init__` (`clients/python/agentcache/client.py:199-270`) and `resolve_home` (`client.py:56-67`) read only `AGENTCACHE_HOME` — never `os.environ["AGENTCACHE_TOKEN"]` or `AGENTCACHE_URL`.
- TypeScript `homeDir`/`resolveConfig` (`clients/ts/src/index.ts:1031-1104`) read only `process.env.AGENTCACHE_HOME` — never `process.env.AGENTCACHE_TOKEN` or `AGENTCACHE_URL`. TS README example (`clients/ts/README.md:72`) passes `token: process.env.AGENTCACHE_TOKEN` manually, so TS README does not promise automatic env reading; Python and TS READMEs document only options + `AGENTCACHE_HOME`. `AGENTS.md` and `constants.rs` state the broader expectation. Documenting the behavior precisely matters.

**Evidence**: `t3b_http_clients.py` section 4 and `t2_ts_gol_partc.mjs` section 6.
- Python against a live config-mode daemon with `AGENTCACHE_HOME`, `AGENTCACHE_TOKEN=env-admin-tok`, and `AGENTCACHE_URL=<daemon url>` all set in environment:
  - `CacheClient().stats()` -> `code='unauthorized' status=401` (token omitted; it read `daemon.json` which had no `token`).
  - `CacheClient(base_url=denv.url).stats()` -> `code='unauthorized' status=401` (token omitted).
- TypeScript with `AGENTCACHE_TOKEN=env-adm` set in `process.env`:
  - `new CacheClient({home}).stats()` -> `code=unauthorized status=401`.
  - `new CacheClient({home: emptyHome, token: "env-adm"}).stats()` with `AGENTCACHE_URL=<url>` -> `code=connection_error msg=AgentCache daemon discovery file is missing or has no url: ...` (ignores `AGENTCACHE_URL`).

Note the secondary inconsistency inside TypeScript: `request` (`index.ts:1116`) sends no `Authorization` header when `token` is undefined (`if (token)`), getting server 401 instead of failing locally with `invalid_input` like Rust `CacheClient` (`client.rs:266-270`). Not harmful, just an extra roundtrip and a different error code than Rust's local `invalid_input`.

**Smallest KISS fix**: support `AGENTCACHE_URL` and `AGENTCACHE_TOKEN` with the documented precedence (explicit argument > env var > `daemon.json`) in Python `CacheClient.__init__` and TypeScript `resolveConfig`/`homeDir`. Combine with F-02's pairing rule: `AGENTCACHE_URL` pairs with `AGENTCACHE_TOKEN` (or explicit token); it must never pull `daemon.json`'s token. Update Python and TS READMEs "Discovery and auth" sections to document all env vars and precedence. Also update `AGENTS.md` if the decision is that only CLI/MCP/Rust read env vars — pick one contract and make all five clients agree.

**Regression test**: Unit tests (mock discovery dir + env patch) for Python and TS:
1. `AGENTCACHE_TOKEN` set, `daemon.json` tokenless, valid `url` in `daemon.json` -> client sends `Bearer <AGENTCACHE_TOKEN>`.
2. `AGENTCACHE_URL` set, no token in `daemon.json` -> missing-token error (or works when `AGENTCACHE_TOKEN` also set).
3. Explicit `base_url`/`token` beat both env vars. Ensure env vars never combine `AGENTCACHE_URL` with `daemon.json`'s token.

---

### F-14 (Medium-Low) — Response parsing and error-code mapping inconsistencies across clients

**Type**: Confirmed inconsistencies. Individual leniencies are partially tested in Python unit tests, so they are partly intentional — but they diverge across the three clients on identical wire responses and from `agentcache_protocol`.

**Root cause and evidence** (scripts `t3b_http_clients.py` sections 3–5, `t3_ts_http.mjs`, `t2_ts_gol_partc.mjs` section 5):

1. **TypeScript accepts corrupt base64 and mismatched size/checksum on entries.**
   - `clients/ts/src/index.ts:523` uses `Buffer.from(wire.value, "base64")` (Node ignores non-base64 characters and stops/continues leniently), and `parseWireEntry` never compares decoded length to `size_bytes` or SHA-256 of bytes to `checksum`. Python `models.py:269` uses `base64.b64decode(..., validate=True)` (strict alphabet, no size/checksum check). Rust `EntryWire::to_entry` (`crates/agentcache-protocol/src/wire.rs:186-199`) checks base64, `size_bytes`, and SHA-256 `checksum`.
   - Observed on TS `get` with mock `entry: {value: "aGVsbG8$@@NOTB64", size_bytes: 999, checksum: "wrong"}`:
     `parsed without error! value.text()="hello\r90z" sizeBytes=999 actualByteLen=9 checksum=wrong`
     The client silently returned corrupted bytes with wrong metadata instead of `invalid_response`. (Python on invalid base64 raises `invalid_response`; Python would still accept wrong `checksum`/`size_bytes`.)

2. **Non-envelope HTTP error fallback codes disagree with `agentcache_protocol::fallback_code_for_status` and across clients.**
   - Protocol reference (`crates/agentcache-protocol/src/error.rs:195-209`): `422 -> policy_violation`, `500..=599 -> internal`, `300..=399 -> invalid_response`, `405 -> invalid_input` (default `_`).
   - Python `_HTTP_STATUS_FALLBACK_CODES` (`client.py:42-53`) and TS `HTTP_STATUS_FALLBACK_CODES` (`index.ts:26-37`) map `422 -> invalid_input`, only `500 -> internal`, and omit 502/503/405/3xx (falling back to `http_error`).
   - Observed for non-envelope responses:
     - Rust (via MCP text, `ClientError::Display`):
       - 422 -> `policy_violation (HTTP 422): HTTP 422 response ...`
       - 503 -> `internal (HTTP 503): HTTP 503 response ...`
       - 405 -> `invalid_input (HTTP 405): ...`
     - Python: `405->http_error, 422->invalid_input, 502->http_error, 503->http_error`.
     - TS: `non-envelope HTTP 503 -> TS code=http_error status=503`, `non-envelope HTTP 422 -> TS code=invalid_input status=422`.
   - When a proxy or reverse proxy in front of the daemon returns HTML/plain-text 502/503 or 422, Python/TS callers get different error codes than Rust callers for the same fault.

3. **Truncated body / mid-response drop maps to different error codes.**
   - Truncated chunked body: Rust returned `invalid_response: truncated chunked response ...` (`transport.rs:189-192`); Python returned `code='connection_error'` (`IncompleteRead` caught under `http.client.HTTPException` at `client.py:379-385`); TS returned `code=connection_error` (`index.ts:1153` wraps all `response.text()` failures as `connection_error`, including timeout aborts during body read).
   - Conflicting `Content-Length: 16` and `Content-Length: 20`:
     - Python: `ACCEPTED, state=miss` (`http.client` uses the first header).
     - Rust: `isError=True text='invalid_response: conflicting Content-Length headers...'` (`transport.rs:269-275`).
     - TS: rejected by undici (`connection_error`, `UND_ERR_RES_CONTENT_LENGTH_MISMATCH`).

4. **Malformed success payloads handled differently.**
   - Mock returns `{"state":"fresh"}` with no `entry`:
     - Python `GetResult.from_wire` (`models.py:340-344`) silently returns `GetResult(state="miss", entry=None)`. Observed: `returns state='miss' hit=False (no error raised)`. (`test_get_result_missing_entry_is_a_miss` in `clients/python/tests/test_client.py` asserts this behavior — intentional leniency, so treat as tradeoff if kept; but it hides truncated/corrupt server responses and triggers unnecessary loader runs in `get_or_load` hit path.)
     - TS: `code=invalid_response`. Rust: `client.rs:165-170` returns `invalid_response` (`get_rejects_inconsistent_responses` test).
   - Python `SetResult.from_wire` (`models.py:384`) defaults missing `stored` to `True` (`data.get("stored", True)`); TS `setEncoded` (`index.ts:1240`) also defaults `wire.stored === undefined ? true` — a malformed set response `{}` or missing `stored` field can be reported as `stored: true`. Python `get_or_load` then checks `if not set_result.stored:` which passes because of the default `True`. (`entry` is required by daemon and checked in TS `setEncoded` line 1237; Python allows `set_result.entry is None` and synthesizes an `Entry` locally at `client.py:736-751` — masking missing metadata!)

**Smallest KISS fix**:
1. In TS `parseWireEntry`, validate base64 strictly (e.g. regex `^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$` then `Buffer.from`), and check `bytes.byteLength === sizeBytes` and SHA-256 hex of `bytes` equals `checksum.toLowerCase()` (use `node:crypto` `createHash`, already a Node builtin with no runtime dependency; add declaration to `src/node-builtins.d.ts` and rebuild `dist/`). Optionally add the same checksum/size verification in Python `Entry.from_wire` (`hashlib.sha256(value).hexdigest()` stdlib — stdlib only, matches package constraint).
2. Align `_HTTP_STATUS_FALLBACK_CODES` (Python) and `HTTP_STATUS_FALLBACK_CODES` (TS) with `agentcache_protocol::fallback_code_for_status`: `422: policy_violation`, `500..=599: internal` (use range check fallback before `http_error`), and add `300..399 -> invalid_response`. Align TS 3xx non-OK handling (`response.ok` is false for 3xx only when `redirect: "manual"` is set per F-03).
3. Map mid-body read failures uniformly (recommend `invalid_response` for body truncation/parse failures after headers are received, `connection_error` for connect/write/timeout failures; update TS `response.text()` catch to distinguish `err.name === "TimeoutError"` -> `connection_error` timeout vs body termination -> `invalid_response`). Make Python reject `fresh`/`stale` without `entry` (`models.py:342-344` raise `ValueError`) and require explicit `stored` boolean on `SetResult.from_wire` — update `test_get_result_missing_entry_is_a_miss` only if project chooses strictness (AGENTS.md rule: spec-derived behavior changes update spec first if behavior disagrees; spec §5 `GetResponse` implies `entry` on hit and Rust/TS already enforce it, so spec supports strictness).

**Regression test**: Cross-client parameterized wire-fault tests (run same raw responses through Python unit tests with mock server, TS `node --test`, and Rust `crates/agentcache-client/tests/client.rs`): assert identical `code` for corrupt base64, wrong checksum, missing entry on fresh, missing `stored` on set, conflicting Content-Length, non-envelope 422/503, and truncated chunked body.

---

### F-15 (Medium-Low) — Python and TypeScript error messages do not redact the bearer token despite promises in docs

**Type**: Confirmed doc vs implementation bug (security hygiene).

**Root cause**:
- Rust `crates/agentcache-client/src/client.rs:323-325` explicitly redacts: `if !token.is_empty() && error.message.contains(token) { error.message = error.message.replace(token, "<redacted>"); }` (covered by passing test `token_is_redacted_in_debug_and_errors`).
- Python `AgentCacheError` docstring (`clients/python/agentcache/models.py:43`) states `"Never contains the auth token."` and `clients/python/README.md:31-32` states `"Tokens are never logged or included in error messages or repr(client)."` Yet `_parse_error_body` (`client.py:329-335`) copies `error["message"]` verbatim into `AgentCacheError.message` with no token scrubbing (`_request` passes `error` straight through at `client.py:373`).
- TypeScript `AgentCacheError` docstring (`clients/ts/src/index.ts:276`) states `"Messages never contain the auth token."` and `clients/ts/README.md:8` states `"Errors never contain the auth token."` Yet `request` (`index.ts:1178-1182`) copies `errorObj.message` verbatim into `new AgentCacheError(code, response.status, message)` with no token scrubbing.

**Evidence**: mock server returns HTTP 401 with envelope `{"error":{"code":"unauthorized","message":"rejected token SUPERSECRET-TOKEN-987654 was invalid"}}` while client token is `SUPERSECRET-TOKEN-987654`:
- `Python error message: 'rejected token SUPERSECRET-TOKEN-987654 was invalid' contains token? True contains in str(e)? True`
- `TS message: "rejected token SUPERSECRET-TOKEN-987654 was invalid" contains token? true`
Rust scrubbing was verified by reading `client.rs:323-325` and passing `token_is_redacted_in_debug_and_errors`.

**Impact**: a reverse proxy, middleware, or debug error handler that echoes `Authorization` or the offending bearer token in its 401 response body causes Python/TS users who log `str(exc)` (standard practice) to write bearer tokens into logs — the exact outcome the clients promise cannot happen. (Note network-error messages only include `base_url`, which cannot contain userinfo in Rust; Python allows `base_url` userinfo `http://user:pass@host` — `client.py:258` only checks `startswith`, so a `base_url` with userinfo would appear in `self._base_url` in connection errors too.)

**Smallest KISS fix**: mirror Rust's scrubbing on every error path that constructs `AgentCacheError` from server or transport data in Python and TS: if `self._token` is a non-empty string, do `message = message.replace(self._token, "<redacted>")`. In Python pass token into `_parse_error_body` (make it an instance method `self._parse_error_body` and scrub with `self._token`). Also reject userinfo (`@`) in Python/TS `base_url` and strip any `token` substring from messages in transport exception paths as belt-and-suspenders.

**Regression test**: Mock server 401 body contains the client token inside `error.message`; assert `e.message` and `str(e)` do not contain the token and contain `<redacted>`. Add to Python `ErrorTests` and TS `test/client.test.mjs` (TS test name pattern `token is redacted`).

---

### F-16 (Low) — Rust HTTP transport mishandles informational `1xx` responses (`100 Continue`)

**Type**: Confirmed parser bug; not triggered by AgentCache daemon itself because Rust `CacheClient` never sends `Expect: 100-continue` and hyper does not emit unsolicited `100`. Matters if an intermediary injects `100`/`103` or client is pointed at another HTTP server.

**Root cause**: `crates/agentcache-client/src/transport.rs:144-155` sets `head = Some((position, parsed))` only once (`if head.is_none()`). When server sends `HTTP/1.1 100 Continue\r\n\r\n` followed by `HTTP/1.1 200 OK\r\n...`, `parse_head` parses status 100 with `content_length=None, chunked=false`, `expected_total` stays `None`, loop continues reading the 200 response, and `head` is never replaced. `read_response` returns `status: 100` with the 200 body. `request_json` treats 100 as non-2xx (`client.rs:295`) and calls `parse_error_response(100, ...)` -> `fallback_code_for_status(100)` (`error.rs:207` `_` arm) = `invalid_input`.

**Evidence**: `t3b_http_clients.py` section 5 via `agentcache mcp --url <mock> --token tok` `cache_get`:
- Mock raw bytes: `HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\nConnection: close\r\n\r\n{"state":"miss"}`.
- Rust MCP result: `isError=True text='invalid_input (HTTP 100): HTTP 100 response from /v1/get was not an AgentCache error envelope'`.
- Python `CacheClient` against identical mock: `ACCEPTED, state=miss` (`http.client` loops past `100` in `begin()`).
- TypeScript against identical response: `code=connection_error status=0 msg=Could not reach AgentCache daemon for POST /v1/get: fetch failed (UND_ERR_SOCKET)` — undici also rejects unsolicited `100` here. Neither Rust nor TS handles it cleanly, and Rust misclassifies it as client `invalid_input` / HTTP 100.

**Smallest KISS fix**: in `transport.rs` `read_response`, skip informational status codes `100..=199` (except `101`, which is an upgrade — reject `101` explicitly as unsupported) instead of setting `head` on them. Keep consuming bytes until the final non-`1xx` header block is parsed and its body is complete.

**Regression test**: Test in `crates/agentcache-client/tests/client.rs` with mock TCP server returning `100 Continue` + `200 OK` JSON and asserting `client.get` returns `GetState::Miss`.

---

### F-17 (Low) — MCP tool `inputSchema` omits the key requirement and uses character `maxLength` for byte limits

**Type**: Confirmed schema vs runtime/documentation mismatch.

**Root cause and evidence**: `t5_mcp_protocol.py` section 2.
1. Missing key requirement in `inputSchema`:
   - `cache_get_definition` (`crates/agentcache-mcp/src/tools.rs:125`) uses `object_schema(properties, &["namespace"])`.
   - `cache_delete_definition` (`tools.rs:270`) uses `object_schema(properties, &["namespace"])`.
   - `cache_set_definition` (`tools.rs:251`) uses `object_schema(properties, &["namespace", "value", "ttl_ms"])`.
   - `object_schema` (`tools.rs:94-108`) sets only `required` and never emits `anyOf`/`oneOf`.
   - Observed `inputSchema.required`: `cache_get: ['namespace']`, `cache_delete: ['namespace']`. No `anyOf`/`oneOf` on `cache_get`.
   - `crates/agentcache-mcp/README.md:99` documents Required as "`namespace`, key form" (and spec §7 says `key? | schema?+components?` with runtime enforcing one key form). `parse_key` (`tools.rs:343-382`) rejects missing key with tool error.
   - Observed `cache_get` with `{"namespace": "alice/ns"}` (passes `inputSchema` validation!):
     `isError: True text= a key is required: provide either 'key', or 'schema' with 'components'`
   - Impact: schema-aware LLM clients validate tool arguments locally against `inputSchema`, conclude a keyless call is valid, and emit calls that always fail.
2. Character `maxLength` vs byte limits:
   - `provenance.source` `maxLength: 256` (`tools.rs:206`), `producer` `maxLength: 128` (`tools.rs:213`), `uri` `maxLength: 512` (`tools.rs:217`), `subjects` items `maxLength: 128` (`tools.rs:191`). JSON Schema `maxLength` counts Unicode code points; `Provenance::validate` (`crates/agentcache-core/src/model.rs:79-101`) and `validate_subject` check UTF-8 bytes. (`namespace`, `key`, `tags` also have `maxLength` equal to byte limits, but those allow only 1-byte ASCII so chars == bytes there; `key` allows any UTF-8 up to 1024 bytes — `key.rs` `validate` — and `schema` allows only ASCII, so `key` `maxLength: 1024` (`tools.rs:68`) has the same mismatch for non-ASCII raw keys.)
   - Observed:
     - `cache_set provenance.source 200 chars (schema maxLength=256, 400 bytes): isError=True text=provenance.source must be at most 256 bytes`
     - `cache_set subjects ['é'*100] (100 chars, 200 bytes): isError=True text=subject must be 1..=128 UTF-8 bytes`
   - MCP's own pre-validation (`tools.rs:443,456,555`) uses core validators so daemon behavior is consistent — only the JSON Schema constraint disagrees with what passes.

**Smallest KISS fix**:
1. For key requirement in JSON Schema 2020-12, add `anyOf: [{ "required": ["key"] }, { "required": ["schema", "components"] }]` (and `"not": { "required": ["key", "schema"] }` or `oneOf` — careful: `oneOf` with `{"required":["key"]}` and `{"required":["schema","components"]}` already rejects objects with both because then both branches match -> `oneOf` fails! And `{}` matches neither -> fails. So `oneOf: [{required: ["key"]}, {required: ["schema", "components"]}]` alone expresses exactly-one-of key vs schema+components, since `additionalProperties: false` and `key`/`schema`/`components` are the only key properties). Use `oneOf` in `object_schema` for the three keyed tools (extend `object_schema` with an optional extra clauses parameter). Keep `required: ["namespace"]` (and `value`/`ttl_ms` for `cache_set`) and update unit test `modern_tools_list_is_deterministic_with_bounded_schemas` if it checks exact schema keys (deterministic order preserved by `serde_json` `Map` — note default `serde_json` Map is BTreeMap unless `preserve_order` enabled; deterministic either way).
2. For byte lengths in JSON Schema where characters differ from bytes: UTF-8 byte count is always greater than or equal to code-point count. Therefore `maxLength: N` never rejects a string that passes the byte limit (`bytes <= N` implies `chars <= N`). It only under-rejects some invalid strings. Smallest KISS fix: keep `maxLength` as a loose upper bound and note in the property descriptions that the limit is in UTF-8 bytes (already stated in `provenance` and `subject` descriptions), or drop `maxLength` on variable-width fields for clarity.

**Regression test**: Unit test in `crates/agentcache-mcp/src/tests.rs` validating tool `inputSchema` structurally: assert `required` does not pretend key is optional (assert `oneOf` key alternatives present on `cache_get`, `cache_set`, `cache_delete` and absent on `cache_stats`/`cache_invalidate`). Add a JSON Schema validator check in integration test (Python or TS JSON Schema lib in test harness) that `{namespace: "ns"}` fails schema validation.

---

### F-18 (Low-Medium) — `Connection: close` on every request in Rust `CacheClient` and Python `urllib` creates TIME_WAIT socket churn

**Type**: Confirmed resource-exhaustion risk / transport design tradeoff (not a spec violation).

**Root cause**:
- Rust `CacheClient` (`crates/agentcache-client/src/client.rs:29-31` docstring, `client.rs:288` builds `"Connection: close\r\n\r\n"`, `crates/agentcache-client/src/transport.rs:33` opens a fresh `TcpStream` per request, `transport.rs:28` `send_request` has no connection pool). CLI and MCP use this client for every HTTP call.
- Python `urllib.request` (`clients/python/agentcache/client.py:361` `self._opener.open(...)`) opens a new connection per request and sends `Connection: close` (stdlib `AbstractHTTPHandler` behavior).
- TypeScript `fetch` (`clients/ts/src/index.ts:1135`) uses undici's keep-alive connection pool (no forced close).

**Evidence**:
- `t1_leases_and_delete.py` section 3 (2,000 requests each on same daemon):
  ```text
  2,000 requests with Connection: close: 0.443s (4519 req/s), TIME_WAIT before=4132 after=5965 (+1833)
  2,000 requests over keep-alive:     0.248s (8049 req/s), TIME_WAIT after=5798 (+-167)
  ```
- Back-to-back 8,000 requests with 16 threads (`t1b_followups.py`): `Connection: close` 8,000 in 1.81s (4,424 req/s) vs keep-alive 8,000 in 1.18s (6,793 req/s), 0 errors at 8,000.
- TS `fetch` 2,000 sequential `get()` calls (`t2_ts_gol_partc.mjs` section 8): `TIME_WAIT before=3367 after=3353 (delta=-14)` — ~0 new TIME_WAIT sockets (existing TIME_WAITs aged out).
- Sustained-rate math from measured behavior and read-only Windows network config (`netsh interface ipv4 show dynamicport tcp` -> `Start Port: 49152, Number of Ports: 16384`; registry `TcpTimedWaitDelay` unset -> default 120 s):
  - Every `Connection: close` request consumes one ephemeral source port for ~120 s in `TIME_WAIT` (client closes first in `CacheClient` after receiving full response — and server closes on `Connection: close`, whoever closes first holds TIME_WAIT; measured +1,833 new TIME_WAIT sockets per 2,000 requests confirms our client side accumulates them).
  - Sustainable long-run `Connection: close` rate on Windows defaults is `16,384 ports / 120 s ≈ 136 connections/s` per target `(IP, port)` before accounting for baseline TIME_WAIT from other local apps (baseline TIME_WAIT was ~3,300–5,900 on this machine during tests).
  - Sustaining 4,400 req/s or even 200 req/s continuously for ~2 minutes exhausts 16,384 ephemeral ports, leading to `WSAEADDRINUSE` (`os error 10048`) connect failures or multi-second SYN retransmission stalls. Bursts above ~12,000 connections within <120 s also approach exhaustion.

**Smallest KISS fix**: reuse HTTP connections for `CacheClient` calls. KISS options: add a small per-`CacheClient` connection pool (keep a `Vec<TcpStream>` keyed by nothing since client has one endpoint, or a single `Mutex<TcpStream>` per client with reconnect-on-stale) and drop `Connection: close` header (send `Connection: keep-alive` or HTTP/1.1 default keep-alive; server handles keep-alive — proven by 8,000 keep-alive requests in 1.18s). Ensure stale idle connection retry handles a server that closed an idle connection (`Write`/`read==0` before response -> retry once on fresh connection). For Python, switch `_request` to thread-local `http.client.HTTPConnection` keep-alive (stdlib only) instead of `urllib` — also gives control over redirects (F-03) and response size cap (F-14/hardening).

**Regression test**: Rust test asserting two sequential `client.get()` calls reuse one TCP connection (mock server counts accepted connections, without `Connection: close` in requests) and reconnects transparently when mock server closes keep-alive between requests. Measure TIME_WAIT delta stays near 0.

## 5. Design tradeoffs and verified-correct behavior (not confirmed bugs)

These items were explicitly tested or requested for review and match the specification and/or project docs. Where a tradeoff carries real operational risk, the risk and a non-breaking mitigation are noted.

### 5.1 Leases (daemon `crates/agentcache-daemon/src/leases.rs`, `server.rs`)

Tested by `t1_leases_and_delete.py` (sections 1–2), `t8_extra_checks.py`, and `suite_b.py`.

1. **Cap of 10,000 active leases works as specified.** Tested the real cap (no lower override needed; 8 keep-alive connections, ~2 s wall time, modest RAM):
   - 10,000 distinct keys all returned `200 status="acquired"` in 1.99 s.
   - 10,001st returned `HTTP 429 {"error": {"code": "rate_limited", "message": "too many active load leases"}}`.
   - Acquiring an already-leased key while at cap returned `200 status="wait"` (cap check runs after active-key lookup, `server.rs:547-559` and `docs/protocol.md:646`).
   - Stats showed `active_leases=10000`, `rate_limited=1`. After releasing one lease, a new acquire succeeded (`200 acquired`).
   - Lazy expiry purges (`leases.rs:30-32`) run before cap check on acquire, so expired leases do not consume cap slots. Expired purges do not increment `lease_releases` (matches `docs/protocol.md:530`).

2. **Non-reentrant leases — even same principal gets `wait`.** Duplicate acquire by the same principal on the same key returned `200 status="wait" retry_after_ms=50` (`server.rs:547` keys leases by `(namespace, disk_id)`, not principal). Per spec §5 ("Lease held -> `wait`"). Tradeoff: a recursive `get_or_load` on the same key from inside its own loader deadlocks against itself until `wait_timeout_ms` (or until outer lease expires if `wait_timeout_ms > lease_ms`), then raises `timeout` and releases outer lease. Callers must not nest `get_or_load` on the same key; documenting this in READMEs is a cheap UX win.

3. **Holder crash and expiry behave correctly; late expired-holder writes cannot overwrite new holder.**
   - Killed child holder (`lease_ms=800`): immediate reacquire returned `wait`; reacquired after expiry (~787 ms additional).
   - Lease `l1` (`lease_ms=300`) left to expire; second caller `bob` acquired `l2` and stored `b"from-bob"`; holder `alice`'s late `set` with expired `l1` got `HTTP 409 lease_invalid` and final cached value remained `b'from-bob'`. Correct per spec.

4. **Release rules are correct.** Non-owner (`bob`) release of `alice`'s lease returned `200 {'released': False}` and `alice`'s lease still stored successfully. Releasing an unknown id or already-consumed lease returned `{'released': False}` (`server.rs:598-607`, `leases.rs:57-61`).

5. **Snapshot breadth — what rejects a lease and what does not.**
   - Unrelated `set` writes to other keys in the same namespace: `HTTP 200 stored=True` on lease-backed set — lease does **not** reject on unrelated ordinary writes (`namespace_snapshot` only reads generation records, `generation.rs:265-289`).
   - `invalidate` of an **unrelated tag** in the **same namespace** (entry carries a different tag `my-own-tag`): `HTTP 409 code=lease_invalid msg="lease was invalidated by a generation change"`.
   - `invalidate` in a **different namespace**: `HTTP 200 stored=True`.
   - This matches spec §5 line 216 ("all tag and subject generations currently stored for that namespace") and `docs/protocol.md:621` explicitly. **Design tradeoff**: coarse namespace-wide barrier invalidates in-flight loads in the same namespace even when entries share no tags. In shared-tenant namespaces with frequent tag invalidations, this causes cross-key lease aborts — which directly amplifies Python's early give-up (F-08) and TS's retry storm (F-07). Finer-grained snapshots would require a spec change (only the entry's tags/subjects + namespace generation), so treat as v0.1 spec tradeoff; mitigate client-side via bounded backoff.

6. **Lease retained on store failure; consumed on success; scoped to key and owner.** Verified live: lease-backed `set` of 30 KB with global disk quota 20 KB returned `HTTP 507 quota_exceeded`; retrying the **same** `lease_id` with 5 B returned `HTTP 200 stored=True` (matches `docs/protocol.md:640` and `server.rs:408-411`). Successful lease-backed set removes lease and increments `lease_releases`.

7. **In-memory leases on daemon restart and client retry behavior.** Leases live in `Mutex<LeaseTable>` in memory (`state.rs:64`); a restarted daemon has an empty table. Tests (`t2b_py_gol_rest.py` section 8, `t2_ts_gol_partc.mjs` section 7):
   - **Fixed port + config token, daemon restarts while loader runs**: loader's old `lease_id` is unknown to new daemon -> `set` gets 409 `lease_invalid` -> client retries acquire once -> Python succeeded (`state=fresh`, `loader_calls=2`, 0.59 s); TS succeeded (`result='v-after'`, `loaded=true`, `loaderCalls=2`).
   - **Daemon down at moment of `set` (restart gap)**: `set` fails `connection_error`. Neither Python nor TS retries `connection_error` (`Python`: `code='connection_error' status=None loader_calls=1`; `TS`: `code=connection_error status=0 loaderCalls=1`), even with `wait_timeout_ms=30000`. Callers doing `get_or_load` get an exception rather than transparent recovery if the daemon is mid-restart during `set`/`lease/acquire`. **Tradeoff / improvement candidate**: retry `connection_error` inside `get_or_load` until `deadline` (with 50–100 ms backoff) would make restarts much more resilient; currently only `wait` and `lease_invalid` are retried.
   - **Restart on ephemeral port (`port=0`) with generated token**: new daemon gets new URL and new token; existing `CacheClient` instance pins old `base_url`/`token` (`Python`: `ce.get` failed `connection_error` to old port `54011` while new daemon was on `54026`; `TS`: `this.resolved` cached at `index.ts:1107`; Rust `discover` resolves once). Newly constructed client works (`state=fresh`). **Tradeoff**: TS README line 83 explicitly documents creating a new client after a restart with new port/token; Python README does not mention this. Recommend adding the same sentence to `clients/python/README.md` (and Rust client docs) and catching `connection_error` on idempotent `get` in users' code or adding a `refresh()` method.

### 5.2 `expected_version` TOCTOU scope

- For disk-persisted entries inside one daemon process, `HybridCache::delete` holds `mutation_lock` (`hybrid.rs:491`) across version check, `disk.load`, `disk.delete`, and `l1.remove`, and `store` holds the same lock (`hybrid.rs:386`). So there is no classic concurrent-check-then-delete TOCTOU between two HTTP `set`/`delete` calls in the same daemon (0 non-200 errors and atomic version matching in 540-delete stress test; `suite_b.py` `test_expected_version_prevents_stale_delete` passes).
- Limitations documented in README line 259: multi-process in-process `HybridCache` instances on the same disk are not protected across processes (only one disk owner can hold `cache.lock` anyway). The real defect is L1-versus-disk version divergence (F-06), not check/act locking.

### 5.3 Auth, scopes, and non-admin MCP access

Tested by `t5_mcp_protocol.py` section 3 and `suite_a.py` / `suite_b.py` (all pass).

- **Non-admin MCP user cannot use `cache_stats` or `agentcache://stats` for data.** With principal `alice` (`admin: false`, `namespaces: ["alice/*"]`):
  - `tools/list` still lists `cache_stats` (description explicitly warns: `"Forbidden requests return a tool error"`). Calling it returns `isError: true`, `structuredContent` absent, text `forbidden (HTTP 403): admin principal required`.
  - `resources/list` still lists `agentcache://stats`. Reading it returns JSON-RPC error `code: -32603`, message `Failed to read cache statistics: forbidden (HTTP 403): admin principal required`.
  - **Tradeoffs** (documented at `docs/protocol.md:749`, `crates/agentcache-mcp/README.md:150`, `server.rs:388-408`, `tools.rs:37`):
    1. Advertising `cache_stats` and `agentcache://stats` unconditionally in list responses is normal for static MCP tool lists (per-token dynamic tool lists are nonstandard and complicate caching; `cacheScope` on list responses is `"public"` — note for caching-aware modern clients, `cacheScope: "public"` on `tools/list` is fine because schemas do not vary by token).
    2. Returning JSON-RPC `-32603` ("Internal error") for an expected `403 forbidden` on `agentcache://stats` misclassifies permission errors as server faults — `server.rs:400-407` maps every `backend.stats()` error (`401`, `403`, `connection_error`, `500`) to `-32603`. Smallest improvement if desired without breaking MCP schema: use `-32603` only for serialization/internal failures and return a structured read result or resource error data carrying `error.code`/`status` (changing `-32603` would require updating `README.md:150` and `tests.rs` `stats_resource_failure_returns_internal_jsonrpc_error` — so keep `-32603` and document, or include `code`/`status` in `error.data` additively).
- **`agentcache://policy` shows default limits, not effective limits.** `resources.rs:42-44` returns `max_entry_bytes: 16777216`, `max_ttl_ms: 604800000`, `max_stale_ms: 86400000`. With daemon `max_entry_bytes: 2048`, observed `agentcache://policy` reported `max_entry_bytes=16777216`. Documented in `resources.rs:32-33` and README line 148 ("lists ... the v0.1 default limits") and field note in `"notes"`, but resource name is `"Server policy"` and keys are `max_entry_bytes` — an LLM agent reading it will likely treat 16 MiB as the server's max. Cheap non-breaking fix: add `effective_max_entry_bytes` fetched from daemon config/stats? Stats does not expose limits; simplest KISS is rename keys to `default_max_entry_bytes` (breaking for consumers) or add clear `description` on resource and keep note — already in `notes`; acceptable v0.1 tradeoff, highlight for doc readers.
- **No privilege escalation or dangerous tools over MCP.**
  - Out-of-scope `cache_get` -> `structuredContent={'state': 'miss'}` (spec §5 line 221 "Unauthorized `get` returns an ordinary miss").
  - Out-of-scope `cache_delete` -> `isError: true` `forbidden (HTTP 403)`.
  - Passing extra `"admin": true` argument -> `isError: true` `unknown argument 'admin'`.
  - Tools exposed are exactly `cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, `cache_stats`; resources only `agentcache://policy` and `agentcache://stats`. No erase, prune, clear-all, or enumeration surface.

### 5.4 MCP dual-era detection and state across one stdio stream

Tested by `t5_mcp_protocol.py` section 1 and official MCP `2026-07-28` docs (`https://modelcontextprotocol.io/specification/2026-07-28/server/discover`, `.../basic/versioning`).

- **Modern `_meta` detection is truly per request**: after legacy `initialize` sets `legacy_session = true` (`server.rs:316`), a `ping` carrying modern `_meta` still returns `resultType: "complete"` and `_meta.serverInfo` (`determine_era` checks `has_modern_version` before `legacy_session`, `server.rs:291-300`). Modern requests missing `_meta.protocolVersion` get `-32602` and unsupported versions get `-32022` (including on `server/discover`, per official `RequestParams` requiring `protocolVersion` — verified in official `schema.ts` snippet and unit test `tests.rs:456`).
- **`legacy_session` is sticky per stdio process — matches official spec.** Observed: after `initialize`, even after a subsequent `server/discover`, a `tools/list` without `_meta` returns legacy shape (no `resultType`). Official MCP `2026-07-28` versioning text says: "`initialize` request selects legacy semantics, scoped to the stdio process (stdio)... A request carrying modern per-request `_meta` is served statelessly according to this revision." Since modern clients always attach `_meta` to requests (`RequestMetaObject.protocolVersion` required), sticky `legacy_session` for `_meta`-less requests conforms to spec. Only a hybrid caller that both ran `initialize` and later omits `_meta` while expecting modern shape would see legacy fields — per spec it should attach `_meta` for modern requests. Not a bug.
- **`initialize` with `"2026-07-28"` responds `"2025-11-25"` and selects legacy.** `handle_initialize` (`server.rs:312-316`) checks only `LEGACY_PROTOCOL_VERSIONS`. `initialize` is the legacy handshake method by definition (`initialize` is always `Era::Legacy`, `server.rs:285-286`); official spec says `initialize` selects legacy semantics, and handshake servers respond with a version they support. Not a bug; documented in `server.rs:13`.
- **Fresh connection without `_meta` returns `-32602`.** Matches `docs/protocol.md:742` and `crates/agentcache-mcp/README.md:179`. Legacy clients must call `initialize` first.
- **`server/discover` includes extra top-level `serverInfo`.** Documented intentional compatibility addition (`crates/agentcache-mcp/README.md:176-178`) because `suite_b.py:344` checks top-level `serverInfo`. Official `DiscoverResult` uses `_meta["io.modelcontextprotocol/serverInfo"]` (also present and correct in AgentCache). Extra field is tolerated by JSON Schema objects by default.

### 5.5 MCP tool outputs and size handling

- **Success shape is consistent**: observed `isError=False`, `structuredContent == json.loads(content[0].text)` is `True`, and `content_type` reflects `value_encoding` defaults (`cache_get` hit returns daemon `GetResponse` JSON including base64 `value` and metadata, matching spec §7).
- **Error results omit `structuredContent` and put plain text in `content`**: observed tool policy error result keys `['_meta', 'content', 'isError', 'resultType']` (modern wrapper adds `_meta` and `resultType`), text `policy_violation (HTTP 422): restricted entries require encryption to be persisted to disk`. This is explicitly documented (`docs/protocol.md:745`, `crates/agentcache-mcp/README.md:130`) and tested (`tools_call_protocol_errors_are_distinct_from_tool_errors`), but spec §7 line 284 says "`content: [...]` and `structuredContent` with the JSON result" without an error exception. **Design/doc tradeoff**: update spec §7 wording in a future revision to mention `isError: true` error results, or include a `structuredContent` error object (`{"error": {"code": ..., "message": ...}}`) — additive for clients that ignore `structuredContent` on errors, and helps modern MCP clients parse errors deterministically. Callers must check `result.isError` (and/or JSON-RPC `error`) and not assume `structuredContent` is present.
- **MCP `cache_get` output size is unbounded and double-encodes base64** (`server.rs:524-533`). Measured (`t7b_limits_and_early401.py` section B):
  ```text
  4 MiB entry (set HTTP 200): single MCP stdout line = 11,185,901 bytes (10.67 MiB, 2.67x plaintext), parsed in 0.38s, has structuredContent=True
  16 MiB entry (set HTTP 200): single MCP stdout line = 44,740,335 bytes (42.67 MiB, 2.67x plaintext), parsed in 1.53s, has structuredContent=True
  ```
  Why 2.67x: base64 expands by 4/3 (~1.33x), and the full entry JSON appears twice — once inside `content[0].text` as an escaped JSON string and once in `structuredContent`. For default 16 MiB max entry size, a single `cache_get` emits a ~42.67 MiB newline-delimited JSON-RPC frame (~11M+ tokens if pasted into an LLM context!). Spec §7 calls tools "bounded, deterministic schemas" (schemas are bounded; tool output values are bounded only by cache `max_entry_bytes`). Documented shape (README `cache_get` returns `GetResponse` + `structuredContent`), so classify as **design tradeoff with high operational risk for MCP hosts and LLM context windows**. Mitigations (KISS): document the 2.67x wire amplification in MCP README; consider optional `include_value` (default true for compat) or MCP-specific max return size guard, or avoid duplicating `value` in `content[0].text` (but `docs/protocol.md:745`/README require `text` be the JSON result — changing needs doc + test update).
- **Size limits and body limits on daemon work correctly.**
  - MCP `cache_set` of 5,000 B value with daemon `max_entry_bytes=1024` -> `isError=True` text `too_large (HTTP 413): value is 5000 bytes; max_entry_bytes is 1024` (proper code in message).
  - Daemon HTTP chunked request with `Transfer-Encoding: chunked` (no `Content-Length`), 1,200,065 bytes body against computed `body_limit` 1,049,942 -> clean `HTTP 413` JSON envelope `{"error":{"code":"too_large","message":"request body exceeds the 1049942 byte limit"}}`, daemon stays healthy afterwards. Base64 body-limit formula invariant in `AGENTS.md` holds.

### 5.6 MCP auto-start on Windows — verified strengths and tradeoffs

Tested by `t6_mcp_autostart.py` sections A–C, `crates/agentcache-mcp/src/tests.rs` (26 tests pass), and `suite_b.py`.

- **Windows handle inheritance guard works** (`crates/agentcache-mcp/src/daemon.rs:19-83,230-239` plus `Stdio::null()`/`Stdio::from(log_file)`):
  - Cold auto-start with MCP `stdout` and `stderr` kept as real OS pipes: MCP served `server/discover` and `cache_set` (`isError=False`), then exited `rc=0` in **2 ms** after stdin close.
  - Both MCP `stdout` and `stderr` pipes reached EOF immediately (`stdout_done=True (extra bytes=0)`, `stderr_done=True (stderr extra bytes=0)`) while auto-started daemon kept running — proving the auto-started daemon does **not** hold the MCP host's stdio pipes open. This confirms the `AGENTS.md` Windows invariant is intact.
  - Auto-started daemon stayed healthy after MCP exit (`health HTTP 200`, different pid from MCP pid), wrote `daemon-auto.log` (`agentcache daemon listening on http://127.0.0.1:...`), and was cleanly stoppable afterwards.
- **Existing config-mode daemon with token override works without auto-start**: `agentcache mcp --home <home> --token cfg-alice` and `AGENTCACHE_TOKEN=cfg-alice` both connected to the existing daemon, left `daemon.json` unchanged, and process count for home remained `1`.
- **Stale `daemon.json` in generated-token mode recovers via auto-start**: after `kill()` of generated-token daemon, MCP auto-started a new pid with a fresh token and `cache_set` succeeded.
- **Startup failure handling for broken binary/home**: `tests.rs` passing tests `auto_start_fails_fast_when_home_is_a_file`, `auto_start_reports_missing_binary`, and `auto_start_reports_early_exit_with_log_path` cover early-exit/missing-binary clean failure with log path and `terminate` cleanup when `connect_discovered` returns `Fatal` mid-loop (`daemon.rs:264`). Auto-start without `--url` leaves auto-started daemon running on MCP exit by design (so subsequent agents/clients reuse the daemon); users stop it with `agentcache stop --home <home>`.

### 5.7 Daemon locks, port conflicts, stale discovery, `stop` timing, SIGKILL recovery

Tested by `t4_daemon_lifecycle.py`, `t4b_lifecycle_rest.py`, `t4d_lifecycle_last.py`, `suite_b.py`.

- **`daemon.lock` and `cache.lock` files persist on disk after shutdown.** Only the OS file lock is released (`HomeLock` drops `File` at `runtime.rs:76-104`); files are never unlinked. This is correct lock-file hygiene (unlinking a lock file lets another process create a new inode and lock it while the first process still holds the old inode). Spec §5 line 191 requires removing `daemon.json` on graceful shutdown — verified `daemon.json` is removed (`daemon.json present=False` after clean exit, `rc=0`). `daemon.lock` cleanup issues arise only in `doctor` (F-12).
- **Port conflicts fail cleanly**: `serve --port <occupied>` exited `rc=1` with `error: failed to bind 127.0.0.1:<port>: Only one usage ... (os error 10048)`, wrote no `daemon.json`, and the same `home` started cleanly on a free port immediately afterwards (locks released on early `Err` return from `runtime.rs:174-179`). Minor side effect: `SqliteDiskStore::open` runs at `runtime.rs:161` before `bind` at line 174, so failed binds still run startup recovery on `cache/` before failing to bind — harmless (recovery is idempotent), not a bug.
- **Second daemon on same home fails safely**: exited `rc=1` with `another AgentCache daemon is already running for this home: lock ...\daemon.lock is held`. Running daemon's `daemon.json` stayed byte-identical and healthy.
- **`stop` returns before process exits (documented tradeoff)**: `docs/protocol.md:603` says "The HTTP response is written before shutdown completes." Measured `stop` CLI returned in ~10–11 ms and old daemon exited ~2–3 ms after `stop` returned on idle daemon. Under concurrent write load (`t4d` section 3, 16 threads writing 32 KB entries), `stop` CLI took 161–394 ms (its HTTP request waited behind busy event loop per F-05) and replacement `serve` acquired lock cleanly in **8/8 attempts** (0 `HomeLocked` failures). Combined with F-04 (stalled connection), however, `stop` returning `ok=true` can precede exit by unbounded time — fix F-04 to bound that window.
- **Stale `daemon.json` after SIGKILL and port reuse**:
  - After SIGKILL, `daemon.json` and `daemon.lock` remain on disk; `doctor --json` correctly reports `rc=1, ok=false, daemon.running=false, lock.state=free` when port is closed.
  - Clients do not health-check `daemon.json` on construction (`CacheClient::discover`, Python `__init__`, TS `resolveConfig`): Python `CacheClient(home=...)` constructed fine against dead-port `daemon.json` and `get` then failed `connection_error` (`WinError 10061`). Documented behavior (Rust client docstring, TS README) — tradeoff.
  - If the stale port is later bound by a **different** healthy daemon/process, clients connect there and fail with `401 unauthorized` (`CLI get rc=1 stderr='error: get failed: unauthorized (HTTP 401)...'` observed), and `doctor` can falsely report healthy if lock file exists (F-12). Starting a fresh daemon on the same home overwrites stale `daemon.json` and recovers persisted entries from WAL (verified `state=fresh val=b'survive-crash'` after hard kill and restart).

### 5.8 Client timeouts, response caps, base URL validation, and socket-read semantics

- **Timeout semantics differ (per-syscall vs wall-clock deadline) — verified**:
  - Python `timeout` passes to `urllib` (`client.py:361`), which sets socket `settimeout` per blocking operation. Server trickling 2 bytes every 0.2 s of `{"state":"miss"}` with `timeout=0.5` succeeded in **1.60 s** (`returned state=miss after 1.60s`) — never tripping timeout because each read arrives within 0.5 s.
  - Rust transport sets `set_read_timeout`/`set_write_timeout` (`transport.rs:82-86`) — same per-syscall semantics (not tested with trickle, code-verified identical mechanism).
  - TypeScript `fetch` uses `AbortSignal.timeout(this.timeoutMs)` (`index.ts:1131`) — wall-clock deadline. Same trickle (~2.4 s total, 1 byte/150 ms) with `timeoutMs=500` aborted at **503 ms** (`code=connection_error status=0 ... The operation was aborted due to timeout`). TS `connection_error` on timeout is documented (`README.md:240`); Rust `connection_error` on timeout is also documented (`client.rs` `timeout` code mapping). Python trickle behavior is standard `urllib` tradeoff. Document `timeout` as an inactivity timeout in `clients/python/README.md` (currently the README mentions the `timeout` parameter only in the constructor signature code block, not its per-socket semantics).
- **Response byte limits**:
  - Rust enforces `MAX_RESPONSE_BYTES = 64 MiB` (`transport.rs:12`): raw `Content-Length: 73400320` (70 MiB) header without sending body was rejected immediately with `invalid_response: response from ... exceeds 67108864 bytes` — good.
  - Python `response.read()` and `exc.read()` (`client.py:362,365`) have no byte cap: 20 MiB JSON response accepted in 0.05 s. TS `await response.text()` (`index.ts:1151`) has no byte cap: 20 MiB accepted in 60 ms. On loopback against own daemon, responses are bounded by max entry size (~22.4 MB base64 for 16 MiB default, which exceeds... 22.4 MiB is well under 64 MiB; if operator sets `max_entry_bytes` > 48 MiB, daemon body cap 64 MiB caps uploads anyway per spec). Against a faulty/malicious endpoint, Python/TS can allocate unbounded memory — hardening gap rather than spec bug; KISS cap at e.g. 64 MiB (matching Rust) with `invalid_response` when exceeded.
- **Base URL validation**:
  - Python (`client.py:258-268`) only checks prefix `http://` or `https://`: `base_url="http://"` is accepted and `rstrip("/")` turns it into `"http:"`, so later calls fail `AgentCacheError code='connection_error' msg='... at http:: no host given'`. Also accepts userinfo and paths. KISS: use `urllib.parse.urlsplit` and validate non-empty `hostname`, valid port, no userinfo, and loopback host (see F-02).
  - TS `normalizeBaseUrl` (`index.ts:449-461`) uses `new URL` so `"http://"` is rejected with `invalid_input`, allows paths and remote hosts (path handling: `trimmed.replace(/\/+$/, "")` + pathname concatenation works for subpath prefixes).
  - Rust `parse_loopback_url` is strict and well tested (`url_validation_accepts_only_loopback_http` passes).

### 5.9 CLI UX and exit codes

Tested by `t7_cli_and_limits.py` section 1. Several behaviors are explicitly asserted by `crates/agentcache-cli/tests/cli.rs` — they are intentional, but create real traps for scripts. Clearly labeled tradeoffs:

1. **Trailing newline on non-JSON `get` creates output collisions** (`main.rs:408-416`; asserted in `cli.rs:272-275`):
   - Stored `'hello'` vs stored `'hello\n'`: both produce `get` stdout `b'hello\n'`, `rc=0`.
   - Stored `''` (empty string) vs stored `'\n'`: both produce `get` stdout `b'\n'`.
   - README line 93 says "`get` prints the value as text when it is valid UTF-8, otherwise as base64" — omits that a trailing `\n` is appended when missing. Document that sentence addition in README.
2. **Binary values print base64 text indistinguishable from literal base64 strings** (`main.rs:417-425`, documented README line 93, tested `cli.rs:318-319`):
   - Stored binary bytes `00fffe89504e47` (7 bytes) via `set --file` -> `get` stdout is `b'AP/+iVBORw==\n'` (13 bytes), **byte-identical** to `get` of a stored literal text string `"AP/+iVBORw=="`. Piping `agentcache get ns k > out.bin` for binary data writes base64 text, not binary bytes.
3. **`get` on a miss prints `miss\n` to stdout and exits 0** (`main.rs:395-397`, asserted in `cli.rs:314-316`):
   - Cache **HIT** of literal value `"miss"` vs **true MISS**: both produced `stdout=b'miss\n' rc=0` — completely indistinguishable without `--json`.
   - `get --json` on miss produces `b'{"state":"miss"}'` with `rc=0`.
   - Risk: `agentcache get ns key --home ... > result.txt` writes the text `miss` into a data file and returns shell success on a cache miss. Scripts must use `--json` and inspect `.state` (and `.entry.value` base64 for exact bytes). Adding an opt-in flag like `--fail-on-miss` (or documenting `--json` as the only lossless machine interface) is a small non-breaking improvement.
4. **`delete --expected-version` mismatch exits 0**: wrong `expected_version` produced `stdout=b'deleted=false' rc=0`; actual delete produced `b'deleted=true' rc=0`. Intentional; scripts must parse output or use `--json` and check `.deleted`.
5. **Encoding and exit codes verified**:
   - Non-ASCII UTF-8 `--value` round-trips exact bytes (`get` hex `68c3a96c6c6f20e4b896e7958c0a` == UTF-8 bytes of `héllo 世界` + `\n`) — `write_all` of raw UTF-8 bytes avoids console codepage mangling.
   - Exit codes: `0` on command completion (including miss / `deleted=false`), `1` on runtime error (stderr `error: <code> (HTTP <status>): <msg>`, tokens redacted by Rust client), `2` on clap usage error (`get --bogus-flag` -> `rc=2`). Error messages are clear and include stable codes.

## 6. Summary of recommended fix order

1. **Contain token exfiltration first**: F-02 (pair URL and token from same source + loopback-only URLs in Python/TS), F-03 (disable redirects in Python, manual in TS), F-15 (redact token in Python/TS error messages). All small, localized edits with fast unit tests.
2. **Stop MCP auto-start from destroying config/encrypted state**: F-01 and F-10 (never spawn unconfigured `serve` over config-mode homes; health-check `info.url` without token before declaring missing-token fatal; do not let `AGENTCACHE_URL` steer home resolution or readiness loop; verify token auth before returning client). Update spec/doc notes if behavior of auto-start on config-mode stale homes is specified more explicitly.
3. **Fix daemon availability under faults**: F-04 (bound `with_graceful_shutdown` with timeout) and F-05 (`spawn_blocking` for cache calls + do not hold `leases` Mutex across `cache.set`), F-09 (drain request body on early 401).
4. **Fix `expected_version` correctness**: F-06 (L1-first current version check matching `get`, expiry-aware version peek, correct shadowed disk documentation).
5. **Align `get_or_load`/`getOrLoad` budgets and retries**: F-07 (backoff + cap + lease expiry pre-check in TS), F-08 (deadline-bounded retries and HTTP timeouts, consistent `timeout` on deadline expiry in Python and TS, `connection_error` retry decision documented).
6. **Clean up client consistency and CLI/doctor polish**: F-12 (`doctor` real lock check), F-13 (env vars in Python/TS or doc alignment), F-14 (strict base64/size/checksum in TS, fallback code alignment, strict response shape), F-17 (schema `oneOf`), F-16 (`1xx` loop in Rust transport), F-18 (keep-alive pooling in Rust client / `http.client` in Python), plus doc clarifications for tradeoffs in §5.

## 7. Reproduction script index (temporary audit artifacts)

All scripts below live under `C:\Users\garen\AppData\Local\Temp\opencode\agentcache-audit\` and clean up their child processes on exit. They use debug binary `D:\Projects\hybrid-cache-for-agents\target\debug\agentcache.exe` and import Python client from `clients/python` or built TS from `clients/ts/dist/index.js` without editing either.

| Script | Covers |
| --- | --- |
| `auditlib.py`, `mockhttp.py` | Shared process/daemon/MCP-stdio harness, keep-alive client, mock HTTP/raw-socket servers, home cleanup |
| `t1_leases_and_delete.py` | Lease crash/expiry/ownership/snapshot breadth, real 10,000 cap, TIME_WAIT churn sample, `expected_version` concurrency & memory-over-disk |
| `t1b_followups.py` | L1 eviction stale-disk resurrection, expired `peek_version`, 8,000-request A/B keep-alive vs close |
| `t2_py_gol.py`, `t2b_py_gol_rest.py` | Python `get_or_load` coalescing, loader errors, 401/403/400/422 non-retries, 1-retry cap, slow loader, deadline ignore, 5xx release, daemon restart cases |
| `t2_ts_gol.mjs`, `t2_ts_gol_partb.mjs`, `t2_ts_gol_partc.mjs` | TS `getOrLoad` coalescing, `loaded` flag, permanent errors, 1,375-calls/500ms retry storm, slow loader, deadline ignore, corrupt base64, non-envelope codes, env vars, restart, keep-alive socket reuse |
| `t3_http_clients.py`, `t3b_http_clients.py`, `t3_ts_http.mjs` | Token borrowing via `base_url`/`AGENTCACHE_URL` across Python/CLI/MCP/TS, 302/307 cross-port redirect behavior, trickle timeout, 20 MiB bodies, conflicting CL, truncation, `100 Continue`, non-envelope fallback codes |
| `t4_daemon_lifecycle.py`, `t4b_lifecycle_rest.py`, `t4c_lifecycle_precise.py`, `t4d_lifecycle_last.py`, `t4e_ctrlc_bcast.py` | Slowloris shutdown hang, `stop` vs exit race, port conflict, second daemon, SIGKILL recovery & stale discovery, port reuse `401` and `doctor` false positive, worker starvation timeline, Ctrl-Break exit code, Ctrl-C control experiments |
| `t5_mcp_protocol.py` | Dual-era per-request detection and sticky `legacy_session`, `id` handling, tool schema mismatches, success/error result shapes, non-admin stats/resource access, policy resource defaults |
| `t6_mcp_autostart.py` | MCP cold auto-start pipe inheritance & daemon survival, config live token discovery, stale generated vs stale config `daemon.json`, unconfigured auto-start data loss/401s, `AGENTCACHE_URL` F1/F2 auto-start failures |
| `t7_cli_and_limits.py`, `t7b_limits_and_early401.py`, `t7c_wrong_token_clients.py`, `t8_extra_checks.py`, `t8_ts_extra.mjs` | CLI byte collisions/miss/base64/UTF-8/exit codes, MCP output line sizes (4 & 16 MiB), chunked 413 envelope, early-401 resets across clients and repeatability, lease retention after quota error, TS 20 MiB and `100 Continue` |
