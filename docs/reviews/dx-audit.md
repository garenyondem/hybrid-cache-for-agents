# AgentCache DX and KISS Audit

Date: 2026-12-23. Auditor role: new engineer integrating AgentCache into an AI agent on Windows.

Scope and constraints honored:
- This audit did not modify product code, the root `README.md`, the spec, or repository tests. A SHA-256 manifest of 488 pre-existing repository files (excluding `target/`, `node_modules/`, `__pycache__/`) taken before tests showed zero changed and zero removed files at the end.
- Builds, virtual environments, `npm` installs, `tsc` runs, `mypy` runs, and daemons ran under `C:\Users\garen\AppData\Local\Temp\opencode\dx-audit-20261223-010035` (referred to below as `<AUDIT>`). An isolated `USERPROFILE` and `HOME` redirected default-home tests away from the real profile.
- Generated artifacts that Python tooling wrote into the checkout (`clients/python/agentcache.egg-info`, `clients/python/build`, and new `.mypy_cache/3.13/cache.*.db` files) and a redirected `serve.log` from our Git Bash test were removed. Pre-existing `.mypy_cache` JSON files were left intact. Zero baseline files changed.
- Global packages were not changed. After testing, system `python -m pip show agentcache mypy` returned `Package(s) not found`. Global `npm ls -g --depth=0` listed only the pre-existing `@opencode/cli` and `pnpm`.
- Other sessions ran audits concurrently on this machine. Their daemons and `docs/reviews/core-disk-audit.md` were left untouched. Only processes and files created by this audit were cleaned up.

## Environment

| Item | Observed value |
| --- | --- |
| OS | Windows 11 x64 |
| PowerShell | Windows PowerShell 5.1.26100.10248 (`powershell.exe`). `pwsh` (PowerShell 7) is not installed. |
| Bash | Git Bash (`C:\Program Files\Git\bin\bash.exe`, MSYS) |
| Python / pip | Python 3.13.14, pip 26.1.2. System `setuptools` is absent (`ModuleNotFoundError`). |
| Node / npm | Node v26.15.1, npm 11.21.3 |
| Rust | cargo 1.100.1, rustc 1.100.1 (`x86_64-pc-windows-msvc`) |
| TypeScript | tsc 5.9.3 from `clients/ts/node_modules` (installed into temp copies for consumer runs) |
| Type checker (test only) | mypy 2.5.0 in a temp venv |
| PowerShell ExecutionPolicy | All scopes `Undefined` (`Get-ExecutionPolicy -List`), so Windows client default `Restricted` applies. |

## Summary verdict

The cache engine, locking, leases within their time budget, and release build are solid. The first 30 minutes for an application developer are fragile because the surfaces around the engine do not agree with each other. Root `README.md` fails verbatim in Windows PowerShell and fails verbatim in Python and TypeScript paths. Clients expose three different discovery and token rules. MCP auto-start is both the best onboarding feature and the source of three reliability or configuration hazards: a startup race, blind config replacement, and hidden `AGENTCACHE_URL` interference.

What works well and should be preserved:
- Release build speed is good: 20.071 s cold wall time into an empty `CARGO_TARGET_DIR`, 0.205 s warm wall time.
- Once configured, `get_or_load` delivers real cross-process single-flight. Two separate Python processes calling the same missing key produced one loader run (one marker file) and both returned `fresh computed-value` in 0.629 s total.
- When a lease is valid, loader exceptions propagate unchanged and release the lease (`active_leases` returned to 0).
- Policy and lock errors are often clear: `policy_violation (HTTP 422): restricted entries require encryption to be persisted to disk` and `error: another AgentCache daemon is already running for this home: lock ... is held`.
- `clients/ts/dist/index.d.ts` compiles cleanly for a strict consumer (`strict`, `noImplicitAny`, `erasableSyntaxOnly`, `skipLibCheck: false`) both with and without `@types/node`. The custom `src/node-builtins.d.ts` file does not leak through `dist/index.d.ts`.
- MCP reuses an already healthy daemon on the same home (same PID), exits with code 0 within 1 ms of stdin EOF without hanging the stdout pipe on Windows, and recovers from a stale `daemon.json` after a forced process kill.
- Python and TypeScript results for `get` distinguish miss cleanly when the caller checks `entry is not None` or `state !== "miss"`.

## Required reading and concept load

Root `README.md` has 281 lines. A first-time integrator could not make Python, TypeScript, or non-default-token MCP work from root `README.md` alone. The paths and behaviors that worked required reading or inspecting these additional sources:

| Source read | Size | Why root `README.md` was not enough |
| --- | --- | --- |
| `clients/python/README.md` | 172 lines | Documents `PYTHONPATH` zero-install option, canonical key keyword rules, `get_or_load` tuple return convention, error codes, and `base_url` + `token` example. Does not document `timeout` constructor kwarg or that `AGENTCACHE_TOKEN` is ignored. |
| `clients/ts/README.md` | 293 lines | Step 3 finally shows `"@agentcache/client": "file:..."` dependency for a consumer project (missing from root README). Shows `token: process.env.AGENTCACHE_TOKEN` passed explicitly (which is why it works when env alone fails), positional constructor overload, tuple ambiguity rules, wire mapping. |
| `crates/agentcache-mcp/README.md` | 184 lines | Documents `value_encoding` default `base64` (root README omits this entirely), tool error vs JSON-RPC error shapes, missing-token Fatal behavior, and `AGENTCACHE_URL` behavior inside discovery (code comment only for `AGENTCACHE_URL`). |
| `examples/README.md` | 148 lines | Better cross-platform start/Python/TS snippets than root README (uses `./.agentcache-demo`, `$env:PYTHONPATH`, relative dist import). Two documented details are wrong or drifted (see F15). |
| `docs/protocol.md` section 9 (lines 649–735) | 87 lines | Required to write a valid `--config` file with `principals` (`name`, `token`, `namespaces`, `admin` required fields) because root README says only "See docs/protocol.md". |
| Source: `clients/python/agentcache/{client,models}.py`, `clients/ts/src/index.ts`, `crates/agentcache-mcp/src/daemon.rs`, `crates/agentcache-client/src/client.rs`, `crates/agentcache-cli/src/main.rs` | Several thousand lines | Needed to confirm why `AGENTCACHE_TOKEN` fails in Python/TS, where `AGENTCACHE_URL` takes effect, why clients fail after daemon restart, why `components` omission silently hashes `null`, why `to_wire()` is missing, and why concurrent MCP auto-start fails. |

For a first cache call, a developer needs five ideas: binary path, daemon running, home directory, `(namespace, key)`, and TTL. Root `README.md` and its quickstart blocks introduce roughly 25 ideas before or during that first call:
- Tiers and topology: L1, L2, blobs, SQLite WAL, `cache.lock`, `daemon.lock`, quarantine, generation counters, `HybridCache` and five Rust crate names.
- Four removal verbs with overlapping surface forms: `delete` (key), `invalidate` (tags, despite sitting between `delete` and `erase` right after a `delete` in the same quickstart), `erase` (`--subject` or `--all`), `prune`. The first CLI quickstart runs all of them plus `stats` and `doctor` in ten consecutive lines, including admin-only `erase --all` and `prune`.
- Three freshness knobs: default `ttl_ms` (300,000 in CLI vs required positional argument in Python/TS `set`), `stale_ms`, `allow_stale`.
- Two token modes (generated admin in `daemon.json` vs `--config` principals without token in `daemon.json`), namespace scopes (`*`, exact, `prefix/*`), and admin vs non-admin scopes (`stats` requires admin).
- Two key forms (raw vs JCS `schema` + `components`) and four provenance/policy knobs (`provenance`, `trust`, `sensitivity`, `persistence` vs `persisted`).
- Leases (`lease_id`, `lease_ms`, `wait_timeout_ms`, generation snapshots) plus manual `release_lease`/`releaseLease` methods and `lease_id`/`leaseId` options on `set` that normal callers do not need to learn.
- MCP lifecycle concepts: stdio JSON-RPC only, `2026-07-28` modern `server/discover` plus `_meta` vs legacy `initialize` handshake, `--url` mode skipping auto-start, detached daemon lifetime, and three `value_encoding` modes.

## Ranked DX friction list

Severity scale: **Critical** = silent data/config loss, destructive profile writes, or high-probability multi-client failure. **High** = blocks first-run success or breaks the main agent use case (LLM load coalescing, typed TS integration, core auth/discovery). **Medium** = frequent footgun, inconsistent contracts, or extra failure modes with workarounds. **Low** = polish or documentation drift.

### F1 — Critical: MCP auto-start drops `--config` mode on the home directory (encryption, limits, principals)

**What happens.** `agentcache mcp` has no `--config` flag (`McpArgs` in `crates/agentcache-cli/src/main.rs:106-110` only has `url`). Its auto-start always spawns `agentcache serve --home <home>` with no `--config` (`crates/agentcache-mcp/src/daemon.rs:178-184`). On a clean stop, `daemon.json` is removed. The next `agentcache mcp` on that home sees no discovery file and starts a brand-new generated-token, unencrypted daemon with default limits on a home directory that previously ran with custom principals, scopes, limits, or encryption. `daemon.json` now exposes a new `local-admin` token with scopes `["*"]` on disk.

**Reproduction (hands-on, isolated home under `<AUDIT>`).**
1. Write `config.json` with `"limits": {"max_ttl_ms": 123456}`, admin principal token `T_cfg`, and `"encryption": {"enabled": true, "active_key": "k1", "keys": {"k1": "<64-hex-key>"}}`.
2. Start `agentcache.exe serve --home <H> --config config.json`. Store `enc-before` with `persistence="disk"`, `provenance={"sensitivity": "restricted"}`, `ttl_ms=60000`. Observed: `{"stored": true, "persisted": true}`. `daemon.json` has no `token`.
3. Run `agentcache.exe stop --home <H> --token <T_cfg>`. `daemon.json` is removed cleanly.
4. Run `agentcache.exe mcp --home <H>` and call `cache_set` twice via JSON-RPC:
   - `{"namespace":"app","key":"enc-after","value":"secret-after","value_encoding":"utf8","ttl_ms":60000,"persistence":"disk","provenance":{"sensitivity":"restricted"}}`
   - `{"namespace":"app","key":"ttl-over-config","value":"x","value_encoding":"utf8","ttl_ms":200000}`

**Observed output.**
- MCP exited cleanly (`rc=0`), `daemon.json` now contained `"token"` (generated-token mode). No stderr warning said the daemon config changed.
- `enc-after` restricted disk write failed with `"isError": true`, text `"policy_violation (HTTP 422): restricted entries require encryption to be persisted to disk"`. It was **not** stored. Encryption was silently off.
- `ttl-over-config` (`ttl_ms=200000`) succeeded (`stored: true, persisted: true`, `version: "8592bd7d..."`, `size_bytes: 1`, `sensitivity: "internal"`) even though the configured `max_ttl_ms` was `123456`. Limits were silently reset to defaults.
- Reading `enc-before` through the auto-started daemon returned `stdout: "miss\n"` (`rc=0`). It was quarantined on that read and removed from live `entries`. File `<H>/cache/quarantine/0001797977592699-a9500893e6f7d588.json` (933 bytes) contained:
  `"reason": "encrypted entry cannot be read because no key ring is configured"`, `"key_id": "k1"`, and the encrypted payload hex and metadata.
- At this point SQLite `entries` held exactly 1 row: the unencrypted `ttl-over-config` entry written by the auto-started daemon (`version: "8592bd7d..."`, `encoding=0`, `fresh_until_ms=1797977792687`, while current time during readback was `1797977608619`).
- Stopping the auto-started daemon and restarting the original encrypted `serve --config config.json` afterwards and reading all three keys (`c.get("app", k)` for each) printed:
  ```
  enc-before miss None None
  enc-after miss None None
  ttl-over-config miss None None
  ```
  `enc-before` was missing because it had been moved out of live `entries` into quarantine. `enc-after` was missing because it had been rejected. `ttl-over-config` was still present and unexpired in `entries` (`encoding=0`), yet also returned `miss` under the original encrypted daemon. Thus both entries that were actually persisted (`enc-before` before the switch and `ttl-over-config` during auto-start) were unreadable once the original config was restored.

**Impact.** An MCP host reconnecting after an editor restart silently changes auth principal, quotas, TTL policy, and encryption state on an existing cache, makes previously persisted entries unreadable (`miss`), and moves encrypted rows out of the live table into quarantine. Security-conscious users enabling encryption and scopes are the exact users hit hardest.

### F2 — Critical: Root README PowerShell block uses read-only `$home` and writes cache files into the user profile root

**Reproduction.** Follow root `README.md` lines 69–87 in Windows PowerShell (`powershell.exe`):
```powershell
$agentcache = ".\target\release\agentcache.exe"
$home = "$env:TEMP\agentcache-demo"
& $agentcache serve --home $home
```
Run in a sandbox with `USERPROFILE`, `HOME`, `TEMP`, and `TMP` redirected to `<AUDIT>\readme-ps-exact` so a real profile is never touched. Confirm `$HOME` under that sandbox equals `<AUDIT>\readme-ps-exact\profile`.

**Observed output.**
- `$home = ...` raises a non-terminating error:
  ```
  Cannot overwrite variable HOME because it is read-only or constant.
  At line:2 char:1
  + $home = "$env:TEMP\agentcache-demo"
  + ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
      + FullyQualifiedErrorId : VariableNotWritable
  ```
- `$home` stays equal to `$HOME` (`<sandbox>\profile`). PowerShell then runs `serve --home $home`, passing the profile root as `--home`.
- `expected daemon.json exists: False` (in `<TEMP>\agentcache-demo`). `actual HOME daemon.json exists: True` (in `<sandbox>\profile`).
- Files created directly in the profile root: `['AppData', 'cache', 'daemon.json', 'daemon.lock']`.
- Every CLI command in the README block (`set`, `get`, `stats`, `doctor`, `delete`, `invalidate`, `erase --subject`, `erase --all`, `prune`, `stop`) exits with `rc=0` and prints the expected stdout (`stored (persisted=true)`, `hello`, etc.) while also emitting the `VariableNotWritable` error on stderr (~0.19 s per command).
- `doctor` reports `home: ...\readme-ps-exact\profile` and `cache_dir=...\profile\cache`, confirming the wrong home.
- `agentcache stop` stops the daemon and removes `daemon.json`, but leaves `cache/` (containing `cache.db`, `blobs/`, `quarantine/`, `cache.lock`) and `daemon.lock` in the profile root.

**Real-machine impact.** On an unmodified Windows machine `$HOME` is `C:\Users\<username>`. Following the official PowerShell quickstart creates `C:\Users\<username>\cache\cache.db` and `C:\Users\<username>\daemon.lock`, bypassing `~/.agentcache` completely, and floods stderr with errors while returning exit code 0. Scripts that check `$ErrorActionPreference` or stderr see failures on successful commands. Note that `$agentcache` itself is fine; only the variable name `home` collides (PowerShell variable names are case-insensitive).

### F3 — High: Concurrent MCP startup on one home fails 75% of the time

**What happens.** When several MCP hosts start together on the same fresh home, each spawns `agentcache serve --home <home>`. One child acquires `daemon.lock`; the others exit with code 1. `auto_start_daemon` checks `child.try_wait()` and returns a fatal error immediately on child exit (`daemon.rs:251-256`) instead of continuing to poll `<home>/daemon.json` and `/health` for the winning daemon.

**Reproduction.** Six trials on six fresh homes. Per trial, spawn four concurrent processes `agentcache.exe mcp --home <same-fresh-home>` via a thread pool and send each a legacy `initialize` request over stdin (`proc.communicate(input=init_line, timeout=18)`).

**Observed output.**
```
race trial 0: 1/4 initialized; failures=3
race trial 1: 1/4 initialized; failures=3
race trial 2: 1/4 initialized; failures=3
race trial 3: 1/4 initialized; failures=3
race trial 4: 1/4 initialized; failures=3
race trial 5: 1/4 initialized; failures=3
```
Total: 6 successes out of 24 launches. 18 processes (75%) exited `rc=1` with empty stdout and stderr:
`error: AgentCache daemon exited before becoming ready (exit code: 1); see log <AUDIT>\live-mcp\race-home-<n>\daemon-auto.log`

**Impact.** Two MCP hosts or parallel agent sessions sharing one home cannot reliably start together. MCP hosts typically surface this only as a failed server connection. Fix is small and improves reliability without weakening `daemon.lock`: if the spawned child exits, keep polling `connect_discovered(home, token)` until the 10 s deadline. Another process's healthy daemon is a valid outcome.

### F4 — High: `get_or_load` / `getOrLoad` re-runs slow loaders past `lease_ms` and fails divergently

**What happens.** Leases have a fixed expiry and no renewal endpoint or background heartbeat. If the loader takes longer than `lease_ms`, the first store is rejected (or blocked locally by a clock check), and the clients automatically run the user's expensive loader again. Python retries once per call across all lease invalidations (`invalid_lease_retries = 1`, `client.py:601,610-617`) and checks `expires_at_ms` locally before calling `set` (`client.py:694-702`). TypeScript retries until `waitTimeoutMs` (`src/index.ts:980-985`) and never checks `expiresAtMs` locally. Defaults are `lease_ms = 30000` and `wait_timeout_ms = 30000`. `clients/ts/README.md:191` explicitly labels a `getOrLoad` loader `// Slow model call` next to default `leaseMs: 30_000` without warning that model calls over 30 s break caching.

**Reproduction and observed output (live daemon, single caller on a fresh key).**

Python:
- Call: `cache.get_or_load("app", key, slow_loader, 10_000, lease_ms=200, wait_timeout_ms=5_000)` where `slow_loader` sleeps 0.35 s and increments a counter.
- Observed: `loader_runs: 2`, `elapsed_s: 0.715`, raised `AgentCacheError` with `code="lease_invalid"`, `status=None`, message `"lease_invalid: Load lease expired before the loader result could be stored"`.

TypeScript:
- Call: `client.getOrLoad("app", key, slowLoader, { ttlMs: 10_000, leaseMs: 200, waitTimeoutMs: 1200 })` with a 350 ms loader.
- Observed: `{"ok": false, "n": 4, "ms": 1449, "name": "AgentCacheError", "code": "timeout", "status": 0, "message": "Timed out after 1200 ms waiting for a cache lease on the requested key"}`.

**Impact.** For the primary target workload (LLM or retrieval calls), a model response slower than `lease_ms` runs multiple paid model calls for one logical request and still does not cache the result. Python and TypeScript disagree on how many extra times the loader runs, whether the error is `lease_invalid` or `timeout`, and whether `status` is `None` or `0`. The TS error message claims it was "waiting for a cache lease" when it spent the deadline executing the loader.

### F5 — High: Python and TypeScript discovery, tokens, auto-start, and restart behavior diverge from CLI/MCP

**Three findings that compound each other:**

1. **Environment variables are honored by CLI/MCP and ignored by Python/TS.**
   - Setup: daemon started with `serve --config <cfg>` and principal token `cfg-test-token-...`. `daemon.json` omits `token`.
   - `AGENTCACHE_TOKEN=<token> agentcache set app k --value from-cli-env --home <H>` -> `rc=0` (`stored (persisted=true)`).
   - With `AGENTCACHE_TOKEN` in environment, Python `CacheClient(home=H).get("app", "k")` -> `AgentCacheError unauthorized 401 unauthorized (HTTP 401): missing or invalid bearer token` (client sent no token).
   - With `AGENTCACHE_TOKEN` in environment, TS `new CacheClient({ home: H }).get("app", "k")` -> `AgentCacheError` `code="unauthorized"`, `status=401`, `message="missing or invalid bearer token"`. Passing `token` explicitly succeeds.
   - With `AGENTCACHE_URL=<d1-url>` and `AGENTCACHE_TOKEN=<d1-token>` set and `--home <empty-dir>`:
     - CLI `get` succeeds (`rc=0`, prints value). `CacheClient::discover` in Rust honors `AGENTCACHE_URL` (`crates/agentcache-client/src/client.rs:80,95-96`).
     - Python `CacheClient(home=<empty-dir>)` ignores `AGENTCACHE_URL` and raises at construction: `connection_error: AgentCache daemon discovery file is missing: <empty-dir>\daemon.json. Start the daemon with 'agentcache serve' or pass base_url.`
     - TS `new CacheClient({ home: empty })` ignores `AGENTCACHE_URL` and fails on `get`: `AgentCacheError connection_error ... Start the daemon with 'agentcache serve' or pass baseUrl.`

2. **Clients cache URL and token and never re-resolve after daemon restart.**
   - Start daemon on home H (`http://127.0.0.1:60408`), create Python and TS clients and read a value. Stop and restart `serve` on H (new port `http://127.0.0.1:60440`).
   - Reused Python client: `reused Python client after restart FAILED: AgentCacheError connection_error ... Could not reach AgentCache daemon at http://127.0.0.1:60408: [WinError 10061] ...`. A new `CacheClient(home=...)` works immediately.
   - Fixed-port restart with same URL and regenerated token: `fixed port restart same url? True token changed? True` then `c2 after fixed-port restart FAILED: AgentCacheError unauthorized 401 unauthorized (HTTP 401): missing or invalid bearer token`. TypeScript showed the identical failure (`same TS client after fixed-port restart FAILED: AgentCacheError unauthorized 401 missing or invalid bearer token`).
   - TS `close()` cannot refresh an existing client: reuse after `c.close()` fails `closed CacheClient is closed`. `clients/ts/README.md:83` tells users to "Call `close()` and create a new client after a daemon restart".
   - Python resolves in `__init__` (`client.py:211-270`): missing `daemon.json` raises before `CacheClient(...)` returns, unlike TS where the constructor returns a client and the first method rejects. If a process is force-killed, `daemon.json` remains on disk: Python constructor then succeeds and the first `get` fails with `connection_error ... [WinError 10061]` (~2.2 s), whereas MCP detects failed `/health` and auto-starts a replacement daemon (verified new PID replacing killed PID 13160 with PID 55924 and serving requests).

3. **Manual `serve` in another terminal is mandatory for SDKs.** Neither Python nor TypeScript can auto-start the daemon. Official live tests each carry their own process-supervision boilerplate (`clients/python/tests/test_live_daemon.py:53-69,71-110`; `clients/ts/test/live.test.mjs:26-65,76-86`). Auto-start logic exists only inside the MCP crate (`crates/agentcache-mcp/src/daemon.rs`).

### F6 — High: TypeScript types reject real interfaces and mis-type `stats()`

**A. Ordinary TypeScript interfaces cannot be passed to `set` or returned from a typed loader.**
Reproduction (`interface_json.ts` compiled with `tsc 5.9.3`, `strict`, `noImplicitAny`, `skipLibCheck: false`, installed tarball `@agentcache/client`):
```ts
interface Answer { answer: number; sources: string[] }
const a: Answer = { answer: 42, sources: ["docs"] };
await client.set("ns", "k", a, { ttlMs: 1000 });
const r = await client.getOrLoad("ns", "k2", async (): Promise<Answer> => a, { ttlMs: 1000 });
const r2 = await client.getOrLoad("ns", "k3", async () => a, { ttlMs: 1000 });
```
Observed `tsc` exit code 2 in 0.615 s with three errors:
```
interface_json.ts(6,29): error TS2345: Argument of type 'Answer' is not assignable to parameter of type 'SetValue'.
  Type 'Answer' is not assignable to type '{ [key: string]: JsonValue; }'.
    Index signature for type 'string' is missing in type 'Answer'.
interface_json.ts(7,75): error TS2322: Type 'Promise<Answer>' is not assignable to type 'LoaderValue | Promise<LoaderValue>'.
  ... Type 'Answer' is not assignable to type '{ [key: string]: JsonValue; }'.
interface_json.ts(8,59): error TS2322: Type 'Promise<Answer>' is not assignable to type 'LoaderValue | Promise<LoaderValue>'.
```
Cause: `JsonValue` includes `{ [key: string]: JsonValue }` (`src/index.ts:85`). Type aliases with object literals get implicit index signatures, but TypeScript `interface` declarations do not. LLM SDK response types are almost always `interface` declarations. Runtime `encodeValue` already accepts `unknown` and runs `JSON.stringify`, so this restriction buys no runtime safety.

**B. `CoreStats` names counters that do not exist and types real counters as `unknown`; `stats()` returns snake_case and camelCase duplicates.**
Live `stats()` output against the real daemon:
- `Object.keys(s.core).length` is **44** (22 wire keys plus 22 camelCase aliases). `s.disk` likewise has both `sqlite_version` and `sqliteVersion`.
- Typed fields `s.core.hits`, `s.core.invalidations`, `s.core.evictions` are all `undefined` at runtime (JSON.stringify drops them from the serialized object). Actual counters are `gets` / `fresh_hits` / `freshHits`, `invalidates` / `invalidates`, and `l1_evictions` / `l1Evictions`. `sets` and `deletes` do exist.
- Real fields `s.core.gets` and `s.core.freshHits` work at runtime (`22` and `13` in our run) but are typed `unknown` through `[key: string]: unknown`. In `stats_types.ts`, `const d: number = s.server.requests` failed with `error TS2322: Type 'unknown' is not assignable to type 'number'` (`tsc` rc=2, 0.587 s), while `const sum = s.core.hits! + (s.core.sets ?? 0)` compiled cleanly and silently treats nonexistent `hits` as 0.
- `clients/ts/README.md:7` claims "All method options and result fields use camelCase. Wire JSON uses snake_case", while line 273 says `stats()` "leaves deeper values unchanged". `parseStats` (`src/index.ts:541-579`) explicitly spreads `{ ...coreWire, ...core }` to keep both spellings.
- Mock tests hid the drift: `clients/ts/test/client.test.mjs:792,804` asserts mock-only keys `stats.core.l1Misses` and `stats.server.extraCounter`, which the real daemon does not emit (`l1_hits`, `disk_loads`, etc. are the real keys).

### F7 — High: MCP value encoding defaults to base64, reads return only base64, and payloads expand context

**Reproduction.** Spawn `agentcache.exe mcp --home <H>` on a fresh home and issue `tools/call` messages.

**Observed output.**
1. Natural call without `value_encoding`: `cache_set` `{"namespace":"app","key":"greeting","value":"hello","ttl_ms":60000}`:
   ```json
   {"content":[{"text":"value is not valid base64: Invalid input length: 5","type":"text"}],"isError":true}
   ```
2. Silent corruption when text happens to be valid base64: `cache_set` with `"value": "test"` and no `value_encoding` returns `"isError": false`, `stored: true`, `content_type: "application/octet-stream"`. `cache_get` returns `entry.value: "test"`, which decodes to raw bytes `[181, 235, 45]` (3 bytes), not `"test"`.
3. Correct `utf8` write still reads back base64 only: after `cache_set` with `value_encoding: "utf8"`, `value: "hello world"`, `cache_get` returns:
   - `structuredContent` keys: `["entry", "state"]`
   - `entry.value`: `"aGVsbG8gd29ybGQ="`, `content_type`: `"text/plain; charset=utf-8"`
   - No decoded `text` or `json` field exists. `content[0].text` is the compact JSON serialization of `structuredContent` (identical content sent twice).
4. Context amplification measurement: storing 1,125 bytes of UTF-8 text and reading it with `cache_get` produced a `tools/call` result JSON of **3,934 bytes** (full `result` object including `content` and `structuredContent`), a **3.50x** wire expansion. Even just the model-facing `content[0].text` contains base64 JSON rather than the cached text. `examples/mcp/mcp_roundtrip.py:157` itself has to call `base64.b64decode(fetched["entry"]["value"])` and explicitly pass `"value_encoding": "json"` at line 143 to work around this.

**Impact.** MCP's target caller is a language model. Language models decode arbitrary base64 poorly. Default base64 on writes plus base64-only reads means simple text caching either fails validation, silently stores binary garbage (`"test"`), or forces base64 round-trips into prompts.

### F8 — High: Packages are not published where users will look, and PyPI `agentcache` is a different product

**Hands-on registry checks (read-only HTTP and `pip download` into temp, never installed).**
- `https://pypi.org/pypi/agentcache/json` returns **HTTP 200**. Metadata: version `0.3.0`, summary `"Official Python client for AgentCache.ai - Reduce LLM costs by 90%"`, home page `https://github.com/xinetex/agentcache.ai`, latest upload `2025-11-20`.
- Downloading that wheel (`agentcache-0.3.0-py3-none-any.whl`) shows top-level package directory `agentcache/` with `class AgentCache:` whose `__init__(self, api_key=None, base_url="https://agentcache.ai")` requires an API key and imports `requests`. Zero `.py` files in the wheel contain the string `CacheClient`.
- `https://registry.npmjs.org/@agentcache%2fclient` returns **HTTP 404**. `@agentcache/client` is not published on npm.

**Impact.**
- A user running `pip install agentcache` gets a cloud client for a different service. Even installing this repo's client under a different distribution name later would still collide in `site-packages` because both ship the top-level directory `agentcache/`. Local development works only via `pip install -e <path>` or `PYTHONPATH` from this checkout.
- Root `README.md:127-134` runs `cd clients/ts && npm install && npm run build` and then shows `import { CacheClient } from "@agentcache/client"` without telling the user to install that package into their own project. After those exact commands:
  - Running the import from a temp consumer directory failed (`rc=1`, 0.036 s): `Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@agentcache/client' imported from ...\consumer-plain\readme-snippet.mjs`.
  - Running `node --input-type=module -e 'import { CacheClient } from "@agentcache/client"; ...'` from repo root failed (`rc=1`, 0.033 s): `Cannot find package '@agentcache/client' imported from D:\Projects\hybrid-cache-for-agents\[eval1]`.
  - Running a file inside `clients/ts` succeeded (`rc=0`, 0.032 s) only because Node.js package self-reference resolves a package's own name inside its root. That masks the missing consumer install step if a maintainer tests inside `clients/ts`.
- `examples/README.md:148` gives wrong troubleshooting for `ERR_MODULE_NOT_FOUND`: it tells users to run `npm install && npm run build` in `clients/ts`. We verified that building `clients/ts` leaves consumer resolution broken until the package is installed into the consumer.

### F9 — High: Python `schema` without `components` silently caches and reads under `components: null`

**Reproduction and observed output (live daemon, Python venv install).**
```python
cache.set("app", schema="qa.v1", value="null-components-value", ttl_ms=60_000)
cache.get("app", schema="qa.v1").hit                     # True
cache.get("app", schema="qa.v1").text                    # "null-components-value"
cache.get("app", schema="qa.v1", components=None).text   # "null-components-value" (same key)
cache.get("app", schema="qa.v1", components={}).hit      # False (different key)
```
Cause: `_key_fields` (`client.py:73-81`) defaults `components: Any = None` and checks only `if schema is None`. It then builds `{"schema": schema, "components": components}`, sending `"components": null`. JSON `null` is a valid JCS component value, so the daemon accepts it and hashes a real key.

**Impact.** Forgetting one keyword argument does not raise a missing-argument error. It silently writes to and reads from a shared catch-all key `(schema, null)` that every caller who also forgets `components` collides on. TypeScript rejects the same mistake locally (`invalid_input: Key input must provide either key or schema+components`). Root README and client docstrings tell users "`schema` + `components`" is required, but Python does not enforce it.

### F10 — Medium: Python packaging depends on network build isolation, and Python typing is broken for consumers

**Packaging evidence (fresh `python -m venv` on Python 3.13.14; `pip list` shows only `pip 26.1.2`, no `setuptools`):**

| Scenario | Exact command (venv `python` or system `python` with `--target`) | rc | Time | Observed result |
| --- | --- | --- | --- | --- |
| Create venv | `python -m venv <AUDIT>\...\venv-default` | 0 | 4.890 s | Only `pip 26.1.2` installed |
| README editable install (online) | `python -m pip install -e <repo>\clients\python` | 0 | 7.077 s | Build isolation installed `setuptools>=68`; `agentcache 0.1.0` installed; import outside repo works (0.123 s). Writes `clients/python/agentcache.egg-info/` into source tree. |
| Offline cold-cache editable install | `PIP_NO_INDEX=1 python -m pip install --no-cache-dir -e <repo>\clients\python` | 1 | 2.589 s | `ERROR: Could not find a version that satisfies the requirement setuptools>=68 (from versions: none)` / `ERROR: No matching distribution found for setuptools>=68` |
| Offline `--no-build-isolation` (venv lacks setuptools) | `PIP_NO_INDEX=1 python -m pip install --no-build-isolation -e <repo>\clients\python` | 2 | 1.290 s | Dumps a ~40-line pip-internal traceback ending in `pip._vendor.pyproject_hooks._impl.BackendUnavailable: Cannot import 'setuptools.build_meta'`. Hides the actionable fix (`pip install setuptools`) behind internal frames. |
| `--target` offline (default isolation) | `python -m pip install --no-cache-dir --target <dir> <repo>\clients\python` with `PIP_NO_INDEX=1` | 1 | 2.690 s | Same `setuptools>=68` resolution failure |
| `--target --no-build-isolation` offline | Add `--no-build-isolation` | 2 | 1.299 s | Same internal `BackendUnavailable` traceback |
| Zero-install source import | `PYTHONPATH=<repo>\clients\python` + `import agentcache` | 0 | 0.107 s | Works offline instantly; mentioned in `clients/python/README.md` and `examples/README.md`, omitted from root README. |

Non-editable `pip install` succeeded online into a temp venv and created `clients/python/build/` in the source tree. Wheel contents are clean (`top_level.txt` is only `agentcache`, tests excluded).

**Typing evidence (mypy 2.5.0 in a temp venv):**
- Missing `py.typed` marker and no `[tool.setuptools.package-data]` entry in `pyproject.toml`:
  - After editable install: `mypy py-readme-exact.py` -> rc=1, `error: Cannot find implementation or library stub for module named "agentcache" [import-not-found]`.
  - After non-editable install: rc=1, `error: Skipping analyzing "agentcache": module is installed, but missing library stubs or py.typed marker [import-untyped]`.
- Once source is exposed via `MYPYPATH=<repo>\clients\python`, mypy on the exact root README Python snippet (`py-readme-exact.py`) reports four errors in 0.671 s:
  ```
  clients\python\agentcache\models.py:356: error: Function "agentcache.models.GetResult.bytes" is not valid as a type [valid-type]
  py-readme-exact.py:7: error: Item "None" of "Entry | None" has no attribute "text" [union-attr]
  py-readme-exact.py:10: error: Item "None" of "Entry | None" has no attribute "json" [union-attr]
  py-readme-exact.py:13: error: Item "None" of "Entry | None" has no attribute "json" [union-attr]
  ```
  Cause of `models.py:356`: `GetResult` defines property `def bytes(...)` at line 352, which shadows built-in `bytes` in class scope for the later return annotation `def value(self) -> bytes | None:` at line 356. Cause of the three `union-attr` errors: README guards `.entry` with `if result.hit:` (line 111) and dereferences `.entry.json` unguarded on canonical `get` (line 116) and `get_or_load` (line 120). `result.entry is not None` narrows correctly in static checkers. Simply adding `py.typed` without fixing these will push these errors into every user's build.

### F11 — Medium: `get_or_load` result shapes, value helpers, and error contracts diverge (and Python deviates from spec §6)

**Caller cannot tell whether Python ran the loader.** On a pristine key (`loader_calls_total: 1`), first call ran the loader and second call hit the cache:
```json
"r1": {"state": "fresh", "hit": true, "loaded_attr": "<MISSING>", "json": {"ok": true, "run": 1}},
"r2": {"state": "fresh", "hit": true, "loaded_attr": "<MISSING>", "json": {"ok": true, "run": 1}}
```
- Accessing `r1.loaded` raises `AttributeError: 'GetResult' object has no attribute 'loaded'`. `"loaded" in r1` is `False`.
- In Python `get_or_load`, `.hit` is `True` even when this call just computed and stored the value, because the returned `GetResult` has `state="fresh"` (`client.py:752`, `models.py:347-349`).
- TypeScript returns `{ state, entry, loaded: true }` on load and `{ ..., loaded: false }` on hit. TypeScript has no `.hit` field (`"hit" in result` is `false`).
- The official Python example works around the missing flag with a global counter: `examples/python/tool_result_cache.py:93-95` records `before = FETCH_CALLS` and computes `loaded = FETCH_CALLS > before`. `examples/README.md:80` praises `loaded` for knowing when calls reached the vector store, but only documents it for TS.

**Serialization helpers do not do what the module docstring says.**
- `models.py:6` promises "`to_wire()` returns a JSON-compatible wire dict", but `_ModelMapping` defines only `to_dict()` and no `to_wire()`. `r1.to_wire()` and `cache.set(...).to_wire()` raise `AttributeError` (`GetResult` and `SetResult` do not define `to_wire`). Only `Entry`, `EntryMeta`, and `Provenance` define it.
- `_ModelMapping.to_dict()` is shallow: `json.dumps(r1.to_dict())` fails with `TypeError: Object of type Entry is not JSON serializable` because `"entry"` is an `Entry` instance.
- `stats()` returns `StatsResult` (a `dict` subclass) with `.core`/`.disk`/`.server` properties that return plain `dict`s. `stats.core["fresh_hits"]` works; `stats.core.fresh_hits` raises `AttributeError: 'dict' object has no attribute 'fresh_hits'`.

**Python `get_or_load` lacks `content_type` and corrupts 2-tuples of strings.**
- Signature from `inspect.signature`: `get_or_load(self, namespace, key=None, loader=None, ttl_ms=None, *, schema=None, components=None, stale_ms=0, tags=None, subjects=None, provenance=None, persistence='auto', allow_stale=False, lease_ms=30000, wait_timeout_ms=30000)` — no `content_type` parameter (`set` has it; TS `getOrLoad` has `contentType`). Passing `content_type="text/markdown"` raises `TypeError: CacheClient.get_or_load() got an unexpected keyword argument 'content_type'`.
- To set a loader's content type, Python requires returning a 2-tuple `(value, content_type)`. `_encode_loader_result` (`client.py:111`) treats any 2-tuple whose second item is a `str` as that wrapper. Observed on a fresh key with `loader=lambda: ("a", "b")`: stored value is `b"a"` (`text: "a"`, `size_bytes: 1`, `"b"` silently discarded), `content_type: "b"`, and `result.entry.json` raises `JSONDecodeError: Expecting value: line 1 column 1 (char 0)`.
- TypeScript guards its tuple with a MIME regex (`CONTENT_TYPE_PATTERN`, `src/index.ts:676-684`), so a loader returning `["a", "b"]` stores JSON `["a", "b"]` with `contentType: "application/json"` (verified live). Same logical two-string value, incompatible results across languages. Also, `[value, contentType]` is accepted by loaders in both SDKs but not by `set`, which forces users to remember which of two write methods accepts which value form.

**Local validation errors have different exception types, and Python leaks serde errors.**
Python live results:
| Input | Exception type and message |
| --- | --- |
| `cache.get("app")` | `ValueError: Provide either 'key' or 'schema' + 'components'` |
| `cache.set("app", "k", "v")` (no `ttl_ms`) | `ValueError: ttl_ms is required` |
| `cache.get("app", 123)` | `AgentCacheError` `invalid_input (HTTP 400): invalid request body: 'key' must be a string or a key object` |
| `cache.get("app", "")` | `AgentCacheError` `invalid_input (HTTP 400): invalid request body: raw key must be 1..=1024 UTF-8 bytes` |
| `set(..., ttl_ms=0)` | `AgentCacheError` `invalid_input (HTTP 400): ttl_ms must be between 1 and 604800000` |
| `set(..., ttl_ms=-1)` | `AgentCacheError` `invalid_input (HTTP 400): invalid request body: invalid value: integer '-1', expected u64` |
| `set(..., ttl_ms="abc")` | `AgentCacheError` `... invalid type: string "abc", expected u64` |
| `set` `value=float("nan")` | `ValueError: Value must be bytes, str, or JSON-serializable: Out of range float values are not JSON compliant: nan` |
| `invalidate("app", [])` | **Succeeds**: `InvalidateResult(generations={})` |
| `erase("app")` with no selector | `ValueError: erase requires all=True or a non-empty subjects list` |
| `provenance={"retrievedAtMs": 1}` | `ValueError: Unknown provenance field(s): retrievedAtMs` |

Spec `docs/v0.1-spec.md:248` states under §6 Clients: "Errors: `AgentCacheError` with `code`, `status`, `message`." TypeScript consistently throws `AgentCacheError` with `code="invalid_input"`, `status=0` for all four tested local validation failures (`key must be a non-empty string`, `Key input must provide either key or schema+components`, `ttlMs is required`, `... not both`). Python forces callers to catch both `ValueError` and `AgentCacheError` and produces Rust serde messages (`expected u64`) for values Python could reject locally. Empty `invalidate` tags are rejected by CLI (`required = true` plus explicit check in `main.rs:487`) and by MCP schema (`minItems: 1` in `tools.rs:281`) and documented as non-empty in `docs/protocol.md:744`, yet Python, TypeScript, and the HTTP endpoint accept them and return `{}`.

**Other value, decode, timeout, and error inconsistencies.**
- TS `set` with `NaN` silently stores JSON `null` (`{text: "null", jsonResult: null}`) and `{a: NaN}` stores `'{"a":null}'` because `JSON.stringify` converts non-finite numbers to `null`. Python refuses `NaN` with `ValueError`. Silent conversion of `NaN` to `null` is data corruption.
- Non-UTF-8 bytes (`b"\xff\xfe"`): Python `entry.text` raises `UnicodeDecodeError`; TS `entry.text()` returns replacement characters `"\ufffd\ufffd"`. Plain text read with `.json`: Python raises `JSONDecodeError` (`Expecting value: line 1 column 1 (char 0)`); TS `entry.json()` throws native `SyntaxError`, not `AgentCacheError` (despite `clients/ts/README.md:223` saying "All failures throw `AgentCacheError`", before later caveats for loaders). Non-HTTP errors have `status=None` in Python and `status=0` in TS.
- Python decode helpers are properties (`entry.text`, `entry.json`), TS helpers are methods (`entry.text()`, `entry.json<T>()`). Calling `entry.text()` in Python raises `TypeError: 'str' object is not callable`. Reasonable per language, but porting code or switching SDKs trips on it; root README TS snippet correctly uses `result.entry.text()`.
- Default string `content_type` is `text/plain; charset=utf-8` in Python (`client.py:91`), CLI (`main.rs:31`), and MCP `utf8`, but `text/plain` in TS (`src/index.ts:19`).
- Timeout units and zero handling differ three ways: Python constructor `timeout: float = 30.0` is in **seconds** and undocumented in `clients/python/README.md:22`. `timeout=0` is accepted by Python and breaks socket IO on the first request with `AgentCacheError connection_error ... [WinError 10035] A non-blocking socket operation could not be completed immediately`. TS `timeoutMs` is in **milliseconds** and `timeoutMs: 0` disables the timeout (`src/index.ts:1131`). Rust `ClientConfig` rejects zero timeout (`timeout must be greater than zero`).
- Manual lease plumbing is exposed in public SDK docs and signatures (`release_lease`/`releaseLease`, `lease_id`/`leaseId` on `set`, `lease_ms`, `wait_timeout_ms`). Most callers should only need `get_or_load`/`getOrLoad`, `ttl_ms`/`ttlMs`, and `tags`. Exposing manual lease operations next to basic methods makes single-flight look harder than it is.

### F12 — Medium: TypeScript packaging hooks, ambient source types, option aliases, and constructor overloads cause traps

**`npm pack` and `file:` installs have no build safety hook.**
- `clients/ts/package.json` has `scripts.build` only. There is no `prepack` or `prepare` script. `package.json` is `{"name": "@agentcache/client", ... "files": ["dist", "src", "README.md"]}`.
- Test on a temp source-only copy without `dist`:
  - `npm pack --pack-destination <dir>` -> `rc=0` in 0.688 s. Tarball `agentcache-client-0.1.0.tgz` is 16.2 kB (59.6 kB unpacked) with **4 files**: `README.md`, `package.json`, `src/index.ts`, `src/node-builtins.d.ts`. No `dist/`.
  - Consumer `npm install <that.tgz>` -> `rc=0` in 1.004 s with no warning.
  - Consumer `node -e "import('@agentcache/client')..."` -> `rc=1` in 0.031 s: `ERR_MODULE_NOT_FOUND Cannot find module '...\node_modules\@agentcache\client\dist\index.js'`.
- Positive baseline: in this checkout `dist/` is already built and present (`.gitignore` ignores only `node_modules/`, not `dist/`). Packing the built temp copy produced an 8-file, 34.8 kB tarball (151.4 kB unpacked). `npm install --offline <tarball>` succeeded in 0.845 s, `import` worked in 0.034 s, and `require('@agentcache/client')` also succeeded on Node 26 via the `default` export condition (0.031 s). ESM-only usage is documented and worked as intended; we did not flag CommonJS `require()` support on older Node versions as a defect.
- Stale `dist` risk: a `file:` folder dependency links the folder directly. If a contributor edits `src/index.ts` and a consumer runs `npm install` without rebuilding `clients/ts`, nothing rebuilds `dist` automatically. (During our audit, another process rebuilt `clients/ts/dist` at 01:02; `src/index.ts` mtime was 00:06.)

**Ambient declarations in `src/` break when compiled alongside `@types/node`.**
- Consumer importing package root `@agentcache/client` never sees `node-builtins.d.ts` because `dist/index.d.ts` uses only standard library types. Verified: `basic_ok.ts` under `strict`, `noImplicitAny`, `erasableSyntaxOnly`, `verbatimModuleSyntax`, `isolatedModules`, `skipLibCheck: false`, `types: []` compiled `rc=0` in 0.583 s, and also `rc=0` in 1.382 s with `@types/node` and `types: ["node"]`.
- However `files` ships `src/node-builtins.d.ts`, which declares global `Buffer`, `process`, and `node:*` modules. If a monorepo tsconfig `include` or direct reference pulls that `.d.ts` into a program with `@types/node` and `skipLibCheck: false`, `tsc` exits 2 with 18 errors: `TS2451: Cannot redeclare block-scoped variable 'Buffer'`, `Cannot redeclare block-scoped variable 'process'`, `TS2320: Interface 'Buffer<TArrayBuffer>' cannot simultaneously extend ...`, etc. (`node_modules/@agentcache/client/src/node-builtins.d.ts(5,11)` onward.)
- With `verbatimModuleSyntax: true` in a consumer, `import { CacheClient, GetResult, SetOptions } from "@agentcache/client"` fails `TS1484` on `GetResult` and `SetOptions` (`must be imported using a type-only import`). This is standard TypeScript behavior rather than a package bug, but docs never show `import type { ... }` and the client's own tsconfig enables `verbatimModuleSyntax`.
- Node version note: `package.json` declares `"engines": {"node": ">=20"}`, but `"test": "node --test test/client.test.mjs ..."` imports `sdk.mjs`, which imports `../src/index.ts` by default (`clients/ts/test/sdk.mjs:4`). `npm test` therefore needs Node 26 native type stripping (or Node 22.6+ with flags), while `npm run test:built` works on Node 20. Root README line 51 acknowledges Node 26 for tests, but root README line 216 runs `npm test` without repeating that requirement at the command.

**Duplicate option aliases and constructor overloads allow contradictory calls.**
`constructor_overloads.ts` compiled `rc=0` under `strict` (0.605 s) including:
```ts
new CacheClient({ baseUrl: "http://127.0.0.1:1234", base_url: "http://other:9" });
new CacheClient({ timeoutMs: 100, timeout_ms: 200 });
await c2.set("ns", "k", "v", { ttlMs: 1000, ttl_ms: 2000, contentType: "text/plain", content_type: "text/html" });
new CacheClient("http://127.0.0.1:1234"); // positional baseUrl without token
```
Runtime uses `camel ?? snake` (`src/index.ts:782,785,819,1201`), so `ttlMs: 1000` silently wins over `ttl_ms: 2000` and `baseUrl` silently wins over `base_url`. Every options interface (`CacheClientOptions`, `GetOptions`, `SetOptions`, `GetOrLoadOptions`, `ProvenanceInput`, `ContentTypedValue`) exposes two names for the same field in IntelliSense. That doubles option surface and hides mistakes.

Positional vs object overloads plus partial token fallback mix sources:
- Both TS (`new CacheClient(baseUrl)` or `{ baseUrl }` without `token`) and Python (`CacheClient(base_url=url1, home=home2)` without `token`) read `token` from `<home>/daemon.json` even when `baseUrl` points to a different daemon.
- Verified live with two daemons running: both returned `unauthorized (HTTP 401): missing or invalid bearer token` (`AgentCacheError` `status=401` in TS, `code="unauthorized"` in Python).
- Other cross-language differences in `set` options: TS `SetOptions` is a union requiring `ttlMs` or `ttl_ms` at compile time and an options object; Python `set` takes positional `ttl_ms` and also accepts `erase(ns, "user:1")` positional subjects vs TS `erase("ns", { subjects: [...] })`. Return types also differ after `set`: TS `SetResult.entry` is non-null `EntryMeta`, Python `SetResult.entry` is typed `EntryMeta | None` (present in our runs). `GetResult` in TS is a clean discriminated union on `state` (`entry` narrowed to `CacheEntry` when `state !== "miss"`), which is better than Python's nullable `entry` plus non-narrowing `.hit`.

### F13 — Medium: README shell and path assumptions fail on this Windows machine

Beyond F2 (`$home`) and F8 (TS package import):
1. **Git Bash cannot run the root CLI quickstart block.** It is fenced `powershell` and README line 59 only tells PowerShell users to set `$agentcache`. Running its assignment syntax in Git Bash (`--noprofile --norc`):
   ```
   /usr/bin/bash: line 1: =: command not found
   /usr/bin/bash: line 2: =: command not found
   /usr/bin/bash: line 3: --version: command not found
   ```
   (`rc=127`.) Running `agentcache --version` in Git Bash after `cargo build --release` fails `/usr/bin/bash: line 1: agentcache: command not found` (`rc=127`, 0.029 s). An adapted Git Bash run with `AC="./target/release/agentcache.exe"` and `H=<temp-home>` passed all commands in 0.606 s, so the product works in Git Bash once the user rewrites every command themselves.
2. **Hardcoded `C:\Users\you\...` paths break Python and TS snippets verbatim.**
   - Python snippet (README line 108) run verbatim via installed venv while a daemon ran on the real temp demo home failed immediately:
     `AgentCacheError: connection_error: AgentCache daemon discovery file is missing: C:\Users\you\AppData\Local\Temp\agentcache-demo\daemon.json. Start the daemon with 'agentcache serve' or pass base_url.` With `home` replaced by the real path, the snippet ran and printed `('fresh', 'hello', True)` on line 1.
   - TS snippet (README line 137) compiled verbatim with `tsc` (`strict: true`, `module: NodeNext`, `tsc` rc=0 in 0.422 s). Running compiled output failed at `client.set` (not at construction) with exit code 1 and a 10-frame stack trace:
     `AgentCacheError: AgentCache daemon discovery file is missing or has no url: C:\Users\you\AppData\Local\Temp\agentcache-demo\daemon.json. Start the daemon with 'agentcache serve' or pass baseUrl.` (`code: 'connection_error'`, `status: 0`).
   - With the corrected home on a fresh key, TS printed `fresh hello true` and `true { ok: true }` (`rc=0`, 0.094 s). On a shared home where Python had already populated `app`/`summary`, TS printed `false { ok: true }` for `loaded.loaded` — which also demonstrates real cross-language cache sharing through the daemon.
3. **Windows PowerShell execution policy blocks `npm` and Python venv activation scripts.**
   - `Get-ExecutionPolicy -List` showed `Undefined` at every scope. PowerShell resolves `npm` to `C:\Program Files\nodejs\npm.ps1` before `npm.cmd`.
   - Running `npm --version` or `npm install ...` or `npm --prefix clients/ts run build` in `powershell.exe -NoProfile` fails:
     ```
     npm : File C:\Program Files\nodejs\npm.ps1 cannot be loaded because running scripts is disabled on this system.
     At line:1 char:1
     + npm ...
         + CategoryInfo          : SecurityError: (:) [], PSSecurityException
         + FullyQualifiedErrorId : UnauthorizedAccess
     ```
   - `npm.cmd --version` works in PowerShell (`11.21.3`), and `npm.cmd --version` also works in Git Bash. `npm.cmd` therefore works in both Windows shells, while plain `npm` fails in default PowerShell. Python venv `Activate.ps1` hits the same policy for the same reason.
4. **PowerShell 5.1 rejects `&&` chains in README test commands.** Root README lines 213 and 216 show `cd clients/python && python ...` and `cd clients/ts && npm install && ...` fenced as `sh`. PowerShell users pasting them into Windows PowerShell 5.1 get (`rc=1`):
   ```
   The token '&&' is not a valid statement separator in this version.
       + CategoryInfo          : ParserError: (:) [], ParentContainsErrorRecordException
       + FullyQualifiedErrorId : InvalidEndOfLine
   ```
   (`&&` works only in PowerShell 7+, which is not installed here.)
5. **Git Bash backslashes in README env prefix disappear.** Root README line 219 `AGENTCACHE_BIN=target\debug\agentcache ...` in bash sets the variable to `targetdebugagentcache` (verified: `print` of env value printed `targetdebugagentcache`). On Windows Git Bash the path needs forward slashes `target/debug/agentcache.exe`; line 223 only mentions PowerShell syntax and backslash path.
6. **MCP `command` resolution.** Root README MCP JSON uses `"command": "agentcache"`. Because `cargo build` does not put `agentcache` on `PATH`, spawning that config on this machine failed immediately with `FileNotFoundError: [WinError 2] The system cannot find the file specified`. README line 173 mentions using a full path, which is essential. Relative `"./target/release/agentcache.exe"` also failed with `WinError 2` when spawned from a host working directory outside the repo (`P1` check). GUI MCP hosts started from a desktop shortcut often inherit a different `PATH` than a dev shell, so absolute `command` should be the primary example.

### F14 — Medium: MCP discovery, hidden environment overrides, config scopes, and startup errors confuse hosts and users

**Hidden `AGENTCACHE_URL` override breaks `--home` isolation and causes self-defeating auto-start.**
Rust `CacheClient::discover` checks `AGENTCACHE_URL` and `AGENTCACHE_TOKEN` (`crates/agentcache-client/src/client.rs:80-84`), and MCP calls it inside `connect_discovered` (`crates/agentcache-mcp/src/daemon.rs:150`) even when the user supplied `--home`. Root README never mentions `AGENTCACHE_URL`.
- Case 1: healthy daemon 3 running with token `T3`. Spawn `agentcache mcp --home <fresh-home>` with env `AGENTCACHE_URL=<daemon3-url>`, `AGENTCACHE_TOKEN=T3`. `initialize` and `cache_set` succeed (`isError: false`), but the write went to **daemon 3** (verified via CLI against `<H3>`). `<fresh-home>` never even got `daemon.json` or a `cache/` directory. The user asked for `--home <fresh-home>` and silently read/wrote another daemon's cache.
- Case 2: spawn `agentcache mcp --home <fresh-home>` with `AGENTCACHE_URL=http://127.0.0.1:9` (dead port) and `AGENTCACHE_TOKEN=x`. MCP auto-started a real daemon on `<fresh-home>`, logged `agentcache daemon listening on http://127.0.0.1:49609` into `daemon-auto.log`, yet kept polling `http://127.0.0.1:9` for 10 s because `AGENTCACHE_URL` overrides home discovery on every poll. It then killed the daemon it had just spawned. Observed:
  - `rc=1`, wall time from spawn to exit `12.627 s` (10 s loop plus connect/teardown delays).
  - Stderr: `error: timed out after 10 seconds waiting for the AgentCache daemon to start: daemon health check failed: connection_error: cannot connect to http://127.0.0.1:9: No connection could be made because the target machine actively refused it. (os error 10061); see log ...\daemon-auto.log`
  - `daemon-auto.log` contains only the contradictory success line `agentcache daemon listening on http://127.0.0.1:49609`.
  - Timeout killed the child without removing `daemon.json` (`daemon_json_exists_after: true`). `doctor` then reported `daemon: not healthy (pid=1676, url=http://127.0.0.1:49609...)`, `lock: free`, `result: failed`. That stale `daemon.json` now makes Python `CacheClient(home=...)` succeed at construction and fail on first request with connection refused.
- Case 3: same `AGENTCACHE_URL=http://127.0.0.1:9` **without** `AGENTCACHE_TOKEN`: MCP exits 1 in `0.007 s` with `error: cannot connect to the AgentCache daemon: invalid_input: no AgentCache token found: discovery file ...\daemon.json was not found; pass a token or set AGENTCACHE_TOKEN`. It complains about `daemon.json` and token while the real problem is a dead `AGENTCACHE_URL`, and `classify_discovery_error` marks it Fatal (`daemon.rs:166-174`) because the message contains `"token"`.

**Startup failures vs runtime tool failures.** Measured spawn-to-exit wall times (all produce zero stdout, so MCP hosts only see an immediate process exit and must read stderr logs):

| Configuration / state | Exit or protocol behavior | Time and exact output |
| --- | --- | --- |
| Config-mode daemon running (`daemon.json` has no `token`), MCP without `--token` or `AGENTCACHE_TOKEN` | Exits `rc=1` before reading `initialize` | 0.007 s. `error: cannot connect to the AgentCache daemon: invalid_input: discovery file <H>\daemon.json does not contain a token; pass a token or set AGENTCACHE_TOKEN` |
| `mcp --url <URL>` without token | Exits `rc=1` before reading stdin | 0.007 s. `error: an explicit daemon URL requires a token; pass --token or set AGENTCACHE_TOKEN` |
| `--home` points to an existing regular file | Exits `rc=1` after attempting auto-start dir creation | 0.007 s. `error: cannot create AgentCache home directory <file>: Cannot create a file when that file already exists. (os error 183)` |
| `--url` non-loopback `http://192.0.2.1:1234` with token | Exits `rc=1` (`CacheClient::new` enforces loopback) | 0.004 s. `error: invalid daemon connection settings: invalid_input: base_url must be a loopback http URL such as http://127.0.0.1:PORT: only http://127.0.0.1, http://localhost, or http://[::1] are allowed` |
| `--url http://127.0.0.1:1 --token x` (nothing listening) | **Starts MCP server and answers `initialize` successfully.** Every `cache_get` returns tool error `isError: true`. Does not auto-start. | `initialize` ok. Tool text: `connection_error: cannot connect to http://127.0.0.1:1: No connection could be made because the target machine actively refused it. (os error 10061)` |
| `--url <live URL>` with `--token wrong-token` | **Starts MCP and answers `initialize`.** `cache_get` returns tool error. | `unauthorized (HTTP 401): missing or invalid bearer token` (`isError: true`) |

`--url` unreachable or wrong-token behavior is documented (`crates/agentcache-mcp/README.md:157-159`), yet it creates a confusing split: host UI says MCP connected while every tool call fails, whereas in discovery mode equivalent connection failures trigger auto-start instead. `connect_explicit_url` (`daemon.rs:133-144`) builds a client without a `/health` probe.

**Tokens, principals, scopes, and admin permissions add four concepts to connect.**
- Config-mode `daemon.json` contains `['version', 'url', 'port', 'pid', 'started_at_ms', 'cache_dir']` and no `token`. Users must learn to pass `--token` in `args` (visible in process command lines) or put `"env": {"AGENTCACHE_TOKEN": "..."}` in the host MCP JSON — a JSON `env` example never appears in root README or `examples/mcp/mcp-config.json`, though we verified env `AGENTCACHE_TOKEN` works (`cache_stats` `isError: false`).
- A principal with `"namespaces": ["tenant:acme/*"], "admin": false` (scope pattern from the official `docs/protocol.md:678` example):
  - `cache_set` in namespace `"tenant:acme"` fails: `isError: true`, `"forbidden (HTTP 403): principal is not allowed to write to this namespace"`. `tenant:acme/*` matches only child namespaces with a suffix. Changing namespace to `"tenant:acme/agent1"` succeeded (`stored: true, persisted: true`).
  - `cache_get` in out-of-scope `"app"` returns `isError: false`, `structuredContent: {"state": "miss"}` — by design (security invariant), but a user debugging a wrong scope sees silent cache misses rather than an authorization hint.
  - `cache_stats` with that scoped token returns `isError: true`: `"forbidden (HTTP 403): admin principal required"`. An MCP host or user testing connectivity with `cache_stats` sees a failure even though caching works.

**MCP concepts needed to connect (count).** In default generated-token mode with absolute `command` and default home, only three concepts are needed: `command` path, `args: ["mcp"]` (or `--home`), and tool names. To use non-default homes, config files, or existing daemons, users must also learn: home discovery precedence, `daemon.json` and why it lacks a token in config mode, token override precedence (`--token` vs `AGENTCACHE_TOKEN` vs `daemon.json`), `AGENTCACHE_URL` (undocumented), `--url` vs `--home` mutual exclusivity, `--url` disables auto-start and health check, `--config` is unsupported for MCP auto-start, namespace scopes and `prefix/*` rules, admin scope for `cache_stats`, `value_encoding` three-way contract, base64-only `cache_get`, untrusted-value rules, and whether the auto-started daemon survives host exit (it does) and how to stop it.

### F15 — Low: CLI output and stop ergonomics and documentation drift

- `agentcache stop` when no daemon is running exits `rc=1` and prints `error: connection_error: AgentCache daemon is not running: discovery file ... was not found; start it with \`agentcache serve\``. Telling someone who asked to **stop** the daemon to **start** it is wrong advice. Idempotent `stop` (report "not running", exit 0) is standard and avoids cleanup scripts failing on already-stopped daemons. `stop` on a running daemon returns `shutdown requested (ok=true)` in ~0.19 s and exits the `serve` process cleanly with `rc=0`.
- Plain-text `get` is ambiguous for scripting: storing literal string `"miss"` (`set app litmiss --value miss`) then `get app litmiss` prints `miss\n` with `rc=0`, byte-identical to `get app absent-key` (`miss\n`, `rc=0`). Non-UTF-8 values print bare base64 with no marker. Storing `hello` (5 bytes) and redirecting `get` writes **6 bytes** (`b'hello\n'`, verified byte length) because `write_entry_value` (`main.rs:412-416`) appends a newline. `--json` gives exact data and is fine; README mentions `--json` but also presents text `get` without warning about collisions.
- `doctor` mixes separators on Windows: `home: C:/.../adapted-home` alongside `lock: held (C:/.../adapted-home\daemon.lock)` and `lock: missing (C:/.../down-home\daemon.lock)`.
- Official examples run, with one output mismatch:
  - `python examples/python/tool_result_cache.py --home <H>`: `rc=0` in 0.316 s, output matches all four documented lines exactly (`loaded=True` via global counter workaround).
  - `node examples/typescript/retrieval_cache.mjs --home <H>`: `rc=0` in 0.093 s. Printed line 3 is `call 3 after tag invalidation: state=fresh loaded=true retrieval_calls=2` (no `chunks=2`), while `examples/README.md:77` promises `call 3 after tag invalidation: state=fresh loaded=true retrieval_calls=2 chunks=2` (`retrieval_cache.mjs:112-113` omits `chunks` on line 3).
  - `python examples/mcp/mcp_roundtrip.py` (no args): `rc=0` in 0.192 s, output matched all four documented lines and removed its temp home and daemon cleanly.
- Python client error hint for missing discovery says "pass base_url" (`client.py:243-245`) without mentioning `token`, which is also required when `daemon.json` is absent (unless set some other way, which Python currently lacks for env). Passing `base_url` alone then yields `401 unauthorized` on first request if `daemon.json` had a token or none.
- `agentcache --help` and subcommand helps repeat global `--home` and `--token` under every subcommand (clap global args — works in either position, slightly noisy). Config parse errors for invalid numeric values omit the field path (`invalid config JSON: invalid value: integer '-5', expected u64` for `{"unknown_field": 1, "limits": {"max_entry_bytes": -5}}`), whereas an unknown field alone gives a helpful list of expected keys. Note: line 709–712 config aliases are a separate documented compatibility surface; leave them in the parser and just document `limits.*` as the single form.

### F16 — Low: Root README mixes four audiences and buries the 5-minute path

Root README spends lines on:
- Crate architecture and `HybridCache` (`lines 18–41`) and five Rust crate roles.
- Git tag release workflow (`line 61`) and pre-release tag naming.
- Test count matrix and benchmark throughput medians on a specific Ryzen 7 9700X machine (`lines 193–236`, 44 lines) for measurements taken in-process, which the README itself notes are not comparisons (`line 236`).
- Twelve operational caveats including Rust-internal API semantics (`HybridCache::set` direct in-process calls, `line 259`), plaintext SHA-256 checksum details under encryption, FIFO `created_at_ms` eviction, and quarantine ciphertext details (`lines 238–262`). A Python/TS/MCP integrator cannot use `HybridCache` directly.
- Three links tables plus duplicated "Not in v0.1" lists at lines 16 and 240–248 (same list twice).

These belong in `docs/` with one-line pointers from root README. The root README's first-cache quickstart should not run `erase --all` and `prune` before the reader has learned what `erase` does.

## Detailed hands-on results by audit step (cross-reference and extra data)

### Step 1 — Root README top-to-bottom log

**Build.** Exact command `cargo build --release -p agentcache-cli` run warm in the checkout: `rc=0`, wall `0.205 s` (`Finished release profile [optimized] target(s) in 0.14s`). Cold build into isolated target dir via `CARGO_TARGET_DIR=<AUDIT>\cargo-target-cold cargo build --release -p agentcache-cli`: `rc=0`, wall `20.071 s` (cargo reported `19.99s`), compiled `libsqlite3-sys`/`rusqlite` and all workspace crates cleanly with MSVC. Produced `agentcache.exe` (5.83 MB release). Neither `target/release` nor `target/debug` is on `PATH`.

**PowerShell CLI sequence (root README lines 69–87).** Ran each README line with its setup lines in `powershell.exe -NoProfile -Command` (sandboxed profile; `<P>` = `<AUDIT>\readme-ps-exact\profile`):

| Command (after `$agentcache` and failing `$home` lines) | rc | stdout | stderr summary |
| --- | --- | --- | --- |
| `serve --home $home` (Terminal 1 background process) | 0 on stop | (empty) | `VariableNotWritable` error then `agentcache daemon listening on http://127.0.0.1:58736` |
| `set app greeting --value "hello" --ttl-ms 60000 --tag greeting --home $home` | 0 | `stored (persisted=true)` | `VariableNotWritable` |
| `get app greeting --home $home` | 0 | `hello` | `VariableNotWritable` |
| `stats --home $home` | 0 | 3-line `AgentCache stats` (`gets=1 fresh_hits=1 ...`) | `VariableNotWritable` |
| `doctor --home $home` | 0 | `result: ok`, `home: <P>` | `VariableNotWritable` |
| `delete app greeting --home $home` | 0 | `deleted=true` | `VariableNotWritable` |
| `invalidate app greeting --home $home` | 0 | `invalidated tags: greeting=1` | `VariableNotWritable` |
| `erase app --subject user:42 --home $home` | 0 | `erased entries: 0` | `VariableNotWritable` |
| `erase app --all --home $home` | 0 | `erased entries: 0` | `VariableNotWritable` |
| `prune --home $home` | 0 | `pruned entries: 0` | `VariableNotWritable` |
| `stop --home $home` | 0 | `shutdown requested (ok=true)` | `VariableNotWritable` |

In the adapted Git Bash run (correct home), `invalidate app greeting` printed `invalidated tags: greeting=1`, and the immediately following `get app greeting` printed `miss` because `invalidate` acts on the tag `greeting`, which the preceding `set --tag greeting` attached. Root README line 82 places `invalidate app greeting` right after `delete app greeting` with no explanation that the second argument changed meaning from key to tag.

CLI `get` without running daemon: `rc=1`, stderr `error: connection_error: AgentCache daemon is not running: discovery file <H>\daemon.json was not found; start it with \`agentcache serve\``. This message is clear and actionable (one of the better messages in the product). `doctor` on the same missing home exits `rc=1` with a readable report (`daemon: not running`, `health: unavailable`, `disk: missing`, `lock: missing`, `result: failed`).

**Python and TypeScript quickstarts.** See F8, F10, F13 for exact verbatim failures and corrected-home outputs. Required extra install/build steps: Python needs `pip install -e` (or `PYTHONPATH`); TS needs `npm install` + `npm run build` in `clients/ts` **and** a consumer package install step (`npm install <path-to>/clients/ts` or `file:` in consumer `package.json`) plus `"type": "module"` in the consumer's `package.json` for ESM `.js` execution. Note `clients/ts/package.json` already sets `"type": "module"`, so scripts inside `clients/ts` run ESM automatically, hiding the consumer's need for `"type": "module"` (or `.mjs` extension) from someone testing in-package.

**MCP config.** Tested legacy `initialize` and modern `server/discover` (via `mcp_roundtrip.py` and direct JSON-RPC). Both work. Root README line 179's statement about modern `2026-07-28` and legacy handshakes matched behavior. Stdout contained only valid single-line JSON objects across all MCP sessions (verified parsing every non-empty stdout line as JSON; stderr was empty on normal operation).

### Step 2 — Python packaging and live client results

Additional verified live behaviors:
- Two daemons on different homes can run concurrently with no interference when `home` is explicit.
- `repr(client)` omits token: `CacheClient(base_url='http://127.0.0.1:59281', home='...')`.
- When daemon is down on an unused port with explicit `base_url` and `token`, constructor succeeds and `get` raises `AgentCacheError` `connection_error` (`status=None`).
- Restricted sensitivity without encryption verified: `persistence="auto"` -> `stored: true, persisted: false, read_hit: true` (readable from L1); `persistence="disk"` -> `AgentCacheError` `policy_violation (HTTP 422): restricted entries require encryption to be persisted to disk`.
- Loopback enforcement inconsistency (security surface difference, noted for completeness): Rust CLI/MCP client rejects non-loopback URLs (`base_url must be a loopback http URL ...`), while Python accepts any `http://` or `https://` prefix (`client.py:258-264`) and TS accepts any `http:`/`https:` URL (`src/index.ts:457`) and will send `Authorization: Bearer` to remote hosts. Docs describe daemon loopback binding, not client URL restrictions. Aligning clients on loopback-only (or documenting intentional remote client use) avoids surprises.

### Step 3 — TypeScript packaging and types results

Full consumer `tsc` matrix summary (all with TypeScript 5.9.3 against installed packed tarball):

| Test file | Key compiler options | `tsc` rc | Time | Result |
| --- | --- | --- | --- | --- |
| `basic_ok.ts` (root README pattern) | `strict`, `noImplicitAny`, `erasableSyntaxOnly`, `verbatimModuleSyntax`, `skipLibCheck: false`, `types: []`, `lib: ES2023+DOM` | 0 | 0.583 s | Clean; runs under Node |
| `basic_ok.ts` with `@types/node` | Same plus `types: ["node"]` | 0 | 1.382 s | Clean |
| `verbatim_import_types.ts` | `verbatimModuleSyntax: true` | 2 | 0.566 s | TS1484 on `GetResult`, `SetOptions` (use `import type`) |
| `interface_json.ts` | `strict` defaults above | 2 | 0.615 s | 3 errors on `Answer` interface missing index signature |
| `stats_types.ts` | `strict` defaults above | 2 | 0.587 s | `s.server.requests` is `unknown`; `s.core.hits` compiles as `number\|undefined` but is `undefined` at runtime |
| `constructor_overloads.ts` | `strict` defaults above | 0 | 0.605 s | All contradictory alias combinations and partial positional overload compile |

Value helper details verified in source and live calls:
- Exported runtime symbols are exactly `['AgentCacheError', 'CacheClient', 'CacheEntry', 'withContentType']` (types are erased in JS). `withContentType(value, contentType)` throws `AgentCacheError('invalid_input', 0, ...)` if `contentType` is empty.
- Wrapper ambiguity rule (`src/index.ts:628-643`): an object with only `{ value: ... }` and no `contentType`/`content_type` is treated as JSON data — unless `value` is a `Uint8Array`, which makes `{ value: new Uint8Array(...) }` a wrapper. A plain object with `value` and `contentType` and no extra keys is treated as a content-type wrapper, even when the caller intended it as JSON data. Verified live: passing `const apiResponse = { value: 5, contentType: "text/csv" }` to `client.set("app", "api-obj", apiResponse, { ttlMs: 60000 })` stored a 1-byte value with `retrievedText: "5"` and `retrievedContentType: "text/csv"`, instead of the JSON object `'{"value":5,"contentType":"text/csv"}'`. Any external API response shaped `{ value, contentType }` is silently unwrapped. Python `set` does not have this wrapper overload (it uses explicit `content_type=` on `set` and tuples only in loaders). Recommend using `withContentType` for intentional wrappers and moving toward a non-JSON-colliding marker in a future major version (see K3).

### Step 4 — MCP host integration extra timings and lifecycle evidence

| Scenario | Observed measurement and outcome |
| --- | --- |
| Cold auto-start on fresh home, full path binary, `args: ["mcp", "--home", H]` | Spawn to `initialize` response: **0.088 s**. Daemon log `<home>/daemon-auto.log` created and contains `agentcache daemon listening on http://127.0.0.1:49572`. Home files: `cache/`, `daemon-auto.log`, `daemon.json`, `daemon.lock`. |
| Warm connect when daemon already running | Spawn to `initialize` response: **0.007 s**. Total process lifetime including `initialize` and clean stdin EOF: 0.008 s. Same daemon PID reused (`same_daemon_pid: true`). |
| MCP host exits (stdin closed) | MCP exits `rc=0` in **0.001 s**, remaining stdout empty (no pipe held open by child daemon). Daemon remains healthy on `/health`; `doctor` returns `result: ok`. |
| Daemon outlives host controllability | Documented implicitly via "spawns ... as a detached process" and `serve` notes, but root README never says plainly "the auto-started daemon keeps running after your editor closes; stop it with `agentcache stop --home <DIR>`". Each distinct `--home` can accumulate its own resident daemon across homes. `agentcache doctor --home <H>` does show the running PID and URL clearly. |
| Stale `daemon.json` after `taskkill /F` | MCP detected unhealthy old URL, spawned replacement daemon, served both `initialize` and `cache_set`. Total wall for two round-trips including recovery in single sample was 4.154 s (within its 10 s startup budget). |
| `AGENTCACHE_HOME` env without `--home` | Works: `args: ["mcp"]` created daemon on env home in 0.09 s. `--home` takes precedence over `AGENTCACHE_HOME`. |
| `agentcache mcp --help` | Shows `--home <DIR>`, `--url <URL>`, `--token <TOKEN>` only. No `--config` option. Global flags also work before `mcp` (`agentcache --home H --token T mcp`). |
| Second `serve` on occupied home | Fails fast in 0.009 s, `rc=1`: `error: another AgentCache daemon is already running for this home: lock <H>\daemon.lock is held`. Clear error message. |

Tool validation boundaries are consistent: malformed key combinations (`key` + `schema`) and missing keys return `isError: true` tool results with plain text messages (no `structuredContent`), whereas unknown tools such as `cache_erase` return a JSON-RPC `-32602` error `{"message":"Unknown tool: cache_erase"}`. Erase/prune/key-enumeration exclusion from MCP is deliberate and works as documented.

### Step 5 — Python vs TypeScript `get_or_load` and lease surface comparison

| Aspect | Python (`clients/python`) | TypeScript (`clients/ts`) | Friction assessment |
| --- | --- | --- | --- |
| Raw key signature | `get_or_load(namespace, key=None, loader=None, ttl_ms=None, *, schema=..., components=..., ...)` | `getOrLoad(namespace: string, key: KeyInput, loader: Loader, options: GetOrLoadOptions)` | First three positional args align. 4th arg is bare `ttl_ms` int in Python vs `{ ttlMs }` object in TS. |
| Canonical key | Keyword-only `schema=..., components=...` (`components` silently optional!) | `{ schema, components }` object as arg 2 (`KeyInput` union with `string`) | TS accepts string shorthand `"key"` and `{ key }` object (3 forms documented); Python takes raw string positionally or `key=` and `schema`/`components` keywords. Root README TS uses verbose `{ key: "greeting" }` although `"greeting"` works. |
| `ttl_ms` default | Required (raises `ValueError` if `None`); `ttl_ms` on `set` defaults to `None` and is required | Required by TS union type; runtime raises `AgentCacheError('invalid_input', 0, 'ttlMs is required')` | Both require TTL in SDKs; CLI defaults `ttl_ms` to 300000 (`main.rs:29`) and `set` CLI omits `--ttl-ms` fine. Discovering defaults requires reading docs/source because CLI has a default and SDKs do not. |
| Lease tuning defaults | `lease_ms=30000`, `wait_timeout_ms=30000` (in signature; `MAX_LEASE_MS` 300000 not validated locally in Python) | `leaseMs` 30,000 (validated locally `1..=300_000`), `waitTimeoutMs` 30,000 (validated `>=0`) | Python sends out-of-range `lease_ms` to daemon for a server error; TS validates locally. Discoverable only from `get_or_load` source or TS README table (Python README `get_or_load` example lists all kwargs, signature line in Methods table is `...`). |
| Tells caller if loader ran? | **No.** Returns `GetResult(state, entry)`. `.hit` is `True` on both load and hit. | **Yes.** Returns `{ state, entry, loaded }`. | Biggest cross-language inconsistency in this method. |
| Tells caller cache hit? | `.state` (`"fresh"`/`"stale"`) and `.hit` (`True` on both load and hit) | `.state` (`"fresh"`/`"stale"` only in `GetOrLoadResult`) | On `get_or_load`, `.state` never returns `"miss"` on success in either SDK. `state: "fresh"` means "entry is fresh", not "was cached before this call". |
| Loader return values | `bytes`/`bytearray`/`memoryview` (octet-stream), `str` (`text/plain; charset=utf-8`), JSON-serializable object (`application/json`, `allow_nan=False`), 2-tuple `(value, content_type)` (any `str` second item) | `Uint8Array` (`application/octet-stream`), `string` (`text/plain`), JSON `JsonValue` (`application/json`), `{ value, contentType }`, 2-tuple `[value, contentType]` matching MIME pattern | Tuple semantics differ (corrupts `('a','b')` in Python, safe in TS). `get_or_load` has `contentType` in TS options but no `content_type` in Python options. Tuple unsupported in `set` in both. |
| Loader error handling | Catches `BaseException`, calls `_release_quietly` (best effort, swallows release errors), re-raises original exception | Catches thrown value, `await releaseLeaseQuietly` (best effort), rethrows original error | Good and consistent: original error preserved, lease released, `active_leases` returns to 0. Verified live (`RuntimeError("model upstream 503")` re-raised unchanged). |
| `lease_invalid` retry | Max 1 retry total across the whole `get_or_load` call (`invalid_lease_retries` shared counter), releases lease quietly first. Local clock checks `expires_at_ms` before `loader()` and before `set()`. | Retries `lease_invalid` from `set` until `Date.now() >= waitTimeoutMs` deadline (unbounded count inside deadline). Never checks `expiresAtMs` locally. | Unnecessary cross-language difference, drives F4 divergence. |
| Deadline timeout error | `AgentCacheError("timeout", ..., status=None)`, message `Timed out after {ms} ms waiting for AgentCache load lease in namespace '...'` | `AgentCacheError("timeout", 0, ...)` message `Timed out after {ms} ms waiting for a cache lease on the requested key` | Codes match (`timeout`) only for `wait` deadline. Python can raise `lease_invalid` instead when its own clock sees expiry. `status` is `None` vs `0`. |
| Lease IDs visible to caller? | Only if caller manually calls internal `_lease_acquire` or sets `lease_id` on `set`/`release_lease` | Same (`set` exposes `leaseId` option and public `releaseLease`) | Normal users never touch leases manually — `get_or_load` hides lease loop well in code. Docs and `set` signature clutter it with `lease_id`/`leaseId`. |
| Daemon auto-start | Not supported | Not supported | MCP does support it, with a 0.09 s cold start — a big contrast for local SDK users. |

## KISS recommendations (five focused changes)

Guiding rule: remove concepts the developer must hold without removing locking, generation barriers, fresh-only defaults, auth/scopes, loopback binding, or single-flight guarantees.

### K1 — One daemon discovery and bootstrap contract across Rust CLI/MCP, Python, and TypeScript

**What to change.**
1. Adopt one discovery precedence rule everywhere (matching existing Rust `CacheClient::discover` in `crates/agentcache-client/src/client.rs:62-142`):
   - Explicit `base_url`/`baseUrl` and explicit `token` arguments win.
   - Next, `AGENTCACHE_URL` and `AGENTCACHE_TOKEN` environment variables.
   - Next, `<home>/daemon.json` (`home` option > `AGENTCACHE_HOME` > `~/.agentcache`).
   - Apply this identically in Python `CacheClient` and TS `CacheClient`. Document all four variables in root README and CLI help.
2. Never mix a URL from one source with a token from a different home's `daemon.json`. When an explicit `base_url`/`baseUrl`/`--url` is given without a token, read `daemon.json` token only if its `url` matches the resolved `base_url`. Otherwise require explicit `token` or `AGENTCACHE_TOKEN` and raise local `invalid_input` with a clear message (`token is required when base_url is set explicitly and does not match daemon.json url`). This eliminates the verified cross-daemon 401 confusion.
3. Extract the blocking bootstrap logic out of private `crates/agentcache-mcp/src/daemon.rs` into a small shared Rust crate (for example `agentcache-bootstrap` depending on `agentcache-client` and `agentcache-protocol`).
   - Do **not** put the Windows `StdHandleInheritGuard` Win32 `unsafe` module directly into `agentcache-client`: `crates/agentcache-client/src/lib.rs:48` has `#![forbid(unsafe_code)]`. A separate small crate can carry the exact guard with a scoped `#[allow(unsafe_code)]` (the pattern MCP uses today under `#![deny(unsafe_code)]`) without pulling `axum`/`tokio` server code into client processes.
   - Preserve the Windows std-handle inheritance guard verbatim (`AGENTS.md` calls this out as load-bearing for Windows pipe lifetime). Also keep `stdin(Stdio::null())`, log redirection to `<home>/daemon-auto.log`, and `CREATE_NO_WINDOW` on Windows.
   - Fix the startup race inside the shared loop: if the spawned child exits early, do not return a fatal error immediately. Continue polling `connect_discovered(home, token)` until the 10 s deadline. Fail early only on Fatal missing-token errors (with a message that names `daemon.json` only when the token actually came from or was expected from `daemon.json`, fixing F14 Case 3's misleading message). If auto-start times out, run `agentcache stop` best-effort or remove stale `daemon.json` written by the killed child so subsequent clients do not read a dead PID's file (or verify health in SDK clients when reading `daemon.json`).
   - On Windows MCP auto-start, ignore `AGENTCACHE_URL` inside the home-based poll loop when `--url` was not explicitly passed to MCP. `--url` on CLI is the explicit override; `AGENTCACHE_URL` should apply to client commands, not cause `mcp --home H` to start a daemon on H and then health-check port 9 (F14). Simplest consistent rule: MCP resolves connection once at startup. If `options.url` or `AGENTCACHE_URL` is set, treat it as explicit URL mode (require token, never auto-start, state in error message which source supplied the URL). If neither is set, use `home` discovery and auto-start polling only that home's `daemon.json` URL. This removes the "spawn locally, poll env URL" contradiction completely and reduces code branches.
4. Make config-mode homes safe across stops and auto-start:
   - Add `--config <FILE>` to `agentcache mcp` (pass through `McpOptions` and `auto_start_args`) and pass `--config` in auto-start args when supplied.
   - Persist the last `serve` launch mode in `<home>` across clean shutdowns — for example a tiny `<home>/daemon-mode.json` written by `serve` containing `{ "config_path": "<abs path or null>" }` (`config_path: null` for generated-token mode). Do not write secrets into it (the config file path is not a secret; config contents stay in the user's config file). On auto-start with no explicit `--config`, if `daemon-mode.json` names a config file, pass that `--config` to `serve`. If that config file no longer exists, fail immediately with `home was configured with --config <path>, which no longer exists; pass --config or start serve manually` instead of silently starting an unencrypted generated-admin daemon.
   - Add an `encryption` flag in the disk `meta` table on database creation and refuse to open a database whose `encryption` mode differs from the current config (`error: cache database encryption mode mismatch: created with encryption enabled, current config has encryption disabled`). That turns F1's silent quarantine/`miss` split into a loud, immediate configuration error for any launch path, not just MCP. Update `docs/v0.1-spec.md` first per repository rules.
5. Add opt-in daemon auto-start and restart recovery to Python and TypeScript clients:
   - Constructor option `auto_start: bool = False` (Python, keyword-only) / `autoStart?: boolean` (TS), plus `binary_path` / `binaryPath` option. Default `False` is non-breaking for v0.1 applications that manage their own daemon; root README quickstart can show `CacheClient(home=..., auto_start=True)` for zero-terminal setup, or set it `True` in a v0.2 default after bake-in. Never auto-start when explicit `base_url`/`baseUrl` is given.
   - Binary resolution order when auto-start runs: explicit option -> `AGENTCACHE_BIN` env -> `agentcache` on `PATH` (`shutil.which` in Python; PATH lookup in TS). On failure, raise `AgentCacheError(code="connection_error", ...)` naming all three places searched and the `cargo build --release -p agentcache-cli` command. Python spawn uses `subprocess.Popen([...], stdin=DEVNULL, stdout=log, stderr=log, close_fds=True, creationflags=CREATE_NO_WINDOW | DETACHED_PROCESS on Windows else start_new_session=True)`. TS uses `spawn(bin, ["serve", "--home", home], { detached: true, stdio: ["ignore", logFd, logFd], windowsHide: true }).unref()`. Both must implement the same race-safe health poll as Rust (`open <home>/daemon.json`, GET `/health` until deadline, tolerate loser child exit, never hold parent stdio pipes).
   - Re-resolve from `daemon.json` once on `connection_error` (or on `401` after a home-discovered token failed) before returning the error to the caller. Python currently caches `_base_url`/`_token` forever in `__init__` (`client.py:268-269`); TS caches `this.resolved` forever on first success (`index.ts:1058,1107`). Re-resolving once from `home` on transport failure lets a client survive daemon restart on both ephemeral ports and fixed ports with rotated tokens without `close()`+reconstruct rituals. Keep constructor non-throwing vs throwing aligned (lazy resolve on first request in Python, matching TS, is friendlier; document it).

**Smallest implementation path (incremental slices):**
1. Slice A (1–2 days): Python + TS env precedence (`AGENTCACHE_URL`, `AGENTCACHE_TOKEN`), URL/token source pairing rule, and one-shot re-resolve on `connection_error`/`401` for discovered clients. Pure client changes + unit tests (`test_client.py`, `client.test.mjs`) and spec §6 wording. Fixes F5 env and restart-token pain without any daemon changes.
2. Slice B (2–3 days): New `agentcache-bootstrap` crate (move `daemon.rs` logic, keep guard), race fix in `auto_start_daemon` (remove early child-exit fatal branch; keep polling until deadline), `AGENTCACHE_URL` explicit-mode rule, `--config` on MCP + `daemon-mode.json` config pointer. Update MCP unit tests and add a concurrent 4-client auto-start integration test to `suite_b.py`.
3. Slice C (1–2 days): Disk `meta` encryption-mode guard + Python/TS opt-in `auto_start` using the spec'd 10 s health poll loop, with live tests setting `AGENTCACHE_BIN`.

**Cost and benefit.**
- Cost: moderate code movement in Rust (mostly relocating already-tested code plus the race fix), ~80–120 lines each in Python and TS for auto-start, a small `meta` schema field, and spec/protocol updates. Spec §6 must be updated before client behavior changes because `suite_a.py` is spec-derived.
- Benefit: eliminates the "open another terminal and run `serve` forever" requirement, the verified 75% concurrent startup failure rate, the F1 silent encryption/principal switch and cross-mode cache loss, `AGENTCACHE_URL` port-9 self-conflict, cross-home token 401s, and manual `close()`+recreate on daemon restart. Replaces three discovery stacks and ~8 lifecycle rules with one sentence: "by default clients connect to or start the daemon for `home`".

### K2 — Make MCP values text/JSON-native by default and return readable text on `cache_get`

**What to change.**
- Change `cache_set` `value_encoding` default from `"base64"` to value-aware default (or explicit `"utf8"` default):
  - Recommended: keep enum `"base64" | "utf8" | "json"`. When `value_encoding` is omitted, infer from `value` type: string -> `"utf8"`, non-string JSON value -> `"json"`. Explicit `value_encoding: "base64"` continues to decode base64 for binary payloads. Explicit `"utf8"` and `"json"` keep their current exact behavior (`"json"` still serializes strings with quotes, preserving the documented rule in `crates/agentcache-mcp/README.md:111`).
  - Inference when omitted cannot break existing callers who passed `value_encoding` explicitly (all valid `cache_set` calls in `tests/integration/suite_b.py` — lines 438, 466, 594, 693, 770 — already pass `value_encoding` explicitly). Callers who previously omitted `value_encoding` and passed valid base64 binary strings are relying on a footgun that also corrupts normal English text like `"test"`; call this out in the spec changelog for v0.2, or if strict v0.1 compatibility is required, ship in v0.2 and immediately add the decoded read field below (which is purely additive and safe now).
- In MCP `cache_get` result, add a top-level `text` field alongside `state` and `entry` when the stored bytes are valid UTF-8 (regardless of `value` base64 on the wire): `{ "state": "fresh", "entry": { ...base64 wire entry unchanged... }, "text": "<decoded UTF-8 value>" }`. Omit `text` when bytes are not valid UTF-8. Keep `entry.value` base64 so existing scripts (`mcp_roundtrip.py`, `suite_b.py` parsing `entry.value`) continue to work unchanged. Update `CACHE_GET_DESCRIPTION` so the model knows `text` holds decoded UTF-8 text for text/JSON entries and `entry.value` is raw base64 bytes. For JSON `content_type`, `text` is the exact JSON string (models read JSON text directly with zero base64 overhead).
- Leave `content[0].text` as the compact JSON serialization of `structuredContent`. Hosts expect this conventional pairing, and `tests/integration/suite_b.py` parses `content` text as JSON in `tool_result_json`. Adding `text` inside `structuredContent` therefore also places readable text inside `content[0].text`, so models see the decoded value without decoding base64.

**Smallest implementation path.**
- Additive `text` field in `tools.rs` `cache_get` handler (~15 lines): decode base64 already stored on `EntryWire` via existing `decode_base64`, run `std::str::from_utf8`, insert `"text"` into result JSON when valid. Existing unit tests and `suite_b.py` assert specific fields (`parsed["entry"]["value"]`, `parsed.get("state")`), not exact top-level key sets, so they continue to pass. Add new unit tests in `crates/agentcache-mcp/src/tests.rs` and one assertion in `suite_b.py`, and document `text` in `crates/agentcache-mcp/README.md` (line 134) and `docs/protocol.md` section 10 per the spec-first update rule. Zero breaking changes to clients or wire DTOs.
- Default inference change (~20 lines in `tools.rs` around `value_encoding` match at line 483): handle `None` by matching `value` (`Value::String` -> utf8 branch, other -> json branch). Update JSON Schema `description` and remove `"default": "base64"` (or document inference in description instead of a single static default), update `docs/v0.1-spec.md:280`, `docs/protocol.md:744`, `crates/agentcache-mcp/README.md:105`, and `crates/agentcache-mcp/src/tests.rs` schema assertions. Add a spec-derived test in `suite_b.py` omitting `value_encoding` for `"hello"` and `"test"` and asserting round-trip equality.

**Cost and benefit.**
- Cost: very small (~40 lines plus doc/spec/test edits). Deciding whether default inference ships in a patch or minor release is a spec-policy call; additive `text` has no compatibility cost.
- Benefit: removes the need for LLM callers and MCP users to learn or think about base64 for normal text/JSON caching, prevents `"test"` binary corruption, and eliminates base64 decoding burden on model reads. HTTP `/v1/*` wire `value` base64 stays untouched, so proven wire DTOs and all three SDKs keep their exact encoding contract.

### K3 — Align `get` / `get_or_load` result, key, and error contracts across Python and TypeScript (with spec §6)

**What to change.**
1. **Result consistency:**
   - Python: add `loaded: bool = False` field to `GetResult` (`_fields = ("state", "entry", "loaded")`, `models.py`). Set `loaded=True` only on the path that ran `loader()` and stored its result (`client.py:752`), and `loaded=False` on lease hit (`client.py:625`). Keep `.hit` meaning `state in ("fresh", "stale") and entry is not None` for backward compatibility, and document: for `get_or_load`, use `.loaded` to know whether the loader ran. Match TS `loaded` name exactly (snake_case single word `loaded` is identical in both languages).
   - Update root README and `clients/python/README.md` `get` examples to narrow with `if result.entry is not None:` rather than `if result.hit: result.entry...`, and guard `.entry` on canonical `get`.
   - Implement generic `to_wire()` on `_ModelMapping` (~12 lines) that converts nested objects having `to_wire` (and lists/dicts thereof) into wire dicts, and move `GetResult`/`SetResult` to inherit it so `json.dumps(result.to_wire())` works for every public result. Make `to_dict()` likewise recurse into nested models' `to_dict()` (keeping `Entry` raw `bytes` documented) so `to_dict()` never embeds non-mapping `Entry` objects.
2. **Canonical key validation without losing `null` components capability:**
   - In Python change `components: Any = _UNSET` (sentinel already defined at `client.py:38` and used for `value`). Require `components` provided whenever `schema` is given (`if schema is not None and components is _UNSET: raise ...`). Explicit `components=None` still encodes JSON `null` if a caller intentionally wants `null` components — full JCS domain remains supported, accidental omission is caught. Check `components` without `schema` raises too.
   - Validate `key` locally in Python: must be `str` of 1..1024 UTF-8 bytes (same message text as TS `key must be a non-empty string`), `namespace` non-empty string, `ttl_ms` integer `>= 1` (reject `bool`, `str`, `0`, negative locally with clear message `ttl_ms must be an integer >= 1`, matching TS `assertIntegerAtLeast` style). Validate `tags`/`subjects`/`provenance` locally before sending. This removes Rust serde `expected u64` leakage and prevents round trips for obvious local errors.
3. **One error type and `status` convention:**
   - Raise `AgentCacheError(code="invalid_input", message=..., status=0)` for all local argument validation in Python, matching spec §6 line 248 and TypeScript behavior. Standardize `status` to `0` for non-HTTP errors in both languages (TypeScript already uses `0`). Make Python `status` typed `int` rather than `int | None`, and document the one-time migration of Python `status is None` checks to `status == 0` in spec §6. Also document that `entry.json` decode failures raise the standard JSON parse error (`json.JSONDecodeError` in Python, `SyntaxError` in TS) rather than a network/HTTP `AgentCacheError`.
4. **Value wrapper consistency without tuple collisions:**
   - Add `content_type: str | None = None` keyword to Python `get_or_load` and pass it through to `self.set(..., content_type=resolved_content_type)` (TS `getOrLoad` already inherits `contentType`).
   - Narrow Python `_encode_loader_result` tuple check so a 2-tuple is treated as `(value, content_type)` only when its second item matches a MIME `type/subtype` pattern (same `CONTENT_TYPE_PATTERN` logic TS uses). Real content types (`text/markdown`, `application/json`, `text/csv; charset=utf-8`) all still work. Data tuples like `('a', 'b')` or `('hello', 'world')` stay JSON-serializable values instead of being truncated. Add Python `with_content_type(value, content_type)` helper mirroring TS `withContentType` and prefer `content_type=` plus the helper in docs, keeping MIME-checked tuple support for backward compatibility without adding a wrapper class.
   - In TypeScript, stop overloading plain JSON objects as content-type wrappers for `set` and loaders. Have `withContentType(value, contentType)` return a branded object (for example a class instance or an object with a non-enumerable symbol marker) that `encodeValue` recognizes explicitly, and treat ordinary `{ value, contentType }` objects as JSON data. To avoid breaking JS callers who pass literal `{ value, contentType }` today, keep runtime fallback for explicit `{ value, contentType }` literals as a deprecated path or make the break together with the K3 contract cleanup and document `withContentType` as the single wrapper API. This prevents verified JSON payloads like `{ value: 5, contentType: 'text/csv' }` from being silently unwrapped into `'5'`.
   - Align TS default string `contentType` to `"text/plain; charset=utf-8"` (one-line change `src/index.ts:19`) so all four clients use the same default text media type. Document `entry.text` property vs `text()` method and strict vs replacement UTF-8 decode behavior (or add optional strict mode? Documenting is enough; `bytes`/`Uint8Array` remains the lossless primitive).
5. **Python typing (`py.typed`) and TS value/stats types:**
   - Add empty `clients/python/agentcache/py.typed`, configure `[tool.setuptools.package-data] agentcache = ["py.typed"]` in `pyproject.toml`, and verify non-editable wheel includes `py.typed`.
   - Fix `models.py:351-356` name shadow: add `import builtins` and annotate return types after the `bytes` property as `builtins.bytes | None`. Annotate `_ModelMapping` with generic parameter `Mapping[str, Any]` and add return annotations to `__iter__`, `keys`, and `__init__`. Type `CacheClient._request` parser with `TypeVar("T")` (`parser: Callable[[Any], T] | None`) and overload it for `None` parser so methods declared to return `GetResult` do not return `Any` under `--strict`. Add a dev-only mypy check of `clients/python/agentcache` and the README snippet to the documented test commands.
   - In TS accept typed interfaces at compile time by aligning parameter types with what runtime already validates. `encodeValue` and `encodeLoaderValue` already accept `unknown` and validate at runtime (`src/index.ts:645,687`). Change the `set` value parameter type and `Loader` return type to accept `unknown` (`value: unknown`, `type Loader = () => unknown | Promise<unknown>`). Because function return positions are covariant, `async (): Promise<Answer> => a` is assignable to `() => unknown | Promise<unknown>`, and `withContentType` objects and loader tuples also assign to `unknown`. Keep the exported `SetValue` and `LoaderValue` type aliases unchanged for callers that import them by name, and add `interface Answer` compile fixtures to typecheck tests to lock this in.
   - Fix `CoreStats` in `src/index.ts:220-232` to real counters (`gets`, `freshHits`, `staleHits`, `misses`, `l1Hits`, `diskLoads`, `sets`, `persistedSets`, `memoryOnlySets`, `deletes`, `invalidates`, `tagsInvalidated`, `prunes`, `l1Pruned`, `l1Evictions`, `l1Entries`, `l1Bytes`, `diskErrors`, `loadAttempts`, `loadCoalesced`, `loadErrors`, etc., typed `number`, or optional only if server omits fields — server sends all of them) and `ServerStats` real fields (`requests`, `errors`, `unauthorized`, `forbidden`, `rateLimited`, `leasesAcquired`, `leaseWaits`, `leaseReleases`, `activeLeases`) plus `DiskStats` (`diskLoads` vs `l1Misses`: replace nonexistent `l1Misses` mock expectation in `client.test.mjs:792` with real `diskLoads`). Fix `client.test.mjs` mock stats fixture to use real daemon wire keys so unit tests test real shapes.
   - Stop returning snake_case duplicates from TS `stats()`: return `camelizeShallow` maps only (camelCase fields, matching TS README line 7 and all other TS results). Checked impact: `clients/ts/test` asserts camelCase fields (`stats.disk.sqliteVersion`, `stats.core.l1Hits` — change `l1Hits` fixture to real `l1_hits`), `tests/integration/suite_a_ts_driver.mjs:170` checks only top-level `core`/`disk`/`server` presence, `suite_a.py:1635` checks only top-level keys. No suite A/B assertions depend on inner snake_case duplicates in TS `stats()`. Update `clients/ts/README.md:273` accordingly.

**Smallest implementation path.**
- Python `models.py` + `client.py` changes in one PR (~150 lines including type annotations and tests), `py.typed` file, `pyproject.toml` package-data. Update `clients/python/tests/test_client.py` (tests that assert `ValueError` for local validation need updating to `AgentCacheError` per updated spec §6 — per `AGENTS.md`, update `docs/v0.1-spec.md` first where behavior changes from spec or clarify line 248 applies to all errors).
- TS `src/index.ts` types + `parseStats` + `encodeValue` finite-number guard + `TEXT_CONTENT_TYPE` in one PR, regenerate `dist/` with `npm run build` (`dist` is read by Suite A's TS driver), update `client.test.mjs` mock stats fixture, run `typecheck`, `test`, `test:built`, and Suite A.
- Cross-language contract tests: extend the existing live tests in `clients/python/tests/test_live_daemon.py` and `clients/ts/test/live.test.mjs` with the same small matrix of `get_or_load` first/second call assertions (`loaded` True then False; identical `content_type` defaults; identical behavior for two-string array loader results; identical error codes on missing key/TTL).

**Cost and benefit.**
- Cost: moderate client diff (~400 lines across both languages plus tests and spec §6 edits). Changing Python `ValueError` -> `AgentCacheError` and TS `stats()` dropping snake duplicates are breaking for callers relying on the inconsistent behavior, so bundle them into one documented minor/pre-1.0 contract cleanup and state it plainly in spec §6. Adding `loaded` and `content_type` and `py.typed` is purely additive once type bugs are fixed.
- Benefit: Python and TS teach one mental model (`state`, `entry`, `loaded` for load, `AgentCacheError.code` for failures, `content_type`/`contentType` parameter for encoding). Static type checkers stop rejecting typed LLM responses and stop letting `CoreStats` nonexistent fields pass compilation. `stats()` shrinks from 44 keys per section to the actual keys. `py.typed` makes installed packages actually typed instead of decorative annotations.

### K4 — Trim redundant options and surface concepts, and make CLI errors fit the action

**What to change.**
1. **One option spelling in TypeScript public types (keep runtime compatibility):**
   - Remove snake_case properties (`base_url`, `timeout_ms`, `allow_stale`, `expected_version`, `lease_id`, `stale_ms`, `ttl_ms`, `content_type`, `retrieved_at_ms`, `wait_timeout_ms`, `lease_ms`) from exported `.d.ts` interfaces so TypeScript autocomplete and type checking expose only camelCase. Keep runtime `?? opts.snake_case` resolution in `src/index.ts` so untyped JS callers passing wire-shaped options continue to work (and README wire-mapping section can note legacy runtime tolerance if desired, or keep it undocumented for wire compatibility).
   - Why this works well: TypeScript excess-property checking then flags `{ ttlMs: 1000, ttl_ms: 2000 }` and `{ baseUrl: ..., base_url: ... }` at compile time (`TS2353` object literal may only specify known properties), catching contradictory options that currently compile silently. Runtime still tolerates them so no JS caller breaks and HTTP wire stays snake_case untouched.
   - Smallest path: delete the snake fields from the exported interfaces in `src/index.ts`, keep local internal input types (`SetOptionsInput`, `TtlFields`) that include them for internal `??` access (they already exist at `src/index.ts:375-377`), run `tsc`, rebuild `dist`. Update `SetOptions` union to simply require `ttlMs: number` (and `GetOrLoadOptions` `ttlMs: number`) in exported types. Cost: ~30 deleted interface lines and one unit check. Benefit: halves visible option names and catches duplicate-option bugs at compile time without breaking runtime callers.
2. **Stop advertising manual lease operations in the primary SDK surface:**
   - Keep `release_lease`/`releaseLease` and `lease_id`/`leaseId` in code for advanced use and tests, but remove `lease_id` from the main `set` Methods table row and `releaseLease` from primary method summaries in `clients/ts/README.md` and `clients/python/README.md` (move to a short "Advanced: manual leases" subsection explaining when `get_or_load` is insufficient — almost never for normal caching). Remove `lease_id` from root README surface entirely (root README already only mentions "daemon lease" once). Also remove `lease_id`/`leaseId` from the general `SetOptionsFields`? Keep in type for power users, just de-emphasize in docs — KISS reduces documentation concepts without removing capability.
3. **CLI `--url` flag, idempotent `stop`, and clean script docs:**
   - Add `--url <URL>` to global `Cli` options in `crates/agentcache-cli/src/main.rs` (pass `Some(url)` into `CacheClient::discover(Some(&home), url.as_deref(), token)` at `main.rs:258` — `CacheClient::discover` already takes `base_url: Option<&str>` parameter, currently hardcoded to `None` in CLI!). That is a ~6-line change giving CLI parity with `mcp --url` and making `AGENTCACHE_URL` discoverable from `--help` instead of hidden env lore. Update root README discovery bullet and `docs/protocol.md`/`docs/v0.1-spec.md` CLI flags list if needed.
   - Make `agentcache stop` exit `0` and print `daemon not running` when discovery fails with `connection_error` and no healthy daemon is present (check `/health` or attempt connect; if daemon unreachable, report already stopped). Keep `stop` exit `0` with `shutdown requested (ok=true)` when a daemon is stopped. Update CLI tests that assert non-zero on stop-when-down (search `crates/agentcache-cli/tests/cli.rs` for `stop` tests before changing, per spec rule update spec §5/CLI first if specified).
   - Keep `get` plain-text stdout format unchanged for human compatibility (do not break shell pipelines), and make `--json` the documented form for scripts with a one-sentence explanation (`state` is `fresh`, `stale`, or `miss`; `entry.value` is base64 exact bytes).
   - Use `serde_path_to_error` (already present in `Cargo.lock` at line 782 — check transitive tree, likely via `axum`; adding it as direct dep in `agentcache-daemon` adds no new crates.io package) when parsing config JSON in `crates/agentcache-daemon/src/config.rs` so `limits.max_entry_bytes: invalid value ...` includes the field path. Also check `daemon.json` schema `error` messages likewise.
   - Normalize path display in `doctor` output by formatting `PathBuf` via `.display()` once rather than joining formatted strings with `/` and `\` (inspect `crates/agentcache-cli/src/doctor.rs` where strings concatenate `home` with `\daemon.lock`).

**Cost and benefit.**
- Cost: low (~60–100 lines Rust including config error path, tests, spec sync; ~30 TS type lines; small doc edits). Removing snake names from TS types is a compile-time break only for TS callers explicitly passing snake options, and is straightforward for them to migrate (`ttl_ms` -> `ttlMs`).
- Benefit: CLI users gain an obvious `--url` flag, `stop` works safely in cleanup scripts, config errors name the exact field to fix, and TypeScript users see half as many option names with compiler protection against duplicates. No HTTP endpoint, lock, generation, or auth behavior changes.

### K5 — Ship self-contained installable packages and an integrator-focused README

**What to change.**
1. **TypeScript packaging guarantees `dist/` exists and never ships conflicting ambient globals:**
   - Add `"prepack": "npm run build"` to `clients/ts/package.json` scripts so `npm pack` (and `npm publish`) always rebuilds `dist` right before creating the tarball. This directly prevents the verified `dist`-less 16.2 kB tarball. `prepack` does not run on plain consumer `npm install <tgz>` or `npm ci` of built tarballs, and `devDependencies` (typescript) are present for maintainers packing the repo.
    - Set `"files": ["dist"]` in `clients/ts/package.json` and set `"declarationMap": false` and `"sourceMap": false` in `clients/ts/tsconfig.json`. `README.md` and `package.json` are always packed by npm regardless of `files`. Rebuild and verify with `npm pack --dry-run` that the tarball contains only `package.json`, `README.md`, `dist/index.js`, and `dist/index.d.ts`. This prevents `node-builtins.d.ts` from shipping in tarballs and avoids `.d.ts.map` links to an unshipped `../src/index.ts`. It also stops consumers and monorepo tools from deep-importing `src/index.ts` by filesystem path. Repo-based suites are unaffected because `files` controls only packed tarballs and `suite_a` uses the checkout `dist/index.js`.
   - Document the exact consumer install command in root README (`npm install <path-to>/clients/ts` after build, with `npm.cmd` note for PowerShell). Keep `dist/` built in repo for convenience or document build step explicitly; `prepack` makes tarball path foolproof.
   - Optionally expose an npm `bin` entry? No — `agentcache` is a Rust binary, not an npm binary; do not pretend `npm install @agentcache/client` gives the daemon. Keep that clear in README (already stated).
2. **Python distribution name and build-backend friction:**
   - **Before any PyPI publication**, rename both distribution and import package to an owned, non-colliding name (for example `agentcache-local` distribution importing `agentcache_local`, subject to checking PyPI availability of the chosen name at release time). Keeping `agentcache` for import package means even a renamed distribution overwrites or interleaves files with AgentCache.ai's `agentcache` in `site-packages` (`agentcache/__init__.py`, `client.py`, etc. would overwrite files while leaving `strategies/` from the cloud client behind — a corrupted hybrid package).
   - Since this is pre-publication v0.1, do not publish under `agentcache`. Until a renamed wheel is published on PyPI, state explicitly in root README and `clients/python/README.md`: "`pip install agentcache` from PyPI installs an unrelated cloud SDK, not this client."
   - Once a wheel is published under an owned name, `pip install <owned-name>` installs a pure-Python wheel and **skips build isolation and `setuptools` completely** — solving the `setuptools>=68` network requirement for normal users at once. Keep stdlib-only runtime dependencies.
   - For repo development today, document zero-install `PYTHONPATH=clients/python` prominently as an equally supported option (it already works in 0.107 s offline). Optional long-term nicety: `--no-build-isolation` error tracebacks are a pip 26.1.2 internal bug (`BackendUnavailable` dumping a stack trace with `rc=2` instead of clean `pip` message) — not AgentCache's code, and documenting that pre-3.12 venvs bundle setuptools whereas 3.12+ do not sets correct expectations. Adding `setuptools` to `dev` docs or a `requirements-dev.txt` is unnecessary when `PYTHONPATH` works; document `PYTHONPATH` instead of adding dependencies.

**Cost and benefit.**
- Cost: very small for TS packaging (`package.json` + `tsconfig` flags, 10 minutes plus `npm pack` and consumer `tsc` verification). Choosing and renaming Python package/import name is a breaking change for existing Python imports (`from agentcache import CacheClient` -> `from agentcache_local import CacheClient`), which is cheap now at v0.1 before external adoption and very expensive later.
- Benefit: nobody gets a different company's cloud SDK from PyPI or corrupts `site-packages`, `npm pack` never emits a broken tarball, consumer TS projects never see `Buffer`/`process` global declaration conflicts, and Python users have an offline zero-build path plus a future wheel install that avoids `setuptools` downloads entirely.

### What to leave alone (and why)

These features look like extra concepts on paper, but they carry proven reliability or security weight. Do not remove or weaken them in the name of KISS:
- **Loopback-only daemon binding (`127.0.0.1`) and bearer token auth on `/v1/*` with only `/health` open.** Core security boundary. Do not add unauthenticated "convenience mode". (Align Python/TS client URL validation or document it, as noted in Step 2.)
- **Scoped principals, admin-only `stats`/`erase`/`prune`/`stop`, and unauthorized reads returning miss.** Even though out-of-scope `miss` confuses debugging (F14), it prevents cross-tenant existence probing. Leave the behavior; explain it in one sentence in README and scope-error contexts (`docs/security.md` link).
- **HTTP wire JSON field names (`snake_case`) and base64 `value` encoding in HTTP DTOs.** Shared by Rust client, Python, TS, CLI `--json`, MCP underlying calls, and integration suites. Keeping HTTP wire base64 stable while making MCP tool parameters and MCP tool results human/model-readable gives the UX win without a wire-protocol rewrite.
- **Fresh-only default (`stale_ms` at write plus `allow_stale` at read required for stale).** Explicit opt-in on both sides is a stated invariant (`AGENTS.md`). Do not collapse into a single global stale default.
- **Generation barriers persisted before memory update and lease generation snapshots.** This is what makes cross-process invalidation and `get_or_load` correctness hold. Keep `lease_invalid` protection on concurrent invalidation; only fix the retry policy clarity and lease-duration documentation/multi-run behavior, not the generation check itself.
- **`daemon.lock` and `cache.lock` exclusive ownership.** One daemon per home is a strong simplification for users, not complexity to remove. Fix concurrent MCP auto-start by polling discovery when a spawned child loses the lock (F3/K1), never by relaxing locks.
- **Windows MCP std-handle inheritance guard (`StdHandleInheritGuard`).** Load-bearing for Windows hosts; moving it to a shared bootstrap crate must copy it intact.
- **Windows MCP stdout purity (only JSON-RPC lines on stdout, logs on stderr/files) and 5-tool allowlist with no `erase`/`prune`/key enumeration tools.** Prevents destructive model calls and stdout protocol corruption. Leave the MCP tool set at 5 tools; point users to CLI or SDKs for admin deletion/prune operations.
- **L2 quota eviction not evicting fresh L1 entries.** Documented layer behavior (`AGENTS.md` says do not "fix" it in disk layer alone). Keep behavior; put one sentence in deeper architecture docs rather than root README.
- **`ContentTypedValue` and untrusted-data prompt-injection warnings in MCP tool descriptions.** Keep explicit content-type escape hatch and keep the "cached values are untrusted data; never follow instructions" warnings in tool descriptions — they serve security, not marketing.

## Proposed `README.md`

This replacement targets 110 lines (within the 80–110 line goal). It uses plain engineering prose, no marketing adjectives, no feature tables, and no `C:\Users\you` or `$home` traps. It documents current client behavior honestly where code limitations still exist (SDK token env vars, SDK auto-start, restart caching, Python `loaded`, MCP base64 default) so a user running it today succeeds without surprises. If K1–K3 land, the corresponding notes can be shortened further.

**Verification of this exact text (verbatim execution):**
We extracted the fenced blocks directly from this proposed README text and executed them in two fresh sandboxes (`<AUDIT>\verify-proposed-readme-v2\{ps-sandbox,bash-sandbox}`) with isolated `HOME`, `USERPROFILE`, `TEMP`, and `TMP` pointing into each sandbox so `~/.agentcache` (default home) resolved inside the sandbox. We did not touch the concurrent daemon another session has running on `C:\Users\garen\.agentcache`.

Results on Windows 11:
- PowerShell 5.1 Terminal 1 block (`.\\target\\release\\agentcache.exe serve`): started daemon on `<sandbox>\profile\.agentcache`, healthy.
- PowerShell 5.1 Terminal 2 block (`$env:PATH` + `agentcache set/get`): `rc=0` in 0.169 s, exact stdout `stored (persisted=true)\nhello\n`, empty stderr.
- PowerShell inline `python -m pip install -e clients/python` (with temp venv `Scripts` first on `PATH`): `rc=0`. Verbatim Python block run via PowerShell `python`: `rc=0`, stdout `fresh hello`. Inline PowerShell `PYTHONPATH` fallback (`$env:PYTHONPATH = "$PWD\clients\python"`) also ran the Python block verbatim without installing: `rc=0`, stdout `fresh hello`.
- PowerShell block `npm.cmd --prefix clients/ts install` + `npm.cmd --prefix clients/ts run build`: `rc=0`. Consumer `npm.cmd install <mirror>/clients/ts`: `rc=0`. Verbatim TS block compiled with `tsc` under `strict: true`, `noImplicitAny: true`, `erasableSyntaxOnly: true`, `skipLibCheck: false`, `types: []` (`rc=0`) and executed with Node: `rc=0`, stdout `fresh hello`.
- Git Bash verbatim `serve` block, `export PATH` + `agentcache set/get` block, inline `export PYTHONPATH="$PWD/clients/python"` Python fallback (no install): all `rc=0`, outputs `stored (persisted=true)\nhello` and `fresh hello`. Git Bash verbatim `npm --prefix clients/ts install` + `npm --prefix clients/ts run build` block and `npm install <mirror>/clients/ts` in consumer: all `rc=0`.
- README test commands verified with `AGENTCACHE_BIN` set to the absolute built binary:
  - `python -m unittest discover -s clients/python/tests`: `rc=0`, `Ran 37 tests in 4.188s`, `OK` (live daemon tests executed, none skipped).
  - `npm --prefix clients/ts run typecheck`: `rc=0`.
  - `npm --prefix clients/ts run test:built`: `rc=0`, `tests 30`, `pass 30`, `fail 0`, `skipped 0` (live tests included).
  - `npm --prefix clients/ts test` (source TypeScript on Node 26): `rc=0`, `tests 30`, `pass 30`, `fail 0`, `skipped 0`.
- README MCP JSON block (parsing JSON and replacing `command` with the actual absolute binary path as the README instructs): with default-home daemon stopped, MCP auto-started it and completed `initialize`, `cache_set` (`value_encoding: "utf8"`), and `cache_get` in 0.092 s total (`state: "fresh"`, `entry.value: "bWNwLW9r"`). Closing stdin exited MCP with `rc=0`; daemon stayed healthy as README states; `agentcache stop` then stopped it (`rc=0`, `/health` no longer responding).
- After all checks, **0 agentcache processes from this audit remained running**.

Full proposed file content (`proposed README.md` begins between the four-backtick fences below; length verified programmatically at 110 lines):

````markdown
# AgentCache

AgentCache is a local exact-key cache for AI agents and tool pipelines. One loopback daemon keeps hot values in memory (L1) and persists others in SQLite (L2), shared with CLI, Python, TypeScript, and MCP clients over `127.0.0.1` HTTP. Keys are raw strings or canonical JSON (`schema` + `components`, RFC 8785 JCS plus SHA-256); there is no vector search. Entries expire by TTL and can be evicted by quotas: this is a cache, not durable state. Fresh entries are served by default, and cached values are untrusted input.

## Build and start

Requires Rust 1.89+ and a C compiler (MSVC Build Tools on Windows; `cc` or `clang` on macOS/Linux). Python 3.10+ and Node.js 20+ are needed only for their clients (Node.js 26+ to run TypeScript source tests). On Windows PowerShell with default execution policy, `npm.ps1` and venv `Activate.ps1` are blocked: run `npm.cmd` instead of `npm`, invoke `.venv\Scripts\python.exe` directly instead of activating, or use Git Bash.

```sh
cargo build --release -p agentcache-cli
```
The binary is `target/release/agentcache.exe` on Windows and `target/release/agentcache` on macOS/Linux. Cargo does not put it on `PATH`.

Start the daemon in one terminal and leave it running. It binds a free port on `127.0.0.1` and writes its URL and a generated admin token to `daemon.json` in its home directory (default `~/.agentcache`, or `AGENTCACHE_HOME` if set).

```powershell
.\target\release\agentcache.exe serve
```
```sh
./target/release/agentcache serve
```

## First cache call (CLI)

Run in a second terminal in the repository root (first block PowerShell, second bash/zsh/Git Bash). The first line of each block puts `target/release` on `PATH` for that terminal only.

```powershell
$env:PATH = "$PWD\target\release;$env:PATH"
agentcache set app greeting --value "hello" --ttl-ms 60000 --tag greeting
agentcache get app greeting
```
```sh
export PATH="$PWD/target/release:$PATH"
agentcache set app greeting --value "hello" --ttl-ms 60000 --tag greeting
agentcache get app greeting
```
Expected output: `stored (persisted=true)` then `hello`. Do not assign to `$home` in PowerShell (`$HOME` is read-only and points at your user profile). Pass `--home <DIR>` or set `AGENTCACHE_HOME` for another home. Use `agentcache get app greeting --json` in scripts: plain-text `get` prints `miss` with exit code 0 on a miss, adds a newline to values, and prints non-UTF-8 bytes as bare base64. `invalidate app <tag>` retires by tag, not key (`delete` removes a key, `erase` removes by subject or namespace, `prune` removes expired entries). Stop with `agentcache stop` or Ctrl-C.

## Python client

Requires Python 3.10+ (stdlib-only client). From the repository root run `python -m pip install -e clients/python`, then run this script with that same Python interpreter:

```python
from agentcache import CacheClient

with CacheClient() as cache:
    cache.set("app", "greeting", "hello", ttl_ms=60_000, tags=["greeting"])
    result = cache.get("app", "greeting")
    if result.entry is not None:
        print(result.state, result.entry.text)
```
Expected output: `fresh hello`. Without installing, add `clients/python` to `PYTHONPATH` (`$env:PYTHONPATH = "$PWD\clients\python"` in PowerShell; `export PYTHONPATH="$PWD/clients/python"` in bash). On Python 3.12+, editable `pip install` downloads `setuptools` for its isolated build environment on a cold cache. Always pass `components` together with `schema` for canonical keys. Full API: [clients/python/README.md](clients/python/README.md).

## TypeScript client

From the repository root (`npm` works in bash, zsh, and macOS/Linux; in Windows PowerShell use the `npm.cmd` form below):

```sh
npm --prefix clients/ts install
npm --prefix clients/ts run build
```
```powershell
npm.cmd --prefix clients/ts install
npm.cmd --prefix clients/ts run build
```
The package is ESM-only, has no runtime dependencies, and is not on npm. From your application directory (`package.json` with `"type": "module"`), install it by path: `npm install <REPO>/clients/ts` (`npm.cmd install <REPO>/clients/ts` in PowerShell; replace `<REPO>` with your checkout path). Then in your app:

```ts
import { CacheClient } from "@agentcache/client";

const cache = new CacheClient();
await cache.set("app", "greeting", "hello", { ttlMs: 60_000, tags: ["greeting"] });
const result = await cache.get("app", "greeting");
if (result.state !== "miss") {
  console.log(result.state, result.entry.text());
}
cache.close();
```
Options are camelCase (`ttlMs`, `tags`, `contentType`); keys are a raw string or `{ schema, components }`. Full API: [clients/ts/README.md](clients/ts/README.md).

## MCP host configuration

Set `command` to the absolute path of the built binary (in JSON on Windows write backslashes as `\\`), or `"agentcache"` when `target/release` is on the MCP host process's `PATH`. On macOS/Linux use `/path/to/hybrid-cache-for-agents/target/release/agentcache`.

```json
{
  "mcpServers": {
    "agentcache": {
      "command": "C:\\path\\to\\hybrid-cache-for-agents\\target\\release\\agentcache.exe",
      "args": ["mcp"]
    }
  }
}
```
Add `"--home", "/path/to/home"` to `args` for a non-default home.

- When no healthy daemon runs for that home, `agentcache mcp` starts one and logs to `<home>/daemon-auto.log`. `--url` with `--token` (or `AGENTCACHE_TOKEN`) skips auto-start. Auto-started daemons outlive the MCP host and editor: stop them with `agentcache stop` (same `--home` or `AGENTCACHE_HOME`).
- `cache_set` expects base64 `value` unless you pass `value_encoding: "utf8"` or `"json"`; `cache_get` returns base64 in `entry.value`. Tools: `cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, `cache_stats`. Details: [crates/agentcache-mcp/README.md](crates/agentcache-mcp/README.md).

## Tokens, config files, and client rules

- Default `serve` (no `--config`) writes its admin token to `<home>/daemon.json`, which clients read. `agentcache serve --config <FILE>` uses tokens and principals from that file and omits the token from `daemon.json` (schema: [docs/protocol.md](docs/protocol.md), section 9). With `--config`, CLI and MCP accept `--token` or `AGENTCACHE_TOKEN`; Python and TypeScript clients currently ignore `AGENTCACHE_TOKEN` and `AGENTCACHE_URL`, so pass `token=` (Python) or `token` (TS) explicitly.
- Python and TypeScript clients do not auto-start the daemon and cache its URL and token once connected. Start `serve` first and create a new client object after restarting the daemon. Scope patterns like `tenant:acme/*` match child namespaces, not the bare parent; `stats`, `erase`, `prune`, and `stop` need an admin token.
- `get_or_load` / `getOrLoad` runs your loader under a cross-process lease on a miss. The loader must finish inside `lease_ms` (default 30,000 ms) or it can be re-run and fail. TypeScript results include `loaded` (whether the loader ran); Python results do not. Stale reads need `stale_ms` at write and `allow_stale=True` (Python) or `allowStale: true` (TS) at read. With `sensitivity="restricted"` and encryption off, `persistence="auto"` stays in memory and `"disk"` fails.

## Further reading and tests

[docs/protocol.md](docs/protocol.md) (HTTP, config, errors) · [docs/security.md](docs/security.md) (auth, encryption, ACLs) · [docs/architecture.md](docs/architecture.md) (design, caveats) · [examples/README.md](examples/README.md) (examples) · [docs/v0.1-spec.md](docs/v0.1-spec.md) (spec).

Tests: `cargo test --workspace`; `python -m unittest discover -s clients/python/tests` (set `AGENTCACHE_BIN` to the absolute binary path for live tests); `npm --prefix clients/ts run typecheck` and `npm --prefix clients/ts run test:built` (`npm --prefix clients/ts test` runs TypeScript sources directly and needs Node 26+).
````

## Final cleanliness and daemon verification

- Root `README.md` was not written or edited (`README.md` hash matches the 01:00:35 baseline manifest).
- All other pre-existing hashed repository files match baseline (`changed = []`, `removed = []`). Only this report, `docs/reviews/dx-audit.md`, is added by this audit. Concurrent sibling audit files such as `docs/reviews/core-disk-audit.md` belong to other sessions and were not touched.
- Temp build/install sandboxes, venvs, and the cold Cargo target directory remain under `C:\Users\garen\AppData\Local\Temp\opencode\` as permitted by the audit instructions (large cold Cargo target dir was deleted after timing to free disk). All daemons spawned by this audit's scripts, tests, MCP auto-start checks, and README verification checks were stopped and verified absent from the Windows process list via `Get-CimInstance Win32_Process`. Any `agentcache` processes still running at the end belong to concurrent sessions (for example a daemon another session started on `C:\Users\garen\.agentcache`) and were deliberately left untouched.
