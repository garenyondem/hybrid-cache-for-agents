# Hybrid Agent Cache: Requirements and Integration Surfaces

**Date:** 2026-12-22. **Scope:** requirements research only. **Evidence rule:** cited statements are sourced facts; all URLs in References were accessed on 2026-12-22. Uncited design statements and items marked **Rec** are engineering recommendations.

## 1. Bottom line

- Agent caching is several problems, not one TTL map: provider prompt caches, app responses, tool results, retrieval, sessions, checkpoints, budgets, negatives, coalescing, and prefetch differ in keys, staleness, false-hit cost, and privacy.
- FusionCache and EasyCaching are strong **.NET generic caches**, not agent caches. FusionCache covers memory/distributed tiers, stampede protection, fail-safe, timeouts, tagging, and telemetry; EasyCaching covers provider breadth. Neither reviewed docs cover agent keying, tenant/PII policy, provenance, cost accounting, streaming, or MCP/Python/TypeScript surfaces. A new .NET-only cache would mostly duplicate them.
- **Rec:** build a Rust core with a local disk tier (patched vendored SQLite + content-addressed blobs), embedded Python/TypeScript SDKs, and a local daemon for shared-cache, multi-process, and MCP use. Ship exact/structured caching first; semantic caching is a later plugin. Target Windows and Linux first.

## 2. Baseline: FusionCache and EasyCaching

| Capability | FusionCache | EasyCaching | Consequence |
|---|---|---|---|
| Memory + distributed tiers | L1 memory plus optional L2 `IDistributedCache`, backplane, optional distributed locker for cross-node stampede protection [1][2][3] | Hybrid combines local/distributed caches and uses a bus to invalidate other apps' local values [8][9] | Generic tiering exists, but shared L2 needs an external store/bus |
| Local disk tier | Recipe using third-party `NeoSmart.Caching.Sqlite` `IDistributedCache`; not built in [5] | Separate `EasyCaching.Disk`, plus SQLite and LiteDB providers [8][10][11] | A first-class local hybrid tier is a differentiator |
| Resilience | Fail-safe (serve expired value on failure), soft/hard timeouts, eager refresh, stampede protection, auto-recovery [1][3] | Data-retriever `Get`, prefix operations, interceptors, serializers, response caching [8] | FusionCache is the resilience baseline; stale-on-error must be opt-in |
| Invalidation | Tags via client-assisted timestamp barriers; docs warn of incoherence without a backplane [4] | `RemoveByPrefix`; hybrid invalidation via bus [8][9] | Neither tag/prefix operation is automatically a correctness barrier |
| Observability / extensibility | Logging, events, OpenTelemetry; custom lockers, distributed cache, serializer [1][3][4] | Provider/serializer/interceptor/bus ecosystem; no cost/token accounting described [7][8] | Neither accounts for tokens or cost saved |
| Latest stable package | 2.10.0 [6] | 1.9.2; 1.9.4 prerelease builds [12] | EasyCaching is in slower alpha maintenance than FusionCache |

Both are .NET libraries; FusionCache says distributed stampede locking is for efficiency, not correctness [3]. Neither reviewed docs cover encryption at rest, data-subject deletion, provenance/trust, agent key schemas, streamed-response state, or MCP.

## 3. Caching workloads in agent systems

Contracts below are **Rec**; provider facts cited. IDs **W1–W12** are used below.

| Workload | Key shape | Value size | TTL / staleness tolerance | False-hit risk | Invalidation needs | Privacy |
|---|---|---|---|---|---|---|
| **W1 Provider prompt/KV cache** | Provider hash of rendered tools/system/messages + model/settings [21][24] | Opaque KV tensors held by provider | Anthropic 5 min/1 h; OpenAI 30 min/12 h minimum on GPT-5.6+; Gemini best-effort [21][24][27] | None under exact-prefix rules; identical requests ≠ identical outputs [24] | Prefix/settings changes or eviction; no manual clear [21][24] | High; provider-isolated; ZDR-compatible [21][24] |
| **W2 Exact prompt/response cache** | Tenant + namespace + provider + exact model/revision + params + rendered prompt + ordered tools + prompt-template version + attachment digests | KB–MB response | Seconds–hours; deterministic/low-temperature work only | Wrong answer or policy leak if one dimension is missing | Prompt/tool/model/version tags; write-through on data changes | Very high: prompts, attachments, outputs, PII |
| **W3 Tool/function result cache** | Tenant/auth scope + tool name + version/schema hash + canonical args + side-effect class + env/config version + upstream version | 100 B–10 MB+; JSON, text, images, resource links, structured content | Seconds–days by domain; short for volatile state | Critical for side-effecting tools; cross-user damage if auth is omitted | Tool version, entity tags, ACL changes, explicit invalidation | Medium–very high; often untrusted content |
| **W4 Retrieval/embedding cache** | Embedding: model/revision + preprocessing + content digest; retrieval: tenant + collection + index/embedding/ACL versions + query + top_k + filters | Vector: KB; chunks: 10 KB–MB | Embeddings long-lived; retrieval minutes or until index/ACL changes | Stale chunks; ACL leak; cross-model vector comparison | Content/index/ACL version tags | High: queries reveal intent; embeddings leak |
| **W5 Semantic response cache** | Tenant + embedding model/version + prompt/model/tool version + ANN partition; nearest neighbor above threshold | KB–MB response + vector | Minutes–hours; short | **High:** negation, entities, numbers, dates, units, scope | Hard: TTL, tags, re-embedding, threshold recalibration | Very high; cross-tenant ANN leaks data |
| **W6 Conversation/session memoization** | Tenant + agent + session/thread ID + state version + model/prompt version | KB–MB summary/context | Session lifetime + short grace; only if reconstructible | Stale summary vs authoritative state; repeated side effects on resume | User reset/edit/delete, memory/version changes | Very high |
| **W7 Agent checkpoint/state** | Tenant + agent + thread/run + checkpoint/superstep + schema version | KBs–100 MB graph state | Retention policy, days–indefinite; **durable, not TTL cache** | **Critical:** wrong checkpoint duplicates actions or corrupts state | Explicit pruning/rewind, schema migration | Very high: full execution state |
| **W8 Rate-limit/quota/budget** | Org + project/workspace + tenant + provider + model + window; budget adds agent/run + period | Counters/reservations; bytes–KB | Window reset + skew margin; hard budgets atomic, no TTL | Stale counters cause 429s or overspend; provider rules differ | Provider headers/429s [25], resets, limit/price version | Medium: usage/spend patterns |
| **W9 Streamed response** | W2 key + stream schema version; in-flight registry is separate | Ordered events + terminal status | Publish only at terminal success; discard incomplete | **Critical:** truncated output served as complete; broken tool-call JSON | Same as W2; never store incomplete output as final | Very high: tool args, thinking blocks, signatures |
| **W10 Negative caching** | Target key + negative-value type | Tombstone/error class; tiny | Seconds–minutes; authoritative not-found only | Stale “not found” after creation; existence leak | Creates/updates, tags | Medium |
| **W11 Request coalescing** | Exact key + auth scope, in-flight only | Waiter list/result channel | Loader duration + short dedupe window | Cross-tenant join; leader failure/cancellation affects waiters | Completion/error/timeout via lease/fencing | Must match tenant/auth exactly |
| **W12 Speculative/prefetch** | Predicted future W2/W3/W4 keys, tagged speculative | Same as target workload | Short prediction window; evict if unused | Wasted spend/quota; unauthorized fetch | Normal invalidation + cancel stale predictions | Reveals predicted user intent |

**Why W1 differs.** Prompt caching reuses internal KV state for a prefix; it never returns a cached answer [24]. Rules are provider-specific: Anthropic caches `tools` → `system` → `messages`, allows four breakpoints with 20-block lookback, charges 1.25×/2× base input for 5-minute/1-hour writes, and bills reads at 0.1× or less [21]. OpenAI requires an exact rendered prefix, uses a 1,024-token minimum for GPT-5.6+, and charges 1.25×/2.5× for 30/12-hour writes with 0.1×/0.05× reads [24]. Quotas differ: Anthropic's default input-TPM excludes cache reads [22]; OpenAI [24] and Gemini [27] count cached tokens toward TPM. **Rec:** do not emulate W1. Offer an opt-in usage/prefix adapter that reports provider `usage`, computes net cost, and preserves tool order [21][24].

**W9 facts.** OpenAI says streamed text is provisional until `response.completed`; handle `incomplete`, `failed`, and `error` [26]. Anthropic streams typed blocks ending in `message_stop`, with cumulative usage at `message_delta` and possible errors [23]. **Rec:** use a separate in-flight registry; publish only on terminal success; replay a completed event log.

## 4. Hard requirements and failure modes

### 4.1 Isolation, tenancy, and keys

- **Tenant first, auth-derived.** **Rec:** derive tenant/principal from the authenticated context, never from an unauthenticated request or model argument. Partition by tenant + namespace; return an indistinguishable miss for absent and unauthorized keys. MCP `private` data must not cross authorization contexts [15].
- **Versioned composite keys.** **Rec:** key = domain tag + schema version + tenant + namespace + all output-affecting dimensions (exact model/revision, provider, tool version, prompt-template version, policy/data version), encoded as an explicit tuple. Canonicalize JSON with RFC 8785 JCS: UTF-16 property sort, no whitespace, ECMAScript doubles, ordered arrays; reject NaN/Infinity, duplicate keys, and lone surrogates [34]. Use strings outside `±(2^53−1)` [34]. Hash binary inputs with digest + media type + length; deterministic CBOR is a separate schema, never mixed with JCS [35]. Compress long keys with a full 256-bit domain-separated digest; schema changes make old entries misses.
- **Keep order.** **Rec:** message, content-block, and tool arrays keep order; only unordered maps are sorted. Provider prefixes depend on rendered order [21][24].

### 4.2 Coalescing, freshness, and failure policy

- **Get-or-load is primary.** **Rec:** default to in-process single-flight. In the daemon, use bounded leases: one client becomes loader-owner, others wait or bypass at deadline; loaders run in the application, not the daemon. Detach completion from leader cancellation, fan out classified errors, and use fencing tokens against stale commits. Distributed locking is efficiency, not correctness [3].
- **Two deadlines per entry.** **Rec:** store `fresh_until` and `stale_until`; serve stale only when `allow_stale` or stale-if-error is enabled, always returning age and stale status. Mirror RFC 5861's stale-while-revalidate/stale-if-error controls [37]. Defaults: no stale for W2, W3, W7, W8, W10; SWR suits W4 and low-risk W3 metadata.
- **Fail-open for reads; fail-closed for safety.** **Rec:** cache/disk failure becomes miss/bypass behind a circuit breaker. Fail closed for hard budgets, side-effect suppression, security/PII policy, and authoritative quotas. Fail-safe stale serving is bounded and never used where staleness is correctness-critical.
- **Timeouts.** **Rec:** a lookup gets a slice of the caller deadline; disk never blocks memory hits. Soft loader timeout serves stale or continues in background; hard timeout returns a classified error. No unbounded retries.

### 4.3 Persistence, tiering, and capacity

- **SQLite rules.** WAL gives atomic commit and concurrent readers with one writer, needs shared memory on one host, and fails on network filesystems; `-wal`/`-shm` are part of state [38]. `NORMAL` stays consistent but can lose recent WAL commits on power loss; `FULL` adds durability [39]. The WAL-reset corruption bug existed through 3.51.2, fixed in 3.51.3 [38]; pin a patched version. `secure_delete` is normally off [39], and multiple SQLite copies in one process using one file can corrupt it [40]. **Rec:** vendor a patched SQLite; keep metadata/small values in SQLite; store large values as content-addressed blobs (temp → fsync → atomic rename → metadata commit), with checksums, orphan GC, and WAL checkpointing. On corruption, quarantine and start empty.
- **Embedded vs shared.** **Rec:** embedded SDKs own a private memory + disk cache with an exclusive path lock; one local daemon owns shared disk. This avoids incoherent per-process L1 caches and multi-writer addon contention.
- **Tiering and capacity.** **Rec:** memory L1, disk L2, remote later. Admit small hot values to memory, keep large blobs disk-first with descriptors in memory, promote on read, and write behind via a bounded queue. Enforce max entry size, tenant/namespace quotas, and a global cap; account key + value + envelope + index overhead and disk amplification. Evict expired first, then sharded LRU/segmented policy; keep maintenance off the hot path.

### 4.4 Security, privacy, and integrity

- **Encryption at rest.** **Rec:** AEAD-encrypt persisted values (XChaCha20-Poly1305 or AES-256-GCM [41]) under per-tenant data keys wrapped by a master key from an OS keystore, KMS, or secret manager. Bind tenant, namespace, key hash, schema/key version, and expiry as associated data; use unique nonces and key rotation. Without a key, restricted namespaces refuse to persist.
- **PII and deletion.** **Rec:** each entry carries a class (`public|internal|confidential|restricted`), TTL cap, persistence flag, and optional data-subject tags. Restricted entries default to memory-only. Support deletion by key, tag, tenant, and data subject; logical delete is followed by physical scrub, blob removal, WAL checkpoint, and backup expiry. GDPR Art. 17 requires erasure without undue delay [44]; sensitive disclosure is an explicit LLM risk [43]. TTL is not deletion.
- **Poisoning and provenance.** Cached tool/retrieval/web content can carry indirect prompt injection [42], and shared caches amplify poisoned entries [36]. **Rec:** store provenance per entry: source/tool/URI, producer, fetch time, digest, trust (`trusted|internal|external|untrusted`), sensitivity, taint tags. Return it on reads; never let cached content become system/developer instructions; policy may reject untrusted writes to shared namespaces or shorten TTL. Authorize writes by namespace, check ACLs on reads, deserialize data-only formats with size/depth limits, and use uniform miss/denial responses so timing does not reveal secrets [36].
- **Telemetry hygiene.** **Rec:** never log keys, values, prompts, or raw identifiers by default; use keyed hashes or opaque namespace IDs.

### 4.5 Invalidation, coherence, observability, and budgets

- **Versions for correctness, tags for convenience.** **Rec:** put versions in keys (`prompt:v12`, `tool:search:v3`, `doc:42:etag`). Tag invalidation needs a generation barrier checked on reads/writes so in-flight loaders cannot repopulate stale data after invalidation returns. FusionCache tags use lazily checked timestamps and recommend a backplane [4]; cross-process coherence needs the daemon or a file-backed generation log, not SQLite on a network share [38].
- **Observability.** **Rec:** per namespace, track hit/miss/stale/evicted/coalesced, loader/origin calls, p50/p95/p99 latency by tier, bytes/entries, rejections, recovery/corruption, and WAL size; export through optional OpenTelemetry. Report **net** cost saved: origin cost avoided minus storage/compute for W2; for W1 use provider usage and prices, because low reuse loses money at 1.25×–2.5× write rates [21][24].
- **Budgets are a ledger.** **Rec:** hard budgets need atomic reserve/settle counters and fail-closed decisions; otherwise expose pre/post-call hooks and do not claim enforcement. Quota adapters follow provider rules: Anthropic cache-aware ITPM; OpenAI/Gemini cached tokens count toward TPM [22][24][27].

## 5. How agents and applications consume the cache

**Ecosystem facts.** GitHub Octoverse 2025 reports TypeScript became the most-used language in August 2025, while Python remains dominant for AI/data workloads [32]. OpenAI's Agents SDK ships in Python and TypeScript [33]; MCP Tier 1 SDKs include TypeScript, Python, C#, Go, Rust, Ruby, and Swift [19]. **Rec:** Python and TypeScript are the non-negotiable embedded SDKs; other languages start with daemon/HTTP or C ABI.

| Surface | Latency / deployment | Security | Agent usability | Verdict |
|---|---|---|---|---|
| Embedded Python SDK (PyO3/maturin) | In-process; native wheel per OS/arch/Python; release GIL [49] | Same-process crash risk; catch FFI panics; private disk | Python agents, LlamaIndex, wrappers | **Must-have** |
| Embedded TS/Node SDK (napi-rs) | In-process; prebuilt npm binaries; async disk tasks [50] | Same-process risk | Node/TS agents and middleware | **Must-have** |
| Rust crate / C ABI / Go / .NET | Rust native crate; C ABI for others; or daemon | ABI ownership; panic containment | Rust agents; others via daemon first | Rust **must**; C ABI **should** |
| Local daemon + IPC | Owns shared L1/disk; UDS/named pipe; one hop; JSON + blob frames | User ACL; loopback token; fail-open clients | Multi-process, cross-language, policy | **Must-have** |
| CLI | `doctor`, `repair`, `stats`, `warm`, `bench`, `export` | Local user; confirm destructive ops | Operations, not model tools | **Should-have** |
| MCP server | Stateless `2026-07-28`; stdio or Streamable HTTP [13][14][20] | OAuth 2.1 HTTP; authz, validation, rate limits [16][18] | Explicit agent access; costly for every call | **Must-have, limited** |
| Framework middleware | LlamaIndex, LangGraph facade, Semantic Kernel filters [28][29][31] | Never replaces durable state; exact only by default | Highest in-app leverage | **Should-have** |
| OpenAI-compatible proxy | Zero-code `base_url`; parse Responses/Chat, tools, streams, auth | Provider credentials; tenant leaks; API drift | Attractive, risky default | **Later**, opt-in |
| Plugin hooks | Storage/blob, key/AEAD, metrics, embedding, policy | Host privileges unless out-of-process | Keeps core small | **Should-have** |

LlamaIndex `IngestionCache` hashes node + transformation pairs and supports local/remote stores [29]. LangGraph checkpointers store thread snapshots; stores hold cross-thread data; in-memory savers lose state on restart and checkpoints grow unboundedly [28]. Letta persists messages, memories, and editable/shared blocks in a database [30]. **Rec:** cache in front of these, never replace durable state.

## 6. Language and runtime evaluation

| Runtime | Performance / memory control | Concurrency | Disk safety, packaging, Windows/Linux | Cross-language use and dependencies | Ecosystem fit | Verdict |
|---|---|---|---|---|---|---|
| **Python** | Slow hot path; GC/object overhead; best as thin binding | Default GIL; free-threaded builds add 1–8% single-thread overhead; extensions may re-enable GIL [45] | `sqlite3`/file I/O exist, but Rust gives safer multi-process/native packaging | Python-only core; PyO3 shows the reverse is mature [49] | Dominant for AI/agents [32][33] | **SDK/middleware only** |
| **TypeScript / Node (Bun optional)** | JIT/GC; strong I/O; CPU work needs workers; imprecise heap limits | Single JS thread + `worker_threads`; `SharedArrayBuffer` sharing [46] | Native addons; Bun builds single-file executables [52]; JS core lacks native storage control | Needs native addons for performance via N-API | #1 GitHub language; TS agent SDKs [32][33] | **SDK, CLI, proxy only** |
| **Rust** | Native speed; no tracing GC; explicit layout/accounting | Ownership/type system catches many concurrency bugs at compile time [47]; contain FFI panics | Static daemon, C ABI, wheels/addons; first-class Windows/Linux; audited SQLite/AEAD crates | PyO3 [49], napi-rs [50], C ABI, MCP SDK Tier 1 [19] | Smaller agent-app share; strong infrastructure use | **Core** |
| **Go** | Fast; GC CPU/memory tradeoff; `GOMEMLIMIT` soft limit [48] | Goroutines/channels fit a daemon well | Static binaries; SQLite needs cgo or large pure-Go driver; sidecar for Python/TS | Daemon-first; cgo FFI workable but less natural | Good infrastructure fit; MCP Tier 1 [19] | **Runner-up if daemon-only** |
| **C# / .NET** | Strong async; Native AOT faster startup/smaller footprint on Windows/Linux x64/Arm64, with trimming limits [51] | Mature async/threading/channels | NuGet, Native AOT; native lib for Python/TS less common | FusionCache/EasyCaching exist [1][7]; MCP Tier 1 [19] | Strong enterprise/Semantic Kernel; weak in Python/TS stacks | **Only if .NET-first** |

**Recommendation.**

- **Rust core, minimal dependencies.** Core crate uses `std` for the engine: key builder, envelope, sharded L1, TTL wheel, single-flight, tag generations, quotas, eviction, metrics hooks. Put SQLite, an AEAD crate, and a hash/JCS crate behind features; keep async runtimes, HTTP servers, and MCP out of core.
- **Architecture:**

```text
agent-cache-core (Rust)    keys, envelope, L1, single-flight, policy, tags, metrics
  +-- agent-cache-disk     SQLite >= 3.51.3 WAL + content-addressed blobs + optional AEAD
  +-- agent-cache-py       PyO3/maturin; release GIL around core calls
  +-- agent-cache-node     napi-rs addon; async tasks for disk I/O
  +-- agent-cache-ffi      C ABI for Go/.NET/others
  +-- agent-cache-daemon   UDS/named-pipe JSON + blob frames; leases; owns shared disk
  |     +-- agent-cache-mcp  official Rust MCP SDK; stateless 2026-07-28
  +-- agent-cache          CLI (doctor, repair, stats, bench)
```

- **Modes:** embedded = private single-process cache; daemon = shared cache with coherent L1/disk; future remote tier = explicit multi-node. Never let two independent embedded cores write the same disk path.
- **Release matrix:** Windows x64 and Linux x64 (glibc) first; current Python stables and Node LTS lines via N-API. If only a daemon is built, Go is a credible simpler alternative.

## 7. Semantic caching

Semantic caching embeds a normalized query, searches a vector index inside a tenant/policy partition, and returns a stored answer above a similarity threshold; a miss generates and stores the answer with its embedding. Semantic Kernel's sample uses filters plus a vector store to return the top match [31]; LlamaIndex's ingestion cache hashes node + transformation pairs [29]. **Rec: exclude semantic response caching from the MVP.**

- **Version everything:** embedding model ID/revision, dimensions, preprocessing, prompt/model/tool versions, index schema, and threshold policy. Never mix vectors across model versions.
- **Calibrate thresholds:** there is no safe global default. Use labeled pairs per use case, pick a threshold for a precision target, and monitor sampled false-hit rates. Negation, entities, numbers, dates, units, qualifiers, personalization, and volatile facts cause false hits; top-1 lookup without a threshold is a demo [31].
- **Invalidation is approximate:** use TTL + tags and rebuild when the embedding model or preprocessing changes.
- **Security:** partition ANN by tenant and ACL. Cross-tenant search leaks data, and embeddings may retain sensitive information; OWASP lists vector/embedding weaknesses [42][43]. Deletion must remove vector and answer.
- **Why a plugin:** it needs an embedding provider, model calls, a vector index, rebuild jobs, evaluation data, and heavier dependencies. Expose embedder/vector-index hooks now; ship a reference plugin after exact caching, provenance, deletion, and benchmarks stabilize.

## 8. Benchmark and verification plan

Run on Windows 11/NTFS and Linux ext4 (plus one overlayfs container run), with fixed CPU/RAM, separate disks where possible, warmup, and multiple trials with confidence intervals.

- **Workloads:** microbenchmarks at 64 B, 1 KB, 16 KB, 256 KB, 4 MB, 16 MB with 1/8/64/256 concurrent tasks; Zipf θ = 0.8/1.0/1.2 over 100 K keys; agent-shaped traces (W2 responses 2–80 KB, W3 JSON 100 B–1 MB, 5% 5–20 MB blobs, W4 chunks, mixed TTLs, 20% stale reads); 1,000-caller stampede in-process, across 8 processes via daemon, and with leader failure; completed/interrupted/failed/slow streams; kill/power-loss failpoints at each write phase; byte flips/truncation in DB, WAL, and blobs; randomized cross-tenant/ACL/tag-race/deletion/encryption-rotation tests; MCP scope and size abuse.
- **Metrics:** p50/p95/p99/p99.9 latency by tier/size/workload; throughput; fresh/stale/miss hit ratio; coalescing ratio and origin calls avoided; RSS and per-entry overhead; disk footprint, WAL bytes/write, blob amplification, GC cost; startup/recovery time; corruption detection and bypass rate; CPU; net cost saved (tokens/dollars); semantic false-hit/abstention rate (plugin). Use open-loop load to avoid coordinated omission.
- **Correctness invariants:** no hit after `stale_until`, and stale hits always flagged; tenant A never receives tenant B data; at most one loader per key/scope; acknowledged durable writes survive crash and unacknowledged writes are never partially visible; corrupt entries become misses; tag invalidation is a barrier against in-flight loaders; partial streams are never published as complete; size accounting is a conservative upper bound and caps are never exceeded; hard budget spend never exceeds cap; canonical keys match across Python, Node, and Rust, including RFC 8785 vectors.
- **Methods:** property/model-based tests, deterministic failpoints, decoder fuzzing, Miri/loom-style concurrency checks where available, and Python/Node addon integration tests.

## 9. Prioritized capabilities and anti-goals

**Must-have — first usable release**

- Versioned composite keys, JCS canonicalization, binary digest keys, explicit null/negative values (W2–W4, W6, W10).
- L1 memory + local disk tier with atomic persistence, checksums, crash recovery, corruption-as-miss, quotas/eviction, bounded background writes (all).
- Fresh/stale deadlines, opt-in SWR/stale-if-error, per-entry fail-safe policy, lookup/load timeouts (W2–W5, W9, W10).
- Get-or-load single-flight in-process plus daemon lease coalescing across processes (W2–W6, W11).
- Auth-derived tenant isolation, tag-generation invalidation barriers, PII classes, deletion by key/tag/tenant/subject, optional AEAD at rest with key-provider interface (W2–W7, W10).
- Provenance/trust/sensitivity envelope and safe read/write policy (W2–W5, W9, W10).
- Embedded Python and TypeScript SDKs, local daemon + IPC, CLI, structured metrics (all).
- Limited MCP server (tools/resources below) over stdio and local HTTP (agent use).
- Benchmark and correctness suite from Section 8.

**Should-have**

- Provider prompt-cache telemetry and net-cost adapter for OpenAI/Anthropic (W1, W2).
- Framework adapters for LlamaIndex, LangGraph (cache facade only), and Semantic Kernel; OpenAI-compatible exact proxy only if tool/stream/tenant rules hold (W2–W4).
- Budget reserve/settle ledger with fail-closed hard caps and provider quota adapters (W8).
- OTel exporter, encryption-key rotation, audit events, tag dependency helpers, admin quotas, daemon hardening, bounded batch get/set MCP tools, Streamable HTTP with OAuth 2.1 (W3, W4, W8).

**Later**

- Semantic response cache as an opt-in plugin with calibration tooling (W5).
- Remote multi-node tier, backplane, distributed locks/fencing, team-shared caches (W2–W4).
- Speculative prefetch constrained by ACL, budget, and queue limits (W12).
- Compression tuning, W-TinyLFU, Go/.NET native SDKs, WASM target.

**Exclude**

- Storing or emulating provider KV tensors/prompt caches (W1).
- Using the cache as system of record for checkpoints, conversation history, budgets, or memory (W6–W8).
- Semantic caching on by default; cross-tenant ANN; approximate hits without calibrated thresholds (W5).
- Automatic caching of non-idempotent tool calls or all LLM responses (W2, W3).
- Home-grown crash-safe storage engine, custom cryptography, consensus, or multi-writer network-filesystem storage.
- Raw-entry MCP resources, model-triggered clear-all/namespace deletion, or arbitrary code execution in daemon/MCP.
- Optimizing hit rate ahead of correctness, isolation, deletion, or bounded resource use.

## 10. Suggested MCP tool surface

**Protocol baseline (facts).** MCP `2026-07-28` is stateless: each request carries version/capabilities in `_meta`, `server/discover` is mandatory, and cross-call state uses explicit handles as tool arguments [13][14]. Servers expose tools, resources, and prompts [13][20]. `tools/list`, `resources/list`, `resources/read`, `resources/templates/list`, `prompts/list`, and `server/discover` return `ttlMs` and `cacheScope` (`public|private`); `private` data must not cross authorization contexts [15]. Tools are model-controlled and must validate inputs, enforce access control, rate-limit, and sanitize outputs; annotations are untrusted unless the server is trusted [16]. Streamable HTTP authorization uses OAuth 2.1 with audience-bound tokens; stdio uses environment credentials [18].

**Recommended tools (MVP).** Outputs include `structuredContent` plus a serialized JSON text block [16]. Tenant/principal comes from the authenticated request, never tool input.

| Tool | Inputs | Outputs |
|---|---|---|
| `cache_get` | `namespace`, `key`, `allow_stale` (default false) | `{hit: "fresh"\|"stale"\|"miss", value?, content_type, encoding, metadata: {schema_version, size_bytes, age_ms, fresh_until, stale_until, version, digest, provenance, sensitivity, tags?}}` |
| `cache_set` | `namespace`, `key`, `value`, `encoding` (`json|utf8|base64`), `ttl_ms`, `stale_ms?`, `tags?`, `provenance?`, `trust?`, `sensitivity?` | `{stored: true, metadata: {version, digest, size_bytes, fresh_until, stale_until}}`; policy clamps or rejects |
| `cache_delete` | `namespace`, `key`, `expected_version?` | `{deleted: boolean, version?}` |
| `cache_invalidate` | `namespace`, `tags` (bounded, no wildcards) | `{invalidated: boolean, barrier_version}`; requires delete/admin scope |
| `cache_stats` | `namespace?` (caller-scoped unless admin) | `{entries, bytes, hits, misses, stale_hits, coalesced, evictions, recovery_events, cost_saved?}`; no keys/values |

Batch `cache_get_many`/`cache_set_many` are **should-have**, capped at a small batch size. List/scan, clear-all, namespace deletion, backup/restore, and key enumeration stay in CLI/admin channels, not model tools.

**Resources.** `agentcache://policies/{namespace}` returns effective TTL/size/trust/persistence policy (`private`, `ttlMs: 60000`). `agentcache://stats/{namespace}` returns a read-only stats snapshot (`private`, `ttlMs: 5000`). Do not expose raw entries as resources: hosts may auto-inject resources into model context [17].

**Security constraints.**

- Derive tenant, caller identity, and scopes from the validated transport credential. Use separate read, write, delete, and admin scopes; get/set are never admin operations.
- Treat `cache_get` values as untrusted tool data: preserve provenance/trust, never wrap them as instructions or trusted memory, and apply normal tool-result safeguards [16][42].
- Clamp TTL, size, tags, and persistence to namespace policy; restrict untrusted writers to private or memory-only entries; enforce per-caller rate/byte quotas. Use uniform miss/denied responses, bounded errors, and no keys, values, or prompts in logs/stats.
- HTTP uses OAuth 2.1, protected-resource metadata, per-request bearer validation, and `cacheScope: "private"` for tenant reads/resources [15][18]. Stdio is local-user only, logs to stderr, and never listens on the network.
- Keep `tools/list` deterministic; use `cacheScope: "public"` only when the tool set is identical for all callers, otherwise scope to presented authorization [15][16].

## References

1. https://github.com/ZiggyCreatures/FusionCache
2. https://github.com/ZiggyCreatures/FusionCache/blob/main/docs/CacheLevels.md
3. https://github.com/ZiggyCreatures/FusionCache/blob/main/docs/CacheStampede.md
4. https://github.com/ZiggyCreatures/FusionCache/blob/main/docs/Tagging.md
5. https://github.com/ZiggyCreatures/FusionCache/blob/main/docs/DiskCache.md
6. https://www.nuget.org/packages/ZiggyCreatures.FusionCache
7. https://github.com/dotnetcore/EasyCaching
8. https://github.com/dotnetcore/EasyCaching/blob/dev/docs/Features.md
9. https://github.com/dotnetcore/EasyCaching/blob/dev/docs/Hybrid.md
10. https://github.com/dotnetcore/EasyCaching/blob/dev/docs/Disk.md
11. https://github.com/dotnetcore/EasyCaching/blob/dev/docs/SQLite.md
12. https://www.nuget.org/packages/EasyCaching.Core
13. https://modelcontextprotocol.io/specification/2026-07-28
14. https://modelcontextprotocol.io/specification/2026-07-28/changelog
15. https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/caching
16. https://modelcontextprotocol.io/specification/2026-07-28/server/tools
17. https://modelcontextprotocol.io/specification/2026-07-28/server/resources
18. https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization
19. https://modelcontextprotocol.io/docs/sdk
20. https://modelcontextprotocol.io/docs/learn/architecture
21. https://platform.claude.com/docs/en/build-with-claude/prompt-caching
22. https://platform.claude.com/docs/en/api/rate-limits
23. https://platform.claude.com/docs/en/build-with-claude/streaming
24. https://developers.openai.com/api/docs/guides/prompt-caching
25. https://developers.openai.com/api/docs/guides/rate-limits
26. https://developers.openai.com/api/docs/guides/streaming-responses
27. https://ai.google.dev/gemini-api/docs/caching
28. https://docs.langchain.com/oss/python/langgraph/persistence
29. https://developers.llamaindex.ai/python/framework/module_guides/loading/ingestion_pipeline/
30. https://docs.letta.com/guides/core-concepts/stateful-agents
31. https://github.com/microsoft/semantic-kernel/blob/main/dotnet/samples/Concepts/Caching/SemanticCachingWithFilters.cs
32. https://github.blog/news-insights/octoverse/octoverse-a-new-developer-joins-github-every-second-as-ai-leads-typescript-to-1/
33. https://developers.openai.com/api/docs/guides/agents/sdk
34. https://www.rfc-editor.org/rfc/rfc8785.html
35. https://www.rfc-editor.org/rfc/rfc8949.html
36. https://www.rfc-editor.org/rfc/rfc9111.html
37. https://www.rfc-editor.org/rfc/rfc5861.html
38. https://sqlite.org/wal.html
39. https://sqlite.org/pragma.html
40. https://sqlite.org/howtocorrupt.html
41. https://www.rfc-editor.org/rfc/rfc8439.html
42. https://genai.owasp.org/llmrisk/llm01-prompt-injection/
43. https://genai.owasp.org/llmrisk/llm022025-sensitive-information-disclosure/
44. https://eur-lex.europa.eu/eli/reg/2016/679/oj
45. https://docs.python.org/3/howto/free-threading-python.html
46. https://nodejs.org/api/worker_threads.html
47. https://doc.rust-lang.org/book/ch16-00-concurrency.html
48. https://go.dev/doc/gc-guide
49. https://pyo3.rs/main/
50. https://github.com/napi-rs/napi-rs
51. https://learn.microsoft.com/en-us/dotnet/core/deploying/native-aot/
52. https://bun.com/docs/compiler/executables
