# AgentCache integration examples

Three runnable integration paths: Python client, TypeScript client, and MCP over stdio. Each uses a local stand-in for the real tool or retrieval call, so no API keys are needed.

## Before you start

From the repository root, build the release binary and the clients:

```sh
cargo build --release -p agentcache-cli
cd clients/ts && npm install && npm run build && cd ../..
```

- Python examples need Python 3.10+. The `agentcache` package is in `clients/python`; add it to `PYTHONPATH` (shown below) or run `python -m pip install -e clients/python`.
- The TypeScript example runs on Node 20+ and imports the built `clients/ts/dist/index.js`.
- On Windows PowerShell, use `.\target\release\agentcache.exe` and backslash paths.

## 1. Start a daemon for the Python and TypeScript examples

Run this in one terminal and leave it open:

```sh
# macOS / Linux / Git Bash
./target/release/agentcache serve --home ./.agentcache-demo
```

```powershell
# Windows PowerShell
.\target\release\agentcache.exe serve --home .\.agentcache-demo
```

The daemon binds an ephemeral loopback port and writes the URL and token to `.agentcache-demo/daemon.json`. The example scripts read that file from `--home`.

## 2. Python: cache a search-tool result

```sh
# Git Bash / Linux / macOS
PYTHONPATH=clients/python python examples/python/tool_result_cache.py --home ./.agentcache-demo
```

```powershell
$env:PYTHONPATH = "$PWD\clients\python"
python examples\python\tool_result_cache.py --home .\.agentcache-demo
```

Expected output on a fresh demo home:

```text
call 1: state=fresh loaded=True loader_calls=1 results=2
call 2: state=fresh loaded=False loader_calls=1 results=2
call 3 after tag invalidation: state=fresh loaded=True loader_calls=2 results=2
stats: fresh_hits=1 leases_acquired=2 invalidates=2
```

The script is `examples/python/tool_result_cache.py`. It shows:

- `CacheClient.get_or_load` running the loader once and serving the second call from cache.
- A canonical key (`schema="agent.tool.v1"` plus `components`) that includes the tool name, tool version, normalized arguments, index version, and policy version.
- `tags` and `invalidate` to retire all results that depend on an index version.
- `provenance` metadata stored with the entry.

To adapt it: set `NAMESPACE` from your authenticated tenant and agent ID, keep every output-affecting input in `tool_key`, and replace `search_docs` with the real tool call. The key normalizes whitespace and case with `normalize_query`; the loader uses the same function, so equivalent inputs share one entry.

## 3. TypeScript: cache retrieval results

With the same daemon running and the TypeScript client built:

```sh
node examples/typescript/retrieval_cache.mjs --home ./.agentcache-demo
```

Expected output:

```text
call 1: state=fresh loaded=true retrieval_calls=1 chunks=2
call 2: state=fresh loaded=false retrieval_calls=1 chunks=2
call 3 after tag invalidation: state=fresh loaded=true retrieval_calls=2
```

The script is `examples/typescript/retrieval_cache.mjs`. It caches a RAG retrieval result under `agent.retrieval.v1` with the tenant, collection, index version, embedding model, normalized query, and `top_k` in the key. `getOrLoad` reports `loaded` so the agent can log which calls reached the vector store. The second call differs only by surrounding whitespace, so it hits the same entry. Tag invalidation removes results tied to the old index.

In an application, import from `@agentcache/client`; this repository example imports `clients/ts/dist/index.js` directly so it runs without installing another package.

## 4. MCP: let an MCP host call the cache

`examples/mcp/mcp-config.json` is a minimal stdio server entry (replace `command` with the absolute path to your built `agentcache` or `agentcache.exe`):

```json
{
  "mcpServers": {
    "agentcache": {
      "command": "/absolute/path/to/agentcache",
      "args": ["mcp"]
    }
  }
}
```

Use `agentcache` only if it is on the MCP host process's `PATH`. Add `"--home", "<DIR>"` for a non-default home, or `"--config", "<FILE>"` when starting an encrypted or custom-configured home; otherwise `agentcache mcp` reuses the config path saved in `<home>/daemon-mode.json`. If no healthy daemon exists for that home, `agentcache mcp` starts one and writes its log to `<home>/daemon-auto.log`. `cache_set` infers UTF-8 text for strings and JSON for other values when `value_encoding` is omitted; `cache_get` returns decoded `text` for UTF-8 values.

To check the stdio transport without an MCP host:

```sh
python examples/mcp/mcp_roundtrip.py
```

Expected output:

```text
server: agentcache ['2026-07-28']
tools: cache_get, cache_set, cache_delete, cache_invalidate, cache_stats
cache_set: stored=True persisted=True
cache_get: state=fresh answer='A local hybrid cache for agents.'
cache_stats: disk_entries=1
```

The script uses the modern `2026-07-28` lifecycle (`server/discover`, per-request `_meta`) and a temporary home, then stops the daemon it started. The server also accepts the legacy `initialize` handshake used by older MCP clients. See `docs/security.md` before giving an MCP client access to user data; cached values are returned as untrusted data.

## Integration checklist

1. **Namespace:** derive `tenant:<id>/agent:<name>` from authenticated context. Do not take the tenant from model arguments or tool input.
2. **Keys:** include tool, model, prompt/template, index, and policy versions plus every output-affecting parameter. Bump a version when behavior changes; do not rely on TTL for correctness.
3. **Freshness:** fresh-only is the default. Set `stale_ms` when writing and pass `allow_stale` when reading only for data whose older value is acceptable. Do not serve stale responses for side-effecting actions or user-visible answers unless the product explicitly allows it.
4. **Invalidation:** tag entries with shared dependencies (`index:kb-2026-12`, `prompt:planner-v7`). Invalidate the tag after publishing a change. Use `subjects=["user:42"]` and `erase` for deletion requests, and `invalidate` before returning a successful update.
5. **Failures:** treat cache errors as a miss and run the real operation; keep loaders idempotent. `get_or_load` uses a daemon lease so concurrent callers wait for the first loader instead of repeating the work. Log error codes, not cached values or tokens.
6. **Sensitive data:** set `provenance.sensitivity` to `"restricted"` for secrets, prompts, or personal data. Without daemon encryption, restricted entries stay in memory; `"disk"` persistence returns `policy_violation`. See `docs/security.md` for enabling encryption and key rotation.
7. **What not to cache:** writes, payments, messages, and other non-idempotent tool calls. AgentCache is a cache, not a checkpoint or memory store.

## Cleanup

Stop the daemon and remove demo data:

```sh
./target/release/agentcache stop --home ./.agentcache-demo
rm -rf ./.agentcache-demo
```

```powershell
.\target\release\agentcache.exe stop --home .\.agentcache-demo
Remove-Item -Recurse -Force .\.agentcache-demo
```

## Troubleshooting

- `connection_error` or connection refused: no daemon is running for that home. Start `agentcache serve --home <DIR>` or pass the matching `--home`.
- `unauthorized`: the token does not match `daemon.json`. A daemon started with `--config` omits its token from `daemon.json`; pass `--token` or set `AGENTCACHE_TOKEN`.
- Python `ModuleNotFoundError: agentcache`: set `PYTHONPATH=clients/python` or install the package in editable mode.
- TypeScript `ERR_MODULE_NOT_FOUND`: run `npm install && npm run build` in `clients/ts`.
