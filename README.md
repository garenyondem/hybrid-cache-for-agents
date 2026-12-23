# AgentCache

AgentCache is a local cache for AI agents and tool pipelines. One daemon keeps hot values in memory and persists to SQLite, shared by CLI, Python, TypeScript, and MCP clients over loopback HTTP. Fresh values are served by default. It is a cache, not durable state or a vector store.

## Build and start

Requires Rust 1.89+ and a C compiler (MSVC Build Tools on Windows; `cc` or `clang` on macOS/Linux). Build produces `target/release/agentcache.exe` on Windows and `target/release/agentcache` on macOS/Linux.

```sh
cargo build --release -p agentcache-cli
```

Start the daemon in terminal 1 and leave it running. Default home is `~/.agentcache` (`AGENTCACHE_HOME` or `--home DIR` overrides it):

```powershell
.\target\release\agentcache.exe serve
```
```sh
./target/release/agentcache serve
```

In terminal 2 (repo root), try the CLI. These first lines put `target/release` on `PATH` for that terminal only:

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

Expected: `stored (persisted=true)` then `hello`. In scripts use `agentcache get app greeting --json`. Stop with `agentcache stop` or Ctrl-C. Do not assign to `$home` in PowerShell (`$HOME` is read-only).

## Python client

Python 3.10+, standard library only. Install from this checkout (`python -m pip install -e clients/python`, which downloads `setuptools` on a cold cache), or skip installing with `PYTHONPATH` (`$env:PYTHONPATH = "$PWD\clients\python"` in PowerShell; `export PYTHONPATH="$PWD/clients/python"` in bash). Do not run `pip install agentcache` from PyPI; that name is an unrelated project.

With the default-home daemon running, this script prints `fresh True {'text': 'hello'}` on its first run:

```python
from agentcache import CacheClient

with CacheClient() as cache:
    r = cache.get_or_load("py-demo", "greeting:v1", lambda: {"text": "hello"}, ttl_ms=60_000)
    if r.entry is not None:
        print(r.state, r.loaded, r.entry.json)
```

`loaded` is `True` when this call ran the loader and `False` on a cache hit. API: [clients/python/README.md](clients/python/README.md).

## TypeScript client

Build the package from the repo root (use the `npm.cmd` block in Windows PowerShell; default PowerShell execution policy blocks `npm.ps1`):

```sh
npm --prefix clients/ts install
npm --prefix clients/ts run build
```
```powershell
npm.cmd --prefix clients/ts install
npm.cmd --prefix clients/ts run build
```

The ESM package is not on npm. From your application directory (`"type": "module"` in `package.json`), run `npm install <REPO>/clients/ts` (`npm.cmd install ...` in PowerShell). In your app:

```ts
import { CacheClient } from "@agentcache/client";

const cache = new CacheClient();
const r = await cache.getOrLoad("ts-demo", "greeting:v1", async () => ({ text: "hello" }), { ttlMs: 60_000 });
console.log(r.state, r.loaded, r.entry.json());
cache.close();
```

API: [clients/ts/README.md](clients/ts/README.md).

## MCP host

Set `command` to the absolute binary path (forward slashes work on Windows):

```json
{
  "mcpServers": {
    "agentcache": {
      "command": "C:/path/to/hybrid-cache-for-agents/target/release/agentcache.exe",
      "args": ["mcp"]
    }
  }
}
```

Use a Unix path such as `/abs/path/to/agentcache` on macOS/Linux. Add `"--home", "<DIR>"` for another home, or `"--config", "<FILE>"` to start a configured/encrypted home. If no daemon is healthy for the home, `agentcache mcp` starts one (reusing `<home>/daemon-mode.json` config when present). Auto-started daemons outlive the host; stop them with `agentcache stop`.

Tools: `cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, `cache_stats`. `cache_set` infers UTF-8 text for strings and JSON for other values (`value_encoding: "base64"` for binary). `cache_get` includes decoded `text` for UTF-8 values. Details: [crates/agentcache-mcp/README.md](crates/agentcache-mcp/README.md).

## Config, tokens, and rules

- Custom principals, limits, and encryption: `agentcache serve --config FILE` (schema: [docs/protocol.md](docs/protocol.md)). Config mode omits the token from `daemon.json`; pass `--token` or set `AGENTCACHE_TOKEN`. Connection env vars `AGENTCACHE_HOME`, `AGENTCACHE_URL`, and `AGENTCACHE_TOKEN` are honored by all clients and CLI; explicit arguments win. URLs must be loopback HTTP.
- **Keys and invalidation:** for canonical keys pass both `schema` and `components` (`components=None` explicitly means JSON `null`). Include model/prompt/tool/index versions and output-affecting parameters in `components`. Use `tags` + `invalidate` to retire dependency groups; `delete` removes one key. Do not cache side-effecting tool calls.
- **Freshness and quotas:** stale reads need `stale_ms` at write and `allow_stale` at read. Quota eviction removes disk rows only; hot L1 entries stay in memory under L1 policy.

## Releases, docs, and tests

Tags matching `v*` run [.github/workflows/release.yml](.github/workflows/release.yml) to build and attach Linux, macOS, and Windows archives plus `SHA256SUMS.txt` to the GitHub Release.

Docs: [examples/README.md](examples/README.md) · [docs/protocol.md](docs/protocol.md) · [docs/security.md](docs/security.md) · [docs/architecture.md](docs/architecture.md)

```sh
cargo test --workspace
python -m unittest discover -s clients/python/tests
npm --prefix clients/ts run typecheck
npm --prefix clients/ts run test:built
```

Set `AGENTCACHE_BIN` to the absolute binary path to include live-daemon tests in the client suites.

## License

[MIT](LICENSE)
