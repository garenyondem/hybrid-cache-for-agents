# EasyCaching — Technical Due-Diligence Report

- **Prepared:** 2026-12-22
- **Repository:** `https://github.com/dotnetcore/EasyCaching.git`, default branch `dev`, analyzed commit `0ce6bd0628e431463aa22d0fe8f503e2cfa32346` (2025-03-17)
- **Method:** static review of primary sources (source, docs, tests, project files, samples, CI, git metadata) plus NuGet registration metadata (`api.nuget.org`). **No build, test run, or benchmark was executed for this report.**
- **Conventions:** all paths are repo-relative at the analyzed commit. `[V]` = directly verified in source/docs/metadata. `[I]` = inference from code or general platform behavior, not executed.

---

## 1. Summary

- EasyCaching is a general-purpose .NET caching library (MIT). Its core is a provider abstraction (`IEasyCachingProviderBase` / `IEasyCachingProvider`) implemented by **8 cache providers** (InMemory, Redis on StackExchange.Redis, Redis on CSRedis, Memcached, SQLite, LiteDB, Disk, FasterKv), plus a **HybridCachingProvider** that composes one local provider + one distributed provider + an optional message bus. `[V]`
- Supporting packages: **6 bus backends** (Redis, CSRedis, RabbitMQ, RabbitMQ Stream, Confluent Kafka, ZooKeeper), **5 serializers** (Newtonsoft.Json, System.Text.Json, MessagePack, Protobuf, MemoryPack), **2 AOP interceptors** (AspectCore, Castle/Autofac), a **response-caching middleware**, an **IDistributedCache adapter for Redis**, and a **distributed-lock abstraction** (in-memory, Redis, CSRedis, Memcached). `[V]`
- The hybrid provider is **read-through L1→L2 with TTL copy-back and write-through L1+L2, plus invalidation-only coherence**: after `Set`, `Remove`, `SetAll`, `RemoveAll`, `RemoveByPrefix`, `RemoveByPattern`, or a successful `TrySet`, it publishes an `EasyCachingMessage` on a bus topic; other nodes remove or prefix/pattern-remove their local entries (self-messages are ignored by node id). There is no version/epoch check on read. `[V]`
- For an **AI-agent cache** use case, the library offers generic string-keyed, absolute-TTL value caching with bulk/prefix operations, process/zone locks, and DI. It has **no token/cost awareness, no semantic/vector/embedding search, no conversation or message model, no tool/MCP API, and no cost-based eviction**. It is a building block, not an agent-memory system. `[V]`
- The hybrid failure mode is **fail-open-as-miss, not fail-safe-to-L1**: with the default `ThrowIfDistributedCacheError = false`, if the distributed `Get` throws, the provider logs and returns `CacheValue<T>.NoValue` — even for `Get(key, dataRetriever, ttl)`, where the retriever is **not** invoked. `Exists` does fall back to the local cache. `[V]`
- Bus publication is **best-effort**: Polly retry (`BusRetryCount`, default 3, backoff `2^(attempt-1)` s) wrapped in a fallback that swallows the exception. The constructor comments "Circuit Breaker may be more better"; none is implemented. Initial subscription is fire-and-forget (`_ = SubscribeAsync()`). `[V]`
- Default TTL semantics are surprising for precise workloads: when `MaxRdSecond > 0` (default **120 s**), `Set`/`TrySet` in InMemory, Redis and Memcached and `Set`/`SetAll`/`TrySet` in CSRedis add a random jitter of 1–119 s, so a requested 60 s TTL can live ~180 s. SQLite and LiteDB contain the same code but **it is a no-op** because `expiration.Add(...)` discards its result (immutable `TimeSpan`); Disk and the bulk/`TrySet` paths of InMemory/Redis do not apply jitter at all. `[V]`
- The Redis bus resolves a serializer named `"binary"` by default (`EasyCachingConstValue.DefaultSerializerName`), but the binary serializer was removed in v1.7.0. Unless `SerializerName` is set or a serializer is registered under the name `"binary"`, bus construction fails. The hybrid docs warn "do not forget to set the SerializerName for the bus here !!". `[V]`
- **Maintenance is effectively dormant.** NuGet shows latest stable **1.9.2** for all core packages (published 2023-10-31); `build/version.props` at HEAD says 1.9.4 but the only 1.9.4 artifacts on NuGet are `1.9.4-alpha20250317014249` prereleases published 2025-03-17, matching the HEAD commit. As of 2026-12-22: latest stable is ~3.1 years old, last commit ~1.8 years old. `[V]`
- Tests are xUnit with base contract suites pulled from the external NuGet `EasyCaching.BaseTest 1.9.4`; integration tests require live Redis/Memcached. 220 `[Fact]`/`[Theory]` declarations exist in-repo; 5 are skipped, including the only multi-client hybrid invalidation test (`[Fact(Skip = "Delay")]`). Benchmarks exist (BenchmarkDotNet, net8.0) but no checked-in results. `[V]`

---

## 2. Repo snapshot

| Item | Value | Evidence |
|---|---|---|
| Origin URL | `https://github.com/dotnetcore/EasyCaching.git` | `git remote -v` |
| Default branch | `dev` (`refs/heads/dev`) | `git ls-remote --symref origin HEAD` |
| HEAD SHA | `0ce6bd0628e431463aa22d0fe8f503e2cfa32346` | `git rev-parse HEAD` |
| HEAD commit | 2025-03-17 09:41:52 +0800 — "update action due to out of data version (#565)" | `git log -1` |
| Tags observed | 39 tags; latest `v1.9.2` (2023-10-31), previous `v1.9.1` (2023-09-08), `v1.9.0` (2023-02-26) | fetched `refs/tags/*` |
| Version in `dev` | 1.9.4 for all 25 packable projects | `build/version.props:3-27` |
| License | MIT, "Copyright (c) .NET Core Community and Contributors" | `LICENSE:1-3`; `<PackageLicenseFile>LICENSE</PackageLicenseFile>` in all csproj files |
| Local clone | `C:\Users\garen\AppData\Local\Temp\opencode\easycaching` (shallow; last 40 commits visible) | — |
| Solution size | 40 `Project(...)` entries in `EasyCaching.sln`: 33 `.csproj` (25 packable libraries, 5 samples, 2 test projects, 1 build project) + 7 solution folders | `EasyCaching.sln`; `build/BuildScript.cs:46` packs `src/*/*.csproj` |
| C# source count | 310 `.cs` files repo-wide (src + bus + serialization + interceptor + extensions + test) | `find . -name "*.cs"` |

**Layout**

- `src/` — 11 packages: Core, InMemory, Redis, CSRedis, Memcached, SQLite, LiteDB, Disk, FasterKv, HybridCache, ResponseCaching
- `bus/` — 6 packages: Redis, CSRedis, RabbitMQ, RabbitMQStream, ConfluentKafka, Zookeeper
- `serialization/` — 5 packages: Json, SystemTextJson, MessagePack, Protobuf, MemoryPack
- `interceptor/` — 2 packages: AspectCore, Castle
- `extensions/Microsoft.Extensions.Caching.EasyCachingLib` — `IDistributedCache` adapter for Redis (not in the README package table)
- `sample/` — 5 net8.0 samples (ConsoleApp, Providers, Interceptors, Locks, ResponseCaching); **none relate to AI agents**
- `test/` — `EasyCaching.UnitTests` (net8.0) and `EasyCaching.PerformanceTests` (BenchmarkDotNet, net8.0)
- `docs/` — 28 Markdown files + `mkdocs.yml`; `tools/` — Redis configs and memcached test files; `build/` — `BuildScript.cs`, version/release-note props

---

## 3. Architecture

### 3.1 Abstractions and layering

- `IEasyCachingProviderBase` (`src/EasyCaching.Core/IEasyCachingProviderBase.cs:8-190`) defines the common surface: `Name`; `Set<T>/SetAsync`; `Get<T>/GetAsync` (key only, and key + `dataRetriever` + `TimeSpan`); `Remove/RemoveAsync`; `Exists/ExistsAsync`; `TrySet/TrySetAsync`; `SetAll/SetAllAsync(IDictionary)`; `RemoveAll/RemoveAllAsync`; `RemoveByPrefix(Async)`; `RemoveByPattern(Async)`; `GetAsync(string, Type)`. Async methods take an optional `CancellationToken` (default `default`).
- `IEasyCachingProvider : IEasyCachingProviderBase` (`src/EasyCaching.Core/IEasyCachingProvider.cs:11-144`) adds `IsDistributedCache`, `UseLock`, `GetAllKeysByPrefix(Async)`, `GetAll(Async)`, `GetByPrefix(Async)`, `GetCount(Async)(prefix="")`, `Flush(Async)`, `MaxRdSecond`, `CachingProviderType`, `CacheStats`, `GetExpiration(Async)`, `GetProviderInfo()`, `Database`. **There is no `Refresh` method** (removed; see `docs/Features.md:8`).
- `IHybridCachingProvider : IEasyCachingProviderBase` is an empty marker interface (`src/EasyCaching.Core/IHybridCachingProvider.cs:10-12`). The concrete `HybridCachingProvider` exposes only a subset of the base surface (see §3.3).
- `EasyCachingAbstractProvider` (`src/EasyCaching.Core/EasyCachingAbstractProvider.cs:14`) is the template-method base: public operations wrap abstract `Base*` methods with `DiagnosticListener` before/after/error events (`EasyCachingAbstractProvider.cs:16-17, 82-106`). The `Base*` names are public abstract members, so they are also part of the public API surface of each provider (e.g., `BaseSet`, `BaseGet`).
- `IRedisCachingProvider` (`src/EasyCaching.Core/IRedisCachingProvider.cs:13-...`) is a separate, large Redis-native API implemented by both `DefaultRedisCachingProvider` and `DefaultCSRedisCachingProvider`: regions **Keys, String, Hashes, List, Set, Sorted Set, Hyperloglog, Geo** (about 70 method declarations; sync and async variants). Sample members: `KeyDel/KeyExpire/KeyPersist/KeyCopy/TTL/SearchKeys/Eval`, `IncrBy/IncrByFloat/StringSet/StringGet/StringLen`, hash/list/set/sorted-set commands.
- Bus abstraction: `IEasyCachingBus : IEasyCachingPublisher, IEasyCachingSubscriber` with `Publish(Async)(topic, EasyCachingMessage)` and `Subscribe(Async)(topic, Action<EasyCachingMessage>, reconnectAction)` (`src/EasyCaching.Core/Bus/IEasyCachingBus.cs:6-13`, `IEasyCachingPublisher.cs:9-26`, `IEasyCachingSubscriber.cs:10-28`). `EasyCachingMessage` carries `Id` (sender node id), `CacheKeys[]`, `IsPrefix`, `IsPattern` (`Bus/EasyCachingMessage.cs:8-34`). `EasyCachingAbstractBus` wraps `BasePublish/BaseSubscribe/BaseOnMessage/BaseOnReconnect` with diagnostics (`EasyCachingAbstractBus.cs:10-124`). `NullEasyCachingBus.Instance` is a no-op default (`Bus/NullEasyCachingBus.cs:10-74`).
- Serialization abstraction: `IEasyCachingSerializer` with `Name`, `Serialize<T>`, `Deserialize<T>`, `Deserialize(bytes, Type)`, `SerializeObject(object)`, `DeserializeObject(ArraySegment<byte>)` (`src/EasyCaching.Core/Serialization/IEasyCachingSerializer.cs:8-53`).
- Provider kinds are enumerated in `CachingProviderType` (`InMemory, Memcached, Redis, SQLite, Disk, Ext1, Ext2, LiteDB, FasterKv`) (`src/EasyCaching.Core/Internal/CachingProviderType.cs:6-17`).

### 3.2 Options, DI, and named instances

- Registration entry point: `services.AddEasyCaching(options => { ... })` (`src/EasyCaching.Core/Configurations/EasyCachingServiceCollectionExtensions.cs:18-32`). It runs the `setupAction` on an `EasyCachingOptions`, calls `AddServices(services)` on every registered `IEasyCachingOptionsExtension`, and registers the options object as a singleton (`Configurations/EasyCachingOptions.cs:22-33`). There is no `app.UseEasyCaching()` pipeline hook (commented out in `EasyCachingApplicationBuliderExtensions.cs:8-28`).
- Every provider package exposes `UseXxx(Action<XxxOptions>, string name = <DefaultName>)` and `UseXxx(IConfiguration, string name, string sectionName)` overloads; config sections are `easycaching:*` constants in `Internal/EasyCachingConstValue.cs:11-126` (e.g., `easycaching:redis`, `easycaching:inmemory`, `easycaching:hybrid`). Options are bound with `services.Configure(name, configure)` and resolved by name via `IOptionsMonitor<T>.Get(name)` (e.g., `src/EasyCaching.Redis/Configurations/RedisOptionsExtension.cs:48-70`).
- **Named instances:** each `UseXxx(..., name)` registers another singleton `IEasyCachingProvider` (and `IRedisCachingProvider` for Redis-family providers) whose `Name` is the instance name. `DefaultEasyCachingProviderFactory` resolves by case-insensitive name (`ProviderFactory/DefaultEasyCachingProviderFactory.cs:25-45`) and throws `ArgumentException` when not found. `IHybridProviderFactory` does the same for hybrid instances (`ProviderFactory/DefaultHybridProviderFactory.cs:10-29`). The last-registered concrete `IEasyCachingProvider` also wins for direct `IEasyCachingProvider` injection (standard MS DI behavior). `[V]`/`[I]`
- Initial `IEasyCachingProviderFactory` is registered with `TryAddSingleton` by each provider extension; serializers are registered as multiple `IEasyCachingSerializer` singletons with a `Name` (e.g., `serialization/EasyCaching.Serialization.MessagePack/Configurations/MessagePackOptionsExtension.cs:39-53`).
- `BaseProviderOptions` shared by all provider options (`src/EasyCaching.Core/Configurations/BaseProviderOptions.cs:6-48`):
  - `MaxRdSecond = 120` — random seconds added to expiration "mainly for preventing Cache Crash"
  - `EnableLogging = false`
  - `SleepMs = 300`, `LockMs = 5000` — mutex-key wait and lock lifetime
  - `SerializerName = null` — "Mainly for distributed cache"
  - `CacheNulls = true` (changed to true by commit `2c78256`, 2023-11-20; `ProviderInfo` still defaults `false` at `Internal/ProviderInfo.cs:48`)
- Serializer selection is **provider-instance-name based**, not a global default: providers compute `serName = string.IsNullOrWhiteSpace(options.SerializerName) ? <provider name> : options.SerializerName` and look up a serializer with that exact `Name`, throwing `EasyCachingNotFoundException` if missing (`src/EasyCaching.Redis/DefaultRedisCachingProvider.cs:111-114`; same pattern in Disk `DefaultDiskCachingProvider.cs:80-82`, CSRedis `DefaultCSRedisCachingProvider.cs:96`, FasterKv `DefaultFasterKvCachingProvider.cs:82`). In practice the common pattern is `UseRedis(..., "myredis").WithJson("myredis")` or setting `SerializerName` (`docs/Hybrid.md:37-47`). Memcached falls back to a serializer named `"binary"` when no name matches (`Configurations/EasyCachingTranscoder.cs:31-43`). `[V]`
- **SQLite and LiteDB ignore `IEasyCachingSerializer` entirely** and use `Newtonsoft.Json.JsonConvert` directly (`src/EasyCaching.SQLite/DefaultSQLiteCachingProvider.cs:169,221,274,318,406`; `src/EasyCaching.LiteDB/DefaultLiteDBCachingProvider.cs:144,179,227,299,342,425`), even though both package dependencies include `Newtonsoft.Json`. `[V]`

### 3.3 Hybrid composition (`HybridCachingProvider`)

`src/EasyCaching.HybridCache/HybridCachingProvider.cs` (1002 lines, `partial` not used) implements `IHybridCachingProvider` directly (not via `EasyCachingAbstractProvider`).

- **Construction** (`:67-118`): takes `name`, `HybridCachingOptions`, `IEasyCachingProviderFactory`, optional `IEasyCachingBus` (defaults to `NullEasyCachingBus.Instance`), optional `ILoggerFactory`. Resolves `_localCache = factory.GetCachingProvider(LocalCacheProviderName)` and throws `NotFoundCachingProviderException` if it reports `IsDistributedCache == true`; resolves `_distributedCache = factory.GetCachingProvider(DistributedCacheProviderName)` and throws if it reports `IsDistributedCache == false` (`:84-93`). `TopicName` must be non-empty (`:80`). A per-instance node id `_cacheId = Guid.NewGuid().ToString("N")` is generated (`:98`).
- **Subscription**: `_ = SubscribeAsync()` in the constructor (`:96`), which calls `_bus.SubscribeAsync(TopicName, OnMessage, OnReconnect)` (`:124-127`). Fire-and-forget; no await, no retry, no error surface. `[V]`
- **Retry policies** (Polly 7.2.0): `retryAsyncPolicy`/`retryPolicy` retry any exception `BusRetryCount` times (default 3) with `2^(attempt-1)` second waits; `fallbackPolicy`/`fallbackAsyncPolicy` swallow remaining exceptions; wrapped as `_busSyncWrap`/`_busAsyncWrap` (`:103-117`). Used only around `_bus.Publish/PublishAsync`. `HybridCachingOptions` (`src/EasyCaching.HybridCache/Configurations/HybridCachingOptions.cs`): `TopicName` (`:9`), `EnableLogging=false` (`:16`), `ThrowIfDistributedCacheError=false` (`:22`), `LocalCacheProviderName` (`:27`), `DistributedCacheProviderName` (`:32`), `DefaultExpirationForTtlFailed=60` (`:37`), `BusRetryCount=3` (`:45`), `FlushLocalCacheOnBusReconnection=false` (`:53`).
- **DI**: `UseHybrid(Action<HybridCachingOptions>, name = "DefaultHybrid")` and `UseHybrid(IConfiguration, name, sectionName = "easycaching:hybrid")` (`src/EasyCaching.HybridCache/Configurations/EasyCachingOptionsExtensions.cs:20-61`). `HybridCacheOptionsExtension` registers `IHybridProviderFactory` (`TryAdd`) and one singleton `IHybridCachingProvider` whose factory resolves the single registered `IEasyCachingBus` via `x.GetService<IEasyCachingBus>()` (`Configurations/HybridCacheOptionsExtension.cs:35-53`). `[V]`
- **Public API actually implemented** (21 members, grep of `public` methods): `Exists(Async)`, `Get<T>(key)`, `GetAsync<T>(key)`, `GetAsync(key, Type)`, `Get<T>(key, dataRetriever, ttl)`, `GetAsync<T>(key, dataRetriever, ttl)`, `Set(Async)`, `TrySet(Async)`, `SetAll(Async)`, `Remove(Async)`, `RemoveAll(Async)`, `RemoveByPrefix(Async)`, `RemoveByPattern(Async)`. **Not implemented on hybrid:** `Flush`, `GetCount`, `GetByPrefix`, `GetAll`, `GetAllKeysByPrefix`, `GetExpiration`, `GetProviderInfo`, `CacheStats`, `UseLock`, `IsDistributedCache`, `MaxRdSecond`, `Database`. `GetExpiration(Async)` exist only as **private** helpers (`:920-960`). `[V]`

**Read path (L1 → L2 → backfill)** — `Get<T>(key)` (`:255-295`), `GetAsync<T>(key)` (`:304-343`):

1. `_localCache.Get<T>(key)`; on hit return immediately. No TTL/version check against L2.
2. On miss, try `_distributedCache.Get<T>(key)`; on exception: log (`LogMessage`, only when `EnableLogging`), rethrow only if `ThrowIfDistributedCacheError`, otherwise continue with the default `cacheValue` (`NoValue`).
3. On L2 hit: `ts = GetExpiration(key)` from the distributed provider; if `ts <= 0` or the TTL call throws, use `DefaultExpirationForTtlFailed` (60 s) (`:920-960`); `_localCache.Set(key, value, ts)`; return value.
4. Otherwise return `NoValue`.

Consequences: the L1 entry's TTL is the **remaining L2 TTL**, and the local provider then applies its own `MaxRdSecond` jitter (e.g., InMemory default adds 1–119 s), so L1 can outlive L2 by up to the local `MaxRdSecond`. Each node repopulates L1 independently; there is no single-flight across tiers on hybrid. `[V]` for mechanics; `[I]` for the outlive-by-jitter consequence.

**Read-with-retriever** (`:698-734` sync, `:745-781` async): local miss → `_distributedCache.Get<T>(key, dataRetriever, expiration)`; on distributed exception with default settings, logs and **returns `NoValue` without invoking `dataRetriever` locally** (`result` was `NoValue`; `:710-733`). The retriever executes inside the distributed provider, so its stampede-protection semantics apply (e.g., Redis SET-NX mutex key, see §6).

**Write path** (`Set` `:412-434`, `SetAsync` `:445-467`): `_localCache.Set(...)` first; then `_distributedCache.Set(...)` inside try/catch (swallow unless `ThrowIfDistributedCacheError`); **then publish an invalidation message unconditionally** (`:433`, `:466`) — even if the L2 write failed. Receiving nodes remove the key from their L1 (`OnMessage` `:133-169`), so their next read repopulates from L2.

**Remove** (`:349-372`, `:380-403`): L2 remove (try/catch) → L1 remove → publish invalidation. **SetAll/RemoveAll** (`:580-630`, `:636-688`): L1 `SetAll` then L2 `SetAll` (swallow) then publish all keys; RemoveAll is L2 → L1 → publish. **RemoveByPrefix / RemoveByPattern** (`:787-898`): L2 → L1 → publish message with `IsPrefix=true` or `IsPattern=true`; receivers call `_localCache.RemoveByPrefix`/`RemoveByPattern` with the first key. `[V]`

**TrySet** (`:477-519`, `:530-572`): tries distributed `TrySet` first; if it returns `true`, sets the local cache too; if the distributed call **throws** (and errors are swallowed), falls back to `_localCache.TrySet`; if the final result is true, publishes an invalidation. So a local-only success (L2 down) still invalidates other nodes' L1 even though only this node holds the value. `[V]`

**OnMessage** (`:133-169`): ignores messages whose `Id` equals this node's `_cacheId`; pattern → local `RemoveByPattern`; prefix → local `RemoveByPrefix`; otherwise removes each key locally. **OnReconnect** (`:175-184`): if `FlushLocalCacheOnBusReconnection` is true, flushes the whole local cache (documented in options remarks as stale-data avoidance that "may cause app jitters"). `[V]`

`HybridCachingProvider` does **not** use `EasyCachingAbstractProvider`, so its operations emit **no** `EasyCaching.*` DiagnosticSource events and it exposes no `CacheStats`. `[V]`

### 3.4 Bus and serializer selection notes

- **Redis bus** (`bus/EasyCaching.Bus.Redis/DefaultRedisBus.cs:45-58`): uses `busOptions.SerializerName` if set; otherwise `serializers.Single(x => x.Name.Equals("binary"))` where `DefaultSerializerName == "binary"` (`src/EasyCaching.Core/Internal/EasyCachingConstValue.cs:107`). BinaryFormatter was removed in v1.7.0 (`docs/SerializerOverview.md:16`, `docs/BinaryFormatter.md:13`), and no package in this repo registers a serializer named `"binary"`, so construction throws unless configured. `[V]`
- **RabbitMQ / RabbitMQ Stream / Kafka / ZooKeeper buses** take a single `IEasyCachingSerializer` from DI in their constructors (`DefaultRabbitMQBus.cs:50-56`, `DefaultConfluentKafkaBus.cs:47-56`, `DefaultZookeeperBus.cs:56-64`, `DefaultRabbitMQStreamBus.cs:66-70`). With multiple named serializers registered, the container resolves the last registration; only one bus and one serializer are effectively usable. `[I]` (standard MS DI single-resolution behavior) + `[V]` (constructor signatures).
- The hybrid provider asks the container for one `IEasyCachingBus` (`HybridCacheOptionsExtension.cs:48`); registering several buses leaves only the last one visible to hybrid. `[I]`

---

## 4. Feature catalog

### 4.1 Core provider API (all providers unless noted)

| Feature | Behaviour and evidence |
|---|---|
| `Set<T>` / `SetAsync<T>(key, value, expiration)` | Absolute `TimeSpan` TTL only. Most providers add `RandomHelper.GetNext(1, MaxRdSecond)` seconds when `MaxRdSecond > 0` (InMemory `DefaultInMemoryCachingProvider.cs:227-231`; Redis `DefaultRedisCachingProvider.cs:249-253`; Memcached `DefaultMemcachedCachingProvider.cs:207-210`; SQLite `DefaultSQLiteCachingProvider.cs:211-215`; LiteDB `DefaultLiteDBCachingProvider.cs:219-223`). **No jitter is applied by** InMemory `BaseSetAll`/`BaseTrySet` (`DefaultInMemoryCachingProvider.cs:288-300, 386-395`), Redis `BaseSetAll` (`DefaultRedisCachingProvider.cs:429-440`), or Disk (`DefaultDiskCachingProvider.cs:521-539`). SQLite and LiteDB compute a random value but discard `expiration.Add(...)` — a **no-op bug**. `[V]` |
| `TrySet<T>` | "Add if absent". InMemory `Add` (`DefaultInMemoryCachingProvider.cs:386-395`); Redis `StringSet(..., When.NotExists)` (`DefaultRedisCachingProvider.cs:570-588`); Disk checks existing file expiry then writes with `FileShare.None` (`DefaultDiskCachingProvider.cs:565-591`); SQLite `TRYSETSQL` `INSERT … WHERE NOT EXISTS` (`Configurations/ConstSQL.cs:27-34`). |
| `Get<T>(key)` | Returns `CacheValue<T>` (`HasValue`, `Value`) — `Internal/CacheValue.cs`. Miss = `CacheValue<T>.NoValue`. |
| `Get<T>(key, dataRetriever, expiration)` | Read-through; on miss invokes retriever, caches result if non-null or `CacheNulls` (default true), else returns `NoValue` without caching. Per-provider locking differs (see §6). SQLite, LiteDB, FasterKv have **no lock** (`DefaultSQLiteCachingProvider.cs:126-149`, `DefaultLiteDBCachingProvider.cs:130-161`, `DefaultFasterKvCachingProvider.cs:141-162`). Async variants mirror these. |
| `Remove` / `RemoveAll` | Key deletes; Redis uses single `KeyDelete(RedisKey[])`, Redis `SetAll` uses `CreateBatch()` with **unawaited** `StringSetAsync` calls (`DefaultRedisCachingProvider.cs:429-440`). |
| `Exists` | InMemory checks expiry (`InMemoryCaching.cs:215-220`); Redis `KeyExists`; SQLite `EXISTSSQL`. |
| Bulk `SetAll` / `GetAll` | InMemory/Redis/Disk/SQLite/LiteDB/Memcached/FasterKv implement; see per-provider notes. |
| Prefix and pattern | `RemoveByPrefix(Async)`, `RemoveByPattern(Async)`, `GetByPrefix(Async)`, `GetAllKeysByPrefix(Async)`, `GetCount(prefix)`. Patterns use `*` wildcards: `ProcessSearchKeyPattern` classifies `*x*` → `Contains`, `*x` → `Postfix`, `x*` → `Prefix`, else `Exact`, and strips `*` (`EasyCachingAbstractProvider.cs:922-950`; `SearchKeyPattern.cs:3-9`). InMemory applies it in `FilterByPattern` (`Internal/InMemoryCaching.cs:289-304`). Redis passes a Redis glob to `SCAN` via `server.Keys(pattern, database, pageSize: 200)` and **forbids the bare `"*"` prefix/pattern** (`DefaultRedisCachingProvider.cs:320-335, 388-421`); `RemoveByPrefix` appends `*`, strips leading `*`. Memcached supports none of these as a true enumeration: `RemoveByPrefix` is a namespacing-epoch trick, and `RemoveByPattern`, `GetAllKeysByPrefix`, `GetByPrefix` throw (`DefaultMemcachedCachingProvider.cs:243-271, 340-354`); FasterKv throws `NotSupportedException` for all five (`DefaultFasterKvCachingProvider.cs:173-176, 339-362`). `[V]` |
| `GetCount(prefix)` | InMemory counts non-expired entries with case-insensitive prefix match (`InMemoryCaching.cs:49-54`); Redis with empty prefix sums `server.DatabaseSize(database)` over master servers and with a prefix does a `SCAN` count (`DefaultRedisCachingProvider.cs:533-546`); Memcached returns server-wide `curr_items` for empty prefix and **0 for any prefix** (`DefaultMemcachedCachingProvider.cs:373-386`); SQLite counts via SQL with `LIKE prefix%` (`DefaultSQLiteCachingProvider.cs:365-378`). `[V]` |
| `Flush` | InMemory `Clear()`; Redis `server.FlushDatabase(db)` per master server (`DefaultRedisCachingProvider.cs:551-560`); SQLite `DELETE FROM [easycaching] WHERE [name]=@name` (`ConstSQL.cs:100`); Memcached `FlushAll()` ("not flush memory at once, just causes all items to expire", `DefaultMemcachedCachingProvider.cs:389-396`); Disk deletes the provider folder and clears `_cacheKeysMap` (`DefaultDiskCachingProvider.cs:204-216`); FasterKv iterates and deletes every record (`DefaultFasterKvCachingProvider.cs:129-139`). **Hybrid has no Flush.** |
| `GetExpiration(key)` | InMemory remaining `ExpiresAt - now` (zero if missing/expired) (`InMemoryCaching.cs:373-382`); Redis `KeyTimeToLive` (zero if none) (`DefaultRedisCachingProvider.cs:595-601`); **FasterKv throws `NotSupportedException`** (`DefaultFasterKvCachingProvider.cs:339-342`). Used internally by hybrid backfill. |
| `Database` | Underlying client object (e.g., `IDatabase`, `SqliteConnection`, `LiteCollection`); Disk throws `Exception("Disk provider don't support this ")` (`DefaultDiskCachingProvider.cs:745`). |
| `UseLock` / lock integration | `EasyCachingAbstractProvider.Get/GetAsync(key, dataRetriever, ttl)` uses a configured `IDistributedLockFactory` around the retriever when present (`EasyCachingAbstractProvider.cs:193-216, 372-405`); the lock key is `"{cacheKey}_Lock"` scoped by provider name. Providers are constructed with an optional lock factory through DI (`x.GetService<IDistributedLockFactory>()`/concrete factories; e.g., `RedisOptionsExtension.cs:64-66`). |
| Cancellation | `CancellationToken` accepted on async methods; most providers do not forward it to Redis/StackExchange.Redis calls (e.g., `DefaultRedisCachingProvider.Async.cs:114-130`, `BaseSetAsync` passes no token), so it mainly cancels local waits/delays. `GetAllKeysByPrefixAsync` in the abstract base does not pass the token to `BaseGetAllKeysByPrefixAsync` (`EasyCachingAbstractProvider.cs:288-295`). `[V]` |
| Cache nulls | `CacheNulls` default `true`: `Get(key, retriever)` caches `null` results when the retriever returns null; `Set` accepts null values (`ArgumentCheck.NotNull(cacheValue, ..., _options.CacheNulls)` in each provider). `[V]` |

### 4.2 Hybrid cache-specific features

See §3.3. Extra items not listed there: `docs/Hybrid.md:3-7` states the purpose ("combine local caching and distributed caching", "keeps the newest local cached value", notify other apps via `EasyCaching Bus`); `docs/HybridCachingProvider.md:1-3` shows creation via `IHybridProviderFactory.GetHybridCachingProvider("h1")`. There is no tier-promotion policy beyond TTL backfill, no write-back, no read-repair locking, no per-key version or epoch, no negative-result coalescing. `[V]` (absence verified by reading all 1002 lines of the provider and the options class).

### 4.3 AOP / interceptor / attribute caching

- Packages: `EasyCaching.Interceptor.AspectCore` (AspectCore 2.3.0) and `EasyCaching.Interceptor.Castle` (Castle.Core 4.4.1 + Autofac 6.3.0 + Autofac.Extras.DynamicProxy 6.0.1). **No "AutoConfigure" interceptor or attribute exists in the repo** (searched `AutoConfigure|AutoCach|ConfigureInterceptor`; the only hits are Autofac's `EnableInterfaceInterceptors()` in `CastleInterceptorServiceCollectionExtensions.cs:51,68`). `[V]`
- Attributes (`src/EasyCaching.Core/Interceptor/`):
  - `EasyCachingInterceptorAttribute` (`:10-35`): `IsHybridProvider = false`, `CacheKeyPrefix = ""`, `CacheProviderName = null`, `IsHighAvailability = true` ("Prevent cache provider errors from affecting business").
  - `EasyCachingAbleAttribute` (`:9-16`): `Expiration = 30` s. Check-then-set caching of the non-null return value.
  - `EasyCachingPutAttribute` (`:9-16`): `Expiration = 30` s. After the method returns, sets the return value in cache when `context.ReturnValue != null` (`interceptor/EasyCaching.Interceptor.AspectCore/EasyCachingInterceptor.cs:196-225`).
  - `EasyCachingEvictAttribute` (`:9-25`): `IsAll = false` (remove all keys with the prefix instead of one key), `IsBefore = false` (evict before or after method execution).
  - All are `AttributeTargets.Method`, `Inherited = true`. The Castle package's registration scans interfaces for these attributes (`CastleInterceptorServiceCollectionExtensions.cs:36-71`), implying attributes are normally placed on interface methods.
- Execution order in `EasyCachingInterceptor.Invoke` (`AspectCore/EasyCachingInterceptor.cs:72-85`; Castle is structurally the same, verified by diff): early eviction (`IsBefore=true`) → `Able` → `Put` → late eviction (`IsBefore=false`). On an `Able` cache hit the wrapped method is skipped (`next` is not called), but `Put` and late (`IsBefore=false`) `Evict` processors still run and see the cached return value in `context.ReturnValue`; the Castle `Intercept` method has the same order (`Castle/EasyCachingInterceptor.cs:83-95`). `[V]`
- **Conditional eviction:** none. Eviction is unconditional per matching attribute; there is no SpEL-like expression, predicate, `Unless`, or result-conditioned eviction. Put/Able only skip caching when the return value is `null` (`AspectCore/EasyCachingInterceptor.cs:169`, `:198`). `[V]`
- **Key generation** (`DefaultEasyCachingKeyGenerator`, `src/EasyCaching.Core/Interceptor/DefaultEasyCachingKeyGenerator.cs:11-42`): prefix = `CacheKeyPrefix + ":"` when provided, else `"{DeclaringTypeName}:{MethodName}:"`; key = prefix + argument strings joined by `":"`. If there are no arguments, `"0"` is used (`:17-20`). `ParameterCacheKeys.GenerateCacheKey` (`Interceptor/ParameterCacheKeys.cs:10-45`): `null` → `""`; `ICachable` → its `CacheKey`; `string` → as is; `DateTime`/`DateTimeOffset` → round-trip `"O"`; `IEnumerable` → `"[a,b,...]"`; other classes → `"{TypeName}_{Prop}_{Value}_..."` lower-cased via reflection over all public properties; other value types → `ToString()`. Keys are not length-limited or hashed, and value formatting is culture-sensitive for arbitrary types. `[I]` for culture sensitivity; `[V]` for the algorithm.
- **Eviction key semantics:** with `IsAll=true`, eviction calls `RemoveByPrefixAsync(GetCacheKeyPrefix(...))`; otherwise `RemoveAsync(GetCacheKey(method, args, prefix))`. Docs note that Put/Evict should specify `CacheKeyPrefix` "otherwise the cache will not be updated or deleted correctly" because a non-empty prefix replaces method info (`docs/InterceptorOverview.md:117`). `[V]`
- **Attribute semantics:** `CacheProviderName` on the attribute overrides the global `EasyCachingInterceptorOptions.CacheProviderName` (`src/EasyCaching.Core/Configurations/EasyCachingInterceptorOptions.cs:3-9`); `IsHybridProvider=true` routes to `IHybridCachingProvider` using the non-generic `GetAsync(key, Type)` / `SetAsync` / `RemoveAsync` / `RemoveByPrefixAsync` paths. In the AspectCore interceptor a cache `Get` exception with `IsHighAvailability=true` is logged and treated as a miss with `isAvailable=false` so the method result is not written back (`:110-133, 159`). Put/Evict exceptions are swallowed and logged (`:219-223, 270-274`). `[V]`
- Note doc drift: `docs/ToDoList.md:52` says "Not support Hybird Caching provider yet", but both interceptors implement `IsHybridProvider` (`AspectCore/EasyCachingInterceptor.cs:112-115, 209-212, 244-247, 259-262`). `[V]`
- DI for interceptors: AspectCore `services.ConfigureAspectCoreInterceptor(options => options.CacheProviderName = "m1")` registers `IEasyCachingKeyGenerator` and `ConfigureDynamicProxy` with a method predicate for any `EasyCachingInterceptorAttribute` (`interceptor/EasyCaching.Interceptor.AspectCore/AspectCoreInterceptorServiceCollectionExtensions.cs:24-35`); Castle `ConfigureCastleInterceptor` registers key generator/options and `ContainerBuilder.ConfigureCastleInterceptor()` scans `AppDomain.CurrentDomain.GetAssemblies()` for types whose interfaces carry the attributes, registers them `InstancePerLifetimeScope` with interface interceptors (`interceptor/EasyCaching.Interceptor.Castle/CastleInterceptorServiceCollectionExtensions.cs:26-71`). AspectCore requires `.UseServiceContext()` in the host builder per `docs/AspectCore.md:67-91`. `[V]`

### 4.4 Serialization

| Package | Implementation | Options / notes | Evidence |
|---|---|---|---|
| `EasyCaching.Serialization.Json` | `DefaultJsonSerializer` (Newtonsoft.Json `JsonSerializer`) | `EasyCachingJsonSerializerOptions`: **`TypeNameHandling = TypeNameHandling.All`** by default (`serialization/EasyCaching.Serialization.Json/Configurations/EasyCachingJsonSerializerOptions.cs:20`), `ReferenceLoopHandling.Error`, etc. `WithJson(Action<JsonSerializerSettings>, name)` also available; default name `"json"`. `TypeNameHandling.All` embeds .NET type names in payloads — cross-runtime/cross-version compatibility risk and a known deserialization-attack surface if untrusted data reaches the cache. | `serialization/EasyCaching.Serialization.Json/DefaultJsonSerializer.cs:13-90`; `serialization/EasyCaching.Serialization.Json/Configurations/EasyCachingOptionsExtensions.cs:18-61` |
| `EasyCaching.Serialization.SystemTextJson` | `DefaultJsonSerializer` (System.Text.Json) | Default name `"json"`; options mirror `JsonSerializerOptions`; `System.Text.Json 8.0.5` is referenced for netstandard2.0 only. Commit `5f0ad17` (2024-12-25) switched to `UnsafeRelaxedJsonEscaping`. | `serialization/EasyCaching.Serialization.SystemTextJson/Configurations/EasyCachingOptionsExtensions.cs:19-69`; csproj:33-34 |
| `EasyCaching.Serialization.MessagePack` | `DefaultMessagePackSerializer` | Default name `"msgpack"`. Constructor sets **global static** `MessagePackSerializer.DefaultOptions` to `ContractlessStandardResolver` when `EnableCustomResolver == false` (the default) — affects the whole process. Optional `CustomResolvers`. | `serialization/EasyCaching.Serialization.MessagePack/DefaultMessagePackSerializer.cs:29-38, 52-83` |
| `EasyCaching.Serialization.Protobuf` | `DefaultProtobufSerializer` (protobuf-net) | Default name `"proto"`. Requires `[ProtoContract]`/`[ProtoMember]` types generally. `SerializeObject`/`DeserializeObject` are intended "Mainly For Memcached" and carry a type-name header. | `serialization/EasyCaching.Serialization.Protobuf/DefaultProtobufSerializer.cs:13-110`; `serialization/EasyCaching.Serialization.Protobuf/Configurations/EasyCachingOptionsExtensions.cs:16-21` |
| `EasyCaching.Serialization.MemoryPack` | `DefaultMemoryPackSerializer` | **net8.0 only**; default name `"mempack"`. `DeserializeObject` throws `NotImplementedException("this is not supported in MemoryPack serializer")` → unusable with Memcached's object transcoder path. | `DefaultMemoryPackSerializer.cs:9-32`; csproj:6,42 |

- **BinaryFormatter was removed in v1.7.0** (`docs/SerializerOverview.md:16`; `docs/BinaryFormatter.md:13`), although `docs/Features.md:31` and `docs/ToDoList.md:35` still list it (doc drift). `[V]`
- **Binary compatibility risks:** every format change, serializer switch, or DTO namespace/version change makes existing L2 entries unreadable; there is no schema version, no envelope header (except Protobuf's Memcached object helpers), and no migration/compatibility check. Redis keys are not type-tagged: `Get<T>` deserializes whatever bytes are stored as `T` (`DefaultRedisCachingProvider.cs:200-209`); reading with a different `T` or serializer yields a deserialization exception or silent type mismatch. `[V]` for absence of versioning in code; `[I]` for failure modes.
- InMemory stores live object references (deep-cloned on read by default); Disk stores each entry as serializer output wrapped in a serializer-encoded `DiskCacheValue`; Redis/CSRedis/Memcached store serializer output as the value bytes; SQLite and LiteDB store Newtonsoft.Json strings. Switching serializers changes the on-disk/wire representation for all except SQLite/LiteDB. `[V]`

### 4.5 Observability (stats, logging, diagnostics)

- **CacheStats** (`src/EasyCaching.Core/Stats/CacheStats.cs:8-74`, `CacheStatsCounter.cs:8-34`, `StatsType.cs:6-18`): in-process counters for **Hit** and **Missed** only, keyed by the constant `"easycahing_catche_stats"` (typo in source). Exposed per provider instance as `IEasyCachingProvider.CacheStats` and inside `ProviderInfo.CacheStats`. Counters are incremented in `BaseGet*` paths of InMemory, Redis, CSRedis, Memcached, SQLite, LiteDB, Disk, FasterKv. No eviction, size, latency, error, or per-key metrics; no export, no OpenTelemetry/Meter/Prometheus integration (searched `OpenTelemetry|ActivitySource|metrics` — zero hits). **Hybrid exposes no stats.** `[V]`
- **Logging:** `EnableLogging` (default false) gates `ILogger` messages (hit/miss, prefix/pattern removal, flush) in providers; hybrid uses `ILogger<HybridCachingProvider>` for its own messages (`HybridCachingProvider.cs:905-918`), logging debug for informational and error for exceptions. Logging is string interpolation (not structured templates). `[V]`
- **DiagnosticSource:** `DiagnosticListener("EasyCachingDiagnosticListener")` static on `EasyCachingAbstractProvider` and `EasyCachingAbstractBus` (`EasyCachingAbstractProvider.cs:16-17`; `EasyCachingAbstractBus.cs:12-13`). Event names: `EasyCaching.Before/After/Error` + `SetCache`, `RemoveCache`, `GetCache`, `ExistsCache`, `FlushCache`, `PublishMessage`, `SubscribeMessage` (`Diagnostics/EasyCachingDiagnosticListenerExtensions.cs:11-41`). Event data classes: `BeforeGetRequestEventData` (provider type, name, operation, keys, expiration), `BeforeSetRequestEventData` (dictionary of key→value for `Set`/`TrySet`, full dictionary for `SetAll`), `BeforeRemoveRequestEventData`, `BeforePublishMessageRequestEventData`, `BeforeSubscribeMessageRequestEventData` (`Diagnostics/*.cs`). `GetCount`, `GetExpiration`, `GetProviderInfo` are **not** instrumented (`EasyCachingAbstractProvider.cs:529-537, 907-920`). The listener is a static field, so all providers share one listener name. Errors are rethrown after being written (`EasyCachingAbstractProvider.cs:90-94`). `[V]`
- **No health checks, no admin UI, no cache warm-up** (`docs/ToDoList.md:65-67` checkboxes unchecked). `[V]`

### 4.6 Distributed locks (cross-cutting)

- Abstractions in `src/EasyCaching.Core/DistributedLock/`: `IDistributedLock`, `IDistributedLockProvider`, `IDistributedLockFactory`, `DistributedLockFactory`; `DistributedLockOptions` (`MaxTtl = 30000`, `DueTime = 8000`, `Period = 8000`; `FromProviderOptions` maps to `LockMs*3+1000`, `LockMs`, `LockMs`) (`DistributedLockOptions.cs:5-19`). Registration: `options.UseDistributedLock<T>()`, `UseMemoryLock()`, `UseRedisLock()`, `UseCSRedisLock()`, `UseMemcachedLock()` (`DistributedLock/EasyCachingOptionsExtensions.cs:8-19`).
- `DistributedLock : MemoryLock` (`DistributedLock.cs:9-185`): first acquires an in-process `AsyncKeyedLock`-based `MemoryLock`, then loops `IDistributedLockProvider.Add(key, guidBytes, MaxTtl)` until timeout (`millisecondsTimeout`, typically `SleepMs`), sleeping up to 100 ms between attempts; starts a `Timer` (`Ping`) that extends the key TTL every `Period` ms; release verifies the value and deletes (`Delete(Key, value)`). `CanRetry(ex)` allows retries only on transient exceptions (Redis: `RedisConnectionException`; CSRedis: `RedisClientException`). `[V]`
- Providers: Redis uses `IDatabase.LockTake/LockRelease` (StackExchange.Redis redlock-style token check) with `WithKeyPrefix(name)` (`RedisLockProvider.cs:8-29`, `RedisLockFactory.cs:10-22`); CSRedis uses `SET NX PX` + Lua compare-and-delete with key `"{name}/{key}"` (`CSRedisLockProvider.cs:8-41`); Memcached uses `MemcachedLockProvider`/`MemcachedLockFactory`. `[V]`
- When a lock factory is registered, `EasyCachingAbstractProvider.Get/GetAsync(key, dataRetriever, ttl)` wraps the retriever in `CreateLock(Name, "{key}_Lock")`, tries `Lock(SleepMs)` and throws `TimeoutException` on failure, re-checks cache after acquiring, and bounds the retriever with `Task.WhenAny(task, Task.Delay(LockMs))` on the async path (`EasyCachingAbstractProvider.cs:193-216, 372-405`). `[V]`

### 4.7 Response caching and IDistributedCache adapter

- `EasyCaching.ResponseCaching` (`netcoreapp3.1` only) is an ASP.NET Core response-caching middleware modelled on the framework's `ResponseCachingMiddleware`: policy provider, key provider, streaming shim, `ResponseCachingStream`/segment streams, `Vary` support, 304 handling (`src/EasyCaching.ResponseCaching/EasyCachingResponseCachingMiddleware.cs:18-80`, `EasyCachingResponseCache.cs`, `ResponseCachingKeyProvider.cs`, `ResponseCachingPolicyProvider.cs`). Registration: `services.AddEasyCachingResponseCaching(action, providerName)` registers `IResponseCache` backed by an arbitrary named `IEasyCachingProvider` via the factory (`EasyCachingResponseCachingServiceCollectionExtensions.cs:30-50`); options: `MaximumBodySize = 64 MB`, `UseCaseSensitivePaths = false` (`ResponseCachingOptions.cs:3-14`). `[V]`
- `extensions/Microsoft.Extensions.Caching.EasyCachingLib` (`netstandard2.0` only) contains `EasyCachingRedisCache : IDistributedCache` backed by `IRedisCachingProvider`: stores `absexp`, `sldexp`, and data fields in a Redis hash, supports sliding/absolute expiration via `Refresh`, uses `HMGet`/`HMSet`-style operations and Lua for refresh (`EasyCachingRedisCache.cs:10-309`), registered by `AddEasyCachingRedisCache()` (`EasyCachingRedisCacheServiceCollectionExtensions.cs:9-16`). It is Redis-only and absent from the README package table. `[V]`

---

## 5. Providers / backends

| Provider (package) | Distributed? | Storage & structure | Serializer | Prefix/pattern | Notable facts and issues |
|---|---|---|---|---|---|
| **InMemory** (`EasyCaching.InMemory`) | No | `ConcurrentDictionary<string, CacheEntry>` in `InMemoryCaching` (`Internal/InMemoryCaching.cs:13`), process-local | none (objects); deep clone on read/write via vendored DeepCloner (`Internal/DeepClonerGenerator.cs:16-17`, from force-net/DeepCloner) | in-memory LINQ filters, `OrdinalIgnoreCase` prefix compares | `SizeLimit` default **null (unlimited)** although README text says default 10000 — the initializer is commented out (`Internal/InMemoryCachingOptions.cs:17`). At limit, evicts the least-recently-accessed 0.5%–1% (min 5) entries using a sentinel `_UPTOLIMIT_KEY` and `OrderBy(LastAccessTicks)` (`Internal/InMemoryCaching.cs:143-170`). Overwrites increment `_cacheSize` without checking whether the key existed, so repeated sets of the same key over-count toward the limit (`:202-207`). Expired entries are removed lazily on read and by a scan started on writes when `ExpirationScanFrequency` (60 s) has elapsed (`:344-365`); an `Evicted` event exists (`Internal/IInMemoryCaching.cs:29`). `EnableReadDeepClone=true`, `EnableWriteDeepClone=false` (`InMemoryCachingOptions.cs:22,27`). Generic `Get<T>` deep-clones non-primitive values; **non-generic `Get(key)` returns the stored object reference without cloning** (`InMemoryCaching.cs:94-117`), which is the path used by interceptors and by hybrid `GetAsync(key, Type)`. `[V]` |
| **Redis** (`EasyCaching.Redis`) | Yes | StackExchange.Redis 2.8.0; one `ConnectionMultiplexer` per named provider (`Lazy`), masters discovered via `GetMastersServersEndpoints` (cluster + standalone) (`Configurations/RedisDatabaseProvider.cs:13-132`) | `IEasyCachingSerializer`; name = `SerializerName` or provider name | `SCAN` via `server.Keys(..., pageSize: 200)`; `KeyPrefix` supported via `WithKeyPrefix` and stripped/re-added in results (`RedisDatabaseProvider.cs:45-46`; `DefaultRedisCachingProvider.cs:320-335, 388-421`) | Redis DB index, `AsyncTimeout`, `SyncTimeout`, `ConfigurationOptions`, `KeyPrefix` (`RedisDBOptions.cs:9-38`). `Flush` calls `FlushDatabase` on every master **for the selected DB**; `GetCount()` is DB-wide. Implemented as partial classes across 10 files: core + Async + Keys/String/Hash/List/Set/SortedSet/Hyperloglog/Geo via `IRedisCachingProvider`. `GetDatabase()` resets the lazy multiplexer on exception (`RedisDatabaseProvider.cs:39-54`). `[V]` |
| **CSRedis** (`EasyCaching.CSRedis`) | Yes | CSRedisCore 3.8.671; supports `ConnectionStrings`, `Sentinels`, `ReadOnly`, `NodeRule` (`Configurations/CSRedisDBOptions.cs:6-32`) | `IEasyCachingSerializer` (name = `SerializerName` or provider name) | `SearchRedisKeys` hand-written SCAN loop (`DefaultCSRedisCachingProvider.cs:306-326`) | Same `IRedisCachingProvider` feature surface as Redis; many feature methods are sequential loops (`Del` per key). `[V]` |
| **Memcached** (`EasyCaching.Memcached`) | Yes | EnyimMemcachedCore 2.5.4; `EasyCachingMemcachedClient` / `EasyCachingTranscoder` | `IEasyCachingSerializer` name = `SerializerName`, else provider name, else `"binary"` (`EasyCachingTranscoder.cs:31-43`) | **Mostly unsupported:** `RemoveByPrefix` only writes a new tick value under the prefix key using memcached's namespacing trick and requires the caller to embed that namespace in keys — it does not delete existing items (`DefaultMemcachedCachingProvider.cs:234-266`, remarks at `:237-241`); `RemoveByPattern` and `GetAllKeysByPrefix` throw `NotSupportedException` (`:268-271, 340-343`); `GetByPrefix` throws `NotImplementedException` (`:351-354`); `GetCount(prefix)` returns 0 for a non-empty prefix (`:373-386`) | Keys ≥ 250 chars are SHA-1 hashed → any prefix logic cannot see them (`:278-292`). `GetCount()` returns server-wide `curr_items`; `Flush` calls `FlushAll()`. `Get<T>` uses `PerformGet<object>` + `ConvertFromStoredValue<T>`; `GetAll` uses `Get<object>(keys)`. **Hybrid implication:** with Memcached as L2, `RemoveByPrefix`/`RemoveByPattern` cannot invalidate existing L2 entries (the pattern call throws and is swallowed by hybrid's default error handling) (`[V]` from both sources). |
| **SQLite** (`EasyCaching.SQLite`) | No | Microsoft.Data.SQLite + Dapper; table `[easycaching]` with columns `name, cachekey, cachevalue, expiration` (unix seconds); file defaults to `easycaching.db` in the current directory; `:memory:` if both `FilePath` and `FileName` are blank (`Configurations/SQLiteDBOptions.cs:10-60`, `ConstSQL.cs:105-112`) | **Newtonsoft.Json directly, ignores configured serializer** | SQL `LIKE prefix%` (`REMOVEBYLIKESQL`, `ConstSQL.cs:74`); pattern handling converts `*` to `%` (`DefaultSQLiteCachingProvider.cs:231-253`) | Multi-instance isolation via the `name` column (same DB file can hold several named providers). `Get(key, retriever)` has no stampede protection (`:126-149`). ORM-less raw SQL, `DELETE`+`INSERT` for `Set` (`ConstSQL.cs:88-99`). MaxRdSecond jitter is a **no-op** (`:211-215`). No eviction of expired rows is visible (reads filter on `expiration > now`). `[V]` |
| **LiteDB** (`EasyCaching.LiteDB`) | No | LiteDB 5.0.13; one `LiteCollection<CacheItem>` per provider name; `CacheItem { cachekey, name, cachevalue, expiration }`; file defaults to `easycaching.db` in current dir; options `InitialSize`, `Password`, `ConnectionType` (`Configurations/LiteDBDBOptions.cs:9-53`, `CacheItem.cs:3-9`) | **Newtonsoft.Json directly, ignores configured serializer** | LINQ `StartsWith`/`Contains`/`EndsWith` (or `SearchKeyPattern`) | Index on `cachekey` created (`DefaultLiteDBCachingProvider.cs:102`). No stampede protection (`:130-161`). `Flush` = `DeleteAll()` on the collection. MaxRdSecond jitter is a **no-op** (`:219-223`). `GetExpiration` computes from stored epoch seconds. `[V]` |
| **Disk** (`EasyCaching.Disk`) | No | One file per key under `{BasePath}/{md5(providerName)}/{md5(cacheKey)}.dat`; an in-memory key→md5 map `_cacheKeysMap` persisted to `key.dat` by a `Timer` starting 10 s after construction and then every 2 minutes (`DefaultDiskCachingProvider.cs:45-47, 100, 124-155, 157-189, 614-621, 646-653`); serialized `DiskCacheValue { byte[] Value; long Expiration }` where `Value` is itself the serialized value (double serialization) (`:692-699`) | `IEasyCachingSerializer` (name = `SerializerName` or provider name) | directory/map scan + `FilterByPattern` | `SaveKeyToFile` opens `key.dat` with `FileMode.OpenOrCreate` and writes the full key list without truncating → shorter later lists can leave stale trailing content (code reading; not executed). `key.dat` is only a key index; data files remain authoritative. `Timer` callback is unguarded by locks. `Set`/`TrySet` do not apply MaxRdSecond. `BaseGetDatabase()` throws. `_cacheKeysMap`-based mutex key for `Get(retriever)` has no TTL (`:250-280`). `[V]` source reading; `[I]` consequences |
| **FasterKv** (`EasyCaching.FasterKv`) | No | Microsoft.FASTER.Core 2.1.0 `FasterKV<SpanByte, SpanByte>` with an object pool of sessions; LogPath defaults to `./EasyCaching-FasterKv-{ProcessId}`, `DeleteFileOnClose=true` (`Configurations/FasterKvCachingOptions.cs:12-69`) | `IEasyCachingSerializer` (name = `SerializerName` or provider name) | **throws `NotSupportedException` for `RemoveByPrefix`, `RemoveByPattern`, `GetByPrefix`, `GetAllKeysByPrefix`, `GetCount`, `GetExpiration`** (`DefaultFasterKvCachingProvider.cs:339-365`) | Local, file-backed log with optional read cache. `AllowUnsafeBlocks`, `Nullable=enable` (`csproj:9-11`). No stampede lock (`:141-162`). `Flush` iterates all records and deletes them one by one (`:129-139`). `[V]` |
| **HybridCache** (`EasyCaching.HybridCache`) | Composite | See §3.3 | delegated to L2/L1 providers | prefix/pattern forwarded to both tiers + bus | No stats, no diagnostics, no Flush/GetCount. `[V]` |

**Buses / backplanes**

| Bus package | Semantics | Notable details |
|---|---|---|
| `EasyCaching.Bus.Redis` | Redis pub/sub via StackExchange.Redis `ISubscriber.Publish/Subscribe` | Serializer by `SerializerName` or `"binary"` → must be configured (`DefaultRedisBus.cs:45-58`). No reconnect hook wired; relies on StackExchange.Redis auto-resubscribe. `[V]` |
| `EasyCaching.Bus.CSRedis` | CSRedis `Publish` + `Subscribe` acting on a client named `"easycachingbus"` | Message serialization uses CSRedis JSON object conversion (`DefaultCSRedisBus.cs:23-90`). `[V]` |
| `EasyCaching.Bus.RabbitMQ` | Topic exchange `rmq.exchange.topic.easycaching` (durable), per-node auto-delete queue `rmq.queue.undurable.easycaching.subscriber.{busId}` unless `QueueName` is set; auto-ack; channel pool for publishers | If a shared `QueueName` is configured, queues compete and **only one node receives each invalidation** (competing-consumer semantics; `[I]` from `StartConsumer` single queue binding, `DefaultRabbitMQBus.cs:141-203`). `BasePublish` swallows exceptions after `Console.WriteLine` (`:98-101`). Re-subscribes on consumer shutdown/cancel via `OnConsumerError` (`:191-208`). `[V]` |
| `EasyCaching.Bus.RabbitMQStream` | Same exchange/publish path but stream-oriented consumer with manual ack and QoS; options shared with `RabbitMQBusOptions` | `BaseSubscribeAsync` logs a warning only (`DefaultRabbitMQStreamBus.cs:193-196`); initialization failure is logged, not thrown (`:76-115`). `[V]` |
| `EasyCaching.Bus.ConfluentKafka` | `IProducer<Null, byte[]>` `Produce/ProduceAsync`; consumer loop per `ConsumerCount` with `ConsumerBuilder`, `consumer.Subscribe(topic)`, `Consume()` in a background task | Requires Kafka `ProducerConfig`/`ConsumerConfig`; no bus-level retry/reconnect; `BaseSubscribe` fires `_ = StartConsumer(topic)` (`DefaultConfluentKafkaBus.cs:90-160`). `[V]` |
| `EasyCaching.Bus.Zookeeper` | `ZooKeeperNetEx`; publish writes data at a node path (`SetDataAsync`), subscribe watches data changes and reconnects on session events | `BaseSubscribe` starts the watch in a fire-and-forget `Task.Factory.StartNew(async () => ...)` (`DefaultZookeeperBus.cs:110-117`). `[V]` |

---

## 6. Reliability, concurrency, and failure behavior

### 6.1 Stampede protection (per provider)

- **Mutex-key pattern (present):** InMemory, Redis, CSRedis, Memcached, Disk implement `Get(key, dataRetriever, ttl)` as: read → on miss try `SET NX`/`Add` of `"{key}_Lock"` with `LockMs` TTL (5000 ms default); if not acquired, sleep `SleepMs` (300 ms default) and **recursively call `Get(key, dataRetriever, ttl)` again** until the lock frees or the key appears. `[V]`
  - InMemory: `DefaultInMemoryCachingProvider.cs:136-139` (sync, `Thread.Sleep`), `DefaultInMemoryCachingProvider.Async.cs:46-50` (`Task.Delay`).
  - Redis: `DefaultRedisCachingProvider.cs:168-171` (sync `Thread.Sleep` + recursive `Get`), `DefaultRedisCachingProvider.Async.cs:82-88` (`Task.Delay` + recursive `GetAsync`).
  - CSRedis: `DefaultCSRedisCachingProvider.cs:175-177`.
  - Memcached: `DefaultMemcachedCachingProvider.cs:129-133`.
  - Disk: `DefaultDiskCachingProvider.cs:250-253`; async `DefaultDiskCachingProvider.Async.cs:130-132`.
- **Absent:** SQLite (`DefaultSQLiteCachingProvider.cs:126-149`), LiteDB (`DefaultLiteDBCachingProvider.cs:130-161`), FasterKv (`DefaultFasterKvCachingProvider.cs:141-162`), and the Hybrid provider itself. `[V]`
- **Properties of the mutex approach:** waiters block a thread synchronously in sync methods and recurse without a retry cap or cancellation in the sync path; the lock TTL is not extended while the retriever runs, so a retriever longer than `LockMs` lets a second caller enter; if the lock owner crashes before `KeyDelete`, waiters retry until the lock TTL expires; the retriever throwing leaves the lock in place for Redis/CSRedis/Memcached (InMemory removes the lock in `catch` at `DefaultInMemoryCachingProvider.cs:161-166`; Redis's sync path has no `try/finally` around `dataRetriever()` — `DefaultRedisCachingProvider.cs:174-187`). The `_Lock` key is stored in the same keyspace under `"{key}_Lock"`, so `GetCount`/prefix scans/`GetAllKeysByPrefix` can observe it transiently. `[V]` source; `[I]` runtime consequences.
- **Lock-factory path:** when an `IDistributedLockFactory` is registered (`.UseRedisLock()`, `.UseCSRedisLock()`, `.UseMemcachedLock()`, `.UseMemoryLock()`), `EasyCachingAbstractProvider.Get/GetAsync(key, dataRetriever, ttl)` bypasses the provider's mutex key and uses the distributed lock, throwing `TimeoutException` if the lock is not acquired within `SleepMs` and bounding the async retriever by `LockMs` (`EasyCachingAbstractProvider.cs:193-216, 372-405`). `[V]`

### 6.2 Hybrid failure modes (verified behaviors)

| Situation | Behavior |
|---|---|
| L1 get throws | Not caught in `Get`; exception propagates (`HybridCachingProvider.cs:259`). |
| L2 get throws, `ThrowIfDistributedCacheError=false` (default) | Logged (debug if `EnableLogging`), returns `NoValue` (`:268-294`, `:317-342`). With a data retriever, the retriever is **not** run locally (`:710-733`, `:757-780`). |
| L2 get throws, `ThrowIfDistributedCacheError=true` | Exception rethrown. |
| L2 remove/set throws, default | Logged and swallowed; local operation still happens; invalidation still published (`:353-371`, `:418-433`). |
| Bus publish throws | Polly retries 3× with 1 s/2 s/4 s backoff, then fallback swallows (`:103-117`). Remote L1 entries stay stale until their TTL expires. |
| Bus subscription fails at startup | The task is discarded (`_ = SubscribeAsync()`), so the exception is unobserved and there is no local retry; whether the bus recovers depends on the bus implementation's own reconnect logic (Redis: StackExchange.Redis auto-resubscribe; RabbitMQ: `OnConsumerError` → `StartConsumer`; Redis bus does not pass a reconnect action) (`:96, 124-127`; `DefaultRabbitMQBus.cs:191-208`; `DefaultRedisBus.cs:103-117`). `[V]`/`[I]` |
| Bus reconnect (`OnReconnect`) | Flushes the local cache only if `FlushLocalCacheOnBusReconnection=true` (default false) (`:175-184`). |
| L1 TTL vs L2 TTL | L1 TTL = remaining L2 TTL from `GetExpiration` (fallback 60 s), then local provider jitter applies (InMemory adds 1–119 s by default) → L1 may outlive L2 (`:283-289`, `:331-337`, `:920-960`; `DefaultInMemoryCachingProvider.cs:227-231`). `[V]` |
| TrySet with L2 down | Falls back to local `TrySet`; if that succeeds, publishes invalidation to other nodes even though the value exists only locally (`:481-518`). `[V]` |
| Multi-node coherence | Invalidation-only; no version/etag; a lost or out-of-order message, or an L1 backfill racing with a concurrent set on another node, can leave a node with a value that differs from L2 until L1 expiry. Classic read-repair race: node A reads stale value from L2 just before node B writes L2 and publishes; B's message may arrive before A's local `Set`, so A stores stale value with L2's old TTL. `[I]` (not tested). |
| Second-node invalidation test | Skipped in test suite (`[Fact(Skip = "Delay")]` on `Second_Client_Set_Same_Key_Should_Get_New_Value`, `test/EasyCaching.UnitTests/CachingTests/HybridCachingTest.cs:138`). `[V]` |

### 6.3 Retries, timeouts, circuit breaking

- Polly retry+fallback exists **only** for bus publish inside `HybridCachingProvider` (`:103-117`). No retries for cache get/set/remove against Redis/Memcached/SQLite, no timeouts in EasyCaching itself beyond what the underlying clients provide (Redis `SyncTimeout`/`AsyncTimeout` options in `RedisDBOptions.cs:22-27`), and no circuit breaker (`// Circuit Breaker may be more better` at `HybridCachingProvider.cs:196, 229, 268`). `[V]`
- Interceptor `IsHighAvailability=true` (default) is the only other fail-safe: cache access failures are logged and the method runs without caching (`AspectCore/EasyCachingInterceptor.cs:122-133, 219-223, 270-274`). `[V]`
- Local-first ordering: `Set` writes L1 before L2, so if the L2 write fails the local node still serves the new value from L1 while other nodes do not have it in L2 after invalidating L1 (`:412-433`). `[I]` from code ordering.
- Time-based expiration only; no sliding expiration, no idle eviction policy hooks (except InMemory size-based last-access eviction), no per-item priority, no tag-based eviction. `[V]`

### 6.4 Concurrency and thread-safety notes

- InMemory: `ConcurrentDictionary` with immutable `CacheEntry` replacement; size counter uses `Interlocked`; the `_cacheSize` overwrite-increment quirk is described in §5. `[V]`
- Redis: StackExchange.Redis multiplexer is thread-safe; `SetAll` fires async writes inside a batch without awaiting; `SetAllAsync` fans out `SetAsync` tasks with `Task.WhenAll` (`DefaultRedisCachingProvider.cs:429-440`; `DefaultRedisCachingProvider.Async.cs:260-273`). `[V]`
- Disk: file writes are per-key `FileStream`s; the key index file is rewritten by a timer thread (`SaveKeyToFile`) without coordination with `InitCacheKey`; multi-process access to the same `BasePath` is not coordinated. `[V]`/`[I]`
- SQLite/LiteDB: connection-per-call (`_cache => _dbProvider.GetConnection()` for SQLite — `DefaultSQLiteCachingProvider.cs:35`), Dapper calls; LiteDB `LiteDatabase` is used across threads via `LiteCollection` (thread-safe per LiteDB docs). `[V]` source; `[I]` library guarantees.
- DistributedLock: per-process `AsyncKeyedLock` plus remote lock; ping timer extends TTL; release is token-checked for Redis/CSRedis, Memcached lock provider per source. `[V]`

---

## 7. Performance and benchmark evidence

- **Benchmark project exists**: `test/EasyCaching.PerformanceTests` (net8.0, BenchmarkDotNet 0.13.2, `Microsoft.Extensions.Caching.Memory 6.0.0`).
  - `SetBenchmark` / `GetBenchmark` in `MemoryCacheBenchmark.cs` compare `InMemoryCaching` (without/with `SizeLimit = 10000`) against `Microsoft.Extensions.Caching.Memory` (`MemoryCacheBenchmark.cs:11-92`).
  - `SerializerBenchmark` compares Json, MessagePack, Protobuf for single/multi objects to `byte[]` and `ArraySegment<byte>` (`SerializerBenchmark.cs:16-110`).
  - `FasterKvBenchmark` exercises FasterKv (`FasterKvBenchmark.cs:25-134`); `RandomNextBenchmark`, `MBenchmark`, `MyPoco` are minor harnesses.
  - `Program.cs:7-19`: nearly all `BenchmarkRunner.Run<...>()` calls are **commented out**; the active entry is `new MBenchmark().Test()`. No benchmark result files, tables, or README/doc performance claims were found (searched docs and README for benchmark/performance numbers). `[V]`
- The project's only test-run evidence mechanism is the GitHub Actions workflow `.github/workflows/buildandtest.yml`, which starts Redis (6379, 6380, 6388) and Memcached (11211, 11212) service containers on `ubuntu-latest` and runs the unit test project with .NET 8 (`buildandtest.yml:1-40+`). `[V]`
- No published latency/throughput numbers, no load tests, no memory-footprint analysis for hybrid are in the repo. `[V]`

---

## 8. Dependencies, licensing, and compatibility

### 8.1 Packages, target frameworks, and third-party dependencies (from `.csproj` files at HEAD)

| Package | TFM(s) | Direct dependencies (besides project refs) |
|---|---|---|
| EasyCaching.Core | `netstandard2.0;net8.0` | MS.Extensions.Options.ConfigurationExtensions, DI, Logging (3.1.0 on ns2.0 / 8.0.x on net8.0); System.Diagnostics.DiagnosticSource 4.7.0 (ns2.0 only); **AsyncKeyedLock 7.0.1** (both) |
| EasyCaching.InMemory | `netstandard2.0;net8.0` | Core only |
| EasyCaching.Redis | `netstandard2.0;net8.0` | StackExchange.Redis 2.8.0 |
| EasyCaching.CSRedis | `netstandard2.0;net8.0` | CSRedisCore 3.8.671 |
| EasyCaching.Memcached | `netstandard2.0;net8.0` | EnyimMemcachedCore 2.5.4 |
| EasyCaching.SQLite | `netstandard2.0;net8.0` | Dapper 2.0.30; Newtonsoft.Json 13.0.2; Microsoft.Data.SQLite 3.1.0 (ns2.0) / 8.0.10 (net8.0); Microsoft.CSharp 4.7.0 (ns2.0) |
| EasyCaching.LiteDB | `netstandard2.0;net8.0` | LiteDB 5.0.13; Newtonsoft.Json 13.0.1; Microsoft.CSharp 4.7.0 |
| EasyCaching.Disk | `netstandard2.0;net8.0` | Core only |
| EasyCaching.FasterKv | `netstandard2.0;net8.0` | Microsoft.FASTER.Core 2.1.0 |
| EasyCaching.HybridCache | `netstandard2.0;net8.0` | Polly 7.2.0 |
| EasyCaching.ResponseCaching | **`netcoreapp3.1` only** | Core + `FrameworkReference Microsoft.AspNetCore.App` |
| EasyCaching.Serialization.Json | `netstandard2.0;net8.0` | Newtonsoft.Json 13.0.1 |
| EasyCaching.Serialization.SystemTextJson | `netstandard2.0;net8.0` | System.Text.Json 8.0.5 (ns2.0 only) |
| EasyCaching.Serialization.MessagePack | `netstandard2.0;net8.0` | MessagePack 2.5.187 |
| EasyCaching.Serialization.Protobuf | `netstandard2.0;net8.0` | protobuf-net 3.1.0 |
| EasyCaching.Serialization.MemoryPack | **`net8.0` only** | MemoryPack 1.9.7 |
| EasyCaching.Interceptor.AspectCore | `netstandard2.0;net8.0` | AspectCore.Core 2.3.0; AspectCore.Extensions.DependencyInjection 2.3.0 |
| EasyCaching.Interceptor.Castle | `netstandard2.0;net8.0` | Castle.Core 4.4.1; Autofac 6.3.0; Autofac.Extras.DynamicProxy 6.0.1; Autofac.Extensions.DependencyInjection 7.2.0; Microsoft.CSharp 4.7.0 (ns2.0) |
| EasyCaching.Bus.Redis | `netstandard2.0;net8.0` | StackExchange.Redis 2.5.43 (older than the provider's 2.8.0) |
| EasyCaching.Bus.CSRedis | `netstandard2.0;net8.0` | CSRedisCore 3.6.9 (older than the provider's 3.8.671) |
| EasyCaching.Bus.RabbitMQ | `netstandard2.0;net8.0` | RabbitMQ.Client 6.2.4; Microsoft.Extensions.ObjectPool 3.1.0 / 8.0.10 |
| EasyCaching.Bus.RabbitMQStream | `netstandard2.0;net8.0` | RabbitMQ.Client 6.2.4; ObjectPool; refs RabbitMQ bus project |
| EasyCaching.Bus.ConfluentKafka | `netstandard2.0;net8.0` | Confluent.Kafka 1.9.0 |
| EasyCaching.Bus.Zookeeper | `netstandard2.0;net8.0` | ZooKeeperNetEx 3.4.12.4 |
| Microsoft.Extensions.Caching.EasyCachingLib | **`netstandard2.0` only** | Microsoft.Extensions.Caching.Abstractions 3.1.0 |
| Test project | `net8.0` | **EasyCaching.BaseTest 1.9.4** (external shared test base classes), xunit 2.9.2, FakeItEasy 7.3.1, Microsoft.AspNetCore.TestHost 6.0.0, Microsoft.Extensions.Configuration.Json 6.0.0, Microsoft.NET.Test.Sdk 17.5.0 |
| Performance tests | `net8.0` | BenchmarkDotNet 0.13.2; Microsoft.Extensions.Caching.Memory 6.0.0 |

Observations:

- **Latest stable (v1.9.2, tag) targets `netstandard2.0;net6.0`**, not net8.0: `git show v1.9.2:src/EasyCaching.Core/EasyCaching.Core.csproj` shows `netstandard2.0;net6.0` with MS.Extensions 6.0.0 on net6.0; the move to net8.0 happened on `dev` in commit `173803e` (2024-10-26) and is **only in alpha packages** so far. A net8 application consuming the stable NuGet package therefore gets the `net6.0` assets. `[V]`
- Version skew inside one solution: Bus.Redis pins StackExchange.Redis 2.5.43 while Redis provider pins 2.8.0; Bus.CSRedis pins CSRedisCore 3.6.9 while CSRedis provider pins 3.8.671. NuGet unifies to the higher version at restore, but the packages were not built or tested against the same pins. `[I]`
- Old dependencies with limited recent maintenance: EnyimMemcachedCore 2.5.4, AspectCore 2.3.0, Castle.Core 4.4.1, Autofac 6.x, LiteDB 5.0.13, Confluent.Kafka 1.9.0, ZooKeeperNetEx 3.4.12.4, protobuf-net 3.1.0, Polly 7.2.0, Dapper 2.0.30. `[V]` (versions); `[I]` (maintenance judgement).
- `netcoreapp3.1`-only ResponseCaching cannot be referenced by net8.0 projects (NuGet compatibility warning/error) — it is effectively unusable in modern apps without retargeting. `[V]` TFM; `[I]` compatibility conclusion.
- **License:** MIT for the repository (`LICENSE:1-21`); all packages pack that LICENSE file. Third-party dependencies carry their own licenses (not audited here). `[V]` for MIT; dependency licenses not reviewed.

---

## 9. Non-features and gaps relevant to AI agents

Verified absences (searched case-insensitively across `src/`, `bus/`, `serialization/`, `interceptor/`, `extensions/`, `docs/`, `README.md` for `MCP`, `ModelContextProtocol`, `vector`, `embedding`, `semantic`, `LLM`, `agent`, `token` (only `CancellationToken`/parameter-name hits), `singleflight`, `stampede`, `thundering`, `backplane`, `OpenTelemetry`, `ActivitySource`, `metrics` — zero relevant hits; also read the complete public API):

1. **No semantic/vector caching or similarity lookup** — keys are exact strings; prefix/pattern matching only; no embeddings, ANN index, or nearest-neighbour retrieval.
2. **No token, cost, budget, or usage accounting** — values are opaque; TTL is caller-supplied `TimeSpan`; no cost-based eviction or per-request budget.
3. **No message/conversation model and no MCP/agent/tool API** — no chat history, sessions, or role-aware caching; no protocol server. EasyCaching is a library API only.
4. **No structured per-entry metadata or tags** — no tag-based invalidation, no per-entry size/priority, no sliding or idle TTL, no refresh-ahead, no `Refresh`/`RefreshAsync` (removed, `docs/Features.md:8`). The only bulk invalidation dimensions are key prefix and glob pattern.
5. **No tiering policy engine in hybrid** — no cost-aware placement, no soft TTL / hard TTL distinction, no stale-while-revalidate, no background refresh, no negative-lookup cache, no per-tier compression. Hybrid is strictly: read L1 → L2 → copy back; write L1+L2 → invalidate others.
6. **No durable or reliable invalidation** — bus messages are fire-and-forget with best-effort retry/fallback; no outbox, no message persistence, no ack/ordering guarantees across nodes, no version vector. Staleness window = L1 TTL (which can exceed L2 TTL by the local `MaxRdSecond`).
7. **No cross-language wire contract** — serialization is .NET-type-centric (Newtonsoft `TypeNameHandling.All` by default, MessagePack contractless, MemoryPack/Protobuf strongly typed). Sharing the cache with non-.NET services requires choosing JSON/Protobuf and externalizing the schema; no schema registry, no envelope versioning.
8. **No built-in observability integration** for OpenTelemetry metrics/traces, no eviction or latency histograms, no diagnostics for hybrid; only Hit/Miss counters per provider and DiagnosticSource events on non-hybrid providers.
9. **No stampede protection in hybrid, SQLite, LiteDB, FasterKv**; mutex approach in other providers relies on recursive retry and is not a proper single-flight.
10. **Hybrid API is incomplete vs `IEasyCachingProvider`** (no `Flush`, `GetByPrefix`, `GetAll`, `GetCount`, `GetExpiration`, `CacheStats`); no hybrid interceptor contract suite (`HybridCachingTest` does not inherit the base contract tests, `test/EasyCaching.UnitTests/CachingTests/HybridCachingTest.cs:17`).
11. **No memory+disk hybrid preset and no robust single-process disk cache** — the repo *does* ship disk/local persistent providers (`EasyCaching.Disk` file-per-key, SQLite, LiteDB, FasterKv), so "no disk cache" would be inaccurate. What is missing: (a) a hybrid that accepts a local disk provider as L2 — `HybridCachingProvider` rejects any L2 whose `IsDistributedCache` is false (`HybridCachingProvider.cs:90-93`), so a memory+disk two-tier setup on one node requires a custom `IEasyCachingProvider` wrapper; and (b) a disk store with a durable, crash-safe index (Disk's `key.dat` is rewritten by a timer; SQLite/LiteDB are database-backed alternatives).
12. **No cluster membership, no consistent hashing, no replication** — Redis cluster/sentinel support is delegated to StackExchange.Redis/CSRedis; CSRedis exposes sentinel/node-rule options. No sharding logic in EasyCaching itself.
13. **No backpressure, rate limiting, or bulkhead**; no per-tenant quotas; no encryption at rest (except whatever the backends/serializers provide).
14. **No "AutoConfigure" interceptor**; only manual attribute placement plus AspectCore/Castle registration.
15. **No agent-facing performance evidence** — no benchmark results checked in; no hybrid benchmark at all (benchmarks cover InMemory vs Microsoft MemoryCache, serializers, FasterKv).

---

## 10. Maintenance snapshot

| Signal | Observed value | Evidence |
|---|---|---|
| Latest stable release (NuGet) | **1.9.2**, published 2023-10-31 01:51 UTC | NuGet registration API for EasyCaching.Core, .HybridCache, .Redis, .InMemory, .Disk, .FasterKv, .LiteDB, .Serialization.MemoryPack, .ResponseCaching, .Bus.Redis, .Interceptor.AspectCore — all identical |
| Latest prerelease (NuGet) | `1.9.4-alpha20250317014249`, published 2025-03-17 01:43 UTC | Same NuGet query |
| Version in `dev` | 1.9.4 | `build/version.props:3-27` |
| Latest tag in git | `v1.9.2` (2023-10-31); 39 tags total | `git for-each-ref refs/tags` |
| HEAD commit | 2025-03-17 (`0ce6bd0`), "update action due to out of data version (#565)" | `git log -1` |
| Recent commit themes (40 visible on shallow `dev`) | Redis `SortedSetLength` fix (#562, 2024-12-25); STJ escaping (#561); MessagePack bump (#555); **net8 upgrade (#553, 2024-10-26)**; MemoryPack serializer added (#536); StackExchange.Redis 2.8 + `KeyCopy` (#543); hybrid `IConfiguration` binding for `ThrowIfDistributedCacheError`/`FlushLocalCacheOnBusReconnection` (#549); AsyncKeyedLock 7 (#541/#546); MemoryLock perf (#531); Disk lock/exceptions fixes (#529, #532); FasterKv package (#519, #518); `CacheNulls` default → true (#508, 2023-11-20) | `git log` |
| Release automation | `.github/workflows/release.yml` pushes `alpha`-suffixed packages on every push to `dev`/`master`/`main`; `release_stable.yml` present; `buildandtest.yml` runs tests with Redis/Memcached service containers on push/PR | `.github/workflows/*.yml` |
| Activity since 2025-03-17 | None observed in clone (HEAD is the newest commit); no stable release since 2023-10-31 | git metadata + NuGet API |
| Age as of 2026-12-22 | Latest stable: ~3 years 1.7 months; HEAD commit: ~1 year 9.2 months | arithmetic on dates above |
| Contributors / governance | README and csproj list owners `ncc; Catcher Wong` and other module owners (`maikebing` for LiteDB, `InCerry` for FasterKv); member project of .NET Core Community (NCC) badge | `README.md:6`; csproj `<Owners>` |
| Issue/PR health | Not measured (no GitHub API query for open issues/PRs) | — |

**Assessment:** the project is in low-activity/gradual-maintenance mode. A net8-compatible line (1.9.4) exists only as continuously rebuilt alpha packages from `dev`; the stable line (1.9.2) predates the net8 upgrade and several correctness/feature changes. For production due diligence, treat stable 1.9.2 as the supported artifact and the alpha feed as unsupported.

---

## 11. Source index

Primary files consulted for the claims above (all repo-relative at `0ce6bd0`):

**Core**

- `src/EasyCaching.Core/IEasyCachingProviderBase.cs`, `IEasyCachingProvider.cs`, `IHybridCachingProvider.cs`, `IRedisCachingProvider.cs`, `EasyCachingAbstractProvider.cs`, `EasyCachingAbstractBus.cs`, `SearchKeyPattern.cs`, `EasyCachingException.cs`
- `src/EasyCaching.Core/Configurations/BaseProviderOptions.cs`, `BaseRedisOptions.cs`, `BaseRabbitMQOptions.cs`, `EasyCachingOptions.cs`, `EasyCachingInterceptorOptions.cs`, `EasyCachingServiceCollectionExtensions.cs`, `EasyCachingApplicationBuliderExtensions.cs`
- `src/EasyCaching.Core/Bus/EasyCachingMessage.cs`, `IEasyCachingBus.cs`, `IEasyCachingPublisher.cs`, `IEasyCachingSubscriber.cs`, `NullEasyCachingBus.cs`
- `src/EasyCaching.Core/ProviderFactory/DefaultEasyCachingProviderFactory.cs`, `DefaultHybridProviderFactory.cs`
- `src/EasyCaching.Core/Stats/CacheStats.cs`, `CacheStatsCounter.cs`, `StatsType.cs`; `Internal/ProviderInfo.cs`, `CachingProviderType.cs`, `EasyCachingConstValue.cs`, `RandomHelper.cs`, `CacheValue.cs`, `ArgumentCheck.cs`
- `src/EasyCaching.Core/Diagnostics/EasyCachingDiagnosticListenerExtensions.cs`, `EventData.cs`, `Before*EventData.cs`
- `src/EasyCaching.Core/Serialization/IEasyCachingSerializer.cs`
- `src/EasyCaching.Core/Interceptor/EasyCachingAbleAttribute.cs`, `EasyCachingPutAttribute.cs`, `EasyCachingEvictAttribute.cs`, `EasyCachingInterceptorAttribute.cs`, `DefaultEasyCachingKeyGenerator.cs`, `ParameterCacheKeys.cs`, `ICachable.cs`, `IEasyCachingKeyGenerator.cs`
- `src/EasyCaching.Core/DistributedLock/*.cs` (options, factories, `DistributedLock.cs`, `MemoryLock.cs`)

**Hybrid**

- `src/EasyCaching.HybridCache/HybridCachingProvider.cs` (all 1002 lines), `Configurations/HybridCachingOptions.cs`, `Configurations/HybridCacheOptionsExtension.cs`, `Configurations/EasyCachingOptionsExtensions.cs`, `NotFoundCachingProviderException.cs`

**Providers**

- InMemory: `src/EasyCaching.InMemory/DefaultInMemoryCachingProvider.cs`, `.Async.cs`, `Configurations/*.cs`, `Internal/InMemoryCaching.cs`, `Internal/InMemoryCachingOptions.cs`, `Internal/IInMemoryCaching.cs`, `Internal/DeepClonerGenerator.cs`, `Internal/InternalExt.cs`
- Redis: `src/EasyCaching.Redis/DefaultRedisCachingProvider*.cs` (10 files), `Configurations/*.cs`, `DistributedLock/*.cs`
- CSRedis: `src/EasyCaching.CSRedis/DefaultCSRedisCachingProvider*.cs`, `Configurations/*.cs`, `DistributedLock/*.cs`
- Memcached: `src/EasyCaching.Memcached/DefaultMemcachedCachingProvider*.cs`, `Configurations/*.cs`, `DistributedLock/*.cs`
- SQLite: `src/EasyCaching.SQLite/DefaultSQLiteCachingProvider*.cs`, `Configurations/ConstSQL.cs`, `SQLiteDBOptions.cs`, `SQLiteOptions.cs`
- LiteDB: `src/EasyCaching.LiteDB/DefaultLiteDBCachingProvider*.cs`, `CacheItem.cs`, `Configurations/*.cs`
- Disk: `src/EasyCaching.Disk/DefaultDiskCachingProvider.cs`, `.Async.cs`, `Configurations/*.cs`, `Internal/*.cs`
- FasterKv: `src/EasyCaching.FasterKv/DefaultFasterKvCachingProvider.cs`, `.Async.cs`, `Configurations/FasterKvCachingOptions.cs`, `StoreFunctions.cs`
- ResponseCaching: `src/EasyCaching.ResponseCaching/EasyCachingResponseCachingMiddleware.cs`, `EasyCachingResponseCache.cs`, `EasyCachingResponseCachingServiceCollectionExtensions.cs`, `ResponseCachingOptions.cs`, `ResponseCachingKeyProvider.cs`, `ResponseCachingPolicyProvider.cs`

**Bus, serialization, interceptors, extensions**

- `bus/EasyCaching.Bus.Redis/DefaultRedisBus.cs`, `Configurations/*.cs`
- `bus/EasyCaching.Bus.RabbitMQ/DefaultRabbitMQBus.cs`, `Configurations/*.cs`; `bus/EasyCaching.Bus.RabbitMQStream/DefaultRabbitMQStreamBus.cs`
- `bus/EasyCaching.Bus.CSRedis/DefaultCSRedisBus.cs`; `bus/EasyCaching.Bus.ConfluentKafka/DefaultConfluentKafkaBus.cs`; `bus/EasyCaching.Bus.Zookeeper/DefaultZookeeperBus.cs`
- `serialization/EasyCaching.Serialization.*/Default*Serializer.cs` and `Configurations/*.cs`
- `interceptor/EasyCaching.Interceptor.AspectCore/EasyCachingInterceptor.cs`, `AspectCoreInterceptorServiceCollectionExtensions.cs`; `interceptor/EasyCaching.Interceptor.Castle/EasyCachingInterceptor.cs`, `CastleInterceptorServiceCollectionExtensions.cs`
- `extensions/Microsoft.Extensions.Caching.EasyCachingLib/EasyCachingRedisCache.cs`, `EasyCachingRedisCacheServiceCollectionExtensions.cs`

**Tests, benchmarks, docs, build**

- `test/EasyCaching.UnitTests/**` (xUnit; `CachingTests/HybridCachingTest.cs`, provider tests, `InterceptorTests/*`, `ResponseCachingTests/*`, `Diagnostics/*`, `DistributedLock/*`, `SerializerTests/*`); `test/EasyCaching.PerformanceTests/*`
- `docs/Features.md`, `docs/ToDoList.md`, `docs/Hybrid.md`, `docs/HybridCachingProvider.md`, `docs/InterceptorOverview.md`, `docs/AspectCore.md`, `docs/Castle.md`, `docs/SerializerOverview.md`, `docs/BinaryFormatter.md`, `docs/In-Memory.md`, `docs/Disk.md`, `docs/FactoryOverview.md`, `docs/index.md`, `mkdocs.yml`
- `README.md`, `LICENSE`, `build/version.props`, `build/releasenotes.props`, `build/BuildScript.cs`, `EasyCaching.sln`, `.github/workflows/*.yml`
- Project files: all 25 package `*.csproj` files plus `test/*/*.csproj`, `sample/*/*.csproj`

**Searches performed for non-features** (no relevant hits): `MCP`, `ModelContextProtocol`, `vector`, `embedding`, `semantic`, `LLM`, `singleflight`, `stampede`, `thundering`, `backplane`, `OpenTelemetry`, `ActivitySource`, `AutoConfigure`, `AutoCach`, `sliding` (in `src/`, `bus/`, `serialization/`, `interceptor/`).
