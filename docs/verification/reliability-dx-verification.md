# Reliability, security, KISS, and DX verification report

Date: 2026-12-23 (initial verification plus two follow-up re-verifications).
Verifier role: independent final verifier with fresh context. Read-only on product code, tests, and specs.

Final verdict: **VERIFIED**.

All test, lint, format, and packaging gates pass on the final tree. Stress checks, black-box suites, and client tests pass. `mypy --strict` and documentation checks also pass. Blocker R-1 and blocker R-2 are **RESOLVED**. Nits N-2 through N-5 are **fixed**. N-1 stays a documented non-blocking micro-optimization note.

## 1. Environment and final tree state

| Item | Value |
| --- | --- |
| Host OS | Windows (`win32`), repository `D:\Projects\hybrid-cache-for-agents` |
| Windows Rust toolchain | `stable-x86_64-pc-windows-msvc` override |
| Rust / Cargo (Windows) | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1` |
| Python | 3.13.14 |
| Node / npm | `v26.15.1` / `11.21.3` |
| SQLite | bundled runtime `3.55.0` (`rusqlite 0.44`, `libsqlite3-sys 0.41.0`), engine `"sqlite"` |
| WSL | Ubuntu WSL 2, `rustc 1.95.0`, `cargo 1.95.0`, `gcc` present, 15 GiB RAM |

Reference documents read: `AGENTS.md`, `docs/v0.1-spec.md`, `docs/reviews/README.md`, `docs/reviews/triage.md`, `docs/protocol.md`, `docs/security.md`, `docs/architecture.md`. Pre-fix audit reports in `docs/reviews/` were treated as historical snapshots only.

Final tree mtimes and provenance:

- R-2 fix edit: `crates/agentcache-daemon/src/server.rs` at `2026-12-23 03:49:18`. This is the **only `.rs` file changed** across all follow-up rounds. Every other `.rs` file has mtime `<= 03:19:02`.
- Fresh binaries: debug `target\debug\agentcache.exe` at `03:49:46`, release `target\release\agentcache.exe` at `03:50:00`. Both postdate all Rust sources.
- Client/doc edits in final round at `03:49:18`: `models.py`, `clients/ts/README.md`, `docs/v0.1-spec.md`, `docs/protocol.md`, `docs/architecture.md`.
- Verifier doc edit (explicitly authorized by user): `docs/security.md` line 144. It now reads `` `lease/acquire` cache read and replacement `` instead of only `` `lease/acquire` replacement ``. That wording was only incomplete, never contradictory. No link or JSON block changed there.
- All gates below were run by this verifier on the final binaries and final sources.

## 2. Rust gates (final R-2 tree, verifier-run)

Bounded Cargo concurrency: `-j 2` and `CARGO_INCREMENTAL=0`. Run sequentially.

| Gate | Exact command | Exit | Result |
| --- | --- | --- | --- |
| Format | `cargo fmt --all -- --check` | 0 | Clean, no diff |
| Daemon clippy | `CARGO_INCREMENTAL=0 cargo clippy -p agentcache-daemon --all-targets -j 2 -- -D warnings` | 0 | 0 warnings (1.32s) |
| Workspace clippy | `CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -j 2 -- -D warnings` | 0 | 0 warnings |
| Daemon tests | `CARGO_INCREMENTAL=0 cargo test -p agentcache-daemon -j 2` | 0 | **56 passed, 0 failed, 0 ignored** |
| Workspace tests | `CARGO_INCREMENTAL=0 cargo test --workspace -j 2` | 0 | 30 targets, **360 passed, 0 failed, 0 ignored** |
| Debug/release build | Fresh binaries built after `03:49:18` source edit (verified mtimes `03:49:46` and `03:50:00`) | 0 | Binaries current and used by all suites below |

`agentcache-daemon` 56 tests: 39 unit + 4 `daemon_core` + 6 `daemon_hardening` + 5 `daemon_security` + 1 `daemon_uptime` + 1 doc-test.

Workspace 360 breakdown by crate: `cli` 11, `client` 25, `core` 128, `daemon` 55, `disk` 70. Also `mcp` 34 and `protocol` 30. Unit/integration subtotal 353 plus 7 doc-tests = **360**.

Linux cross-platform note: full WSL Ubuntu `cargo test --workspace -j 2` passed **362/362** earlier (`CARGO_TARGET_DIR=/tmp/agentcache-linux-verify-target`, cleaned afterwards). Since then only Windows-cross-platform daemon `server.rs` mutex logic changed, verified above on Windows. Earlier WSL Unix `0700`/`0600` permission tests both passed (`disk` and `protocol` crates unchanged).

## 3. Python client (`clients/python`)

Final run with live release daemon (`AGENTCACHE_BIN=D:\Projects\hybrid-cache-for-agents\target\release\agentcache.exe`):

- Command: `python -m unittest discover -s tests` from `clients/python`.
- Exit code: **0**.
- Exact output: `Ran 71 tests in 14.459s` — `OK` (**71 passed, 0 skipped**). Covers updated `Entry.to_dict` and all client rules.
- Earlier offline run (same 71 tests, `AGENTCACHE_BIN` unset): `Ran 71 tests`, `OK (skipped=5)`, all non-live tests pass.

Other checks:

- `clients/python/agentcache/py.typed` exists. Package is stdlib only.
- Direct serialization check: `Entry(value=b'hello', ...)` gives base64 `"aGVsbG8="` string in `to_wire()["value"]` and raw `b'hello'` in `to_dict()["value"]`.
- `mypy --strict`: `mypy 2.5.0` installed from pip cache into a Temp venv. Run `mypy --strict --cache-dir=<Temp> clients/python/agentcache` -> exit **0**, `Success: no issues found in 3 source files`. No `.mypy_cache` created in repo. Temp venv removed afterwards.

## 4. TypeScript client (`clients/ts`)

`clients/ts/src/index.ts` unchanged in final round (mtime `03:37:06`, already verified in prior round).

| Command (all with `AGENTCACHE_BIN` = fresh release path) | Exit | Result |
| --- | --- | --- |
| `npm run typecheck` (prior round on same `src/index.ts`) | 0 | `tsc -p tsconfig.json --noEmit` clean |
| `npm test` (prior round on same `src/index.ts`) | 0 | 43 pass, 0 fail, 0 skipped |
| `npm run test:built` (final round on fresh release daemon) | **0** | tests **43**, pass **43**, fail 0, skipped **0** (3323.9 ms) |

Final `npm run test:built` rebuilt `clients/ts/dist/` cleanly via `scripts/build.mjs`.

### Packaging (`npm pack --dry-run --json`)

- Exit code: **0** (`prepack` ran clean build).
- Package `@agentcache/client@0.1.0` contains **exactly these 4 files**:

| Path | Size (bytes) |
| --- | --- |
| `package.json` | 820 |
| `README.md` | 19737 |
| `dist/index.js` | 47043 |
| `dist/index.d.ts` | 11347 |

(`README.md` size rose from 19683 to 19737 because lead updated `clients/ts/README.md:256` for N-5.) No `.map` or `src/` files appear.

## 5. R-2 fix inspection and stress verification

### Code inspection (`crates/agentcache-daemon/src/server.rs`)

`handle_lease_acquire` (`server.rs:924–987`):

1. Runs **one `run_blocking` closure** on a blocking thread. Acquires `_barrier` first (`:930`) before any cache or lease lock.
2. Resolves key (`:931`), runs `cache.get(&get_request)` (`:933`) **inside `barrier` and before locking `leases`**. Returns `hit` immediately if fresh or allowed-stale entry exists (`:934–936`).
3. On miss, captures `namespace_snapshot` after the read under same `barrier` (`:940–943`) and computes checked `expires_at_ms` (`:944–947`).
4. Only then locks `leases` (`:949`) and purges expired records past grace. It returns `wait` for an active lease (`:951–963`) and checks `active_count` cap (`:964–966`). Finally it inserts or replaces the lease (`:969–987`).
5. Drop order on return is reverse declaration order: `leases` drops before `_barrier`. Lock order is strictly `barrier` -> `cache`/`mutation_lock`/generation tracker -> `leases`. `cache.get` is never called while holding `leases`.

Mutual serialization with lease-backed `handle_set` (`server.rs:688–752`):

- `handle_set` also holds `_barrier` (`:692`) across its generation snapshot, lease check (`:699–732`), `cache.set` (`:734`), and lease removal (`:739–749`). `leases` still releases at `:732` before `cache.set` at `:734`.
- Therefore `lease/acquire` and lease-backed `set` share one serialization barrier over read and lease/store decision. A contender can never combine a pre-commit `miss` read with an empty post-commit `leases` lookup. That exact interleaving caused R-2 before this fix.

Docs consistency: `docs/v0.1-spec.md:224` and `docs/protocol.md:499,502` accurately describe this lock scope and order. `docs/security.md:144` now also names `lease/acquire` cache read explicitly.

### Independent stress reproducer on fresh release binary (mtime `03:50:00`)

Temp-only script started a temp release daemon. It ran 27 rounds of 16 concurrent callers on one key. Settings: 1s loader sleep, 60s TTL, 30s lease. Assertions on every completed round: `loaded_count == 1` and `distinct_values == 1`.

| Phase | Rounds | Connection pattern | Result |
| --- | --- | --- | --- |
| Phase 1 | 12 | Non-keepalive, fresh TCP socket per poll (exact pattern that failed round 1 pre-fix with `loaded_count=2 distinct_values=2`) | **12/12 OK**, `loaded_count=1`, `distinct_values=1` every round |
| Phase 2 | 15 | Keep-alive, one persistent socket per worker thread | **15/15 OK**, `loaded_count=1`, `distinct_values=1` every round |

- Totals: **27/27 rounds passed, 0 logic failures, 0 OS socket error rounds**.
- Non-leader `waits` in Phase 1 were 17–19 each round. All 15 non-leaders observed genuine lease waits and then received `hit`. No caller was granted a phantom lease after first commit.
- `TIME_WAIT` during stress: start 1580, peak 4578, end 4342. Dynamic TCP port pool has 16384 ports (`49152`–`65535`). Zero `WinError 10048` or `WinError 10055` occurred.
- Daemon stopped with exit code 0; temp stress home removed (`exists=False`).

### Official coalescing test stability (5 spaced repetitions)

- Method: `python -m unittest suite_b.ConcurrencyLeaseTests.test_concurrent_get_or_load_single_loader`, 5 separate runs with `sleep 5` between runs.
- Result: **5/5 `OK`**, exit 0 each (`Ran 1 test` in 3.722s, 3.733s, 3.731s, 3.750s, 3.711s).
- `TIME_WAIT` stayed low across runs (2105 to 2873). Zero socket errors and zero double-loader failures.

## 6. Black-box integration suites (final normal full gates)

Run sequentially from repository root with `AGENTCACHE_BIN` unset (each suite's default fresh binary). No filters on full gates.

| Suite | Command | Binary | Exit | Exact result |
| --- | --- | --- | --- | --- |
| A | `python tests/integration/suite_a.py` | debug (`03:49:46`) | 0 | `Ran 54 tests in 16.415s`, `SUMMARY: total=54 passed=54 failed=0 errors=0 skipped=0`, `RESULT: PASS` |
| B (normal gate) | `python tests/integration/suite_b.py` | debug (`03:49:46`) | **0** | `Summary: 29 run, 29 passed, 0 failed, 0 errors, 0 skipped, 0 unexpected in 12.60s` |
| C | `PYTHONIOENCODING=utf-8 python tests/integration/suite_c.py` | release (`03:50:00`) | 0 | `SUMMARY: total=28 passed=28 failed=0 errors=0 skipped=0`, `Elapsed: 20.52s` |

- Combined full-gate totals: **111 run, 111 passed, 0 failed, 0 errors, 0 skipped**.
- Suite C check: `[PASS] test_14_mcp_env_url_isolation (0.53s)` passes.
- `TIME_WAIT` around Suite B: before 4807, after 5295 (well within 16384 ports). No socket pressure occurred.

Pre-fix history: Suite B passed 29/29 on one run and failed 28/29 on another. That failure had `2 != 1` loaders. It also failed 2 of 5 diagnostic runs then. Those historical failures exposed R-2, which is now fixed and verified above.

## 7. Release smoke, examples, and documentation checks

- Benchmark: fresh `target/release/agentcache.exe bench --iterations 200 --json` (exit 0). Valid non-empty JSON; `iterations == 200`; **`single_flight.loader_runs == 1`**.
- Examples verified against release daemon (unchanged since): Python `tool_result_cache.py --home <tmp>` exited 0 with expected output. TS `retrieval_cache.mjs --home <tmp>` exited 0 with expected output. Self-contained `mcp_roundtrip.py` exited 0 with 5 tools and correct roundtrip. Daemons stopped cleanly and temp homes removed.
- Live R-1 parity passed in prior round and is re-confirmed here. Python and TS store/read `('v', ' text/plain')` and `('v', 'text/plain\n')` identically. Also `('v', 'text/x%y')` matches. Both JSON cases give `application/json` and exact JSON bytes; `text/x%y` gives `text/x%y` in both; readers report `loaded=False`. Bidirectional check passed.

Documentation link and JSON validation re-run after final doc edits:

| File | Lines | Relative links | `json` fenced blocks |
| --- | --- | --- | --- |
| `README.md` | **118** | 9 | 1 |
| `docs/protocol.md` | 660 | 8 | 16 |
| `docs/security.md` | 276 | 6 | 0 |
| `docs/architecture.md` | 414 | 7 | 1 |
| `clients/ts/README.md` | 382 | 0 | 0 |
| **Total** | — | **30** | **18** |

- All **30** relative Markdown links exist (0 broken). All **18** `json` blocks parse with `json.loads` (0 errors).
- Root `README.md` unchanged and still **118 lines** (well below old 281).

## 8. KISS and code-health review summary

Reviewed primary modules in initial pass and re-inspected all changed sections in follow-ups:

- Core: `hybrid.rs`, `generation.rs`, `key.rs`. Order is `bump_lock` -> `state`; `state` never held across `save_generation`. `mutation_lock` never held during loader. Memory-only rules intact.
- Disk: `store.rs`. Order `inner` -> `quarantine_lock` never inverted. Blob writes, unlinks, and `recover()` scans stay under `inner`. Quarantine cap is 128; `quarantined` counts only written records. Exact `u64` prune and keyless-open guard intact.
- Daemon: `server.rs`, `runtime.rs`, `leases.rs`. `barrier` -> `cache`/generation -> `leases` order now holds across both `lease/acquire` and lease-backed `set`. `leases` never held across `cache.set` or `.await`. Bounded 5s shutdown drain and `daemon-mode.json` handling intact.
- MCP: `daemon.rs`, `tools.rs`. 5-tool allowlist and `value_encoding` inference intact. UTF-8 `structuredContent.text` and `StdHandleInheritGuard` + `CREATE_NO_WINDOW` intact. Token order and URL isolation rules intact.
- Clients: R-1 tuple detection unified; N-2 through N-5 cleanups confirmed correct. Only `unsafe` in reviewed files is documented `StdHandleInheritGuard`; `agentcache-core` forbids unsafe.

### Findings status

| ID | Status | Summary |
| --- | --- | --- |
| R-1 | **RESOLVED** | Both SDKs share `tchar` MIME pattern, no `.trim()` in TS, `fullmatch` in Python, and explicit `content_type` option priority over tuple. Live cross-language parity passed. |
| R-2 | **RESOLVED** | `handle_lease_acquire` holds `barrier` across `cache.get`, generation snapshot, and lease check/insert. `leases` locks after `cache.get`. 27/27 stress rounds and 5/5 spaced coalescing runs and full Suite B 29/29 pass. |
| N-1 | Non-blocking note (open by design) | Repeated JCS serialization (2–3x) on canonical-key HTTP requests (`server.rs` `extract_key_spec` plus handler `resolve` plus core `prepare`). Input bounded by 128 KiB compact pre-check and 64 KiB JCS cap. Micro-optimization only; lead intentionally deferred. |
| N-2 | **Fixed** | Redundant `to_wire` overrides removed in `models.py`. Follow-up micro-note also fixed: `Entry.to_dict` now iterates `EntryMeta._fields` (`models.py:317`) and avoids wasted base64 encode. |
| N-3 | **Fixed** | TS `normalizeKey` checks UTF-8 byte length via `TextEncoder` (`index.ts:655–659`) and fails locally with `invalid_input` (`status=0`) and zero requests. |
| N-4 | **Fixed** | Python `call_timeout_or_raise` returns `min(self._timeout, remaining)`; `_release_quietly` uses optional budget timeout with 0.5s default cap instead of fixed 2s. |
| N-5 | **Fixed** | `clients/ts/README.md:256` now states "Explicit `options.contentType` overrides a MIME tuple content type". Matches `index.ts:739` and `client.test.mjs:2100–2101`. |

## 9. Remaining known limitations (documented or deferred)

From `docs/reviews/triage.md` deferred items, `AGENTS.md`, and `docs/v0.1-spec.md`:

1. L2 quota eviction removes disk rows only and keeps still-fresh hot L1 entries (documented layered behavior). L2 eviction uses host wall clock and saturating `i64` index timestamps approximation (`store.rs`).
2. Non-admin `cache_stats` returns 403 and out-of-scope `get` returns `miss` (intended non-disclosure rules).
3. CLI plain-text `get` human output adds trailing newline; scripts must use `--json` (`docs/v0.1-spec.md:295`).
4. Metadata rollback editing requires DB file write access and is outside local threat model; AEAD rejects ciphertext row-swap.
5. PyPI package `agentcache` is an unrelated product. Use local path / `PYTHONPATH` only, never `pip install agentcache`.
6. Manual lease methods (`release_lease` / `releaseLease`) remain for advanced callers, de-emphasized in docs.
7. Out of scope for v0.1 (spec §1): semantic/vector cache and remote multi-node tier. Also budget ledger, prompt-cache adapters, framework adapters, and streamed partial values. Also AOP interceptors and native Python/TS embedded bindings.
8. Single-flight timeouts bound callers, not loader execution. In-process leader thread keeps running after waiter timeout (`hybrid.rs`); daemon `wait_timeout_ms` does not preempt a running loader (`docs/protocol.md`).
9. `RecoveryReport.removed_expired_entries` and `quarantined_entries` remain 0 for struct compatibility (`store.rs`). `recover()` never deletes expired rows; `prune` handles expiry.
10. N-1 repeated JCS micro-optimization deferred as noted above. No CI test workflow exists (`.github/workflows/release.yml` builds release artifacts on `v*` tags only); local gates are the quality gate.

## 10. Process and temporary hygiene

- Zero `agentcache.exe` processes before tests and zero after all runs. `tasklist` found no matching tasks and `Get-CimInstance` returned 0.
- All temporary daemon homes removed (`exists=False` verified for script-managed homes). All test daemons exited cleanly (stop exit 0).
- WSL `/tmp/agentcache-linux-verify-target` removed and verified absent earlier.
- Temp mypy venv and all verifier scratch directories (`ac-verify3`, `rust-gates-*`, etc.) removed under `C:\Users\garen\AppData\Local\Temp\opencode`.
- Standard Python `__pycache__` directories left per task permission. No `.mypy_cache`, `build/`, `*.egg-info`, or `.agentcache-demo` in repo root or `clients/python`. `clients/ts/dist/` is expected build output.
- Repository edits by verifier across all rounds: this report (`docs/verification/reliability-dx-verification.md`) and the one authorized phrase on `docs/security.md:144`. Product code and tests were never edited by verifier.

## 11. Final verdict

**VERIFIED** on the final tree:

- Rust: `fmt` clean, daemon and workspace `clippy --all-targets -D warnings` clean, daemon tests **56/56**, full workspace **360/360** pass. Fresh debug and release binaries postdate all Rust sources. Earlier Linux WSL full suite passed **362/362** on unchanged non-daemon crates.
- Stress & concurrency: **27/27** independent R-2 stress rounds pass (`loaded_count == 1`, `distinct_values == 1`, zero OS socket errors). Official coalescing test passes **5/5** spaced runs. Required lock orders (`barrier` -> `cache`/generation -> `leases`, `inner` -> `quarantine_lock`, `bump_lock` -> `state`) verified.
- Black-box suites (full runs): Suite A **54/54**, Suite B **29/29**, Suite C **28/28** (including `test_14_mcp_env_url_isolation`), **0 skipped**.
- Clients: Python **71/71** live (0 skipped) and `mypy --strict` clean. TypeScript `test:built` **43/43** live (0 skipped), typecheck and `npm test` clean on same `src`. Tarball has exact 4 files.
- Smoke/docs: bench valid JSON with `loader_runs == 1` and examples exit 0. Links **30/30** valid and JSON blocks **18/18** valid. `README.md` is **118 lines**.
- Findings: R-1 and R-2 **RESOLVED**; N-2 through N-5 **fixed**; N-1 documented non-blocking note. Zero `agentcache` processes left running.
