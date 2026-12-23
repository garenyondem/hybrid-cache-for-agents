// Selects the SDK implementation under test. Default: native TypeScript source
// (Node 26 strips types). With AGENTCACHE_TEST_TARGET=dist: compiled dist output.

const target = process.env.AGENTCACHE_TEST_TARGET === "dist" ? "../dist/index.js" : "../src/index.ts";
const sdk = await import(target);

export const { AgentCacheError, CacheClient, CacheEntry, withContentType } = sdk;
