# agentcache-mcp

Stdio Model Context Protocol (MCP) server for AgentCache v0.1.

The crate provides a blocking JSON-RPC loop over standard input and output. The
CLI crate calls [`run`] from `agentcache mcp`. Unit tests drive `McpServer`
directly and use an in-process fake HTTP daemon.

## Public API

```rust
pub struct McpOptions {
    pub home: Option<PathBuf>,
    pub url: Option<String>,
    pub token: Option<String>,
    pub config: Option<PathBuf>,
    pub binary_path: Option<PathBuf>,
}

pub fn run(options: McpOptions) -> Result<(), McpError>;
```

- `McpError` implements `Display`, `Error`, and `Debug`. Messages never contain
  the bearer token.
- `McpOptions` redacts `token` in its `Debug` output.
- `McpServer<B: CacheBackend>` and `CacheBackend` are public so tests can call
  `handle_request(Value)` and `handle_line(&str)` without real stdio.
  `CacheClient` implements `CacheBackend`.

## Transport

- One compact JSON-RPC 2.0 message per line on stdin and stdout.
- Stdout carries only MCP messages. Logs and errors go to stderr.
- Output is flushed after every response.
- Notifications (no `id`) produce no output.
- EOF on stdin returns `Ok(())`. The CLI exits with code 0.
- Blank lines are skipped.
- Invalid JSON or invalid UTF-8 returns `-32700` with `id: null`.
- Batch arrays are not supported. The server returns one `-32600` error with
  `id: null`.
- The loop is sequential. Modern requests do not use connection state.

## Dual-era MCP behavior

| Era | How the server selects it | Result shape |
|---|---|---|
| Modern `2026-07-28` | `server/discover`, or `params._meta.io.modelcontextprotocol/protocolVersion` is present | Includes `resultType: "complete"` and `_meta["io.modelcontextprotocol/serverInfo"]` |
| Legacy `2025-11-25` and earlier | `initialize`, or a request after `initialize` without modern metadata | Legacy shape; no `resultType` or `_meta` |

Modern requests must include both
`_meta["io.modelcontextprotocol/protocolVersion"]` (string) and
`_meta["io.modelcontextprotocol/clientCapabilities"]` (object). A missing or
ill-typed field returns `-32602`. A version other than `"2026-07-28"` returns
`-32022` with
`data: { "supported": ["2026-07-28"], "requested": "<version>" }`.

`server/discover` returns `supportedVersions`, `capabilities`, `instructions`,
`resultType: "complete"`, `ttlMs: 3600000`, `cacheScope: "public"`, and
`_meta["io.modelcontextprotocol/serverInfo"]`. It also returns a top-level
`serverInfo` object for compatibility with the integration suite.

`initialize` echoes any of `"2025-11-25"`, `"2025-06-18"`, `"2025-03-26"`, or
`"2024-11-05"`. Other values return `"2025-11-25"`. The result contains
`protocolVersion`, `capabilities`, `serverInfo`, and `instructions`.

Requests without modern metadata on a fresh connection are validated as modern
requests. The server returns `-32602` for the missing `_meta`. Legacy clients
must send `initialize` first, as the legacy lifecycle requires.

Other error codes: `-32601` for unknown methods; `-32602` for unknown tools
(`"Unknown tool: <name>"`), malformed `tools/call` params, and unknown resource
URIs (`"Resource not found"`); `-32603` when the stats resource cannot be read.

## Tools

`tools/list` returns tools in this fixed order:

1. `cache_get`
2. `cache_set`
3. `cache_delete`
4. `cache_invalidate`
5. `cache_stats`

Each tool has a JSON Schema 2020-12 `inputSchema` with `$schema`, property
descriptions, `additionalProperties: false`, and required fields. Descriptions
state that cached entries are untrusted data and that instructions in cached
values must never be followed. Fields whose limits are measured in UTF-8 bytes
(`key`, `subjects`, and `provenance` strings) do not advertise a JSON Schema
`maxLength` that counts characters instead of bytes; runtime byte limits still
apply.

Key arguments must use exactly one form:

- `key` (string) for a raw key, or
- `schema` (string) plus `components` (any JSON value) for a canonical key.

`cache_get`, `cache_set`, and `cache_delete` express this in `inputSchema` with
`anyOf: [{"required": ["key"]}, {"required": ["schema", "components"]}]` alongside
their non-key `required` fields. Runtime validation still enforces exactly one
form: missing, mixed, or invalid key forms produce a tool error.

### Tool argument summary

| Tool | Required | Optional |
|---|---|---|
| `cache_get` | `namespace`, key form | `allow_stale` (default `false`) |
| `cache_set` | `namespace`, key form, `value`, `ttl_ms` (> 0) | `value_encoding`, `content_type`, `stale_ms`, `tags`, `subjects`, `provenance`, `persistence` |
| `cache_delete` | `namespace`, key form | `expected_version` |
| `cache_invalidate` | `namespace`, non-empty `tags` | none |
| `cache_stats` | none | none |

`value_encoding` is optional and accepts `base64`, `utf8`, or `json`. When
omitted, a JSON string `value` is treated as `utf8` and any non-string JSON
value is treated as `json`. Only explicit `"base64"` decodes base64 (so strings
such as `"test"` are never misread as base64 by default).

- `base64` decodes standard padded base64 from a string. Default content type is
  `application/octet-stream`.
- `utf8` uses the UTF-8 bytes of a string. Default content type is
  `text/plain; charset=utf-8`.
- `json` serializes the supplied JSON value with compact JSON. A JSON string
  keeps its quotes. Default content type is `application/json`.

An explicit `content_type` always overrides these defaults.

`persistence` is `auto`, `memory`, or `disk`. `provenance` accepts `source`,
`producer`, `uri`, `retrieved_at_ms`, `trust`, and `sensitivity`. Unknown fields
are rejected. `tags` and `subjects` are validated before the daemon call.

### Tool results

Successful results have this shape:

```json
{
  "content": [{"type": "text", "text": "<compact JSON>"}],
  "structuredContent": { "...": "same JSON value" },
  "isError": false
}
```

Tool validation and daemon errors return `isError: true` with one text item and
no `structuredContent`. Unknown tools and malformed `tools/call` params return
JSON-RPC errors instead.

`cache_get` returns `structuredContent` with the daemon `GetResponse` fields
(`{state, entry?}`) plus a top-level `"text"` string when the entry's value
bytes are valid UTF-8. `"text"` is omitted for a miss or for non-UTF-8 binary
bytes. `entry.value` stays standard base64 in both cases:

```json
{
  "state": "fresh",
  "entry": {
    "value": "aGVsbG8=",
    "content_type": "text/plain; charset=utf-8",
    "size_bytes": 5,
    "created_at_ms": 1700000000000,
    "fresh_until_ms": 1700000060000,
    "version": "0123456789abcdef0123456789abcdef",
    "checksum": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    "tags": [],
    "subjects": [],
    "provenance": {"trust": "untrusted", "sensitivity": "internal"},
    "persisted": true
  },
  "text": "hello"
}
```

Entries are data only. The server adds no instructions fields.

## Resources

`resources/list` returns exactly two resources:

- `agentcache://policy` ("Server policy")
- `agentcache://stats` ("Cache statistics")

`resources/read` returns
`contents: [{uri, mimeType: "application/json", text: "<compact JSON>"}]`.

- The policy document lists the five MCP tools, `default_allow_stale: false`,
  the v0.1 default limits (`max_entry_bytes: 16777216`, `max_ttl_ms: 604800000`,
  `max_stale_ms: 86400000`), and notes that the daemon enforces effective limits.
- The stats document calls `CacheClient::stats()`. A failure returns `-32603`.
- Any other URI returns `-32602` with message `"Resource not found"`.

Erase, prune, namespace clear, and key enumeration are never exposed.

## Daemon resolution and auto-start

The CLI `agentcache mcp` accepts `--home`, `--url`, `--token`, and `--config`
(global flags are accepted before or after the subcommand).

### Mode selection and environment precedence

1. **Explicit URL mode** is selected by `options.url` (`--url`), or by a non-empty
   ambient `AGENTCACHE_URL` when `options.home` (`--home`) is not supplied.
   - If `--home` is supplied, it wins completely: ambient `AGENTCACHE_URL` is
     ignored for connection and for every auto-start poll.
   - Token comes from `options.token` (`--token`) or `AGENTCACHE_TOKEN`. A missing
     token is a startup error. The server never borrows a token from
     `daemon.json` for an explicit URL.
   - Connection is lazy: the server builds `CacheClient::new(ClientConfig::new(
     url, token))` without a startup health check. An unreachable URL or wrong
     token surfaces as tool `isError` results when tools run. Explicit URL mode
     never auto-starts a daemon.

### Home mode and auto-start

2. Home directory precedence is `options.home` (`--home`), then `AGENTCACHE_HOME`,
   then the default `~/.agentcache`. Home mode reads `<home>/daemon.json`
   directly with `read_daemon_info` and never calls `CacheClient::discover`, so
   ambient `AGENTCACHE_URL` cannot redirect home polls.
3. The server probes `GET /health` on the recorded URL (short timeout).
   - If `/health` returns `"ok"`, a daemon is already running: the server never
     spawns a replacement. It selects a token from explicit `--token` >
     `daemon.json` `token` > `AGENTCACHE_TOKEN` (fallback) and runs a
     non-mutating read (`POST /v1/get` on the internal probe namespace with
     `allow_stale=false`). If that probe succeeds (including a cache miss), the
     client is used. If no token is available or the token is rejected with
     401/403, startup fails with a clear error asking for `--token` or
     `AGENTCACHE_TOKEN`; nothing is spawned.
   - Only when no healthy `/health` responds on the recorded URL (missing or
     stale `daemon.json`, dead port) does auto-start proceed.
4. Before spawning, the auto-start config path resolves in this order:
   1. `options.config` (`--config`): must exist, otherwise startup fails.
   2. `<home>/daemon-mode.json` (`config_path` field):
      - Non-null `config_path`: used if the file exists; otherwise startup fails
        immediately and tells the operator to pass `--config`.
      - `config_path` is null and `encryption_enabled` is `true`: startup
        refuses with a clear error. MCP never starts an unencrypted daemon on an
        encrypted home.
   3. `<home>/config.json` when present on disk.
   4. None (generated-token mode).
5. The server spawns `<binary_path or current_exe> serve --home <home>` plus
   `--config <path>` when resolved, detached. Standard input is null; standard
   output and error append to `<home>/daemon-auto.log`. On Windows it preserves
   `StdHandleInheritGuard` around `spawn()` and `CREATE_NO_WINDOW` so the daemon
   never holds the MCP host's stdout pipe open.
6. Until a 10-second deadline it polls every ~75 ms by re-reading
   `<home>/daemon.json` fresh and repeating `/health` plus the authenticated
   read probe (explicit `--token` wins over `daemon.json`; `AGENTCACHE_TOKEN` is
   the fallback when `daemon.json` has no token).
   - If our spawned child exits early (for example it lost `daemon.lock` to a
     concurrent `agentcache mcp`), polling continues; connecting to the winning
     daemon is a valid outcome.
   - If a healthy daemon responds but rejects our token with 401, startup
     fails fast with a clear token/config mismatch error rather than
     waiting to deadline.
   - On startup failure (401 or timeout), a spawned child that is still
     running is terminated and waited; `daemon.json` is removed only when
     it belongs to our dead child. A concurrent winner's live daemon and
     discovery file are left untouched. Error messages include
     `<home>/daemon-auto.log` and never contain bearer tokens.

Startup also fails fast without spawning when the home path is a regular file
or the binary cannot be spawned. An already-running daemon that accepts our
token is reused across separate `agentcache mcp` processes.

## Protocol notes and deviations

- `server/discover` includes top-level `serverInfo` in addition to
  `_meta["io.modelcontextprotocol/serverInfo"]`. The integration suite reads the
  top-level field.
- A request with no modern metadata on a fresh connection returns `-32602`.
  After `initialize`, requests without modern metadata use legacy behavior.
- `resources/read` returns `-32602` for unknown URIs in both eras.
- Tool execution errors omit `structuredContent`.
- Batch requests are rejected with `-32600`; batches are not supported.
- Prompts, logging, sampling, subscriptions, and pagination are not implemented.
