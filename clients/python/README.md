# AgentCache Python client (v0.1)

Standard-library-only Python client for the local AgentCache daemon.
Requires Python 3.10+. There are no runtime dependencies.
The package ships `py.typed` and supports type checkers such as mypy.

> **PyPI warning:** `pip install agentcache` from PyPI is an unrelated product.
> Use `PYTHONPATH=clients/python` or install from this repo path.
> Never run `pip install agentcache` from PyPI.

## Install from this repository

### Zero-install with `PYTHONPATH`

From the repository root, add `clients/python` to `PYTHONPATH`:

```powershell
$env:PYTHONPATH = "clients/python"
python -c "from agentcache import CacheClient; print(CacheClient)"
```

```bash
PYTHONPATH=clients/python python -c "from agentcache import CacheClient; print(CacheClient)"
```

### Editable install from the repo path

From the repository root:

```bash
python -m pip install -e clients/python
```

Offline machines can add `--no-build-isolation` after installing `setuptools` in the environment.

## Quick start

Start the daemon first with `agentcache serve --home <dir>` (or via `agentcache mcp`).
The Python SDK never auto-starts the daemon.

```python
from agentcache import AgentCacheError, CacheClient

with CacheClient(home="C:/path/to/home") as cache:  # reads <home>/daemon.json
    cache.set("tenant:acme", "greeting", "hello", 60_000, tags=["greeting"])

    result = cache.get("tenant:acme", "greeting")
    if result.hit and result.entry is not None:
        print(result.state, result.entry.text)

    # Canonical key: pass schema and components together. Never pass key too.
    key = {"query": "what is agentcache?", "top_k": 3}
    cache.set("tenant:acme", value={"answer": 42}, ttl_ms=60_000,
              schema="rag.v1", components=key)
    cached = cache.get("tenant:acme", schema="rag.v1", components=key)
    if cached.hit and cached.entry is not None:
        print(cached.entry.json)

    cache.delete("tenant:acme", "greeting")
```

`set` accepts `bytes`, `str`, or JSON-serializable values.
Default content types are `application/octet-stream` for bytes and `text/plain; charset=utf-8` for strings.
Other JSON values default to `application/json` (compact UTF-8).
Pass `content_type` to override the content type on `set` or `get_or_load`.

`GetResult` has `state` (`"fresh"`, `"stale"`, `"miss"`), `hit` (bool), `loaded` (bool), and `entry` (`Entry` or `None`).
`Entry` decode helpers are properties: `entry.value` / `entry.bytes` (raw bytes), `entry.text` (UTF-8 string), and `entry.json` (parsed JSON).
`to_wire()` returns a JSON-compatible wire dict (base64 `value`).
`to_dict()` returns nested plain dicts; `GetResult.to_dict()` and `SetResult.to_dict()` are JSON-serializable.
Only `Entry.to_dict()` keeps raw `bytes` in `value`; use `Entry.to_wire()` for JSON.

## Discovery, environment variables, and token pairing

Configuration precedence is:

1. Explicit `base_url` and `token` arguments.
2. Environment variables `AGENTCACHE_URL` and `AGENTCACHE_TOKEN`.
3. `<home>/daemon.json`, where home resolves as `home` argument, then `AGENTCACHE_HOME`, then `~/.agentcache`.

`AGENTCACHE_HOME` always controls home resolution, even when `AGENTCACHE_URL` is set.
SDKs never auto-start the daemon.

### Token pairing rule

A `daemon.json` token is never mixed with an unrelated URL.
`CacheClient` uses a `daemon.json` token only when `daemon.json` exists and its `url` matches the resolved base URL (trailing slash ignored).
Without `token` or `AGENTCACHE_TOKEN`, an explicit `base_url` or `AGENTCACHE_URL` that does not match `daemon.json` fails at construction.
That local failure is `AgentCacheError(code="invalid_input", status=0)`. Nothing is sent over the network.

### Loopback-only URLs and credentials

Only loopback HTTP URLs are accepted:

- `http://127.0.0.1[:port]`
- `http://localhost[:port]`
- `http://[::1][:port]`

Non-HTTP schemes (`https:`), non-loopback hosts, userinfo, queries, and non-root paths are rejected locally with `invalid_input` (`status=0`).
Redirects (3xx) are never followed, so `Authorization` is never sent to a redirect target.
Tokens are redacted as `[redacted]` in error messages and never appear in `repr(client)`.

### Restart recovery

Home-discovered clients re-read `<home>/daemon.json` once on `connection_error`.
They also re-read it on `401 unauthorized` when the token came from `daemon.json`.
If the URL or discovered token changed, the client updates it and retries once.
This recovers from daemon restarts with a new port or a rotated token on the same port.

Clients with an explicit `base_url` or `AGENTCACHE_URL` never switch to another URL.
Explicit `token` and `AGENTCACHE_TOKEN` values are never overwritten from `daemon.json`.

## `get_or_load` (cross-process single-flight)

`get_or_load` uses daemon leases so concurrent callers share one loader execution:

- Cache or lease hit: returns immediately with `loaded=False`.
- Another loader holds the lease: sleeps `retry_after_ms` and retries within `wait_timeout_ms`.
- Acquired lease: runs `loader`, stores the value with `lease_id`, and returns `GetResult` with `loaded=True`.

`loaded` is `True` only when this call ran `loader` and stored the result.
`hit` is `True` for any fresh or stale `GetResult` entry, including a fresh load.

If `loader` raises, the client releases the lease best-effort and re-raises the original exception.

### Loader return types and `content_type`

A loader can return `bytes`, `str`, a JSON-serializable value, or a `(value, content_type)` tuple.
A 2-tuple is treated as `(value, content_type)` only when the second item is a string matching MIME `type/subtype`.
For example, `("x", "text/markdown")` stores `b"x"` as `text/markdown`, while `("a", "b")` stores JSON `["a","b"]`.

The explicit `content_type=` keyword on `get_or_load` always wins over a tuple content type.
`str` loader values default to `text/plain; charset=utf-8`.

### Timeouts and `lease_invalid` retries

`wait_timeout_ms` bounds the whole operation across lease acquire, wait sleeps, and `set` HTTP calls.
Per-call HTTP timeouts are capped to the remaining budget.
`loader` never starts after the deadline has elapsed. Synchronous loader code itself is not preempted.

`lease_invalid` responses retry with small bounded backoff (50–200 ms) up to at most 5 retries within `wait_timeout_ms`.
If the retry count is exhausted before the deadline, `get_or_load` raises `AgentCacheError(code="lease_invalid", status=409)`.
If the `wait_timeout_ms` budget expires, it raises `AgentCacheError(code="timeout", status=0)`.

```python
with CacheClient() as cache:
    result = cache.get_or_load(
        "tenant:acme",
        "summary:42",
        loader=lambda: ("# Summary", "text/markdown"),
        ttl_ms=60_000,
        content_type=None,  # optional override; defaults to None
        stale_ms=30_000,
        tags=["summary"],
        wait_timeout_ms=30_000,
    )
    if result.hit and result.entry is not None:
        print(result.loaded, result.entry.text)
```

For advanced callers only, `set(..., lease_id=...)` and `release_lease(lease_id)` expose manual lease plumbing.
Prefer `get_or_load` for normal use.

## Errors, local validation, and transport

`AgentCacheError` has `code` (`str`), `message` (`str`), and `status` (`int`).
`status` is the HTTP status code for HTTP error responses. `status` is `0` for all non-HTTP errors (never `None`).

Local argument errors raise `AgentCacheError(code="invalid_input", status=0)` before any network request.
They never raise bare `ValueError` for client arguments, and never leak serde messages.
Local checks include:

- `namespace` must be a non-empty `str`.
- Exactly one key form: `key` or `schema` plus `components`.
  `key` must be a `str` of 1..1024 UTF-8 bytes.
  `schema` requires `components` passed explicitly (`components=None` explicitly means JSON `null`).
- `ttl_ms` must be an `int` (not `bool`) and `>= 1`.
- `invalidate(namespace, tags)` rejects an empty `tags` list locally.
- `NaN` and `Infinity` values are rejected locally, never serialized as `null`.
- Constructor `timeout` is in seconds and must be `> 0`. It is a per-socket inactivity timeout, not a wall-clock deadline.

Client-side error codes also include `closed`, `connection_error` (network or socket timeout), `invalid_response` (bad HTTP framing or JSON), and `timeout` (`wait_timeout_ms` budget expired).
Server error envelopes become `AgentCacheError(code, message, status)`.

Each `CacheClient` instance holds one persistent `http.client.HTTPConnection` keep-alive socket guarded by a `threading.Lock`.
Sequential calls reuse the same TCP connection. Stale idle sockets reconnect once on a fresh connection.
Responses are size-capped and checked against `Content-Length` when present. Broken connections are closed on errors.
`close()` closes the connection and marks the client closed; context manager exit calls `close()`.

## Methods

| Method | Endpoint | Returns |
| --- | --- | --- |
| `get(namespace, key=None, *, schema=None, components=_UNSET, allow_stale=False)` | `POST /v1/get` | `GetResult` |
| `set(namespace, key=None, value=..., ttl_ms=..., *, schema=None, components=_UNSET, content_type=None, stale_ms=0, tags=None, subjects=None, provenance=None, persistence="auto", lease_id=None)` | `POST /v1/set` | `SetResult` |
| `delete(namespace, key=None, *, schema=None, components=_UNSET, expected_version=None)` | `POST /v1/delete` | `DeleteResult` |
| `invalidate(namespace, tags)` | `POST /v1/invalidate` | `InvalidateResult` |
| `erase(namespace, subjects=None, all=False)` | `POST /v1/erase` | `EraseResult` |
| `prune()` | `POST /v1/prune` | `PruneResult` |
| `stats()` | `GET /v1/stats` | `StatsResult` (dict subclass) |
| `get_or_load(namespace, key=None, loader=None, ttl_ms=None, *, schema=None, components=_UNSET, content_type=None, stale_ms=0, tags=None, subjects=None, provenance=None, persistence="auto", allow_stale=False, lease_ms=30000, wait_timeout_ms=30000)` | lease acquire + set | `GetResult` |
| `close()` | closes persistent connection (idempotent) | `None` |

## Tests

Unit tests use `unittest` and a stdlib HTTP/1.1 mock server. They need no Rust daemon:

```bash
cd clients/python && python -m unittest discover -s tests -v
```

Live-daemon tests run only when `AGENTCACHE_BIN` points to a built `agentcache` binary:

```powershell
cd clients/python
$env:AGENTCACHE_BIN = "D:\path\to\repo\target\release\agentcache.exe"
python -m unittest discover -s tests -v
```

```bash
cd clients/python
AGENTCACHE_BIN=/path/to/agentcache python -m unittest discover -s tests -v
```
