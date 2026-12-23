// Shared test helpers: a mock HTTP daemon, discovery-file utilities and a
// small in-memory lease state machine that mirrors the v0.1 daemon contract.

import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export async function startServer(handler) {
  const requests = [];
  let currentHandler = handler;

  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      let body;
      if (rawBody.length > 0) {
        try {
          body = JSON.parse(rawBody);
        } catch {
          body = undefined;
        }
      }
      const record = {
        method: req.method,
        url: req.url,
        headers: req.headers,
        rawBody,
        body,
      };
      requests.push(record);
      Promise.resolve()
        .then(() => currentHandler(record, res))
        .catch((err) => {
          if (!res.headersSent) {
            sendText(res, 500, `mock handler error: ${err?.message ?? err}`);
          } else {
            res.end();
          }
        });
    });
  });

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const address = server.address();

  return {
    url: `http://127.0.0.1:${address.port}`,
    port: address.port,
    requests,
    setHandler(next) {
      currentHandler = next;
    },
    async close() {
      await new Promise((resolve) => {
        server.close(() => resolve());
        server.closeAllConnections?.();
      });
    },
  };
}

export async function withServer(handler, fn) {
  const server = await startServer(handler);
  try {
    return await fn(server);
  } finally {
    await server.close();
  }
}

export function sendJson(res, status, payload) {
  const text = JSON.stringify(payload);
  res.writeHead(status, {
    "content-type": "application/json",
    "content-length": Buffer.byteLength(text),
  });
  res.end(text);
}

export function sendText(res, status, text) {
  res.writeHead(status, { "content-type": "text/plain" });
  res.end(text);
}

export function makeTempHome() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "agentcache-ts-test-"));
}

export function writeDaemonInfo(home, info) {
  fs.writeFileSync(path.join(home, "daemon.json"), JSON.stringify(info));
}

export function removeDir(dir) {
  try {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
  } catch {
    // Best-effort cleanup of test temp directories.
  }
}

export const DEFAULT_PROVENANCE_WIRE = {
  source: null,
  producer: null,
  uri: null,
  retrieved_at_ms: null,
  trust: "untrusted",
  sensitivity: "internal",
};

export function wireMeta(overrides = {}) {
  return {
    content_type: "application/octet-stream",
    size_bytes: 0,
    created_at_ms: 1_700_000_000_000,
    fresh_until_ms: 1_700_000_060_000,
    stale_until_ms: null,
    version: "0123456789abcdef0123456789abcdef",
    checksum: "a".repeat(64),
    tags: [],
    subjects: [],
    provenance: { ...DEFAULT_PROVENANCE_WIRE },
    persisted: true,
    ...overrides,
  };
}

export function wireEntry(value, overrides = {}) {
  const bytes = typeof value === "string" ? Buffer.from(value, "utf8") : Buffer.from(value);
  return {
    value: bytes.toString("base64"),
    ...wireMeta({ size_bytes: bytes.length, ...overrides }),
  };
}

function numberOr(value, fallback) {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

/**
 * In-memory mock of /v1/lease/acquire, /v1/lease/release, /v1/set and /v1/get.
 * Leases are keyed like the daemon: one lease per namespace + resolved key.
 */
export function createLeaseDaemon(options = {}) {
  const state = {
    entries: new Map(),
    leases: new Map(),
    nextLease: 1,
    acquireCalls: 0,
    releaseCalls: 0,
    setCalls: 0,
    waitResponses: 0,
    acquireBodies: [],
    releaseBodies: [],
    setBodies: [],
    invalidSetFailures: options.invalidSetFailures ?? 0,
    alwaysWait: options.alwaysWait ?? false,
    retryAfterMs: options.retryAfterMs ?? 10,
    staleOnHit: options.staleOnHit ?? false,
    failSetWith: options.failSetWith ?? null,
  };

  function keyOf(body) {
    if (typeof body.key === "string") return `k:${body.key}`;
    return `j:${body.schema}:${JSON.stringify(body.components)}`;
  }

  function generations() {
    return { ns: 0, tags: {}, subjects: {} };
  }

  function handler(req, res) {
    const body = req.body ?? {};

    if (req.url === "/v1/lease/acquire") {
      state.acquireCalls += 1;
      state.acquireBodies.push(body);

      if (state.alwaysWait) {
        state.waitResponses += 1;
        return sendJson(res, 200, {
          status: "wait",
          retry_after_ms: state.retryAfterMs,
          expires_at_ms: Date.now() + 60_000,
        });
      }

      const key = keyOf(body);
      const entry = state.entries.get(key);
      if (entry && (!state.staleOnHit || body.allow_stale === true)) {
        return sendJson(res, 200, {
          status: "hit",
          state: state.staleOnHit ? "stale" : "fresh",
          entry,
        });
      }

      const now = Date.now();
      const existing = state.leases.get(key);
      if (existing && existing.expiresAtMs > now) {
        state.waitResponses += 1;
        return sendJson(res, 200, {
          status: "wait",
          retry_after_ms: state.retryAfterMs,
          expires_at_ms: existing.expiresAtMs,
        });
      }

      const lease = {
        id: `lease-${state.nextLease++}`,
        expiresAtMs: now + numberOr(body.lease_ms, 30_000),
        generations: generations(),
      };
      state.leases.set(key, lease);
      return sendJson(res, 200, {
        status: "acquired",
        lease_id: lease.id,
        expires_at_ms: lease.expiresAtMs,
        generations: lease.generations,
      });
    }

    if (req.url === "/v1/lease/release") {
      state.releaseCalls += 1;
      state.releaseBodies.push(body);
      let released = false;
      for (const [key, lease] of state.leases) {
        if (lease.id === body.lease_id) {
          state.leases.delete(key);
          released = true;
          break;
        }
      }
      return sendJson(res, 200, { released });
    }

    if (req.url === "/v1/set") {
      state.setCalls += 1;
      state.setBodies.push(body);

      if (state.failSetWith) {
        return sendJson(res, state.failSetWith.status, state.failSetWith.body);
      }

      const key = keyOf(body);
      if (body.lease_id !== undefined) {
        if (state.invalidSetFailures > 0) {
          state.invalidSetFailures -= 1;
          for (const [entryKey, lease] of state.leases) {
            if (lease.id === body.lease_id) state.leases.delete(entryKey);
          }
          return sendJson(res, 409, {
            error: { code: "lease_invalid", message: "lease is no longer valid" },
          });
        }
        const lease = state.leases.get(key);
        if (!lease || lease.id !== body.lease_id || lease.expiresAtMs <= Date.now()) {
          return sendJson(res, 409, {
            error: { code: "lease_invalid", message: "lease is missing or expired" },
          });
        }
        state.leases.delete(key);
      }

      const bytes = Buffer.from(typeof body.value === "string" ? body.value : "", "base64");
      const entry = wireEntry(bytes, {
        content_type: body.content_type ?? "application/octet-stream",
        tags: Array.isArray(body.tags) ? body.tags : [],
        subjects: Array.isArray(body.subjects) ? body.subjects : [],
        persisted: body.persistence !== "memory",
        provenance: { ...DEFAULT_PROVENANCE_WIRE, ...(body.provenance ?? {}) },
      });
      state.entries.set(key, entry);
      const { value: _value, ...meta } = entry;
      return sendJson(res, 200, { stored: true, persisted: meta.persisted, entry: meta });
    }

    if (req.url === "/v1/get") {
      const entry = state.entries.get(keyOf(body));
      if (!entry) return sendJson(res, 200, { state: "miss" });
      return sendJson(res, 200, { state: state.staleOnHit ? "stale" : "fresh", entry });
    }

    return sendJson(res, 404, {
      error: { code: "not_found", message: `no mock route for ${req.url}` },
    });
  }

  return { handler, state, keyOf };
}
