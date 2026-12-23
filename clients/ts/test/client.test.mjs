// Unit tests for @agentcache/client against a mock HTTP daemon (node:http).
// Run with: node --test test/client.test.mjs test/live.test.mjs

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

import { CacheClient, AgentCacheError, CacheEntry, withContentType } from "./sdk.mjs";
import {
  sleep,
  withServer,
  sendJson,
  sendText,
  makeTempHome,
  writeDaemonInfo,
  removeDir,
  wireMeta,
  wireEntry,
  createLeaseDaemon,
} from "./helpers.mjs";

const NS = "test:ns";
const TOKEN = "test-secret-token-0123456789";

async function expectError(promiseOrFn, expected = {}) {
  try {
    await (typeof promiseOrFn === "function" ? promiseOrFn() : promiseOrFn);
  } catch (err) {
    assert.ok(err instanceof Error, `expected an Error, got ${String(err)}`);
    if (err instanceof AgentCacheError) {
      assert.equal(err.name, "AgentCacheError");
      if (expected.code !== undefined) assert.equal(err.code, expected.code);
      if (expected.status !== undefined) assert.equal(err.status, expected.status);
      if (expected.messageIncludes !== undefined) {
        assert.ok(
          err.message.includes(expected.messageIncludes),
          `message "${err.message}" should include "${expected.messageIncludes}"`,
        );
      }
      if (expected.message !== undefined) assert.equal(err.message, expected.message);
      if (expected.code !== undefined || expected.status !== undefined) return err;
    }
    if (expected.allowNonAgentCacheError) return err;
    assert.fail(`expected AgentCacheError, got ${err.name}: ${err.message}`);
  }
  assert.fail("expected the call to reject");
}

async function withEnv(overrides, fn) {
  const keys = new Set(["AGENTCACHE_URL", "AGENTCACHE_TOKEN", "AGENTCACHE_HOME", ...Object.keys(overrides)]);
  const saved = new Map();
  for (const key of keys) saved.set(key, process.env[key]);
  for (const [key, value] of Object.entries(overrides)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  try {
    return await fn();
  } finally {
    for (const [key, value] of saved) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  }
}

function withoutAgentCacheEnv(fn) {
  return withEnv({ AGENTCACHE_URL: undefined, AGENTCACHE_TOKEN: undefined, AGENTCACHE_HOME: undefined }, fn);
}

function wireCoreStats(overrides = {}) {
  return {
    gets: 10,
    fresh_hits: 6,
    stale_hits: 1,
    misses: 3,
    l1_hits: 5,
    disk_loads: 4,
    sets: 8,
    persisted_sets: 7,
    memory_only_sets: 1,
    deletes: 2,
    invalidates: 1,
    tags_invalidated: 3,
    subject_erasures: 1,
    subjects_erased: 2,
    namespace_erasures: 0,
    entries_erased: 4,
    prunes: 1,
    l1_pruned: 1,
    l1_evictions: 2,
    l1_entries: 5,
    l1_bytes: 512,
    disk_errors: 0,
    load_attempts: 3,
    load_coalesced: 1,
    load_errors: 0,
    ...overrides,
  };
}

function wireDiskStats(overrides = {}) {
  return {
    engine: "sqlite",
    sqlite_version: "3.55.0",
    entries: 4,
    bytes: 100,
    blob_files: 1,
    blob_bytes: 50,
    reads: 5,
    writes: 6,
    deletes: 1,
    evictions: 0,
    corruptions: 0,
    quarantined: 0,
    encryption_enabled: false,
    ...overrides,
  };
}

function wireServerStats(overrides = {}) {
  return {
    requests: 42,
    errors: 2,
    unauthorized: 1,
    forbidden: 0,
    rate_limited: 0,
    leases_acquired: 2,
    lease_waits: 1,
    lease_releases: 1,
    active_leases: 0,
    ...overrides,
  };
}

// ---------------------------------------------------------------------------
// Discovery and client construction
// ---------------------------------------------------------------------------

test("discovers daemon.json from an explicit home and sends the stored token", async () => {
  await withoutAgentCacheEnv(async () => {
  const home = makeTempHome();
  try {
    let receivedAuth;
    await withServer(
      (req, res) => {
        receivedAuth = req.headers.authorization;
        sendJson(res, 200, { state: "miss" });
      },
      async (server) => {
        writeDaemonInfo(home, {
          version: 1,
          url: server.url,
          port: server.port,
          pid: process.pid,
          token: TOKEN,
          started_at_ms: Date.now(),
          cache_dir: path.join(home, "cache"),
        });
        const client = new CacheClient({ home });
        const result = await client.get(NS, { key: "alpha" });
        assert.deepEqual(result, { state: "miss", entry: null });

        assert.equal(server.requests.length, 1);
        const req = server.requests[0];
        assert.equal(req.method, "POST");
        assert.equal(req.url, "/v1/get");
        assert.equal(req.headers.accept, "application/json");
        assert.equal(req.headers["content-type"], "application/json");
        assert.equal(receivedAuth, `Bearer ${TOKEN}`);
        assert.deepEqual(req.body, { namespace: NS, key: "alpha", allow_stale: false });
      },
    );
  } finally {
    removeDir(home);
  }
  });
});

test("uses AGENTCACHE_HOME when no home option is given", async () => {
  const home = makeTempHome();
  try {
    await withEnv({ AGENTCACHE_HOME: home, AGENTCACHE_URL: undefined, AGENTCACHE_TOKEN: undefined }, async () => {
      await withServer(
        (req, res) => {
          assert.equal(req.headers.authorization, "Bearer env-token");
          sendJson(res, 200, { state: "miss" });
        },
        async (server) => {
          writeDaemonInfo(home, { version: 1, url: `${server.url}/`, token: "env-token" });
          const client = new CacheClient();
          const result = await client.get(NS, "env-key");
          assert.equal(result.state, "miss");
          assert.deepEqual(server.requests[0].body, {
            namespace: NS,
            key: "env-key",
            allow_stale: false,
          });
        },
      );
    });
  } finally {
    removeDir(home);
  }
});

test("explicit baseUrl/token override discovery; positional and snake_case runtime options work", async () => {
  await withoutAgentCacheEnv(async () => {
  const home = makeTempHome();
  const emptyHome = makeTempHome();
  try {
    await withServer(
      (req, res) => sendJson(res, 200, { state: "miss" }),
      async (server) => {
        writeDaemonInfo(home, { version: 1, url: server.url + "/", token: "file-token" });

        const override = new CacheClient({ baseUrl: `${server.url}/`, token: "explicit-token", home });
        await override.get(NS, "a");
        assert.equal(server.requests.at(-1).url, "/v1/get");
        assert.equal(server.requests.at(-1).headers.authorization, "Bearer explicit-token");

        const positional = new CacheClient(server.url, "positional-token", home);
        await positional.get(NS, "b");
        assert.equal(server.requests.at(-1).headers.authorization, "Bearer positional-token");

        // Untyped JS runtime tolerance for snake_case option names.
        const snake = new CacheClient({ base_url: server.url, token: "snake-token", home, timeout_ms: 5000 });
        await snake.get(NS, "c");
        assert.equal(server.requests.at(-1).headers.authorization, "Bearer snake-token");

        // Explicit baseUrl with omitted token: daemon.json token used ONLY because URLs match.
        const tokenFromFile = new CacheClient({ baseUrl: server.url, home });
        await tokenFromFile.get(NS, "d");
        assert.equal(server.requests.at(-1).headers.authorization, "Bearer file-token");

        // A non-string token field in a matching discovery file is rejected.
        writeDaemonInfo(home, { version: 1, url: server.url, token: 123 });
        await expectError(new CacheClient({ home }).get(NS, "bad-token"), {
          code: "invalid_response",
          status: 0,
        });

        // Both baseUrl and token given explicitly: the discovery file is ignored, even when corrupt.
        fs.writeFileSync(path.join(emptyHome, "daemon.json"), "{ corrupt");
        const bothExplicit = new CacheClient({ baseUrl: server.url, token: "both-token", home: emptyHome });
        await bothExplicit.get(NS, "f");
        assert.equal(server.requests.at(-1).headers.authorization, "Bearer both-token");

        // Explicit baseUrl + AGENTCACHE_TOKEN env also ignores a corrupt discovery file.
        await withEnv({ AGENTCACHE_TOKEN: "env-pair-token" }, async () => {
          const envTokenClient = new CacheClient({ baseUrl: server.url, home: emptyHome });
          await envTokenClient.get(NS, "g");
          assert.equal(server.requests.at(-1).headers.authorization, "Bearer env-pair-token");
        });
      },
    );
  } finally {
    removeDir(home);
    removeDir(emptyHome);
  }
  });
});

test("token pairing rejects mismatched explicit baseUrl without sending any request", async () => {
  await withoutAgentCacheEnv(async () => {
    const homeA = makeTempHome();
    const emptyHome = makeTempHome();
    try {
      await withServer(
        (req, res) => sendJson(res, 200, { state: "miss" }),
        async (serverA) => {
          await withServer(
            (req, res) => sendJson(res, 200, { state: "miss" }),
            async (serverB) => {
              // home A's daemon.json holds A's secret token and A's URL.
              writeDaemonInfo(homeA, { version: 1, url: serverA.url, token: "HOME-A-SECRET-TOKEN" });

              // Explicit baseUrl points to B; token is omitted. Must fail locally before fetch.
              const beforeA = serverA.requests.length;
              const beforeB = serverB.requests.length;
              const mismatch = new CacheClient({ baseUrl: serverB.url, home: homeA });
              const err = await expectError(mismatch.get(NS, "k"), {
                code: "invalid_input",
                status: 0,
                message: "token is required when baseUrl is set explicitly (or set AGENTCACHE_TOKEN)",
              });
              assert.ok(!err.message.includes("HOME-A-SECRET-TOKEN"));
              assert.equal(serverA.requests.length, beforeA, "server A must receive no request");
              assert.equal(serverB.requests.length, beforeB, "server B must never see home A's token");
              assert.equal(serverB.requests.length, 0);

              // Positional baseUrl without token follows the same pairing rule.
              await expectError(new CacheClient(serverB.url, undefined, homeA).get(NS, "k"), {
                code: "invalid_input",
                status: 0,
              });
              assert.equal(serverB.requests.length, 0);

              // No daemon.json at all -> local invalid_input, zero requests.
              await expectError(new CacheClient({ baseUrl: serverB.url, home: emptyHome }).get(NS, "k"), {
                code: "invalid_input",
                status: 0,
                message: "token is required when baseUrl is set explicitly (or set AGENTCACHE_TOKEN)",
              });
              assert.equal(serverB.requests.length, 0);

              // daemon.json token field missing (config mode) -> local invalid_input.
              writeDaemonInfo(homeA, { version: 1, url: serverB.url });
              await expectError(new CacheClient({ baseUrl: serverB.url, home: homeA }).get(NS, "k"), {
                code: "invalid_input",
                status: 0,
              });
              assert.equal(serverB.requests.length, 0);

              // Matching URL with trailing slash difference still pairs the daemon.json token.
              writeDaemonInfo(homeA, { version: 1, url: serverB.url + "/", token: "B-MATCHED-TOKEN" });
              const matched = new CacheClient({ baseUrl: serverB.url, home: homeA });
              await matched.get(NS, "ok");
              assert.equal(serverB.requests.length, 1);
              assert.equal(serverB.requests[0].headers.authorization, "Bearer B-MATCHED-TOKEN");
            },
          );
        },
      );
    } finally {
      removeDir(homeA);
      removeDir(emptyHome);
    }
  });
});

test("AGENTCACHE_URL and AGENTCACHE_TOKEN env precedence and pairing", async () => {
  const home = makeTempHome();
  try {
    await withServer(
      (req, res) => sendJson(res, 200, { state: "miss" }),
      async (fileServer) => {
        await withServer(
          (req, res) => sendJson(res, 200, { state: "miss" }),
          async (envServer) => {
            await withServer(
              (req, res) => sendJson(res, 200, { state: "miss" }),
              async (explicitServer) => {
                writeDaemonInfo(home, { version: 1, url: fileServer.url, token: "file-token" });

                await withEnv(
                  { AGENTCACHE_URL: envServer.url, AGENTCACHE_TOKEN: "env-token", AGENTCACHE_HOME: undefined },
                  async () => {
                    // 1. AGENTCACHE_URL + AGENTCACHE_TOKEN beat daemon.json.
                    const envOnly = new CacheClient({ home });
                    await envOnly.get(NS, "a");
                    assert.equal(envServer.requests.length, 1);
                    assert.equal(envServer.requests[0].headers.authorization, "Bearer env-token");
                    assert.equal(fileServer.requests.length, 0);

                    // 2. Explicit baseUrl/token beat env vars.
                    const explicitBoth = new CacheClient({
                      baseUrl: explicitServer.url,
                      token: "explicit-token",
                      home,
                    });
                    await explicitBoth.get(NS, "b");
                    assert.equal(explicitServer.requests.length, 1);
                    assert.equal(explicitServer.requests[0].headers.authorization, "Bearer explicit-token");

                    // 3. Explicit token beats AGENTCACHE_TOKEN while AGENTCACHE_URL supplies URL.
                    const explicitTokenOnly = new CacheClient({ token: "explicit-only-token", home });
                    await explicitTokenOnly.get(NS, "c");
                    assert.equal(envServer.requests.at(-1).headers.authorization, "Bearer explicit-only-token");

                    // 4. Explicit baseUrl overrides AGENTCACHE_URL, pairing with AGENTCACHE_TOKEN.
                    const explicitUrlEnvToken = new CacheClient({ baseUrl: explicitServer.url, home });
                    await explicitUrlEnvToken.get(NS, "d");
                    assert.equal(explicitServer.requests.at(-1).headers.authorization, "Bearer env-token");
                  },
                );

                // 5. AGENTCACHE_URL without AGENTCACHE_TOKEN must NOT borrow mismatched daemon.json token.
                await withEnv(
                  { AGENTCACHE_URL: envServer.url, AGENTCACHE_TOKEN: undefined, AGENTCACHE_HOME: undefined },
                  async () => {
                    const beforeEnv = envServer.requests.length;
                    const unpaired = new CacheClient({ home });
                    await expectError(unpaired.get(NS, "e"), {
                      code: "invalid_input",
                      status: 0,
                      messageIncludes: "token is required",
                    });
                    assert.equal(envServer.requests.length, beforeEnv);
                    assert.equal(fileServer.requests.length, 0);
                  },
                );

                // 6. AGENTCACHE_TOKEN alone pairs with home-discovered URL (config-mode daemon.json).
                writeDaemonInfo(home, { version: 1, url: fileServer.url });
                await withEnv(
                  { AGENTCACHE_URL: undefined, AGENTCACHE_TOKEN: "config-mode-env-token", AGENTCACHE_HOME: undefined },
                  async () => {
                    const cfgClient = new CacheClient({ home });
                    await cfgClient.get(NS, "f");
                    assert.equal(fileServer.requests.at(-1).headers.authorization, "Bearer config-mode-env-token");
                  },
                );
              },
            );
          },
        );
      },
    );
  } finally {
    removeDir(home);
  }
});

test("discovery errors: missing file, invalid JSON, missing url, bad url", async () => {
  await withoutAgentCacheEnv(async () => {
  const home = makeTempHome();
  try {
    const missing = await expectError(new CacheClient({ home }).get(NS, "x"), {
      code: "connection_error",
      status: 0,
    });
    assert.ok(missing.message.includes("daemon.json"));

    fs.writeFileSync(path.join(home, "daemon.json"), "{ not valid json");
    await expectError(new CacheClient({ home }).get(NS, "x"), { code: "invalid_response", status: 0 });

    writeDaemonInfo(home, [1, 2, 3]);
    await expectError(new CacheClient({ home }).get(NS, "x"), { code: "invalid_response", status: 0 });

    writeDaemonInfo(home, { version: 1 });
    await expectError(new CacheClient({ home }).get(NS, "x"), { code: "connection_error", status: 0 });

    writeDaemonInfo(home, { version: 1, url: "ftp://127.0.0.1:1234" });
    await expectError(new CacheClient({ home }).get(NS, "x"), { code: "invalid_input", status: 0 });

    for (const badUrl of ["https://127.0.0.1:1234", "http://example.com:1234", "http://192.168.1.20:1234"]) {
      writeDaemonInfo(home, { version: 1, url: badUrl, token: "t" });
      await expectError(new CacheClient({ home }).get(NS, "x"), { code: "invalid_input", status: 0 });
    }
  } finally {
    removeDir(home);
  }
  });
});

test("constructor validates baseUrl and options", () => {
  assert.throws(() => new CacheClient({ baseUrl: "not a url" }), (err) => err instanceof AgentCacheError && err.code === "invalid_input");
  assert.throws(() => new CacheClient({ baseUrl: "ftp://127.0.0.1:1" }), (err) => err instanceof AgentCacheError && err.code === "invalid_input");
  assert.throws(() => new CacheClient({ timeoutMs: -1, baseUrl: "http://127.0.0.1:1" }), (err) => err instanceof AgentCacheError && err.code === "invalid_input");
});

test("loopback HTTP URL safety rejects non-loopback hosts and non-http schemes locally", async () => {
  const invalidUrls = [
    "https://127.0.0.1:8080",
    "http://example.com:8080",
    "http://192.168.1.10:8080",
    "http://10.0.0.5:8080",
    "http://[2001:db8::1]:8080",
    "http://[::2]:8080",
    "ws://127.0.0.1:8080",
    "file:///tmp/cache",
    "http://user:secret@127.0.0.1:8080",
    "http://127.0.0.1:8080/prefix",
    "http://127.0.0.1:8080/?q=1",
    "http://127.0.0.1:99999",
    "",
    "not a url",
  ];
  for (const url of invalidUrls) {
    assert.throws(
      () => new CacheClient({ baseUrl: url, token: "tok" }),
      (err) => err instanceof AgentCacheError && err.code === "invalid_input" && err.status === 0,
      `expected constructor to reject ${url}`,
    );
    assert.throws(
      () => new CacheClient({ base_url: url, token: "tok" }),
      (err) => err instanceof AgentCacheError && err.code === "invalid_input" && err.status === 0,
      `expected constructor to reject snake_case ${url}`,
    );
  }

  const validUrls = [
    "http://127.0.0.1:8080",
    "http://localhost:8080",
    "http://[::1]:8080",
    "http://[::1]",
    "http://127.0.0.1:8080/",
  ];
  for (const url of validUrls) {
    const client = new CacheClient({ baseUrl: url, token: "tok" });
    client.close();
  }

  // AGENTCACHE_URL with non-loopback host or https must fail locally before fetch.
  await withEnv({ AGENTCACHE_URL: "http://example.com:12345", AGENTCACHE_TOKEN: "tok" }, async () => {
    await expectError(new CacheClient().get(NS, "k"), { code: "invalid_input", status: 0 });
  });
  await withEnv({ AGENTCACHE_URL: "https://127.0.0.1:12345", AGENTCACHE_TOKEN: "tok" }, async () => {
    await expectError(new CacheClient().get(NS, "k"), { code: "invalid_input", status: 0 });
  });

  // localhost base URL works end-to-end against a loopback server.
  await withServer(
    (req, res) => sendJson(res, 200, { state: "miss" }),
    async (server) => {
      const localhostUrl = `http://localhost:${server.port}`;
      const client = new CacheClient({ baseUrl: localhostUrl, token: TOKEN });
      const res = await client.get(NS, "via-localhost");
      assert.equal(res.state, "miss");
      assert.equal(server.requests.length, 1);
    },
  );
});

test("restart recovery: home-discovered client recovers on connection_error and daemon.json token 401", async () => {
  await withoutAgentCacheEnv(async () => {
    const home = makeTempHome();
    try {
      // Part 1: daemon moves to a new port and token; old port is closed.
      await withServer(
        (req, res) => sendJson(res, 200, { state: "miss" }),
        async (server1) => {
          writeDaemonInfo(home, { version: 1, url: server1.url, token: "token-v1" });
          const client = new CacheClient({ home });
          await client.get(NS, "first");
          assert.equal(server1.requests.at(-1).headers.authorization, "Bearer token-v1");

          await withServer(
            (req, res) => {
              if (req.headers.authorization !== "Bearer token-v2") {
                return sendJson(res, 401, { error: { code: "unauthorized", message: "bad token" } });
              }
              sendJson(res, 200, { state: "fresh", entry: wireEntry("after-restart") });
            },
            async (server2) => {
              // Close server1 inside a nested block? Keep server1 open but have it simulate dead port:
              // Instead close server1 explicitly before the retry.
              writeDaemonInfo(home, { version: 1, url: server2.url, token: "token-v2" });
              await server1.close();
              const recovered = await client.get(NS, "second");
              assert.equal(recovered.state, "fresh");
              assert.equal(recovered.entry.text(), "after-restart");
              assert.equal(server2.requests.length, 1, "one retry should reach the new daemon URL");
              assert.equal(server2.requests[0].headers.authorization, "Bearer token-v2");
            },
          );
        },
      );

      // Part 2: same URL, rotated token in daemon.json -> 401 triggers one re-read and retry.
      let currentToken = "token-a";
      await withServer(
        (req, res) => {
          if (req.headers.authorization !== `Bearer ${currentToken}` || req.body?.key === "always-401") {
            return sendJson(res, 401, { error: { code: "unauthorized", message: "unauthorized" } });
          }
          sendJson(res, 200, { state: "miss" });
        },
        async (server) => {
          writeDaemonInfo(home, { version: 1, url: server.url, token: "token-a" });
          const client = new CacheClient({ home });
          await client.get(NS, "warm");
          assert.equal(server.requests.length, 1);

          currentToken = "token-b";
          writeDaemonInfo(home, { version: 1, url: server.url, token: "token-b" });
          await client.get(NS, "after-rotation");
          assert.equal(server.requests.length, 3, "401 then one retry with refreshed token");
          assert.equal(server.requests[1].headers.authorization, "Bearer token-a");
          assert.equal(server.requests[2].headers.authorization, "Bearer token-b");

          // Unchanged token + 401: re-read finds no change, so only ONE request is sent.
          const before = server.requests.length;
          await expectError(client.get(NS, "always-401"), { code: "unauthorized", status: 401 });
          assert.equal(server.requests.length, before + 1, "unchanged discovery must not trigger a retry");
        },
      );

      // Part 3: explicit baseUrl clients never switch URLs or retry on 401/connection errors.
      await withServer(
        (req, res) => sendJson(res, 401, { error: { code: "unauthorized", message: "nope" } }),
        async (server) => {
          writeDaemonInfo(home, { version: 1, url: server.url, token: "other-token" });
          const explicit = new CacheClient({ baseUrl: server.url, token: "explicit-token", home });
          await expectError(explicit.get(NS, "x"), { code: "unauthorized", status: 401 });
          assert.equal(server.requests.length, 1, "explicit baseUrl must not retry or switch URLs");
        },
      );

      // Part 4: home-discovered URL with AGENTCACHE_TOKEN (not daemon.json token) does not retry on 401.
      await withServer(
        (req, res) => sendJson(res, 401, { error: { code: "unauthorized", message: "nope" } }),
        async (server) => {
          writeDaemonInfo(home, { version: 1, url: server.url, token: "file-token" });
          await withEnv({ AGENTCACHE_TOKEN: "env-token" }, async () => {
            const client = new CacheClient({ home });
            await expectError(client.get(NS, "x"), { code: "unauthorized", status: 401 });
            assert.equal(server.requests.length, 1, "401 with env token must not retry");
          });
        },
      );
    } finally {
      removeDir(home);
    }
  });
});

test("redirects are never followed with credentials (3xx surfaces as error, target gets nothing)", async () => {
  for (const redirectStatus of [302, 307, 308]) {
    let targetHits = 0;
    let leakedAuth = null;
    await withServer(
      (req, res) => {
        targetHits += 1;
        leakedAuth = req.headers.authorization ?? null;
        sendJson(res, 200, { state: "miss" });
      },
      async (target) => {
        await withServer(
          (req, res) => {
            res.writeHead(redirectStatus, { location: `${target.url}/stolen` });
            res.end();
          },
          async (origin) => {
            const client = new CacheClient({ baseUrl: origin.url, token: TOKEN });
            const err = await client.get(NS, "redirect-me").then(
              () => null,
              (e) => e,
            );
            assert.ok(err instanceof AgentCacheError, `expected AgentCacheError, got ${String(err)}`);
            assert.equal(err.status, redirectStatus);
            assert.ok(!String(err.message).includes(TOKEN));
            assert.equal(origin.requests.length, 1);
            assert.equal(origin.requests[0].headers.authorization, `Bearer ${TOKEN}`);
            assert.equal(targetHits, 0, `redirect target must receive no requests for ${redirectStatus}`);
            assert.equal(leakedAuth, null);
          },
        );
      },
    );
  }
});

test("token is redacted in server error messages and stacks", async () => {
  const secret = "SUPERSECRET-TOKEN-9876543210abcdef";
  await withServer(
    (req, res) => {
      if (req.url === "/v1/stats") {
        sendJson(res, 500, {
          error: { code: "internal", message: `upstream saw Authorization: Bearer ${secret} and token=${secret}` },
        });
        return;
      }
      sendJson(res, 401, {
        error: { code: "unauthorized", message: `rejected credential ${secret} (Bearer ${secret})` },
      });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: secret });
      for (const run of [() => client.get(NS, "k"), () => client.stats()]) {
        const err = await run().then(
          () => null,
          (e) => e,
        );
        assert.ok(err instanceof AgentCacheError);
        assert.ok(!err.message.includes(secret), `message leaked token: ${err.message}`);
        assert.ok(!String(err).includes(secret));
        assert.ok(!String(err.stack).includes(secret), `stack leaked token: ${err.stack}`);
        assert.ok(err.message.includes("[redacted]"));
        assert.ok(String(err.stack).includes("[redacted]"));
      }
    },
  );
});

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

test("key inputs map to raw/canonical wire shapes; invalid keys fail locally", async () => {
  await withServer(
    (req, res) => sendJson(res, 200, { state: "miss" }),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      await client.get(NS, { key: "raw-key" });
      let body = server.requests.at(-1).body;
      assert.deepEqual(body, { namespace: NS, key: "raw-key", allow_stale: false });
      assert.equal("schema" in body, false);
      assert.equal("components" in body, false);

      await client.get(NS, "shorthand-key");
      body = server.requests.at(-1).body;
      assert.deepEqual(body, { namespace: NS, key: "shorthand-key", allow_stale: false });

      const components = { b: 2, a: [1, null, "x"], nested: { ok: true } };
      await client.get(NS, { schema: "prompt.v1", components }, { allowStale: true });
      body = server.requests.at(-1).body;
      assert.deepEqual(body, {
        namespace: NS,
        schema: "prompt.v1",
        components,
        allow_stale: true,
      });
      assert.equal("key" in body, false);

      await client.get(NS, { schema: "s", components: null });
      assert.equal(server.requests.at(-1).body.components, null);
      assert.equal(server.requests.length, 4);

      const invalidInputs = [
        { key: "a", schema: "s", components: 1 },
        { key: "a", components: 1 },
        { key: "a", schema: "s" },
        { schema: "s", components: undefined },
        { schema: "s" },
        {},
        { key: "" },
        { schema: "", components: 1 },
        { key: 42 },
        "",
        null,
      ];
      for (const bad of invalidInputs) {
        await expectError(client.get(NS, bad), { code: "invalid_input", status: 0 });
      }
      assert.equal(server.requests.length, 4, "invalid keys must not reach the daemon");
    },
  );
});

// ---------------------------------------------------------------------------
// Transport and errors
// ---------------------------------------------------------------------------

test("connection failures map to connection_error and errors never include the token", async () => {
  let closedUrl;
  await withServer(
    (req, res) => {
      if (req.body?.key === "fail") {
        sendJson(res, 500, { error: { code: "storage_error", message: "disk failed" } });
        return;
      }
      sendJson(res, 200, { state: "miss" });
    },
    async (server) => {
      closedUrl = server.url;
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      const err = await expectError(client.get(NS, { key: "fail" }), {
        code: "storage_error",
        status: 500,
        message: "disk failed",
      });
      assert.ok(!err.message.includes(TOKEN));
      assert.ok(!String(err.stack).includes(TOKEN));
    },
  );

  // The mock server is closed now, so the connection is refused.
  const client = new CacheClient({ baseUrl: closedUrl, token: TOKEN, timeoutMs: 5000 });
  const err = await expectError(client.get(NS, { key: "x" }), {
    code: "connection_error",
    status: 0,
  });
  assert.ok(!err.message.includes(TOKEN));
  assert.ok(!String(err.stack).includes(TOKEN));
});

test("request timeout maps to connection_error", async () => {
  await withServer(
    () => {
      // Never respond.
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN, timeoutMs: 60 });
      const err = await expectError(client.get(NS, "slow"), {
        code: "connection_error",
        status: 0,
      });
      assert.ok(err.message.includes("timed out"));
      assert.ok(!err.message.includes(TOKEN));
    },
  );
});

test("server error envelopes and malformed responses map to AgentCacheError", async () => {
  await withServer(
    (req, res) => {
      switch (req.body?.key) {
        case "invalid":
          return sendJson(res, 422, { error: { code: "invalid_input", message: "ttl_ms out of range" } });
        case "forbidden":
          return sendJson(res, 403, { error: { code: "forbidden", message: "namespace not allowed" } });
        case "unauthorized":
          return sendJson(res, 401, { error: { code: "unauthorized", message: "missing or invalid token" } });
        case "lease":
          return sendJson(res, 409, { error: { code: "lease_invalid", message: "lease expired" } });
        case "quota":
          return sendJson(res, 507, { error: { code: "quota_exceeded", message: "disk quota exceeded" } });
        case "too-large":
          return sendJson(res, 413, { error: { code: "too_large", message: "value too large" } });
        case "plain-500":
          return sendText(res, 500, "<html>internal error</html>");
        case "empty-500":
          return sendText(res, 500, "");
        case "plain-403":
          return sendText(res, 403, "forbidden");
        case "teapot":
          return sendText(res, 418, "short and stout");
        case "empty-200":
          return sendText(res, 200, "");
        case "bad-json":
          return sendText(res, 200, "this is not json");
        case "bad-state":
          return sendJson(res, 200, { state: "weird" });
        case "missing-entry":
          return sendJson(res, 200, { state: "fresh" });
        case "bad-entry-value":
          return sendJson(res, 200, { state: "fresh", entry: wireMeta() });
        default:
          return sendJson(res, 200, { state: "miss" });
      }
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      const invalid = await expectError(client.get(NS, "invalid"), {
        code: "invalid_input",
        status: 422,
        messageIncludes: "ttl_ms out of range",
      });
      assert.ok(invalid instanceof AgentCacheError);
      await expectError(client.get(NS, "forbidden"), { code: "forbidden", status: 403 });
      await expectError(client.get(NS, "unauthorized"), { code: "unauthorized", status: 401 });
      await expectError(client.get(NS, "lease"), { code: "lease_invalid", status: 409 });
      await expectError(client.get(NS, "quota"), { code: "quota_exceeded", status: 507 });
      await expectError(client.get(NS, "too-large"), { code: "too_large", status: 413 });

      // Non-envelope errors fall back to status-based codes without echoing the body.
      const plain = await expectError(client.get(NS, "plain-500"), { code: "internal", status: 500 });
      assert.ok(!plain.message.includes("<html>"));
      await expectError(client.get(NS, "empty-500"), { code: "internal", status: 500 });
      await expectError(client.get(NS, "plain-403"), { code: "forbidden", status: 403 });
      await expectError(client.get(NS, "teapot"), { code: "http_error", status: 418 });
      await expectError(client.get(NS, "empty-200"), { code: "invalid_response", status: 200 });
      await expectError(client.get(NS, "bad-json"), { code: "invalid_response", status: 200 });
      await expectError(client.get(NS, "bad-state"), { code: "invalid_response", status: 0 });
      await expectError(client.get(NS, "missing-entry"), { code: "invalid_response", status: 0 });
      await expectError(client.get(NS, "bad-entry-value"), { code: "invalid_response", status: 0 });
    },
  );
});

// ---------------------------------------------------------------------------
// get / set
// ---------------------------------------------------------------------------

test("get parses miss, fresh hit, stale opt-in, binary values and entry helpers", async () => {
  const textEntry = wireEntry(Buffer.from("héllo world", "utf8"), {
    content_type: "text/plain",
    created_at_ms: 1000,
    fresh_until_ms: 2000,
    stale_until_ms: 3000,
    version: "v".repeat(32),
    checksum: "c".repeat(64),
    tags: ["t1", "t2"],
    subjects: ["s1"],
    provenance: {
      source: "unit-test",
      producer: "mock",
      uri: "https://example.test/doc",
      retrieved_at_ms: 123456,
      trust: "trusted",
      sensitivity: "confidential",
    },
    persisted: false,
  });
  const jsonEntry = wireEntry(Buffer.from(JSON.stringify({ ok: true, n: 3 }), "utf8"), {
    content_type: "application/json",
  });
  const staleEntry = wireEntry("old value", { content_type: "text/plain" });
  const binaryEntry = wireEntry(new Uint8Array([0, 1, 254, 255]));

  await withServer(
    (req, res) => {
      const key = req.body.key;
      if (key === "fresh") return sendJson(res, 200, { state: "fresh", entry: textEntry });
      if (key === "json") return sendJson(res, 200, { state: "fresh", entry: jsonEntry });
      if (key === "binary") return sendJson(res, 200, { state: "fresh", entry: binaryEntry });
      if (key === "stale") {
        if (req.body.allow_stale === true) return sendJson(res, 200, { state: "stale", entry: staleEntry });
        return sendJson(res, 200, { state: "miss" });
      }
      return sendJson(res, 200, { state: "miss" });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      const miss = await client.get(NS, { key: "missing" });
      assert.deepEqual(miss, { state: "miss", entry: null });

      const fresh = await client.get(NS, { key: "fresh" });
      assert.equal(fresh.state, "fresh");
      assert.ok(fresh.entry instanceof CacheEntry);
      assert.ok(fresh.entry.value instanceof Uint8Array);
      assert.equal(Buffer.isBuffer(fresh.entry.value), false);
      assert.deepEqual(Array.from(fresh.entry.value), Array.from(Buffer.from("héllo world", "utf8")));
      assert.equal(fresh.entry.text(), "héllo world");
      assert.equal(fresh.entry.contentType, "text/plain");
      assert.equal(fresh.entry.sizeBytes, Buffer.byteLength("héllo world"));
      assert.equal(fresh.entry.createdAtMs, 1000);
      assert.equal(fresh.entry.freshUntilMs, 2000);
      assert.equal(fresh.entry.staleUntilMs, 3000);
      assert.equal(fresh.entry.version, "v".repeat(32));
      assert.equal(fresh.entry.checksum, "c".repeat(64));
      assert.deepEqual(fresh.entry.tags, ["t1", "t2"]);
      assert.deepEqual(fresh.entry.subjects, ["s1"]);
      assert.deepEqual(fresh.entry.provenance, {
        source: "unit-test",
        producer: "mock",
        uri: "https://example.test/doc",
        retrievedAtMs: 123456,
        trust: "trusted",
        sensitivity: "confidential",
      });
      assert.equal(fresh.entry.persisted, false);

      const parsed = await client.get(NS, { key: "json" });
      assert.equal(parsed.state, "fresh");
      assert.deepEqual(parsed.entry.json(), { ok: true, n: 3 });
      assert.equal(parsed.entry.staleUntilMs, null);
      assert.deepEqual(parsed.entry.provenance, {
        source: null,
        producer: null,
        uri: null,
        retrievedAtMs: null,
        trust: "untrusted",
        sensitivity: "internal",
      });

      const binary = await client.get(NS, { key: "binary" });
      assert.deepEqual(Array.from(binary.entry.value), [0, 1, 254, 255]);
      assert.equal(binary.entry.contentType, "application/octet-stream");

      const noStale = await client.get(NS, { key: "stale" });
      assert.deepEqual(noStale, { state: "miss", entry: null });
      assert.equal(server.requests.at(-1).body.allow_stale, false);

      const stale = await client.get(NS, { key: "stale" }, { allowStale: true });
      assert.equal(stale.state, "stale");
      assert.equal(stale.entry.text(), "old value");
      assert.equal(server.requests.at(-1).body.allow_stale, true);

      const staleSnake = await client.get(NS, { key: "stale" }, { allow_stale: true });
      assert.equal(staleSnake.state, "stale");
    },
  );
});

test("set encodes bytes, text, JSON and wrappers; options map to wire snake_case", async () => {
  const responseMeta = wireMeta({
    content_type: "text/plain",
    size_bytes: 5,
    persisted: true,
    tags: ["t1"],
    subjects: ["s1"],
    stale_until_ms: 1_700_000_100_000,
    provenance: {
      source: "src",
      producer: "prod",
      uri: "https://example.test/x",
      retrieved_at_ms: 123,
      trust: "trusted",
      sensitivity: "confidential",
    },
  });
  await withServer(
    (req, res) => {
      if (req.body?.key === "memory") {
        return sendJson(res, 200, { stored: true, persisted: false, entry: wireMeta({ persisted: false }) });
      }
      sendJson(res, 200, { stored: true, persisted: true, entry: responseMeta });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      const lastBody = () => server.requests.at(-1).body;

      const binary = new Uint8Array([0, 1, 2, 254, 255]);
      const r1 = await client.set(NS, { key: "bin" }, binary, { ttlMs: 60_000 });
      assert.equal(r1.stored, true);
      assert.equal(r1.persisted, true);
      assert.equal(r1.entry.contentType, "text/plain");
      assert.equal(r1.entry.sizeBytes, 5);
      assert.equal(r1.entry.staleUntilMs, 1_700_000_100_000);
      assert.equal(r1.entry.persisted, true);
      assert.deepEqual(r1.entry.tags, ["t1"]);
      assert.deepEqual(r1.entry.provenance, {
        source: "src",
        producer: "prod",
        uri: "https://example.test/x",
        retrievedAtMs: 123,
        trust: "trusted",
        sensitivity: "confidential",
      });
      assert.deepEqual(lastBody(), {
        namespace: NS,
        key: "bin",
        value: "AAEC/v8=",
        content_type: "application/octet-stream",
        ttl_ms: 60_000,
      });

      // string (UTF-8, text/plain; charset=utf-8)
      await client.set(NS, { key: "text" }, "héllo", { ttlMs: 5 });
      assert.equal(lastBody().value, Buffer.from("héllo", "utf8").toString("base64"));
      assert.equal(lastBody().content_type, "text/plain; charset=utf-8");

      // JSON with explicit content type via options
      await client.set(NS, { key: "json" }, { a: 1, b: "x" }, { ttlMs: 1000, contentType: "application/vnd.example+json" });
      assert.equal(lastBody().value, Buffer.from(JSON.stringify({ a: 1, b: "x" }), "utf8").toString("base64"));
      assert.equal(lastBody().content_type, "application/vnd.example+json");

      // JSON with default content type
      await client.set(NS, { key: "json-default" }, { a: 1 }, { ttlMs: 1000 });
      assert.equal(lastBody().content_type, "application/json");

      // Branded wrapper withContentType(value, contentType) with bytes
      await client.set(NS, { key: "wrap-bin" }, withContentType(new Uint8Array([9, 8, 7]), "image/png"), { ttlMs: 1000 });
      assert.equal(lastBody().value, "CQgH");
      assert.equal(lastBody().content_type, "image/png");

      // Branded wrapper with JSON object value
      await client.set(NS, { key: "wrap-json" }, withContentType({ ok: true }, "application/vnd.x+json"), { ttlMs: 1000 });
      assert.equal(lastBody().value, Buffer.from('{"ok":true}', "utf8").toString("base64"));
      assert.equal(lastBody().content_type, "application/vnd.x+json");

      // Branded wrapper contentType overrides options.contentType
      await client.set(NS, { key: "wrap-override" }, withContentType("a,b", "text/csv"), {
        ttlMs: 1000,
        contentType: "text/plain",
      });
      assert.equal(lastBody().value, Buffer.from("a,b", "utf8").toString("base64"));
      assert.equal(lastBody().content_type, "text/csv");

      // A plain object { value, contentType } is JSON data, NOT a wrapper
      await client.set(NS, { key: "plain-collision" }, { value: 5, contentType: "text/csv" }, { ttlMs: 1000 });
      assert.equal(lastBody().content_type, "application/json");
      assert.equal(lastBody().value, Buffer.from('{"value":5,"contentType":"text/csv"}', "utf8").toString("base64"));

      // A plain object with "value" but no content-type key is JSON data
      await client.set(NS, { key: "plain-value" }, { value: "x" }, { ttlMs: 1000 });
      assert.equal(lastBody().content_type, "application/json");
      assert.equal(lastBody().value, Buffer.from('{"value":"x"}', "utf8").toString("base64"));

      // withContentType helper
      await client.set(NS, { key: "helper" }, withContentType([1, 2, 3], "application/x-array"), { ttlMs: 1000 });
      assert.equal(lastBody().content_type, "application/x-array");
      assert.equal(lastBody().value, Buffer.from("[1,2,3]", "utf8").toString("base64"));

      // Full options with a canonical key
      await client.set(NS, { schema: "doc.v1", components: { id: 7 } }, "body", {
        ttlMs: 5000,
        staleMs: 1000,
        tags: ["t1", "t2"],
        subjects: ["s1"],
        provenance: {
          source: "src",
          producer: "prod",
          uri: "https://example.test/x",
          retrievedAtMs: 123,
          trust: "trusted",
          sensitivity: "confidential",
        },
        persistence: "disk",
        contentType: "text/markdown",
      });
      assert.deepEqual(lastBody(), {
        namespace: NS,
        schema: "doc.v1",
        components: { id: 7 },
        value: Buffer.from("body", "utf8").toString("base64"),
        content_type: "text/markdown",
        ttl_ms: 5000,
        stale_ms: 1000,
        tags: ["t1", "t2"],
        subjects: ["s1"],
        provenance: {
          source: "src",
          producer: "prod",
          uri: "https://example.test/x",
          retrieved_at_ms: 123,
          trust: "trusted",
          sensitivity: "confidential",
        },
        persistence: "disk",
      });

      // snake_case option aliases and explicit lease id
      await client.set(NS, { key: "snake" }, "x", {
        ttl_ms: 10,
        stale_ms: 5,
        lease_id: "lease-xyz",
        content_type: "text/csv",
      });
      assert.deepEqual(lastBody(), {
        namespace: NS,
        key: "snake",
        value: "eA==",
        content_type: "text/csv",
        ttl_ms: 10,
        stale_ms: 5,
        lease_id: "lease-xyz",
      });

      // Memory-only persistence
      const memory = await client.set(NS, { key: "memory" }, "x", { ttlMs: 10, persistence: "memory" });
      assert.equal(memory.persisted, false);
      assert.equal(memory.entry.persisted, false);
      assert.equal(lastBody().persistence, "memory");
      assert.equal(lastBody().stale_ms, undefined);
      assert.equal(lastBody().lease_id, undefined);
      assert.equal(lastBody().tags, undefined);
    },
  );
});

test("withContentType branding and plain { value, contentType } objects are distinct", async () => {
  const wrapped = withContentType(5, "text/csv");
  assert.deepEqual(wrapped, { value: 5, contentType: "text/csv" });
  assert.deepEqual(Object.keys(wrapped), ["value", "contentType"]);
  assert.throws(() => withContentType("x", ""), (err) => err instanceof AgentCacheError && err.code === "invalid_input");
  assert.throws(() => withContentType("x", "   "), (err) => err instanceof AgentCacheError && err.code === "invalid_input");

  await withServer(
    (req, res) => sendJson(res, 200, { stored: true, persisted: true, entry: wireMeta() }),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      await client.set(NS, "plain", { value: 5, contentType: "text/csv" }, { ttlMs: 1000 });
      const plainBody = server.requests.at(-1).body;
      assert.equal(plainBody.content_type, "application/json");
      assert.equal(Buffer.from(plainBody.value, "base64").toString("utf8"), '{"value":5,"contentType":"text/csv"}');

      await client.set(NS, "branded", withContentType(5, "text/csv"), { ttlMs: 1000 });
      const brandedBody = server.requests.at(-1).body;
      assert.equal(brandedBody.content_type, "text/csv");
      assert.equal(Buffer.from(brandedBody.value, "base64").toString("utf8"), "5");

      // Also via loader in getOrLoad against a tiny lease mock.
      const mock = createLeaseDaemon();
      server.setHandler(mock.handler);
      const plainLoad = await client.getOrLoad(NS, "gol-plain", () => ({ value: 5, contentType: "text/csv" }), {
        ttlMs: 1000,
      });
      assert.equal(plainLoad.entry.contentType, "application/json");
      assert.deepEqual(plainLoad.entry.json(), { value: 5, contentType: "text/csv" });

      const wrappedLoad = await client.getOrLoad(NS, "gol-wrapped", () => withContentType("5", "text/csv"), {
        ttlMs: 1000,
      });
      assert.equal(wrappedLoad.entry.contentType, "text/csv");
      assert.equal(wrappedLoad.entry.text(), "5");
    },
  );
});

test("set rejects missing ttl, invalid options and non-serializable values locally", async () => {
  await withServer(
    (req, res) => sendJson(res, 200, { stored: true, persisted: true, entry: wireMeta() }),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      const circular = {};
      circular.self = circular;

      await expectError(client.set(NS, "k", "v"), { code: "invalid_input", status: 0 });
      await expectError(client.set(NS, "k", "v", { ttlMs: 0 }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 1.5 }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 10, staleMs: -1 }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 10, persistence: "forever" }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 10, provenance: { trust: "bogus" } }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 10, provenance: { retrieved_at_ms: -1 } }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", "v", { ttlMs: 10, tags: "nope" }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", circular, { ttlMs: 10 }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", undefined, { ttlMs: 10 }), { code: "invalid_input" });
      await expectError(client.set(NS, "k", 10n, { ttlMs: 10 }), { code: "invalid_input" });
      await expectError(client.set(NS, { key: "x", schema: "s", components: 1 }, "v", { ttlMs: 10 }), { code: "invalid_input" });

      // Non-finite numbers and unsupported JSON boundary values.
      for (const badValue of [
        NaN,
        Infinity,
        -Infinity,
        { a: NaN },
        { nested: [1, Infinity] },
        () => 42,
        Symbol("nope"),
        withContentType(undefined, "application/json"),
        withContentType(NaN, "application/json"),
      ]) {
        await expectError(client.set(NS, "k", badValue, { ttlMs: 10 }), { code: "invalid_input", status: 0 });
      }

      // Non-finite numbers in canonical key components or provenance fail locally too.
      await expectError(client.get(NS, { schema: "s", components: { x: NaN } }), { code: "invalid_input", status: 0 });
      await expectError(
        client.set(NS, "k", "v", { ttlMs: 10, provenance: { retrievedAtMs: Infinity } }),
        { code: "invalid_input", status: 0 },
      );

      assert.equal(server.requests.length, 0, "invalid set inputs must not reach the daemon");
    },
  );
});

// ---------------------------------------------------------------------------
// delete / invalidate / erase / prune / stats
// ---------------------------------------------------------------------------

test("delete sends raw/canonical keys and optional expected_version", async () => {
  await withServer(
    (req, res) => {
      const body = req.body;
      const deleted = body.key === "present" || (body.schema === "s" && body.expected_version === "v2");
      sendJson(res, 200, { deleted });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      assert.deepEqual(await client.delete(NS, { key: "present" }), { deleted: true });
      assert.deepEqual(server.requests.at(-1).body, { namespace: NS, key: "present" });
      assert.equal("expected_version" in server.requests.at(-1).body, false);

      assert.deepEqual(await client.delete(NS, { key: "absent" }), { deleted: false });

      assert.deepEqual(await client.delete(NS, { schema: "s", components: [1, 2] }, { expectedVersion: "v1" }), { deleted: false });
      assert.deepEqual(server.requests.at(-1).body, {
        namespace: NS,
        schema: "s",
        components: [1, 2],
        expected_version: "v1",
      });

      assert.deepEqual(await client.delete(NS, { schema: "s", components: [1, 2] }, { expected_version: "v2" }), { deleted: true });

      await expectError(client.delete(NS, { key: "a", schema: "s", components: 1 }), { code: "invalid_input" });
    },
  );
});

test("invalidate, erase and prune map requests and responses", async () => {
  await withServer(
    (req, res) => {
      if (req.url === "/v1/invalidate") {
        return sendJson(res, 200, {
          generations: Object.fromEntries(req.body.tags.map((tag, i) => [tag, i + 2])),
        });
      }
      if (req.url === "/v1/erase") {
        return sendJson(res, 200, { erased_entries: req.body.all === true ? 7 : req.body.subjects.length });
      }
      if (req.url === "/v1/prune") return sendJson(res, 200, { erased_entries: 4 });
      sendJson(res, 404, { error: { code: "not_found", message: "unexpected route" } });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });

      const inv = await client.invalidate(NS, ["tag-a", "tag-b"]);
      assert.deepEqual(inv, { generations: { "tag-a": 2, "tag-b": 3 } });
      assert.equal(server.requests.at(-1).url, "/v1/invalidate");
      assert.deepEqual(server.requests.at(-1).body, { namespace: NS, tags: ["tag-a", "tag-b"] });
      const beforeBadTags = server.requests.length;
      await expectError(client.invalidate(NS, "tag-a"), { code: "invalid_input", status: 0 });
      await expectError(client.invalidate(NS, []), { code: "invalid_input", status: 0 });
      assert.equal(server.requests.length, beforeBadTags, "empty or non-array tags must not reach the daemon");

      const erasedAll = await client.erase(NS, { all: true });
      assert.deepEqual(erasedAll, { erasedEntries: 7 });
      assert.deepEqual(server.requests.at(-1).body, { namespace: NS, all: true });

      const erasedSubjects = await client.erase(NS, { subjects: ["u1", "u2"] });
      assert.deepEqual(erasedSubjects, { erasedEntries: 2 });
      assert.deepEqual(server.requests.at(-1).body, { namespace: NS, subjects: ["u1", "u2"] });
      assert.equal("all" in server.requests.at(-1).body, false);

      const countBefore = server.requests.length;
      for (const bad of [
        {},
        { all: false },
        { subjects: [] },
        { subjects: [], all: false },
        { all: true, subjects: ["u1"] },
        { all: true, subjects: [] },
      ]) {
        await expectError(client.erase(NS, bad), { code: "invalid_input" });
      }
      assert.equal(server.requests.length, countBefore, "invalid erase selectors must not reach the daemon");

      const pruned = await client.prune();
      assert.deepEqual(pruned, { erasedEntries: 4 });
      assert.equal(server.requests.at(-1).method, "POST");
      assert.equal(server.requests.at(-1).url, "/v1/prune");
      assert.deepEqual(server.requests.at(-1).body, {});
    },
  );
});

test("stats uses GET with auth and returns wire snake_case sections without duplicates", async () => {
  const wireStats = {
    core: wireCoreStats({ l1_hits: 3, load_attempts: 2, load_coalesced: 1, tags_invalidated: 4 }),
    disk: wireDiskStats(),
    server: wireServerStats({ leases_acquired: 2, lease_waits: 1, lease_releases: 1, unauthorized: 0 }),
  };
  assert.equal(Object.keys(wireStats.core).length, 25);
  assert.equal(Object.keys(wireStats.disk).length, 13);
  assert.equal(Object.keys(wireStats.server).length, 9);

  await withServer(
    (req, res) => sendJson(res, 200, wireStats),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      const stats = await client.stats();

      const req = server.requests.at(-1);
      assert.equal(req.method, "GET");
      assert.equal(req.url, "/v1/stats");
      assert.equal(req.rawBody, "");
      assert.equal(req.headers.authorization, `Bearer ${TOKEN}`);

      assert.deepEqual(stats, wireStats);
      assert.equal(Object.keys(stats.core).length, 25);
      assert.equal(Object.keys(stats.disk).length, 13);
      assert.equal(Object.keys(stats.server).length, 9);

      assert.equal(stats.core.l1_hits, 3);
      assert.equal(stats.core.gets, 10);
      assert.equal(stats.core.fresh_hits, 6);
      assert.equal(stats.core.load_attempts, 2);
      assert.equal(stats.core.load_coalesced, 1);
      assert.equal(stats.core.tags_invalidated, 4);
      assert.equal(stats.disk.engine, "sqlite");
      assert.equal(stats.disk.sqlite_version, "3.55.0");
      assert.equal(stats.disk.entries, 4);
      assert.equal(stats.disk.blob_files, 1);
      assert.equal(stats.disk.encryption_enabled, false);
      assert.equal(stats.server.requests, 42);
      assert.equal(stats.server.leases_acquired, 2);
      assert.equal(stats.server.lease_waits, 1);
      assert.equal(stats.server.unauthorized, 0);

      // No camelCase aliases or nonexistent legacy fields exist on returned stats.
      for (const section of [stats.core, stats.disk, stats.server]) {
        for (const key of Object.keys(section)) {
          assert.ok(!/[A-Z]/.test(key), `unexpected camelCase key in stats: ${key}`);
        }
      }
      assert.equal("hits" in stats.core, false);
      assert.equal("invalidations" in stats.core, false);
      assert.equal("l1Misses" in stats.core, false);
      assert.equal("sqliteVersion" in stats.disk, false);
      assert.equal("encryptionEnabled" in stats.disk, false);
      assert.equal("leasesAcquired" in stats.server, false);
    },
  );

  // Malformed stats sections are rejected with invalid_response.
  await withServer(
    (req, res) => sendJson(res, 200, { core: {}, disk: {} }),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      await expectError(client.stats(), { code: "invalid_response" });
    },
  );
});

test("releaseLease posts lease_id and returns released", async () => {
  await withServer(
    (req, res) => {
      assert.equal(req.url, "/v1/lease/release");
      sendJson(res, 200, { released: req.body.lease_id === "lease-1" });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      assert.deepEqual(await client.releaseLease("lease-1"), { released: true });
      assert.deepEqual(server.requests.at(-1).body, { lease_id: "lease-1" });
      assert.deepEqual(await client.releaseLease("lease-2"), { released: false });
      await expectError(client.releaseLease(""), { code: "invalid_input", status: 0 });
      assert.equal(server.requests.length, 2);
    },
  );
});

test("close marks the client closed; later calls fail with code closed", async () => {
  await withServer(
    (req, res) => sendJson(res, 200, { state: "miss" }),
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      assert.equal((await client.get(NS, "a")).state, "miss");
      client.close();
      client.close(); // idempotent
      await expectError(client.get(NS, "b"), { code: "closed", status: 0 });
      await expectError(client.set(NS, "b", "v", { ttlMs: 10 }), { code: "closed", status: 0 });
      await expectError(client.stats(), { code: "closed", status: 0 });
      await expectError(client.releaseLease("lease-1"), { code: "closed", status: 0 });
      await expectError(client.getOrLoad(NS, "b", () => "v", { ttlMs: 10 }), { code: "closed", status: 0 });
      assert.equal(server.requests.length, 1, "closed clients must not reach the daemon");
    },
  );
});

// ---------------------------------------------------------------------------
// getOrLoad lease loop
// ---------------------------------------------------------------------------

test("getOrLoad: acquired path loads, sets with lease_id, and the next call hits", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    let loaderCalls = 0;
    const loader = async () => {
      loaderCalls += 1;
      return { answer: 42, ok: true };
    };

    const first = await client.getOrLoad(NS, { key: "gol" }, loader, {
      ttlMs: 5000,
      staleMs: 250,
      tags: ["t1"],
      subjects: ["s1"],
      provenance: { trust: "internal", sensitivity: "public", retrievedAtMs: 7 },
      persistence: "auto",
      leaseMs: 12_000,
    });
    assert.equal(first.state, "fresh");
    assert.equal(first.loaded, true);
    assert.ok(first.entry instanceof CacheEntry);
    assert.equal(first.entry.contentType, "application/json");
    assert.deepEqual(first.entry.json(), { answer: 42, ok: true });
    assert.equal(first.entry.text(), '{"answer":42,"ok":true}');
    assert.equal(first.entry.persisted, true);
    assert.deepEqual(first.entry.tags, ["t1"]);
    assert.deepEqual(first.entry.subjects, ["s1"]);

    assert.deepEqual(mock.state.acquireBodies[0], {
      namespace: NS,
      key: "gol",
      allow_stale: false,
      lease_ms: 12_000,
    });
    assert.equal(mock.state.setBodies.length, 1);
    assert.deepEqual(mock.state.setBodies[0], {
      namespace: NS,
      key: "gol",
      value: Buffer.from('{"answer":42,"ok":true}', "utf8").toString("base64"),
      content_type: "application/json",
      ttl_ms: 5000,
      stale_ms: 250,
      tags: ["t1"],
      subjects: ["s1"],
      provenance: { trust: "internal", sensitivity: "public", retrieved_at_ms: 7 },
      persistence: "auto",
      lease_id: "lease-1",
    });
    assert.equal(mock.state.acquireCalls, 1);
    assert.equal(mock.state.setCalls, 1);
    assert.equal(mock.state.releaseCalls, 0, "a successful set with lease_id releases the lease server-side");
    assert.equal(mock.state.leases.size, 0);

    const second = await client.getOrLoad(NS, { key: "gol" }, loader, { ttlMs: 5000 });
    assert.equal(second.state, "fresh");
    assert.equal(second.loaded, false);
    assert.deepEqual(second.entry.json(), { answer: 42, ok: true });
    assert.equal(loaderCalls, 1);
    assert.equal(mock.state.acquireCalls, 2);
    assert.equal(mock.state.setCalls, 1);
    assert.deepEqual(mock.state.acquireBodies[1], {
      namespace: NS,
      key: "gol",
      allow_stale: false,
      lease_ms: 30_000,
    });
  });
});

test("getOrLoad: fresh hit and allowed stale hit skip the loader", async () => {
  const mock = createLeaseDaemon();
  mock.state.entries.set("k:hot", wireEntry("cached value", { content_type: "text/plain" }));
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const loader = () => {
      throw new Error("loader must not run on a hit");
    };

    const fresh = await client.getOrLoad(NS, { key: "hot" }, loader, { ttlMs: 1000 });
    assert.equal(fresh.state, "fresh");
    assert.equal(fresh.loaded, false);
    assert.equal(fresh.entry.text(), "cached value");
    assert.deepEqual(mock.state.acquireBodies.at(-1), {
      namespace: NS,
      key: "hot",
      allow_stale: false,
      lease_ms: 30_000,
    });
    assert.equal(mock.state.setCalls, 0);

    mock.state.staleOnHit = true;
    const stale = await client.getOrLoad(NS, { key: "hot" }, loader, { ttlMs: 1000, allowStale: true });
    assert.equal(stale.state, "stale");
    assert.equal(stale.loaded, false);
    assert.equal(stale.entry.text(), "cached value");
    assert.equal(mock.state.acquireBodies.at(-1).allow_stale, true);
    assert.equal(mock.state.setCalls, 0);
  });
});

test("getOrLoad: loader may return string, bytes, JSON, tuple, wrapper or option content type", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const run = (key, loader, options = {}) =>
      client.getOrLoad(NS, { key }, loader, { ttlMs: 5000, ...options });

    const s = await run("s", () => "plain text");
    assert.equal(s.loaded, true);
    assert.equal(s.entry.contentType, "text/plain; charset=utf-8");
    assert.equal(s.entry.text(), "plain text");
    assert.equal(mock.state.setBodies.at(-1).content_type, "text/plain; charset=utf-8");
    assert.equal(mock.state.setBodies.at(-1).value, Buffer.from("plain text", "utf8").toString("base64"));

    const bytes = new Uint8Array([0, 255, 128, 7]);
    const b = await run("b", async () => bytes);
    assert.equal(b.entry.contentType, "application/octet-stream");
    assert.deepEqual(Array.from(b.entry.value), [0, 255, 128, 7]);
    assert.equal(Buffer.isBuffer(b.entry.value), false);

    const j = await run("j", () => ({ nested: [1, true, null] }));
    assert.equal(j.entry.contentType, "application/json");
    assert.deepEqual(j.entry.json(), { nested: [1, true, null] });

    const t = await run("t", () => ["# Title", "text/markdown"]);
    assert.equal(t.entry.contentType, "text/markdown");
    assert.equal(t.entry.text(), "# Title");
    assert.equal(mock.state.setBodies.at(-1).content_type, "text/markdown");

    const w = await run("w", () => withContentType(new Uint8Array([1, 2, 3]), "application/x-custom"));
    assert.equal(w.entry.contentType, "application/x-custom");
    assert.deepEqual(Array.from(w.entry.value), [1, 2, 3]);

    const helper = await run("helper", () => withContentType("a,b", "text/csv"));
    assert.equal(helper.entry.contentType, "text/csv");
    assert.equal(helper.entry.text(), "a,b");

    const opt = await run("opt", () => "a,b", { contentType: "text/csv" });
    assert.equal(opt.entry.contentType, "text/csv");

    // A two-element JSON array whose second item is not a MIME type is JSON data.
    const arr = await run("arr", () => ["a", "b"]);
    assert.equal(arr.entry.contentType, "application/json");
    assert.deepEqual(arr.entry.json(), ["a", "b"]);

    assert.equal(mock.state.setCalls, 8);
    assert.equal(mock.state.releaseCalls, 0);
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: loader errors release the lease and rethrow the original error", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const boom = new Error("loader exploded");

    let caught;
    try {
      await client.getOrLoad(
        NS,
        { key: "err" },
        async () => {
          throw boom;
        },
        { ttlMs: 5000 },
      );
    } catch (err) {
      caught = err;
    }
    assert.equal(caught, boom);
    assert.equal(mock.state.releaseCalls, 1);
    assert.deepEqual(mock.state.releaseBodies[0], { lease_id: "lease-1" });
    assert.equal(mock.state.setCalls, 0);
    assert.equal(mock.state.leases.size, 0);
    assert.ok(!caught.message.includes(TOKEN));

    // The released lease no longer blocks the next caller.
    const ok = await client.getOrLoad(NS, { key: "err" }, () => "recovered", { ttlMs: 5000 });
    assert.equal(ok.loaded, true);
    assert.equal(ok.entry.text(), "recovered");
    assert.equal(mock.state.acquireCalls, 2);
    assert.equal(mock.state.releaseCalls, 1);
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: unserializable loader values release the lease", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const circular = {};
    circular.self = circular;
    await expectError(client.getOrLoad(NS, { key: "bad-value" }, () => circular, { ttlMs: 1000 }), {
      code: "invalid_input",
      status: 0,
    });
    assert.equal(mock.state.setCalls, 0);
    assert.equal(mock.state.releaseCalls, 1);
    assert.equal(mock.state.releaseBodies[0].lease_id, "lease-1");
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: concurrent waiters sleep retry_after_ms and receive the loaded value", async () => {
  const mock = createLeaseDaemon({ retryAfterMs: 10 });
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    let loaderCalls = 0;
    const loader = async () => {
      loaderCalls += 1;
      const call = loaderCalls;
      await sleep(90);
      return `value-${call}`;
    };
    const options = { ttlMs: 5000, leaseMs: 10_000, waitTimeoutMs: 3000 };

    const firstPromise = client.getOrLoad(NS, { key: "shared" }, loader, options);
    const waitStart = Date.now();
    while (mock.state.leases.size === 0) {
      if (Date.now() - waitStart > 2000) throw new Error("first caller never acquired a lease");
      await sleep(2);
    }
    const secondPromise = client.getOrLoad(NS, { key: "shared" }, loader, options);
    const [first, second] = await Promise.all([firstPromise, secondPromise]);

    assert.equal(loaderCalls, 1);
    assert.equal(first.loaded, true);
    assert.equal(second.loaded, false);
    assert.equal(first.state, "fresh");
    assert.equal(second.state, "fresh");
    assert.equal(first.entry.text(), "value-1");
    assert.equal(second.entry.text(), "value-1");
    assert.ok(mock.state.waitResponses >= 1, "second caller should have received at least one wait");
    assert.ok(mock.state.acquireCalls >= 3, `expected retries, got ${mock.state.acquireCalls} acquire calls`);
    assert.equal(mock.state.setCalls, 1);
    assert.equal(mock.state.releaseCalls, 0);
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: lease_invalid on set retries acquire within the deadline", async () => {
  const mock = createLeaseDaemon({ invalidSetFailures: 1 });
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    let loaderCalls = 0;
    const result = await client.getOrLoad(
      NS,
      { key: "raced" },
      () => {
        loaderCalls += 1;
        return `attempt-${loaderCalls}`;
      },
      { ttlMs: 5000, leaseMs: 5000, waitTimeoutMs: 2000 },
    );

    assert.equal(loaderCalls, 2);
    assert.equal(result.loaded, true);
    assert.equal(result.state, "fresh");
    assert.equal(result.entry.text(), "attempt-2");
    assert.equal(mock.state.acquireCalls, 2);
    assert.equal(mock.state.setCalls, 2);
    assert.deepEqual(mock.state.setBodies.map((body) => body.lease_id), ["lease-1", "lease-2"]);
    assert.equal(mock.state.releaseCalls, 0);
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: repeated lease_invalid respects the wait deadline", async () => {
  const mock = createLeaseDaemon({ invalidSetFailures: 1000 });
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    let loaderCalls = 0;
    const started = Date.now();
    const err = await expectError(
      client.getOrLoad(
        NS,
        { key: "always-raced" },
        () => {
          loaderCalls += 1;
          return "x";
        },
        { ttlMs: 5000, leaseMs: 5000, waitTimeoutMs: 40 },
      ),
      { code: "timeout", status: 0 },
    );
    const elapsed = Date.now() - started;
    assert.ok(err.message.includes("Timed out"));
    assert.ok(loaderCalls >= 2, `loader should have run at least twice, ran ${loaderCalls} times`);
    assert.ok(mock.state.acquireCalls >= 2);
    assert.ok(elapsed >= 30, `elapsed ${elapsed} ms should respect the 40 ms deadline`);
  });
});

test("getOrLoad: wait loop sleeps retry_after_ms and times out at waitTimeoutMs", async () => {
  const mock = createLeaseDaemon({ alwaysWait: true, retryAfterMs: 10 });
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    let loaderCalls = 0;
    const started = Date.now();
    await expectError(
      client.getOrLoad(
        NS,
        { key: "busy" },
        () => {
          loaderCalls += 1;
          return "x";
        },
        { ttlMs: 1000, waitTimeoutMs: 55 },
      ),
      { code: "timeout", status: 0 },
    );
    const elapsed = Date.now() - started;
    assert.equal(loaderCalls, 0);
    assert.equal(mock.state.setCalls, 0);
    assert.ok(mock.state.acquireCalls >= 2, "client should retry acquire after waiting");
    assert.ok(elapsed >= 40, `elapsed ${elapsed} ms should be close to the 55 ms deadline`);
    assert.ok(elapsed < 2000);
  });
});

test("getOrLoad: non-lease set errors release the lease and propagate", async () => {
  const mock = createLeaseDaemon({
    failSetWith: {
      status: 507,
      body: { error: { code: "quota_exceeded", message: "disk quota exceeded" } },
    },
  });
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    await expectError(client.getOrLoad(NS, { key: "quota" }, () => "big", { ttlMs: 5000 }), {
      code: "quota_exceeded",
      status: 507,
      messageIncludes: "disk quota exceeded",
    });
    assert.equal(mock.state.setCalls, 1);
    assert.equal(mock.state.releaseCalls, 1);
    assert.deepEqual(mock.state.releaseBodies[0], { lease_id: "lease-1" });
    assert.equal(mock.state.leases.size, 0);
  });
});

test("getOrLoad: canonical keys, snake_case aliases and local option validation", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const components = { q: "hello", n: [1, 2] };
    const result = await client.getOrLoad(NS, { schema: "prompt.v1", components }, () => ({ text: "hi" }), {
      ttl_ms: 1000,
      lease_ms: 4000,
      wait_timeout_ms: 500,
      allow_stale: true,
      stale_ms: 50,
      content_type: "application/vnd.answer+json",
    });
    assert.equal(result.loaded, true);
    assert.deepEqual(result.entry.json(), { text: "hi" });

    const acquireBody = mock.state.acquireBodies[0];
    assert.equal(acquireBody.namespace, NS);
    assert.equal(acquireBody.schema, "prompt.v1");
    assert.deepEqual(acquireBody.components, components);
    assert.equal("key" in acquireBody, false);
    assert.equal(acquireBody.allow_stale, true);
    assert.equal(acquireBody.lease_ms, 4000);

    const setBody = mock.state.setBodies[0];
    assert.equal(setBody.namespace, NS);
    assert.equal(setBody.schema, "prompt.v1");
    assert.deepEqual(setBody.components, components);
    assert.equal("key" in setBody, false);
    assert.equal(setBody.content_type, "application/vnd.answer+json");
    assert.equal(setBody.ttl_ms, 1000);
    assert.equal(setBody.stale_ms, 50);
    assert.equal(setBody.lease_id, "lease-1");

    const before = server.requests.length;
    await expectError(client.getOrLoad(NS, "k", () => "v"), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", "not a function", { ttlMs: 10 }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", () => "v", { ttlMs: 0 }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", () => "v", { ttlMs: 10, leaseMs: 0 }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", () => "v", { ttlMs: 10, leaseMs: 300_001 }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", () => "v", { ttlMs: 10, waitTimeoutMs: -1 }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, "k", () => "v", { ttlMs: 10, tags: "nope" }), { code: "invalid_input" });
    await expectError(client.getOrLoad(NS, { key: "a", schema: "s", components: 1 }, () => "v", { ttlMs: 10 }), { code: "invalid_input" });
    assert.equal(server.requests.length, before, "invalid getOrLoad options must not reach the daemon");
  });
});

test("getOrLoad: unexpected lease responses map to invalid_response", async () => {
  const mock = createLeaseDaemon();
  await withServer(
    async (req, res) => {
      if (req.url === "/v1/lease/acquire") {
        return sendJson(res, 200, { status: "mystery" });
      }
      return mock.handler(req, res);
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      await expectError(client.getOrLoad(NS, { key: "x" }, () => "v", { ttlMs: 1000 }), {
        code: "invalid_response",
        status: 0,
      });
    },
  );
});

test("getOrLoad: always-409 lease_invalid retries are bounded and preserve lease_invalid before deadline", async () => {
  let leaseSeq = 0;
  await withServer(
    (req, res) => {
      if (req.url === "/v1/lease/acquire") {
        leaseSeq += 1;
        return sendJson(res, 200, {
          status: "acquired",
          lease_id: `lease-${leaseSeq}`,
          expires_at_ms: Date.now() + 30_000,
          generations: { ns: 0, tags: {}, subjects: {} },
        });
      }
      if (req.url === "/v1/set") {
        return sendJson(res, 409, { error: { code: "lease_invalid", message: "always invalid" } });
      }
      return sendJson(res, 200, { released: true });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      let loaderCalls = 0;
      const started = Date.now();
      const err = await expectError(
        client.getOrLoad(
          NS,
          "always-409",
          () => {
            loaderCalls += 1;
            return { attempt: loaderCalls };
          },
          { ttlMs: 5000, waitTimeoutMs: 500 },
        ),
        { code: "lease_invalid", status: 409 },
      );
      const elapsed = Date.now() - started;
      assert.ok(loaderCalls <= 8, `loader must run at most 8 times, ran ${loaderCalls}`);
      assert.ok(loaderCalls >= 2, `expected bounded retries, got ${loaderCalls}`);
      assert.ok(elapsed < 2000, `must finish well within budget bounds, took ${elapsed} ms`);
      assert.ok(err.message.includes("always invalid"));
    },
  );
});

test("getOrLoad: short waitTimeoutMs bounds slow acquire and slow set and never starts loader late", async () => {
  // Slow acquire (1.5 s) with 200 ms budget: must reject timeout quickly without running loader.
  await withServer(
    (req, res) => {
      setTimeout(() => {
        if (!res.writableEnded) {
          sendJson(res, 200, {
            status: "acquired",
            lease_id: "slow-lease",
            expires_at_ms: Date.now() + 30_000,
            generations: {},
          });
        }
      }, 1500);
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      let loaderCalls = 0;
      const started = Date.now();
      await expectError(
        client.getOrLoad(
          NS,
          "slow-acquire",
          () => {
            loaderCalls += 1;
            return "late";
          },
          { ttlMs: 5000, waitTimeoutMs: 200 },
        ),
        { code: "timeout", status: 0 },
      );
      const elapsed = Date.now() - started;
      assert.equal(loaderCalls, 0, "loader must never run after slow acquire passes the deadline");
      assert.ok(elapsed < 1000, `waitTimeoutMs=200 must not block 1.5s on acquire; took ${elapsed} ms`);
      assert.equal(server.requests.filter((r) => r.url === "/v1/set").length, 0);
    },
  );

  // Slow set with short remaining budget: per-request timeout is bounded by remaining budget.
  await withServer(
    (req, res) => {
      if (req.url === "/v1/lease/acquire") {
        return sendJson(res, 200, {
          status: "acquired",
          lease_id: "lease-1",
          expires_at_ms: Date.now() + 30_000,
          generations: {},
        });
      }
      if (req.url === "/v1/set") {
        setTimeout(() => {
          if (!res.writableEnded) {
            sendJson(res, 200, { stored: true, persisted: true, entry: wireMeta() });
          }
        }, 1500);
        return;
      }
      return sendJson(res, 200, { released: true });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      const started = Date.now();
      await expectError(
        client.getOrLoad(NS, "slow-set", () => "value", { ttlMs: 5000, waitTimeoutMs: 200 }),
        { code: "timeout", status: 0 },
      );
      const elapsed = Date.now() - started;
      assert.ok(elapsed < 1000, `set must respect remaining budget of 200ms; took ${elapsed} ms`);
    },
  );
});

test("entry base64 decoding rejects malformed base64 with invalid_response", async () => {
  await withServer(
    (req, res) => {
      const entry = wireEntry("hello");
      entry.value = "aGVsbG8$@@NOTB64";
      sendJson(res, 200, { state: "fresh", entry });
    },
    async (server) => {
      const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
      await expectError(client.get(NS, "bad-b64"), { code: "invalid_response" });
    },
  );
});

test("TypeScript consumer fixture compiles: interface values, withContentType, wire stats, camelCase options", () => {
  const testDir = path.dirname(fileURLToPath(import.meta.url));
  const pkgRoot = path.resolve(testDir, "..");
  const tscBin = path.join(pkgRoot, "node_modules", "typescript", "bin", "tsc");
  const distDts = path.join(pkgRoot, "dist", "index.d.ts");
  assert.ok(fs.existsSync(tscBin), `tsc must exist at ${tscBin}`);
  assert.ok(fs.existsSync(distDts), "dist/index.d.ts must be built (run npm run build)");

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agentcache-ts-types-"));
  try {
    const consumerFile = path.join(tmp, "consumer.ts");
    const tsconfigFile = path.join(tmp, "tsconfig.json");
    const toPosix = (p) => p.split(path.sep).join("/");

    const tsconfig = {
      compilerOptions: {
        target: "ES2023",
        module: "NodeNext",
        moduleResolution: "NodeNext",
        lib: ["ES2023", "DOM"],
        types: [],
        strict: true,
        erasableSyntaxOnly: true,
        verbatimModuleSyntax: true,
        isolatedModules: true,
        skipLibCheck: false,
        noEmit: true,
        baseUrl: ".",
        paths: {
          "@agentcache/client": [toPosix(distDts)],
        },
      },
      files: ["consumer.ts"],
    };
    fs.writeFileSync(path.join(tmp, "package.json"), JSON.stringify({ type: "module" }));
    fs.writeFileSync(tsconfigFile, JSON.stringify(tsconfig, null, 2));

    fs.writeFileSync(
      consumerFile,
      [
        'import { CacheClient, withContentType, TEXT_CONTENT_TYPE } from "@agentcache/client";',
        'import type {',
        '  CacheClientOptions, GetOptions, SetOptions, SetOptionsFields,',
        '  GetOrLoadOptions, GetOrLoadOptionsFields, ProvenanceInput, DeleteOptions,',
        '  CoreStats, DiskStats, ServerStats, StatsResult, ContentTypedValue, Loader,',
        '} from "@agentcache/client";',
        "",
        "interface Answer { ok: boolean; answer: number }",
        "",
        "export async function useClient(cache: CacheClient): Promise<void> {",
        "  const answer: Answer = { ok: true, answer: 42 };",
        '  await cache.set("ns", "k", answer, { ttlMs: 1000 });',
        '  await cache.getOrLoad("ns", "k", async () => answer, { ttlMs: 1000 });',
        "  const loader: Loader = async (): Promise<Answer> => answer;",
        '  await cache.getOrLoad("ns", "k2", loader, { ttlMs: 1000 });',
        '  const w: ContentTypedValue<string> = withContentType("a,b", "text/csv");',
        '  await cache.set("ns", "csv", w, { ttlMs: 1000, contentType: TEXT_CONTENT_TYPE });',
        "  const ct: string = TEXT_CONTENT_TYPE;",
        "",
        "  const stats: StatsResult = await cache.stats();",
        "  const c: CoreStats = stats.core;",
        "  const d: DiskStats = stats.disk;",
        "  const s: ServerStats = stats.server;",
        "  const enc: boolean = d.encryption_enabled;",
        "  const l1: number = c.l1_hits;",
        "  const reqs: number = s.requests;",
        "",
        "  // @ts-expect-error snake_case ttl_ms is rejected alongside camelCase ttlMs",
        '  await cache.set("ns", "k", "v", { ttlMs: 100, ttl_ms: 200 });',
        "  // @ts-expect-error snake_case ttl_ms alone does not satisfy SetOptions",
        '  await cache.set("ns", "k", "v", { ttl_ms: 200 });',
        "  // @ts-expect-error base_url is not in public CacheClientOptions",
        '  const badBase: CacheClientOptions = { baseUrl: "http://127.0.0.1:1", base_url: "http://127.0.0.1:2" };',
        "  // @ts-expect-error timeout_ms is not in public CacheClientOptions",
        '  const badTimeout: CacheClientOptions = { timeout_ms: 100 };',
        "  // @ts-expect-error allow_stale is not in public GetOptions",
        '  const badGet: GetOptions = { allow_stale: true };',
        "  // @ts-expect-error expected_version is not in public DeleteOptions",
        '  const badDel: DeleteOptions = { expected_version: "v" };',
        "  // @ts-expect-error retrieved_at_ms is not in public ProvenanceInput",
        '  const badProv: ProvenanceInput = { retrieved_at_ms: 1 };',
        "  // @ts-expect-error stale_ms is not in public SetOptionsFields",
        '  const badSetFields: SetOptionsFields = { stale_ms: 1 };',
        "  // @ts-expect-error lease_ms is not in public GetOrLoadOptionsFields",
        '  const badGoLFields: GetOrLoadOptionsFields = { lease_ms: 10 };',
        "  // @ts-expect-error wait_timeout_ms is not in public GetOrLoadOptions",
        '  const badGoL: GetOrLoadOptions = { ttlMs: 10, wait_timeout_ms: 10 };',
        "  const goodSet: SetOptions = { ttlMs: 10 };",
        "  // @ts-expect-error bogus core stats field hits does not exist",
        "  const badHits = stats.core.hits;",
        "  void [ct, enc, l1, reqs, badBase, badTimeout, badGet, badDel, badProv, badSetFields, badGoLFields, badGoL, goodSet, badHits];",
        "}",
        "",
      ].join("\n"),
    );

    const runTsc = () =>
      spawnSync(process.execPath, [tscBin, "-p", tsconfigFile], { encoding: "utf8", cwd: tmp });

    const okRun = runTsc();
    assert.equal(
      okRun.status,
      0,
      `expected consumer fixture to compile cleanly:\n${okRun.stdout}\n${okRun.stderr}`,
    );

    // Prove excess-property checking genuinely rejects { ttlMs, ttl_ms } without @ts-expect-error.
    fs.writeFileSync(
      consumerFile,
      [
        'import { CacheClient } from "@agentcache/client";',
        "export async function bad(cache: CacheClient) {",
        '  await cache.set("ns", "k", "v", { ttlMs: 100, ttl_ms: 200 });',
        "}",
      ].join("\n"),
    );
    const failRun = runTsc();
    assert.notEqual(failRun.status, 0, "tsc must reject { ttlMs, ttl_ms } without @ts-expect-error");
    assert.match(failRun.stdout + failRun.stderr, /ttl_ms/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("MIME tuple matching is exact (no trim/newline overmatch) and raw key byte bound is local", async () => {
  const mock = createLeaseDaemon();
  await withServer(mock.handler, async (server) => {
    const client = new CacheClient({ baseUrl: server.url, token: TOKEN });
    const run = (key, loader, options = {}) =>
      client.getOrLoad(NS, { key }, loader, { ttlMs: 5000, ...options });

    const leadSpace = await run("lead", () => ["v", " text/plain"]);
    assert.equal(leadSpace.entry.contentType, "application/json");
    assert.deepEqual(leadSpace.entry.json(), ["v", " text/plain"]);

    const trailingNl = await run("nl", () => ["v", "text/plain\n"]);
    assert.equal(trailingNl.entry.contentType, "application/json");
    assert.deepEqual(trailingNl.entry.json(), ["v", "text/plain\n"]);

    const tcharPct = await run("pct", () => ["v", "text/x%y"]);
    assert.equal(tcharPct.entry.contentType, "text/x%y");
    assert.equal(tcharPct.entry.text(), "v");

    const override = await run("override", () => ["body", "text/plain"], { contentType: "application/custom" });
    assert.equal(override.entry.contentType, "application/custom");

    const requestsBefore = server.requests.length;
    await assert.rejects(
      client.get("ns", "é".repeat(600)),
      (err) => err instanceof AgentCacheError && err.code === "invalid_input" && err.status === 0,
    );
    assert.equal(server.requests.length, requestsBefore, "oversized key must fail locally without a request");
  });
});
