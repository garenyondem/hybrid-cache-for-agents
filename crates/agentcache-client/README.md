# agentcache-client

Blocking localhost HTTP client for the AgentCache v0.1 daemon. The CLI, MCP
server, and tests use this crate. It uses `std::net::TcpStream` and has no
async runtime or TLS dependency.

## Public API

- `ClientConfig { base_url, token, timeout }`
  - `ClientConfig::new(base_url, token)` uses `DEFAULT_TIMEOUT` (30 seconds).
  - `with_timeout(duration)` sets the connect, write, and read timeout.
  - `validate()` checks the URL, timeout, and token without connecting.
  - The `Debug` output redacts the token.
- `CacheClient`
  - `CacheClient::new(config) -> Result<Self, ClientError>`
  - `CacheClient::discover(home, base_url, token) -> Result<Self, ClientError>`
  - `base_url()`, `timeout()`
  - `health() -> Result<HealthResponse, ClientError>` (no auth)
  - `get(&GetRequestWire) -> Result<GetResponse, ClientError>`
  - `set(&SetRequestWire) -> Result<SetResponse, ClientError>`
  - `delete(&DeleteRequestWire) -> Result<DeleteResponse, ClientError>`
  - `invalidate(&InvalidateRequestWire) -> Result<InvalidateResponse, ClientError>`
  - `erase(&EraseRequestWire) -> Result<EraseResponse, ClientError>`
  - `prune() -> Result<PruneResponse, ClientError>`
  - `stats() -> Result<StatsResponse, ClientError>`
  - `lease_acquire(&LeaseAcquireRequest) -> Result<LeaseAcquireResponse, ClientError>`
  - `lease_release(&LeaseReleaseRequest) -> Result<LeaseReleaseResponse, ClientError>`
  - `shutdown() -> Result<ShutdownResponse, ClientError>`
- `ClientError { code, message, status }`
  - Implements `Display` and `std::error::Error`.
  - Client codes: `connection_error`, `invalid_response`, `invalid_input`.
  - Server errors keep the daemon wire code and HTTP status.
  - Constants: `ClientError::CONNECTION_ERROR`, `INVALID_RESPONSE`,
    `INVALID_INPUT`.

The crate re-exports the protocol DTOs used in these signatures. It also
re-exports the `agentcache_protocol` module.

## Discovery precedence and token pairing

`CacheClient::discover(home, base_url, token)` resolves the base URL from:

1. The explicit `base_url` argument.
2. `AGENTCACHE_URL`.
3. `<home>/daemon.json`.

The token comes from `token`, then `AGENTCACHE_TOKEN`, then `<home>/daemon.json`.
A token from `<home>/daemon.json` is used only when its `url` matches the
resolved base URL (trailing slash ignored). If `base_url` or `AGENTCACHE_URL`
is set without an explicit/env token and `<home>/daemon.json` is missing or has
a different URL, `discover` returns `invalid_input` locally before sending any
request — a token from home A is never sent to an unrelated URL B.

The home directory is the explicit `home` argument, then `AGENTCACHE_HOME`,
then the default home from `agentcache_protocol::default_home`. A missing
discovery file returns `connection_error` when the URL itself is needed from
`daemon.json`. A corrupt discovery file in home mode returns `invalid_response`.

## Loopback URL validation

`CacheClient::new` accepts only these forms:

- `http://127.0.0.1[:PORT]`
- `http://localhost[:PORT]`
- `http://[::1][:PORT]`

The port defaults to 80 when omitted. The client rejects TLS, remote hosts,
userinfo, paths, queries, and fragments. Validation runs before any network
call, so the token cannot leak to a remote host.

## HTTP behavior

1. Calls reuse one idle loopback TCP connection per client instance. When a
   reused connection is stale (the server closed it while idle), the client
   reconnects once and retries once if it failed before any response bytes.
2. `POST` requests send `Content-Type: application/json` and `Content-Length`.
3. Authenticated calls send `Authorization: Bearer <token>`.
4. Every request sends `Accept: application/json` and `Connection: keep-alive`.
   The connection is closed when the server replies with `Connection: close`
   or HTTP/1.0 without `keep-alive`, or after any transport error.
5. Interim `1xx` responses (such as `100 Continue`, except `101`) are skipped
   until the final response header block arrives.
6. The client reads the full response by `Content-Length`, chunked encoding, or
   connection close. Responses over 64 MiB return `invalid_response`.
7. Timeouts, refused connections, and closed connections return
   `connection_error`.
8. The token never appears in error messages. Server messages that contain the
   token are redacted.

The client validates erase selectors, lease durations, non-empty lease IDs, and
lease response shapes before returning. Invalid input fails with `invalid_input`
without sending a request.

## Usage

```rust
use agentcache_client::{CacheClient, GetRequestWire, KeySpec, SetRequestWire};

fn main() -> Result<(), agentcache_client::ClientError> {
    let client = CacheClient::discover(None, None, None)?;

    let set = SetRequestWire::new("app", KeySpec::raw("greeting"), b"hello", 60_000)
        .with_content_type("text/plain");
    let stored = client.set(&set)?;
    assert!(stored.stored);

    let response = client.get(&GetRequestWire::new("app", KeySpec::raw("greeting")))?;
    if let Some(entry) = response.entry {
        let value = entry.decode_value().map_err(|error| {
            agentcache_client::ClientError::invalid_response(error.message().to_string())
        })?;
        assert_eq!(value, b"hello");
    }
    Ok(())
}
```

For an explicit loopback daemon URL:

```rust
use std::time::Duration;
use agentcache_client::{CacheClient, ClientConfig};

let client = CacheClient::new(
    ClientConfig::new("http://127.0.0.1:41234", "token").with_timeout(Duration::from_secs(5)),
)?;
let health = client.health()?;
assert_eq!(health.status, "ok");
```
