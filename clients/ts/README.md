# @agentcache/client

TypeScript client SDK for the AgentCache v0.1 local daemon.

- No runtime dependencies. The client uses global `fetch`, `Buffer`, `setTimeout`, and the Node.js modules `node:fs`, `node:os`, and `node:path`.
- ESM only. The package exports TypeScript types.
- Method options and result fields use camelCase, except `stats()`. `stats()` returns the daemon wire statistics with snake_case keys.
- Public TypeScript option interfaces expose camelCase names only. Untyped JavaScript callers can still pass snake_case option keys at runtime.
- Errors never contain the auth token. Occurrences of the token are replaced with `[redacted]` in error messages and stacks. The client never logs.
- The client connects to loopback HTTP only and never follows HTTP redirects.

## Requirements

- Node.js 20 or newer runs the compiled client (`dist/index.js`).
- Node.js 26 runs the test suite directly from TypeScript source.
- TypeScript 5.9 is the only development dependency.

## Build and install

`@agentcache/client` is not published to the npm registry. Build and install it from this repository or from a packed tarball.

1. Install the development dependency and build `dist/`.

   ```sh
   cd clients/ts
   npm install
   npm run build
   ```

2. Install the package into your own project. `npm install` links the built folder. `npm pack` builds a self-contained tarball and runs the build automatically through `prepack`.

   ```sh
   # In your consumer project:
   npm install /path/to/hybrid-cache-for-agents/clients/ts

   # Or pack a tarball and install that tarball:
   # (run `npm pack --pack-destination <dir>` inside clients/ts)
   npm install /path/to/agentcache-client-0.1.0.tgz
   ```

3. Set `"type": "module"` in your consumer `package.json` when you use `.js` ES modules. Use `import type` for type-only imports when `verbatimModuleSyntax` is enabled.

   ```ts
   import { CacheClient, AgentCacheError, withContentType } from "@agentcache/client";
   import type { GetResult, SetOptions, StatsResult } from "@agentcache/client";
   ```

## Quick start

The `@agentcache/client` package is a client library. It does not include or auto-start the `agentcache` daemon binary. Start the daemon with `agentcache serve` first.

```ts
import { CacheClient } from "@agentcache/client";

// Discovery: AGENTCACHE_URL, then <home>/daemon.json (home > AGENTCACHE_HOME > ~/.agentcache).
const client = new CacheClient({ home: "/path/to/agentcache-home" });

interface Greeting {
  message: string;
}

// Plain TypeScript interfaces are accepted. Values are validated at runtime.
const greeting: Greeting = { message: "hello" };
const saved = await client.set("tenant:acme", "greeting", greeting, {
  ttlMs: 60_000,
  tags: ["greeting"],
});
console.log(saved.persisted, saved.entry.version);

const result = await client.get("tenant:acme", { key: "greeting" });
if (result.state !== "miss") {
  console.log(result.state, result.entry.json<Greeting>().message);
}

client.close();
```

Use explicit connection options to skip discovery:

```ts
const client = new CacheClient({
  baseUrl: "http://127.0.0.1:43123",
  token: process.env.AGENTCACHE_TOKEN,
});
```

The constructor also accepts positional arguments: `new CacheClient(baseUrl, token, home)`.

### URL safety

Only loopback HTTP base URLs are accepted:

- `http://127.0.0.1[:port]`
- `http://localhost[:port]`
- `http://[::1][:port]`

`https:`, non-loopback hosts, userinfo (`user:pass@`), paths, queries, and fragments are rejected locally with `AgentCacheError` (`code: "invalid_input"`, `status: 0`) before any network request. This rule applies to explicit `baseUrl`, `AGENTCACHE_URL`, and URLs read from `daemon.json`.

The client passes `redirect: "manual"` to `fetch`. Redirect responses (3xx) are returned as `AgentCacheError` failures. Redirect targets are never requested, and credentials are never forwarded to another URL.

### Discovery and token precedence

Resolution runs lazily on the first request and is cached until a restart recovery or `close()`.

Precedence for URL and token:

1. Explicit `baseUrl` and `token` options (or positional arguments).
2. `AGENTCACHE_URL` and `AGENTCACHE_TOKEN` environment variables.
3. `<home>/daemon.json`, where home resolves as: option `home` -> `AGENTCACHE_HOME` -> `~/.agentcache`.

Token pairing rule:

- A token from `daemon.json` is used only when its `url` matches the resolved base URL (trailing slash ignored).
- When `baseUrl` or `AGENTCACHE_URL` is set without a token argument or `AGENTCACHE_TOKEN`, a missing or mismatched `daemon.json` token fails locally before any request is sent.
- That failure uses `code: "invalid_input"`, `status: 0`, and message `token is required when baseUrl is set explicitly (or set AGENTCACHE_TOKEN)`.
- The client never sends the admin token of one home's daemon to another URL.
- `AGENTCACHE_TOKEN` alone pairs with a home-discovered URL. Use this with config-mode daemons whose `daemon.json` omits `token`.

Restart recovery:

- Home-discovered clients re-read `daemon.json` once and retry the request once when a request fails with `connection_error`, or with `401 unauthorized` when the active token came from `daemon.json`.
- The retry runs only when the re-read URL or token changed. Reusing an existing `CacheClient` after a daemon restart works without calling `close()`.
- Explicit `baseUrl` (and `AGENTCACHE_URL`) clients never switch URLs or retry after failures.

Discovery errors use these codes:

- Missing discovery file or missing `url` field: `connection_error` (`status: 0`).
- Invalid JSON, non-object file, or non-string `token` field: `invalid_response` (`status: 0`).
- Non-loopback or non-HTTP URL, or missing paired token: `invalid_input` (`status: 0`).

## Keys

Pass a raw key string, a raw key object, or a canonical key object:

```ts
await client.get("ns", "raw-key");
await client.get("ns", { key: "raw-key" });
await client.get("ns", { schema: "prompt.v1", components: { q: "hi", n: 2 } });
```

Objects with both `key` and `schema`/`components` are rejected locally with `invalid_input`. Objects with neither form are rejected locally too. The string shorthand maps to `{ key }` on the wire. Non-finite numbers in `components` are rejected locally.

## Values and content types

`set` and `getOrLoad` loaders accept `unknown` values at the TypeScript boundary and validate them at runtime. Plain TypeScript `interface` declarations work without an index signature.

| Input | Wire encoding | Default content type |
| --- | --- | --- |
| `Uint8Array` (includes `Buffer`) | standard padded base64 | `application/octet-stream` |
| `string` | UTF-8 bytes | `text/plain; charset=utf-8` |
| JSON-serializable value (objects, interfaces, arrays, numbers, booleans, `null`) | compact JSON via `JSON.stringify` | `application/json` |
| `withContentType(value, contentType)` (branded) | encoded inner value | `contentType` |
| `[value, contentType]` MIME tuple (loader only) | encoded inner value | `contentType` |

Rules:

- Use `withContentType(value, contentType)` to attach an explicit content type to one value. The wrapper content type overrides `options.contentType`. `options.contentType` overrides the inferred default.
- Plain `{ value, contentType }` objects are ordinary JSON data. They are never unwrapped.
- `withContentType` marks its return value with a non-enumerable symbol. Object keys and `JSON.stringify` see only `{ value, contentType }`.
- A loader 2-element array is treated as `[value, contentType]` only when the second element matches a MIME `type/subtype` pattern. Other 2-element arrays such as `["a", "b"]` are JSON data.
- Local value validation rejects `NaN`, `Infinity`, `-Infinity` (at any depth), top-level `undefined`, functions, symbols, `BigInt`, and circular references. These fail with `AgentCacheError` (`code: "invalid_input"`, `status: 0`) before sending a request. Non-finite numbers are never silently converted to JSON `null`.
- Returned `entry.value` is base64-decoded strictly. Invalid base64 fails with `invalid_response`.

```ts
await client.set("ns", "csv", withContentType("a,b", "text/csv"), { ttlMs: 10_000 });
await client.set("ns", "obj", { value: 5, contentType: "text/csv" }, { ttlMs: 10_000 }); // stored as JSON
```

## Methods

All methods return promises except `close()`. Pass camelCase options. Public TypeScript types reject snake_case option keys and contradictory literals such as `{ ttlMs: 100, ttl_ms: 200 }`.

| Method | Request | Result |
| --- | --- | --- |
| `get(namespace, key, { allowStale? })` | `POST /v1/get` | `{ state: "fresh" \| "stale", entry } \| { state: "miss", entry: null }` |
| `set(namespace, key, value, { ttlMs, staleMs?, contentType?, tags?, subjects?, provenance?, persistence? })` | `POST /v1/set` | `{ stored, persisted, entry }` (`entry` is metadata) |
| `delete(namespace, key, { expectedVersion? })` | `POST /v1/delete` | `{ deleted }` |
| `invalidate(namespace, tags)` | `POST /v1/invalidate` | `{ generations }` |
| `erase(namespace, { all: true } \| { subjects: string[] })` | `POST /v1/erase` | `{ erasedEntries }` |
| `prune()` | `POST /v1/prune` | `{ erasedEntries }` |
| `stats()` | `GET /v1/stats` | `{ core, disk, server }` (wire snake_case fields) |
| `getOrLoad(namespace, key, loader, options)` | lease acquire, loader, set with `lease_id` | `{ state, entry, loaded }` |
| `close()` | none | `void`; later calls fail with code `closed` |

`ttlMs` is required for `set` and `getOrLoad` and must be an integer >= 1. `invalidate` rejects an empty `tags` array locally (`invalid_input`, `status: 0`). `erase` requires exactly one selector: `all: true` without `subjects`, or a non-empty `subjects` array without `all`.

### Advanced: manual leases

Most callers should use `getOrLoad` for cross-process single-flight. Two low-level lease controls remain for advanced callers:

- `set` accepts an optional `leaseId` option that maps to wire `lease_id`.
- `releaseLease(leaseId)` calls `POST /v1/lease/release` and returns `{ released: boolean }`.

### Entries

`get` and `getOrLoad` return `CacheEntry` objects. `set` returns `EntryMeta` without `value`.

```ts
const result = await client.get("ns", { key: "k" });
if (result.state !== "miss") {
  const entry = result.entry;
  entry.value;        // Uint8Array (owned copy, never a Buffer)
  entry.text();       // UTF-8 decode (replaces invalid sequences with U+FFFD)
  entry.json<MyType>(); // JSON.parse(entry.text()) (throws SyntaxError on invalid JSON)
  entry.contentType;  // "application/json"
  entry.sizeBytes;
  entry.createdAtMs;
  entry.freshUntilMs;
  entry.staleUntilMs; // number | null
  entry.version;
  entry.checksum;
  entry.tags;
  entry.subjects;
  entry.provenance;   // { source, producer, uri, retrievedAtMs, trust, sensitivity }
  entry.persisted;
}
```

### Statistics (`stats()`)

`stats()` is admin-only. It returns the daemon wire object directly. Field names are snake_case. No camelCase aliases are added.

```ts
const s = await client.stats();
s.core.gets;                // number (CoreStats has 25 wire keys)
s.core.fresh_hits;          // number
s.core.l1_hits;             // number
s.disk.engine;              // "sqlite" (DiskStats has 13 wire keys)
s.disk.sqlite_version;      // string
s.disk.encryption_enabled;  // boolean
s.disk.blob_files;          // number
s.server.requests;          // number (ServerStats has 9 wire keys)
s.server.leases_acquired;   // number
```

`CoreStats` keys: `gets`, `fresh_hits`, `stale_hits`, `misses`, `l1_hits`, `disk_loads`, `sets`, `persisted_sets`, `memory_only_sets`, `deletes`, `invalidates`, `tags_invalidated`, `subject_erasures`, `subjects_erased`, `namespace_erasures`, `entries_erased`, `prunes`, `l1_pruned`, `l1_evictions`, `l1_entries`, `l1_bytes`, `disk_errors`, `load_attempts`, `load_coalesced`, `load_errors`.

`DiskStats` keys: `engine`, `sqlite_version`, `entries`, `bytes`, `blob_files`, `blob_bytes`, `reads`, `writes`, `deletes`, `evictions`, `corruptions`, `quarantined`, `encryption_enabled`.

`ServerStats` keys: `requests`, `errors`, `unauthorized`, `forbidden`, `rate_limited`, `leases_acquired`, `lease_waits`, `lease_releases`, `active_leases`.

## getOrLoad

`getOrLoad` uses the daemon lease endpoints for cross-process single-flight:

1. The client calls `POST /v1/lease/acquire` with `namespace`, the key, `allow_stale`, and `lease_ms` (default 30000, maximum 300000).
2. On `hit`, the client returns `{ state, entry, loaded: false }` without calling the loader.
3. On `acquired`, the client checks `waitTimeoutMs` before running `loader`. It encodes the result and calls `POST /v1/set` with `lease_id`. The server releases the lease on success. The client returns `{ state: "fresh", entry, loaded: true }`.
4. If the loader throws, the client releases the lease and rethrows the original error.
5. If `set` returns a non-lease error, the client releases the lease and rethrows the error.
6. If `set` returns `lease_invalid`, the client sleeps a bounded backoff (`10, 25, 50, 100, 200` ms) and retries from step 1 within `waitTimeoutMs`. It performs at most 5 retries (6 loader runs total). If the 5-retry cap is exhausted before the deadline, it throws the final `lease_invalid` error (`status: 409`). If the deadline expires first, it throws `timeout`.
7. On `wait`, the client sleeps `retry_after_ms` (never past the deadline) and retries from step 1.
8. `waitTimeoutMs` bounds the whole operation, including acquire HTTP calls, waiting sleeps, and set HTTP calls. Each HTTP request inside `getOrLoad` uses a per-request timeout clamped to the remaining budget (minimum 1 ms). The loader is never started after the deadline has elapsed, and loader output is not committed after the deadline. An already-started loader function itself is not preempted.
9. When the deadline expires, the client throws `AgentCacheError` with code `timeout` and `status: 0`.

`contentType` in `getOrLoad` options sets the default content type for the loader result. Explicit `options.contentType` overrides a MIME tuple content type; `withContentType` is an explicit per-value wrapper.

```ts
import { CacheClient, withContentType } from "@agentcache/client";

const client = new CacheClient({ home: "/path/to/agentcache-home" });

interface Answer {
  answer: number;
}

async function answerQuestion(question: string): Promise<Answer> {
  const { entry, loaded } = await client.getOrLoad(
    "tenant:acme",
    { schema: "qa.v1", components: { question } },
    async (): Promise<Answer> => {
      // Slow model call; concurrent callers wait for this lease holder.
      return { answer: 42 };
    },
    {
      ttlMs: 300_000,
      staleMs: 60_000,
      tags: ["qa"],
      subjects: ["user:42"],
      provenance: { source: "model", producer: "qa-service", trust: "internal" },
      persistence: "auto",
      allowStale: false,
      leaseMs: 30_000,
      waitTimeoutMs: 30_000,
    },
  );
  console.log(loaded ? "computed" : "reused");
  return entry.json<Answer>();
}
```

Loader return forms:

```ts
await client.getOrLoad("ns", "bin", () => new Uint8Array([1, 2, 3]), { ttlMs: 10_000 });
await client.getOrLoad("ns", "text", () => "plain text", { ttlMs: 10_000 });
await client.getOrLoad("ns", "json", async () => ({ ok: true }), { ttlMs: 10_000 });
await client.getOrLoad("ns", "md", () => ["# Title", "text/markdown"], { ttlMs: 10_000 });
await client.getOrLoad("ns", "csv", () => withContentType("a,b", "text/csv"), { ttlMs: 10_000 });
```

## Errors

Failures throw `AgentCacheError` with `code`, `status`, `message`, and `stack`. All non-HTTP failures have `status: 0`.

- Server error envelopes keep the daemon `code` and HTTP `status`.
- The active bearer token is replaced with `[redacted]` in `message` and `stack`, even when a server echoes it.
- Non-envelope HTTP errors use a fallback code from the status. The client does not echo the raw response body.
- 3xx redirect responses use fallback code `invalid_response` when no error envelope is present.

| HTTP status | Fallback code |
| --- | --- |
| 300–399 (non-envelope) | `invalid_response` |
| 400, 422 | `invalid_input` |
| 401 | `unauthorized` |
| 403 | `forbidden` |
| 404 | `not_found` |
| 409 | `lease_invalid` |
| 413 | `too_large` |
| 429 | `rate_limited` |
| 500 | `internal` |
| 507 | `quota_exceeded` |
| other | `http_error` |

- Connection failures and default request timeouts use `connection_error` with `status: 0`.
- Malformed or missing response data (including corrupt base64) uses `invalid_response`.
- Local argument or value validation uses `invalid_input` with `status: 0`.
- Calls after `close()` use `closed` with `status: 0`.
- `getOrLoad` deadline expiry uses `timeout` with `status: 0`.
- Loader errors are rethrown unchanged.

```ts
try {
  await client.set("ns", { key: "k" }, "value", { ttlMs: 1_000_000_000 });
} catch (err) {
  if (err instanceof AgentCacheError) {
    console.error(err.code, err.status, err.message);
  }
}
```

## Wire mapping

Options use camelCase in TypeScript. The client translates them to snake_case wire fields.

| TypeScript field | Wire field |
| --- | --- |
| `contentType` | `content_type` |
| `sizeBytes` | `size_bytes` |
| `createdAtMs` | `created_at_ms` |
| `freshUntilMs` | `fresh_until_ms` |
| `staleUntilMs` | `stale_until_ms` |
| `retrievedAtMs` | `retrieved_at_ms` |
| `erasedEntries` | `erased_entries` |
| `ttlMs` / `staleMs` / `leaseMs` / `waitTimeoutMs` | `ttl_ms` / `stale_ms` / `lease_ms` / `wait_timeout_ms` |
| `expectedVersion` / `leaseId` / `allowStale` | `expected_version` / `lease_id` / `allow_stale` |

Exceptions: `stats()` returns `core`, `disk`, and `server` sections in snake_case exactly as the daemon sends them. Entry `provenance` returned on `CacheEntry` is converted to camelCase (`retrievedAtMs`), while `ProvenanceInput` is sent as wire `retrieved_at_ms`.

## Development

```sh
npm run typecheck   # tsc --noEmit on src/
npm run build       # scripts/build.mjs: clean dist/, then tsc -> dist/index.js and dist/index.d.ts
npm test            # node --test against src/index.ts (Node 26 native TypeScript)
npm run test:built  # build, then run the suites against dist/index.js
```

- Unit tests use `node:http` mock servers. They cover discovery, token pairing, env precedence, restart recovery, redirect rejection, token redaction, URL safety, request shapes, value encodings, wrappers, `stats()` wire shape, TypeScript compilation fixtures, and the `getOrLoad` lease loop.
- `test/live.test.mjs` starts the real daemon and stops it with `agentcache stop --home <tmp>`. It also verifies restart recovery on a reused client.
- The live tests are skipped unless `AGENTCACHE_BIN` is an absolute path to the `agentcache` executable.

```sh
AGENTCACHE_BIN=/path/to/agentcache npm test
AGENTCACHE_BIN=/path/to/agentcache npm run test:built
```

- The package has no runtime dependencies and no `@types/node` dependency. `src/node-builtins.d.ts` declares only the Node.js APIs used by `src/index.ts` during compilation of this package.
- Packaging ships `dist` only (`files: ["dist"]`, plus npm's automatic `package.json` and `README.md`). Source files, `src/node-builtins.d.ts`, and source maps are never published in the tarball.
- `sourceMap` and `declarationMap` are `false`. The `prepack` script runs the clean build before every `npm pack`, so tarballs always contain `dist/index.js` and `dist/index.d.ts`.
- The emitted `dist/index.d.ts` uses standard library types only and compiles under consumer `strict: true` and `skipLibCheck: false`, with or without `@types/node`.
- `tsconfig.json` enables `erasableSyntaxOnly`, so `src/index.ts` runs directly with Node.js native TypeScript type stripping.
