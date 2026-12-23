// Live end-to-end test against the real agentcache daemon binary.
// Skipped unless AGENTCACHE_BIN points to the `agentcache` executable:
//   AGENTCACHE_BIN=/path/to/agentcache node --test test/live.test.mjs
// The test starts `agentcache serve --home <tmp>` and stops it with
// `agentcache stop --home <tmp>`.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { CacheClient, AgentCacheError, withContentType } from "./sdk.mjs";
import { sleep, removeDir } from "./helpers.mjs";

const AGENTCACHE_BIN = process.env.AGENTCACHE_BIN;
const skip = AGENTCACHE_BIN ? false : "AGENTCACHE_BIN is not set";

function redact(text) {
  const withoutLongHex = text.replace(/[0-9a-f]{32,}/gi, "[redacted]");
  const token = process.env.AGENTCACHE_TOKEN;
  return token ? withoutLongHex.split(token).join("[redacted]") : withoutLongHex;
}

async function waitForHealth(discoveryPath, child, timeoutMs, getStderr) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(
        `agentcache serve exited early with code ${child.exitCode}: ${redact(getStderr()).slice(-1000)}`,
      );
    }
    try {
      const info = JSON.parse(fs.readFileSync(discoveryPath, "utf8"));
      if (info && typeof info.url === "string") {
        try {
          const res = await fetch(`${info.url.replace(/\/+$/, "")}/health`);
          if (res.ok) {
            const health = await res.json();
            if (health && health.status === "ok") return info;
          }
        } catch {
          // Daemon may still be starting; retry.
        }
      }
    } catch {
      // Discovery file may not exist yet.
    }
    await sleep(50);
  }
  throw new Error(
    `agentcache daemon did not become healthy within ${timeoutMs} ms: ${redact(getStderr()).slice(-1000)}`,
  );
}

async function waitForExit(child, timeoutMs) {
  if (child.exitCode !== null) return true;
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), timeoutMs);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve(true);
    });
  });
}

test("live daemon: set, get, stale, delete, invalidate, erase, prune, stats and getOrLoad", { skip, timeout: 90_000 }, async () => {
  assert.ok(AGENTCACHE_BIN, "AGENTCACHE_BIN must be set for the live test");
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "agentcache-ts-live-"));
  const discoveryPath = path.join(home, "daemon.json");
  let child;
  let stderr = "";

  try {
    child = spawn(AGENTCACHE_BIN, ["serve", "--home", home], {
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });
    child.stdout.on("data", () => {});
    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
    });

    const info = await waitForHealth(discoveryPath, child, 15_000, () => stderr);
    assert.equal(info.version, 1);
    assert.equal(typeof info.port, "number");

    const client = new CacheClient({ home });
    const ns = "ts.live:e2e";

    // 1. Binary set/get with tags and subjects.
    const bytes = new Uint8Array([0, 1, 2, 3, 250, 251, 252, 253, 254, 255]);
    const setBytes = await client.set(ns, { key: "bytes" }, bytes, {
      ttlMs: 60_000,
      tags: ["tag:bytes"],
      subjects: ["user:1"],
    });
    assert.equal(setBytes.stored, true);
    assert.equal(setBytes.persisted, true);
    assert.equal(setBytes.entry.contentType, "application/octet-stream");
    assert.equal(setBytes.entry.sizeBytes, bytes.length);
    assert.deepEqual(setBytes.entry.tags, ["tag:bytes"]);
    assert.deepEqual(setBytes.entry.subjects, ["user:1"]);
    assert.match(setBytes.entry.version, /^[0-9a-f]{32}$/);
    assert.match(setBytes.entry.checksum, /^[0-9a-f]{64}$/);

    const gotBytes = await client.get(ns, { key: "bytes" });
    assert.equal(gotBytes.state, "fresh");
    assert.deepEqual(Array.from(gotBytes.entry.value), Array.from(bytes));
    assert.equal(gotBytes.entry.persisted, true);
    assert.equal(gotBytes.entry.contentType, "application/octet-stream");
    assert.deepEqual(gotBytes.entry.subjects, ["user:1"]);
    assert.equal(gotBytes.entry.provenance.trust, "untrusted");
    assert.equal(gotBytes.entry.provenance.sensitivity, "internal");

    // 2. Text set/get.
    await client.set(ns, { key: "text" }, "hello agent", { ttlMs: 60_000 });
    const gotText = await client.get(ns, { key: "text" });
    assert.equal(gotText.state, "fresh");
    assert.equal(gotText.entry.text(), "hello agent");
    assert.equal(gotText.entry.contentType, "text/plain; charset=utf-8");

    // 3. JSON value with a canonical key, tags and provenance.
    const components = { question: "2+2?", nested: [1, 2, 3] };
    await client.set(ns, { schema: "prompt.v1", components }, { answer: 42, ok: true }, {
      ttlMs: 60_000,
      tags: ["tag:json"],
      provenance: {
        source: "live-test",
        producer: "node:test",
        uri: "https://example.test/q",
        retrievedAtMs: Date.now(),
        trust: "internal",
        sensitivity: "public",
      },
    });
    const gotJson = await client.get(ns, { schema: "prompt.v1", components });
    assert.equal(gotJson.state, "fresh");
    assert.deepEqual(gotJson.entry.json(), { answer: 42, ok: true });
    assert.equal(gotJson.entry.contentType, "application/json");
    assert.equal(gotJson.entry.provenance.source, "live-test");
    assert.equal(gotJson.entry.provenance.trust, "internal");
    assert.equal(gotJson.entry.provenance.sensitivity, "public");
    assert.equal(typeof gotJson.entry.provenance.retrievedAtMs, "number");
    assert.deepEqual(gotJson.entry.tags, ["tag:json"]);

    const otherJson = await client.get(ns, { schema: "prompt.v1", components: { question: "3+3?" } });
    assert.equal(otherJson.state, "miss");

    // 4. Fresh-only by default; stale entry requires allowStale.
    await client.set(ns, { key: "stale" }, withContentType("aging", "text/plain"), {
      ttlMs: 100,
      staleMs: 60_000,
    });
    await sleep(300);
    const freshOnly = await client.get(ns, { key: "stale" });
    assert.equal(freshOnly.state, "miss");
    const stale = await client.get(ns, { key: "stale" }, { allowStale: true });
    assert.equal(stale.state, "stale");
    assert.equal(stale.entry.text(), "aging");
    assert.equal(typeof stale.entry.staleUntilMs, "number");

    // 5. Delete with expectedVersion guard.
    await client.set(ns, { key: "delete" }, "bye", { ttlMs: 60_000 });
    const wrongVersion = await client.delete(ns, { key: "delete" }, { expectedVersion: "0".repeat(32) });
    assert.equal(wrongVersion.deleted, false);
    const current = await client.get(ns, { key: "delete" });
    assert.equal(current.state, "fresh");
    const deleted = await client.delete(ns, { key: "delete" }, { expectedVersion: current.entry.version });
    assert.equal(deleted.deleted, true);
    assert.equal((await client.get(ns, { key: "delete" })).state, "miss");
    assert.equal((await client.delete(ns, { key: "delete" })).deleted, false);

    // 6. Tag invalidation.
    await client.set(ns, { key: "tagged" }, "tagged value", { ttlMs: 60_000, tags: ["tag:invalidate"] });
    const inv = await client.invalidate(ns, ["tag:invalidate"]);
    assert.equal(typeof inv.generations["tag:invalidate"], "number");
    assert.ok(inv.generations["tag:invalidate"] >= 1);
    assert.equal((await client.get(ns, { key: "tagged" })).state, "miss");
    await client.set(ns, { key: "tagged" }, "fresh generation", { ttlMs: 60_000, tags: ["tag:invalidate"] });
    assert.equal((await client.get(ns, { key: "tagged" })).entry.text(), "fresh generation");

    // 7. Subject erase.
    await client.set(ns, { key: "subject" }, "personal", { ttlMs: 60_000, subjects: ["user:erase"] });
    const erased = await client.erase(ns, { subjects: ["user:erase"] });
    assert.ok(erased.erasedEntries >= 1);
    assert.equal((await client.get(ns, { key: "subject" })).state, "miss");

    // 8. Stats: exact wire snake_case sections with no camelCase duplicates.
    const stats = await client.stats();
    assert.equal(stats.disk.engine, "sqlite");
    assert.equal(typeof stats.disk.entries, "number");
    assert.equal(typeof stats.disk.encryption_enabled, "boolean");
    assert.equal(typeof stats.core.gets, "number");
    assert.equal(typeof stats.core.l1_hits, "number");
    assert.equal(typeof stats.server.leases_acquired, "number");
    assert.equal(Object.keys(stats.core).length, 25);
    assert.equal(Object.keys(stats.disk).length, 13);
    assert.equal(Object.keys(stats.server).length, 9);

    // 8b. Plain { value, contentType } objects stay JSON; local validation has status 0.
    await client.set(ns, "plain-shape", { value: 5, contentType: "text/csv" }, { ttlMs: 60_000 });
    const plainGot = await client.get(ns, "plain-shape");
    assert.equal(plainGot.entry.contentType, "application/json");
    assert.deepEqual(plainGot.entry.json(), { value: 5, contentType: "text/csv" });
    await assert.rejects(client.set(ns, "nan", NaN, { ttlMs: 1000 }), (err) => {
      assert.ok(err instanceof AgentCacheError);
      assert.equal(err.code, "invalid_input");
      assert.equal(err.status, 0);
      return true;
    });
    await assert.rejects(client.invalidate(ns, []), (err) => {
      assert.ok(err instanceof AgentCacheError);
      assert.equal(err.code, "invalid_input");
      assert.equal(err.status, 0);
      return true;
    });

    // 9. getOrLoad: first call loads, the next call hits.
    let simpleLoads = 0;
    const firstLoad = await client.getOrLoad(
      ns,
      { key: "gol:simple" },
      async () => {
        simpleLoads += 1;
        return { answer: 42 };
      },
      { ttlMs: 60_000, tags: ["tag:gol"] },
    );
    assert.equal(firstLoad.loaded, true);
    assert.equal(firstLoad.state, "fresh");
    assert.deepEqual(firstLoad.entry.json(), { answer: 42 });
    assert.equal(firstLoad.entry.contentType, "application/json");

    const secondLoad = await client.getOrLoad(
      ns,
      { key: "gol:simple" },
      () => {
        simpleLoads += 1;
        throw new Error("loader must not run on a hit");
      },
      { ttlMs: 60_000 },
    );
    assert.equal(secondLoad.loaded, false);
    assert.equal(secondLoad.state, "fresh");
    assert.deepEqual(secondLoad.entry.json(), { answer: 42 });
    assert.equal(simpleLoads, 1);

    // 10. getOrLoad: concurrent callers coalesce through daemon leases.
    let sharedLoads = 0;
    const sharedLoader = async () => {
      sharedLoads += 1;
      await sleep(150);
      return "shared-value";
    };
    const [a, b] = await Promise.all([
      client.getOrLoad(ns, { key: "gol:shared" }, sharedLoader, { ttlMs: 60_000, leaseMs: 10_000, waitTimeoutMs: 8_000 }),
      client.getOrLoad(ns, { key: "gol:shared" }, sharedLoader, { ttlMs: 60_000, leaseMs: 10_000, waitTimeoutMs: 8_000 }),
    ]);
    assert.equal(sharedLoads, 1);
    assert.equal(a.entry.text(), "shared-value");
    assert.equal(b.entry.text(), "shared-value");
    assert.equal([a.loaded, b.loaded].filter(Boolean).length, 1);

    // 11. getOrLoad: a loader error releases the lease so a later call can load.
    await assert.rejects(
      client.getOrLoad(
        ns,
        { key: "gol:error" },
        async () => {
          throw new Error("live loader failed");
        },
        { ttlMs: 60_000 },
      ),
      (err) => err instanceof Error && err.message.includes("live loader failed"),
    );
    const recovered = await client.getOrLoad(ns, { key: "gol:error" }, () => "recovered", {
      ttlMs: 60_000,
      waitTimeoutMs: 2_000,
    });
    assert.equal(recovered.loaded, true);
    assert.equal(recovered.entry.text(), "recovered");

    // 12. Prune works for the admin principal.
    const pruned = await client.prune();
    assert.equal(typeof pruned.erasedEntries, "number");
    assert.ok(pruned.erasedEntries >= 0);

    client.close();
  } finally {
    if (AGENTCACHE_BIN) {
      spawnSync(AGENTCACHE_BIN, ["stop", "--home", home], {
        timeout: 15_000,
        windowsHide: true,
        stdio: "ignore",
      });
    }
    if (child) {
      const exited = await waitForExit(child, 5000);
      if (!exited) {
        child.kill();
        await waitForExit(child, 2000);
      }
    }
    removeDir(home);
  }
});

test("live daemon restart recovery: reused home client survives token rotation and port changes", { skip, timeout: 120_000 }, async () => {
  assert.ok(AGENTCACHE_BIN, "AGENTCACHE_BIN must be set for the live test");
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "agentcache-ts-restart-"));
  const discoveryPath = path.join(home, "daemon.json");
  const ns = "ts.live:restart";
  const client = new CacheClient({ home });
  let child = null;
  let stderr = "";

  async function startDaemon(portArg) {
    stderr = "";
    const args = ["serve", "--home", home];
    if (portArg !== undefined) args.push("--port", String(portArg));
    const proc = spawn(AGENTCACHE_BIN, args, {
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });
    proc.stdout.on("data", () => {});
    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
    });
    const info = await waitForHealth(discoveryPath, proc, 15_000, () => stderr);
    return { proc, info };
  }

  async function stopDaemon(proc) {
    spawnSync(AGENTCACHE_BIN, ["stop", "--home", home], {
      timeout: 15_000,
      windowsHide: true,
      stdio: "ignore",
    });
    const exited = await waitForExit(proc, 12_000);
    if (!exited && proc.exitCode === null) {
      proc.kill();
      await waitForExit(proc, 3000);
    }
  }

  try {
    const first = await startDaemon(0);
    child = first.proc;
    await client.set(ns, "durable", "survives-restart", { ttlMs: 300_000 });
    assert.equal((await client.get(ns, "durable")).entry.text(), "survives-restart");

    // 1. Fixed-port restart: URL stays identical, generated daemon.json token changes -> 401 recovery.
    await stopDaemon(child);
    const fixed = await startDaemon(first.info.port);
    child = fixed.proc;
    assert.equal(fixed.info.url, first.info.url);
    assert.notEqual(fixed.info.token, first.info.token, "default generated-token mode rotates token on restart");
    const afterTokenRotation = await client.get(ns, "durable");
    assert.equal(afterTokenRotation.state, "fresh");
    assert.equal(afterTokenRotation.entry.text(), "survives-restart");
    await client.set(ns, "after-rotation", { ok: true }, { ttlMs: 60_000 });

    // 2. Ephemeral-port restart: URL changes -> connection_error recovery.
    await stopDaemon(child);
    const ephemeral = await startDaemon(0);
    child = ephemeral.proc;
    assert.notEqual(ephemeral.info.url, first.info.url);
    const afterPortChange = await client.get(ns, "after-rotation");
    assert.equal(afterPortChange.state, "fresh");
    assert.deepEqual(afterPortChange.entry.json(), { ok: true });

    client.close();
  } finally {
    client.close();
    if (child) {
      await stopDaemon(child).catch(() => {});
      if (child.exitCode === null) {
        child.kill();
        await waitForExit(child, 2000);
      }
    }
    removeDir(home);
  }
});
