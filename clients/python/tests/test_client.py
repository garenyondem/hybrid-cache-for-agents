"""Unit tests for the AgentCache Python client using a stdlib mock server."""

from __future__ import annotations

import base64
import contextlib
import json
import math
import os
import socket
import tempfile
import threading
import time
import unittest
from collections.abc import Mapping
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

from agentcache import (
    AgentCacheError,
    CacheClient,
    Entry,
    EntryMeta,
    GetResult,
    Provenance,
    SetResult,
    StatsResult,
    resolve_home,
)
from agentcache.client import MAX_RESPONSE_BYTES

TOKEN = "test-token"
NOW_MS = 1_700_000_000_000


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def error_payload(code: str, message: str) -> dict:
    return {"error": {"code": code, "message": message}}


def meta_wire(
    value: bytes = b"",
    *,
    content_type: str | None = None,
    tags: list[str] | None = None,
    subjects: list[str] | None = None,
    provenance: dict | None = None,
    persisted: bool = True,
    fresh_until_ms: int = NOW_MS + 60_000,
    stale_until_ms: int | None = None,
) -> dict:
    if content_type is None:
        if isinstance(value, str):
            content_type = "text/plain; charset=utf-8"
        else:
            content_type = "application/octet-stream"
    data = {
        "content_type": content_type,
        "size_bytes": len(value),
        "created_at_ms": NOW_MS,
        "fresh_until_ms": fresh_until_ms,
        "stale_until_ms": stale_until_ms,
        "version": "0123456789abcdef0123456789abcdef",
        "checksum": "a" * 64,
        "tags": [] if tags is None else list(tags),
        "subjects": [] if subjects is None else list(subjects),
        "provenance": provenance,
        "persisted": persisted,
    }
    return data


def entry_wire(
    value: bytes = b"hello",
    *,
    content_type: str = "application/octet-stream",
    tags: list[str] | None = None,
    subjects: list[str] | None = None,
    provenance: dict | None = None,
    persisted: bool = True,
    fresh_until_ms: int = NOW_MS + 60_000,
    stale_until_ms: int | None = None,
) -> dict:
    data = meta_wire(
        value,
        content_type=content_type,
        tags=tags,
        subjects=subjects,
        provenance=provenance,
        persisted=persisted,
        fresh_until_ms=fresh_until_ms,
        stale_until_ms=stale_until_ms,
    )
    data["value"] = b64(value)
    return data


def acquired_response(
    lease_id: str = "lease-1", *, expires_at_ms: int | None = None
) -> dict:
    if expires_at_ms is None:
        expires_at_ms = int(time.time() * 1000) + 5_000
    return {
        "status": "acquired",
        "lease_id": lease_id,
        "expires_at_ms": expires_at_ms,
        "generations": {"ns": 0, "tags": {}, "subjects": {}},
    }


class RawHttpResponse:
    """Exact raw HTTP bytes for protocol-level mock responses."""

    def __init__(self, raw: bytes):
        self.raw = raw


class MockDaemon:
    """Route table + request recorder for the mock HTTP daemon."""

    def __init__(self, routes: dict | None = None, token: str | None = TOKEN):
        self.routes = routes or {}
        self.token = token
        self.requests: list[dict] = []
        self.lock = threading.Lock()
        self.connection_count = 0
        self.close_idle_after_response = False

    def handle(self, method: str, path: str, body):
        key = (method, path)
        if key not in self.routes:
            return 404, error_payload("not_found", f"unexpected {method} {path}")
        handler = self.routes[key]
        if isinstance(handler, list):
            with self.lock:
                item = handler.pop(0) if len(handler) > 1 else handler[0]
        else:
            item = handler
        if callable(item):
            result = item(body)
        else:
            result = item
        if isinstance(result, RawHttpResponse):
            return result
        if (
            isinstance(result, tuple)
            and len(result) in (2, 3)
            and isinstance(result[0], int)
        ):
            return result
        return 200, result


class _MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):  # noqa: A002 - silence test server
        pass

    def do_GET(self):  # noqa: N802
        self._dispatch()

    def do_POST(self):  # noqa: N802
        self._dispatch()

    def _dispatch(self):
        daemon: MockDaemon = self.server.daemon  # type: ignore[attr-defined]
        close_idle_after = daemon.close_idle_after_response
        length_header = self.headers.get("Content-Length")
        length = int(length_header) if length_header else 0
        raw = self.rfile.read(length) if length > 0 else b""
        body = None
        if raw:
            try:
                body = json.loads(raw.decode("utf-8"))
            except Exception:
                body = raw
        record = {
            "method": self.command,
            "path": self.path,
            "headers": {key.lower(): value for key, value in self.headers.items()},
            "body": body,
            "raw_body": raw,
            "peer_port": self.client_address[1],
        }
        with daemon.lock:
            daemon.requests.append(record)

        if daemon.token is not None:
            expected = f"Bearer {daemon.token}"
            if self.headers.get("Authorization") != expected:
                self._send(401, error_payload("unauthorized", "missing or invalid token"))
                return
        try:
            result = daemon.handle(self.command, self.path, body)
        except Exception as exc:  # pragma: no cover - defensive mock path
            self._send(500, error_payload("internal", f"mock failure: {exc}"))
            return
        if isinstance(result, RawHttpResponse):
            self._send_raw(result)
            return
        status, payload = result[0], result[1]
        extra_headers = result[2] if len(result) > 2 else {}
        self._send(status, payload, extra_headers)
        if close_idle_after:
            # Close the socket after responding WITHOUT sending Connection: close,
            # simulating a server that drops an idle keep-alive connection.
            self.close_connection = True

    def _send_raw(self, response: RawHttpResponse):
        try:
            self.wfile.write(response.raw)
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
            pass
        self.close_connection = True

    def _send(self, status: int, payload, extra_headers: dict | None = None):
        if isinstance(payload, (bytes, bytearray)):
            data = bytes(payload)
        else:
            data = json.dumps(payload).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            for key, value in (extra_headers or {}).items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
            # The client may have timed out and closed the socket.
            pass


class _CountingHTTPServer(ThreadingHTTPServer):
    daemon_threads = True

    def get_request(self):
        sock, addr = super().get_request()
        daemon: MockDaemon = self.daemon  # type: ignore[attr-defined]
        with daemon.lock:
            daemon.connection_count += 1
        return sock, addr

    def handle_error(self, request, client_address):
        # Client disconnects/timeouts during mock tests are expected.
        pass


def _start_server(daemon: MockDaemon, handler_cls=_MockHandler, address_family=socket.AF_INET):
    server_cls = type(
        "BoundMockHTTPServer",
        (_CountingHTTPServer,),
        {"address_family": address_family},
    )
    server = server_cls(("127.0.0.1", 0) if address_family == socket.AF_INET else ("::1", 0), handler_cls)
    server.daemon = daemon  # type: ignore[attr-defined]
    server.daemon_threads = True
    thread = threading.Thread(
        target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
    )
    thread.start()
    host = "127.0.0.1" if address_family == socket.AF_INET else "[::1]"
    url = f"http://{host}:{server.server_address[1]}"
    return server, thread, url


@contextlib.contextmanager
def running_mock(routes: dict | None = None, token: str | None = TOKEN):
    daemon = MockDaemon(routes=routes, token=token)
    server, thread, url = _start_server(daemon)
    try:
        yield daemon, url
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


def requests_for(daemon: MockDaemon, path: str) -> list[dict]:
    return [request for request in daemon.requests if request["path"] == path]


class ClientTestBase(unittest.TestCase):
    def setUp(self):
        # Keep unit tests hermetic against ambient AGENTCACHE_URL/AGENTCACHE_TOKEN.
        self._env_patcher = mock.patch.dict(os.environ, {}, clear=False)
        self._env_patcher.start()
        self.addCleanup(self._env_patcher.stop)
        for key in ("AGENTCACHE_URL", "AGENTCACHE_TOKEN"):
            os.environ.pop(key, None)
        self._home_tmp = tempfile.TemporaryDirectory(prefix="agentcache-test-")
        self.addCleanup(self._home_tmp.cleanup)
        self.home = Path(self._home_tmp.name)

    def make_client(self, url: str, token: str | None = TOKEN, **kwargs) -> CacheClient:
        client = CacheClient(
            base_url=url, token=token, home=kwargs.pop("home", self.home), **kwargs
        )
        self.addCleanup(client.close)
        return client

    def assertInvalidInput(self, fn, *args, **kwargs) -> AgentCacheError:
        with self.assertRaises(AgentCacheError) as ctx:
            fn(*args, **kwargs)
        err = ctx.exception
        self.assertEqual(err.code, "invalid_input")
        self.assertEqual(err.status, 0)
        self.assertIsInstance(err.status, int)
        self.assertNotIn("expected u64", str(err))
        return err


class SetTests(ClientTestBase):
    def test_set_request_shape_and_metadata(self):
        value = b"\x00hello\xff"
        meta = meta_wire(
            value,
            content_type="application/custom",
            tags=["tag-a", "tag-b"],
            subjects=["user:1"],
            provenance={"source": "unit", "trust": "trusted"},
            persisted=True,
        )
        routes = {("POST", "/v1/set"): (200, {"stored": True, "persisted": True, "entry": meta})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.set(
                "tenant:acme",
                "my-key",
                value,
                60000,
                content_type="application/custom",
                stale_ms=5000,
                tags=["tag-a", "tag-b"],
                subjects=["user:1"],
                provenance={"source": "unit", "trust": "trusted"},
                persistence="disk",
            )
            self.assertEqual(len(daemon.requests), 1)
            request = daemon.requests[0]
            self.assertEqual(request["method"], "POST")
            self.assertEqual(request["path"], "/v1/set")
            self.assertEqual(request["headers"]["authorization"], f"Bearer {TOKEN}")
            self.assertEqual(request["headers"]["content-type"], "application/json")
            body = request["body"]
            self.assertEqual(body["namespace"], "tenant:acme")
            self.assertEqual(body["key"], "my-key")
            self.assertEqual(base64.b64decode(body["value"]), value)
            self.assertEqual(body["content_type"], "application/custom")
            self.assertEqual(body["ttl_ms"], 60000)
            self.assertEqual(body["stale_ms"], 5000)
            self.assertEqual(body["tags"], ["tag-a", "tag-b"])
            self.assertEqual(body["subjects"], ["user:1"])
            self.assertEqual(
                body["provenance"], {"source": "unit", "trust": "trusted"}
            )
            self.assertEqual(body["persistence"], "disk")
            for absent in ("schema", "components", "lease_id"):
                self.assertNotIn(absent, body)

            self.assertTrue(result.stored)
            self.assertTrue(result.persisted)
            self.assertTrue(result["stored"])
            self.assertIsInstance(result.entry, EntryMeta)
            self.assertEqual(result.entry.content_type, "application/custom")
            self.assertEqual(result.entry.tags, ["tag-a", "tag-b"])
            self.assertEqual(result.entry.provenance.trust, "trusted")
            self.assertIsNone(result.entry.provenance.producer)
            self.assertTrue(result.entry.persisted)
            self.assertEqual(result.entry.version, "0123456789abcdef0123456789abcdef")
            self.assertIsInstance(result.to_dict()["entry"], dict)
            self.assertIsInstance(result.to_wire()["entry"], dict)
            json.dumps(result.to_dict())
            json.dumps(result.to_wire())

    def test_set_canonical_key_and_value_conversions(self):
        canonical_meta = meta_wire(b'{"q":1}', content_type="application/json")
        routes = {
            ("POST", "/v1/set"): [
                (200, {"stored": True, "persisted": False, "entry": canonical_meta}),
                (
                    200,
                    {
                        "stored": True,
                        "persisted": False,
                        "entry": meta_wire(
                            b"hello", content_type="text/plain; charset=utf-8"
                        ),
                    },
                ),
            ]
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            client.set(
                "ns",
                value={"q": 1},
                ttl_ms=1000,
                schema="rag.v1",
                components={"query": "hello", "n": 1},
                persistence="auto",
            )
            first = daemon.requests[0]["body"]
            self.assertEqual(first["schema"], "rag.v1")
            self.assertEqual(first["components"], {"query": "hello", "n": 1})
            self.assertNotIn("key", first)
            self.assertEqual(first["content_type"], "application/json")
            self.assertEqual(base64.b64decode(first["value"]), b'{"q":1}')
            self.assertEqual(first["persistence"], "auto")
            self.assertNotIn("stale_ms", first)
            self.assertNotIn("tags", first)
            self.assertNotIn("subjects", first)
            self.assertNotIn("provenance", first)

            client.set("ns", "raw-key", "hello", 1000)
            second = daemon.requests[1]["body"]
            self.assertEqual(second["key"], "raw-key")
            self.assertNotIn("schema", second)
            self.assertNotIn("components", second)
            self.assertEqual(second["content_type"], "text/plain; charset=utf-8")
            self.assertEqual(base64.b64decode(second["value"]), b"hello")

            count = len(daemon.requests)
            self.assertInvalidInput(
                client.set, "ns", "raw", b"x", 1000, schema="rag.v1"
            )
            self.assertInvalidInput(
                client.set, "ns", "raw", b"x", 1000, components={"x": 1}
            )
            self.assertInvalidInput(client.set, "ns", "raw", value=b"x")
            self.assertInvalidInput(
                client.set, "ns", "raw", value=_Missing(), ttl_ms=1000
            )
            self.assertEqual(len(daemon.requests), count)

    def test_set_provenance_object_and_validation(self):
        meta = meta_wire(b"x")
        routes = {("POST", "/v1/set"): (200, {"stored": True, "persisted": True, "entry": meta})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            provenance = Provenance(
                source="tool",
                producer="agent",
                uri="https://example.invalid/doc",
                retrieved_at_ms=123,
                trust="internal",
                sensitivity="confidential",
            )
            client.set("ns", "k", b"x", 1000, provenance=provenance)
            body = daemon.requests[0]["body"]
            self.assertEqual(
                body["provenance"],
                {
                    "source": "tool",
                    "producer": "agent",
                    "uri": "https://example.invalid/doc",
                    "retrieved_at_ms": 123,
                    "trust": "internal",
                    "sensitivity": "confidential",
                },
            )
            self.assertInvalidInput(
                client.set, "ns", "k", b"x", 1000, provenance={"unknown": "field"}
            )
            self.assertInvalidInput(
                client.set, "ns", "k", b"x", 1000, provenance=42
            )
            self.assertInvalidInput(
                client.set,
                "ns",
                "k",
                b"x",
                1000,
                provenance={"retrieved_at_ms": "soon"},
            )


class _Missing:
    """Sentinel object that JSON cannot serialize."""

    pass


class GetTests(ClientTestBase):
    def test_get_miss_hit_and_stale(self):
        json_value = b'{"answer": 42}'
        routes = {
            ("POST", "/v1/get"): [
                (200, {"state": "miss"}),
                (
                    200,
                    {
                        "state": "fresh",
                        "entry": entry_wire(
                            json_value,
                            content_type="application/json",
                            tags=["t1"],
                            subjects=["s1"],
                            provenance={"source": "test", "trust": "unverified"},
                        ),
                    },
                ),
                (
                    200,
                    {
                        "state": "stale",
                        "entry": entry_wire(
                            b"stale-value",
                            content_type="text/plain; charset=utf-8",
                            fresh_until_ms=NOW_MS - 1000,
                            stale_until_ms=NOW_MS + 5000,
                        ),
                    },
                ),
            ]
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)

            miss = client.get("ns", "k")
            self.assertEqual(miss.state, "miss")
            self.assertFalse(miss.hit)
            self.assertFalse(miss.loaded)
            self.assertIsNone(miss.entry)
            self.assertEqual(miss["state"], "miss")
            self.assertIsNone(miss["entry"])
            self.assertFalse(miss["loaded"])
            self.assertIsNone(miss.value)
            self.assertIsNone(miss.text)
            self.assertIsNone(miss.json)

            hit = client.get("ns", "k2")
            self.assertEqual(hit.state, "fresh")
            self.assertTrue(hit.hit)
            self.assertFalse(hit.loaded)
            self.assertEqual(hit["state"], "fresh")
            entry = hit.entry
            self.assertIsInstance(entry, Entry)
            self.assertEqual(entry.value, json_value)
            self.assertEqual(entry.bytes, json_value)
            self.assertEqual(entry.text, json_value.decode())
            self.assertEqual(entry.json, {"answer": 42})
            self.assertEqual(hit.value, json_value)
            self.assertEqual(hit.text, json_value.decode())
            self.assertEqual(hit.json, {"answer": 42})
            self.assertEqual(entry.content_type, "application/json")
            self.assertEqual(entry.tags, ["t1"])
            self.assertEqual(entry.subjects, ["s1"])
            self.assertIsNone(entry.stale_until_ms)
            self.assertEqual(entry.provenance.source, "test")
            self.assertEqual(entry.provenance.trust, "unverified")
            self.assertEqual(entry.provenance.sensitivity, "internal")
            self.assertEqual(entry["tags"], ["t1"])
            self.assertEqual(entry["value"], json_value)
            self.assertEqual(entry.get("content_type"), "application/json")
            self.assertEqual(entry.get("missing", "default"), "default")
            self.assertEqual(dict(entry)["value"], json_value)
            self.assertEqual(Entry.from_wire(entry.to_wire()), entry)
            self.assertEqual(entry.to_wire()["value"], b64(json_value))
            self.assertEqual(entry.to_dict()["value"], json_value)
            # Recursive serialization helpers are JSON-safe on results.
            json.dumps(entry.to_wire())
            json.dumps(hit.to_wire())
            json.dumps(hit.to_dict())
            json.dumps(miss.to_wire())
            json.dumps(miss.to_dict())
            self.assertIsInstance(hit.to_dict()["entry"], dict)
            self.assertIsInstance(hit.to_dict()["entry"]["provenance"], dict)
            self.assertEqual(hit.to_wire()["entry"]["value"], b64(json_value))

            stale = client.get("ns", "k3", allow_stale=True)
            self.assertEqual(stale.state, "stale")
            self.assertTrue(stale.hit)
            self.assertFalse(stale.loaded)
            self.assertEqual(stale.entry.text, "stale-value")
            self.assertEqual(stale.entry.stale_until_ms, NOW_MS + 5000)

            bodies = [request["body"] for request in daemon.requests]
            self.assertEqual(
                bodies[0], {"namespace": "ns", "key": "k", "allow_stale": False}
            )
            self.assertEqual(
                bodies[1], {"namespace": "ns", "key": "k2", "allow_stale": False}
            )
            self.assertEqual(
                bodies[2], {"namespace": "ns", "key": "k3", "allow_stale": True}
            )
            for request in daemon.requests:
                self.assertEqual(request["headers"]["authorization"], f"Bearer {TOKEN}")

    def test_get_canonical_key_and_key_exclusivity(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get(
                "ns", schema="rag.v1", components={"query": "hello", "flags": [1, 2]}
            )
            self.assertEqual(result.state, "miss")
            body = daemon.requests[0]["body"]
            self.assertEqual(body["schema"], "rag.v1")
            self.assertEqual(body["components"], {"query": "hello", "flags": [1, 2]})
            self.assertNotIn("key", body)

            client.get("ns", schema="rag.null", components=None)
            body = daemon.requests[1]["body"]
            self.assertIn("components", body)
            self.assertIsNone(body["components"])
            self.assertEqual(body["schema"], "rag.null")
            self.assertNotIn("key", body)

            count = len(daemon.requests)
            self.assertInvalidInput(client.get, "ns")
            self.assertInvalidInput(client.get, "ns", "raw", schema="rag.v1")
            self.assertInvalidInput(client.get, "ns", "raw", components={"x": 1})
            self.assertEqual(len(daemon.requests), count)

    def test_get_result_missing_entry_is_a_miss(self):
        self.assertEqual(GetResult.from_wire({"state": "stale"}), GetResult("miss", None))
        self.assertEqual(
            GetResult.from_wire({"state": "fresh", "entry": None}),
            GetResult("miss", None),
        )
        with self.assertRaises(ValueError):
            GetResult.from_wire({"state": "bogus"})

    def test_get_result_dict_like_and_mapping(self):
        result = GetResult("miss", None)
        self.assertFalse(result.hit)
        self.assertFalse(result.loaded)
        self.assertIsInstance(result, Mapping)
        self.assertEqual(result["state"], "miss")
        self.assertEqual(
            dict(result), {"state": "miss", "entry": None, "loaded": False}
        )
        self.assertEqual(set(result.keys()), {"state", "entry", "loaded"})
        self.assertEqual(result.get("missing", 5), 5)
        entry = Entry(value=b"abc", content_type="text/plain")
        result = GetResult("fresh", entry)
        self.assertTrue(result.hit)
        self.assertEqual(result.bytes, b"abc")
        self.assertEqual(result.text, "abc")
        self.assertFalse(result.loaded)


class LocalValidationTests(ClientTestBase):
    def test_schema_requires_explicit_components(self):
        routes = {
            ("POST", "/v1/get"): (200, {"state": "miss"}),
            ("POST", "/v1/set"): (
                200,
                {"stored": True, "persisted": True, "entry": meta_wire(b"v")},
            ),
            ("POST", "/v1/delete"): (200, {"deleted": True}),
            ("POST", "/v1/lease/acquire"): (
                200,
                {"status": "hit", "state": "fresh", "entry": entry_wire(b"v")},
            ),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            for fn in (
                lambda: client.get("ns", schema="qa.v1"),
                lambda: client.set("ns", schema="qa.v1", value="v", ttl_ms=1000),
                lambda: client.delete("ns", schema="qa.v1"),
                lambda: client.get_or_load(
                    "ns", schema="qa.v1", loader=lambda: "v", ttl_ms=1000
                ),
            ):
                err = self.assertInvalidInput(fn)
                self.assertIn(
                    "components is required when schema is given "
                    "(pass components=None explicitly for JSON null)",
                    err.message,
                )
            self.assertEqual(daemon.requests, [])

            # components=None passed explicitly with schema is valid JSON null.
            client.get("ns", schema="qa.v1", components=None)
            client.set("ns", schema="qa.v1", components=None, value="v", ttl_ms=1000)
            client.delete("ns", schema="qa.v1", components=None)
            client.get_or_load(
                "ns",
                schema="qa.v1",
                components=None,
                loader=lambda: "v",
                ttl_ms=1000,
            )
            bodies = [r["body"] for r in daemon.requests]
            self.assertEqual(len(bodies), 4)
            for body in bodies:
                self.assertIn("components", body)
                self.assertIsNone(body["components"])
                self.assertEqual(body["schema"], "qa.v1")
            lease_body = [
                r["body"]
                for r in daemon.requests
                if r["path"] == "/v1/lease/acquire"
            ][0]
            self.assertIsNone(lease_body["components"])

    def test_key_and_namespace_local_validation(self):
        routes = {
            ("POST", "/v1/get"): (200, {"state": "miss"}),
            ("POST", "/v1/delete"): (200, {"deleted": True}),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            for bad_call in (
                lambda: client.get("ns", components={"a": 1}),
                lambda: client.get("ns", "k", schema="s", components={"a": 1}),
                lambda: client.get("ns", ""),
                lambda: client.get("ns", "a" * 1025),
                lambda: client.get("ns", "é" * 513),  # 1026 UTF-8 bytes
                lambda: client.get("ns", 123),
                lambda: client.get("", "k"),
                lambda: client.get(None, "k"),
                lambda: client.get(42, "k"),
                lambda: client.delete("ns", ""),
                lambda: client.delete("", "k"),
            ):
                self.assertInvalidInput(bad_call)
            self.assertEqual(daemon.requests, [])

            # Boundary: 1024 UTF-8 bytes is valid.
            key_1024 = "é" * 512
            self.assertEqual(len(key_1024.encode("utf-8")), 1024)
            client.get("ns", key_1024)
            client.get("ns", "a" * 1024)
            self.assertEqual(len(daemon.requests), 2)
            self.assertEqual(daemon.requests[0]["body"]["key"], key_1024)

    def test_ttl_ms_validated_locally_without_serde_leak(self):
        meta = meta_wire(b"v")
        routes = {
            ("POST", "/v1/set"): (200, {"stored": True, "persisted": True, "entry": meta}),
            ("POST", "/v1/lease/acquire"): (
                200,
                {"status": "hit", "state": "fresh", "entry": entry_wire(b"v")},
            ),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            for bad_ttl in (0, -1, True, False, "100", 1.5, None, float("nan")):
                err1 = self.assertInvalidInput(
                    client.set, "ns", "k", "v", bad_ttl
                )
                self.assertIn("ttl_ms must be an integer >= 1", err1.message)
                err2 = self.assertInvalidInput(
                    client.get_or_load, "ns", "k", lambda: "v", bad_ttl
                )
                self.assertIn("ttl_ms must be an integer >= 1", err2.message)
            self.assertEqual(daemon.requests, [])

            client.set("ns", "k", "v", 1)
            client.get_or_load("ns", "k", lambda: "v", 1)
            self.assertEqual(len(daemon.requests), 2)

    def test_invalidate_empty_tags_and_nan_values_rejected_locally(self):
        meta = meta_wire(b"v")
        routes = {
            ("POST", "/v1/set"): (200, {"stored": True, "persisted": True, "entry": meta}),
            ("POST", "/v1/get"): (200, {"state": "miss"}),
            ("POST", "/v1/invalidate"): (200, {"generations": {}}),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            self.assertInvalidInput(client.invalidate, "ns", [])
            self.assertInvalidInput(client.invalidate, "ns", None)
            self.assertInvalidInput(client.invalidate, "", ["a"])
            for bad_value in (
                float("nan"),
                float("inf"),
                float("-inf"),
                {"nested": [float("nan")]},
            ):
                self.assertInvalidInput(
                    client.set, "ns", "k", bad_value, 1000
                )
            # Non-finite floats inside canonical components are also rejected locally.
            self.assertInvalidInput(
                client.get, "ns", schema="s.v1", components={"x": math.nan}
            )
            self.assertEqual(daemon.requests, [])


class OtherOperationsTests(ClientTestBase):
    def test_delete_invalidate_erase_prune_stats(self):
        def erase_handler(body):
            return 200, {"erased_entries": 3 if body.get("all") else 2}

        routes = {
            ("POST", "/v1/delete"): [
                (200, {"deleted": True}),
                (200, {"deleted": False}),
                (200, {"deleted": False}),
            ],
            ("POST", "/v1/invalidate"): (
                200,
                {"generations": {"tag-a": 1, "tag-b": 2}},
            ),
            ("POST", "/v1/erase"): erase_handler,
            ("POST", "/v1/prune"): (200, {"erased_entries": 4}),
            ("GET", "/v1/stats"): (
                200,
                {
                    "core": {"gets": 5, "sets": 2},
                    "disk": {"entries": 2, "engine": "sqlite"},
                    "server": {"lease_waits": 1},
                },
            ),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)

            deleted = client.delete("ns", "k", expected_version="v1")
            self.assertTrue(deleted.deleted)
            self.assertTrue(deleted["deleted"])
            self.assertEqual(
                daemon.requests[-1]["body"],
                {"namespace": "ns", "key": "k", "expected_version": "v1"},
            )

            deleted2 = client.delete("ns", schema="rag.v1", components={"q": "x"})
            self.assertFalse(deleted2.deleted)
            body = daemon.requests[-1]["body"]
            self.assertEqual(body["schema"], "rag.v1")
            self.assertEqual(body["components"], {"q": "x"})
            self.assertNotIn("key", body)
            self.assertNotIn("expected_version", body)

            invalidated = client.invalidate("ns", ["tag-a", "tag-b"])
            self.assertEqual(invalidated.generations, {"tag-a": 1, "tag-b": 2})
            self.assertEqual(invalidated["generations"], {"tag-a": 1, "tag-b": 2})
            self.assertEqual(
                daemon.requests[-1]["body"],
                {"namespace": "ns", "tags": ["tag-a", "tag-b"]},
            )
            json.dumps(invalidated.to_wire())
            json.dumps(invalidated.to_dict())

            erased_all = client.erase("ns", all=True)
            self.assertEqual(erased_all.erased_entries, 3)
            self.assertEqual(erased_all["erased_entries"], 3)
            body = daemon.requests[-1]["body"]
            self.assertEqual(body, {"namespace": "ns", "all": True})
            self.assertNotIn("subjects", body)

            erased_subjects = client.erase("ns", subjects=["s1", "s2"])
            self.assertEqual(erased_subjects.erased_entries, 2)
            body = daemon.requests[-1]["body"]
            self.assertEqual(body, {"namespace": "ns", "subjects": ["s1", "s2"]})
            self.assertNotIn("all", body)

            count = len(daemon.requests)
            self.assertInvalidInput(client.erase, "ns")
            self.assertInvalidInput(client.erase, "ns", all=True, subjects=["s1"])
            self.assertInvalidInput(client.erase, "ns", subjects=[])
            self.assertEqual(len(daemon.requests), count)

            pruned = client.prune()
            self.assertEqual(pruned.erased_entries, 4)
            self.assertEqual(pruned["erased_entries"], 4)
            prune_request = daemon.requests[-1]
            self.assertEqual(prune_request["method"], "POST")
            self.assertEqual(prune_request["path"], "/v1/prune")
            self.assertEqual(prune_request["body"], {})

            stats = client.stats()
            self.assertIsInstance(stats, StatsResult)
            self.assertIsInstance(stats, dict)
            self.assertEqual(stats["core"]["gets"], 5)
            self.assertEqual(stats.core, {"gets": 5, "sets": 2})
            self.assertEqual(stats.disk["engine"], "sqlite")
            self.assertEqual(stats.server, {"lease_waits": 1})
            self.assertEqual(stats.to_dict(), dict(stats))
            json.dumps(stats.to_wire())
            stats_request = daemon.requests[-1]
            self.assertEqual(stats_request["method"], "GET")
            self.assertEqual(stats_request["path"], "/v1/stats")
            self.assertEqual(stats_request["raw_body"], b"")

    def test_invalidate_accepts_single_tag_string(self):
        routes = {("POST", "/v1/invalidate"): (200, {"generations": {"one": 1}})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            client.invalidate("ns", "one")
            self.assertEqual(
                daemon.requests[0]["body"], {"namespace": "ns", "tags": ["one"]}
            )


class TransportTests(ClientTestBase):
    def test_keep_alive_reuses_single_tcp_connection(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            for i in range(10):
                result = client.get("ns", f"k{i}")
                self.assertEqual(result.state, "miss")
            self.assertEqual(len(daemon.requests), 10)
            self.assertEqual(daemon.connection_count, 1)
            peer_ports = {r["peer_port"] for r in daemon.requests}
            self.assertEqual(len(peer_ports), 1)

    def test_concurrent_calls_from_threads_are_safe(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            errors = []

            def worker(n):
                try:
                    for i in range(5):
                        r = client.get("ns", f"w{n}-{i}")
                        assert r.state == "miss"
                except Exception as exc:  # pragma: no cover - failure diagnostic
                    errors.append(exc)

            threads = [threading.Thread(target=worker, args=(n,)) for n in range(8)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=10)
            self.assertEqual(errors, [])
            self.assertEqual(len(daemon.requests), 40)
            expected_keys = {f"w{n}-{i}" for n in range(8) for i in range(5)}
            self.assertEqual({r["body"]["key"] for r in daemon.requests}, expected_keys)

    def test_stale_idle_connection_reconnects_once(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            daemon.close_idle_after_response = True
            client = self.make_client(url)
            # Server closes socket after first response WITHOUT Connection: close.
            self.assertEqual(client.get("ns", "k1").state, "miss")
            daemon.close_idle_after_response = False
            time.sleep(0.05)
            # Next call reuses stale socket, reconnects once on fresh HTTPConnection.
            self.assertEqual(client.get("ns", "k2").state, "miss")
            # Subsequent calls reuse the new keep-alive connection.
            self.assertEqual(client.get("ns", "k3").state, "miss")
            self.assertEqual(daemon.connection_count, 2)
            peer_ports = {r["peer_port"] for r in daemon.requests[1:]}
            self.assertEqual(len(peer_ports), 1)

    def test_connection_close_header_reconnects_cleanly(self):
        routes = {
            ("POST", "/v1/get"): (
                200,
                {"state": "miss"},
                {"Connection": "close"},
            )
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            for _ in range(3):
                self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(daemon.connection_count, 3)

    def test_close_closes_connection_and_blocks_further_use(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            client.get("ns", "k")
            conn = client._conn
            self.assertIsNotNone(conn)
            self.assertIsNotNone(conn.sock)
            client.close()
            self.assertIsNone(client._conn)
            self.assertTrue(client._closed)
            client.close()  # idempotent
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "closed")
            self.assertEqual(ctx.exception.status, 0)
            self.assertEqual(len(daemon.requests), 1)

    def test_chunked_keep_alive_responses_reuse_connection(self):
        body = b'{"state":"miss"}'
        chunk = f"{len(body):x}\r\n".encode("ascii") + body + b"\r\n0\r\n\r\n"
        raw = (
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/json\r\n"
            b"Transfer-Encoding: chunked\r\n"
            b"\r\n" + chunk
        )

        class _ChunkHandler(_MockHandler):
            def _dispatch(self):
                # Consume the request body so keep-alive framing stays aligned.
                length_header = self.headers.get("Content-Length")
                length = int(length_header) if length_header else 0
                body_bytes = self.rfile.read(length) if length > 0 else b""
                daemon: MockDaemon = self.server.daemon  # type: ignore[attr-defined]
                with daemon.lock:
                    daemon.requests.append(
                        {"path": self.path, "raw_body": body_bytes, "body": json.loads(body_bytes)}
                    )
                self.wfile.write(raw)
                self.wfile.flush()

        daemon = MockDaemon(routes={}, token=TOKEN)
        server, thread, url = _start_server(daemon, handler_cls=_ChunkHandler)
        try:
            client = self.make_client(url)
            for _ in range(4):
                self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(daemon.connection_count, 1)
            self.assertEqual(len(daemon.requests), 4)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_localhost_base_url_connects(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (daemon, url):
            port = url.rsplit(":", 1)[1]
            client = self.make_client(f"http://localhost:{port}")
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(daemon.connection_count, 1)

    def test_redirect_302_not_followed_and_no_auth_leak(self):
        with running_mock({("GET", "/stolen"): (200, {"state": "miss"}), ("POST", "/stolen"): (200, {"state": "miss"})}, token=None) as (target_daemon, target_url):
            routes = {
                ("POST", "/v1/get"): (
                    302,
                    b"",
                    {"Location": f"{target_url}/stolen"},
                )
            }
            with running_mock(routes, token="SECRET-REDIRECT-TOKEN") as (redirect_daemon, redirect_url):
                client = self.make_client(redirect_url, token="SECRET-REDIRECT-TOKEN")
                with self.assertRaises(AgentCacheError) as ctx:
                    client.get("ns", "k")
                self.assertEqual(ctx.exception.status, 302)
                self.assertEqual(ctx.exception.code, "invalid_response")
                self.assertEqual(target_daemon.requests, [])
                self.assertEqual(len(redirect_daemon.requests), 1)
                self.assertEqual(
                    redirect_daemon.requests[0]["headers"]["authorization"],
                    "Bearer SECRET-REDIRECT-TOKEN",
                )
                self.assertNotIn("SECRET-REDIRECT-TOKEN", str(ctx.exception))

    def test_conflicting_content_length_rejected_and_next_request_recovers(self):
        bad_raw = (
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/json\r\n"
            b"Content-Length: 16\r\n"
            b"Content-Length: 20\r\n"
            b"\r\n"
            b'{"state":"miss"}    '
        )
        routes = {
            ("POST", "/v1/get"): [
                RawHttpResponse(bad_raw),
                (200, {"state": "miss"}),
            ]
        }
        with running_mock(routes) as (_daemon, url):
            client = self.make_client(url)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "invalid_response")
            self.assertEqual(ctx.exception.status, 0)
            # Broken connection was closed; next call uses a fresh connection.
            self.assertEqual(client.get("ns", "k").state, "miss")

    def test_truncated_content_length_body_raises_invalid_response(self):
        raw = (
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/json\r\n"
            b"Content-Length: 200\r\n"
            b"Connection: close\r\n"
            b"\r\n"
            b'{"state":"miss"}'
        )
        routes = {("POST", "/v1/get"): RawHttpResponse(raw)}
        with running_mock(routes) as (_daemon, url):
            client = self.make_client(url)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "invalid_response")
            self.assertEqual(ctx.exception.status, 0)

    def test_oversized_response_rejected_by_cap(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes) as (_daemon, url):
            client = self.make_client(url)
            with mock.patch("agentcache.client.MAX_RESPONSE_BYTES", 8):
                with self.assertRaises(AgentCacheError) as ctx:
                    client.get("ns", "k")
                self.assertEqual(ctx.exception.code, "invalid_response")
                self.assertEqual(ctx.exception.status, 0)
            # Client still usable after cap failure.
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertLess(len(b"0123456789"), MAX_RESPONSE_BYTES)

    def test_non_envelope_fallback_codes_match_protocol(self):
        routes = {
            ("POST", "/v1/get"): [
                (422, b"unprocessable entity"),
                (503, b"service unavailable"),
                (405, b"method not allowed"),
                (302, b""),
            ]
        }
        with running_mock(routes) as (_daemon, url):
            client = self.make_client(url)
            expected = [
                ("policy_violation", 422),
                ("internal", 503),
                ("invalid_input", 405),
                ("invalid_response", 302),
            ]
            for code, status in expected:
                with self.assertRaises(AgentCacheError) as ctx:
                    client.get("ns", "k")
                self.assertEqual(ctx.exception.code, code)
                self.assertEqual(ctx.exception.status, status)


class ErrorTests(ClientTestBase):
    def test_error_envelope_parsing_and_no_token_leak(self):
        routes = {
            ("POST", "/v1/get"): [
                (403, error_payload("forbidden", "namespace not allowed")),
                (500, b"<html>not json</html>"),
                (200, b"not-json-at-all"),
                (200, {"state": "fresh", "entry": {"value": "!!!not-base64!!!"}}),
                (200, {"unexpected": True}),
            ],
            ("GET", "/v1/stats"): (
                500,
                error_payload("storage_error", "disk failure"),
            ),
        }
        with running_mock(routes, token="super-secret-token-value") as (daemon, url):
            client = self.make_client(url, token="super-secret-token-value")

            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            exc = ctx.exception
            self.assertEqual(exc.code, "forbidden")
            self.assertEqual(exc.message, "namespace not allowed")
            self.assertEqual(exc.status, 403)
            self.assertIn("forbidden", str(exc))
            self.assertIn("namespace not allowed", str(exc))
            self.assertNotIn("super-secret-token-value", str(exc))
            self.assertNotIn("super-secret-token-value", repr(exc))
            self.assertEqual(
                exc.to_dict(),
                {"code": "forbidden", "message": "namespace not allowed", "status": 403},
            )

            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "internal")
            self.assertEqual(ctx.exception.status, 500)
            self.assertIn("not json", ctx.exception.message)

            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "invalid_response")
            self.assertEqual(ctx.exception.status, 0)
            self.assertIsInstance(ctx.exception.status, int)

            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "invalid_response")
            self.assertIn("base64", ctx.exception.message)

            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "invalid_response")

            with self.assertRaises(AgentCacheError) as ctx:
                client.stats()
            self.assertEqual(ctx.exception.code, "storage_error")
            self.assertEqual(ctx.exception.status, 500)

    def test_server_error_echoing_token_is_redacted_everywhere(self):
        secret = "SUPERSECRET-TOKEN-987654"
        routes = {
            ("POST", "/v1/get"): (
                500,
                error_payload(
                    "internal",
                    f"upstream rejected credential {secret} (raw Bearer {secret})",
                ),
            ),
        }
        with running_mock(routes, token=None) as (_daemon, url):
            client = self.make_client(url, token=secret)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            err = ctx.exception
            for text in (err.message, str(err), repr(err), str(err.args), repr(err.args)):
                self.assertNotIn(secret, text)
            self.assertIn("[redacted]", err.message)
            self.assertEqual(err.status, 500)

    def test_default_error_status_is_int_zero(self):
        err = AgentCacheError("invalid_input", "bad")
        self.assertEqual(err.status, 0)
        self.assertIsInstance(err.status, int)
        self.assertEqual(err.to_dict()["status"], 0)

    def test_wrong_token_returns_unauthorized(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="right-token") as (daemon, url):
            client = self.make_client(url, token="wrong-token")
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "unauthorized")
            self.assertEqual(ctx.exception.status, 401)
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"], "Bearer wrong-token"
            )

    def test_network_failure_raises_connection_error_without_token(self):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
            client = CacheClient(
                base_url=f"http://127.0.0.1:{port}",
                token="never-print-this-token",
                home=self.home,
                timeout=2.0,
            )
            self.addCleanup(client.close)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "connection_error")
            self.assertEqual(ctx.exception.status, 0)
            self.assertIsInstance(ctx.exception.status, int)
            self.assertNotIn("never-print-this-token", str(ctx.exception))
            self.assertNotIn("never-print-this-token", repr(client))
        finally:
            sock.close()

    def test_http_timeout_becomes_connection_error(self):
        def slow_get(_body):
            time.sleep(0.3)
            return 200, {"state": "miss"}

        with running_mock({("POST", "/v1/get"): slow_get}) as (_daemon, url):
            client = self.make_client(url, timeout=0.05)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "connection_error")
            self.assertEqual(ctx.exception.status, 0)


class DiscoveryTests(ClientTestBase):
    def write_discovery(self, home: Path, **overrides) -> None:
        home.mkdir(parents=True, exist_ok=True)
        data = {
            "version": 1,
            "url": "http://127.0.0.1:1",
            "port": 1,
            "pid": 1234,
            "token": "discovered-token",
            "started_at_ms": 1,
            "cache_dir": str(home / "cache"),
        }
        data.update(overrides)
        (home / "daemon.json").write_text(json.dumps(data), encoding="utf-8")

    def test_env_home_discovery(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="discovered-token") as (daemon, url):
            home = self.home / "env-home"
            self.write_discovery(home, url=url, port=int(url.rsplit(":", 1)[1]))
            with mock.patch.dict(os.environ, {"AGENTCACHE_HOME": str(home)}):
                client = CacheClient()
                self.addCleanup(client.close)
                self.assertEqual(client.home, home)
                self.assertEqual(resolve_home(), home)
                self.assertEqual(client.base_url, url)
                self.assertNotIn("discovered-token", repr(client))
                result = client.get("ns", "k")
                self.assertEqual(result.state, "miss")
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"],
                "Bearer discovered-token",
            )

    def test_explicit_home_overrides_env(self):
        with running_mock({("POST", "/v1/get"): (200, {"state": "miss"})}) as (_d, url):
            env_home = self.home / "env"
            explicit_home = self.home / "explicit"
            self.write_discovery(env_home, url="http://127.0.0.1:1")
            self.write_discovery(
                explicit_home, url=url, token=TOKEN
            )
            with mock.patch.dict(os.environ, {"AGENTCACHE_HOME": str(env_home)}):
                client = CacheClient(home=explicit_home)
                self.addCleanup(client.close)
                self.assertEqual(client.home, explicit_home)
                self.assertEqual(client.base_url, url)

    def test_explicit_base_url_and_token_override_discovery(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="override-token") as (daemon, url):
            home = self.home / "stale-home"
            self.write_discovery(
                home, url="http://127.0.0.1:1", token="discovered-wrong-token"
            )
            client = CacheClient(base_url=url, token="override-token", home=home)
            self.addCleanup(client.close)
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"],
                "Bearer override-token",
            )

    def test_never_borrow_daemon_token_for_mismatched_explicit_url(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token=None) as (daemon, url):
            home = self.home / "other-daemon-home"
            self.write_discovery(
                home, url="http://127.0.0.1:1", token="victim-admin-token"
            )
            err = self.assertInvalidInput(CacheClient, base_url=url, home=home)
            self.assertTrue(
                err.message.startswith("token is required when base_url is set explicitly")
            )
            self.assertEqual(daemon.requests, [])

            # AGENTCACHE_URL without AGENTCACHE_TOKEN must also never borrow it.
            with mock.patch.dict(os.environ, {"AGENTCACHE_URL": url}):
                err2 = self.assertInvalidInput(CacheClient, home=home)
                self.assertTrue(
                    err2.message.startswith("token is required when base_url is set explicitly")
                )
            self.assertEqual(daemon.requests, [])

    def test_matching_daemon_url_borrows_token_ignoring_trailing_slash(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="paired-token") as (daemon, url):
            home = self.home / "matching-home"
            self.write_discovery(home, url=url + "/", token="paired-token")
            for ctor_kwargs in (
                {"base_url": url, "home": home},
                {"base_url": url + "/", "home": home},
            ):
                client = CacheClient(**ctor_kwargs)
                self.addCleanup(client.close)
                self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(len(daemon.requests), 2)
            for req in daemon.requests:
                self.assertEqual(req["headers"]["authorization"], "Bearer paired-token")

    def test_env_url_and_env_token_precedence(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="env-token-123") as (daemon, url):
            home = self.home / "env-cfg"
            self.write_discovery(
                home, url="http://127.0.0.1:1", token="disc-token"
            )
            with mock.patch.dict(
                os.environ,
                {"AGENTCACHE_URL": url, "AGENTCACHE_TOKEN": "env-token-123"},
            ):
                client = CacheClient(home=home)
                self.addCleanup(client.close)
                self.assertEqual(client.base_url, url)
                self.assertEqual(client.get("ns", "k").state, "miss")
                # Explicit base_url + explicit token beat env vars.
                client2 = CacheClient(
                    base_url=url, token="explicit-wins", home=home
                )
                self.addCleanup(client2.close)
            self.assertEqual(len(daemon.requests), 1)
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"], "Bearer env-token-123"
            )
            # AGENTCACHE_TOKEN alone pairs with explicit base_url without daemon.json.
            daemon.token = TOKEN
            empty_home = self.home / "empty-home-for-token"
            empty_home.mkdir()
            with mock.patch.dict(os.environ, {"AGENTCACHE_TOKEN": TOKEN}):
                client3 = CacheClient(base_url=url, home=empty_home)
                self.addCleanup(client3.close)
                self.assertEqual(client3.get("ns", "k").state, "miss")
            self.assertEqual(
                daemon.requests[-1]["headers"]["authorization"], f"Bearer {TOKEN}"
            )

    def test_loopback_http_url_validation(self):
        for bad_url in (
            "https://127.0.0.1:8443",
            "https://localhost:8443",
            "http://example.com:8080",
            "http://192.168.1.20:8080",
            "http://10.0.0.1:9000",
            "ftp://127.0.0.1:21",
            "http://",
            "http://127.0.0.1:9999/api",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:0",
            "http://127.0.0.1:70000",
            "not-a-url",
            "",
        ):
            with self.subTest(url=bad_url):
                self.assertInvalidInput(
                    CacheClient, base_url=bad_url, token=TOKEN, home=self.home
                )

        # AGENTCACHE_URL is validated too.
        with mock.patch.dict(os.environ, {"AGENTCACHE_URL": "https://127.0.0.1:9"}):
            self.assertInvalidInput(CacheClient, home=self.home)

        # daemon.json URL is validated too.
        home = self.home / "bad-disc-url"
        self.write_discovery(home, url="http://203.0.113.5:8080")
        self.assertInvalidInput(CacheClient, home=home)

        # Loopback forms accepted (construction only; port 80 default normalized).
        for ok_url, expected in (
            ("http://127.0.0.1:1234", "http://127.0.0.1:1234"),
            ("http://localhost:1234/", "http://localhost:1234"),
            ("http://[::1]:1234", "http://[::1]:1234"),
            ("http://127.0.0.1", "http://127.0.0.1:80"),
        ):
            c = CacheClient(base_url=ok_url, token=TOKEN, home=self.home)
            self.assertEqual(c.base_url, expected)
            c.close()

    def test_ipv6_loopback_connection(self):
        daemon = MockDaemon(routes={("POST", "/v1/get"): (200, {"state": "miss"})}, token=TOKEN)
        try:
            server, thread, url = _start_server(daemon, address_family=socket.AF_INET6)
        except OSError as exc:
            self.skipTest(f"IPv6 loopback unavailable: {exc}")
        try:
            client = self.make_client(url)
            self.assertEqual(client.base_url, url)
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(len(daemon.requests), 1)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_timeout_must_be_positive(self):
        for bad_timeout in (0, -1, "1", True, float("nan"), float("inf")):
            self.assertInvalidInput(
                CacheClient,
                base_url="http://127.0.0.1:1234",
                token=TOKEN,
                timeout=bad_timeout,
            )

    def test_restart_recovery_on_connection_error_for_home_client(self):
        # Pick a dead port for initial daemon.json.
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        dead_port = sock.getsockname()[1]
        sock.close()

        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="new-token") as (daemon, new_url):
            home = self.home / "restart-home"
            self.write_discovery(
                home, url=f"http://127.0.0.1:{dead_port}", token="old-token"
            )
            client = CacheClient(home=home)
            self.addCleanup(client.close)
            # Restart: new daemon.json has new URL and new token.
            self.write_discovery(home, url=new_url, token="new-token")
            result = client.get("ns", "k")
            self.assertEqual(result.state, "miss")
            self.assertEqual(client.base_url, new_url)
            self.assertEqual(len(daemon.requests), 1)
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"], "Bearer new-token"
            )

    def test_restart_recovery_on_401_when_token_rotates_same_url(self):
        routes = {("POST", "/v1/get"): (200, {"state": "miss"})}
        with running_mock(routes, token="old-token") as (daemon, url):
            home = self.home / "rot-home"
            self.write_discovery(home, url=url, token="old-token")
            client = CacheClient(home=home)
            self.addCleanup(client.close)
            # Simulate daemon restart with new token on the same port.
            daemon.token = "rotated-token"
            self.write_discovery(home, url=url, token="rotated-token")
            self.assertEqual(client.get("ns", "k").state, "miss")
            self.assertEqual(len(daemon.requests), 2)
            self.assertEqual(
                daemon.requests[0]["headers"]["authorization"], "Bearer old-token"
            )
            self.assertEqual(
                daemon.requests[1]["headers"]["authorization"], "Bearer rotated-token"
            )

    def test_explicit_base_url_never_switches_url_and_explicit_token_not_overwritten(self):
        with running_mock(
            {("POST", "/v1/get"): (200, {"state": "miss"})}, token="daemon-new-token"
        ) as (daemon_b, url_b):
            # Dead explicit URL; daemon.json points to a live different daemon.
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind(("127.0.0.1", 0))
            dead_port = sock.getsockname()[1]
            sock.close()
            home = self.home / "exp-home"
            self.write_discovery(home, url=url_b, token="daemon-new-token")
            dead_url = f"http://127.0.0.1:{dead_port}"
            client = CacheClient(base_url=dead_url, token="explicit-tok", home=home)
            self.addCleanup(client.close)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "connection_error")
            self.assertEqual(client.base_url, dead_url)
            self.assertEqual(daemon_b.requests, [])

            # 401 with explicit token must not re-read or overwrite token from daemon.json.
            client2 = CacheClient(base_url=url_b, token="wrong-explicit", home=home)
            self.addCleanup(client2.close)
            with self.assertRaises(AgentCacheError) as ctx2:
                client2.get("ns", "k")
            self.assertEqual(ctx2.exception.status, 401)
            self.assertEqual(len(daemon_b.requests), 1)
            self.assertEqual(
                daemon_b.requests[0]["headers"]["authorization"],
                "Bearer wrong-explicit",
            )

    def test_missing_discovery_file_raises(self):
        empty_home = self.home / "empty"
        empty_home.mkdir()
        with mock.patch.dict(os.environ, {"AGENTCACHE_HOME": str(empty_home)}):
            with self.assertRaises(AgentCacheError) as ctx:
                CacheClient()
            self.assertEqual(ctx.exception.code, "connection_error")
            self.assertEqual(ctx.exception.status, 0)
            self.assertIn("daemon.json", str(ctx.exception))

    def test_malformed_discovery_file_raises(self):
        home = self.home / "bad"
        home.mkdir()
        (home / "daemon.json").write_text("{not json", encoding="utf-8")
        with self.assertRaises(AgentCacheError) as ctx:
            CacheClient(home=home)
        self.assertEqual(ctx.exception.code, "invalid_response")
        self.assertEqual(ctx.exception.status, 0)

    def test_missing_url_in_discovery_file_raises(self):
        home = self.home / "no-url"
        home.mkdir()
        (home / "daemon.json").write_text(
            json.dumps({"version": 1, "token": "abc"}), encoding="utf-8"
        )
        with self.assertRaises(AgentCacheError) as ctx:
            CacheClient(home=home)
        self.assertEqual(ctx.exception.code, "connection_error")
        self.assertEqual(ctx.exception.status, 0)

    def test_close_and_context_manager(self):
        with running_mock({("POST", "/v1/get"): (200, {"state": "miss"})}) as (_d, url):
            with CacheClient(base_url=url, token=TOKEN, home=self.home) as client:
                self.assertEqual(client.get("ns", "k").state, "miss")
            client.close()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get("ns", "k")
            self.assertEqual(ctx.exception.code, "closed")
            self.assertEqual(ctx.exception.status, 0)


class GetOrLoadTests(ClientTestBase):
    def test_hit_returns_without_calling_loader(self):
        entry = entry_wire(
            b"cached-value", content_type="text/plain; charset=utf-8"
        )
        routes = {
            ("POST", "/v1/lease/acquire"): (
                200,
                {"status": "hit", "state": "fresh", "entry": entry},
            )
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get_or_load(
                "ns",
                "k",
                lambda: loader_calls.append(1) or b"loaded",
                60000,
                allow_stale=True,
                lease_ms=1234,
            )
            self.assertEqual(result.state, "fresh")
            self.assertTrue(result.hit)
            self.assertFalse(result.loaded)
            self.assertEqual(result["loaded"], False)
            self.assertIn("loaded", result.to_wire())
            self.assertIn("loaded", result.to_dict())
            json.dumps(result.to_wire())
            json.dumps(result.to_dict())
            self.assertEqual(result.entry.value, b"cached-value")
            self.assertEqual(result.entry.text, "cached-value")
            self.assertEqual(loader_calls, [])
            self.assertEqual(len(daemon.requests), 1)
            request = daemon.requests[0]
            self.assertEqual(request["path"], "/v1/lease/acquire")
            self.assertEqual(
                request["body"],
                {
                    "namespace": "ns",
                    "key": "k",
                    "allow_stale": True,
                    "lease_ms": 1234,
                },
            )

    def test_acquired_runs_loader_and_stores_with_lease_id(self):
        def run_case(value, expected_bytes, expected_content_type, extra_kwargs=None):
            captured = {}

            def set_handler(body):
                captured["body"] = body
                meta = meta_wire(
                    expected_bytes,
                    content_type=body["content_type"],
                    tags=body.get("tags"),
                    subjects=body.get("subjects"),
                    provenance=body.get("provenance"),
                    persisted=True,
                )
                return 200, {"stored": True, "persisted": True, "entry": meta}

            routes = {
                ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-42")),
                ("POST", "/v1/set"): set_handler,
            }
            loader_calls = []
            with running_mock(routes) as (daemon, url):
                client = self.make_client(url)
                result = client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or value,
                    60000,
                    stale_ms=1000,
                    tags=["tag-1"],
                    subjects=["subject-1"],
                    provenance={"source": "loader"},
                    persistence="memory",
                    lease_ms=15000,
                    **(extra_kwargs or {}),
                )
                self.assertEqual(len(loader_calls), 1)
                self.assertEqual(
                    [request["path"] for request in daemon.requests],
                    ["/v1/lease/acquire", "/v1/set"],
                )
                acquire_body = daemon.requests[0]["body"]
                self.assertEqual(acquire_body["namespace"], "ns")
                self.assertEqual(acquire_body["key"], "k")
                self.assertFalse(acquire_body["allow_stale"])
                self.assertEqual(acquire_body["lease_ms"], 15000)

                body = captured["body"]
                self.assertEqual(body["namespace"], "ns")
                self.assertEqual(body["key"], "k")
                self.assertEqual(body["lease_id"], "lease-42")
                self.assertEqual(base64.b64decode(body["value"]), expected_bytes)
                self.assertEqual(body["content_type"], expected_content_type)
                self.assertEqual(body["ttl_ms"], 60000)
                self.assertEqual(body["stale_ms"], 1000)
                self.assertEqual(body["tags"], ["tag-1"])
                self.assertEqual(body["subjects"], ["subject-1"])
                self.assertEqual(body["provenance"], {"source": "loader"})
                self.assertEqual(body["persistence"], "memory")
                self.assertNotIn("schema", body)
                self.assertNotIn("components", body)

                self.assertEqual(result.state, "fresh")
                self.assertTrue(result.hit)
                self.assertTrue(result.loaded)
                self.assertTrue(result["loaded"])
                self.assertEqual(result.entry.value, expected_bytes)
                self.assertEqual(result.entry.content_type, expected_content_type)
                self.assertEqual(result.entry.tags, ["tag-1"])
                self.assertEqual(result.entry.subjects, ["subject-1"])
                self.assertTrue(result.entry.persisted)
                self.assertEqual(result["state"], "fresh")
                json.dumps(result.to_wire())
                json.dumps(result.to_dict())

        cases = [
            ("bytes", b"\x00\xffraw", b"\x00\xffraw", "application/octet-stream", None),
            (
                "str",
                "héllo",
                "héllo".encode("utf-8"),
                "text/plain; charset=utf-8",
                None,
            ),
            (
                "json-dict",
                {"b": 1, "a": [True, None]},
                b'{"b":1,"a":[true,null]}',
                "application/json",
                None,
            ),
            ("json-list", [1, 2], b"[1,2]", "application/json", None),
            ("json-none", None, b"null", "application/json", None),
            (
                "json-tuple",
                (1, 2),
                b"[1,2]",
                "application/json",
                None,
            ),
            (
                "two-string-tuple-is-json",
                ("a", "b"),
                b'["a","b"]',
                "application/json",
                None,
            ),
            (
                "non-mime-second-str-is-json",
                ("x", "not a mime"),
                b'["x","not a mime"]',
                "application/json",
                None,
            ),
            (
                "tuple-bytes",
                (b"markdown", "text/markdown"),
                b"markdown",
                "text/markdown",
                None,
            ),
            (
                "tuple-str",
                ("hello", "text/custom"),
                b"hello",
                "text/custom",
                None,
            ),
            (
                "tuple-str-with-params",
                ("hello", "text/plain; charset=utf-8"),
                b"hello",
                "text/plain; charset=utf-8",
                None,
            ),
            (
                "tuple-json",
                ({"x": 1}, "application/vnd.test+json"),
                b'{"x":1}',
                "application/vnd.test+json",
                None,
            ),
            (
                "explicit-content-type-passthrough",
                "plain text",
                b"plain text",
                "text/markdown",
                {"content_type": "text/markdown"},
            ),
            (
                "explicit-content-type-beats-tuple",
                ("markdown", "text/markdown"),
                b"markdown",
                "text/custom",
                {"content_type": "text/custom"},
            ),
            (
                "explicit-content-type-with-json",
                {"a": 1},
                b'{"a":1}',
                "application/vnd.custom+json",
                {"content_type": "application/vnd.custom+json"},
            ),
        ]
        for name, value, expected_bytes, expected_content_type, extra in cases:
            with self.subTest(name=name):
                run_case(value, expected_bytes, expected_content_type, extra)

    def test_acquired_json_loader_result_is_decodable(self):
        def set_handler(body):
            meta = meta_wire(
                base64.b64decode(body["value"]),
                content_type=body["content_type"],
                persisted=True,
            )
            return 200, {"stored": True, "persisted": True, "entry": meta}

        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-json")),
            ("POST", "/v1/set"): set_handler,
        }
        with running_mock(routes) as (_daemon, url):
            client = self.make_client(url)
            result = client.get_or_load(
                "ns", "k", lambda: {"answer": 42, "ok": True}, 60000
            )
            self.assertTrue(result.loaded)
            self.assertEqual(result.entry.json, {"answer": 42, "ok": True})
            self.assertEqual(result.entry.content_type, "application/json")
            self.assertEqual(result.json, {"answer": 42, "ok": True})

    def test_canonical_key_is_forwarded_to_lease_and_set(self):
        def set_handler(body):
            meta = meta_wire(b"v", content_type="application/octet-stream")
            return 200, {"stored": True, "persisted": False, "entry": meta}

        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-c")),
            ("POST", "/v1/set"): set_handler,
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get_or_load(
                "ns",
                loader=lambda: b"v",
                ttl_ms=5000,
                schema="rag.v2",
                components={"q": "x", "top_k": 3},
            )
            self.assertEqual(result.entry.value, b"v")
            acquire_body = daemon.requests[0]["body"]
            set_body = daemon.requests[1]["body"]
            for body in (acquire_body, set_body):
                self.assertEqual(body["schema"], "rag.v2")
                self.assertEqual(body["components"], {"q": "x", "top_k": 3})
                self.assertNotIn("key", body)
            self.assertEqual(set_body["lease_id"], "lease-c")

    def test_wait_respects_retry_after_ms(self):
        entry = entry_wire(b"coalesced")
        routes = {
            ("POST", "/v1/lease/acquire"): [
                (
                    200,
                    {
                        "status": "wait",
                        "retry_after_ms": 60,
                        "expires_at_ms": int(time.time() * 1000) + 5000,
                    },
                ),
                (
                    200,
                    {
                        "status": "wait",
                        "retry_after_ms": 70,
                        "expires_at_ms": int(time.time() * 1000) + 5000,
                    },
                ),
                (200, {"status": "hit", "state": "fresh", "entry": entry}),
            ]
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            result = client.get_or_load(
                "ns",
                "k",
                lambda: loader_calls.append(1) or b"nope",
                60000,
                wait_timeout_ms=2000,
            )
            elapsed = time.monotonic() - start
            self.assertEqual(result.entry.value, b"coalesced")
            self.assertFalse(result.loaded)
            self.assertEqual(loader_calls, [])
            acquires = requests_for(daemon, "/v1/lease/acquire")
            self.assertEqual(len(acquires), 3)
            self.assertGreaterEqual(elapsed, 0.09)
            self.assertLess(elapsed, 2.0)

    def test_wait_timeout_bounds_waiting(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (
                200,
                {
                    "status": "wait",
                    "retry_after_ms": 500,
                    "expires_at_ms": int(time.time() * 1000) + 5000,
                },
            )
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or b"nope",
                    60000,
                    wait_timeout_ms=80,
                )
            elapsed = time.monotonic() - start
            self.assertEqual(ctx.exception.code, "timeout")
            self.assertEqual(ctx.exception.status, 0)
            self.assertEqual(loader_calls, [])
            self.assertEqual(len(requests_for(daemon, "/v1/lease/acquire")), 1)
            self.assertGreaterEqual(elapsed, 0.06)
            self.assertLess(elapsed, 1.0)

    def test_wait_timeout_bounds_slow_acquire_http_and_loader_never_runs(self):
        def slow_acquire(_body):
            time.sleep(1.5)
            return 200, acquired_response("late-lease")

        routes = {("POST", "/v1/lease/acquire"): slow_acquire}
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or b"v",
                    60000,
                    wait_timeout_ms=200,
                )
            elapsed = time.monotonic() - start
            self.assertEqual(ctx.exception.code, "timeout")
            self.assertEqual(ctx.exception.status, 0)
            self.assertLess(elapsed, 1.0)
            self.assertGreaterEqual(elapsed, 0.15)
            self.assertEqual(loader_calls, [])
            self.assertEqual(requests_for(daemon, "/v1/set"), [])

    def test_wait_timeout_bounds_slow_set_http(self):
        def slow_set(_body):
            time.sleep(1.5)
            return 200, {
                "stored": True,
                "persisted": False,
                "entry": meta_wire(b"v"),
            }

        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-slow-set")),
            ("POST", "/v1/set"): slow_set,
            ("POST", "/v1/lease/release"): (200, {"released": True}),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load("ns", "k", lambda: b"v", 60000, wait_timeout_ms=200)
            elapsed = time.monotonic() - start
            self.assertEqual(ctx.exception.code, "timeout")
            self.assertEqual(ctx.exception.status, 0)
            self.assertLess(elapsed, 1.0)
            time.sleep(0.05)
            self.assertGreaterEqual(len(requests_for(daemon, "/v1/lease/release")), 1)

    def test_loader_error_releases_lease_and_reraises(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-err")),
            ("POST", "/v1/lease/release"): (200, {"released": True}),
        }

        def failing_loader():
            raise RuntimeError("loader exploded")

        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            with self.assertRaises(RuntimeError) as ctx:
                client.get_or_load("ns", "k", failing_loader, 60000)
            self.assertIn("loader exploded", str(ctx.exception))
            self.assertEqual(
                [request["path"] for request in daemon.requests],
                ["/v1/lease/acquire", "/v1/lease/release"],
            )
            release_body = daemon.requests[1]["body"]
            self.assertEqual(release_body, {"lease_id": "lease-err"})

    def test_unserializable_loader_result_releases_lease(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-bad")),
            ("POST", "/v1/lease/release"): (200, {"released": True}),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            self.assertInvalidInput(
                client.get_or_load, "ns", "k", lambda: float("nan"), 60000
            )
            self.assertInvalidInput(
                client.get_or_load, "ns", "k", lambda: object(), 60000
            )
            self.assertEqual(len(requests_for(daemon, "/v1/lease/release")), 2)
            self.assertEqual(requests_for(daemon, "/v1/set"), [])

    def test_loader_error_still_raised_when_release_fails(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-x")),
            ("POST", "/v1/lease/release"): (500, error_payload("internal", "boom")),
        }

        def failing_loader():
            raise LookupError("original error")

        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            with self.assertRaises(LookupError):
                client.get_or_load("ns", "k", failing_loader, 60000)
            self.assertEqual(
                len(requests_for(daemon, "/v1/lease/release")), 1
            )

    def test_server_lease_invalid_retries_acquire_once(self):
        set_route = [
            (409, error_payload("lease_invalid", "lease expired or invalidated")),
            (
                200,
                {
                    "stored": True,
                    "persisted": False,
                    "entry": meta_wire(
                        b"v2", content_type="text/plain; charset=utf-8"
                    ),
                },
            ),
        ]
        routes = {
            ("POST", "/v1/lease/acquire"): [
                (200, acquired_response("L1")),
                (200, acquired_response("L2")),
            ],
            ("POST", "/v1/set"): set_route,
            ("POST", "/v1/lease/release"): (200, {"released": False}),
        }
        loader_calls = []

        def loader():
            loader_calls.append(1)
            return f"v{len(loader_calls)}"

        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get_or_load("ns", "k", loader, 60000)
            self.assertEqual(len(loader_calls), 2)
            self.assertEqual(result.state, "fresh")
            self.assertTrue(result.loaded)
            self.assertEqual(result.entry.value, b"v2")
            self.assertEqual(result.entry.text, "v2")

            acquires = requests_for(daemon, "/v1/lease/acquire")
            sets = requests_for(daemon, "/v1/set")
            releases = requests_for(daemon, "/v1/lease/release")
            self.assertEqual(len(acquires), 2)
            self.assertEqual(len(sets), 2)
            self.assertEqual(sets[0]["body"]["lease_id"], "L1")
            self.assertEqual(sets[1]["body"]["lease_id"], "L2")
            self.assertEqual(
                base64.b64decode(sets[0]["body"]["value"]), b"v1"
            )
            self.assertEqual(
                base64.b64decode(sets[1]["body"]["value"]), b"v2"
            )
            self.assertEqual(
                [request["body"] for request in releases],
                [{"lease_id": "L1"}],
            )

    def test_transient_lease_invalid_multiple_times_recovers(self):
        # Old client capped at 1 retry; now transient invalidations within budget succeed.
        set_route = [
            (409, error_payload("lease_invalid", f"invalid {i}")) for i in range(3)
        ] + [
            (
                200,
                {
                    "stored": True,
                    "persisted": False,
                    "entry": meta_wire(b"final", content_type="text/plain; charset=utf-8"),
                },
            )
        ]
        acquire_route = (200, acquired_response("lease-re"))
        routes = {
            ("POST", "/v1/lease/acquire"): acquire_route,
            ("POST", "/v1/set"): set_route,
            ("POST", "/v1/lease/release"): (200, {"released": False}),
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get_or_load(
                "ns",
                "k",
                lambda: loader_calls.append(1) or f"try-{len(loader_calls)}",
                60000,
                wait_timeout_ms=5000,
            )
            self.assertTrue(result.loaded)
            self.assertEqual(result.text, "try-4")
            self.assertEqual(len(loader_calls), 4)
            self.assertEqual(len(requests_for(daemon, "/v1/lease/acquire")), 4)
            self.assertEqual(len(requests_for(daemon, "/v1/set")), 4)

    def test_lease_invalid_retry_count_cap_preserves_server_error(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-const")),
            ("POST", "/v1/set"): lambda _body: (
                409,
                error_payload("lease_invalid", "persistent invalid lease"),
            ),
            ("POST", "/v1/lease/release"): (200, {"released": False}),
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or b"v",
                    60000,
                    wait_timeout_ms=5000,
                )
            elapsed = time.monotonic() - start
            self.assertEqual(ctx.exception.code, "lease_invalid")
            self.assertEqual(ctx.exception.status, 409)
            self.assertEqual(ctx.exception.message, "persistent invalid lease")
            # Initial attempt + at most 5 retries = 6 attempts; never an unbounded storm.
            self.assertEqual(len(loader_calls), 6)
            self.assertEqual(len(requests_for(daemon, "/v1/set")), 6)
            # Backoff sleeps: 0.05 + 0.10 + 0.15 + 0.20 + 0.20 = 0.70s total (never tight loop).
            self.assertGreaterEqual(elapsed, 0.65)
            self.assertLess(elapsed, 2.5)

    def test_lease_invalid_deadline_expiry_raises_timeout_status_zero(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-deadline")),
            ("POST", "/v1/set"): (
                409,
                error_payload("lease_invalid", "always invalidated"),
            ),
            ("POST", "/v1/lease/release"): (200, {"released": False}),
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            start = time.monotonic()
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or b"v",
                    60000,
                    wait_timeout_ms=220,
                )
            elapsed = time.monotonic() - start
            self.assertEqual(ctx.exception.code, "timeout")
            self.assertEqual(ctx.exception.status, 0)
            self.assertLess(len(loader_calls), 20)
            self.assertGreaterEqual(len(loader_calls), 1)
            self.assertLess(elapsed, 1.0)
            self.assertGreaterEqual(elapsed, 0.18)

    def test_non_lease_set_error_releases_lease_and_does_not_retry(self):
        routes = {
            ("POST", "/v1/lease/acquire"): (200, acquired_response("lease-pol")),
            ("POST", "/v1/set"): (
                422,
                error_payload("policy_violation", "restricted without encryption"),
            ),
            ("POST", "/v1/lease/release"): (200, {"released": True}),
        }
        loader_calls = []
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            with self.assertRaises(AgentCacheError) as ctx:
                client.get_or_load(
                    "ns",
                    "k",
                    lambda: loader_calls.append(1) or b"v",
                    60000,
                    provenance={"sensitivity": "restricted"},
                )
            self.assertEqual(ctx.exception.code, "policy_violation")
            self.assertEqual(ctx.exception.status, 422)
            self.assertEqual(len(loader_calls), 1)
            self.assertEqual(len(requests_for(daemon, "/v1/set")), 1)
            self.assertEqual(len(requests_for(daemon, "/v1/lease/release")), 1)

    def test_late_owner_lease_commit_when_expires_at_ms_passed(self):
        # The daemon allows an unreplaced lease record to commit after expires_at_ms.
        routes = {
            ("POST", "/v1/lease/acquire"): (
                200,
                acquired_response("lease-late", expires_at_ms=int(time.time() * 1000) + 40),
            ),
            ("POST", "/v1/set"): lambda body: (
                200,
                {
                    "stored": True,
                    "persisted": False,
                    "entry": meta_wire(
                        base64.b64decode(body["value"]),
                        content_type=body["content_type"],
                    ),
                },
            ),
            ("POST", "/v1/lease/release"): (200, {"released": True}),
        }
        loader_calls = []

        def slowish_loader():
            loader_calls.append(1)
            time.sleep(0.08)
            return "slow-ok"

        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            result = client.get_or_load(
                "ns", "k", slowish_loader, 60000, lease_ms=120, wait_timeout_ms=5000
            )
            self.assertTrue(result.loaded)
            self.assertEqual(result.text, "slow-ok")
            self.assertEqual(len(loader_calls), 1)
            self.assertEqual(len(requests_for(daemon, "/v1/set")), 1)
            self.assertEqual(requests_for(daemon, "/v1/lease/release"), [])

    def test_get_or_load_invalid_arguments(self):
        routes = {("POST", "/v1/lease/acquire"): (200, {"status": "hit", "state": "miss"})}
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            self.assertInvalidInput(client.get_or_load, "ns", "k", None, 1000)
            self.assertInvalidInput(client.get_or_load, "ns", "k", lambda: b"x")
            self.assertInvalidInput(
                client.get_or_load, "ns", loader=lambda: b"x", ttl_ms=1000
            )
            self.assertInvalidInput(
                client.get_or_load, "ns", "k", lambda: b"x", 1000, schema="s"
            )
            self.assertEqual(daemon.requests, [])


class MimeTupleTests(ClientTestBase):
    def test_mime_tuple_fullmatch_and_tchar_parity(self):
        counter = iter(range(100))
        routes = {
            ("POST", "/v1/lease/acquire"): lambda _body: (
                200,
                {
                    "status": "acquired",
                    "lease_id": f"lease-{next(counter)}",
                    "expires_at_ms": int(time.time() * 1000) + 60_000,
                    "generations": {},
                },
            ),
            ("POST", "/v1/set"): lambda body: (
                200,
                {
                    "stored": True,
                    "persisted": True,
                    "entry": meta_wire(
                        base64.b64decode(body["value"]),
                        content_type=body["content_type"],
                    ),
                },
            ),
        }
        with running_mock(routes) as (daemon, url):
            client = self.make_client(url)
            cases = [
                (("v", " text/plain"), ["v", " text/plain"], "application/json"),
                (("v", "text/plain\n"), ["v", "text/plain\n"], "application/json"),
                (("v", "text/x%y"), None, "text/x%y"),
            ]
            for index, (loader_value, expected_json, expected_ct) in enumerate(cases):
                result = client.get_or_load(
                    "ns", f"k-{index}", lambda v=loader_value: v, 60_000
                )
                self.assertTrue(result.loaded)
                body = requests_for(daemon, "/v1/set")[-1]["body"]
                self.assertEqual(body["content_type"], expected_ct)
                if expected_json is None:
                    self.assertEqual(body["value"], b64(b"v"))
                else:
                    self.assertEqual(
                        body["value"],
                        b64(json.dumps(expected_json, separators=(",", ":")).encode("utf-8")),
                    )

            # Explicit content_type wins over a tuple content type.
            client.get_or_load(
                "ns",
                "override",
                lambda: ("body", "text/plain"),
                60_000,
                content_type="application/custom",
            )
            self.assertEqual(
                requests_for(daemon, "/v1/set")[-1]["body"]["content_type"],
                "application/custom",
            )


if __name__ == "__main__":
    unittest.main()
