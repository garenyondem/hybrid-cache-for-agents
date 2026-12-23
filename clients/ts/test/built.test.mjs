// Runs the client and live test suites against the compiled dist/index.js.
// Used by "npm run test:built" after "npm run build".

process.env.AGENTCACHE_TEST_TARGET = "dist";
await import("./client.test.mjs");
await import("./live.test.mjs");
