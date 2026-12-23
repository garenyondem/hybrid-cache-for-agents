#!/usr/bin/env node
// Cache retrieval results for a RAG agent in AgentCache.
//
// Start a daemon first (see examples/README.md), then run:
//   node examples/typescript/retrieval_cache.mjs --home /path/to/agentcache-home
//
// In an application, import from "@agentcache/client". This repository example
// imports the built workspace package directly.

import { CacheClient } from "../../clients/ts/dist/index.js";

const NAMESPACE = "tenant:acme/agent:rag";
const INDEX_VERSION = "kb-2026-12";
const EMBEDDING_MODEL = "embed-small-v2";
const INDEX_TAG = `index:${INDEX_VERSION}`;

// Stand-in for a vector-store call. The counter makes cache hits visible.
let retrievalCalls = 0;
const CHUNKS = {
  "handbook/retries": {
    title: "Retries",
    text: "Retry only idempotent operations and keep a total deadline.",
  },
  "handbook/cache-stampede": {
    title: "Single-flight loads",
    text: "Only one loader should compute a missing key while other callers wait.",
  },
};

function retrieve(query, topK) {
  retrievalCalls += 1;
  const topic = query.toLowerCase().includes("cache") ? "cache" : "retry";
  const ids = topic === "cache"
    ? ["handbook/cache-stampede", "handbook/retries"]
    : ["handbook/retries"];
  return {
    query,
    index: INDEX_VERSION,
    embeddingModel: EMBEDDING_MODEL,
    chunks: ids.slice(0, topK).map((id) => ({ id, ...CHUNKS[id] })),
  };
}

function retrievalKey(query, topK) {
  // Include every input that can change retrieval output.
  return {
    schema: "agent.retrieval.v1",
    components: {
      tenant: "acme",
      collection: "handbook",
      index: INDEX_VERSION,
      embedding_model: EMBEDDING_MODEL,
      query: query.trim().toLowerCase(),
      top_k: topK,
    },
  };
}

async function getContext(client, query, topK) {
  const result = await client.getOrLoad(
    NAMESPACE,
    retrievalKey(query, topK),
    async () => retrieve(query, topK),
    {
      ttlMs: 120_000,
      staleMs: 30_000,
      tags: ["collection:handbook", INDEX_TAG],
      provenance: {
        source: "tool:retrieval",
        producer: "rag-agent",
        trust: "internal",
        sensitivity: "internal",
      },
    },
  );
  return { state: result.state, loaded: result.loaded, context: result.entry.json() };
}

function readHome(argv) {
  const index = argv.indexOf("--home");
  if (index === -1) return process.env.AGENTCACHE_HOME;
  const home = argv[index + 1];
  if (!home) throw new Error("--home requires a directory");
  return home;
}

async function main() {
  const home = readHome(process.argv.slice(2));
  const client = new CacheClient(home ? { home } : {});

  try {
    // Make the demo rerunnable: invalidate results written by an earlier run.
    await client.invalidate(NAMESPACE, [INDEX_TAG]);

    const first = await getContext(client, "How does the cache avoid a stampede?", 2);
    console.log(
      `call 1: state=${first.state} loaded=${first.loaded} ` +
        `retrieval_calls=${retrievalCalls} chunks=${first.context.chunks.length}`,
    );

    const second = await getContext(client, "  how does the cache avoid a stampede?  ", 2);
    console.log(
      `call 2: state=${second.state} loaded=${second.loaded} ` +
        `retrieval_calls=${retrievalCalls} chunks=${second.context.chunks.length}`,
    );

    // Simulate publishing a new index: retire every result tagged with it.
    await client.invalidate(NAMESPACE, [INDEX_TAG]);

    const third = await getContext(client, "How does the cache avoid a stampede?", 2);
    console.log(
      `call 3 after tag invalidation: state=${third.state} loaded=${third.loaded} ` +
        `retrieval_calls=${retrievalCalls} chunks=${third.context.chunks.length}`,
    );
  } finally {
    client.close();
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
