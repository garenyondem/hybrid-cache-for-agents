#!/usr/bin/env python3
"""Cache a research agent's tool result in AgentCache.

Start a daemon first (see examples/README.md), then run:

    python examples/python/tool_result_cache.py --home /path/to/agentcache-home

The script uses a local stand-in for a real documentation search tool.
"""

from __future__ import annotations

import argparse
from typing import Any

from agentcache import CacheClient

NAMESPACE = "tenant:acme/agent:research"
KEY_SCHEMA = "agent.tool.v1"
INDEX_VERSION = "docs-v1"
INDEX_TAG = f"index:{INDEX_VERSION}"

# Stand-in for a real retrieval service. The call counter makes cache hits visible.
FETCH_CALLS = 0
DOCS = {
    "hybrid cache": [
        {"id": "docs/caching-layers", "title": "Caching layers", "score": 0.91},
        {"id": "docs/single-flight", "title": "Single-flight loads", "score": 0.84},
    ],
    "retries": [
        {"id": "docs/retry-policy", "title": "Retry policy and budgets", "score": 0.88},
    ],
}


def normalize_query(query: str) -> str:
    return " ".join(query.split()).lower()


def search_docs(query: str, top_k: int) -> list[dict[str, Any]]:
    """Replace this function with your real tool call."""
    global FETCH_CALLS
    FETCH_CALLS += 1
    return DOCS.get(normalize_query(query), [])[:top_k]


def tool_key(query: str, top_k: int) -> dict[str, Any]:
    """Every input that can change the tool output belongs in the key."""
    return {
        "tool": "search_docs",
        "tool_version": "3.1.0",
        "args": {"query": normalize_query(query), "top_k": top_k},
        "index": INDEX_VERSION,
        "policy": "docs-allowlist-v1",
    }


def fetch_context(cache: CacheClient, query: str, top_k: int):
    components = tool_key(query, top_k)
    return cache.get_or_load(
        NAMESPACE,
        schema=KEY_SCHEMA,
        components=components,
        loader=lambda: {
            "query": query,
            "index": INDEX_VERSION,
            "results": search_docs(query, top_k),
        },
        ttl_ms=300_000,
        tags=["tool:search_docs", INDEX_TAG],
        provenance={
            "source": "tool:search_docs",
            "producer": "research-agent",
            "trust": "internal",
            "sensitivity": "internal",
        },
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--home",
        help="AgentCache home directory (default: AGENTCACHE_HOME or ~/.agentcache)",
    )
    args = parser.parse_args()

    with CacheClient(home=args.home) as cache:
        # Make the demo rerunnable: invalidate results written by an earlier run.
        cache.invalidate(NAMESPACE, [INDEX_TAG])

        def run(query: str, label: str) -> None:
            result = fetch_context(cache, query, 2)
            print(
                f"{label}: state={result.state} loaded={result.loaded} "
                f"loader_calls={FETCH_CALLS} results={len(result.entry.json['results'])}"
            )

        run("hybrid cache", "call 1")
        run("  Hybrid Cache  ", "call 2")

        # Simulate publishing an updated index: retire every result tagged with it.
        cache.invalidate(NAMESPACE, [INDEX_TAG])
        run("hybrid cache", "call 3 after tag invalidation")

        stats = cache.stats()
        print(
            "stats: "
            f"fresh_hits={stats['core']['fresh_hits']} "
            f"leases_acquired={stats['server']['leases_acquired']} "
            f"invalidates={stats['core']['invalidates']}"
        )


if __name__ == "__main__":
    main()
