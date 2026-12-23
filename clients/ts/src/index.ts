// @agentcache/client - TypeScript client SDK for the AgentCache v0.1 daemon.
//
// Runtime dependencies: Node.js globals only (fetch, Buffer, setTimeout) plus
// node:fs, node:os and node:path. The wire format uses snake_case; this SDK
// exposes camelCase options (stats() preserves the daemon's snake_case wire
// stats keys). Options expose camelCase in TypeScript and still tolerate
// snake_case at runtime for untyped JavaScript callers.

import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join as joinPath } from "node:path";

const DAEMON_FILE = "daemon.json";
const DEFAULT_HOME_DIR = ".agentcache";
const DEFAULT_TIMEOUT_MS = 30_000;
const DEFAULT_LEASE_MS = 30_000;
const MAX_LEASE_MS = 300_000;
const DEFAULT_WAIT_TIMEOUT_MS = 30_000;
const DEFAULT_RETRY_AFTER_MS = 50;
const DEFAULT_CONTENT_TYPE = "application/octet-stream";
export const TEXT_CONTENT_TYPE = "text/plain; charset=utf-8";
const JSON_CONTENT_TYPE = "application/json";

const CONTENT_TYPED_MARKER: unique symbol = Symbol("agentcache.withContentType");
const LOOPBACK_HOSTNAMES: ReadonlySet<string> = new Set(["127.0.0.1", "localhost", "::1", "[::1]"]);
const BASE64_PATTERN = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const CONTENT_TYPE_PATTERN = /^[A-Za-z0-9!#$%&'*+.^_`|~-]+\/[A-Za-z0-9!#$%&'*+.^_`|~-]+(?:\s*;[^\r\n]+)?$/;

const MAX_LEASE_INVALID_RETRIES = 5;
const LEASE_INVALID_BACKOFF_MS = [10, 25, 50, 100, 200] as const;

const TRUST_VALUES: readonly Trust[] = ["trusted", "internal", "external", "untrusted"];
const SENSITIVITY_VALUES: readonly Sensitivity[] = ["public", "internal", "confidential", "restricted"];

// Fallback codes for HTTP error responses that do not carry an error envelope.
const HTTP_STATUS_FALLBACK_CODES: Readonly<Record<number, string>> = {
  400: "invalid_input",
  401: "unauthorized",
  403: "forbidden",
  404: "not_found",
  409: "lease_invalid",
  413: "too_large",
  422: "invalid_input",
  429: "rate_limited",
  500: "internal",
  507: "quota_exceeded",
};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

export type HitState = "fresh" | "stale";
export type CacheState = HitState | "miss";
export type Trust = "trusted" | "internal" | "external" | "untrusted";
export type Sensitivity = "public" | "internal" | "confidential" | "restricted";
export type Persistence = "auto" | "memory" | "disk";

export interface Provenance {
  source: string | null;
  producer: string | null;
  uri: string | null;
  retrievedAtMs: number | null;
  trust: Trust;
  sensitivity: Sensitivity;
}

/** Provenance input. Public options use camelCase only. */
export interface ProvenanceInput {
  source?: string | null;
  producer?: string | null;
  uri?: string | null;
  retrievedAtMs?: number | null;
  trust?: Trust;
  sensitivity?: Sensitivity;
}

/** Entry metadata without the value (wire `EntryMetaWire` in camelCase). */
export interface EntryMeta {
  contentType: string;
  sizeBytes: number;
  createdAtMs: number;
  freshUntilMs: number;
  staleUntilMs: number | null;
  version: string;
  checksum: string;
  tags: string[];
  subjects: string[];
  provenance: Provenance;
  persisted: boolean;
}

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue = JsonPrimitive | JsonValue[] | { [key: string]: JsonValue };

/** A cache value before encoding: bytes, text, or a JSON-serializable value. */
export type SetValueCore = Uint8Array | string | JsonValue;

/** Content-typed wrapper shape produced by `withContentType`. */
export interface ContentTypedValue<T = unknown> {
  value: T;
  contentType: string;
}

/** Two-element tuple form `[value, contentType]` accepted from loaders. */
export type ContentTypedTuple = readonly [SetValueCore, string];

export type SetValue = SetValueCore | ContentTypedValue;
export type LoaderValue = SetValue | ContentTypedTuple;

/**
 * Loader callback. Values are validated at runtime by the encoder, so typed
 * interfaces (without index signatures) are accepted at compile time.
 */
export type Loader = () => unknown | Promise<unknown>;

/** Raw key input. Do not combine with schema/components. */
export interface RawKey {
  key: string;
  schema?: never;
  components?: never;
}

/** Canonical key input. Do not combine with key. */
export interface CanonicalKey {
  schema: string;
  components: unknown;
  key?: never;
}

export type KeyInputObject = RawKey | CanonicalKey;

/**
 * Key input: a raw key string, `{ key }`, or `{ schema, components }`.
 * Objects that carry both forms or neither form are rejected locally.
 */
export type KeyInput = string | KeyInputObject;

export interface CacheClientOptions {
  /** Daemon base URL (loopback http only); overrides discovery and AGENTCACHE_URL. */
  baseUrl?: string;
  /** Bearer token; overrides AGENTCACHE_TOKEN and the discovery file token. */
  token?: string;
  /** AgentCache home directory; defaults to AGENTCACHE_HOME or ~/.agentcache. */
  home?: string;
  /** Per-request timeout in milliseconds; 0 disables it. Defaults to 30000. */
  timeoutMs?: number;
}

export interface GetOptions {
  allowStale?: boolean;
}

export interface DeleteOptions {
  expectedVersion?: string;
}

export interface EraseOptions {
  all?: boolean;
  subjects?: string[];
}

export interface SetOptionsFields {
  staleMs?: number;
  tags?: string[];
  subjects?: string[];
  provenance?: ProvenanceInput;
  persistence?: Persistence;
  leaseId?: string;
  contentType?: string;
}

export type SetOptions = SetOptionsFields & { ttlMs: number };

export interface GetOrLoadOptionsFields extends SetOptionsFields {
  allowStale?: boolean;
  leaseMs?: number;
  waitTimeoutMs?: number;
}

export type GetOrLoadOptions = GetOrLoadOptionsFields & { ttlMs: number };

export type GetResult =
  | { state: HitState; entry: CacheEntry }
  | { state: "miss"; entry: null };

export interface GetOrLoadResult {
  state: HitState;
  entry: CacheEntry;
  /** True when this call ran the loader; false when the entry came from a lease hit. */
  loaded: boolean;
}

export interface SetResult {
  stored: boolean;
  persisted: boolean;
  entry: EntryMeta;
}

export interface DeleteResult {
  deleted: boolean;
}

export interface InvalidateResult {
  generations: Record<string, number>;
}

export interface EraseResult {
  erasedEntries: number;
}

export interface PruneResult {
  erasedEntries: number;
}

export interface ReleaseResult {
  released: boolean;
}

/** Daemon core cache counters and L1 gauges (wire `CoreStats`, snake_case). */
export interface CoreStats {
  gets: number;
  fresh_hits: number;
  stale_hits: number;
  misses: number;
  l1_hits: number;
  disk_loads: number;
  sets: number;
  persisted_sets: number;
  memory_only_sets: number;
  deletes: number;
  invalidates: number;
  tags_invalidated: number;
  subject_erasures: number;
  subjects_erased: number;
  namespace_erasures: number;
  entries_erased: number;
  prunes: number;
  l1_pruned: number;
  l1_evictions: number;
  l1_entries: number;
  l1_bytes: number;
  disk_errors: number;
  load_attempts: number;
  load_coalesced: number;
  load_errors: number;
}

/** Daemon disk tier statistics (wire `DiskStats`, snake_case). */
export interface DiskStats {
  engine: string;
  sqlite_version: string;
  entries: number;
  bytes: number;
  blob_files: number;
  blob_bytes: number;
  reads: number;
  writes: number;
  deletes: number;
  evictions: number;
  corruptions: number;
  quarantined: number;
  encryption_enabled: boolean;
}

/** Daemon request and lease counters (wire `ServerStats`, snake_case). */
export interface ServerStats {
  requests: number;
  errors: number;
  unauthorized: number;
  forbidden: number;
  rate_limited: number;
  leases_acquired: number;
  lease_waits: number;
  lease_releases: number;
  active_leases: number;
}

/** Wire statistics object returned by `stats()` (snake_case keys only). */
export interface StatsResult {
  core: CoreStats;
  disk: DiskStats;
  server: ServerStats;
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/**
 * Error raised by the AgentCache client.
 *
 * `code` is the daemon error code (for example `invalid_input`, `lease_invalid`,
 * `quota_exceeded`) or a client-side code: `connection_error`,
 * `invalid_response`, `invalid_input`, `timeout`, `closed`.
 * `status` is the HTTP status code, or 0 when no HTTP response was received.
 * Messages and stacks never contain the auth token (replaced with `[redacted]`).
 */
export class AgentCacheError extends Error {
  readonly code: string;
  readonly status: number;

  constructor(code: string, status: number, message: string, options?: { cause?: unknown }) {
    super(message, options);
    this.name = "AgentCacheError";
    this.code = code;
    this.status = status;
  }
}

// ---------------------------------------------------------------------------
// Entry type
// ---------------------------------------------------------------------------

/** A cached entry: raw value bytes plus metadata and decode helpers. */
export class CacheEntry implements EntryMeta {
  readonly value: Uint8Array;
  readonly contentType: string;
  readonly sizeBytes: number;
  readonly createdAtMs: number;
  readonly freshUntilMs: number;
  readonly staleUntilMs: number | null;
  readonly version: string;
  readonly checksum: string;
  readonly tags: string[];
  readonly subjects: string[];
  readonly provenance: Provenance;
  readonly persisted: boolean;

  constructor(value: Uint8Array, meta: EntryMeta) {
    this.value = toPlainUint8Array(value);
    this.contentType = meta.contentType;
    this.sizeBytes = meta.sizeBytes;
    this.createdAtMs = meta.createdAtMs;
    this.freshUntilMs = meta.freshUntilMs;
    this.staleUntilMs = meta.staleUntilMs;
    this.version = meta.version;
    this.checksum = meta.checksum;
    this.tags = [...meta.tags];
    this.subjects = [...meta.subjects];
    this.provenance = { ...meta.provenance };
    this.persisted = meta.persisted;
  }

  /** Decode the value as UTF-8 text. */
  text(): string {
    return Buffer.from(this.value.buffer, this.value.byteOffset, this.value.byteLength).toString("utf8");
  }

  /** Parse the value as JSON. */
  json<T = unknown>(): T {
    return JSON.parse(this.text()) as T;
  }
}

/**
 * Build a branded content-typed wrapper for `set` or a `getOrLoad` loader.
 * Only wrappers returned by this helper are unwrapped by the encoder; plain
 * `{ value, contentType }` objects are cached as ordinary JSON data.
 */
export function withContentType<T>(value: T, contentType: string): ContentTypedValue<T> {
  if (typeof contentType !== "string" || contentType.trim() === "") {
    throw invalidInput("contentType must be a non-empty string");
  }
  const wrapper: ContentTypedValue<T> = { value, contentType };
  Object.defineProperty(wrapper, CONTENT_TYPED_MARKER, {
    value: true,
    enumerable: false,
    configurable: false,
    writable: false,
  });
  return wrapper;
}

// ---------------------------------------------------------------------------
// Internal wire types and small helpers
// ---------------------------------------------------------------------------

type WireKey = { key: string } | { schema: string; components: unknown };

interface LeaseGenerations {
  ns?: number;
  tags?: Record<string, number>;
  subjects?: Record<string, number>;
  [key: string]: unknown;
}

type LeaseAcquireResult =
  | { status: "hit"; state: HitState; entry: CacheEntry }
  | { status: "acquired"; leaseId: string; expiresAtMs: number; generations: LeaseGenerations }
  | { status: "wait"; retryAfterMs: number; expiresAtMs: number };

type UrlSource = "explicit" | "env" | "discovery";
type TokenSource = "explicit" | "env" | "discovery" | "none";

interface ResolvedConfig {
  baseUrl: string;
  token?: string;
  urlSource: UrlSource;
  tokenSource: TokenSource;
}

interface EncodedValue {
  bytes: Uint8Array;
  base64: string;
  contentType: string;
}

type DiscoveryRead =
  | { status: "ok"; file: string; info: Record<string, unknown> }
  | { status: "missing" | "unreadable" | "invalid"; file: string };

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isUint8Array(value: unknown): value is Uint8Array {
  return value instanceof Uint8Array;
}

function toPlainUint8Array(value: Uint8Array): Uint8Array {
  // Copy into a plain Uint8Array with its own tight ArrayBuffer, so callers
  // never see Buffer pool memory or later loader mutations.
  const copy = new Uint8Array(value.byteLength);
  copy.set(value);
  return copy;
}

function invalidInput(message: string): AgentCacheError {
  return new AgentCacheError("invalid_input", 0, message);
}

function invalidResponse(message: string): AgentCacheError {
  return new AgentCacheError("invalid_response", 0, message);
}

function timeoutError(waitTimeoutMs: number, options?: { cause?: unknown }): AgentCacheError {
  return new AgentCacheError(
    "timeout",
    0,
    `Timed out after ${waitTimeoutMs} ms waiting for a cache lease on the requested key`,
    options,
  );
}

function redactToken(text: string, token: string | undefined): string {
  if (!token) return text;
  return text.split(token).join("[redacted]");
}

function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}

function numberOr(value: unknown, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

function assertIntegerAtLeast(value: unknown, name: string, min: number): asserts value is number {
  if (typeof value !== "number" || !Number.isInteger(value) || value < min) {
    throw invalidInput(`${name} must be an integer >= ${min}`);
  }
}

function assertStringArray(value: unknown, name: string): void {
  if (!Array.isArray(value) || value.some((item) => typeof item !== "string")) {
    throw invalidInput(`${name} must be an array of strings`);
  }
}

/** Read an option object as a loose record (runtime snake_case tolerance for JS). */
function looseOptions(options: unknown): Record<string, unknown> {
  return isRecord(options) ? options : {};
}

function optionField(opts: Record<string, unknown>, camel: string, snake: string): unknown {
  return opts[camel] !== undefined ? opts[camel] : opts[snake];
}

function normalizeOptionalBoolean(value: unknown, name: string): boolean | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "boolean") throw invalidInput(`${name} must be a boolean`);
  return value;
}

/**
 * Validate and canonicalize a loopback-only HTTP base URL.
 * Only `http://127.0.0.1[:port]`, `http://localhost[:port]`, and
 * `http://[::1][:port]` are accepted. Rejects https, remote hosts, userinfo,
 * non-root paths, queries, and fragments with local `invalid_input`.
 */
function normalizeBaseUrl(raw: unknown): string {
  if (typeof raw !== "string" || raw.trim() === "") {
    throw invalidInput("baseUrl must be a non-empty string");
  }
  const trimmed = raw.trim();
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw invalidInput(`Invalid baseUrl: ${trimmed}`);
  }
  if (parsed.protocol !== "http:") {
    throw invalidInput(`baseUrl must use http: (loopback HTTP only), got ${parsed.protocol}`);
  }
  if (parsed.username !== "" || parsed.password !== "") {
    throw invalidInput("baseUrl must not contain userinfo");
  }
  if (!LOOPBACK_HOSTNAMES.has(parsed.hostname.toLowerCase())) {
    throw invalidInput(
      `baseUrl host must be loopback (127.0.0.1, localhost, or [::1]), got ${parsed.hostname}`,
    );
  }
  if (parsed.pathname !== "" && parsed.pathname !== "/") {
    throw invalidInput("baseUrl must not contain a path");
  }
  if (parsed.search !== "" || parsed.hash !== "") {
    throw invalidInput("baseUrl must not contain a query or fragment");
  }
  return parsed.origin;
}

function baseUrlsMatch(a: unknown, b: string): boolean {
  if (typeof a !== "string" || a.trim() === "") return false;
  try {
    return normalizeBaseUrl(a) === normalizeBaseUrl(b);
  } catch {
    return false;
  }
}

function nonEmptyEnv(name: string): string | undefined {
  const value = process.env[name];
  return typeof value === "string" && value.trim() !== "" ? value : undefined;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

function jsonFiniteReplacer(_key: string, value: unknown): unknown {
  if (typeof value === "number" && !Number.isFinite(value)) {
    throw invalidInput("Value must not contain NaN or Infinity (non-finite numbers are not valid JSON)");
  }
  return value;
}

function stringifyJson(value: unknown, label: string): string {
  let json: string | undefined;
  try {
    json = JSON.stringify(value, jsonFiniteReplacer);
  } catch (err) {
    if (err instanceof AgentCacheError) throw err;
    throw invalidInput(`${label} is not JSON-serializable: ${errorMessage(err)}`);
  }
  if (json === undefined) throw invalidInput(`${label} is not JSON-serializable`);
  return json;
}

// ---------------------------------------------------------------------------
// Wire parsing
// ---------------------------------------------------------------------------

function parseWireProvenance(raw: unknown): Provenance {
  const wire: Record<string, unknown> = isRecord(raw) ? raw : {};
  const trust =
    typeof wire.trust === "string" && (TRUST_VALUES as readonly string[]).includes(wire.trust)
      ? (wire.trust as Trust)
      : "untrusted";
  const sensitivity =
    typeof wire.sensitivity === "string" && (SENSITIVITY_VALUES as readonly string[]).includes(wire.sensitivity)
      ? (wire.sensitivity as Sensitivity)
      : "internal";
  return {
    source: typeof wire.source === "string" ? wire.source : null,
    producer: typeof wire.producer === "string" ? wire.producer : null,
    uri: typeof wire.uri === "string" ? wire.uri : null,
    retrievedAtMs:
      typeof wire.retrieved_at_ms === "number" && Number.isFinite(wire.retrieved_at_ms)
        ? wire.retrieved_at_ms
        : null,
    trust,
    sensitivity,
  };
}

function parseWireMeta(wire: Record<string, unknown>): EntryMeta {
  const tags = Array.isArray(wire.tags) ? wire.tags.filter((tag): tag is string => typeof tag === "string") : [];
  const subjects = Array.isArray(wire.subjects)
    ? wire.subjects.filter((subject): subject is string => typeof subject === "string")
    : [];
  return {
    contentType:
      typeof wire.content_type === "string" && wire.content_type !== "" ? wire.content_type : DEFAULT_CONTENT_TYPE,
    sizeBytes: numberOr(wire.size_bytes, 0),
    createdAtMs: numberOr(wire.created_at_ms, 0),
    freshUntilMs: numberOr(wire.fresh_until_ms, 0),
    staleUntilMs:
      typeof wire.stale_until_ms === "number" && Number.isFinite(wire.stale_until_ms) ? wire.stale_until_ms : null,
    version: typeof wire.version === "string" ? wire.version : "",
    checksum: typeof wire.checksum === "string" ? wire.checksum : "",
    tags,
    subjects,
    provenance: parseWireProvenance(wire.provenance),
    persisted: wire.persisted === true,
  };
}

function parseWireEntry(wire: Record<string, unknown>): CacheEntry {
  if (typeof wire.value !== "string") {
    throw invalidResponse("EntryWire is missing the base64 value");
  }
  if (!BASE64_PATTERN.test(wire.value)) {
    throw invalidResponse("EntryWire value is not valid base64");
  }
  const meta = parseWireMeta(wire);
  const raw = Buffer.from(wire.value, "base64");
  const bytes = new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
  return new CacheEntry(bytes, meta);
}

function parseGetResponse(wire: unknown): GetResult {
  if (!isRecord(wire)) throw invalidResponse("get response must be a JSON object");
  const state = wire.state;
  if (state === "miss") return { state: "miss", entry: null };
  if (state === "fresh" || state === "stale") {
    if (!isRecord(wire.entry)) {
      throw invalidResponse(`get response with state '${state}' is missing entry`);
    }
    return { state, entry: parseWireEntry(wire.entry) };
  }
  throw invalidResponse(`get response has unexpected state: ${String(state)}`);
}

function parseStats(wire: unknown): StatsResult {
  if (!isRecord(wire)) throw invalidResponse("stats response must be a JSON object");
  if (!isRecord(wire.core) || !isRecord(wire.disk) || !isRecord(wire.server)) {
    throw invalidResponse("stats response must contain core, disk, and server objects");
  }
  // Preserve the daemon's exact snake_case wire sections with no camelCase duplicates.
  return {
    core: wire.core as unknown as CoreStats,
    disk: wire.disk as unknown as DiskStats,
    server: wire.server as unknown as ServerStats,
  };
}

// ---------------------------------------------------------------------------
// Input validation and encoding
// ---------------------------------------------------------------------------

function validateRawKeyString(value: string): string {
  if (value.length === 0) throw invalidInput("key must be a non-empty string");
  if (new TextEncoder().encode(value).length > 1024) throw invalidInput("key must be at most 1024 UTF-8 bytes");
  return value;
}

function normalizeKey(input: KeyInput | null | undefined): WireKey {
  if (typeof input === "string") {
    return { key: validateRawKeyString(input) };
  }
  if (!isRecord(input)) {
    throw invalidInput("Key input must be a key string, { key }, or { schema, components }");
  }
  const hasKey = input.key !== undefined;
  const hasSchema = input.schema !== undefined;
  const hasComponents = Object.prototype.hasOwnProperty.call(input, "components") && input.components !== undefined;

  if (hasKey && (hasSchema || hasComponents)) {
    throw invalidInput("Key input must provide either key or schema+components, not both");
  }
  if (hasKey) {
    if (typeof input.key !== "string") throw invalidInput("key must be a non-empty string");
    return { key: validateRawKeyString(input.key) };
  }
  if (!hasSchema || !hasComponents) {
    throw invalidInput("Key input must provide either key or schema+components");
  }
  if (typeof input.schema !== "string" || input.schema.length === 0) {
    throw invalidInput("schema must be a non-empty string");
  }
  return { schema: input.schema, components: input.components };
}

function normalizeContentType(value: unknown): string | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "string" || value.trim() === "") {
    throw invalidInput("contentType must be a non-empty string");
  }
  return value;
}

/** Unwrap only wrappers branded by `withContentType`. */
function unwrapContentTyped(value: unknown): { inner: unknown; contentType?: string } | undefined {
  if (!isRecord(value)) return undefined;
  if ((value as Record<PropertyKey, unknown>)[CONTENT_TYPED_MARKER] !== true) return undefined;
  if (!("value" in value)) return undefined;
  const contentType = normalizeContentType(value.contentType);
  return contentType === undefined ? { inner: value.value } : { inner: value.value, contentType };
}

function encodeValue(rawValue: unknown, explicitContentType?: string): EncodedValue {
  const wrapped = unwrapContentTyped(rawValue);
  const inner = wrapped ? wrapped.inner : rawValue;
  const fallbackContentType = normalizeContentType(explicitContentType);

  let bytes: Uint8Array;
  let inferredContentType: string;
  if (isUint8Array(inner)) {
    bytes = inner;
    inferredContentType = DEFAULT_CONTENT_TYPE;
  } else if (typeof inner === "string") {
    bytes = Buffer.from(inner, "utf8");
    inferredContentType = TEXT_CONTENT_TYPE;
  } else {
    const json = stringifyJson(inner, "Value");
    bytes = Buffer.from(json, "utf8");
    inferredContentType = JSON_CONTENT_TYPE;
  }

  const contentType = wrapped?.contentType ?? fallbackContentType ?? inferredContentType;
  const base64 = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString("base64");
  return { bytes, base64, contentType };
}

function isContentTypedTuple(value: unknown): value is readonly [unknown, string] {
  return (
    Array.isArray(value) &&
    value.length === 2 &&
    typeof value[1] === "string" &&
    CONTENT_TYPE_PATTERN.test(value[1])
  );
}

function encodeLoaderValue(raw: unknown, explicitContentType?: string): EncodedValue {
  if (isContentTypedTuple(raw)) return encodeValue(raw[0], explicitContentType ?? raw[1]);
  return encodeValue(raw, explicitContentType);
}

function toWireProvenance(input: unknown): Record<string, unknown> {
  if (!isRecord(input)) {
    throw invalidInput("provenance must be an object");
  }
  const p = input;
  const out: Record<string, unknown> = {};

  for (const field of ["source", "producer", "uri"] as const) {
    const value = p[field];
    if (value !== undefined) {
      if (value !== null && typeof value !== "string") {
        throw invalidInput(`provenance.${field} must be a string or null`);
      }
      out[field] = value;
    }
  }

  const retrievedAtMs = optionField(p, "retrievedAtMs", "retrieved_at_ms");
  if (retrievedAtMs !== undefined) {
    if (retrievedAtMs !== null) assertIntegerAtLeast(retrievedAtMs, "provenance.retrievedAtMs", 0);
    out.retrieved_at_ms = retrievedAtMs;
  }
  if (p.trust !== undefined) {
    if (typeof p.trust !== "string" || !(TRUST_VALUES as readonly string[]).includes(p.trust)) {
      throw invalidInput(`provenance.trust must be one of: ${TRUST_VALUES.join(", ")}`);
    }
    out.trust = p.trust;
  }
  if (p.sensitivity !== undefined) {
    if (typeof p.sensitivity !== "string" || !(SENSITIVITY_VALUES as readonly string[]).includes(p.sensitivity)) {
      throw invalidInput(`provenance.sensitivity must be one of: ${SENSITIVITY_VALUES.join(", ")}`);
    }
    out.sensitivity = p.sensitivity;
  }
  return out;
}

function describeFetchError(err: unknown): string {
  if (!(err instanceof Error)) return String(err);
  const cause = (err as { cause?: unknown }).cause;
  if (cause instanceof Error) {
    const code = (cause as { code?: unknown }).code;
    if (typeof code === "string" && code !== "") return `${err.message} (${code})`;
    return `${err.message}: ${cause.message}`;
  }
  return err.message;
}

function isTimeoutException(err: unknown): boolean {
  return err instanceof Error && err.name === "TimeoutError";
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

export class CacheClient {
  private readonly explicitBaseUrl?: string;
  private readonly explicitToken?: string;
  private readonly explicitHome?: string;
  private readonly timeoutMs: number;
  private resolved?: ResolvedConfig;
  private closed = false;

  /**
   * Create a client.
   *
   *   new CacheClient({ baseUrl, token, home, timeoutMs })
   *   new CacheClient(baseUrl, token, home)
   *
   * Precedence: explicit `baseUrl`/`token` > `AGENTCACHE_URL`/`AGENTCACHE_TOKEN`
   * > `<home>/daemon.json`, where home resolves as: option `home` ->
   * `AGENTCACHE_HOME` -> `~/.agentcache`. Resolution is lazy on the first request.
   */
  constructor(options?: CacheClientOptions);
  constructor(baseUrl?: string | null, token?: string | null, home?: string | null);
  constructor(
    optionsOrBaseUrl?: CacheClientOptions | string | null,
    token?: string | null,
    home?: string | null,
  ) {
    let baseUrl: unknown;
    let tokenValue: unknown = token ?? undefined;
    let homeDir: unknown = home ?? undefined;
    let timeoutMs: unknown = DEFAULT_TIMEOUT_MS;

    if (typeof optionsOrBaseUrl === "string") {
      baseUrl = optionsOrBaseUrl;
      tokenValue = token ?? undefined;
      homeDir = home ?? undefined;
    } else if (optionsOrBaseUrl === undefined || optionsOrBaseUrl === null) {
      // Positional `new CacheClient(undefined, undefined, home)` keeps home.
    } else if (isRecord(optionsOrBaseUrl)) {
      const options = looseOptions(optionsOrBaseUrl);
      baseUrl = options.baseUrl !== undefined ? options.baseUrl : options.base_url;
      tokenValue = options.token;
      homeDir = options.home;
      timeoutMs = optionField(options, "timeoutMs", "timeout_ms") ?? DEFAULT_TIMEOUT_MS;
    } else {
      throw invalidInput("CacheClient options must be an object or a baseUrl string");
    }

    let normalizedBaseUrl: string | undefined;
    if (baseUrl !== undefined) {
      normalizedBaseUrl = normalizeBaseUrl(baseUrl);
    }
    if (tokenValue !== undefined && tokenValue !== null && typeof tokenValue !== "string") {
      throw invalidInput("token must be a string");
    }
    if (homeDir !== undefined && (typeof homeDir !== "string" || homeDir.trim() === "")) {
      throw invalidInput("home must be a non-empty string");
    }
    assertIntegerAtLeast(timeoutMs, "timeoutMs", 0);

    this.explicitBaseUrl = normalizedBaseUrl;
    this.explicitToken =
      typeof tokenValue === "string" && tokenValue !== "" ? tokenValue : undefined;
    this.explicitHome = typeof homeDir === "string" ? homeDir : undefined;
    this.timeoutMs = timeoutMs;
  }

  // ----- public API --------------------------------------------------------

  /** Fetch an entry. Returns `{ state: "miss", entry: null }` on a miss. */
  async get(namespace: string, key: KeyInput, options: GetOptions = {}): Promise<GetResult> {
    this.assertOpen();
    const opts = looseOptions(options);
    const body = {
      namespace,
      ...normalizeKey(key),
      allow_stale: normalizeOptionalBoolean(optionField(opts, "allowStale", "allow_stale"), "allowStale") ?? false,
    };
    const wire = await this.request<unknown>("POST", "/v1/get", body);
    return parseGetResponse(wire);
  }

  /**
   * Store a value. `value` may be a Uint8Array, a string (UTF-8,
   * `text/plain; charset=utf-8`), a JSON-serializable value (`application/json`),
   * or a branded `withContentType(value, contentType)` wrapper (loaders also
   * accept `[value, contentType]` MIME tuples). `options.ttlMs` is required.
   */
  async set(namespace: string, key: KeyInput, value: unknown, options: SetOptions): Promise<SetResult> {
    this.assertOpen();
    const opts = looseOptions(options);
    const encoded = encodeValue(value, normalizeContentType(optionField(opts, "contentType", "content_type")));
    return this.setEncoded(namespace, key, encoded, opts);
  }

  /** Delete an entry, optionally guarded by `expectedVersion`. */
  async delete(namespace: string, key: KeyInput, options: DeleteOptions = {}): Promise<DeleteResult> {
    this.assertOpen();
    const opts = looseOptions(options);
    const expectedVersion = optionField(opts, "expectedVersion", "expected_version");
    if (expectedVersion !== undefined && typeof expectedVersion !== "string") {
      throw invalidInput("expectedVersion must be a string");
    }
    const body: Record<string, unknown> = { namespace, ...normalizeKey(key) };
    if (expectedVersion !== undefined) body.expected_version = expectedVersion;
    const wire = await this.request<unknown>("POST", "/v1/delete", body);
    if (!isRecord(wire)) throw invalidResponse("delete response must be a JSON object");
    return { deleted: wire.deleted === true };
  }

  /** Invalidate all entries in `namespace` that carry any of `tags`. */
  async invalidate(namespace: string, tags: string[]): Promise<InvalidateResult> {
    this.assertOpen();
    assertStringArray(tags, "tags");
    if (tags.length === 0) throw invalidInput("tags must be a non-empty array");
    const wire = await this.request<unknown>("POST", "/v1/invalidate", { namespace, tags: [...tags] });
    if (!isRecord(wire)) throw invalidResponse("invalidate response must be a JSON object");
    const raw = wire.generations;
    if (raw !== undefined && !isRecord(raw)) {
      throw invalidResponse("invalidate response generations must be a JSON object");
    }
    const generations: Record<string, number> = {};
    if (isRecord(raw)) {
      for (const [tag, value] of Object.entries(raw)) {
        generations[tag] = numberOr(value, 0);
      }
    }
    return { generations };
  }

  /**
   * Erase data for subjects or an entire namespace (admin only).
   * Provide exactly one selector: `{ all: true }` or `{ subjects: [...] }`.
   */
  async erase(namespace: string, options: EraseOptions = {}): Promise<EraseResult> {
    this.assertOpen();
    const opts = looseOptions(options);
    const all = opts.all === true;
    const subjects = opts.subjects;
    if (subjects !== undefined) assertStringArray(subjects, "subjects");
    if (all) {
      if (subjects !== undefined) {
        throw invalidInput("erase accepts either all: true or subjects, not both");
      }
    } else if (subjects === undefined || (subjects as string[]).length === 0) {
      throw invalidInput("erase requires exactly one selector: all: true or a non-empty subjects array");
    }
    const body: Record<string, unknown> = all
      ? { namespace, all: true }
      : { namespace, subjects: [...(subjects as string[])] };
    const wire = await this.request<unknown>("POST", "/v1/erase", body);
    if (!isRecord(wire)) throw invalidResponse("erase response must be a JSON object");
    return { erasedEntries: numberOr(wire.erased_entries, 0) };
  }

  /** Remove expired entries from L1 and disk (admin only). */
  async prune(): Promise<PruneResult> {
    this.assertOpen();
    const wire = await this.request<unknown>("POST", "/v1/prune", {});
    if (!isRecord(wire)) throw invalidResponse("prune response must be a JSON object");
    return { erasedEntries: numberOr(wire.erased_entries, 0) };
  }

  /** Fetch core, disk and server statistics (admin only), as snake_case wire JSON. */
  async stats(): Promise<StatsResult> {
    this.assertOpen();
    const wire = await this.request<unknown>("GET", "/v1/stats");
    return parseStats(wire);
  }

  /**
   * Return a fresh hit (or stale hit when `allowStale` is true) without loading.
   * On a miss this method acquires a daemon lease, runs `loader`, stores the
   * result with the lease id, and returns the new entry. Concurrent callers for
   * the same key wait for the lease holder and then read the stored entry.
   *
   * The loader may return bytes, a string, a JSON-serializable value (including
   * typed interfaces), a branded `withContentType` wrapper, or a
   * `[value, contentType]` MIME tuple.
   */
  async getOrLoad(
    namespace: string,
    key: KeyInput,
    loader: Loader,
    options: GetOrLoadOptions,
  ): Promise<GetOrLoadResult> {
    this.assertOpen();
    if (typeof loader !== "function") throw invalidInput("loader must be a function");
    const opts = looseOptions(options);

    const ttlMs = optionField(opts, "ttlMs", "ttl_ms");
    if (ttlMs === undefined) throw invalidInput("ttlMs is required");
    assertIntegerAtLeast(ttlMs, "ttlMs", 1);
    const staleMs = optionField(opts, "staleMs", "stale_ms");
    if (staleMs !== undefined) assertIntegerAtLeast(staleMs, "staleMs", 0);
    const leaseMs = optionField(opts, "leaseMs", "lease_ms") ?? DEFAULT_LEASE_MS;
    assertIntegerAtLeast(leaseMs, "leaseMs", 1);
    if (leaseMs > MAX_LEASE_MS) throw invalidInput(`leaseMs must be <= ${MAX_LEASE_MS}`);
    const waitTimeoutMs = optionField(opts, "waitTimeoutMs", "wait_timeout_ms") ?? DEFAULT_WAIT_TIMEOUT_MS;
    assertIntegerAtLeast(waitTimeoutMs, "waitTimeoutMs", 0);
    const allowStale = normalizeOptionalBoolean(optionField(opts, "allowStale", "allow_stale"), "allowStale") ?? false;
    if (opts.tags !== undefined) assertStringArray(opts.tags, "tags");
    if (opts.subjects !== undefined) assertStringArray(opts.subjects, "subjects");
    if (opts.persistence !== undefined && opts.persistence !== "auto" && opts.persistence !== "memory" && opts.persistence !== "disk") {
      throw invalidInput("persistence must be one of 'auto', 'memory', or 'disk'");
    }
    const contentType = normalizeContentType(optionField(opts, "contentType", "content_type"));
    const wireKey = normalizeKey(key);

    const deadline = Date.now() + (waitTimeoutMs);
    const remainingMs = (): number => Math.max(1, deadline - Date.now());
    let acquireAttempts = 0;
    let invalidLeaseRetries = 0;

    for (;;) {
      if (acquireAttempts > 0 && Date.now() >= deadline) throw timeoutError(waitTimeoutMs);
      acquireAttempts += 1;

      const lease = await this.acquireLease(namespace, wireKey, allowStale, leaseMs, remainingMs());

      if (lease.status === "hit") {
        return { state: lease.state, entry: lease.entry, loaded: false };
      }

      if (lease.status === "acquired") {
        // Never start a user loader once the wait deadline has elapsed.
        if (Date.now() >= deadline) {
          await this.releaseLeaseQuietly(lease.leaseId, 500);
          throw timeoutError(waitTimeoutMs);
        }

        let encoded: EncodedValue;
        try {
          encoded = encodeLoaderValue(await loader(), contentType);
        } catch (err) {
          await this.releaseLeaseQuietly(lease.leaseId, Math.min(remainingMs(), 2000));
          throw err;
        }

        if (Date.now() >= deadline) {
          await this.releaseLeaseQuietly(lease.leaseId, 500);
          throw timeoutError(waitTimeoutMs);
        }

        try {
          const result = await this.setEncoded(
            namespace,
            wireKey,
            encoded,
            {
              ttlMs,
              staleMs,
              tags: opts.tags,
              subjects: opts.subjects,
              provenance: opts.provenance,
              persistence: opts.persistence,
              leaseId: lease.leaseId,
            },
            remainingMs(),
          );
          return { state: "fresh", entry: new CacheEntry(encoded.bytes, result.entry), loaded: true };
        } catch (err) {
          if (err instanceof AgentCacheError && err.code === "lease_invalid") {
            // Bounded retries with small backoff; never spin in a tight loop.
            if (invalidLeaseRetries >= MAX_LEASE_INVALID_RETRIES) {
              throw err;
            }
            if (Date.now() >= deadline) {
              throw timeoutError(waitTimeoutMs, { cause: err });
            }
            const backoff = LEASE_INVALID_BACKOFF_MS[Math.min(invalidLeaseRetries, LEASE_INVALID_BACKOFF_MS.length - 1)];
            invalidLeaseRetries += 1;
            const delay = Math.min(backoff, Math.max(0, deadline - Date.now()));
            if (delay > 0) await sleep(delay);
            if (Date.now() >= deadline) throw timeoutError(waitTimeoutMs, { cause: err });
            continue;
          }
          if (err instanceof AgentCacheError && err.code === "timeout") {
            await this.releaseLeaseQuietly(lease.leaseId, 500);
            throw timeoutError(waitTimeoutMs, { cause: err });
          }
          await this.releaseLeaseQuietly(lease.leaseId, Math.min(remainingMs(), 2000));
          throw err;
        }
      }

      // status === "wait": sleep retry_after_ms but never past the deadline.
      const remaining = deadline - Date.now();
      if (remaining <= 0) throw timeoutError(waitTimeoutMs);
      const retryAfterMs = Number.isFinite(lease.retryAfterMs) ? lease.retryAfterMs : DEFAULT_RETRY_AFTER_MS;
      const delay = Math.min(Math.max(Math.trunc(retryAfterMs), 1), remaining);
      await sleep(delay);
    }
  }

  /**
   * Release a load lease explicitly. `getOrLoad` releases its own leases; this
   * method is for callers that use the lease endpoints directly.
   */
  async releaseLease(leaseId: string): Promise<ReleaseResult> {
    this.assertOpen();
    if (typeof leaseId !== "string" || leaseId === "") {
      throw invalidInput("leaseId must be a non-empty string");
    }
    const wire = await this.request<unknown>("POST", "/v1/lease/release", { lease_id: leaseId });
    if (!isRecord(wire)) throw invalidResponse("lease/release response must be a JSON object");
    return { released: wire.released === true };
  }

  /**
   * Close the client and clear cached discovery state. Later calls fail with
   * code `closed`. (`fetch` manages its own keep-alive sockets.)
   */
  close(): void {
    this.closed = true;
    this.resolved = undefined;
  }

  // ----- internals ---------------------------------------------------------

  private assertOpen(): void {
    if (this.closed) throw new AgentCacheError("closed", 0, "CacheClient is closed");
  }

  private homeDir(): string {
    if (this.explicitHome !== undefined) return this.explicitHome;
    const envHome = nonEmptyEnv("AGENTCACHE_HOME");
    if (envHome !== undefined) return envHome;
    return joinPath(homedir(), DEFAULT_HOME_DIR);
  }

  private readDaemonInfo(): DiscoveryRead {
    const file = joinPath(this.homeDir(), DAEMON_FILE);
    let text: string;
    try {
      text = readFileSync(file, "utf8");
    } catch (err) {
      const code =
        typeof err === "object" && err !== null && "code" in err ? (err as { code?: unknown }).code : undefined;
      return { status: code === "ENOENT" ? "missing" : "unreadable", file };
    }
    try {
      const parsed: unknown = JSON.parse(text);
      if (!isRecord(parsed)) return { status: "invalid", file };
      return { status: "ok", file, info: parsed };
    } catch {
      return { status: "invalid", file };
    }
  }

  private resolveConfig(forceRefresh = false): ResolvedConfig {
    if (!forceRefresh && this.resolved) return this.resolved;

    const envUrl = nonEmptyEnv("AGENTCACHE_URL");
    const urlSource: UrlSource =
      this.explicitBaseUrl !== undefined ? "explicit" : envUrl !== undefined ? "env" : "discovery";
    const envToken = nonEmptyEnv("AGENTCACHE_TOKEN");
    const directToken = this.explicitToken ?? envToken;

    let config: ResolvedConfig;

    if (urlSource !== "discovery") {
      // URL is explicit (option or AGENTCACHE_URL). Never mix another origin's token.
      const baseUrl = this.explicitBaseUrl ?? normalizeBaseUrl(envUrl);
      if (directToken !== undefined) {
        config = {
          baseUrl,
          token: directToken,
          urlSource,
          tokenSource: this.explicitToken !== undefined ? "explicit" : "env",
        };
      } else {
        const discovery = this.readDaemonInfo();
        const info = discovery.status === "ok" ? discovery.info : undefined;
        if (info && baseUrlsMatch(info.url, baseUrl)) {
          const fileToken = info.token;
          if (fileToken !== undefined && fileToken !== null && typeof fileToken !== "string") {
            throw new AgentCacheError(
              "invalid_response",
              0,
              `Daemon discovery file at ${discovery.file} has an invalid token field.`,
            );
          }
          if (typeof fileToken === "string" && fileToken !== "") {
            config = { baseUrl, token: fileToken, urlSource, tokenSource: "discovery" };
          } else {
            throw invalidInput("token is required when baseUrl is set explicitly (or set AGENTCACHE_TOKEN)");
          }
        } else {
          throw invalidInput("token is required when baseUrl is set explicitly (or set AGENTCACHE_TOKEN)");
        }
      }
    } else {
      // Home-discovered URL from <home>/daemon.json.
      const discovery = this.readDaemonInfo();
      const file = discovery.file;
      if (discovery.status === "invalid") {
        throw new AgentCacheError(
          "invalid_response",
          0,
          `Daemon discovery file at ${file} is not a valid JSON object.`,
        );
      }
      if (discovery.status === "unreadable") {
        throw new AgentCacheError("connection_error", 0, `Cannot read AgentCache daemon discovery file ${file}.`);
      }

      const info = discovery.status === "ok" ? discovery.info : undefined;
      const rawUrl = info?.url;
      if (typeof rawUrl !== "string" || rawUrl.trim() === "") {
        throw new AgentCacheError(
          "connection_error",
          0,
          `AgentCache daemon discovery file is missing or has no url: ${file}. ` +
            "Start the daemon with 'agentcache serve' or pass baseUrl.",
        );
      }
      const baseUrl = normalizeBaseUrl(rawUrl);

      let token: string | undefined = directToken;
      let tokenSource: TokenSource = directToken === undefined ? "none" : this.explicitToken !== undefined ? "explicit" : "env";
      if (token === undefined && info) {
        const fileToken = info.token;
        if (fileToken !== undefined && fileToken !== null && typeof fileToken !== "string") {
          throw new AgentCacheError(
            "invalid_response",
            0,
            `Daemon discovery file at ${file} has an invalid token field.`,
          );
        }
        if (typeof fileToken === "string" && fileToken !== "") {
          token = fileToken;
          tokenSource = "discovery";
        }
      }
      config = { baseUrl, token, urlSource, tokenSource };
    }

    this.resolved = config;
    return config;
  }

  private shouldRecoverDiscovery(config: ResolvedConfig, err: unknown): boolean {
    if (!(err instanceof AgentCacheError)) return false;
    if (config.urlSource !== "discovery") return false;
    if (err.code === "connection_error") return true;
    return err.code === "unauthorized" && err.status === 401 && config.tokenSource === "discovery";
  }

  private async request<T>(
    method: "GET" | "POST",
    pathname: string,
    body?: unknown,
    timeoutMsOverride?: number,
  ): Promise<T> {
    this.assertOpen();
    // Serialize before any fetch or discovery retry logic so local serialization
    // failures surface directly as invalid_input with no network traffic.
    const payload = body !== undefined ? stringifyJson(body, "Request body") : undefined;

    const config = this.resolveConfig();
    try {
      return await this.sendRequest<T>(method, pathname, payload, config, timeoutMsOverride);
    } catch (err) {
      if (!this.shouldRecoverDiscovery(config, err)) throw err;
      let fresh: ResolvedConfig;
      try {
        fresh = this.resolveConfig(true);
      } catch {
        throw err;
      }
      if (fresh.baseUrl === config.baseUrl && fresh.token === config.token) throw err;
      // URL or daemon.json token changed (daemon restarted): retry once.
      return this.sendRequest<T>(method, pathname, payload, fresh, timeoutMsOverride);
    }
  }

  private async sendRequest<T>(
    method: "GET" | "POST",
    pathname: string,
    payload: string | undefined,
    config: ResolvedConfig,
    timeoutMsOverride?: number,
  ): Promise<T> {
    this.assertOpen();
    const { baseUrl, token } = config;
    const headers: Record<string, string> = { accept: "application/json" };
    if (token) headers.authorization = `Bearer ${token}`;
    if (payload !== undefined) headers["content-type"] = "application/json";

    const init: RequestInit = {
      method,
      headers,
      redirect: "manual",
    };
    if (payload !== undefined) init.body = payload;

    const effectiveTimeoutMs = timeoutMsOverride !== undefined ? Math.max(1, Math.trunc(timeoutMsOverride)) : this.timeoutMs;
    const isBudgetTimeout = timeoutMsOverride !== undefined;
    if (effectiveTimeoutMs > 0) init.signal = AbortSignal.timeout(effectiveTimeoutMs);

    let response: Response;
    try {
      response = await fetch(`${baseUrl}${pathname}`, init);
    } catch (err) {
      const timedOut = isTimeoutException(err);
      if (timedOut && isBudgetTimeout) {
        throw new AgentCacheError("timeout", 0, `Request timed out after ${effectiveTimeoutMs} ms (getOrLoad budget)`, {
          cause: err,
        });
      }
      const detail = timedOut
        ? `request timed out after ${effectiveTimeoutMs} ms`
        : redactToken(describeFetchError(err), token);
      throw new AgentCacheError(
        "connection_error",
        0,
        redactToken(`Could not reach AgentCache daemon for ${method} ${pathname}: ${detail}`, token),
        { cause: err },
      );
    }

    let text: string;
    try {
      text = await response.text();
    } catch (err) {
      if (isTimeoutException(err) && isBudgetTimeout) {
        throw new AgentCacheError("timeout", 0, `Request timed out after ${effectiveTimeoutMs} ms (getOrLoad budget)`, {
          cause: err,
        });
      }
      throw new AgentCacheError(
        "connection_error",
        0,
        redactToken(
          `Failed to read the AgentCache daemon response for ${method} ${pathname}: ${errorMessage(err)}`,
          token,
        ),
        { cause: err },
      );
    }

    let data: unknown;
    let parsed = false;
    if (text.length > 0) {
      try {
        data = JSON.parse(text);
        parsed = true;
      } catch {
        parsed = false;
      }
    }

    if (!response.ok) {
      const errorObj = isRecord(data) && isRecord(data.error) ? data.error : undefined;
      const fallbackCode =
        response.status >= 300 && response.status < 400
          ? "invalid_response"
          : (HTTP_STATUS_FALLBACK_CODES[response.status] ?? "http_error");
      const code =
        typeof errorObj?.code === "string" && errorObj.code !== "" ? errorObj.code : fallbackCode;
      const rawMessage =
        typeof errorObj?.message === "string" && errorObj.message !== ""
          ? errorObj.message
          : `AgentCache request ${method} ${pathname} failed with HTTP ${response.status}`;
      const message = redactToken(rawMessage, token);
      throw new AgentCacheError(code, response.status, message);
    }
    if (!parsed) {
      const detail = text.length === 0 ? "an empty response" : "a non-JSON response";
      throw new AgentCacheError(
        "invalid_response",
        response.status,
        `AgentCache daemon returned ${detail} for ${method} ${pathname}`,
      );
    }
    return data as T;
  }

  private async setEncoded(
    namespace: string,
    key: KeyInput,
    encoded: EncodedValue,
    options: Record<string, unknown>,
    timeoutMsOverride?: number,
  ): Promise<SetResult> {
    const ttlMs = optionField(options, "ttlMs", "ttl_ms");
    if (ttlMs === undefined) throw invalidInput("ttlMs is required");
    assertIntegerAtLeast(ttlMs, "ttlMs", 1);
    const staleMs = optionField(options, "staleMs", "stale_ms");
    if (staleMs !== undefined) assertIntegerAtLeast(staleMs, "staleMs", 0);
    const tags = options.tags;
    if (tags !== undefined) assertStringArray(tags, "tags");
    const subjects = options.subjects;
    if (subjects !== undefined) assertStringArray(subjects, "subjects");
    const persistence = options.persistence;
    if (persistence !== undefined && persistence !== "auto" && persistence !== "memory" && persistence !== "disk") {
      throw invalidInput("persistence must be one of 'auto', 'memory', or 'disk'");
    }
    const leaseId = optionField(options, "leaseId", "lease_id");
    if (leaseId !== undefined && typeof leaseId !== "string") {
      throw invalidInput("leaseId must be a string");
    }
    const provenance = options.provenance !== undefined ? toWireProvenance(options.provenance) : undefined;

    const keySpec = normalizeKey(key);
    const body: Record<string, unknown> = {
      namespace,
      ...keySpec,
      value: encoded.base64,
      content_type: encoded.contentType,
      ttl_ms: ttlMs,
    };
    if (staleMs !== undefined) body.stale_ms = staleMs;
    if (tags !== undefined) body.tags = [...(tags as string[])];
    if (subjects !== undefined) body.subjects = [...(subjects as string[])];
    if (provenance !== undefined && Object.keys(provenance).length > 0) body.provenance = provenance;
    if (persistence !== undefined) body.persistence = persistence;
    if (leaseId !== undefined) body.lease_id = leaseId;

    const wire = await this.request<unknown>("POST", "/v1/set", body, timeoutMsOverride);
    if (!isRecord(wire)) throw invalidResponse("set response must be a JSON object");
    if (!isRecord(wire.entry)) throw invalidResponse("set response is missing entry metadata");
    const entry = parseWireMeta(wire.entry);
    return {
      stored: wire.stored === undefined ? true : wire.stored === true,
      persisted: typeof wire.persisted === "boolean" ? wire.persisted : entry.persisted,
      entry,
    };
  }

  private async acquireLease(
    namespace: string,
    wireKey: WireKey,
    allowStale: boolean,
    leaseMs: number,
    timeoutMsOverride?: number,
  ): Promise<LeaseAcquireResult> {
    const wire = await this.request<unknown>(
      "POST",
      "/v1/lease/acquire",
      {
        namespace,
        ...wireKey,
        allow_stale: allowStale,
        lease_ms: leaseMs,
      },
      timeoutMsOverride,
    );
    if (!isRecord(wire)) throw invalidResponse("lease/acquire response must be a JSON object");

    const status = wire.status;
    if (status === "hit") {
      const state = wire.state;
      if (state !== "fresh" && state !== "stale") {
        throw invalidResponse(`lease/acquire hit has unexpected state: ${String(state)}`);
      }
      if (!isRecord(wire.entry)) throw invalidResponse("lease/acquire hit response is missing entry");
      return { status: "hit", state, entry: parseWireEntry(wire.entry) };
    }
    if (status === "acquired") {
      if (typeof wire.lease_id !== "string" || wire.lease_id === "") {
        throw invalidResponse("lease/acquire acquired response is missing lease_id");
      }
      return {
        status: "acquired",
        leaseId: wire.lease_id,
        expiresAtMs: numberOr(wire.expires_at_ms, 0),
        generations: isRecord(wire.generations) ? (wire.generations as LeaseGenerations) : {},
      };
    }
    if (status === "wait") {
      return {
        status: "wait",
        retryAfterMs: numberOr(wire.retry_after_ms, DEFAULT_RETRY_AFTER_MS),
        expiresAtMs: numberOr(wire.expires_at_ms, 0),
      };
    }
    throw invalidResponse(`lease/acquire response has unexpected status: ${String(status)}`);
  }

  private async releaseLeaseQuietly(leaseId: string, timeoutMs?: number): Promise<void> {
    try {
      await this.request("POST", "/v1/lease/release", { lease_id: leaseId }, timeoutMs);
    } catch {
      // Best-effort cleanup; never mask the original loader or set error.
    }
  }
}
