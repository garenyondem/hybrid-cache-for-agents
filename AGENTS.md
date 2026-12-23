# AGENTS.md

AgentCache is a Rust workspace for a local exact-key hybrid cache aimed at AI agents: L1 memory + SQLite/disk L2, a loopback daemon, CLI, stdio MCP server, and Python/TypeScript HTTP clients. `docs/v0.1-spec.md` is the behavior source of truth; `docs/research/` is historical background, not current API guidance.

## Environment and commands

- Rust 1.89+, edition 2021. Bundled SQLite (`rusqlite 0.44`, SQLite 3.55.0) needs a C compiler; on Windows install MSVC + VS Build Tools. This checkout is set to the `stable-x86_64-pc-windows-msvc` toolchain because `gcc` is not on `PATH`.
- No external services are needed for any test suite. There is no test CI or pre-commit config; `.github/workflows/release.yml` only builds and publishes release artifacts on `v*` tags, so the local commands below are the test gate.
- Run `cargo fmt --all -- --check` before handing off Rust changes; `cargo fmt --all` is clean.

```sh
# Rust build, tests, lint
cargo build -p agentcache-cli                 # target/debug/agentcache[.exe]
cargo build --release -p agentcache-cli       # target/release/agentcache[.exe]
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Python client (stdlib only; tests use unittest)
cd clients/python && python -m unittest discover -s tests -v

# TypeScript client (Node >= 20; only dev dependency is typescript)
cd clients/ts && npm install && npm run typecheck && npm test
npm run build          # regenerate dist/ after editing src/index.ts
npm run test:built

# Black-box integration suites (need debug binary and built TS dist/)
cargo build -p agentcache-cli
python tests/integration/suite_a.py
python tests/integration/suite_b.py
python tests/integration/suite_c.py
```

- The Python and TypeScript live-daemon tests skip unless `AGENTCACHE_BIN` is an absolute path to the built `agentcache` binary. A skip is not live coverage.
- `suite_a.py` / `suite_b.py` use `AGENTCACHE_BIN` when set, otherwise `target/debug/agentcache(.exe)`; a missing binary exits 2. They spawn temporary daemons on ephemeral loopback ports.
- Suite A exercises the daemon/API, Python + TypeScript clients, auth, quotas, encryption, and CLI. Suite B covers MCP, leases/concurrency, corruption/restart recovery, lifecycle, and bench. Suite C (`suite_c.py`, defaults to the release binary unless `AGENTCACHE_BIN` is set) is the end-to-end audit regression suite (token pairing/redirects, encrypted-home protection, MCP auto-start races/config reuse, lease timing, body/JCS limits, graceful shutdown). `clients/ts/dist/` is generated (gitignored, never committed) and read by Suite A's TS driver; run `npm run build` in `clients/ts` after a fresh clone and after changing `clients/ts/src/index.ts`. Keep `Cargo.lock` and `package-lock.json` tracked for `--locked` / reproducible CI builds.
- The suites are spec-derived black-box tests. Change product code (or update `docs/v0.1-spec.md` first), not assertions, when behavior disagrees.

## Workspace boundaries

- `crates/agentcache-core`: key resolution/JCS, policy, entry model, generation barriers, byte-bounded L1, `HybridCache`, in-process single-flight, core stats. Keep it free of SQLite, async runtimes, web frameworks, and the disk crate; it forbids unsafe code. The `DiskStore` trait lives here.
- `crates/agentcache-disk`: only crate that links SQLite and crypto. Owns WAL/blob storage, exclusive `cache.lock`, AEAD, quotas/eviction, quarantine/recovery, disk stats. Details are in its README.
- `crates/agentcache-protocol`: wire DTOs, error/status mapping, daemon discovery helpers, `max_request_body_bytes`. Shared by daemon, CLI, MCP, and Rust client; wire changes also affect both language clients and integration suites.
- `crates/agentcache-daemon`: loopback HTTP router, bearer auth/scopes, leases, config parsing, `daemon.lock`, `daemon.json`, graceful shutdown. The daemon is the only place that combines core + disk, auth, and leases.
- `crates/agentcache-client`: blocking localhost HTTP client used by CLI and MCP. `crates/agentcache-mcp`: dual-era stdio MCP server; stdout must contain only JSON-RPC lines. `crates/agentcache-cli`: the `agentcache` binary (`serve`, `mcp`, `doctor`, `stats`, `get`, `set`, `delete`, `invalidate`, `erase`, `prune`, `stop`, `bench`); `bench` runs in-process without a daemon.
- `clients/python` and `clients/ts`: thin HTTP clients plus the `get_or_load`/`getOrLoad` lease loop. Caching/auth/eviction logic belongs in the Rust core/daemon, not clients.
- `tests/integration/suite_a*`, `suite_b*`: black-box suites. `examples/`: runnable demos and integration checklist.

## Invariants that are easy to break

- Fresh-only is the default. Stale entries are served only when written with `stale_ms` and read with `allow_stale=true`; generation invalidation overrides freshness. Expired or generation-invalid entries must never be served.
- Key input is exactly one of raw `{ "key": "..." }` or canonical `{ "schema": ..., "components": ... }`; never both. Canonical JSON uses RFC 8785 JCS + domain-separated SHA-256.
- `provenance.sensitivity = "restricted"` without encryption means `persistence=auto` stays memory-only (`persisted=false`) and `persistence=disk` fails with 422 `policy_violation`.
- Generation barriers are persisted before memory is updated (tag invalidation, subject erase, namespace erase). A load lease snapshots the namespace generation plus all tag/subject generations for that namespace; `set` with that `lease_id` returns 409 `lease_invalid` if anything changed.
- `/v1/set` request body limit is `ceil(max_entry_bytes * 4 / 3) + 1 MiB` capped at 64 MiB (use `agentcache_protocol::max_request_body_bytes`); key-only endpoints (`get`, `delete`, `lease/acquire`) are limited to 1 MiB and small admin/lease endpoints to 128 KiB.
- One daemon per home (`daemon.lock`), one disk owner per cache dir (`cache.lock`), loopback binding only. Generated-token mode writes the admin token to `<home>/daemon.json`; config mode omits it, so clients need `--token` or `AGENTCACHE_TOKEN` (env home is `AGENTCACHE_HOME`).
- Windows MCP auto-start in `crates/agentcache-mcp/src/daemon.rs` clears std-handle inherit flags before spawning `agentcache serve`. Removing that guard makes the auto-started daemon keep the MCP host's stdout pipe open; Suite B's auto-start test hangs on Windows.
- L2 quota eviction removes disk rows only and does not evict a still-fresh hot L1 copy. This is documented behavior; do not "fix" it in the disk layer alone.
- Never commit runtime secrets: `daemon.json` holds the generated admin token, and `serve --config` JSON files hold principal tokens and encryption keys. `.gitignore` excludes them (plus root `config*.json`, `*.local.json`, `*.pem`, `*.key`); commit only non-secret templates like `config.example.json` / `.env.example`.

## Where to look

- Entry docs: `README.md`, `examples/README.md`.
- Design/API/security: `docs/architecture.md`, `docs/protocol.md`, `docs/security.md`; exact behavior contract in `docs/v0.1-spec.md`.
- Current proof: latest reliability/DX verification report is `docs/verification/reliability-dx-verification.md` (`VERIFIED`). `docs/verification/v0.1-integration-verification.md` is the earlier baseline report, and `docs/benchmarks/v0.1.md` is a benchmark snapshot; re-run affected commands after code changes. `docs/reviews/` holds PRE-fix audit reports and `triage.md`.
- Crate/client specifics: `crates/*/README.md`, `clients/python/README.md`, `clients/ts/README.md`.
