#!/usr/bin/env python3
"""Drive `agentcache mcp` over stdio with the modern 2026-07-28 MCP lifecycle.

Run from the repository after building agentcache:
    python examples/mcp/mcp_roundtrip.py

With no --home, the script uses a temporary home and removes it afterward.
The MCP server auto-starts a daemon for that home; the script stops the daemon
before exiting.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

PROTOCOL_VERSION = "2026-07-28"
META = {
    "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": {"name": "agentcache-example", "version": "0.1.0"},
}
NAMESPACE = "tenant:acme/agent:mcp-demo"


def find_binary(explicit: str | None) -> Path:
    name = "agentcache.exe" if sys.platform == "win32" else "agentcache"
    repo = Path(__file__).resolve().parents[2]
    candidates = [
        Path(explicit) if explicit else None,
        Path(os.environ["AGENTCACHE_BIN"]) if os.environ.get("AGENTCACHE_BIN") else None,
        repo / "target" / "release" / name,
        repo / "target" / "debug" / name,
    ]
    for candidate in candidates:
        if candidate is not None and candidate.is_file():
            return candidate
    raise SystemExit(
        "agentcache binary not found. Build it with `cargo build --release -p agentcache-cli` "
        "or set AGENTCACHE_BIN / pass --binary."
    )


def send(proc: subprocess.Popen[str], message: dict[str, Any]) -> None:
    assert proc.stdin is not None
    proc.stdin.write(json.dumps(message, separators=(",", ":")) + "\n")
    proc.stdin.flush()


def request(
    proc: subprocess.Popen[str], request_id: int, method: str, params: dict[str, Any] | None = None
) -> dict[str, Any]:
    payload = dict(params or {})
    payload["_meta"] = META
    send(proc, {"jsonrpc": "2.0", "id": request_id, "method": method, "params": payload})
    assert proc.stdout is not None
    while True:
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(f"MCP server closed stdout before answering {method}")
        message = json.loads(line)
        if message.get("id") == request_id:
            return message


def call_tool(
    proc: subprocess.Popen[str], request_id: int, name: str, arguments: dict[str, Any]
) -> dict[str, Any]:
    message = request(proc, request_id, "tools/call", {"name": name, "arguments": arguments})
    if "error" in message:
        raise RuntimeError(f"{name} failed: {message['error']}")
    result = message["result"]
    if result.get("isError"):
        text = " ".join(item.get("text", "") for item in result.get("content", []))
        raise RuntimeError(f"{name} returned a tool error: {text}")
    return result.get("structuredContent", {})


def stop_daemon(binary: Path, home: Path) -> None:
    if not (home / "daemon.json").exists():
        return
    subprocess.run(
        [str(binary), "stop", "--home", str(home)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=15,
        check=False,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", help="Path to the agentcache executable")
    parser.add_argument("--home", help="AgentCache home for the demo daemon")
    args = parser.parse_args()

    binary = find_binary(args.binary)
    if args.home:
        home = Path(args.home).resolve()
        home.mkdir(parents=True, exist_ok=True)
        cleanup = False
    else:
        home = Path(tempfile.mkdtemp(prefix="agentcache-mcp-demo-"))
        cleanup = True

    proc = subprocess.Popen(
        [str(binary), "mcp", "--home", str(home)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    try:
        discover = request(proc, 1, "server/discover", {})
        if "error" in discover:
            raise RuntimeError(f"server/discover failed: {discover['error']}")
        info = discover["result"]
        print(f"server: {info['_meta']['io.modelcontextprotocol/serverInfo']['name']} {info['supportedVersions']}")

        listing = request(proc, 2, "tools/list", {})
        print("tools:", ", ".join(tool["name"] for tool in listing["result"]["tools"]))

        components = {"question": "What is AgentCache?", "prompt_version": "demo-1"}
        stored = call_tool(
            proc,
            3,
            "cache_set",
            {
                "namespace": NAMESPACE,
                "schema": "agent.answer.v1",
                "components": components,
                "value": {"answer": "A local hybrid cache for agents.", "sources": ["README.md"]},
                "value_encoding": "json",
                "ttl_ms": 60_000,
                "tags": ["demo"],
                "provenance": {"source": "mcp-example", "trust": "internal"},
            },
        )
        print(f"cache_set: stored={stored['stored']} persisted={stored['persisted']}")

        fetched = call_tool(
            proc,
            4,
            "cache_get",
            {"namespace": NAMESPACE, "schema": "agent.answer.v1", "components": components},
        )
        raw = base64.b64decode(fetched["entry"]["value"])
        value = json.loads(raw)
        print(f"cache_get: state={fetched['state']} answer={value['answer']!r}")

        stats = call_tool(proc, 5, "cache_stats", {})
        print(f"cache_stats: disk_entries={stats['disk']['entries']}")
        return 0
    finally:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
            proc.wait(timeout=5)
        stop_daemon(binary, home)
        if cleanup:
            shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:  # noqa: BLE001 - demo entry point
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(1) from None
