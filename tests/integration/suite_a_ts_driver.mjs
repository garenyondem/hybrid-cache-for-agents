#!/usr/bin/env node
// TypeScript client driver for AgentCache integration suite A.
// Reads a JSON payload from AGENTCACHE_TS_ARGS, imports the TypeScript client
// from clients/ts, runs one scenario against the live daemon and prints one
// marker-prefixed JSON line. Never prints the bearer token or cached values.

import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import util from "node:util";
import { pathToFileURL } from "node:url";

const MARKER = "__SUITE_A_TS_RESULT__";
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: false });
const sleepArray = new Int32Array(new SharedArrayBuffer(4));

class HarnessError extends Error {}

let SECRETS = [];

function redact(value) {
  let out = String(value ?? "");
  for (const secret of SECRETS) {
    if (secret) out = out.split(String(secret)).join("[REDACTED]");
  }
  out = out.replace(/(bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1[REDACTED]");
  return out;
}

function sleepSync(ms) {
  if (ms > 0) Atomics.wait(sleepArray, 0, 0, ms);
}

function nowMs() {
  return Date.now();
}

function monoMs() {
  return Number(process.hrtime.bigint() / 1000000n);
}

function randSuffix() {
  return crypto.randomUUID().replace(/-/g, "").slice(0, 12);
}

function writeResult(obj) {
  fs.writeSync(1, "\n" + MARKER + JSON.stringify(obj) + "\n");
}

// ---------------------------------------------------------------------------
// Module loading and client construction
// ---------------------------------------------------------------------------

function candidateEntries(repo) {
  const tsDir = path.join(repo, "clients", "ts");
  const rels = [];
  const pkgPath = path.join(tsDir, "package.json");
  if (fs.existsSync(pkgPath)) {
    try {
      const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
      const collect = (value) => {
        if (typeof value === "string") {
          if (!value.endsWith(".d.ts")) rels.push(value);
        } else if (Array.isArray(value)) {
          value.forEach(collect);
        } else if (value && typeof value === "object") {
          for (const key of ["import", "default", "node", "module", "browser"]) {
            if (key in value) collect(value[key]);
          }
        }
      };
      if (pkg.exports !== undefined && pkg.exports !== null) {
        if (typeof pkg.exports === "object" && !Array.isArray(pkg.exports) && "." in pkg.exports) {
          collect(pkg.exports["."]);
        } else {
          collect(pkg.exports);
        }
      }
      collect(pkg.module);
      collect(pkg.main);
    } catch {
      // package.json is optional for the driver; fall back to default entries
    }
  }
  rels.push("dist/index.js", "dist/index.mjs", "src/index.ts", "src/index.mjs");
  const out = [];
  const seen = new Set();
  for (const rel of rels) {
    const abs = path.resolve(tsDir, rel);
    if (seen.has(abs)) continue;
    seen.add(abs);
    try {
      if (fs.existsSync(abs) && fs.statSync(abs).isFile()) out.push(abs);
    } catch {
      // ignore unreadable candidates
    }
  }
  return out;
}

async function loadClientModule(repo, entryOverride) {
  const tsDir = path.join(repo, "clients", "ts");
  let candidates;
  if (entryOverride) {
    const abs = path.resolve(repo, entryOverride);
    if (!fs.existsSync(abs)) throw new HarnessError(`TypeScript client entry override not found: ${abs}`);
    candidates = [abs];
  } else {
    candidates = candidateEntries(repo);
  }
  if (candidates.length === 0) {
    throw new HarnessError(
      `TypeScript client layout mismatch: no entry file found under ${tsDir} ` +
        "(expected clients/ts/dist/index.js or clients/ts/src/index.ts per spec section 6). " +
        "Build the client (for example: npm --prefix clients/ts run build) or expose the package entry."
    );
  }
  const abs = candidates[0];
  try {
    return await import(pathToFileURL(abs).href);
  } catch (err) {
    throw new HarnessError(
      `Failed to import TypeScript client entry ${path.relative(repo, abs)}: ${redact(err?.message ?? err)}. ` +
        "If the file contains TypeScript syntax that this Node version cannot strip, build clients/ts to dist/index.js."
    );
  }
}

function pickCacheClient(mod) {
  const candidates = [
    mod.CacheClient,
    mod.default?.CacheClient,
    typeof mod.default === "function" ? mod.default : null,
    mod.default?.default?.CacheClient,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === "function") return candidate;
  }
  throw new HarnessError(
    "clients/ts module does not export a CacheClient class (spec section 6). Exports: " + Object.keys(mod).join(", ")
  );
}

function factoryStyles(CacheClient) {
  return [
    {
      name: "options(baseUrl,token,home)",
      make: (url, token, home) => new CacheClient({ baseUrl: url, token, home }),
    },
    {
      name: "options(base_url,token,home)",
      make: (url, token, home) => new CacheClient({ base_url: url, token, home }),
    },
    {
      name: "positional(url,token,home)",
      make: (url, token, home) => new CacheClient(url, token, home),
    },
  ];
}

async function detectFactory(CacheClient, args) {
  const dummyHome = path.join(args.home, "no-such-home-" + randSuffix());
  const errors = [];
  for (const style of factoryStyles(CacheClient)) {
    let client = null;
    try {
      client = style.make(args.url, args.token, dummyHome);
      const stats = await client.stats();
      if (stats && typeof stats === "object" && (stats.disk !== undefined || stats.core !== undefined || stats.server !== undefined)) {
        return { style, client, dummyHome };
      }
      errors.push(`${style.name}: stats() returned an unexpected shape`);
    } catch (err) {
      errors.push(`${style.name}: ${redact(err?.message ?? err)}`);
    }
    try {
      const closed = client?.close?.();
      if (closed && typeof closed.catch === "function") await closed.catch(() => {});
    } catch {
      // ignore close failures during probing
    }
  }
  throw new HarnessError(
    "CacheClient constructor/options were not accepted in any spec-consistent shape (tried " +
      factoryStyles(CacheClient).map((s) => s.name).join(", ") +
      "). Errors: " +
      errors.join(" | ")
  );
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

async function apiPost(args, pathname, body, token = args.token) {
  const url = String(args.url).replace(/\/+$/, "") + pathname;
  const headers = { "Content-Type": "application/json", Accept: "application/json" };
  if (token !== null && token !== undefined) headers.Authorization = "Bearer " + token;
  const res = await fetch(url, { method: "POST", headers, body: JSON.stringify(body) });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {
    json = null;
  }
  return { status: res.status, json, text };
}

function describeApi(resp) {
  if (!resp) return "no response";
  if (resp.json && resp.json.error) {
    return `HTTP ${resp.status} error=${resp.json.error.code}: ${redact(resp.json.error.message)}`;
  }
  return `HTTP ${resp.status} body=${redact(String(resp.text ?? "").slice(0, 300))}`;
}

// ---------------------------------------------------------------------------
// Value / entry normalization
// ---------------------------------------------------------------------------

function toU8(value) {
  if (value == null) return null;
  if (value instanceof Uint8Array) return value;
  if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  return null;
}

function b64ToU8(text) {
  return new Uint8Array(Buffer.from(String(text), "base64"));
}

function u8ToB64(u8) {
  return Buffer.from(u8).toString("base64");
}

function u8Equal(a, b) {
  return !!(a && b && a.length === b.length && Buffer.compare(Buffer.from(a), Buffer.from(b)) === 0);
}

function fieldOf(obj, names) {
  if (obj == null) return undefined;
  for (const name of names) {
    let value;
    try {
      value = obj[name];
    } catch {
      continue;
    }
    if (value === undefined) continue;
    if (typeof value === "function") {
      try {
        return value.call(obj);
      } catch {
        continue;
      }
    }
    return value;
  }
  return undefined;
}

function decodeMaybeBase64(text) {
  if (text.length > 0 && text.length % 4 === 0 && /^[A-Za-z0-9+/]+={0,2}$/.test(text)) {
    const buf = Buffer.from(text, "base64");
    if (buf.toString("base64") === text) return new Uint8Array(buf);
  }
  return encoder.encode(text);
}

function extractEntryBytes(entry) {
  if (entry == null) return null;
  const direct = toU8(entry);
  if (direct) return direct;
  if (typeof entry === "object") {
    let value = fieldOf(entry, ["bytes"]);
    let u8 = toU8(value);
    if (u8) return u8;
    if (typeof value === "string") return decodeMaybeBase64(value);
    value = fieldOf(entry, ["value"]);
    u8 = toU8(value);
    if (u8) return u8;
    if (typeof value === "string") return decodeMaybeBase64(value);
  }
  return null;
}

function normalizeEntry(entry) {
  if (entry == null) return null;
  const bytes = extractEntryBytes(entry);
  const textValue = fieldOf(entry, ["text"]);
  const out = {
    content_type: fieldOf(entry, ["content_type", "contentType"]) ?? null,
    size_bytes: fieldOf(entry, ["size_bytes", "sizeBytes"]) ?? null,
    created_at_ms: fieldOf(entry, ["created_at_ms", "createdAtMs"]) ?? null,
    fresh_until_ms: fieldOf(entry, ["fresh_until_ms", "freshUntilMs"]) ?? null,
    stale_until_ms: fieldOf(entry, ["stale_until_ms", "staleUntilMs"]) ?? null,
    version: fieldOf(entry, ["version"]) ?? null,
    checksum: fieldOf(entry, ["checksum"]) ?? null,
    tags: fieldOf(entry, ["tags"]) ?? null,
    subjects: fieldOf(entry, ["subjects"]) ?? null,
    persisted: fieldOf(entry, ["persisted"]) ?? null,
    bytes_b64: bytes ? u8ToB64(bytes) : null,
  };
  if (typeof textValue === "string") {
    out.text = textValue;
  } else if (bytes) {
    try {
      out.text = decoder.decode(bytes);
    } catch {
      // leave text unset for undecodable bytes
    }
  }
  return out;
}

function normalizeGet(result) {
  if (result == null) return { state: null, entry: null };
  const state = fieldOf(result, ["state", "status"]) ?? null;
  const entry = fieldOf(result, ["entry"]) ?? null;
  return { state, entry: entry ? normalizeEntry(entry) : null };
}

function normalizeSet(result) {
  if (result == null) return { present: false, stored: null, persisted: null, entry: null };
  if (typeof result === "boolean") return { present: true, stored: result, persisted: null, entry: null };
  const entry = result.entry ?? null;
  const stored = result.stored ?? null;
  const persisted = result.persisted ?? (entry ? entry.persisted ?? null : null);
  return { present: true, stored, persisted, entry: entry ? normalizeEntry(entry) : null };
}

function normalizeDelete(result) {
  if (typeof result === "boolean") return { deleted: result };
  if (result && typeof result === "object") return { deleted: result.deleted ?? null };
  return { deleted: null };
}

function getEntryJson(entry) {
  if (entry == null) return { ok: false, error: "entry is null" };
  try {
    const direct = fieldOf(entry, ["json"]);
    if (direct !== undefined) return { ok: true, value: direct };
  } catch (err) {
    return { ok: false, error: String(err?.message ?? err) };
  }
  try {
    const bytes = extractEntryBytes(entry);
    if (!bytes) return { ok: false, error: "cannot extract entry bytes" };
    return { ok: true, value: JSON.parse(decoder.decode(bytes)) };
  } catch (err) {
    return { ok: false, error: String(err?.message ?? err) };
  }
}

function normalizeStats(stats) {
  if (stats == null) return null;
  if (typeof stats !== "object") return { value: stats };
  const out = {};
  for (const key of Object.keys(stats)) {
    try {
      out[key] = stats[key];
    } catch {
      // skip unreadable fields
    }
  }
  const known = [
    "engine", "sqlite_version", "entries", "bytes", "blob_files", "blob_bytes", "reads", "writes",
    "deletes", "evictions", "corruptions", "quarantined", "encryption_enabled", "leases_acquired",
    "lease_waits", "lease_releases", "unauthorized", "load_attempts", "load_coalesced", "tags_invalidated",
  ];
  for (const part of ["core", "disk", "server"]) {
    const sub = stats[part];
    if (sub && typeof sub === "object") {
      const copy = {};
      for (const key of Object.keys(sub)) {
        try {
          copy[key] = sub[key];
        } catch {
          // skip
        }
      }
      for (const key of known) {
        if (copy[key] === undefined) {
          try {
            const value = sub[key];
            if (value !== undefined) copy[key] = value;
          } catch {
            // skip
          }
        }
      }
      out[part] = copy;
    }
  }
  return out;
}

function safePlain(value) {
  try {
    const text = JSON.stringify(value);
    return text === undefined ? { type: typeof value } : JSON.parse(text);
  } catch {
    return { type: typeof value };
  }
}

function errorInfo(err, AgentCacheError) {
  return {
    caught: true,
    name: err?.constructor?.name ?? typeof err,
    message: err?.message !== undefined ? redact(String(err.message)) : null,
    code: err?.code ?? null,
    status: err?.status ?? null,
    is_agentcache_error: AgentCacheError ? err instanceof AgentCacheError : null,
    has_code: err?.code !== undefined,
    has_status: err?.status !== undefined,
    has_message: err?.message !== undefined,
  };
}

// ---------------------------------------------------------------------------
// Calling-convention adapters (derived from the method names/semantics in spec 6)
// ---------------------------------------------------------------------------

function expandOpts(opts = {}) {
  const out = {};
  const put = (camel, snake, value) => {
    if (value === undefined) return;
    out[camel] = value;
    if (snake) out[snake] = value;
  };
  put("ttlMs", "ttl_ms", opts.ttlMs);
  put("staleMs", "stale_ms", opts.staleMs);
  put("allowStale", "allow_stale", opts.allowStale);
  put("leaseMs", "lease_ms", opts.leaseMs);
  put("waitTimeoutMs", "wait_timeout_ms", opts.waitTimeoutMs);
  put("contentType", "content_type", opts.contentType);
  for (const key of ["tags", "subjects", "provenance", "persistence", "expectedVersion", "expected_version", "leaseId", "lease_id"]) {
    if (opts[key] !== undefined) out[key] = opts[key];
  }
  return out;
}

function allowOpts(allowStale) {
  const out = {};
  if (allowStale !== undefined) {
    out.allowStale = allowStale;
    out.allow_stale = allowStale;
  }
  return out;
}

const GET_CONVENTIONS = {
  "raw-args": (client, ns, keySpec, opts) => client.get(ns, keySpec.key, opts),
  "raw-bag": (client, ns, keySpec, opts) => client.get(ns, { ...keySpec, ...opts }),
  "raw-bag2": (client, ns, keySpec, opts) => client.get(ns, keySpec, opts),
  "canon-args": (client, ns, keySpec, opts) => client.get(ns, null, { ...keySpec, ...opts }),
  "canon-spec": (client, ns, keySpec, opts) => client.get(ns, keySpec, opts),
  "canon-bag": (client, ns, keySpec, opts) => client.get(ns, { ...keySpec, ...opts }),
};

const SET_CONVENTIONS = {
  "raw-args": (client, ns, keySpec, value, opts) => client.set(ns, keySpec.key, value, opts),
  "raw-bag": (client, ns, keySpec, value, opts) => client.set(ns, { ...keySpec, value, ...opts }),
  "raw-keyOpts": (client, ns, keySpec, value, opts) => client.set(ns, keySpec.key, { value, ...opts }),
  "raw-bagArgs": (client, ns, keySpec, value, opts) => client.set(ns, keySpec, value, opts),
  "canon-args": (client, ns, keySpec, value, opts) => client.set(ns, null, value, { ...keySpec, ...opts }),
  "canon-spec": (client, ns, keySpec, value, opts) => client.set(ns, keySpec, value, opts),
  "canon-bag": (client, ns, keySpec, value, opts) => client.set(ns, { ...keySpec, value, ...opts }),
  "canon-keyOpts": (client, ns, keySpec, value, opts) => client.set(ns, null, { ...keySpec, value, ...opts }),
};

async function callGet(client, convention, spec) {
  const fn = GET_CONVENTIONS[convention];
  if (!fn) throw new HarnessError("unknown get calling convention: " + convention);
  const { ns, key, schema, components, allowStale } = spec;
  const opts = allowOpts(allowStale);
  const keySpec = convention.startsWith("canon-") ? { schema, components } : { key };
  return await fn(client, ns, keySpec, opts);
}

async function callSet(client, convention, spec) {
  const fn = SET_CONVENTIONS[convention];
  if (!fn) throw new HarnessError("unknown set calling convention: " + convention);
  const { ns, key, schema, components, value, opts } = spec;
  const keySpec = convention.startsWith("canon-") ? { schema, components } : { key };
  return await fn(client, ns, keySpec, value, expandOpts(opts || {}));
}

async function callGoLFamily(client, family, spec) {
  const { ns, key, loader, opts } = spec;
  const expanded = expandOpts(opts || {});
  if (family === "args") return await client.getOrLoad(ns, key, loader, expanded);
  if (family === "ttlArg") {
    const rest = expandOpts({ ...(opts || {}), ttlMs: undefined });
    return await client.getOrLoad(ns, key, loader, opts.ttlMs, rest);
  }
  if (family === "bag") return await client.getOrLoad(ns, { key, loader, ...expanded });
  throw new HarnessError("unknown getOrLoad calling convention: " + family);
}

function probeNs(base) {
  const suffix = ".p" + randSuffix();
  const trimmed = base.length + suffix.length > 128 ? base.slice(0, 127 - suffix.length) : base;
  return trimmed + suffix;
}

async function detectGetConvention(client, args, baseNs, mode) {
  const ns = probeNs(baseNs);
  const expected = new Uint8Array([0, 1, 2, 250, 255, 65, 66, 67]);
  const httpKey = mode === "canon" ? { schema: "probe_schema", components: { b: 2, a: [1, 2] } } : { key: "probe-get" };
  const setResp = await apiPost(args, "/v1/set", {
    namespace: ns,
    key: httpKey,
    value: u8ToB64(expected),
    ttl_ms: 60000,
  });
  if (setResp.status !== 200) throw new HarnessError("probe /v1/set failed: " + describeApi(setResp));
  const conventions = mode === "canon" ? ["canon-args", "canon-spec", "canon-bag"] : ["raw-args", "raw-bag", "raw-bag2"];
  const errors = [];
  for (const convention of conventions) {
    try {
      const spec = mode === "canon"
        ? { ns, schema: httpKey.schema, components: httpKey.components, allowStale: false }
        : { ns, key: httpKey.key, allowStale: false };
      const res = await callGet(client, convention, spec);
      const norm = normalizeGet(res);
      const bytes = norm.entry?.bytes_b64 ? b64ToU8(norm.entry.bytes_b64) : null;
      if (norm.state === "fresh" && u8Equal(bytes, expected)) return convention;
      errors.push(`${convention}: state=${norm.state} bytes=${norm.entry?.bytes_b64 ?? "null"}`);
    } catch (err) {
      errors.push(`${convention}: ${redact(err?.message ?? err)}`);
    }
  }
  throw new HarnessError(
    `CacheClient.get() did not work with any spec-consistent calling convention for ${mode} keys: ` + errors.join(" | ")
  );
}

async function detectSetConvention(client, args, baseNs, mode) {
  const ns = probeNs(baseNs);
  const expected = new Uint8Array([9, 0, 255, 1, 2, 3, 4, 128, 127]);
  const conventions = mode === "canon"
    ? ["canon-args", "canon-spec", "canon-bag", "canon-keyOpts"]
    : ["raw-args", "raw-bag", "raw-keyOpts", "raw-bagArgs"];
  const errors = [];
  let index = 0;
  for (const convention of conventions) {
    index += 1;
    const httpKey = mode === "canon"
      ? { schema: "probe_schema_" + index, components: { n: index, list: [1, 2] } }
      : { key: "probe-set-" + convention };
    const spec = mode === "canon"
      ? { ns, schema: httpKey.schema, components: httpKey.components, value: expected, opts: { ttlMs: 60000 } }
      : { ns, key: httpKey.key, value: expected, opts: { ttlMs: 60000 } };
    try {
      await callSet(client, convention, spec);
      const check = await apiPost(args, "/v1/get", { namespace: ns, key: httpKey });
      const entry = check.status === 200 ? check.json?.entry : null;
      const got = entry ? Buffer.from(entry.value, "base64") : null;
      if (check.status === 200 && check.json?.state === "fresh" && got && Buffer.from(expected).equals(got)) return convention;
      errors.push(`${convention}: HTTP check failed (${describeApi(check)})`);
    } catch (err) {
      errors.push(`${convention}: ${redact(err?.message ?? err)}`);
    }
  }
  throw new HarnessError(
    `CacheClient.set() did not work with any spec-consistent calling convention for ${mode} keys: ` + errors.join(" | ")
  );
}

async function detectGoLFamily(client, args, baseNs) {
  const ns = probeNs(baseNs);
  const expected = new Uint8Array([5, 6, 7, 0, 255]);
  const errors = [];
  for (const family of ["args", "ttlArg", "bag"]) {
    const key = "probe-gol-" + family;
    let calls = 0;
    const loader = () => {
      calls += 1;
      return expected;
    };
    try {
      const res = await callGoLFamily(client, family, { ns, key, loader, opts: { ttlMs: 60000 } });
      const norm = normalizeGet(res);
      const bytes = norm.entry?.bytes_b64 ? b64ToU8(norm.entry.bytes_b64) : null;
      const check = await apiPost(args, "/v1/get", { namespace: ns, key: { key } });
      const stored = check.json?.entry ? Buffer.from(check.json.entry.value, "base64") : null;
      if (
        calls === 1 &&
        norm.state === "fresh" &&
        u8Equal(bytes, expected) &&
        check.status === 200 &&
        stored &&
        Buffer.from(expected).equals(stored)
      ) {
        return family;
      }
      errors.push(`${family}: calls=${calls} state=${norm.state} http=${check.status}`);
    } catch (err) {
      errors.push(`${family}: ${redact(err?.message ?? err)}`);
    }
  }
  throw new HarnessError(
    "CacheClient.getOrLoad() did not work with any spec-consistent calling convention: " + errors.join(" | ")
  );
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

async function scenarioRoundtrip(ctx) {
  const { client, args } = ctx;
  const getFam = await ctx.ensureGetRaw();
  const setFam = await ctx.ensureSetRaw();
  const ns = args.ns;
  const out = {};

  const bytesValue = b64ToU8(args.bytesB64);
  out.set_bytes = normalizeSet(await callSet(client, setFam, { ns, key: args.bytesKey, value: bytesValue, opts: { ttlMs: 60000 } }));
  out.get_bytes = normalizeGet(await callGet(client, getFam, { ns, key: args.bytesKey, allowStale: false }));

  out.set_text = normalizeSet(await callSet(client, setFam, { ns, key: args.textKey, value: args.textValue, opts: { ttlMs: 60000 } }));
  out.get_text = normalizeGet(await callGet(client, getFam, { ns, key: args.textKey, allowStale: false }));

  out.set_json = normalizeSet(await callSet(client, setFam, { ns, key: args.jsonKey, value: args.jsonValue, opts: { ttlMs: 60000 } }));
  const rawJson = await callGet(client, getFam, { ns, key: args.jsonKey, allowStale: false });
  out.get_json = normalizeGet(rawJson);
  const jsonResult = getEntryJson(rawJson?.entry ?? null);
  out.json_ok = !!(jsonResult.ok && util.isDeepStrictEqual(jsonResult.value, args.jsonValue));
  if (!jsonResult.ok) out.json_error = redact(jsonResult.error);
  return out;
}

async function scenarioGetOrLoad(ctx) {
  const { client, args } = ctx;
  const golFam = await ctx.ensureGoL();
  const kind = args.loaderKind;
  let expected = null;
  let makeBase;
  if (kind === "bytes") {
    expected = b64ToU8(args.valueB64);
    makeBase = () => b64ToU8(args.valueB64);
  } else if (kind === "text") {
    expected = encoder.encode(args.textValue);
    makeBase = () => args.textValue;
  } else if (kind === "json") {
    expected = encoder.encode(JSON.stringify(args.jsonValue));
    makeBase = () => args.jsonValue;
  } else if (kind === "tuple") {
    expected = encoder.encode(args.tupleText);
    makeBase = () => [args.tupleText, "text/markdown"];
  } else {
    throw new HarnessError("unknown loaderKind: " + kind);
  }
  let calls1 = 0;
  const loader1 = () => {
    calls1 += 1;
    return makeBase();
  };
  const opts = { ttlMs: 60000, leaseMs: 8000, waitTimeoutMs: 25000 };
  const first = await callGoLFamily(client, golFam, { ns: args.ns, key: args.key, loader: loader1, opts });
  let calls2 = 0;
  const loader2 = () => {
    calls2 += 1;
    if (kind === "json") return { unexpected: true };
    if (kind === "text") return "unexpected";
    return b64ToU8(args.valueB64);
  };
  const second = await callGoLFamily(client, golFam, { ns: args.ns, key: args.key, loader: loader2, opts });
  const out = {
    first: normalizeGet(first),
    second: normalizeGet(second),
    loader_calls_first: calls1,
    loader_calls_second: calls2,
    expected_b64: u8ToB64(expected),
  };
  if (kind === "json") {
    const jsonResult = getEntryJson(first?.entry ?? null);
    out.json_ok = !!(jsonResult.ok && util.isDeepStrictEqual(jsonResult.value, args.jsonValue));
    if (!jsonResult.ok) out.json_error = redact(jsonResult.error);
  }
  return out;
}

async function scenarioCoalesce(ctx) {
  const { client, args } = ctx;
  const golFam = await ctx.ensureGoL();
  const target = Number(args.startAtMs || 0);
  while (nowMs() < target - 2) sleepSync(Math.min(20, target - nowMs()));
  const value = b64ToU8(args.valueB64);
  const sleepMs = Number(args.sleepMs || 1200);
  let calls = 0;
  const loader = () => {
    calls += 1;
    const name = `run-${process.pid}-${Date.now()}-${crypto.randomUUID().slice(0, 8)}.txt`;
    fs.writeFileSync(path.join(args.markerDir, name), "ran", { flag: "wx" });
    sleepSync(sleepMs);
    return value;
  };
  const res = await callGoLFamily(client, golFam, {
    ns: args.ns,
    key: args.key,
    loader,
    opts: { ttlMs: 60000, leaseMs: 8000, waitTimeoutMs: 30000 },
  });
  return { result: normalizeGet(res), loader_calls: calls };
}

async function scenarioLoaderError(ctx) {
  const { client, args } = ctx;
  const golFam = await ctx.ensureGoL();
  let firstError;
  const badLoader = () => {
    throw new Error("suite-a-ts-loader-boom");
  };
  const opts = { ttlMs: 60000, leaseMs: args.leaseMs, waitTimeoutMs: args.waitTimeoutMs };
  try {
    const res = await callGoLFamily(client, golFam, { ns: args.ns, key: args.key, loader: badLoader, opts });
    firstError = { threw: false, returned: normalizeGet(res) };
  } catch (err) {
    firstError = { threw: true, message: redact(err?.message ?? err), name: err?.constructor?.name ?? typeof err };
  }
  let calls2 = 0;
  const goodLoader = () => {
    calls2 += 1;
    return b64ToU8(args.valueB64);
  };
  const t0 = monoMs();
  const second = await callGoLFamily(client, golFam, { ns: args.ns, key: args.key, loader: goodLoader, opts });
  const elapsed = monoMs() - t0;
  return {
    first_error: firstError,
    second: normalizeGet(second),
    second_ms: elapsed,
    loader_calls_second: calls2,
  };
}

async function scenarioStale(ctx) {
  const { client, args } = ctx;
  const getFam = await ctx.ensureGetRaw();
  const setFam = await ctx.ensureSetRaw();
  const { ns, key } = args;
  const value = b64ToU8(args.valueB64);
  const setRes = normalizeSet(
    await callSet(client, setFam, { ns, key, value, opts: { ttlMs: 400, staleMs: 6000 } })
  );
  let freshUntil = setRes.entry?.fresh_until_ms ?? null;
  if (!freshUntil) {
    const httpGet = await apiPost(args, "/v1/get", { namespace: ns, key: { key } });
    freshUntil = httpGet.json?.entry?.fresh_until_ms ?? nowMs() + 450;
  }
  const waitFor = Number(freshUntil) + 140 - nowMs();
  if (waitFor > 0) sleepSync(waitFor);
  const getDefault = normalizeGet(await callGet(client, getFam, { ns, key }));
  const getFalse = normalizeGet(await callGet(client, getFam, { ns, key, allowStale: false }));
  const getTrue = normalizeGet(await callGet(client, getFam, { ns, key, allowStale: true }));
  return {
    set: setRes,
    get_default: getDefault,
    get_false: getFalse,
    get_true: getTrue,
    fresh_until: freshUntil,
    checked_at: nowMs(),
  };
}

async function scenarioErrors(ctx) {
  const { client, args } = ctx;
  const getFam = await ctx.ensureGetRaw();
  const out = { error_class_exported: typeof ctx.AgentCacheError === "function" };
  try {
    const res = await callGet(client, getFam, { ns: args.badNamespace, key: "k", allowStale: false });
    out.invalid_input = { caught: false, returned: normalizeGet(res) };
  } catch (err) {
    out.invalid_input = errorInfo(err, ctx.AgentCacheError);
  }
  let wrongClient = null;
  try {
    wrongClient = ctx.style.make(args.url, "0".repeat(64), ctx.dummyHome);
    const res = await callGet(wrongClient, getFam, { ns: args.ns, key: "k", allowStale: false });
    out.unauthorized = { caught: false, returned: normalizeGet(res) };
  } catch (err) {
    out.unauthorized = errorInfo(err, ctx.AgentCacheError);
  } finally {
    try {
      const closed = wrongClient?.close?.();
      if (closed && typeof closed.catch === "function") await closed.catch(() => {});
    } catch {
      // ignore
    }
  }
  return out;
}

async function scenarioStats(ctx) {
  const { client, args } = ctx;
  const stats = await client.stats();
  const out = {
    stats: normalizeStats(stats),
    stats_keys: stats && typeof stats === "object" ? Object.keys(stats) : [],
  };
  let discoveryClient = null;
  try {
    discoveryClient = ctx.style.name.startsWith("positional")
      ? new ctx.CacheClient(undefined, undefined, args.home)
      : new ctx.CacheClient({ home: args.home });
    const discovered = await discoveryClient.stats();
    out.discovery = { ok: true, engine: fieldOf(discovered, ["disk"])?.engine ?? null };
  } catch (err) {
    out.discovery = { ok: false, error: redact(err?.message ?? err) };
  } finally {
    try {
      const closed = discoveryClient?.close?.();
      if (closed && typeof closed.catch === "function") await closed.catch(() => {});
    } catch {
      // ignore
    }
  }
  return out;
}

async function scenarioDeleteInvalidate(ctx) {
  const { client, args } = ctx;
  const ns = args.ns;
  const delKey = args.deleteKey;
  const probeSet = await apiPost(args, "/v1/set", {
    namespace: ns,
    key: { key: delKey },
    value: args.valueB64,
    ttl_ms: 60000,
  });
  if (probeSet.status !== 200) throw new HarnessError("probe set for delete failed: " + describeApi(probeSet));
  const attempts = [
    () => client.delete(ns, delKey),
    () => client.delete(ns, { key: delKey }),
    () => client.delete(ns, delKey, {}),
    () => client.delete(ns, { key: delKey }, {}),
  ];
  const delErrors = [];
  let delNorm = null;
  let deleted = false;
  for (const attempt of attempts) {
    try {
      const res = await attempt();
      const check = await apiPost(args, "/v1/get", { namespace: ns, key: { key: delKey } });
      if (check.status === 200 && check.json?.state === "miss") {
        delNorm = normalizeDelete(res);
        deleted = true;
        break;
      }
      delErrors.push("call returned but entry still present");
    } catch (err) {
      delErrors.push(redact(err?.message ?? err));
    }
  }
  if (!deleted) {
    throw new HarnessError("CacheClient.delete() did not delete the key with any supported calling convention: " + delErrors.join(" | "));
  }
  const out = { delete_result: delNorm };

  const tagKey = args.tagKey;
  const tag = args.tag;
  const tagSet = await apiPost(args, "/v1/set", {
    namespace: ns,
    key: { key: tagKey },
    value: args.valueB64,
    ttl_ms: 60000,
    tags: [tag],
  });
  if (tagSet.status !== 200) throw new HarnessError("probe set for invalidate failed: " + describeApi(tagSet));
  const inv = await client.invalidate(ns, [tag]);
  const tagCheck = await apiPost(args, "/v1/get", { namespace: ns, key: { key: tagKey } });
  out.invalidate_result = safePlain(inv);
  out.tag_after_invalidate_state = tagCheck.json?.state ?? null;
  if (out.tag_after_invalidate_state !== "miss") {
    throw new HarnessError("CacheClient.invalidate() did not invalidate the tagged entry (state=" + out.tag_after_invalidate_state + ")");
  }
  return out;
}

async function scenarioSetCanonical(ctx) {
  const { client, args } = ctx;
  const setFam = await ctx.ensureSetCanon();
  const res = await callSet(client, setFam, {
    ns: args.ns,
    schema: args.schema,
    components: args.components,
    value: b64ToU8(args.valueB64),
    opts: { ttlMs: 60000 },
  });
  return { set: normalizeSet(res) };
}

async function scenarioGetRaw(ctx) {
  const { client, args } = ctx;
  const getFam = await ctx.ensureGetRaw();
  const res = await callGet(client, getFam, {
    ns: args.ns,
    key: args.key,
    allowStale: args.allowStale,
  });
  return { get: normalizeGet(res) };
}

async function scenarioSetRaw(ctx) {
  const { client, args } = ctx;
  const setFam = await ctx.ensureSetRaw();
  const res = await callSet(client, setFam, {
    ns: args.ns,
    key: args.key,
    value: b64ToU8(args.valueB64),
    opts: { ttlMs: 60000 },
  });
  return { set: normalizeSet(res) };
}

async function scenarioGetCanonical(ctx) {
  const { client, args } = ctx;
  const getFam = await ctx.ensureGetCanon();
  const res = await callGet(client, getFam, {
    ns: args.ns,
    schema: args.schema,
    components: args.components,
    allowStale: false,
  });
  return { get: normalizeGet(res) };
}

const SCENARIOS = {
  roundtrip: scenarioRoundtrip,
  get_or_load: scenarioGetOrLoad,
  coalesce: scenarioCoalesce,
  loader_error: scenarioLoaderError,
  stale: scenarioStale,
  errors: scenarioErrors,
  stats: scenarioStats,
  delete_invalidate: scenarioDeleteInvalidate,
  set_canonical: scenarioSetCanonical,
  get_canonical: scenarioGetCanonical,
  get_raw: scenarioGetRaw,
  set_raw: scenarioSetRaw,
};

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

async function main() {
  let args;
  try {
    args = JSON.parse(process.env.AGENTCACHE_TS_ARGS || "{}");
  } catch {
    throw new HarnessError("AGENTCACHE_TS_ARGS is not valid JSON");
  }
  SECRETS = [args.token, ...(args.extraSecrets || [])].filter(Boolean);
  const scenarioName = args.scenario;
  const scenario = SCENARIOS[scenarioName];
  if (!scenario) throw new HarnessError("unknown scenario: " + String(scenarioName));

  const mod = await loadClientModule(args.repo, args.entry);
  const CacheClient = pickCacheClient(mod);
  const AgentCacheError = mod.AgentCacheError ?? mod.default?.AgentCacheError ?? null;
  const factory = await detectFactory(CacheClient, args);
  const client = factory.client;

  const ctx = {
    client,
    args,
    CacheClient,
    AgentCacheError,
    style: factory.style,
    dummyHome: factory.dummyHome,
    getRaw: null,
    setRaw: null,
    getCanon: null,
    setCanon: null,
    golFam: null,
    async ensureGetRaw() {
      if (!ctx.getRaw) ctx.getRaw = await detectGetConvention(client, args, "probe." + randSuffix(), "raw");
      return ctx.getRaw;
    },
    async ensureSetRaw() {
      if (!ctx.setRaw) ctx.setRaw = await detectSetConvention(client, args, "probe." + randSuffix(), "raw");
      return ctx.setRaw;
    },
    async ensureGetCanon() {
      if (!ctx.getCanon) ctx.getCanon = await detectGetConvention(client, args, "probe." + randSuffix(), "canon");
      return ctx.getCanon;
    },
    async ensureSetCanon() {
      if (!ctx.setCanon) ctx.setCanon = await detectSetConvention(client, args, "probe." + randSuffix(), "canon");
      return ctx.setCanon;
    },
    async ensureGoL() {
      if (!ctx.golFam) ctx.golFam = await detectGoLFamily(client, args, "probe." + randSuffix());
      return ctx.golFam;
    },
  };

  try {
    return await scenario(ctx);
  } finally {
    try {
      const closed = client?.close?.();
      if (closed && typeof closed.catch === "function") await closed.catch(() => {});
    } catch {
      // ignore close errors
    }
  }
}

main()
  .then((result) => {
    writeResult({ ok: true, result });
    process.exit(0);
  })
  .catch((err) => {
    const message =
      err instanceof HarnessError
        ? redact(err.message)
        : "TypeScript driver crashed: " + redact(err?.stack ?? err);
    writeResult({ ok: false, error: message });
    process.exit(1);
  });
