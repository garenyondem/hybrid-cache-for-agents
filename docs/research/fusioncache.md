# FusionCache — Technical Due-Diligence Report

> **Scope.** Primary-source analysis of the FusionCache repository (`https://github.com/ZiggyCreatures/FusionCache`) at the commit and tag recorded below. No product code was modified. No code was compiled or executed; every statement is from static reading of source, tests, project files, docs and git metadata. Vendor claims that were not independently verified are labelled **[vendor claim]**.
>
> **Citation convention.** All paths such as `src/...`, `tests/...`, `docs/...`, `README.md` are relative to the **FusionCache repository root** (cloned at `C:\Users\garen\AppData\Local\Temp\opencode\fusioncache-src`), not to this report's folder. Line numbers refer to that checkout at HEAD `413ffa0`.
>
> **Verified fact vs inference.** Statements are facts when backed by a cited path/symbol. Anything marked *Inference*, *Risk* or *Assessment* is analyst judgement, not a repository claim.

---

## 1. Summary

- **What it is.** FusionCache is a .NET hybrid cache library (MIT): an in-process L1 memory cache (`Microsoft.Extensions.Caching.Memory`) plus an optional L2 distributed cache via the standard `IDistributedCache` abstraction, plus optional backplane (multi-node invalidation), distributed locker (cross-node stampede protection), serializers, tagging/Clear, fail-safe, timeouts, eager refresh, auto-recovery, OpenTelemetry and DI/builder integration. Core API is `GetOrSet[Async]`, `GetOrDefault[Async]`, `TryGet[Async]`, `Set[Async]`, `Remove[Async]`, `Expire[Async]`, `RemoveByTag[Async]`, `Clear[Async]` (`src/ZiggyCreatures.FusionCache/IFusionCache.cs:44-304`).
- **Maturity / packaging.** 15 NuGet packages in one solution (core + 6 serializers + 2 backplanes + 4 locking + OpenTelemetry + Chaos + ASP.NET Core OutputCaching). Core multi-targets `netstandard2.0;net8.0;net9.0;net10.0`; all projects are version `2.10.0` (`src/*/*.csproj`). ~21k lines of C# in the core project and ~4.1k in satellite packages; ~24.2k lines of tests in the main test project (308 `[Fact]`, 234 `[Theory]` attributes, with 213 `[ClassData]` cases).
- **Fitness for AI-agent caching.** It is a **general-purpose key/value hybrid cache for .NET**, not an AI/agent cache. It has no semantic/vector matching, no token/cost accounting, no prompt/response awareness, no MCP or agent API, no built-in disk persistence, no sliding expiration, no built-in compression and no per-entry atomic update/CAS API. For an agent stack it is a credible **L1+L2 infrastructure layer for exact-key cached blobs** (tool results, fetched documents, serialized responses) when the host is .NET, especially where stampede protection, fail-safe, soft timeouts and multi-node invalidation matter. Anything semantic, cost-aware or agent-native must be built above it.
- **Top risks.** (1) Tag invalidation and Clear are *client-assisted* logical timestamps (`docs/Tagging.md:93-147`, `FusionCache_Async.cs:1011-1146`), so coherence without a backplane is eventually consistent; tagged entries cost extra internal reads. (2) Distributed stampede protection is explicitly "efficiency, not correctness" and depends on a separate locker + Redis (`docs/CacheStampede.md:285-303`). (3) L2 depends on user-supplied `IDistributedCache` + serializer; wire-format compatibility across versions is versioned by a `v2` key/channel modifier but is not a formal public spec (`FusionCacheOptions.cs:34,49`, `docs/Backplane.md:289-310`). (4) Docs drift: `docs/Options.md` states `AutoRecoveryDelay` default `2s` while source sets `5s` (`FusionCacheOptions.cs:101`). (5) HEAD carries an unreleased post-2.10.0 fix ("Fix for EagerRefresh lock leak + tests") while the project version still reads 2.10.0.
- **Maintenance.** Very active single-maintainer project: HEAD is 2 days old at analysis time and the latest tag `v2.10.0` is 32 days old (see §10). Bus factor is a real risk (one author across commits observed).

---

## 2. Repo snapshot

| Field | Value | Evidence |
|---|---|---|
| Repository URL | `https://github.com/ZiggyCreatures/FusionCache.git` | `git remote -v` |
| Default branch | `main` (`origin/HEAD -> origin/main`) | `git branch -a` |
| HEAD commit SHA | `413ffa0da55824c25e0ac8e449d9182ad6b66140` | `git rev-parse HEAD` |
| HEAD commit date | `2026-12-20 21:07:40 +0100` (2 days before analysis date 2026-12-22) | `git log -1 --date=iso` |
| HEAD author / subject | Jody Donetti `<indastria@gmail.com>` / "Fix for EagerRefresh lock leak + tests" | `git log -1` |
| Latest release tag | `v2.10.0` = `a93a9ba35f98e28ef57303e9f0bf3c8a8fc7fb79`, dated `2026-11-20 19:26:28 +0100` (32 days old) | `git fetch --depth=1 origin refs/tags/v2.10.0:refs/tags/v2.10.0`, `git log -1 v2.10.0` |
| Tags on remote | 69 tags (`v0.1.0` … `v2.10.0`, including previews) | `git ls-remote --tags --refs` |
| Package version | `2.10.0` in all 15 `src/*/*.csproj`; `FusionCacheDiagnostics.FusionCacheVersion = "2.10.0"` | `grep <Version> src/*/*.csproj`, `src/ZiggyCreatures.FusionCache/FusionCacheDiagnostics.cs` |
| License | MIT, Copyright (c) 2020-2026 Jody Donetti; `PackageLicenseExpression` = MIT | `LICENSE.md:1-3`, `Directory.Build.props` |
| Clone depth | Shallow (`--depth 1`); only HEAD + tag `v2.10.0` fetched. Commit-count/history metrics are **not** available. | n/a |
| Solution / SDK | `ZiggyCreatures.FusionCache.slnx`, `global.json` pins .NET SDK `10.0.100` (`rollForward: latestFeature`), test runner `Microsoft.Testing.Platform` | `global.json`, `ZiggyCreatures.FusionCache.slnx` |
| Code size (static) | `src/`: 162 `.cs` files, 25,156 lines. Core project: 105 files, 21,014 lines. `tests/`: 113 `.cs` files, 26,558 lines (`tests/ZiggyCreatures.FusionCache.Tests`: 24,197 lines). `docs/`: 47 entries, ~6,778 lines of Markdown. | `find`/`wc -l` on checkout |
| CI | GitHub Actions: `.github/workflows/ci.yml` (`dotnet test` on `ubuntu-latest` on PR/dispatch), `codeql-analysis.yml` (weekly CodeQL). No benchmarks or coverage publishing workflow. | `.github/workflows/` |
| Build strictness | `TreatWarningsAsErrors=true`, `Nullable=enable`, `EnableNETAnalyzers=true`, `AnalysisLevel=latest`, `EnforceCodeStyleInBuild=true`, `GenerateDocumentationFile=true` per project | `Directory.Build.props`, `src/*/*.csproj` |

---

## 3. Architecture

### 3.1 Components (all verified in source)

```
Caller ──► IFusionCache (FusionCache sealed partial class; sync + async partial files)
             │
             ├─ L1  MemoryCacheAccessor ──► IMemoryCache (default: owns a new MemoryCache; or injected)
             │        entries: IFusionCacheMemoryEntry + FusionCacheEntryMetadata (stale flag, eager ts, ETag, LastModified, size, priority)
             │
             ├─ L2  DistributedCacheAccessor ──► IDistributedCache (optional)  [serializer: IFusionCacheSerializer]
             │        wire model: FusionCacheDistributedEntry<T> {v,t,l,x,m}; SimpleCircuitBreaker; optional buffered path
             │
             ├─ Backplane  BackplaneAccessor ──► IFusionCacheBackplane (optional)  [payload-less messages]
             │        BackplaneMessage {SourceId, Timestamp, Action, CacheKey}; actions EntrySet/EntryRemove/EntryExpire
             │
             ├─ Locks  IFusionCacheMemoryLocker (default RefCountedMemoryLocker)  +  optional IFusionCacheDistributedLocker
             │
             ├─ AutoRecoveryService (internal queue + background loop) ──► L2 + Backplane retries
             │
             ├─ Events hubs: Events (Hit/Miss/Set/Remove/FailSafe…), Events.Memory, Events.Distributed, Events.Backplane
             ├─ Observability: Activities.Source* (4 ActivitySources) + Metrics.Meter* (4 Meters) + ILogger<FusionCache>
             ├─ Plugins: IFusionCachePlugin {Start, Stop}
             └─ Tagging: timestamp entries under "__fc:t:<tag>" (+ CacheKeyPrefix) for RemoveByTag and Clear
```

Primary evidence: `FusionCache.cs:28-81` (fields), `FusionCache.cs:90-232` (constructor wiring), `Internals/Memory/MemoryCacheAccessor.cs:10-32`, `Internals/Distributed/DistributedCacheAccessor.cs:10-68`, `Internals/Backplane/BackplaneAccessor.cs` + `_Sync/_Async`, `Internals/AutoRecovery/AutoRecoveryService.cs:9-53`, `Events/FusionCacheEventsHub.cs:11-91`.

### 3.2 Read/write flow for `GetOrSet[Async]` (from `FusionCache_Async.cs:150-499`; sync twin `FusionCache_Sync.cs`)

1. **Fast path L1 without lock**: if `!SkipMemoryCacheRead`, `_mca.TryGetEntry(key)`; then secondary (tag/clear) expiration check; if valid → optional **eager refresh** trigger (non-blocking memory-lock try at `TimeSpan.Zero`; only first caller wins; background factory started) → return entry (`:155-202`).
2. **Acquire memory lock** (`AcquireMemoryLockAsync` with `GetAppropriateMemoryLockTimeout`). If lock not acquired and fail-safe is on and a stale memory entry exists → return stale entry immediately (`:213-227`).
3. **Re-check L1** after lock (`:229-250`) — classic double-checked coalescing.
4. **Try L2** if configured, readable and usable (circuit breaker closed); if L1 had a stale entry and `SkipDistributedCacheReadWhenStale` is true, skip L2 (`:252-273`). L2 entry passes the same secondary-expiration check. A distributed entry that is not newer than the memory entry is ignored (`:278-289`).
5. **Distributed lock + second L2 check** if a distributed locker is configured and `!SkipDistributedLocker` (`:298-324`).
6. **Factory** (or `failSafeDefaultValue` / default value when no factory): executed with context + timeout via `RunUtils`; factory can mutate `ctx.Options` (adaptive caching), call `ctx.Fail(msg)`, `ctx.NotModified()`, `ctx.Modified(...)`, set `ctx.Tags` (`:326-433`, `FusionCacheFactoryExecutionContext.cs`).
7. Factory failure/timeout → `TryActivateFailSafe` picks newest of (distributed stale entry, memory stale entry, `failSafeDefaultValue`); if none, rethrows or throws `FusionCacheFactoryException` (`:360-431`, `FusionCache.cs:360-421`).
8. **Write L1**, then release memory lock, then **write L2 and publish backplane** if new non-stale value (`:436-486`, `:471-481`). Linked stale/fresh callers coordinate via the lock holder's write; the lock holder keeps the distributed lock until L2 write if needed (`hasNewValue` / `distributedLockObj` handling `:457-481`).

### 3.3 Key processing and wire format

- **Prefix**: `FusionCacheOptions.CacheKeyPrefix` is prepended to every key before use (`FusionCache.cs:324-335`, `FusionCacheOptions.cs:249-256`). Builder helper `WithCacheKeyPrefixByCacheName()` appends the cache name + separator (`docs/NamedCaches.md:268-289`, `FusionCacheBuilderExtMethods.cs:149`). Default separator `":"` (`FusionCacheInternalStrings.cs:25`).
- **L2 key modifier**: `DistributedCacheKeyModifierMode` ∈ `Prefix` (default 0), `Suffix`, `None` (`CacheKeyModifierMode.cs`). With `Prefix`/`Suffix` the wire version token `v2` + `":"` is added to the L2 key (`DistributedCacheAccessor.cs:60-84`, `FusionCacheOptions.cs:34,263`; `docs/Options.md` default `Prefix`).
- **Backplane channel**: `"{BackplaneChannelPrefix ?? CacheName}.Backplane:v2"` (`Internals/FusionCacheInternalUtils.cs:438-449`, separators `FusionCacheInternalStrings.cs:60,67`).
- **L2 value envelope**: `FusionCacheDistributedEntry<TValue>` with `[DataMember]` short names `v` (value), `t` (timestamp), `l` (logical expiration timestamp), `x` (tags), `m` (metadata: `FusionCacheEntryMetadata` with `s/e/t/m/z/p` = stale, eager-expiry, ETag, last-modified, size, priority) (`Internals/Distributed/FusionCacheDistributedEntry.cs:1-137`, `Internals/FusionCacheEntryMetadata.cs:9-73`).
- **Backplane message binary format**: version byte `0`, length-prefixed UTF-8 `SourceId`, 8-byte little-endian `Timestamp`, 1-byte `Action`, length-prefixed UTF-8 `CacheKey` (`Backplane/BackplaneMessage.cs:141-235`).
- **Internal tag key**: `TagCacheKeyPrefix` default `"__fc:t:"` + tag; internal key additionally gets the `CacheKeyPrefix` (`FusionCache.cs:740-750`, `FusionCacheInternalStrings.cs:32`). Reserved clear tags: `"!"` (clear-remove) and `"*"` (clear-expire) (`FusionCacheInternalStrings.cs:39,46`; `docs/Clear.md:36-68`).

---

## 4. Feature catalog (grouped, with evidence)

### 4.1 Core API surface and Get-or-Set

| Feature | Evidence |
|---|---|
| `IFusionCache` exposes `GetOrSet[Async]` with context factory `Func<FusionCacheFactoryExecutionContext<TValue>, CancellationToken, TValue/Task<TValue>>`; `GetOrSet[Async]` with default value; `GetOrDefault[Async]`; `TryGet[Async]` returning `MaybeValue<TValue>`; `Set[Async]`, `Remove[Async]`, `Expire[Async]`, `RemoveByTag[Async]` (single + `IEnumerable<string>`), `Clear[Async]`; all take `FusionCacheEntryOptions?`, `IEnumerable<string>? tags` (where relevant) and `CancellationToken`. | `src/ZiggyCreatures.FusionCache/IFusionCache.cs:42-304` |
| Native sync **and** async implementations (separate partial files with parallel logic, not async-over-sync). | `FusionCache_Sync.cs` (1,536 lines), `FusionCache_Async.cs` (1,535 lines) |
| Extension overloads: factory without context, factory with context, duration, `Action<FusionCacheEntryOptions>` setup action, explicit options, tags, tokens — for all core methods, sync and async. | `FusionCacheExtMethods_Basic_*.cs`, `FusionCacheExtMethods_FactoryNoCtx_*.cs`, `FusionCacheExtMethods_FactoryWithCtx_*.cs`, `FusionCacheExtMethods.cs:33-43` |
| **No non-generic / `object` / `Type`-based overloads.** All value operations are generic `<TValue>`; searched `src/**` for `(string key, object`, `(string key, Type`, `GetOrSetAsync(Type`, `GetOrSet(Type` — zero hits. | verified by search; see §11 |
| `null` caching: `MaybeValue<TValue>` (`readonly struct` with `HasValue`) distinguishes "cached null" from "missing"; factory-generated nulls and `Set(key, null)` are stored and returned distinctly. | `MaybeValue.cs`, `IFusionCache.cs:118-136`, `docs/CoreMethods.md:255-273`, `README.md:138` |
| `MaybeValue<T>` also used as `failSafeDefaultValue` parameter for `GetOrSet`. | `IFusionCache.cs:57,70` |
| `CreateEntryOptions(setupAction, duration)` duplicates `DefaultEntryOptions` and applies changes. | `IFusionCache.cs:42`, `FusionCache.cs:280-285` |
| Zero-alloc-ish fast path in `GetOrSetAsync` when timeout is infinite and token is `None` (direct `await factory(ctx, CancellationToken.None)`). | `FusionCache_Async.cs:356-359` |
| Sync path exists for every method with separate `RunUtils.RunSync*` timeout implementation (runs sync factory on TaskFactory when timeout/token applies). | `Internals/RunUtils.cs:164-235` |
| Cancellation: every core method takes `CancellationToken` and passes it to factory, L2 ops, waiters. | `IFusionCache.cs`, `FusionCache_Async.cs:352-365` |
| Disposal: `IFusionCache : IDisposable`; disposes owned memory cache, backplane, plugins, auto-recovery, locker. | `IFusionCache.cs:13-14`, `FusionCache.cs:1363+` |

### 4.2 Expiration and entry lifetimes

| Feature | Evidence |
|---|---|
| Default logical duration: **30 seconds** (global default). | `FusionCacheGlobalDefaults.cs:16`, `FusionCacheEntryOptions.cs:26-28` |
| Per-entry `Duration`; separate `MemoryCacheDuration` (L1) and `DistributedCacheDuration` (L2) override L1/L2 TTLs independently; `SetDurationZero`/`SetDurationInfinite`/`SetDistributedCacheDurationZero`/`...Infinite` helpers. | `FusionCacheEntryOptions.cs:82,248,259,559-650`; `docs/Options.md:170-210` |
| When fail-safe is enabled, physical storage TTL becomes `FailSafeMaxDuration` (default 1 day) / `DistributedCacheFailSafeMaxDuration`; logical expiry stays `Duration` (entry marked stale internally instead of being removed). | `FusionCacheEntryOptions.cs:67-82,185-200,274`; `FusionCacheGlobalDefaults.cs:101` |
| Zero/negative duration with fail-safe disabled → entry removed instead of stored (L1 `MemoryCacheAccessor.cs:54-59`; same in L2 `DistributedCacheAccessor_Async.cs:72-76`). | source cited |
| `AllowStaleOnReadOnly` lets `TryGet`/`GetOrDefault` return an expired entry. | `FusionCache_Async.cs:644-653,711-746` |
| **Dynamic defaults per key**: `FusionCacheOptions.DefaultEntryOptionsProvider` (`abstract FusionCacheEntryOptionsProvider.GetEntryOptions(ctx, key, out canMutate)`) selects default entry options by key. | `FusionCacheOptions.cs:210`, `FusionCacheEntryOptionsProvider.cs`, `Internals/FusionCacheInternalUtils.cs:131-153` |
| **Adaptive caching**: mutable `ctx.Options` inside the factory (duration, skip writes, fail-safe, tags, etc.); options are made "safe for adaptive caching" (duplicated) lazily. | `FusionCacheFactoryExecutionContext.cs:58-80`, `FusionCacheEntryOptions.cs:1298-1304`, `docs/AdaptiveCaching.md:28-36,102-125` |
| **Jitter**: `JitterMaxDuration` adds randomized extra duration to spread expirations across nodes. | `FusionCacheEntryOptions.cs:151,525-540`, `README.md:140` |
| **Sliding expiration: NOT supported natively** (explicitly marked ❌ in comparison and note 4). | `docs/Comparison.md:75,99` |
| Eager refresh trigger is computed from `EagerRefreshThreshold` as a fraction of `Duration`; only triggers on an actual request in the window, not on a timer. | `FusionCacheEntryOptions.cs:84-111`, `FusionCache_Async.cs:171-192`, `docs/EagerRefresh.md:19-58` |

### 4.3 Fail-safe, timeouts, eager refresh, conditional refresh

| Feature | Evidence |
|---|---|
| **Fail-safe** (default off): on factory exception or L2 failure, reuse stale entry (prefers newer of L2/memory), or `failSafeDefaultValue`; stale entry is "re-throttled" for `FailSafeThrottleDuration` (default 30 s) to avoid hammering origin. | `FusionCache.cs:360-421`, `FusionCacheGlobalDefaults.cs:96,101,106`, `FusionCache_Async.cs:367-431` |
| **Soft timeout** (`FactorySoftTimeout`): applies only when fail-safe is enabled and a fallback (stale entry / L2 entry / default) exists. **Hard timeout** (`FactoryHardTimeout`): applies always; throws `SyntheticTimeoutException` when exceeded and no fallback. Defaults: both infinite. | `FusionCacheEntryOptions.cs:214-230`, `FusionCacheGlobalDefaults.cs:41,46`, `FusionCache_Async.cs:340-365`, `Internals/RunUtils.cs:25-82`, `docs/Timeouts.md:18-40` |
| Timed-out factory can continue in background and update cache (`AllowTimedOutFactoryBackgroundCompletion`, default **true**); background completion emits `BackgroundFactorySuccess/Error`. | `FusionCacheGlobalDefaults.cs:51`, `FusionCache_Async.cs:364,421`, `FusionCacheEventsHub.cs:66-71` |
| **Distributed-cache soft/hard timeouts** and `AllowBackgroundDistributedCacheOperations` (default false) similarly cover L2 ops; backplane ops are background by default (`AllowBackgroundBackplaneOperations` default true). | `FusionCacheEntryOptions.cs:283-309,372`, `FusionCacheGlobalDefaults.cs:71,76,81,116`, `docs/Timeouts.md:87-110` |
| `IgnoreTimeoutsWhenDebugging` ignores all timeouts when `Debugger.IsAttached`. | `FusionCacheOptions.cs:500`, `docs/Options.md` |
| **Eager refresh** (`EagerRefreshThreshold` in (0,1)): first request in window triggers background factory while returning cached value; values ≤0 or ≥1 normalized to null; guarded by non-blocking memory-lock try so only one refresh runs. | `FusionCache_Async.cs:171-192`, `FusionCacheEntryOptions.cs:97-111`, `tests/EagerRefreshLockLeakTests.cs` |
| **Conditional refresh**: factory context exposes `StaleValue`, `HasStaleValue`, `ETag`, `HasETag`, `LastModified`, `HasLastModified`, `StaleTags`, `NotModified()` (reuse stale value + stale tags), `Modified(value, etag, lastModified, tags)`; ETag/LastModified persisted in entry metadata (L1 and L2 envelope). | `FusionCacheFactoryExecutionContext.cs:98-192`, `FusionCacheEntryMetadata.cs:51-61`, `docs/ConditionalRefresh.md:21-39` |
| Factory can signal failure without throwing via `ctx.Fail(errorMessage)` → same fail-safe path. | `FusionCacheFactoryExecutionContext.cs:201-208`, `FusionCache_Async.cs:367-389` |

### 4.4 Stampede / race protection and factory coordination

| Feature | Evidence |
|---|---|
| Per-key memory lock serializes factory calls; second check after lock acquisition means concurrent callers for the same key typically observe the first caller's value. LockTimeout default infinite (`Timeout.InfiniteTimeSpan`), with `MemoryLockTimeout` override. | `FusionCache_Async.cs:213-250`, `FusionCacheGlobalDefaults.cs:21`, `FusionCacheEntryOptions.cs:120-142` |
| Default memory locker = `RefCountedMemoryLocker` (per-key `SemaphoreSlim` pooled, reference-counted, cleaned up when unused). Other internal lockers exist (`InnerCacheMemoryLocker`, `ProbabilisticMemoryLocker` — the latter warns of possible deadlocks). | `Internals/FusionCacheInternalUtils.cs:661-664`, `Locking/RefCountedMemoryLocker.cs:8-11`, `Locking/ProbabilisticMemoryLocker.cs:6-10`, `Locking/InnerCacheMemoryLocker.cs:7-9` |
| Custom memory locker via `IFusionCacheMemoryLocker` (ctor param or `WithMemoryLocker`). | `FusionCache.cs:90,179-189`, `FusionCacheBuilderExtMethods.cs:746-792` |
| Memory-lock miss with fail-safe + stale entry returns stale without waiting and without saving (running factory will save). | `FusionCache_Async.cs:215-227` |
| **Distributed stampede protection** (opt-in): `IFusionCacheDistributedLocker` acquired around L2-miss/factory when configured and `!SkipDistributedLocker`; second L2 check inside the lock. `DistributedLockTimeout` / `LockTimeout` control wait. | `FusionCache_Async.cs:298-324`, `Locking/Distributed/IFusionCacheDistributedLocker.cs`, `FusionCacheEntryOptions.cs:142,509` |
| Docs explicitly frame distributed locking as **efficiency, not correctness** ("don't use the distributed stampede protection as a locking mechanism"). | `docs/CacheStampede.md:285-303` |
| Eager refresh and timed-out background completion participate in the same lock discipline (lock handed to background task; fixed leak covered by HEAD commit's tests). | `FusionCache_Async.cs:16-149,421`, `tests/EagerRefreshLockLeakTests.cs:26-40` |

### 4.5 Eviction, capacity / size limits, priority

| Feature | Evidence |
|---|---|
| `Size` and `Priority` per entry are passed to the underlying `IMemoryCache` (`MemoryCacheEntryOptions.Size` / `.Priority`); FusionCache itself does **not** impose or track a capacity/byte budget. Enforcement depends entirely on the injected/owned `MemoryCache` (`MemoryCacheOptions.SizeLimit` etc.). | `FusionCacheEntryOptions.cs:153-167`, `MemoryCacheAccessor.cs:69-78`, `docs/Options.md` table rows `Size`, `Priority` |
| `MemoryCacheAccessor` default L1 is `new MemoryCache(new MemoryCacheOptions())` with **no SizeLimit** unless the caller injects a configured `IMemoryCache`. | `Internals/Memory/MemoryCacheAccessor.cs:13-23` |
| `FusionCache` supports any `IMemoryCache` implementation, so capacity policy is a host responsibility. | `FusionCache.cs:90` |
| Physical removal/eviction in L1 also removes tags? No tag index exists; tag cleanup is timestamp-based, not an index (see §4.6). `Eviction` event and `fusioncache.memory.evict` metric report `EvictionReason`. | `Events/FusionCacheMemoryEventsHub.cs:29,40-48`, `Internals/Diagnostics/Metrics.cs:41` |
| `Expire` on L1 is *logical*: keeps physical entry as fail-safe fallback, sets `LogicalExpirationTimestamp = 0`, `Metadata.IsStale = true`; L2 always physically removes/expires. | `IFusionCache.cs:184-229`, `MemoryCacheAccessor.cs:217-269` |
| `CacheItemPriority.NeverRemove` used for internal tag/clear entries and cascade operations so GC pressure does not drop invalidation metadata. | `FusionCacheOptions.cs:87`, `FusionCache.cs:153` |

### 4.6 Tagging, Clear, key prefixing, multi-tenancy isolation

| Feature | Evidence |
|---|---|
| Entries accept `tags` on `Set[Async]`/`GetOrSet[Async]` (or `ctx.Tags` inside factory, or `ctx.Modified(..., tags)`); persisted in L1 entry and L2 envelope (`x`). | `IFusionCache.cs:57,70,150,161`, `FusionCacheFactoryExecutionContext.cs:161,185`, `FusionCacheDistributedEntry.cs:56-57` |
| `RemoveByTag[Async](tag | tags)` writes a timestamp under internal key `TagCacheKeyPrefix + tag` (`__fc:t:<tag>`, plus `CacheKeyPrefix`). No server-side scan; entries are lazily invalidated when read if `entry.Timestamp <= tagExpiration`. | `FusionCache_Async.cs:1062-1100,1160-1230`, `FusionCache.cs:740-750`, `FusionCacheInternalStrings.cs:32`, `docs/Tagging.md:124-147` |
| Tag invalidation cost: extra internal `GetOrSet` per tag on each read of a tagged entry; stops at first invalidating tag. Untagged entries pay zero extra cost. Tag data uses `TagsDefaultEntryOptions` (L1 1 h, L2 24 h, fail-safe 10 days, `Priority=NeverRemove`, background distributed/backplane ops disabled). | `FusionCache_Async.cs:1063-1068`, `FusionCacheOptions.cs:70-89`, `docs/Tagging.md:223-262` |
| `RemoveByTagBehavior` (`Expire` default | `Remove`) controls whether tag hit logically expires (keeps fail-safe fallback) or removes; cascade uses internal 24 h fail-safe options. | `RemoveByTagBehavior.cs`, `FusionCacheOptions.cs:105,491`, `FusionCache_Async.cs:1074-1097`, `FusionCache.cs:137-155` |
| `Clear(allowFailSafe=true)` writes the special clear-expire tag (`"*"` = expire all, keeps stale fallback) or `Clear(false)` writes clear-remove (`"!"`); when there is no L2, no backplane and L1 is an owned `MemoryCache`, `Clear(false)` performs a real `MemoryCache.Clear()` ("raw clear"). | `FusionCache_Async.cs:1235-1282`, `FusionCache.cs:752-800`, `FusionCacheInternalStrings.cs:39,46`, `docs/Clear.md:36-68,87-133` |
| `DisableTagging = true` turns off tagging **and** `Clear`; calls to tag/clear APIs throw `InvalidOperationException`. | `FusionCacheOptions.cs:476-483`, `FusionCache.cs:737` |
| **Key prefixing**: `CacheKeyPrefix` applied to all public keys before internal use; builder `WithCacheKeyPrefixByCacheName()`; key prefix also applies to tag metadata keys, which is the mechanism for isolating named caches sharing one L1/L2. | `FusionCache.cs:324-335,745-750`, `FusionCacheBuilderExtMethods.cs:128-198`, `docs/NamedCaches.md:268-289` |
| **Multi-tenancy**: there is no first-class tenant concept. Isolation options are (a) separate named caches with distinct `CacheKeyPrefix`, (b) separate `CacheName` → separate backplane channel and (with prefix by name) separate key namespace, or (c) separate backends. Prefix collision avoidance is convention, not enforcement. | `FusionCacheOptions.cs:138-151,256,277`, `FusionCacheInternalUtils.cs:438-449`; *Inference* |
| Best-practices advisor logs a warning when a named cache has no `CacheKeyPrefix` while using shared L1/L2/locker. | `FusionCache.cs:1293-1306` |

### 4.7 Backplane / multi-node invalidation semantics

| Feature | Evidence |
|---|---|
| Backplane messages carry only `SourceId`, `Timestamp`, `Action` (`EntrySet=1`, `EntryRemove=2`, `EntryExpire=3`), `CacheKey` — never the cached value. | `Backplane/BackplaneMessage.cs:10-134`, `Backplane/BackplaneMessageAction.cs`, `docs/Backplane.md:72-110` |
| Each node ignores messages whose `SourceId == own InstanceId`. | `Backplane/BackplaneAccessor_Sync.cs:232-236` |
| `EntrySet` on a receiver: if the key is **not** in that node's L1 → ignore (lazy); if present in L1 and its timestamp equals/older than message → ignore; if L2 is usable, fetch the L2 entry and update the L1 entry in place only if newer (adaptive passive); otherwise (L2 unusable or fetch failed) expire the L1 entry logically. Tag metadata keys received via backplane update local clear timestamps / tag timestamp cache. | `Backplane/BackplaneAccessor_Sync.cs:301-454`, `FusionCache_Async.cs:1441-1535` |
| `EntryRemove` → remove from L1 on receivers. `EntryExpire` → logical expire in L1 (keeps fail-safe fallback). `Expire()` publishes `EntryExpire` when fail-safe enabled else `EntryRemove`. | `BackplaneAccessor_Sync.cs:169-199,320-333` |
| Publish can be skipped per call (`SkipBackplaneNotifications`), and by default runs in background (`AllowBackgroundBackplaneOperations=true`). `WaitForInitialBackplaneSubscribe` controls whether setup blocks on Subscribe; default false → subscribe runs via `Task.Run`. | `FusionCacheEntryOptions.cs:348-382`, `FusionCacheOptions.cs:284`, `FusionCache.cs:903-913`, `FusionCacheGlobalDefaults.cs:111,116` |
| `IgnoreIncomingBackplaneNotifications` silently drops inbound messages (marked dangerous). | `FusionCacheOptions.cs:286-293`, `BackplaneAccessor_Sync.cs:216-219` |
| Backplane without L2 is supported but docs warn all changes must be explicitly notified or nodes diverge. | `docs/Backplane.md:383-403` |
| Backplane wire compatibility is by versioned channel name (`...Backplane:v2`) so mixed library versions do not cross-talk. | `Internals/FusionCacheInternalUtils.cs:438-449`, `docs/Backplane.md:289-310` |
| Subscribe retries 3 times with 250 ms sleep, then logs/propagates error; circuit breaker (`BackplaneCircuitBreakerDuration`, default 0 = off) can temporarily disable publishing after errors and closes on incoming message. | `BackplaneAccessor_Sync.cs:10-72,238-247`; `FusionCacheOptions.cs:270` |
| **Providers**: `MemoryBackplane` (static in-process registry keyed by `ConnectionId`, default `"_default"` with warning; for tests/single-process) and `RedisBackplane` (StackExchange.Redis pub/sub, literal channel `GetBackplaneChannelName()`, `PublishAsync`, connection multiplexer factory or config, reconnect callback). | `src/...Backplane.Memory/MemoryBackplane.cs:14-79`, `MemoryBackplaneOptions.cs`; `src/...Backplane.StackExchangeRedis/RedisBackplane*.cs`, `RedisBackplaneOptions.cs` |
| **Auto-recovery** (default on, `AutoRecoveryDelay=5 s`, no item/retry limits by default): failed L2/backplane operations are enqueued in a `ConcurrentDictionary` keyed by cache key (latest wins); background loop retries when components are usable; on backplane reconnect sets a barrier; conflict resolution between incoming backplane messages and pending local items keeps the more recent change; expired items are purged; optional max items evicts the earliest-expiring item; delay `<= 0` disables the loop with an error log. | `Internals/AutoRecovery/AutoRecoveryService.cs:16-140+`, `FusionCacheOptions.cs:322-415`, `BackplaneAccessor_Sync.cs:113-116,201-212,285-299`, `docs/AutoRecovery.md:11-52` |

### 4.8 Serialization, wire compatibility, AOT/trimming

| Feature | Evidence |
|---|---|
| `IFusionCacheSerializer`: `Serialize<T>`/`Deserialize<T>` + async variants; required for L2 and for AutoClone. | `Serialization/IFusionCacheSerializer.cs` |
| `IBufferFusionCacheSerializer` (pooled-buffer serialize into `IBufferWriter<byte>`, deserialize from `in ReadOnlySequence<byte>`) is auto-used when the L2 also implements `Microsoft.Extensions.Caching.Distributed.IBufferDistributedCache`; buffer pool defaults to `ArrayPool<byte>.Shared`. | `Serialization/IBufferFusionCacheSerializer.cs`, `DistributedCacheAccessor.cs:46-50`, `DistributedCacheAccessor_Async.cs:101-118`, `FusionCacheOptions.cs:438-445` |
| Six shipped serializers: System.Text.Json, Newtonsoft.Json, Cysharp MemoryPack, Neuecc MessagePack, protobuf-net, ServiceStack.Text. Serializer-specific options wrappers exist. | `src/ZiggyCreatures.FusionCache.Serialization.*/FusionCache*Serializer.cs` |
| Serialization exceptions: `ReThrowSerializationExceptions` default **true**; wrapped in `FusionCacheSerializationException` unless `ReThrowOriginalExceptions`; L2 exceptions default swallowed (`ReThrowDistributedCacheExceptions=false`, wrapped in `FusionCacheDistributedCacheException` on rethrow). | `FusionCacheGlobalDefaults.cs:84-91`, `DistributedCacheAccessor_Async.cs:32-62`, `FusionCacheOptions.cs:429` |
| `PreferSyncSerialization` forces sync serializer methods on async paths; null-serializer guard logs. | `FusionCacheOptions.cs:431-436`, `DistributedCacheAccessor_Async.cs:109-117` |
| Wire version constants: `DistributedCacheWireFormatVersion = "v2"`, `BackplaneWireFormatVersion = "v2"`; DataMember short names on envelopes and metadata. No formal schema/versioned deserializer migration layer beyond key/channel namespacing. | `FusionCacheOptions.cs:34,49`, `FusionCacheDistributedEntry.cs`, `FusionCacheEntryMetadata.cs` |
| **AOT/trimming**: core csproj sets `<IsAotCompatible>true</IsAotCompatible>` for net6.0+; dedicated `tests/AOTTester` publishes `PublishAot=true`, `PublishTrimmed=true`, `PublishSingleFile=true`, `SelfContained=true` with root assembly `ZiggyCreatures.FusionCache`, exercised with MemoryPack serializer in `Program.cs`. No docs page discusses AOT. | `src/ZiggyCreatures.FusionCache/ZiggyCreatures.FusionCache.csproj:21`, `tests/AOTTester/AOTTester.csproj`, `tests/AOTTester/Program.cs` |
| Serializer snapshot generator exists (`tests/SerializerPayloadGenerator/Program.cs`) to generate payload snapshots consumed by `tests/ZiggyCreatures.FusionCache.Tests/Snapshots/**`. | `tests/SerializerPayloadGenerator/Program.cs`, test csproj content include `Snapshots\**` |

### 4.9 Observability: logging, events, Activity traces, metrics

| Feature | Evidence |
|---|---|
| **Logging**: optional `ILogger<FusionCache>`; structured messages with `CacheName`, `InstanceId`, `OperationId`, `CacheKey`; ~20 configurable `LogLevel`s on `FusionCacheOptions` (normalization, serialization errors, synthetic timeouts/errors per L2/factory/backplane, fail-safe activation, event handling, plugins, missing key prefix, serialization config issues). `NullLogger` is optimized out. | `FusionCacheOptions.cs:110-128,512-629`, `FusionCache.cs:168-177` |
| **Events** via `cache.Events`: high-level `Hit`, `Miss`, `Set`, `Remove` (common); `FailSafeActivate`, `FactorySyntheticTimeout`, `FactoryError`, `FactorySuccess`, `BackgroundFactoryError`, `BackgroundFactorySuccess`, `EagerRefresh`, `Expire`, `RemoveByTag`, `Clear`; `Events.Memory`: `Eviction`, `Expire`; `Events.Distributed`: `CircuitBreakerChange`, `SerializationError`, `DeserializationError`; `Events.Backplane`: `CircuitBreakerChange`, `MessagePublished`, `MessageReceived`. Handlers run asynchronously by default; `EnableSyncEventHandlersExecution` (default false) runs them inline. | `Events/FusionCacheEventsHub.cs:31-91`, `FusionCacheCommonEventsHub.cs:29-44`, `FusionCacheMemoryEventsHub.cs:29-34`, `FusionCacheDistributedEventsHub.cs:28-38`, `FusionCacheBackplaneEventsHub.cs:29-39`, `FusionCacheOptions.cs:247` |
| **Activity tracing**: four `ActivitySource`s — `ZiggyCreatures.Caching.Fusion` (high-level ops), `.Memory`, `.Distributed`, `.Backplane`; names such as `get or set from cache`, `execute factory`, `set to cache level`, `publish to backplane`, `receive from backplane`, `process auto-recovery queue/item`; common tags cache name, instance id, key, operation id, level; optional tag inclusion in traces/logs/metrics controlled by `IncludeTagsInTraces/Logs/Metrics` (default false). | `FusionCacheDiagnostics.cs`, `Internals/Diagnostics/Activities.cs:8-94`, `FusionCacheOptions.cs:454-474` |
| **Metrics**: four `Meter`s with `long` counters — cache ops (`fusioncache.cache.set/try_get/get_or_default/get_or_set/remove/expire/remove_by_tag/clear/hit/miss`), factory (`synthetic_timeout/error/success`), `failsafe_activate`, `eager_refresh`, memory (`set/get/expire/remove/evict/hit/miss`), distributed (`set/get/remove/hit/miss/circuit_breaker_change`), serialization (`serialize_error/deserialize_error`), backplane (`publish/receive/circuit_breaker_change`). Metric tags deliberately exclude instance id/key/operation id (cardinality) and include only `cache_name` (+ `stale`, `background`, optional `tag`). | `Internals/Diagnostics/Metrics.cs:7-100`, `Events/FusionCacheEventsHub.cs:157-197` |
| **OpenTelemetry package**: `AddFusionCacheInstrumentation` extensions on `MeterProviderBuilder` and `TracerProviderBuilder`, each with options to include memory/distributed/backplane sources. Depends on `OpenTelemetry.Api 1.15.3`. | `src/ZiggyCreatures.FusionCache.OpenTelemetry/*.cs`, `*.csproj` |
| **Circuit breakers**: simple open/closed breaker per distributed accessor and backplane accessor; duration options default `TimeSpan.Zero` = disabled; raises `CircuitBreakerChange` events/metrics. | `Internals/SimpleCircuitBreaker.cs`, `FusionCacheOptions.cs:238,270`, `DistributedCacheAccessor.cs:86-118` |
| **Best-practices advisor** (default true) runs a one-second-delayed background task at construction and logs warnings (e.g., System.Text.Json tuple misconfiguration, missing `CacheKeyPrefix` on named caches, incoherent option combos). | `FusionCache.cs:224-231,1276-1325`, `FusionCacheOptions.cs:108,505` |

### 4.10 Configuration, builder, DI, named caches, dynamic options

| Feature | Evidence |
|---|---|
| `FusionCacheOptions` (per cache) and `FusionCacheEntryOptions` (per entry, sealed, fluent `Set*` API of ~45 methods, `Duplicate`, `Validate`). Options are validated and duplicated at construction so external mutation does not affect a running cache. | `FusionCacheOptions.cs`, `FusionCacheEntryOptions.cs:514-1312`, `FusionCache.cs:101-105` |
| `FusionCacheGlobalDefaults` static mutable defaults for entry options (duration 30 s, infinite lock/timeouts, `AllowTimedOutFactoryBackgroundCompletion=true`, `ReThrowSerializationExceptions=true`, fail-safe off, `AllowBackgroundBackplaneOperations=true`, etc.). Global mutable state — care in multi-tenant hosts. | `FusionCacheGlobalDefaults.cs:11-180` |
| Global entry defaults: `DefaultEntryOptions`; duplicate-and-modify overloads (setup action) or direct options (no copy). | `FusionCacheOptions.cs:185-201`, `docs/CoreMethods.md:242-254` |
| Per-key default options provider (`DefaultEntryOptionsProvider`) — dynamic option resolution by key. | `FusionCacheOptions.cs:203-210`, `Internals/FusionCacheInternalUtils.cs:131-153` |
| DI: `services.AddFusionCache()` returns `IFusionCacheBuilder`; `AddFusionCache("Name")` registers named cache via `IFusionCacheProvider` and keyed services; `AddFusionCache(cache)` / `AddFusionCache(cache, asKeyedService)`. Legacy MS.DI overloads marked `[Obsolete(..., error: true)]`. | `FusionCacheServiceCollectionExtensions.cs:14-207`, `IFusionCacheProvider.cs`, `docs/NamedCaches.md` |
| Builder (`IFusionCacheBuilder`, `FusionCacheBuilderExtMethods`, ~90 extension methods): options, key prefix, default entry options, registered/direct/keyed logger, memory cache, memory locker, distributed locker, serializer, distributed cache, backplane, plugins, `AsHybridCache()`, `AsKeyedService()`, `WithPostSetup`, `TryWithAutoSetup()` (auto-wire registered services, ignoring `MemoryDistributedCache` by default), `WithNullImplementation()` (registers `NullFusionCache`). | `IFusionCacheBuilder.cs:24-327`, `FusionCacheBuilderExtMethods.cs`, `Internals/Builder/FusionCacheBuilder.cs:106-430` |
| Explicit DI validation: missing required logger/memory cache/serializer/distributed cache/backplane/etc. throw descriptive `InvalidOperationException`; builder enforces `CacheName` matches `AddFusionCache("name")`. | `Internals/Builder/FusionCacheBuilder.cs:139,211,246,274,318,351,393-397,430` |
| Named caches: multiple `AddFusionCache("Name")`; resolve via `IFusionCacheProvider.GetCache/GetCacheOrNull` or keyed services (`[FromKeyedServices]`); `LazyNamedCache` defers construction until first request. | `FusionCacheServiceCollectionExtensions.cs:155-198`, `Internals/Provider/FusionCacheProvider.cs`, `Internals/Provider/LazyNamedCache.cs`, `docs/NamedCaches.md:1-40` |
| `NullFusionCache` implements the full API as pass-through default-value behaviors (for `WithNullImplementation`). | `NullObjects/NullFusionCache.cs` |
| Resolution of "registered vs direct" components for each dependency (logger, memory cache, memory locker, distributed locker, serializer, distributed cache, backplane, plugins) with keyed-by-cache-name variants. | `IFusionCacheBuilder.cs:36-296`, `FusionCacheBuilderExtMethods.cs` |

### 4.11 Plugins and extension points

| Extension point | Contract | Evidence |
|---|---|---|
| Plugin | `IFusionCachePlugin { void Start(IFusionCache); void Stop(IFusionCache); }`; added via `cache.AddPlugin` or `WithPlugin`/`WithAllRegisteredPlugins`; duplicate instance rejected; start failure removes plugin and throws (direct) or logs (DI). | `Plugins/IFusionCachePlugin.cs`, `FusionCache.cs:1015-1118`, `docs/Plugins.md` |
| Serializer | `IFusionCacheSerializer` / `IBufferFusionCacheSerializer` | `Serialization/*.cs` |
| Backplane | `IFusionCacheBackplane { Subscribe[Async], Unsubscribe[Async], Publish[Async] }` | `Backplane/IFusionCacheBackplane.cs` |
| Distributed cache | any `Microsoft.Extensions.Caching.Distributed.IDistributedCache` (and optionally `IBufferDistributedCache`) | `DistributedCacheAccessor.cs:23-50` |
| Lockers | `IFusionCacheMemoryLocker`, `IFusionCacheDistributedLocker` | `Locking/...` |
| L1 memory cache | any `IMemoryCache` | `MemoryCacheAccessor.cs` |
| Events / `DefaultEntryOptionsProvider` | subscription + subclassing | §4.9, §4.10 |
| Microsoft `HybridCache` adapter | `FusionHybridCache : HybridCache`, `builder.AsHybridCache()`; maps `HybridCacheEntryOptions`/flags to FusionCache options; `RemoveByTagAsync("*")` maps to `ClearAsync(true)`; exposes `InnerFusionCache`. | `MicrosoftHybridCache/FusionHybridCache.cs:13-121`, `docs/MicrosoftHybridCache.md:99-126,243-251` |
| ASP.NET Core OutputCaching store | `FusionOutputCacheStore : IOutputCacheStore` using `RemoveByTagAsync`, `GetOrDefaultAsync<byte[]>`, `SetAsync` with `SetSize(value.Length)`; registered via `AddFusionOutputCache`. | `src/...AspNetCore.OutputCaching/FusionOutputCacheStore.cs`, `FusionOutputCacheServiceCollectionExtensions.cs`, `tests/WebAppTest/Program.cs` |

### 4.12 Other notable behaviors (not all in README)

- **Auto-Clone** (`EnableAutoClone`, default off): returns a clone of the cached value using the configured `IFusionCacheSerializer`; serialized bytes are computed once per memory entry and cached in-entry; requires a serializer (throws `InvalidOperationException` if missing); `SkipAutoCloneForImmutableObjects` (default true) skips clone for known immutable types (`FusionCacheEntryOptions.cs:490-496`, `FusionCacheOptions.cs:93,300`, `FusionCache.cs:1168-1228`, `docs/AutoClone.md:40-72`).
- **Per-entry cache-level bypass flags**: `SkipMemoryCacheRead/Write`, `SkipDistributedCacheRead/Write`, `SkipDistributedCacheReadWhenStale`, `SkipBackplaneNotifications`, `SkipDistributedLocker` (`FusionCacheEntryOptions.cs:348-509`).
- **Await vs background distributed operations**: `AllowBackgroundDistributedCacheOperations`/`AllowBackgroundBackplaneOperations` decide whether L2/backplane work runs in fire-and-forget; AutoRecovery compensates failures when awaited/monitored (`FusionCache_Async.cs:1286-1340`, `docs/BackgroundDistributedOperations.md`).
- **Incoherent option normalization** (e.g., `FailSafeMaxDuration < Duration` → Duration used; jitter handling; eager threshold bounds) logged at configurable level (`FusionCacheEntryOptions.cs:1015-1230`, `FusionCacheOptions.cs:508-512`).
- **Chaos package**: wrappers (`ChaosDistributedCache`, `ChaosBackplane`, `ChaosSerializer`, `ChaosMemoryCache`, `ChaosMemoryLocker`, `ChaosDistributedLocker`, `ChaosPlugin`, `ChaosBufferDistributedCache`, `ChaosBufferSerializer`) + `FusionCacheChaosUtils` to inject controlled faults/delays, used across ~12 test files (`src/ZiggyCreatures.FusionCache.Chaos/*.cs`, `tests/.../EagerRefreshLockLeakTests.cs`).
- **Memory backplane ConnectionId** is a static cross-instance registry (`MemoryBackplane.cs:14`), so it is process-wide and meant for tests/single-process.
- **FusionCache is `sealed`**; extensibility is via composition/interfaces/events, not inheritance (`FusionCache.cs:28`).

---

## 5. Packages, backends and dependencies

All 15 packages are in `src/`, version `2.10.0`, license MIT (`Directory.Build.props`). TFMs and third-party dependencies from each `.csproj`:

| Package (`ZiggyCreatures.FusionCache…`) | TFM(s) | External package deps (beyond project refs) | Role |
|---|---|---|---|
| *(core)* | `netstandard2.0;net8.0;net9.0;net10.0` | `Microsoft.Extensions.Caching.Memory 10.0.16`, `Microsoft.Extensions.ObjectPool 10.0.16`; for `netstandard2.0` only: `System.Diagnostics.DiagnosticSource 10.0.16`, `System.Threading.Tasks.Extensions 4.6.3`, `System.Collections.Immutable 10.0.16` | Core cache |
| `.Backplane.Memory` | `netstandard2.0` | none | In-memory backplane (testing) |
| `.Backplane.StackExchangeRedis` | `netstandard2.0;net8.0;net9.0;net10.0` | `StackExchange.Redis 3.4.35`, `System.Text.Json 10.0.16` | Redis pub/sub backplane |
| `.Serialization.SystemTextJson` | `netstandard2.0` | `System.Text.Json 10.0.16` | JSON serializer |
| `.Serialization.NewtonsoftJson` | `netstandard2.0` | `Newtonsoft.Json 13.0.4` | JSON serializer |
| `.Serialization.NeueccMessagePack` | `netstandard2.0;net7.0;net8.0;net10.0` | `MessagePack 3.1.12` | MessagePack serializer |
| `.Serialization.CysharpMemoryPack` | `netstandard2.1;net7.0;net8.0;net10.0` | `MemoryPack 1.22.0` | MemoryPack serializer (AOT tester uses it) |
| `.Serialization.ProtoBufNet` | `netstandard2.0` | `protobuf-net 3.4.40` | Protobuf serializer |
| `.Serialization.ServiceStackJson` | `netstandard2.0` | `ServiceStack.Text 8.5.2` | JSON serializer |
| `.Locking.AsyncKeyed` | `netstandard2.0;net8.0;net9.0;net10.0` | `AsyncKeyedLock 8.1.7` | Alternative memory lockers (`AsyncKeyedMemoryLocker`, `StripedAsyncKeyedMemoryLocker`) |
| `.Locking.Distributed.Memory` | `netstandard2.0` | none | In-memory distributed locker (testing) |
| `.Locking.Distributed.Redis` | `netstandard2.0` | `DistributedLock.Redis 1.1.1` (Medallion `RedisDistributedSynchronizationProvider`), `Microsoft.Bcl.AsyncInterfaces 10.0.16`; `AbandonTimeout` default 30 s | Redis distributed locker |
| `.OpenTelemetry` | `netstandard2.0` | `OpenTelemetry.Api 1.15.3` | Meter/Tracer provider wiring |
| `.Chaos` | `netstandard2.0` | none | Fault injection wrappers |
| `.AspNetCore.OutputCaching` | `net7.0;net8.0;net10.0` | `FrameworkReference Microsoft.AspNetCore.App` | ASP.NET Core output-cache store |

**Notes / discrepancies**

- README's "Packages" tables (`README.md:157-191`) list core, OpenTelemetry, Chaos, 6 serializers, 2 backplanes and 3 third-party metrics packages (`JoeShook.ZiggyCreatures.FusionCache.Metrics.*`), but **omit** the locking packages and `AspNetCore.OutputCaching`; the solution contains them.
- Core functionality's external dependency footprint is small: only `Microsoft.Extensions.Caching.Memory` and `Microsoft.Extensions.ObjectPool` (plus BCL polyfills on netstandard2.0). Everything distributed (L2, backplane, serializer, locker, telemetry exporter) is opt-in.
- `docs/CacheLevels.md` lists many community `IDistributedCache` implementations; **no L2 implementation ships in this repo** (Redis L2 is expected via `Microsoft.Extensions.Caching.StackExchangeRedis` etc., which is only a test dependency, not a shipped package).

---

## 6. Reliability, concurrency and edge-case analysis

### 6.1 Verified mechanisms

- **Double-checked locking + staleness comparison**: memory lock, L1 re-check, L2 freshness check against L1 timestamps, distributed lock with second L2 read, and a single writer path (`FusionCache_Async.cs:210-334`; sync mirror in `FusionCache_Sync.cs`).
- **Clock/timestamp discipline**: entries carry monotonic-ish `Timestamp` and `LogicalExpirationTimestamp`; `Clear` uses monotonic clock increases (`FusionCache_Async.cs:1258,1265`, csproj release note "switch to monotonic clocks for some checks / Clear() operations"). Backplane messages carry the timestamp so stale notifications are ignored (`BackplaneAccessor_Sync.cs:370-384`).
- **Fail-safe is layered**: stale memory entry, stale L2 entry, or `failSafeDefaultValue`; activation event + metric + log; entry marked stale and given `FailSafeThrottleDuration`. `TryActivateFailSafe` (`FusionCache.cs:360-421`).
- **L2 failures never break the call by default**: `ExecuteOperationAsync` catches non-cancellation exceptions, runs `ProcessError` (circuit breaker + log), returns `false` unless `ReThrowDistributedCacheExceptions` is set (`DistributedCacheAccessor_Async.cs:9-62`). Same pattern for backplane (`BackplaneAccessor_Sync.cs:143-163`).
- **Auto-recovery** is generic over L2/backplane implementations, dedupes by key, resolves conflicts with incoming backplane messages, and cleans expired entries (`AutoRecoveryService.cs`, `docs/AutoRecovery.md:11-52`).
- **Disposal hygiene**: tests track ArrayPool rentals (`tests/.../TrackingArrayPool.cs`, `BufferedL2Tests*`), lock leaks (`EagerRefreshLockLeakTests.cs`), double disposal of Redis connections (v2.10.0 release note in csproj).
- **Test suite themes** (files under `tests/ZiggyCreatures.FusionCache.Tests/`): L1 sync/async (~2,000 lines each), L1+L2 sync/async (~1,700-1,800 each), L1+L2+Backplane sync/async (~1,250-1,275 each), L1+Backplane, DependencyInjection (1,931 lines), AutoRecovery sync/async (~800 each), CacheStampede + `OtherLibs/` comparative stampede tests vs CacheManager, CacheTower, EasyCaching, Microsoft HybridCache, LazyCache, EagerRefreshLockLeak, Events, BufferedL2, Serialization (+ buffer path), Metrics, Logging, MemoryLocker, DistributedLocker, SimpleCircuitBreaker, InternalKeyPrefix, Plugins, RunUtils, AllocationTests, GeneralTests, FusionHybridCacheTests (L1 and L1L2, >2,000 lines). Dedicated helper doubles: `GatedDistributedCache`, `GatedBackplane`, `CallTrackingDistributedCache`, `ClockSkewBackplane`, `LimitedCharsDistributedCache/Backplane`, `FakeHttpEndpoint`, `ListLogger`, `MeterRecorder`. Test project pins `ThreadPoolMinThreads=1024` because stampede tests block up to ~1,000 threads (test csproj comment).
- **Test project references** all functional packages and competitor libraries for comparison; uses `xunit.v3 4.0.4`, `Microsoft.Extensions.Caching.Hybrid 11.1.0`, `Microsoft.Extensions.Caching.StackExchangeRedis 11.0.1`.

### 6.2 Inferences and risks (analyst judgement)

1. **Coherence is eventually consistent without a backplane.** Tag invalidation, Clear, and L1 copies rely on lazily checked timestamps or backplane messages; `docs/Tagging.md:148-176` recommends short `MemoryCacheDuration` when no backplane exists. With background backplane publishing (default) and fire-and-forget subscribe, invalidation is not synchronous even with a backplane.
2. **Client-assisted tags scale with read traffic, not write fan-out.** `RemoveByTag` is O(1) at write time but each tagged read checks each tag entry (L1 hit normally; L2 read on miss). An invalidation-heavy agent workload (frequent "flush all items for tenant/session") will make tag metadata hot and depend on `TagsDefaultEntryOptions` TTLs (L1 1 h / L2 24 h by default) — an invalidation older than those TTLs is forgotten, which is fine for expiration semantics but means tag tombstones are not durable beyond 24 h in L2.
3. **Stampede protection does not equal exactly-once.** LockTimeout defaults to infinite for memory lock, so a hung factory blocks all waiters for that key indefinitely unless `LockTimeout`/soft/hard timeouts are configured. Memory-lock waiters without fail-safe block until timeout. Distributed locking is best-effort and Redis-locker failures are swallowed by default (`ReThrowDistributedLockerExceptions=false`).
4. **Global mutable defaults** (`FusionCacheGlobalDefaults`) and static `MemoryBackplane` registry are process-wide state that can leak across tests/tenants.
5. **Wire compatibility**: envelope uses short `DataMember` names with additive fields and `EmitDefaultValue=false`; `v2` prefix/suffix namespacing isolates breaking formats, but there is no documented schema or migration tool. Mixed-version nodes with `DistributedCacheKeyModifierMode.None` or custom `InternalStrings` bypass the version isolation. *Risk*.
6. **Best-practices advisor** spawns a `Task.Run` with 1 s delay per cache instance at construction; benign but means constructing/disposing many caches in tests or short-lived lambdas produces background work/log noise.
7. **`docs/Options.md` drift**: `docs/Options.md:151` documents `AutoRecoveryDelay` default as `2s`, while source sets `5_000 ms` (`FusionCacheOptions.cs:101`). Other docs may similarly drift; source was treated as authoritative here.
8. **Release hygiene risk**: HEAD contains an unreleased fix for an EagerRefresh lock leak (commit "Fix for EagerRefresh lock leak + tests", 2026-12-20) that is not in tag `v2.10.0` (2026-11-20). Consumers pinned to NuGet 2.10.0 do not have that fix.

---

## 7. Performance and benchmark evidence

- **Benchmark project exists but no results are committed.** `benchmarks/ZiggyCreatures.FusionCache.Benchmarks/` targets `net10.0`, uses `BenchmarkDotNet 0.15.8`, in-process toolchain (`InProcessMemoryConfig`), and compares against CacheTower, EasyCaching, LazyCache, FastCache, Microsoft HybridCache. 21 files contain `[Benchmark]` methods:
  - Micro/miss/hit paths: `GetOrSetHitBenchmark` (sync/async, factory vs default value, event handler modes None/Sync/Background), `ReadPathBenchmark`, `MissPathsBenchmark`, `HappyPathBenchmark`, `ExecutionBenchmarkSync/Async`, `TagPrefixCheckBenchmark`.
  - Serialization: `SerializersBenchmark` (6 serializers), `BufferWriterExperiments`.
  - L2/backplane/locking: `DistributedPathsBenchmark`, `BufferedL2EndToEndBenchmark`, `BackplanePublishBenchmark`, `LockerComparisonBenchmark`, `AutoRecoveryOutageBenchmark`, `EagerRefreshBenchmark`.
  - Observability: `LoggingBenchmark`, `MetricsEndToEndBenchmark`, `MetricsTagsBenchmark`.
  - Comparisons against other libraries: `ParallelComparisonBenchmark`, `SequentialComparisonBenchmarkAsync/Sync`.
- **No published numbers in the repo**: searched `docs/` and `README.md` for "Benchmark", "ns/op", "BenchmarkDotNet.Artifacts" — only a passing mention in `docs/AGentleIntroduction.md`; no result tables, artifacts, or CI benchmark run were found. Performance claims ("optimized to minimize CPU usage and memory allocations", "handling billions of requests", "100M+ downloads", "used by Microsoft Data API Builder", "Google Open Source Award") are **[vendor claim]** from `README.md:32,44,137,365-369` and were not independently verified.
- **Allocation-conscious engineering visible in source** (verified): ArrayPool-backed buffered L2 path and `ArrayPoolBufferWriter`/`ReadOnlySequence` serializers; pooled semaphores in `RefCountedMemoryLocker`; `Microsoft.Extensions.ObjectPool` dependency; fast-path avoiding timeout machinery; `null` logger optimization; `MaybeValue<T>` avoiding double lookups; allocation tests (`tests/.../AllocationTests.cs`). No measured allocation figures in repo.

---

## 8. Licensing, compatibility, and support

- **License**: MIT (`LICENSE.md`, `Directory.Build.props: PackageLicenseExpression=MIT`). All packages live in this repo under the same licence. Third-party library licences are **not** vendored or declared in-repo and were not fetched here; they must be checked on NuGet before shipping. Of note: the six serializer packages pull third-party serializers, and `FusionCache.Serialization.ServiceStackJson` depends on `ServiceStack.Text 8.5.2`, whose licence terms are not stated anywhere in this repository — treat it as requiring explicit legal review. The core package's only dependencies are Microsoft `Microsoft.Extensions.*` packages plus BCL polyfills on `netstandard2.0`.
- **Platforms**: core `netstandard2.0` covers .NET Framework 4.6.1+ (README recommends 4.7.2+), .NET Core 2+, .NET 5-10, Mono (`README.md:349-353`); optimized TFMs for net8/9/10. Satellite packages vary: MemoryPack needs `netstandard2.1`/net7+; OutputCaching needs `net7.0+`; Redis backplane and AsyncKeyed offer netstandard2.0 + net8/9/10.
- **AOT/trimming**: core declares `IsAotCompatible` for net6.0+; AOT tester exercises core + MemoryPack. Serializer packages using reflection-based serializers (Newtonsoft, System.Text.Json without source-gen, protobuf-net, ServiceStack) are not claimed AOT-safe; System.Text.Json options are pass-through (`JsonSerializerOptions`), so source generation is the caller's choice. *Inference from csproj + serializer source.*
- **Docs quality**: 47-file docs set (~6,800 lines) plus 905-line step-by-step guide, diagrams, simulator project, plugin sample. Comprehensive for .NET developers; weak on AOT, security/tenancy, capacity planning and wire-format specification.

---

## 9. Non-features, gaps and limitations relevant to AI-agent caching

### 9.1 Explicitly searched-for and **not found**

Searched all of `src/`, `docs/`, `README.md` (case-insensitive, C# and Markdown) for: `semantic`, `vector`, `embedding`, `MCP`, `LLM`, `agent`, `prompt`, `token count`, `cost-aware`, `sliding expiration`, `compression`, `sqlite`, `disk cache`, `persist`. Results:

- **No semantic / vector / embedding / similarity cache**: zero hits in source; only unrelated word "semantic conventions" in `docs/OpenTelemetry.md:27`. Everything is exact-string-key lookup (`string key`). No fuzzy matching, no HNSW/vector store, no embedding provider abstraction, no reranking/threshold.
- **No token counting, cost accounting, budget, TTL-by-cost or usage telemetry**: zero hits; metrics are cache-operation counters only (`Metrics.cs`).
- **No LLM / prompt / conversation awareness**: no message types, no prompt-hash helpers, no streaming support, no provider integrations (OpenAI/Anthropic/etc.), no "tool result" abstractions.
- **No MCP server/client, agent tool API, or A2A surface**: zero hits. Only a standard .NET library API.
- **No built-in disk / persistent L1.5 cache**: `docs/DiskCache.md:11,52` *recommends a third-party* `IDistributedCache` (`NeoSmart.Caching.Sqlite` / SqliteCache). No SQLite/file code in `src/`.
- **No sliding expiration** (`docs/Comparison.md:75,99`).
- **No built-in compression** (`docs/MicrosoftHybridCache.md:106-108` lists "serialization compression (not there yet in FusionCache, but already working on it)"). Only optional external wrappers or serializer-level compression.
- **No regions/multi-key atomic operations, no key enumeration/scan/tag listing, no public TryUpdate/CAS/versioned update API**: public `IFusionCache` surface (`IFusionCache.cs:13-421`) has only the methods catalogued in §4.1; no `GetKeys`, `TryUpdate`, `CompareExchange`, `Increment`.
- **No first-class multi-tenancy**: isolation relies on key prefixes / separate caches / separate backends (§4.6).
- **No built-in membership/eviction policy**: capacity relies on the injected `IMemoryCache` `SizeLimit`; L2 eviction relies on the backend. No LFU/LRU/TinyLFU logic in this repo.
- **No built-in statistics/metrics plugin**: shipped `OpenTelemetry` package wires the built-in `Meter`s/`ActivitySource`s; richer metrics are third-party (`JoeShook.ZiggyCreatures.FusionCache.Metrics.*`, listed `README.md:185-191`).
- **No request-scoped/ambient cache or HTTP response-caching middleware beyond the OutputCaching store adapter** (`src/...AspNetCore.OutputCaching/`), which is a thin `IOutputCacheStore`.

### 9.2 Non-features / constraints by design

- **Delayed/periodic refresh is usage-triggered only**: eager refresh only fires if a request arrives in the threshold window (`docs/EagerRefresh.md:27-33`). No background poller or warm-up scheduler; agent workloads with sparse access get no proactive refresh.
- **Distributed stampede protection requires an external locker** (Redis package or in-memory test locker); without it each node may run its own factory (`docs/CacheStampede.md:97-130`).
- **Tag invalidation is passive**: invalidation is applied when an entry is next read (or by backplane on L1s that already hold it); there is no server-side tag index and no active sweep. Removing by tag cannot be enumerated or audited.
- **Backplane-only mode is fragile** by the project's own docs (`docs/Backplane.md:383-403`).
- **Single L2 slot**: only one `IDistributedCache` instance per `IFusionCache` (`SetupDistributedCache` replaces; `DistributedCacheAccessor` holds one `_cache`). No tiered L2/L3 chain, no read-through preference across multiple distributed backends (would need a composite `IDistributedCache` built by the user).
- **No per-key consistency with external writers**: direct writes to L2 or the database are not observed unless notified; backplane has no way to signal an external change (`docs/Backplane.md:383-403`).
- **`GetOrSet` factory is the only locking scope**: there is no "stale-while-revalidate" flag other than EagerRefresh/fail-safe; no per-key concurrency limiter or bulkhead.

### 9.3 Fit assessment for an AI-agent hybrid cache (inference)

- **Reusable pieces**: exact-key L1+L2 orchestration, fail-safe stale-on-error, soft/hard timeouts with background completion, eager refresh, event/metric/trace hooks, DI/named caches, tags for "invalidate all entries of session/tenant", and a serializer-agnostic envelope that could carry arbitrary serialized payloads (e.g., JSON tool outputs or compressed blobs if the caller wraps a compressing serializer).
- **Missing for agent-native needs**: semantic retrieval (needs external embedding index), token/cost accounting (needs wrapper layer around values/entries, e.g., store token counts in values and use tag/prefix conventions), prompt normalization/versioning (caller responsibility via key naming and tags), disk persistence on single node (needs SQLite `IDistributedCache` or custom L2), budgeted eviction by token cost (would require custom `IMemoryCache` with `Size` set to token cost — technically possible because `Size` is caller-defined `long?`, but no built-in policy), and streaming/partial cache entries.
- **Bottom line**: viable infrastructure substrate for a .NET "hybrid cache for agents"; not an agent cache product. Any evaluation should plan a thin domain layer for semantic keys, cost-aware sizing (via `Size`), tenancy prefixes, compression, and observability dashboards on top of FusionCache's meters/events.

---

## 10. Maintenance snapshot

### 10.1 Git observations (actually observed)

- Remote: `https://github.com/ZiggyCreatures/FusionCache.git`; default branch `main`.
- HEAD `413ffa0da55824c25e0ac8e449d9182ad6b66140`, dated `2026-12-20 21:07:40 +0100`, subject "Fix for EagerRefresh lock leak + tests", author Jody Donetti. **Age: 2 days** (as of 2026-12-22).
- Latest tag `v2.10.0` → `a93a9ba35f98e28ef57303e9f0bf3c8a8fc7fb79`, dated `2026-11-20 19:26:28 +0100`, subject "v2.10.0". **Age: 32 days**.
- HEAD is after `v2.10.0`; commit count between them cannot be determined from the shallow clone. Package version in csproj remains `2.10.0`, so HEAD contains post-release fixes not yet versioned.
- 69 tags exist remotely, spanning `v0.1.0` (earliest) through `v2.10.0`, including preview tags — evidence of long-lived, iteratively released project (v0.1.0 series, v0.9–0.26, v1.x, v2.x).
- Core csproj release notes for 2.10.0 (observed): fix potential double disposal of Redis connection; perf: ordinal string comparison for cache key checks; internal string validations; monotonic clocks for some checks and Clear() operations; dependency updates. `Backplane.StackExchangeRedis` note: fix potential double disposal of underlying Redis connection.
- Single-maintainer signal: every commit/ref we could inspect (HEAD and `v2.10.0`) is authored by Jody Donetti. Shallow clone prevents broader author statistics; README and package metadata name Jody Donetti as author/owner.

### 10.2 Package/release list (observed in solution and csproj, all version 2.10.0)

1. `ZiggyCreatures.FusionCache` (core)
2. `ZiggyCreatures.FusionCache.OpenTelemetry`
3. `ZiggyCreatures.FusionCache.Chaos`
4. `ZiggyCreatures.FusionCache.AspNetCore.OutputCaching`
5. `ZiggyCreatures.FusionCache.Backplane.Memory`
6. `ZiggyCreatures.FusionCache.Backplane.StackExchangeRedis`
7. `ZiggyCreatures.FusionCache.Locking.AsyncKeyed`
8. `ZiggyCreatures.FusionCache.Locking.Distributed.Memory`
9. `ZiggyCreatures.FusionCache.Locking.Distributed.Redis`
10. `ZiggyCreatures.FusionCache.Serialization.SystemTextJson`
11. `ZiggyCreatures.FusionCache.Serialization.NewtonsoftJson`
12. `ZiggyCreatures.FusionCache.Serialization.NeueccMessagePack`
13. `ZiggyCreatures.FusionCache.Serialization.CysharpMemoryPack`
14. `ZiggyCreatures.FusionCache.Serialization.ProtoBufNet`
15. `ZiggyCreatures.FusionCache.Serialization.ServiceStackJson`

### 10.3 Project health signals

- **Positive**: recent commits and releases; 15 coherent packages with package validation baseline versions (`PackageValidationBaselineVersion 2.5.0`/`2.9.0`); strong analyzers+warnings-as-errors; large test suite including fault injection (`Chaos`) and alloc/lock-leak regression tests; CodeQL workflow; CI workflow; extensive documentation; AOT tester.
- **Watch items**: single maintainer; CI runs only `dotnet test` on Ubuntu (no Windows/.NET Framework leg, no benchmark regression gate, no coverage gate); docs have known drift (`AutoRecoveryDelay`); README package table lags packages; ServiceStack.Text licensing needs separate verification; `README.md` popularity/adoption claims are unverified; suite cannot be run here (no build executed).

---

## 11. Source index (key files read)

| Area | Files |
|---|---|
| Public API | `src/ZiggyCreatures.FusionCache/IFusionCache.cs`, `FusionCacheExtMethods*.cs`, `MaybeValue.cs`, `FusionCacheFactoryExecutionContext.cs`, `FusionCacheEntryOptionsProvider.cs` |
| Core implementation | `src/ZiggyCreatures.FusionCache/FusionCache.cs`, `FusionCache_Sync.cs`, `FusionCache_Async.cs`, `Internals/FusionCacheInternalUtils.cs`, `Internals/RunUtils.cs` |
| Options | `FusionCacheOptions.cs`, `FusionCacheEntryOptions.cs`, `FusionCacheGlobalDefaults.cs`, `FusionCacheInternalStrings.cs`, `CacheKeyModifierMode.cs`, `RemoveByTagBehavior.cs` |
| Levels | `Internals/Memory/MemoryCacheAccessor.cs`, `FusionCacheMemoryEntry.cs`, `Internals/Distributed/DistributedCacheAccessor*.cs`, `FusionCacheDistributedEntry.cs`, `FusionCacheEntryMetadata.cs`, `Serialization/IFusionCacheSerializer.cs`, `IBufferFusionCacheSerializer.cs` |
| Backplane / auto-recovery | `Backplane/*.cs`, `Internals/Backplane/BackplaneAccessor*.cs`, `Internals/AutoRecovery/AutoRecoveryService.cs`, `AutoRecoveryItem.cs` |
| Locking | `Locking/*.cs`, `Locking/Distributed/IFusionCacheDistributedLocker.cs`, `Internals/DistributeLocker/*.cs`, satellite locking projects |
| Observability / events | `Events/*.cs`, `Internals/Diagnostics/{Activities,Metrics,Tags,CacheLevelKind}.cs`, `FusionCacheDiagnostics.cs`, `Internals/SimpleCircuitBreaker.cs`, `src/ZiggyCreatures.FusionCache.OpenTelemetry/*` |
| DI / builder | `FusionCacheServiceCollectionExtensions.cs`, `IFusionCacheBuilder.cs`, `FusionCacheBuilderExtMethods.cs`, `Internals/Builder/*.cs`, `Internals/Provider/*.cs`, `NullObjects/NullFusionCache.cs` |
| Integrations | `MicrosoftHybridCache/FusionHybridCache.cs`, `src/ZiggyCreatures.FusionCache.AspNetCore.OutputCaching/*` |
| Satellite packages | `src/ZiggyCreatures.FusionCache.Backplane.*`, `.Serialization.*`, `.Locking.*`, `.Chaos/*` |
| Docs | `README.md`, `docs/README.md`, `docs/Options.md`, `docs/CoreMethods.md`, `docs/CacheLevels.md`, `docs/Backplane.md`, `docs/Tagging.md`, `docs/Clear.md`, `docs/FailSafe.md`, `docs/Timeouts.md`, `docs/EagerRefresh.md`, `docs/ConditionalRefresh.md`, `docs/AdaptiveCaching.md`, `docs/AutoClone.md`, `docs/AutoRecovery.md`, `docs/CacheStampede.md`, `docs/NamedCaches.md`, `docs/DependencyInjection.md`, `docs/Plugins.md`, `docs/PluginSample.md`, `docs/OpenTelemetry.md`, `docs/MicrosoftHybridCache.md`, `docs/Comparison.md`, `docs/DiskCache.md`, `docs/BackgroundDistributedOperations.md`, `docs/Simulator.md`, `docs/Logging.md`, `docs/Events.md` |
| Tests / benches / samples | `tests/ZiggyCreatures.FusionCache.Tests/**` (themes in §4.6/§6.1), `tests/ZiggyCreatures.FusionCache.Simulator/Program.cs`, `tests/ZiggyCreatures.FusionCache.Playground/Scenarios/*`, `tests/AOTTester/*`, `tests/WebAppTest/*`, `tests/SerializerPayloadGenerator/Program.cs`, `benchmarks/ZiggyCreatures.FusionCache.Benchmarks/*` |
| Build / CI / meta | `LICENSE.md`, `Directory.Build.props`, `global.json`, `ZiggyCreatures.FusionCache.slnx`, `src/*/*.csproj`, `.github/workflows/ci.yml`, `.github/workflows/codeql-analysis.yml` |

### Search log for "not present" claims

- `grep -rniE "semantic|vector|embedding|MCP|LLM|cost.?aware|prompt" src docs README.md --include='*.cs' --include='*.md'` → only `docs/OpenTelemetry.md:27` ("semantic conventions") and unrelated matches in `src/.../FusionCache.cs`, `FusionCache_Async.cs`, `FusionCache_Sync.cs`, `Internals/FusionCacheInternalUtils.cs`, `NullObjects/NullMemoryLocker.cs` (the word "vector" in comments about arrays/collections, not embeddings); no embedding/vector/semantic cache code.
- `grep -rniE "\bAOT\b|trimming|PublishTrimmed|IsAotCompatible"` → only csproj `IsAotCompatible` + an unrelated comment in `ArrayPoolBufferWriter.cs:14`.
- `grep -rniE "ns/op|BenchmarkDotNet.Artifacts|Mean.*Error" --include='*.md' .` → no committed benchmark results.
- `grep -rnE "GetOrSet(Async)?\(" src/ZiggyCreatures.FusionCache/*.cs | grep -v "<" | grep -v "///"` → zero non-generic overloads.
- `grep -rniE "sliding" src docs tests` → only `docs/Comparison.md:75,99` (unsupported), `InnerCacheMemoryLocker.cs`, `MemoryDistributedLocker.cs` (comment context).
- `grep -rn "Benchmark" docs README.md` → only a passing mention in `docs/AGentleIntroduction.md`.

### Analysis limitations

- Repository cloned with `--depth 1`; history, contributor distribution, commit frequency and release notes prior to 2.10.0 were not inspected.
- No `dotnet build`/`dotnet test` was run; test counts are attribute counts, not executed test results.
- Third-party licence details beyond the repo's own declared dependencies were not fetched from NuGet.
