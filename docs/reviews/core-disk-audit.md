# Core and disk reliability audit

Date: 2026-12-23.
Scope: `crates/agentcache-core` and `crates/agentcache-disk`.
Method: read-only code review, existing test execution, and external reproduction crate.
No product source files, tests, manifests, or README files were modified.
The only repository change is this report.

Authoritative references used:

- `AGENTS.md`
- `docs/v0.1-spec.md` (sections 3, 4, and 8)
- `docs/security.md`

Terms used in this report:

- **Entry**: a cache `Entry` value and its metadata.
- **Row**: a row in SQLite `entries`.
- **Blob file**: a payload file in `<cache_dir>/blobs/`.
- **Inner mutex**: `SqliteDiskStore.inner`, which guards `Inner` (`conn` and `counters`).
- **Generation mutex**: `GenerationTracker.state`.
- **Flight**: one in-process single-flight slot (`Flight`).
- **Leader**: the caller that runs the loader for a flight.
- **Waiter**: a caller that waits on an existing flight.
- **Wall clock**: `SystemTime::now()` through `system_now_ms()` or `SystemClock`.
- **Injected clock**: the `Clock` passed to `HybridCache::open`.

## 1. Baseline and reproduction environment

Baseline command run in the workspace root:

```sh
cargo test -p agentcache-core -p agentcache-disk
```

Result: 174 passed, 0 failed across unit, integration, and doc tests.

Reproduction crate location:

```text
C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\
```

Recorded output of all reproductions:

```text
C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\repro-results.log
```

Commands used to build and run the reproduction crate:

```sh
export RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-msvc
export CARGO_TARGET_DIR='C:\Users\garen\AppData\Local\Temp\opencode\repro-target'
cargo build --release --offline \
  --manifest-path 'C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\Cargo.toml'
BIN='/c/Users/garen/AppData/Local/Temp/opencode/repro-target/release/core-disk-repro.exe'
timeout 60 "$BIN" blob_dedup_race
```

Each reproduction ran as a separate process under `timeout`.
All reproduction processes exited before this report was written.
No reproduction daemon or background process was left running.

## 2. Confirmed findings summary

| ID | Severity | Location | Summary |
| --- | --- | --- | --- |
| F-01 | High | `store.rs:816-841`, `store.rs:995-999` | Blob file writes and cleanup run outside the `inner` mutex. Concurrent deletes unlink blobs of committed rows. |
| F-02 | High | `store.rs:970-972`, `store.rs:1207-1243` | `u64 as i64` timestamp casts and `prune_all` delete fresh and still-stale entries. |
| F-03 | High | `hybrid.rs:493-524`, `l1.rs:279-286` | `delete(expected_version)` prefers disk over L1. It deletes newer L1 values and cannot delete current L1 values. |
| F-04 | Medium | `hybrid.rs:745-804` | Loader failures cause serial N-loader retries and O(N²) lookups and disk reads. `load_coalesced` doc does not match counts. |
| F-05 | Medium | `hybrid.rs:792-794`, `hybrid.rs:457-463` | `get_or_load` does not coalesce results that L1 does not retain. Callers receive different values. |
| F-06 | Medium | `hybrid.rs:115-123`, `hybrid.rs:768-773` | Re-entrant or cyclic `get_or_load` blocks forever. The flight slot never expires and blocks later callers. |
| F-07 | Medium | `generation.rs:450-465` | Generation mutex is held across `save_generation` disk writes. Unrelated L1 reads stall for full disk latency. |
| F-08 | Medium | `store.rs:380`, `store.rs:903` | Disk recovery and quota eviction use the wall clock while core uses the injected clock. Reopen deletes fresh entries. |
| F-09 | Medium | `store.rs:615`, `store.rs:647-688` | Quarantine files grow without bound at runtime outside disk quotas. File writes run under the inner mutex. |
| F-10 | Low | `hybrid.rs:387-388`, `hybrid.rs:792-794` | `get_or_load` can return `GetState::Fresh` for an entry that has already expired. |
| F-11 | Low | `hybrid.rs:279-286` | A mismatched `key_hash` column is never removed or quarantined. Every read repeats disk errors. |
| F-12 | Low | `store.rs:631-632`, `store.rs:644` | `quarantined` counter increments even when quarantine write fails and no copy is kept. |
| F-13 | Low | `key.rs:140`, `key.rs:289-290` | Canonical components over 64 KiB return `too_large` in core and `invalid_input` over HTTP. |
| F-14 | Low | `store.rs:225-227`, `store.rs:438-446` | `DiskConfig` quota scope patterns are not validated on open. Invalid patterns silently disable quotas. |

Severity counts: Critical 0, High 3, Medium 6, Low 5.

---

## 3. High severity confirmed bugs

### F-01. Blob file lifecycle outside the `inner` mutex loses committed entries (High)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:814-838` (`SqliteDiskStore::save` writes blob files before `lock_inner`).
  - `crates/agentcache-disk/src/store.rs:841` (`lock_inner` acquired after blob write).
  - `crates/agentcache-disk/src/store.rs:995-999` (`save` failure cleanup calls `fs::remove_file` after the guard drops).
  - `crates/agentcache-disk/src/store.rs:1664-1693` (`write_blob_atomic` reads, writes temporary file, and renames without the mutex).
  - `crates/agentcache-disk/src/store.rs:327-377` (`recover` removes `*.tmp` files and unreferenced blob files under the mutex).
  - `crates/agentcache-disk/src/store.rs:448-468` (`remove_blob_if_unreferenced` unlinks unreferenced blobs).

- **Root cause**:
  All blob file deletions in the store run while the caller holds the `inner` mutex.
  `save` is the only method that creates or removes blob files outside the `inner` mutex.
  Unencrypted blob files have content-addressed names `<sha256>.blob`.
  Two different keys with the same value share one blob file.
  A writer `save` for key B can write or reuse that blob file before it locks the `inner` mutex.
  A concurrent `delete` of key A can then drop the last committed reference to that blob file.
  The `delete` commits, sees zero row references, and unlinks the blob file.
  The writer then acquires the `inner` mutex and commits its row for key B.
  Key B is committed with `Ok(())`, but its blob file no longer exists.
  Two further paths have the same root cause:
  1. On `save` failure, lines 995-999 run after the `inner` guard drops. They remove a newly created blob with `fs::remove_file` without checking row references. Another thread can commit a reference to that blob before this unlink runs.
  2. `recover` is `pub fn recover(&self)` and runs at any time. It deletes `*.tmp` files and unreferenced files in `blobs/` while another thread's `save` writes blobs outside the `inner` mutex.

- **Reproduction**:
  The full program is `repro_blob_dedup_race` and `repro_recover_race` in the reproduction crate.
  Run these steps:
  1. Set `blob_threshold_bytes = 1024` and `max_disk_bytes = 8 GiB` so quota eviction never runs.
  2. Save four values `V_0..V_3` of 64 KiB under keys `holder-0..holder-3`. Each `V_t` maps to one blob file `H_t.blob`.
  3. Start four threads that loop on `delete("holder-t")` then `save("holder-t", V_t)`.
  4. Start twelve writer threads. Thread `(t, w)` owns only keys `own-t-0..own-t-2` with value `V_t`.
  5. Each writer loops: delete its own key, `save` its own key, then immediately `load` its own key.
  6. Run for three seconds and compare `save` results with immediate `load` results.
  7. For the `recover` case, run four threads saving new 1 MiB blob values.
  8. In parallel for step 7, call `store.recover()` in a loop for three seconds from a fifth thread.

  Observed result from `repro-results.log`:

  ```text
  HIT: save(own-2-0) Ok(()) then immediate load Ok(None) — committed blob lost!
  blob race summary (3s run): missing/corrupt hits=138, load_errors=0, save_errors=0, disk.evictions=0 (must be 0), disk.corruptions=138, disk.quarantined=138
  ```

  Two earlier runs gave 146 and 159 lost rows in three seconds.
  Every hit had `save` return `Ok(())` and `load` return `Ok(None)` with zero evictions.
  `load` detected the missing blob as corruption, wrote quarantine files, and deleted the fresh row.

  Observed `recover` race result from `repro-results.log`:

  ```text
  save Ok=77 vs save Err=1646 after 3943 recover() calls
  sample save error: storage_error: failed to write blob '1945cf...blob': The system cannot find the file specified. (os error 2)
  ```

- **Why this violates spec and reliability**:
  - `docs/v0.1-spec.md` section 3.6 (`set`) returns `persisted = true` after `disk.save` succeeds.
  - Through `HybridCache`, this lost row also enters L1 and returns `persisted = true`.
    L1 hides the loss until eviction or restart. Then `get` returns a miss for a value reported as persisted.
  - Section 4 of the spec requires atomic blob writes and blob deletion only when unreferenced.
  - `agentcache-disk/README.md` states: "The store deletes a blob file only when no entry references its name."
  - The same README and `docs/architecture.md:442` state that blob file I/O runs one at a time under one mutex. The code breaks that assumption.

- **Smallest fix**:
  1. Acquire `let mut guard = self.lock_inner();` in `save` before `write_blob_atomic`.
  2. Keep that guard for the database transaction, the post-commit `remove_blob_if_unreferenced` calls, and failure cleanup.
  3. Replace lines 995-999 `fs::remove_file` with `self.remove_blob_if_unreferenced(&guard.conn, name)` after transaction rollback.
  4. Remove the now-unneeded `preexisting` boolean tracking.
  5. In `write_blob_atomic`, drop the full `fs::read` content comparison for content-addressed names. A file of the same length at `<sha256>.blob` already holds that content. Or always write the temporary file and rename.
  Moving these calls under the existing mutex adds no new lock and closes every listed interleaving.

- **Regression test idea**:
  Add an integration test `concurrent_dedup_blob_writes_do_not_lose_committed_blobs`.
  Use the four-key-group loop above with `max_disk_bytes` large enough to forbid evictions.
  Assert `evictions == 0` and assert every `save` followed by `load` on untouched keys returns `Some(value)`.
  Existing test `concurrent_load_save_and_delete_stress` (`tests/disk_basics.rs:425`) uses distinct namespaces and values per thread, so it never shares a blob across threads.

---

### F-02. Timestamp `u64` to `i64` truncation and `prune_all` delete live entries (High)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:970-972` (`meta.created_at_ms as i64`, `meta.fresh_until_ms as i64`, `meta.stale_until_ms.map(|value| value as i64)`).
  - `crates/agentcache-disk/src/store.rs:1348-1350` (`system_timestamp` does `value_ms as i64`).
  - `crates/agentcache-disk/src/store.rs:1207`, `1215-1243` (`prune_expired` sets `prune_all` and runs `DELETE FROM entries` without a `WHERE` clause).
  - `crates/agentcache-disk/src/store.rs:1615` (`select_victim` binds `system_timestamp(now_ms)`).
  - `crates/agentcache-core/src/hybrid.rs:388-397` (`store` checks only `u64` `checked_add` overflow).
  - `crates/agentcache-core/tests/hybrid_cache.rs:415-420` (`timestamp_overflow_is_checked` asserts `stale_until_ms == u64::MAX` is allowed and stored).

- **Root cause**:
  Core computes `fresh_until_ms` and `stale_until_ms` as `u64` and allows values up to `u64::MAX`.
  `max_ttl_ms` and `max_stale_ms` are user-configurable `u64` limits with no `i64::MAX` cap.
  `SqliteDiskStore::save` casts these timestamps to `i64` with `as i64`.
  Any timestamp above `i64::MAX` wraps to a negative integer in SQLite columns.
  The `meta_json` text column keeps the correct `u64` value.
  `load` decodes `meta_json`, so `load` and `get` treat the entry as fresh or stale.
  `prune_expired`, `recover`, and `select_victim` compare the negative SQLite columns.
  They treat a negative `fresh_until_ms` or `stale_until_ms` as already elapsed at any normal time.
  A `created_at_ms` above `i64::MAX` also wraps negative, so `select_victim` sorts it oldest-first for FIFO eviction.
  Separately, `prune_expired` skips timestamp predicates entirely when `now_ms > i64::MAX` and deletes every row in `entries`.
  That deletes entries whose `stale_until_ms` is `u64::MAX` and which are still inside their stale window.

- **Reproduction**:
  Self-contained test against public APIs:

  ```rust
  // Test A: Direct DiskStore contract
  let dir = TempDir::new(); // any empty temp directory
  let store = SqliteDiskStore::open(DiskConfig::new(dir.path())).unwrap();
  let mut e = stored_entry_with_fresh_until("ns", "k1", b"value-1", u64::MAX);
  store.save(&e).unwrap();
  assert!(store.load("ns", &e.disk_id).unwrap().is_some());
  let removed = store.prune_expired(10_000).unwrap(); // BUG: returns 1, expected 0

  // Test B: End-to-end HybridCache with real SQLite and L1 disabled
  let start_ms = i64::MAX as u64 - 50;
  let clock = Arc::new(ManualClock::new(start_ms)); // now_ms() == start_ms
  let mut policy = Policy::default();
  policy.limits.max_memory_bytes = 0;
  let store = Arc::new(SqliteDiskStore::open(DiskConfig::new(other_dir))).unwrap();
  let cache = HybridCache::open(store, policy, clock).unwrap();
  let mut req = SetRequest::new("ns", KeySpec::raw("k"), b"payload".to_vec(), 1000);
  req.persistence = Persistence::Disk;
  cache.set(&req).unwrap();
  assert_eq!(cache.get(&GetRequest::new("ns", KeySpec::raw("k"))).unwrap().state, GetState::Fresh);
  let pruned = cache.prune().unwrap(); // BUG: pruned.disk_removed == 1
  ```

  Run the reproduction crate subcommand `timestamp_i64_wrap`.
  Observed result from `repro-results.log`:

  ```text
  before prune: load=Some, fresh_until_ms=18446744073709551615, state_at_10000=Fresh
  prune_expired(10_000) returned removed=1 (expected 0); load after = false
  set ok: persisted=true, fresh_until_ms=9223372036854776757 (> i64::MAX = 9223372036854775807)
  get before prune (at now=9223372036854775757): state=Fresh
  prune at now=9223372036854775757: disk_removed=1 (expected 0, entry fresh until 9223372036854776757); get after prune=Miss
  prune_expired(9223372036854785807) on entry fresh until 18446744073709551515: removed=1 (expected 0)
  prune_expired(9223372036854785807) on entry stale until 18446744073709551515 (stale_until=u64::MAX): removed=1 (expected 0); load after = false
  ```

- **Why this violates spec and reliability**:
  - Section 3.3 of the spec requires checked overflow in TTL math. Checking `u64` overflow is not enough when storage columns are `i64`.
  - `DiskStore::prune_expired` (`core/src/disk.rs:78-80`) removes only entries whose fresh and stale windows have both elapsed at `now_ms`.
  - Section 3.6 of the spec (`prune`) says prune removes expired entries. Here `get` reports Fresh immediately before and `prune` deletes the entry.
  - With L1 enabled, L1 keeps serving the entry until restart. Disk loses it silently.

- **Smallest fix**:
  1. In `HybridCache::store` and `SqliteDiskStore::save`, reject timestamps above `i64::MAX` with `CacheError::InvalidInput`.
     Use existing `u64_to_sqlite` for `created_at_ms`, `fresh_until_ms`, and `stale_until_ms` instead of `as i64`.
  2. In `prune_expired`, bind `i64::try_from(now_ms).unwrap_or(i64::MAX)` and delete the `prune_all` branch and the `DELETE FROM entries` statement. Always use the single `WHERE fresh_until_ms <= ?1 AND (stale_until_ms IS NULL OR stale_until_ms <= ?1)` predicate.
  3. Apply the same `try_from` check to `created_at_ms` so FIFO order never sees negative wrap.

- **Regression test idea**:
  Test `fresh_until_ms = i64::MAX` and `stale_until_ms = i64::MAX` at `now_ms = i64::MAX - 1`.
  Assert `set` succeeds or fails consistently and `prune` never removes an entry classified Fresh or Stale.
  Add `HybridCache` test with manual clock near `i64::MAX` and real `SqliteDiskStore` asserting `prune` keeps fresh entries.

---

### F-03. `delete(expected_version)` can delete a newer version and cannot delete the current version (High)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:493-524` (`HybridCache::delete`).
  - `crates/agentcache-core/src/l1.rs:279-286` (`L1Cache::peek_version` ignores entry state).

- **Root cause**:
  `lookup_prepared` (`hybrid.rs:258-265`) reads L1 first and serves a fresh or allowed-stale L1 entry before consulting disk.
  `store` for `MemoryOnly` (`hybrid.rs:455-476`) writes only L1 and leaves any older disk row in place.
  In `delete`, lines 516-519 pick `disk_version` whenever disk holds a row and consult L1 only when disk returns `None`.
  Therefore `get` and `delete(expected_version)` disagree on which entry is current.
  This happens after a memory-only `set` over an existing disk entry.
  That includes `persistence = "memory"` and `persistence = "auto"` with `restricted` sensitivity without encryption.
  It is reachable over the HTTP daemon API with `/v1/set` and `/v1/delete`.

- **Reproduction**:
  Self-contained test:

  ```rust
  let store = Arc::new(SqliteDiskStore::open(DiskConfig::new(temp_path)).unwrap());
  let cache = HybridCache::open(store, Policy::default(), Arc::new(SystemClock)).unwrap();

  let v1 = cache.set(&SetRequest::new("ns", KeySpec::raw("k"), b"v1-disk".to_vec(), 60_000)).unwrap().entry;
  let mut m2 = SetRequest::new("ns", KeySpec::raw("k"), b"v2-memory".to_vec(), 60_000);
  m2.persistence = Persistence::MemoryOnly;
  let v2 = cache.set(&m2).unwrap().entry;

  // get serves v2.
  assert_eq!(cache.get(&GetRequest::new("ns", KeySpec::raw("k"))).unwrap().entry.unwrap().meta.version, v2.version);

  // BUG: deleting only v1 deletes the newer v2.
  let d1 = cache.delete(&DeleteRequest::new("ns", KeySpec::raw("k")).with_expected_version(v1.version)).unwrap();
  assert!(d1.deleted);
  assert_eq!(cache.get(&GetRequest::new("ns", KeySpec::raw("k"))).unwrap().state, GetState::Miss);

  // Repeat setup: BUG: deleting current v2 by its exact version fails.
  // delete(expected_version = v2.version) returns deleted = false.
  ```

  Observed result from `repro-results.log` (subcommand `memory_only_shadow` and `micro_extra`):

  ```text
  served version == v2? true (served value="v2-memory"); delete(expected_version=v1_old) -> deleted=true; get after = Miss
  served value="w2-memory" (version matches w2? true); delete(expected_version=w2_current) -> deleted=false (expected true)
  ```

  Additional observation for `peek_version` (subcommand `micro_extra`):
  When L1 holds an expired memory-only entry and disk has no row, `get` returns `Miss`.
  Yet `delete(expected_version)` on that expired version returns `deleted=true`.
  `peek_version` returns versions of expired and generation-invalid entries without classification.

- **Why this violates spec and reliability**:
  - Section 3.6 of the spec (`docs/v0.1-spec.md:151`) states:
    - "if `expected_version` is present and current entry (L1 or disk) has a different version, return `{deleted:false}`".
    - "Optional `expected_version` semantics must never delete a newer version."
  - `docs/security.md:99` repeats: "`expected_version` on delete prevents a conditional delete from removing a newer write."
  - `docs/security.md:204` repeats: "conditional deletes cannot remove a newer version."
  - `docs/architecture.md:354` documents disk-first behavior to protect against a second cache instance sharing the same disk.
  - `docs/security.md:181` explicitly forbids two `HybridCache` instances from sharing one disk store. `cache.lock` also prevents it in production.
  - Existing test `delete_with_expected_version_uses_disk_as_authority_across_caches` (`tests/hybrid_cache.rs:739-795`) tests two instances over `FakeDisk`.
  - That cross-instance design choice breaks the supported single-instance and HTTP behavior.

- **Smallest fix**:
  1. Prefer the version of a current L1 entry over disk. Check L1 under the shard lock with `classify_entry` (or `l1.get(disk_id, true, now_ms, &generations)`), not `peek_version` without state check.
  2. Consult disk only when L1 has no current entry.
  3. If cross-instance tolerance is still desired for tests, prefer L1 whenever the L1 entry has `meta.persisted == false` (memory-only shadow). This fixes all memory-only shadow cases without breaking `delete_with_expected_version_uses_disk_as_authority_across_caches`.
  Option 1 is cleaner because cross-instance sharing is forbidden by `docs/security.md` and `cache.lock`. Update `architecture.md:354` and the cross-cache test if option 1 is chosen.

- **Regression test idea**:
  - Disk `set` v1 then memory `set` v2: `delete(expected_version = v1.version)` must return `false` and keep v2.
  - Same setup: `delete(expected_version = v2.version)` must return `true` and remove both L1 v2 and disk v1.
  - Expired memory-only L1 entry with `expected_version` must return `deleted: false`.

---

## 4. Medium severity confirmed bugs

### F-04. `get_or_load` failure path creates serial retry convoys and O(N²) cache and disk reads (Medium)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:745-804` (`HybridCache::get_or_load` loop).
  - `crates/agentcache-core/src/hybrid.rs:768-773` (`Claim::Wait` increments `load_coalesced` and loops without retry limit).
  - `crates/agentcache-core/src/hybrid.rs:796-800` (leader error drops guard and returns).
  - `crates/agentcache-core/src/hybrid.rs:140-152` (`FlightGuard::drop` wakes all waiters with `notify_all`).
  - `crates/agentcache-core/src/stats.rs:71-73` (`load_coalesced` doc).

- **Root cause**:
  On leader failure, the guard removes the flight and wakes all waiters.
  Every woken waiter runs `lookup_prepared` and then competes on the `flights` mutex.
  One waiter becomes the next leader and runs its own loader.
  All remaining waiters join a new flight, increment `load_coalesced` again, and wait again.
  Each caller repeats this until it wins leadership or finds a hit.
  A caller can wait on many flights before it runs its own loader or fails.
  The result is `N` serial loader runs on a shared origin outage, not one shared failure.
  Every round performs `lookup_prepared`, which takes `mutation_lock` and calls `disk.load` on L1 misses.

- **Reproduction**:
  Run subcommand `singleflight_error_storm` from the reproduction crate:
  1. Create 16 threads calling `get_or_load` on one missing key.
  2. Make loader 0 wait until `load_coalesced >= 15` so all 16 callers are in one flight.
  3. Make every loader sleep 20 ms and return `Err(CacheError::Storage("origin unavailable"))`.

  Observed result from `repro-results.log`:

  ```text
  N=16 concurrent get_or_load with failing loaders: errors_returned=16, load_attempts=16, load_errors=16, load_coalesced=120, gets=152, misses=152, MemDisk.loads=152, wall_time=326.7927ms
  ```

  The 20 ms loader latency becomes 326.8 ms for the last caller because 16 loaders run one after another.
  `load_coalesced = 120` equals `15 + 14 + ... + 1`.
  All 16 callers invoked their own loader, yet `load_coalesced` recorded 120 coalesced waits.

- **Why this violates spec and reliability**:
  - Section 3.6 of the spec says "Loader errors propagate; waiters retry after a failed load."
    Existing tests `loader_error_wakes_waiters_that_retry_and_succeed` and `waiter_retry_after_error_can_surface_its_own_error` require a waiter retry after leader failure.
  - Those tests do not require unbounded flight-hopping or O(N²) lookups.
  - Under an upstream outage, 100 concurrent callers trigger about 5,000 cache lookups and disk reads.
    They also run up to 100 serial upstream calls.
  - Under continuous arrivals of failing callers, one waiter can keep joining newer flights and starve without returning an error.
  - `CoreStats.load_coalesced` rustdoc (`stats.rs:71-73`) says "Number of `get_or_load` calls that waited ... instead of invoking their loader". In this test all 16 invoked their loader, but the counter reported 120.

- **Smallest fix**:
  1. Bound each caller to at most one retry after waiting on a failed flight. Track `retried: bool` and do not wait on a second flight after one failed wait.
  2. Better: store the outcome (`Result<Arc<Entry>, CacheError>` or `Result<Entry, CacheError>`) inside the flight slot. Let waiters receive `Err` from the same failed flight and retry at most once. Then retry only if a new flight must be attempted.
  3. Increment `load_coalesced` once per `get_or_load` call that returns another flight's result.
     Or update the rustdoc to state that it counts wait events.

- **Regression test idea**:
  - Test with 16 callers and always-failing loaders.
  - Assert total `disk.load` calls stay O(N), for example `<= 4 * N`.
  - Assert every caller finishes within a bounded multiple of one loader latency.
  - Keep `loader_error_wakes_waiters_that_retry_and_succeed` passing unchanged.

---

### F-05. `get_or_load` does not coalesce memory-only results that L1 cannot retain (Medium)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:792-794` (leader returns `outcome.entry` directly and drops the guard).
  - `crates/agentcache-core/src/hybrid.rs:457-463` (`store` calls `self.l1.put(...)` and ignores its `bool` return).
  - `crates/agentcache-core/src/l1.rs:233-240` (`L1Cache::put` returns `false` without storing when disabled or oversized).

- **Root cause**:
  `store` returns `Ok(StoredOutcome)` even when `l1.put` stores nothing.
  The leader returns `Ok(Fresh)` to itself and releases the flight.
  Each waiter wakes and re-checks L1 and disk.
  The entry is memory-only, so disk has nothing. L1 did not retain it either.
  Every waiter therefore misses and runs its own loader in turn.
  Coalesced callers receive different values and different random versions.

- **Reproduction**:
  Run subcommand `singleflight_nonretained` from the reproduction crate:
  1. Use `persistence = MemoryOnly` in every loader's `SetRequest`.
  2. Make loader 0 wait until `load_coalesced >= 7` so all 8 threads wait on its flight.
  3. Give each loader invocation a distinct byte value. Run once with `max_memory_bytes = 0`. Run once with `max_memory_bytes = 10` and 100-byte values.

  Observed result from `repro-results.log`:

  ```text
  [L1 disabled (max_memory_bytes=0)] callers=8, distinct values returned=8, distinct versions=8, load_attempts=8, load_coalesced=24
  [L1 enabled but value 100B > budget 10B] callers=8, distinct values returned=8, distinct versions=8, load_attempts=8, load_coalesced=20
  ```

  All 8 callers demonstrably waited on the same initial flight. All 8 received different results.

- **Why this violates spec and reliability**:
  - Section 3.6 of the spec (`docs/v0.1-spec.md:152`) requires one caller to run the loader on an in-process miss.
  - `docs/architecture.md:423` lists "One loader: Leader runs loader once" as the core property of in-process single-flight.
  - For non-deterministic loaders such as token fetches, different callers receive different answers from one coalesced call.
  - With default limits (`max_memory_bytes = 64 MiB`, `max_entry_bytes = 16 MiB`), L1 admits every value allowed by `max_entry_bytes`.
  - Defaults therefore trigger this bug when `max_memory_bytes = 0` (L1 disabled). That mode is explicitly supported by the spec.
  - Custom configurations with `max_memory_bytes < max_entry_bytes` also trigger it for values above `max_memory_bytes`.

- **Smallest fix**:
  Store the loaded `Entry` inside the `Flight` before completing it.
  Let waiters return the leader's stored `Entry` when the flight succeeded instead of requiring an L1 or disk hit.
  Re-check L1 and disk only when no flight outcome exists or when the caller chooses to retry after an error.

- **Regression test idea**:
  Run 8 callers with `max_memory_bytes = 0` and `persistence = MemoryOnly` with a slow counter-returning loader.
  Assert `load_attempts == 1` and all 8 callers receive the same value and version.
  Add a second test with `max_memory_bytes` smaller than the value size.

---

### F-06. Re-entrant, cyclic, or hung `get_or_load` calls block callers and keys forever (Medium)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:115-123` (`Flight::wait` has no timeout).
  - `crates/agentcache-core/src/hybrid.rs:756-773` (flight lookup and `Claim::Wait` without leader thread identity check).

- **Root cause**:
  A flight records only `done: Mutex<bool>` and a `Condvar`.
  It does not record the leader thread id and has no deadline.
  Suppose a loader calls `get_or_load` for the same `(namespace, disk_id)` on the same thread.
  It finds its own flight in the map and waits on itself.
  The leader can never finish, so `FlightGuard::drop` never runs.
  The flight stays in `self.flights` for the rest of the process lifetime.
  Every later `get_or_load` for that key in any thread also joins that flight and blocks forever.
  Two loaders that each call `get_or_load` on the other's key deadlock both threads in the same way.
  A loader that hangs on an external call without a timeout produces the same permanent key outage.

- **Reproduction**:
  Run subcommand `singleflight_reentrant_deadlock`:

  ```rust
  let c2 = cache.clone();
  let r = cache.get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), move || {
      let inner = c2.get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
          Ok(SetRequest::new("ns", KeySpec::raw("k"), b"inner".to_vec(), 60_000))
      });
      inner.map(|g| SetRequest::new("ns", KeySpec::raw("k"), g.entry.unwrap().value, 60_000))
  });
  ```

  Observed result from `repro-results.log`:

  ```text
  CONFIRMED DEADLOCK: re-entrant get_or_load on same key still blocked after 500ms (thread parked in Flight::wait on its own flight)
  ```

  The reproduction exited cleanly after printing, which confirms no hang in process cleanup was needed.

- **Why this violates reliability**:
  A single recursive cache lookup mistake permanently disables one cache key for the whole process.
  Subsequent unrelated callers with their own loaders never run their loaders. They block on the dead flight.
  A slow external origin with no client timeout also blocks every coalesced caller forever.
  In-process flights have no expiry, unlike daemon leases.

- **Smallest fix**:
  1. Add `leader_thread: std::thread::ThreadId` to `Flight`. Set it when creating the flight.
  2. In `Claim::Wait`, if `flight.leader_thread == std::thread::current().id()`, return `CacheError::invalid_input("re-entrant get_or_load for the same key")` immediately instead of waiting.
  3. Use `Condvar::wait_timeout` in `Flight::wait` with a bounded maximum wait (for example a generous cap, or configurable). On timeout, return `CacheError::Internal("single-flight wait timed out")` so waiters fail instead of hanging forever.

- **Regression test idea**:
  - Same-thread nested `get_or_load` on one key must return `Err` quickly.
    The inner call returns an error. The outer loader can propagate it or return its own `SetRequest`.
  - A loader that never returns must not block a waiter past the configured flight wait timeout.
    Use a short test-only timeout or a dropped-leader simulation.

---

### F-07. Generation mutex is held across disk writes and blocks all L1 reads (Medium)

- **Location**:
  - `crates/agentcache-core/src/generation.rs:450-465` (`GenerationTracker::bump` holds `self.lock()` across `disk.save_generation(&record)?`).
  - `crates/agentcache-core/src/generation.rs:300-301` (`is_current` acquires `state` lock).
  - `crates/agentcache-core/src/l1.rs:195-199` (`L1Cache::get` holds shard lock and calls `classify_entry`, which calls `is_current`).
  - `crates/agentcache-disk/src/store.rs:1080-1097` (`save_generation` runs autocommit `INSERT ... ON CONFLICT` with `synchronous=FULL` and no batch transaction).

- **Root cause**:
  `bump` locks `GenerationTracker.state` before reading `old` and releases it after `disk.save_generation` returns.
  The lock serializes all generation writes across all namespaces and all kinds.
  `L1Cache::get` runs without `mutation_lock` and takes `GenerationTracker.state` through `is_current` on every L1 lookup.
  Consequently every L1 hit in every namespace blocks for the duration of each SQLite generation write and WAL fsync.
  `invalidate_tags` and `erase_subjects` call `bump` once per tag or subject.
  A 32-tag invalidation performs 32 separate transactions and 32 WAL fsyncs while L1 reads keep stalling behind each one.
  The documented lock chain is `L1 shard lock` -> `GenerationTracker.state` -> `inner` mutex.

- **Reproduction**:
  Run subcommand `l1_gen_lock_stall`:
  1. Wrap `MemDisk` in a `DiskStore` whose `save_generation` sleeps 300 ms.
  2. Store and populate L1 for key `"k"` in namespace `"other"`.
  3. Start `invalidate_tags` for one tag in namespace `"ns-a"`.
  4. After 30 ms, time `cache.get` for `("other", "k")`.

  Observed result from `repro-results.log`:

  ```text
  L1 fast-path get in unrelated namespace 'other' took 269.6796ms (expected <2ms if L1 reads don't block on generation disk I/O); hit=true
  ```

  A simple memory-cache read in an unrelated namespace took 269.7 ms because of disk I/O in another namespace.

- **Why this violates reliability**:
  - `HybridCache` rustdoc (`hybrid.rs:161-166`) says "Reads served from L1 do not take this lock". They do not take `mutation_lock`, but they effectively serialize behind disk write latency in `invalidate_tags`.
  - During slow disk I/O or WAL contention, a single administrative `invalidate` freezes all tenant reads, including L1 hits.
  - `docs/security.md:232` notes one SQLite connection, but that alone does not require holding the generation lock during disk I/O.

- **Smallest fix**:
  1. Add a dedicated `bump_lock: Mutex<()>` in `GenerationTracker` to serialize writers against each other.
  2. Hold `bump_lock` across `save_generation`, but release `state` lock before calling `disk.save_generation`.
  3. Lock `state` briefly to read `old` and release it. Write to disk under `bump_lock`.
     Lock `state` again to write the new value and bump `epoch`.
  `invalidate_tags` on `HybridCache` still runs under `mutation_lock`. Readers never take `bump_lock`.
  Any `get` that completes before memory update is linearized before the invalidation's memory step, which has not returned yet.
  4. Also batch generation rows into one SQLite transaction (see KISS item K-4) to turn N fsyncs into one.

- **Regression test idea**:
  Use the slow `save_generation` wrapper above. Assert an L1 hit in another namespace completes in under 50 ms while a 300 ms `save_generation` is in progress.
  Add a concurrency test with two threads bumping the same tag 100 times each. Assert final generation equals 200 on disk and in memory.

---

### F-08. Disk recovery and quota eviction use the wall clock instead of the injected clock (Medium)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:380` (`recover` computes `let now_ms = system_now_ms();`).
  - `crates/agentcache-disk/src/store.rs:379-426` (`recover` deletes rows expired at that wall-clock time on `open`).
  - `crates/agentcache-disk/src/store.rs:903` (`save` quota loop uses `let now_ms = system_now_ms();` for `select_victim`).
  - `crates/agentcache-core/src/clock.rs:6-8` (`Clock` doc explicitly supports manual clocks for tests and simulations).
  - `docs/v0.1-spec.md:171` (spec §4 `recover()` contract lists `*.tmp` removal, unreferenced blob removal, and schema verification, not expired-row deletion).

- **Root cause**:
  `HybridCache` classifies entries with the injected `Clock`.
  `SqliteDiskStore` classifies expired rows for recovery and quota eviction with `SystemTime::now()`.
  `SqliteDiskStore::open` runs `recover()` before `HybridCache::open` exists, so no `Clock` can be supplied.
  Any `HybridCache` using a manual clock far from current wall time writes timestamps that the disk store considers long expired.
  Reopening the store deletes those fresh entries on open.

- **Reproduction**:
  Run subcommand `manual_clock_recover`:
  1. Open `SqliteDiskStore` and `HybridCache` with manual clock at `10_000` ms.
  2. `set` value with `ttl_ms = 60_000` (`fresh_until_ms = 70_000`) and `Persistence::Auto`.
  3. Flush and drop the cache and store.
  4. Reopen `SqliteDiskStore` (runs `recover`) and `HybridCache` with the same clock at `10_000` ms.
  5. Call `get`.

  Observed result from `repro-results.log`:

  ```text
  before reopen at clock=10_000: persisted=true, fresh_until_ms=70000, get=Fresh
  after reopen at same clock=10_000 (entry still fresh until 70_000): disk entries=0, get=Miss
  ```

- **Why this violates spec and reliability**:
  - The entry is fresh according to `HybridCache` (`now_ms = 10_000 < 70_000`). Disk `recover` deleted it as expired.
  - `docs/v0.1-spec.md` is the behavior source of truth. Its `recover()` specification at line 171 does not delete expired rows.
  - Expired rows are harmless without startup deletion. `get` never serves expired entries.
    `prune` and quota eviction already remove them with explicit `now_ms` values.
  - `store.rs:317` rustdoc, `agentcache-disk/README.md` Recovery step 4, and `docs/security.md:239` mention wall-clock expiry deletion in `recover`.
    Those documents also expose an API that conflicts with the `Clock` abstraction.
  - During runtime quota eviction (`store.rs:903`), `select_victim` also treats manual-clock fresh entries as expired.
    It then evicts those entries before older FIFO entries.

- **Smallest fix**:
  1. Remove the expired-entry deletion block from `SqliteDiskStore::recover` (lines 379-426).
     Keep `removed_expired_entries` on `RecoveryReport` for API compatibility. Set it to zero and update its doc comment.
  2. Do not add an automatic `prune_expired` call to `HybridCache::open`.
     Leave expiry pruning to explicit `prune`, `delete`, and quota eviction.
  3. Update `agentcache-disk/README.md` and `docs/security.md:239` to match spec §4 line 171.
     List only `*.tmp` files, orphan blobs, schema verification, and the quarantine cap.
  4. For `select_victim`, document the wall-clock approximation in rustdoc.
     Step 1 alone fixes data loss on reopen without changing the `DiskStore` trait.

- **Regression test idea**:
  Add `hybrid_roundtrip.rs` test with manual clock at `10_000` and reopen `SqliteDiskStore` plus `HybridCache`. Assert the entry still reads `Fresh`.

---

### F-09. Runtime quarantine storage is unbounded, outside quotas, and written under locks (Medium)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:27` (`MAX_QUARANTINE_FILES: usize = 128`).
  - `crates/agentcache-disk/src/store.rs:428` (`prune_quarantine` called only from `recover()`).
  - `crates/agentcache-disk/src/store.rs:647-688` (`try_write_quarantine` writes `.blob.bin` and hex-encoded `payload_hex` in `.json`).
  - `crates/agentcache-disk/src/store.rs:704-720` (`load` holds the `inner` mutex through `handle_corruption` and `write_quarantine`).
  - `crates/agentcache-core/src/hybrid.rs:270-272` (`lookup_prepared` holds `mutation_lock` while calling `disk.load`).

- **Root cause**:
  Every corrupt entry handled at runtime writes new files into `quarantine/`.
  `prune_quarantine` enforces the 128-record cap only during `recover()` at startup.
  Nothing prunes `quarantine/` while the store runs.
  Quarantine bytes are not included in `accounted_bytes`, `DiskStats.bytes`, or `max_disk_bytes` quota checks.
  For inline payloads, `payload_hex` doubles the byte count into hex text. `serde_json::to_vec` allocates another full copy of that JSON string.
  For blob payloads, `.blob.bin` copies the entire blob file.
  All of this I/O and allocation runs while holding the `inner` mutex.
  When called through `HybridCache::get`, it also holds `mutation_lock`.
  Additionally, `prune_quarantine` removes only `.blob.bin` files paired with a pruned `.json`.
  An orphan `.blob.bin` left by a crash between the two writes is never deleted by `recover`.

- **Reproduction**:
  Run subcommand `quarantine` (part B) from the reproduction crate:
  1. Save 140 entries with distinct 100 KiB blob values.
  2. After each save, overwrite that entry's blob file with `"corrupted"` and call `load`.
  3. Count files in `quarantine/` before and after dropping and reopening the store.

  Observed result from `repro-results.log`:

  ```text
  [runtime quarantine retention] quarantine files before restart = 280 (cap is 128 json + copies), corruptions=140, quarantined=140
  [runtime quarantine retention] quarantine files after reopen (recover cap) = 256
  ```

- **Why this violates reliability and spec spirit**:
  - `docs/v0.1-spec.md:25` and `docs/security.md:25` list byte budgets and quotas as runaway disk-use controls.
  - `docs/security.md:147` warns that removing a key makes every entry with that key corrupt on read and quarantined.
  - Suppose an operator drops an old key and then reads 10,000 encrypted 1 MiB blob entries.
    `load` moves every 1 MiB blob into `quarantine/` as `.blob.bin` copies.
    Live blobs are deleted, but `quarantine/` grows by 10 GiB outside `max_disk_bytes` until a restart.
  - Quarantine writes also serialize all requests behind JSON hex encoding and file I/O.
    Through `HybridCache`, they block `mutation_lock` as well as the `inner` mutex.

- **Smallest fix**:
  1. Enforce the 128-record retention cap at runtime after writing a quarantine record.
     Remove the oldest excess `.json` files and their `.blob.bin` copies when the count exceeds the cap.
     This can run inside the same short maintenance step that updates counters.
  2. Move `write_quarantine` file I/O outside the `inner` mutex. Keep row deletion and `remove_blob_if_unreferenced` inside the mutex first.
     Then drop the guard and write quarantine files from the already-owned `row` and `Corruption.blob_bytes` data.
     No SQLite data is needed by `try_write_quarantine`, so the row delete stays race-free.
     Re-acquire briefly or use atomics to update `quarantined` from the actual write result. This also fixes F-12.
  3. Clean up unpaired `*.blob.bin` files in `recover()` when no matching stem `.json` exists.

- **Regression test idea**:
  - Trigger 150 corrupt loads on one open store without reopening. Assert `.json` count in `quarantine/` is `<= 128`.
  - Simulate a leftover `orphan.blob.bin` in `quarantine/` and assert `recover()` removes it.

---

## 5. Low severity confirmed bugs

### F-10. `get_or_load` returns `Fresh` for an already-expired entry (Low)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:387-388` (`store` reads `now_ms` before `disk.save`).
  - `crates/agentcache-core/src/hybrid.rs:432` (`self.disk.save(&stored)` can take arbitrary time).
  - `crates/agentcache-core/src/hybrid.rs:792-794` (returns `GetResult::hit(GetState::Fresh, entry)` without reclassifying at return time).

- **Root cause**:
  The leader builds `entry` with `fresh_until_ms = t_start + ttl_ms` and then awaits `disk.save` synchronously.
  If `disk.save` takes longer than `ttl_ms`, `now_ms` at return exceeds `fresh_until_ms`.
  `get_or_load` still labels the entry `GetState::Fresh` and returns its bytes.
  An immediate `cache.get` on the same key returns `Miss`.

- **Reproduction**:
  Run subcommand `expired_returned_fresh`.
  Use a `DiskStore` wrapper that advances the manual clock by 5,000 ms inside `save`.
  Set `ttl_ms = 100`.
  Observed result from `repro-results.log`:

  ```text
  get_or_load returned state=Fresh with fresh_until_ms=1000100 while now=1005000 (already expired? true); immediate cache.get state=Miss
  ```

  Wall-clock callers also see this when `ttl_ms = 1` and a disk write stalls above 1 ms.

- **Why this violates spec**:
  - Spec §3.2 (`docs/v0.1-spec.md:70`): state is `fresh` only if `now < fresh_until_ms`.
  - `AGENTS.md:49`: "Expired or generation-invalid entries must never be served."
  - `lookup_prepared` re-reads the clock after taking `mutation_lock` (`hybrid.rs:271`) for exactly this reason, but the leader path does not.

- **Smallest fix**:
  In the leader success arm (`hybrid.rs:792`), classify `entry` with `self.clock.now_ms()` and `self.generations` before returning.
  Return `Fresh` if `Fresh`, `Stale` only if `req.allow_stale` and `Stale`, and otherwise call `lookup_prepared` or retry once if time remains.

- **Regression test idea**:
  Use the clock-advancing `DiskStore` wrapper from this audit. Assert `get_or_load` never returns `GetState::Fresh` when `clock.now_ms() >= entry.meta.fresh_until_ms`.

---

### F-11. Corrupt `key_hash` column is never removed or quarantined (Low)

- **Location**:
  - `crates/agentcache-core/src/hybrid.rs:279-286` (identity mismatch returns `record_miss()` after incrementing `disk_errors`, without deleting the row).
  - `crates/agentcache-disk/src/store.rs:712-717` (`load` copies `row.key_hash` into `StoredEntry` without validating its format).

- **Root cause**:
  `SqliteDiskStore::load` returns `StoredEntry` with `key_hash` from the row.
  It cannot recompute `key_hash` from `disk_id` because `key_hash` hashes `resolved_key`, which is not stored separately.
  `HybridCache` knows the expected `key_hash` and detects the mismatch.
  It returns a miss and increments `disk_errors`, but leaves the corrupt row on disk.
  Every subsequent `get` repeats the disk load, mismatch, and `disk_errors` increment forever.
  `disk.corruptions` stays zero, so operators watching `corruptions` (recommended in `docs/security.md:273`) see no corruption signal.

- **Reproduction**:
  Run subcommand `keyhash_tamper`:
  1. `set` one entry through `HybridCache`.
  2. Open a second SQLite connection and run `UPDATE entries SET key_hash = '<other 64-hex>'`.
  3. Read with `HybridCache` with L1 disabled three times.

  Observed result from `repro-results.log`:

  ```text
  after 3 reads of row with corrupted key_hash column: core.misses=3, core.disk_errors=3, disk.corruptions=0, disk.entries=1 (row never quarantined/healed)
  ```

- **Why this violates spec**:
  - Spec §3.5 (`docs/v0.1-spec.md:125`) says corrupt entries are handled inside the disk tier by quarantine/removal and incrementing `corruptions`, returning `Ok(None)`.
  - `docs/architecture.md:332` documents the current mismatch behavior as a miss plus `disk_errors`, so code and architecture doc agree here. Spec §3.5 disagrees on self-healing of corrupt rows.

- **Smallest fix**:
  In `lookup_prepared` on identity mismatch (already under `mutation_lock`), call `let _ = self.disk.delete(&prepared.namespace, &prepared.disk_id);` before returning the miss.
  This removes the bad row safely because `mutation_lock` prevents a concurrent local `set` from racing between `load` and `delete`.
  Increment `disk_errors` as before. `SqliteDiskStore::delete` removes unreferenced blob files too.

- **Regression test idea**:
  Insert a `StoredEntry` via `FakeDisk.insert_raw` or SQL with wrong `key_hash`. First `get` returns `Miss`. Assert disk row is gone (`disk.load` returns `Ok(None)`) and a later `set` plus `get` succeeds.

---

### F-12. `quarantined` counter increments when no quarantine copy was written (Low)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:615` (`self.write_quarantine(...)` returns `()`).
  - `crates/agentcache-disk/src/store.rs:643-645` (`write_quarantine` ignores `try_write_quarantine` error).
  - `crates/agentcache-disk/src/store.rs:631-632` (`corruptions` and `quarantined` both increment unconditionally).
  - `crates/agentcache-core/src/disk.rs:42-44` and `crates/agentcache-core/src/stats.rs:110-111` (state `quarantined` means a copy was kept / entry quarantined).

- **Root cause**:
  `try_write_quarantine` returns `std::io::Result<()>`.
  Its caller discards the result and cannot report whether a record was written.
  `quarantined` therefore measures removed corrupt rows, not retained quarantine records.

- **Reproduction**:
  Run subcommand `quarantine` (part A):
  1. Open a store and save one inline entry.
  2. Remove `quarantine/` directory and create a regular file at the path `<cache_dir>/quarantine`.
     Then `create_dir_all` inside `try_write_quarantine` fails.
  3. Corrupt `payload` in SQLite with a second connection and call `load`.

  Observed result from `repro-results.log`:

  ```text
  [quarantine write fails] load=false, corruptions=1, quarantined=1 (copy kept? false!), entries=0
  ```

- **Why this violates reliability and docs**:
  The row and its blob are permanently deleted and `quarantined` reports 1, yet no copy exists for inspection.
  `core/src/disk.rs:43` says "increment `corruptions` (and `quarantined` where a copy is kept)".
  `stats.rs:110` says "Corrupt entries quarantined for inspection".
  Note: `agentcache-disk/README.md` and `docs/architecture.md:273` say `quarantined` increments together with `corruptions`.
  So two doc sets disagree, and the counter name misleads operators when quarantine writes fail.

- **Smallest fix**:
  Make `write_quarantine` return `bool` (`self.try_write_quarantine(...).is_ok()`).
  Increment `quarantined` only when it returns `true`.
  Update `agentcache-disk/README.md` and `docs/architecture.md` to match `core/src/disk.rs:43`.

- **Regression test idea**:
  Use the regular-file-at-`quarantine/` trick in `agentcache-disk/tests/disk_recovery.rs`. Assert `corruptions == 1` and `quarantined == 0`.

---

### F-13. Canonical JCS size error code differs between core and HTTP (Low)

- **Location**:
  - `crates/agentcache-core/src/key.rs:139-144` (`KeySpec::jcs` returns `CacheError::TooLarge` with code `"too_large"`).
  - `crates/agentcache-core/src/key.rs:289-290` (`KeySpec::deserialize` maps `spec.validate()` error through `de::Error::custom(error.message())`).
  - `crates/agentcache-daemon/src/server.rs:301-302` (`parse_json_body` maps `serde_json::from_value` errors to `ApiError::invalid_input`, HTTP 400 `"invalid_input"`).
  - `crates/agentcache-protocol/src/wire.rs:346-348` and `wire.rs:518-519` (`from_value` on `KeySpec`).

- **Root cause**:
  Direct Rust validation preserves `CacheError::TooLarge` (`"too_large"`, HTTP 413 when mapped).
  Serde deserialization converts all validation errors into strings.
  `parse_json_body` then classifies every deserialization failure as HTTP 400 `invalid_input`.

- **Reproduction**:
  This is already proven by two existing unit tests in `key.rs`:
  1. Run `cargo test -p agentcache-core key::tests::canonical_components_bound_is_64_kib_after_jcs` -> passes because `spec.validate().unwrap_err().code() == "too_large"` (`key.rs:532`).
  2. Run `cargo test -p agentcache-core key::tests::key_spec_deserialization_rejects_both_neither_and_invalid` -> passes because `serde_json::from_str::<KeySpec>(&too_big)` converts to `CacheError` with `code() == "invalid_input"` (`key.rs:758-762`).
  Over HTTP `/v1/get` or `/v1/set` with `components` JCS of 65,536 bytes, `parse_json_body` returns HTTP 400 `invalid_input`.

- **Why this violates consistency**:
  - Spec §3.1 (`docs/v0.1-spec.md:49`) says to reject components whose JCS exceeds 64 KiB.
  - Spec §5 lists HTTP 413 for `too_large` and 400 for `invalid_input`.
  - The same logical input produces different machine error codes in Rust library use versus HTTP use.

- **Smallest fix**:
  Two minimal options:
  - Option A (one-line behavior change in `key.rs`): change `key.rs:140` to `CacheError::invalid_input(...)` and update the assertion at `key.rs:531` to `"invalid_input"`. Then both paths return `invalid_input`. Update spec §5 if 413 was intended.
  - Option B (preserve 413): validate semantic `KeySpec` bounds after deserialization in `to_core_request` or the daemon handler.
    Propagate `CacheError` directly instead of converting through `serde::de::Error::custom`.

- **Regression test idea**:
  Send HTTP `/v1/get` with `components` string of length `65_536` and compare the response code with `KeySpec::canonical(...).validate().unwrap_err().code()`. Assert they match.

---

### F-14. `DiskConfig` namespace quota scope patterns are not validated on open (Low)

- **Location**:
  - `crates/agentcache-disk/src/store.rs:224-227` (`open` validates only `keyring`).
  - `crates/agentcache-disk/src/store.rs:438-446` (`effective_quota` uses `namespace_matches_scope`).
  - `crates/agentcache-core/src/validation.rs:88-91` (`namespace_matches_scope` returns `false` when `validate_namespace_scope` fails).

- **Root cause**:
  `DiskConfig` is public and `SqliteDiskStore::open` does not call `validate_namespace_scope` on keys of `namespace_quotas`.
  An invalid scope such as `"tenant:acme*"` (missing `/`) or `"a b/*"` never matches any namespace.
  The quota is silently ignored with no error at `open` and no error at `save`.
  The daemon config path validates scopes separately (`agentcache-daemon/src/config.rs:256`), but direct disk store users do not get that protection.

- **Reproduction**:
  Run subcommand `micro_extra` (first part):
  Create `DiskConfig` with `namespace_quotas["tenant:acme*"] = { max_bytes: Some(10), max_entries: Some(1) }`.
  Open store and save 5 entries to `"tenant:acme/app"`.

  Observed result from `repro-results.log`:

  ```text
  DiskConfig with invalid scope 'tenant:acme*' (max_entries=1) opened Ok and accepted 5 entries in tenant:acme/app without error
  ```

- **Why this violates reliability**:
  A typo in a quota pattern silently disables the configured namespace cap. Operators expect quotas to bound memory/disk growth, or fail closed on misconfiguration.

- **Smallest fix**:
  At the start of `SqliteDiskStore::open` (near line 225), iterate `config.namespace_quotas.keys()` and return `Err(CacheError::InvalidInput(...))` when `validate_namespace_scope(pattern)` fails. Import `validate_namespace_scope` from `agentcache_core`.

- **Regression test idea**:
  Assert `SqliteDiskStore::open` fails with `InvalidInput` for `"tenant:acme*"`, `"a b/*"`, and `""`, and succeeds for `"*"`, `"tenant:acme"`, and `"tenant:acme/*"`.

---

## 6. Prompt questions verified as sound or documented behavior

These items were checked directly and do not have confirmed bugs beyond those listed above.

### 6.1 Multi-tag invalidation partial failure and erasure failures

Question asked: on partial failure of multi-tag invalidation, does memory match disk, and is the return error honest?

Answer: Yes, memory matches disk for every completed tag, and the return is an honest error.

- `HybridCache::invalidate_tags` (`hybrid.rs:547-578`) takes `mutation_lock` before any bump.
- `GenerationTracker::bump` (`generation.rs:463-464`) calls `disk.save_generation` before updating memory.
- On failure at tag `k`, tags `0..k` are already persisted on disk and applied in memory. Tag `k` is neither persisted nor applied in memory.
- Lines 566-568 purge generation-invalid L1 entries for that namespace when any earlier tag succeeded.
- Lines 565-569 increment `disk_errors` and return `Err(error)`. With `SqliteDiskStore`, `save_generation` errors come from `db_err` (`store.rs:1326`) and are `CacheError::Storage` (`"storage_error"`), matching spec §3.4.
- Existing test `partial_tag_invalidation_keeps_completed_bumps` (`tests/generations.rs:542`) verifies partial state across reopen.
- Counters `tags_invalidated` and `subjects_erased` count already-completed bumps on failure, while `invalidates` and `subject_erasures` count only full successes.
  This matches `docs/security.md:169` ("counters already bumped remain bumped") and `docs/architecture.md:362-363`.
- `erase_subjects` and `erase_namespace` behave safely on later-step failure. Generations are already bumped before `delete_subjects` or `delete_namespace` runs. Even if row deletion fails, affected disk rows fail `is_current` and are never served. Existing tests `erase_subjects_disk_delete_failure_keeps_barrier` and `erase_namespace_disk_delete_failure_keeps_barrier` cover this.
- Remaining caveat: SQLite can commit a write and then report an error (ambiguous commit).
  In that case memory keeps the old value while disk holds the new one. No read-back check exists.
  Batch transactions (K-4) reduce the number of commit points, but cannot eliminate ambiguous commits.

### 6.2 Single-flight panic, lock ordering, and mismatched keys

- A panicking leader releases its flight slot through `FlightGuard::drop` (`hybrid.rs:140-152`) even during unwind. `sync.rs` recovers poisoned mutexes. Test `panicking_loader_releases_waiters_and_the_flight_slot` passes.
- Lock order between `flights` and `Flight.done` is clean. `FlightGuard::drop` releases the `flights` mutex before calling `flight.complete()` (`hybrid.rs:142-151`). `Flight::wait` drops `done` guard on return. No `flights` and `done` deadlock exists.
- The loader runs without holding `mutation_lock` or `flights` lock (`hybrid.rs:166`). Calling `get` or `set` inside a loader does not deadlock `mutation_lock`.
- `run_loader` rejects a loader `SetRequest` for another namespace or another resolved key (`hybrid.rs:812-818`). `disk_id` is a domain-separated SHA-256 over namespace and resolved key, so equal `disk_id` implies equal key input in practice. Raw (`k:`) and canonical (`j:`) resolved keys cannot collide (`key.rs:30-33`).
- Leader `loader.take()` at `hybrid.rs:788` cannot run twice for one caller. After `Claim::Leader`, every branch returns.

### 6.3 L1 vs L2 write ordering and byte accounting

- `set` saves to disk before L1 (`hybrid.rs:432-443`). Disk save failure leaves L1 unchanged and increments `disk_errors` (`433-434`).
- `delete` deletes from disk before L1 (`hybrid.rs:526-533`). Disk delete failure leaves L1 unchanged.
- `lookup_prepared` holds `mutation_lock` across `disk.load`, classification, and `l1.put` (`hybrid.rs:270-302`). A concurrent delete or set cannot interleave and leave a stale promoted row in L1.
- L1 byte accounting updates `total_bytes` under the owning shard lock (`l1.rs:247-260`, `270-275`, `302-305`, `373-375`). `assert_invariants` and concurrent budget tests pass.
- `max_memory_bytes == 0` disables L1 reads and writes (`l1.rs:191-193`, `233-235`).
- Documented behaviors, not bugs:
  - L2 quota eviction removes rows only and leaves fresh L1 entries (`AGENTS.md:56`, `docs/security.md:184-190`).
  - A memory-only write that L1 cannot retain returns `stored: true, persisted: false` (`docs/security.md:192`). Note: if an older disk row exists for that key, subsequent `get` reads that older disk row. Callers should know memory-only overwrites do not delete older L2 rows.

### 6.4 TTL and stale windows

- Boundary comparisons match spec §3.2 (`model.rs:221-229`): fresh for `now < fresh_until_ms`, stale for `fresh_until_ms <= now < stale_until_ms`.
- `classify_entry` checks `generations.is_current` before timestamps (`model.rs:218-220`). Stale entries are never served after tag, subject, or namespace invalidation.
- `stale_ms == 0` stores `stale_until_ms = None` (`hybrid.rs:391-393`). `ttl_ms == 0` is rejected (`hybrid.rs:359`). Negative values cannot deserialize into `u64`.
- `SystemClock` uses wall clock (`clock.rs:19-24`). Wall clock is necessary so persisted `fresh_until_ms` values stay comparable after restart.

### 6.5 Quarantine plaintext, corruption checks, and quotas

- Quarantine copies contain stored bytes (`payload` or raw blob file bytes), never decrypted plaintext (`store.rs:532`, `677`, `QuarantineRecord` fields). Encrypted entries quarantine as ciphertext.
  Plaintext in unencrypted quarantine files is explicitly documented in `docs/security.md:238` and `agentcache-disk/README.md`.
- Deleting rows on missing key or missing key ring on read is explicitly documented in `docs/security.md:147` and `docs/security.md:236`. It is intentional, not an accidental spec violation.
- `decode_row` verifies metadata JSON, version match, blob name safety, blob size, AEAD tag, plaintext SHA-256 checksum, and `size_bytes` (`store.rs:476-600`).
- Quota evictions and the new row insert run in one `Immediate` transaction (`store.rs:847-985`). A failure before commit drops `tx` and rolls back evictions. Eviction counters increment only after commit (`store.rs:990`).
- `cache.lock` uses `File::try_lock` (`store.rs:263`) and `_lock_file` is declared after `inner` so SQLite closes before the file lock releases (`store.rs:207-210`).

---

## 7. KISS simplifications that also improve reliability

These changes remove code and branches. They also directly fix or reduce confirmed reliability bugs.

### K-1. Store the leader result in `Flight` instead of forcing every waiter to re-read cache

- Current code: `get_or_load` uses a `loop`, `Option<F>` with `loader.take().expect(...)`, and a local `enum Claim`.
  It also runs `lookup_prepared` twice for a leader (`hybrid.rs:746` and `782`) and again on every waiter wake.
- Simplification: give `Flight` a field `result: Mutex<Option<Result<Arc<Entry>, CacheError>>>` next to `done` and `ready` (or replace `bool` with the outcome).
  A caller claims a flight slot once. Only the caller that inserts the `Arc<Flight>` runs its loader and fills `result`. Waiters call `wait` and read the outcome.
- Reliability gained:
  - Fixes F-05: memory-only non-retained results are shared directly with all waiters.
  - Fixes most of F-04: failed outcomes are shared to waiters on that flight.
    Waiters do not immediately run N serial loaders. A single bounded retry on `Err` preserves the spec's retry rule.
  - Fixes `load_coalesced` counter accuracy without extra bookkeeping.
  - Eliminates waiter `lookup_prepared` calls and their `mutation_lock` and `disk.load` traffic on successful loads.
  - Removes `loader: Option<F>` and `loader.take().expect(...)`, because the leader branch runs exactly once by construction.

### K-2. Put every blob file write, cleanup, and unlink under the existing `inner` mutex

- Current code: `save` writes blobs at lines 816-838 and tracks `blob: Option<(String, bool)>` and `preexisting`.
  It runs a closure at lines 840-993 and then runs failure cleanup outside the lock at lines 995-999.
- Simplification: lock `inner` once near the top of the post-validation section of `save`. Write the blob inside that lock. On transaction error, call `remove_blob_if_unreferenced` for any new blob name after `tx` drops.
- Reliability gained:
  - Fixes F-01: all blob creators, unlinks, and `recover` cleanup now execute under one mutex.
  - Deletes the `preexisting` flag and the unconditional outside-lock `fs::remove_file` path (~20 lines and an extra error branch removed).
  - Remove the whole-file `fs::read` comparison in `write_blob_atomic` (`store.rs:1666-1670`). Avoid reading up to 16 MiB of old content back from disk on every duplicate blob save.

### K-3. Remove expired-row deletion from `recover()` and remove `prune_all` from `prune_expired`

- Current code: `recover` has ~48 lines of transaction SQL and blob cleanup for expired rows (`store.rs:379-426`). `prune_expired` has two separate SELECT/DELETE SQL paths for `prune_all` and normal cutoff (`store.rs:1207-1254`).
- Simplification:
  - Delete the expired-row block from `recover`. `recover` then does only schema verification, `*.tmp` removal, orphan blob removal, and quarantine cap, matching spec §4 line 171 verbatim.
  - Delete `prune_all` and `DELETE FROM entries` in `prune_expired`. Use one `WHERE` predicate with `i64::try_from(now_ms).unwrap_or(i64::MAX)`.
- Reliability gained:
  - Fixes the reopen data-loss part of F-08 without changing the `DiskStore` trait or adding clock plumbing.
  - Fixes the blind full-table delete part of F-02.
  - Removes about 60 lines and two duplicated SQL statements.

### K-4. Add a defaulted batch `save_generations` method to `DiskStore`

- Current code: `invalidate_tags` and `erase_subjects` loop over tags/subjects and call `save_generation` once per item (`hybrid.rs:553-572`, `603-619`). Each call is its own autocommit transaction with its own fsync (`store.rs:1082-1095`).
- Simplification:
  Add one method with a default body so existing `DiskStore` implementations compile unchanged:
  ```rust
  fn save_generations(&self, records: &[GenerationRecord]) -> Result<(), CacheError> {
      for record in records {
          self.save_generation(record)?;
      }
      Ok(())
  }
  ```
  Override it in `SqliteDiskStore` to write all records in one `Immediate` transaction.
- Reliability gained:
  - One fsync per invalidation or erasure instead of up to 32 fsyncs.
  - All-or-nothing persistence before any memory update on `SqliteDiskStore`. This removes partial multi-tag generation states for the normal failure case, while preserving spec §3.4 fail-closed behavior.
  - Simplifies error handling in `invalidate_tags` and `erase_subjects` to one atomic persist-then-update-memory step.

### K-5. Use typed `i64::try_from` conversions in one helper for stored timestamps

- Current code uses `u64_to_sqlite` for `accounted_bytes` and `blob_size`.
  It uses raw `as i64` casts for `created_at_ms`, `fresh_until_ms`, `stale_until_ms`, and generation `value` (`store.rs:970-973`, `1092`).
- Simplification: route every stored `u64` write through `u64_to_sqlite`, which already returns `InvalidInput` above `i64::MAX`.
  Route `now_ms` bind values through `i64::try_from(now_ms).unwrap_or(i64::MAX)`.
- Reliability gained: fixes F-02 integer wrap at compile-time-checked boundaries and removes special-case casts.

---

## 8. Speculative concerns and optimization ideas

These items are not reported as confirmed spec violations. They are kept brief.

1. Value byte copies on hot paths (performance):
   - `L1Cache::touch` clones the full `Vec<u8>` on every L1 hit while holding the shard lock (`l1.rs:175`).
   - `lookup_prepared` clones the entry for `l1.put` and returns another copy on every L2 hit (`hybrid.rs:299-303`, `309-313`).
   - `decode_row` clones blob bytes twice (`store.rs:532` `(bytes.clone(), Some(bytes))`).
   - For 16 MiB entries, every L1 hit memcpys 16 MiB under a shard lock. Storing `Arc<[u8]>` for value bytes (an API change) would remove these copies.
2. Missing directory fsync after blob rename (power-loss durability):
   - `write_blob_atomic` fsyncs the file and renames (`store.rs:1679-1681`), but never fsyncs `blobs/` directory metadata.
   - Process crashes are safe because rename is atomic and SQLite WAL uses `synchronous=FULL`.
   - A sudden power loss can theoretically lose the directory rename after SQLite commits the row. Power-loss durability would need a directory fsync on platforms that support it.
3. `flush()` can fail graceful daemon shutdown on an external WAL reader:
   - `flush` returns `CacheError::Storage` when `PRAGMA wal_checkpoint(TRUNCATE)` returns `busy != 0` (`store.rs:1270-1276`).
   - Daemon shutdown treats `disk.flush()` error as `serve` failure (`agentcache-daemon/src/runtime.rs:218-224`).
   - All writes are already durable in WAL under `synchronous=FULL`. An external `sqlite3` read connection holding WAL open can make a clean `stop` exit with an error code. Treating `busy` as a warning on shutdown would avoid false failure exit codes.
4. `recover()` is public on `SqliteDiskStore`:
   - Even after K-2 makes concurrent `recover` safe for blob files, running `recover` at runtime is expensive.
     It scans all `blob_name` values and directories.
   - Document `recover` as maintenance-only, or restrict it to startup. Low priority once K-2 lands.
5. Unauthenticated metadata columns (within documented threat model):
   - `decode_row` does not cross-check `meta_json` timestamps against SQL columns `created_at_ms`, `fresh_until_ms`, and `stale_until_ms`.
     It also does not cross-check `meta.subjects` against the `subjects` index table.
   - `docs/security.md:208` explicitly excludes local attackers editing `cache.db` and states metadata integrity is not authenticated. Only accidental targeted corruption of one field could cause `load` and `prune` to disagree on timestamps. Not a bug under the stated threat model.

---

## 9. Checklist of commands run during this audit

All commands completed or exited cleanly. No background processes were left running by this audit.

```sh
# In workspace root:
cargo test -p agentcache-core -p agentcache-disk
# -> 174 passed, 0 failed

# External reproduction crate (read-only against repo sources):
RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-msvc \
CARGO_TARGET_DIR='C:\Users\garen\AppData\Local\Temp\opencode\repro-target' \
cargo build --release --offline \
  --manifest-path 'C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\Cargo.toml'

# Each subcommand run under `timeout 60`:
# timestamp_i64_wrap
# manual_clock_recover
# memory_only_shadow
# singleflight_nonretained
# singleflight_error_storm
# singleflight_reentrant_deadlock
# expired_returned_fresh
# quarantine
# keyhash_tamper
# blob_dedup_race
# recover_race
# l1_gen_lock_stall
# micro_extra
```

Full reproduction source and consolidated output log:

- `C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\src\main.rs`
- `C:\Users\garen\AppData\Local\Temp\opencode\core-disk-repro\repro-results.log`
