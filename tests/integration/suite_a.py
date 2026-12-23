#!/usr/bin/env python3
"""AgentCache v0.1 integration suite A: protocol, clients, security.

Black-box tests derived from docs/v0.1-spec.md and docs/v0.1-plan.md section 3.1.
The suite starts the real `agentcache` binary as a subprocess with temporary
homes and exercises the live daemon over loopback HTTP. Python 3.13 stdlib only.

Run:  python tests/integration/suite_a.py [test-name-filter ...]
Env:  AGENTCACHE_BIN  path to the agentcache binary (default: target/debug/agentcache[.exe])
Exit: 0 = pass, 1 = test failure(s), 2 = binary not built / bad usage.
"""

from __future__ import annotations

import base64
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import suite_a_helpers as H

BINARY: Path | None = None


def get_binary() -> Path:
    global BINARY
    if BINARY is None:
        BINARY = H.resolve_binary()
    return BINARY


# ---------------------------------------------------------------------------
# Module helpers
# ---------------------------------------------------------------------------

def make_key(key=None, schema=H.MISSING, components=H.MISSING) -> dict:
    out: dict = {}
    if key is not None:
        out["key"] = key
    if schema is not H.MISSING:
        out["schema"] = schema
    if components is not H.MISSING:
        out["components"] = components
    return out


def make_principal(name: str, token: str, namespaces: list[str], admin: bool = False) -> dict:
    return {"name": name, "token": token, "namespaces": list(namespaces), "admin": bool(admin)}


def norm_path(path: Path | str) -> str:
    return os.path.normcase(os.path.realpath(str(path)))


def sleep_until_ms(target_ms: float) -> None:
    remaining = (target_ms - H.now_ms()) / 1000.0
    if remaining > 0:
        time.sleep(remaining)


def stats_part(stats, name: str) -> dict:
    return H.to_plain(H.obj_field(stats, name))


def scan_files(files: list[Path], root: Path, needles: list[tuple[str, bytes]]) -> list[str]:
    hits: list[str] = []
    for path in files:
        try:
            data = path.read_bytes()
        except OSError as exc:
            hits.append(f"{path.relative_to(root)} unreadable: {exc}")
            continue
        rel = str(path.relative_to(root)).replace("\\", "/")
        for label, needle in needles:
            if needle and needle in data:
                hits.append(f"{rel} contains {label}")
    return hits


def collect_procs(procs: list[subprocess.Popen], timeout: float):
    """Collect (proc, returncode, stdout, stderr, timed_out) for a list of children."""
    deadline = time.monotonic() + timeout
    results: list[tuple] = []
    for index, proc in enumerate(procs):
        remaining = max(0.1, deadline - time.monotonic())
        try:
            out, err = proc.communicate(timeout=remaining)
            results.append((proc, proc.returncode, out, err, False))
        except subprocess.TimeoutExpired:
            for other in procs:
                if other.poll() is None:
                    try:
                        other.kill()
                    except Exception:
                        pass
            for other_index, other in enumerate(procs):
                if other_index < index:
                    continue
                try:
                    o, e = other.communicate(timeout=5.0)
                except Exception:
                    o, e = "", ""
                if other_index == index:
                    results.append((other, other.returncode, o, e, True))
                else:
                    results.append((other, other.returncode, o, e, True))
            return results
    return results


PY_COALESCE_SCRIPT = r'''
import base64, json, os, sys, time
home, ns, key, marker_dir, barrier, value_b64, lease_ms, wait_timeout_ms = sys.argv[1:9]
lease_ms = int(lease_ms)
wait_timeout_ms = int(wait_timeout_ms)
import agentcache
client = agentcache.CacheClient(home=home)
deadline = time.monotonic() + 15.0
while not os.path.exists(barrier):
    if time.monotonic() > deadline:
        raise SystemExit("barrier file never appeared")
    time.sleep(0.01)
calls = {"n": 0}
def loader():
    calls["n"] += 1
    mark = os.path.join(marker_dir, "run-%d-%d.txt" % (os.getpid(), time.time_ns()))
    with open(mark, "x", encoding="utf-8") as fh:
        fh.write("ran")
    time.sleep(float(os.environ.get("SUITE_A_LOADER_SLEEP", "1.2")))
    return base64.b64decode(value_b64)
try:
    res = client.get_or_load(ns, key, loader=loader, ttl_ms=60000, lease_ms=lease_ms, wait_timeout_ms=wait_timeout_ms)
    state = res["state"] if isinstance(res, dict) else res.state
    entry = res["entry"] if isinstance(res, dict) else res.entry
    if entry is None:
        raise AssertionError("client get_or_load returned no entry")
    candidates = []
    if isinstance(entry, dict):
        if "bytes" in entry:
            candidates.append(entry["bytes"])
        if "value" in entry:
            candidates.append(entry["value"])
    else:
        if hasattr(entry, "bytes"):
            candidates.append(getattr(entry, "bytes"))
        if hasattr(entry, "value"):
            candidates.append(getattr(entry, "value"))
    raw = None
    for cand in candidates:
        if callable(cand):
            cand = cand()
        if isinstance(cand, (bytes, bytearray)):
            raw = bytes(cand)
            break
        if isinstance(cand, str):
            try:
                raw = base64.b64decode(cand, validate=True)
            except Exception:
                raw = cand.encode("utf-8")
            break
    if raw is None:
        raise AssertionError("cannot extract bytes from client entry of type %s" % type(entry).__name__)
    print("__SUITE_A_PY_RESULT__" + json.dumps({"state": state, "bytes_b64": base64.b64encode(raw).decode("ascii"), "loader_calls": calls["n"]}))
finally:
    try:
        client.close()
    except Exception:
        pass
'''


# ---------------------------------------------------------------------------
# Base test case
# ---------------------------------------------------------------------------

class SuiteACase(unittest.TestCase):
    maxDiff = None

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="agentcache_suite_a_"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self._daemon_counter = 0

    # -- fixtures --------------------------------------------------------
    def home(self, name: str = "home") -> Path:
        return self.tmp / f"{name}_{uuid.uuid4().hex[:8]}"

    def start_daemon(
        self,
        *,
        config: dict | None = None,
        port: int | None = None,
        admin_token: str | None = None,
        home: Path | None = None,
        env_extra: dict[str, str] | None = None,
        name: str | None = None,
    ) -> H.Daemon:
        self._daemon_counter += 1
        target_home = Path(home) if home is not None else self.home(name or f"d{self._daemon_counter}")
        daemon = H.Daemon(
            get_binary(),
            target_home,
            config=config,
            port=port,
            admin_token=admin_token,
            label=f"d{self._daemon_counter}",
            env_extra=env_extra,
        )
        self.addCleanup(daemon.stop, False)
        daemon.start()
        return daemon

    def graceful_stop(self, daemon: H.Daemon) -> None:
        resp = daemon.shutdown_admin()
        self.assert_ok(resp, "POST /v1/admin/shutdown")
        self.assertTrue(daemon.wait_exit(10.0), msg=f"daemon did not exit after admin shutdown.\n{daemon.diagnostics()}")
        self.assertEqual(daemon.proc.returncode, 0, msg=f"daemon graceful shutdown exit code:\n{daemon.diagnostics()}")
        self.assertTrue(
            H.wait_until(lambda: not (daemon.home / "daemon.json").exists(), 5.0),
            msg="daemon.json was not removed after graceful shutdown",
        )

    # -- assertions ------------------------------------------------------
    def assert_status(self, resp: H.HttpResponse, expected, context: str = "") -> None:
        statuses = (expected,) if isinstance(expected, int) else tuple(expected)
        if resp.status not in statuses:
            self.fail(f"{context}: expected HTTP {statuses}, got {resp.describe()}")

    def assert_ok(self, resp: H.HttpResponse, context: str = "", expected: int = 200) -> dict:
        self.assert_status(resp, expected, context)
        if not isinstance(resp.json, dict):
            self.fail(f"{context}: expected a JSON object, got {resp.describe()}")
        return resp.json

    def assert_error(self, resp: H.HttpResponse, statuses, codes, context: str = "") -> dict:
        status_tuple = (statuses,) if isinstance(statuses, int) else tuple(statuses)
        code_tuple = (codes,) if isinstance(codes, str) else tuple(codes)
        if resp.status not in status_tuple:
            self.fail(f"{context}: expected HTTP status in {status_tuple}, got {resp.describe()}")
        body = resp.json
        if not isinstance(body, dict) or not isinstance(body.get("error"), dict):
            self.fail(f"{context}: expected error envelope {{'error': {{'code','message'}}}}, got {resp.describe()}")
        err = body["error"]
        code = err.get("code")
        message = err.get("message")
        if code not in code_tuple:
            self.fail(f"{context}: expected error code in {code_tuple}, got {resp.describe()}")
        if not isinstance(message, str) or not message.strip():
            self.fail(f"{context}: error.message must be a non-empty string, got {resp.describe()}")
        return err

    # -- HTTP API shorthands --------------------------------------------
    def api_get(
        self,
        d: H.Daemon,
        ns: str,
        *,
        key=None,
        schema=H.MISSING,
        components=H.MISSING,
        allow_stale=None,
        token=H.USE_DEFAULT_TOKEN,
    ) -> H.HttpResponse:
        body: dict = {"namespace": ns, "key": make_key(key=key, schema=schema, components=components)}
        if allow_stale is not None:
            body["allow_stale"] = allow_stale
        return d.request("POST", "/v1/get", body, token=token)

    def api_set(
        self,
        d: H.Daemon,
        ns: str,
        value: bytes,
        *,
        key=None,
        schema=H.MISSING,
        components=H.MISSING,
        ttl_ms=60000,
        token=H.USE_DEFAULT_TOKEN,
        **fields,
    ) -> H.HttpResponse:
        body: dict = {
            "namespace": ns,
            "key": make_key(key=key, schema=schema, components=components),
            "value": H.b64e(value),
            "ttl_ms": ttl_ms,
        }
        body.update({k: v for k, v in fields.items() if v is not None})
        return d.request("POST", "/v1/set", body, token=token)

    def api_delete(
        self,
        d: H.Daemon,
        ns: str,
        *,
        key=None,
        schema=H.MISSING,
        components=H.MISSING,
        expected_version=None,
        token=H.USE_DEFAULT_TOKEN,
    ) -> H.HttpResponse:
        body: dict = {"namespace": ns, "key": make_key(key=key, schema=schema, components=components)}
        if expected_version is not None:
            body["expected_version"] = expected_version
        return d.request("POST", "/v1/delete", body, token=token)

    def api_invalidate(self, d: H.Daemon, ns: str, tags: list[str], *, token=H.USE_DEFAULT_TOKEN) -> H.HttpResponse:
        return d.request("POST", "/v1/invalidate", {"namespace": ns, "tags": list(tags)}, token=token)

    def api_erase(
        self,
        d: H.Daemon,
        ns: str,
        *,
        all=None,
        subjects=H.MISSING,
        token=H.USE_DEFAULT_TOKEN,
    ) -> H.HttpResponse:
        body: dict = {"namespace": ns}
        if all is not None:
            body["all"] = all
        if subjects is not H.MISSING:
            body["subjects"] = list(subjects)
        return d.request("POST", "/v1/erase", body, token=token)

    def api_prune(self, d: H.Daemon, token=H.USE_DEFAULT_TOKEN) -> H.HttpResponse:
        return d.request("POST", "/v1/prune", {}, token=token)

    def api_stats(self, d: H.Daemon, token=H.USE_DEFAULT_TOKEN) -> H.HttpResponse:
        return d.request("GET", "/v1/stats", token=token)

    def set_ok(self, d: H.Daemon, ns: str, value: bytes, *, key=None, context: str = "set", **kw) -> dict:
        resp = self.api_set(d, ns, value, key=key, **kw)
        body = self.assert_ok(resp, context)
        self.assertIs(body.get("stored"), True, msg=f"{context}: expected stored=true, got {resp.describe()}")
        return body


# ===========================================================================
# 1. Lifecycle and discovery (spec section 5, plan 3.1 item 1)
# ===========================================================================

class TestLifecycle(SuiteACase):
    def test_serve_discovery_health_and_auth_gate(self):
        d = self.start_daemon(name="life")
        data = d.discovery
        self.assertIsInstance(data, dict)
        self.assertEqual(data.get("version"), 1)
        port = data.get("port")
        self.assertIsInstance(port, int, msg=f"daemon.json.port must be an int: {sorted(data.keys())}")
        self.assertGreater(port, 0)
        self.assertLessEqual(port, 65535)
        self.assertEqual(data.get("url"), f"http://127.0.0.1:{port}", msg="daemon.json.url must be http://127.0.0.1:<port>")
        self.assertEqual(data.get("pid"), d.proc.pid, msg="daemon.json.pid must be the daemon process id")
        token = data.get("token")
        self.assertIsInstance(token, str, msg="generated-token mode must write token to daemon.json")
        self.assertRegex(token, r"^[0-9a-f]{64}$", msg="generated token must be 32 random bytes as hex (64 lowercase hex chars)")
        started = data.get("started_at_ms")
        self.assertIsInstance(started, int)
        self.assertGreater(started, 1_700_000_000_000)
        self.assertLess(abs(H.now_ms() - started), 300_000, msg="started_at_ms should be current epoch milliseconds")
        cache_dir = Path(str(data.get("cache_dir")))
        self.assertTrue(cache_dir.is_absolute(), msg=f"cache_dir must be absolute, got {cache_dir}")
        self.assertEqual(norm_path(cache_dir), norm_path(d.home / "cache"), msg="cache_dir must be <home>/cache")
        self.assertTrue(cache_dir.is_dir(), msg="cache_dir must exist")
        self.assertTrue((d.home / "daemon.lock").exists(), msg="<home>/daemon.lock must exist while daemon runs")
        self.assertTrue((cache_dir / "cache.db").exists(), msg="<home>/cache/cache.db must exist while daemon runs")

        # /health is open and carries the specified fields
        health = self.assert_ok(d.request("GET", "/health", token=None), "GET /health without token")
        self.assertEqual(health.get("status"), "ok")
        self.assertEqual(health.get("name"), "agentcache")
        self.assertEqual(health.get("version"), "0.1.0")
        self.assertEqual(health.get("protocol"), 1)

        # Every /v1/* endpoint requires a bearer token -> 401 unauthorized
        ns = H.unique_name("authgate")
        unauth_cases = [
            ("GET /v1/stats", d.request("GET", "/v1/stats", token=None)),
            ("POST /v1/get", d.request("POST", "/v1/get", {"namespace": ns, "key": {"key": "a"}}, token=None)),
            (
                "POST /v1/set",
                d.request(
                    "POST",
                    "/v1/set",
                    {"namespace": ns, "key": {"key": "a"}, "value": H.b64e(b"x"), "ttl_ms": 1000},
                    token=None,
                ),
            ),
            ("POST /v1/delete", d.request("POST", "/v1/delete", {"namespace": ns, "key": {"key": "a"}}, token=None)),
            ("POST /v1/invalidate", d.request("POST", "/v1/invalidate", {"namespace": ns, "tags": ["t"]}, token=None)),
            ("POST /v1/erase", d.request("POST", "/v1/erase", {"namespace": ns, "all": True}, token=None)),
            ("POST /v1/prune", d.request("POST", "/v1/prune", {}, token=None)),
            ("POST /v1/admin/shutdown", d.request("POST", "/v1/admin/shutdown", {}, token=None)),
        ]
        for label, resp in unauth_cases:
            self.assert_error(resp, 401, "unauthorized", f"{label} without Authorization header")

        self.assert_error(d.request("GET", "/v1/stats", token="f" * 64), 401, "unauthorized", "wrong bearer token")
        self.assert_error(
            d.request("GET", "/v1/stats", token=None, headers={"Authorization": "Bearer"}),
            401,
            "unauthorized",
            "malformed empty bearer header",
        )
        self.assert_error(
            d.request("GET", "/v1/stats", token=None, headers={"Authorization": "Basic dXNlcjpwYXNz"}),
            401,
            "unauthorized",
            "non-bearer Authorization scheme",
        )

        # Unauthorized calls must not store anything and must not stop the daemon
        self.assertTrue(d.is_running(), "unauthenticated /v1/admin/shutdown must not stop the daemon")
        g = self.assert_ok(self.api_get(d, ns, key="a"), "get after unauthorized set")
        self.assertEqual(g.get("state"), "miss", msg="unauthenticated set must not store a value")
        self.assert_ok(self.api_stats(d), "authorized stats")

    def test_graceful_admin_shutdown_removes_discovery(self):
        d = self.start_daemon(name="shutdown")
        resp = d.shutdown_admin()
        body = self.assert_ok(resp, "POST /v1/admin/shutdown")
        self.assertIs(body.get("ok"), True, msg=f"shutdown response must be {{'ok': true}}: {resp.describe()}")
        self.assertTrue(d.wait_exit(10.0), msg=f"daemon did not exit after shutdown.\n{d.diagnostics()}")
        self.assertEqual(d.proc.returncode, 0, msg=f"graceful shutdown should exit 0:\n{d.diagnostics()}")
        self.assertTrue(
            H.wait_until(lambda: not (d.home / "daemon.json").exists(), 5.0),
            msg="graceful shutdown must remove <home>/daemon.json",
        )

    def test_cli_stop_shuts_down_cleanly(self):
        d = self.start_daemon(name="clistop")
        proc = H.run_cli(get_binary(), ["stop"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"`agentcache stop` failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip() or (proc.stderr or "").strip(), "`agentcache stop` produced no output")
        self.assertTrue(d.wait_exit(10.0), msg=f"daemon did not exit after `agentcache stop`.\n{d.diagnostics()}")
        self.assertEqual(d.proc.returncode, 0, msg=f"daemon exit code after `agentcache stop`:\n{d.diagnostics()}")
        self.assertTrue(
            H.wait_until(lambda: not (d.home / "daemon.json").exists(), 5.0),
            msg="`agentcache stop` must remove <home>/daemon.json",
        )

    def test_second_daemon_same_home_fails(self):
        d = self.start_daemon(name="lock")
        snapshot = json.loads((d.home / "daemon.json").read_text(encoding="utf-8"))
        env = H.base_env(home=d.home)
        cmd = [str(get_binary()), "serve", "--home", str(d.home)]
        try:
            second = subprocess.run(
                cmd,
                cwd=str(H.REPO_ROOT),
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=15.0,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
        except subprocess.TimeoutExpired:
            self.fail("second daemon on the same home did not exit within 15s; expected a clear lock failure")
        combined = H.redact_text((second.stdout or "") + "\n" + (second.stderr or ""), d.secrets)
        self.assertNotEqual(
            second.returncode, 0, msg=f"second daemon on the same home unexpectedly succeeded. output:\n{combined}"
        )
        low = combined.lower()
        self.assertTrue(
            any(word in low for word in ("lock", "already", "in use", "running")),
            msg=f"second daemon failed without a clear lock message (exit {second.returncode}):\n{combined}",
        )
        after = json.loads((d.home / "daemon.json").read_text(encoding="utf-8"))
        self.assertEqual(after.get("pid"), snapshot.get("pid"), "second daemon must not overwrite daemon.json")
        self.assertEqual(after.get("port"), snapshot.get("port"), "second daemon must not overwrite daemon.json")
        self.assertEqual(after.get("token"), snapshot.get("token"), "second daemon must not overwrite daemon.json")
        self.assertTrue(d.is_running(), "first daemon must stay alive after second daemon attempt")
        hb = self.assert_ok(d.request("GET", "/health", token=None), "health of first daemon after second attempt")
        self.assertEqual(hb.get("status"), "ok")

    def test_serve_uses_env_home_and_explicit_port(self):
        home = self.home("envhome")
        port = H.free_port()
        d = H.Daemon(get_binary(), home, port=port, label="envhome", use_home_flag=False)
        self.addCleanup(d.stop, False)
        d.start()
        disc = home / "daemon.json"
        self.assertTrue(disc.is_file(), msg="`serve` without --home must use AGENTCACHE_HOME and write <home>/daemon.json")
        data = json.loads(disc.read_text(encoding="utf-8"))
        self.assertEqual(data.get("port"), port, msg="--port N must bind the requested free port and publish it")
        self.assertEqual(data.get("url"), f"http://127.0.0.1:{port}")
        self.assertEqual(data.get("pid"), d.proc.pid)
        self.assertEqual(norm_path(data.get("cache_dir", "")), norm_path(home / "cache"))
        hb = self.assert_ok(d.request("GET", "/health", token=None), "health on explicit port")
        self.assertEqual(hb.get("status"), "ok")


# ===========================================================================
# 2. Core API semantics (spec sections 3.1, 3.2, 3.4, 3.6, 5)
# ===========================================================================

class TestCoreApi(SuiteACase):
    def test_set_get_fresh_raw_key(self):
        d = self.start_daemon(name="fresh")
        ns = H.unique_name("core")
        value = b"\x00\x01\x02hello-world\xff\xfe"
        resp = self.api_set(
            d,
            ns,
            value,
            key="k1",
            ttl_ms=60000,
            content_type="application/octet-stream",
            tags=["t1", "t2"],
            subjects=["subj:1"],
        )
        body = self.assert_ok(resp, "set raw key")
        self.assertIs(body.get("stored"), True)
        self.assertIs(body.get("persisted"), True, msg="default auto persistence of a non-restricted entry must reach disk")
        meta = body.get("entry")
        self.assertIsInstance(meta, dict)
        self.assertNotIn("value", meta, msg=f"EntryMetaWire must not contain value: {resp.describe()}")
        self.assertEqual(meta.get("content_type"), "application/octet-stream")
        self.assertEqual(meta.get("size_bytes"), len(value))
        self.assertIsInstance(meta.get("created_at_ms"), int)
        self.assertEqual(
            meta.get("fresh_until_ms"),
            meta["created_at_ms"] + 60000,
            msg="fresh_until_ms must equal created_at_ms + ttl_ms",
        )
        self.assertRegex(str(meta.get("version")), r"^[0-9a-f]{32}$", msg="version must be 32 hex chars")
        self.assertRegex(str(meta.get("checksum")), r"^[0-9a-f]{64}$", msg="checksum must be SHA-256 hex")
        self.assertEqual(meta.get("checksum"), H.sha256_hex(value))
        self.assertEqual(set(meta.get("tags") or []), {"t1", "t2"})
        self.assertEqual(meta.get("subjects"), ["subj:1"])
        self.assertIs(meta.get("persisted"), True)
        prov = meta.get("provenance")
        self.assertIsInstance(prov, dict, msg="EntryMeta must include provenance")
        self.assertEqual(prov.get("trust"), "untrusted", msg="default provenance trust must be untrusted")
        self.assertEqual(prov.get("sensitivity"), "internal", msg="default provenance sensitivity must be internal")

        g = self.assert_ok(self.api_get(d, ns, key="k1"), "get fresh raw key")
        self.assertEqual(g.get("state"), "fresh")
        entry = g.get("entry")
        self.assertIsInstance(entry, dict)
        self.assertEqual(H.b64d(entry["value"]), value)
        for field in (
            "content_type",
            "size_bytes",
            "created_at_ms",
            "fresh_until_ms",
            "version",
            "checksum",
            "tags",
            "subjects",
            "provenance",
            "persisted",
        ):
            self.assertEqual(entry.get(field), meta.get(field), msg=f"get entry.{field} differs from set meta")
        self.assertIs(entry.get("persisted"), True)

        default_ct = self.set_ok(d, ns, b"plain", key="k-default", ttl_ms=5000, context="set default content_type")
        self.assertEqual(default_ct["entry"].get("content_type"), "application/octet-stream")

    def test_get_miss_shape(self):
        d = self.start_daemon(name="miss")
        ns = H.unique_name("miss")
        g = self.assert_ok(self.api_get(d, ns, key="nope"), "raw key miss")
        self.assertEqual(g.get("state"), "miss")
        self.assertIsNone(g.get("entry"), msg=f"miss response must not carry an entry: {g}")
        g = self.assert_ok(self.api_get(d, ns, schema="some_schema", components={"a": 1}), "canonical key miss")
        self.assertEqual(g.get("state"), "miss")
        self.assertIsNone(g.get("entry"))

    def test_overwrite_updates_value_and_metadata(self):
        d = self.start_daemon(name="overwrite")
        ns = H.unique_name("overwrite")
        v1 = b"first-value"
        v2 = b"second-value-is-longer"
        m1 = self.set_ok(d, ns, v1, key="ow", ttl_ms=60000, tags=["old"], content_type="text/plain", context="set v1")["entry"]
        m2 = self.set_ok(d, ns, v2, key="ow", ttl_ms=30000, content_type="application/octet-stream", context="set v2")["entry"]
        self.assertNotEqual(m1.get("version"), m2.get("version"), "overwrite must create a new random version")
        self.assertNotEqual(m1.get("checksum"), m2.get("checksum"))
        g = self.assert_ok(self.api_get(d, ns, key="ow"), "get overwritten")
        self.assertEqual(g.get("state"), "fresh")
        e = g["entry"]
        self.assertEqual(H.b64d(e["value"]), v2)
        self.assertEqual(e.get("version"), m2.get("version"))
        self.assertEqual(e.get("checksum"), H.sha256_hex(v2))
        self.assertEqual(e.get("size_bytes"), len(v2))
        self.assertEqual(e.get("content_type"), "application/octet-stream")
        self.assertEqual(e.get("tags"), [])
        self.assertEqual(e["fresh_until_ms"] - e["created_at_ms"], 30000)

    def test_stale_window_opt_in(self):
        d = self.start_daemon(name="stale")
        ns = H.unique_name("stale")
        value = b"stale-window-value"
        meta = self.set_ok(d, ns, value, key="stale", ttl_ms=300, stale_ms=8000, context="set with stale window")["entry"]
        self.assertEqual(
            meta.get("stale_until_ms"),
            meta["fresh_until_ms"] + 8000,
            msg="stale_until_ms must equal fresh_until_ms + stale_ms",
        )
        fresh_until = meta["fresh_until_ms"]
        stale_until = meta["stale_until_ms"]
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="stale"), "fresh get")["state"], "fresh")

        sleep_until_ms(fresh_until + 120)
        self.assertLess(H.now_ms(), stale_until - 500, msg="test timing slipped past the stale window")

        g = self.assert_ok(self.api_get(d, ns, key="stale"), "get inside stale window (allow_stale omitted)")
        self.assertEqual(g.get("state"), "miss", msg="fresh-only default must miss inside the stale window")
        self.assertIsNone(g.get("entry"))
        g = self.assert_ok(self.api_get(d, ns, key="stale", allow_stale=False), "get inside stale window (allow_stale=false)")
        self.assertEqual(g.get("state"), "miss")
        self.assertIsNone(g.get("entry"))
        g = self.assert_ok(self.api_get(d, ns, key="stale", allow_stale=True), "get inside stale window (allow_stale=true)")
        self.assertEqual(g.get("state"), "stale")
        entry = g.get("entry")
        self.assertIsInstance(entry, dict)
        self.assertEqual(H.b64d(entry["value"]), value)
        self.assertEqual(entry.get("version"), meta.get("version"))
        self.assertEqual(entry.get("checksum"), meta.get("checksum"))
        self.assertEqual(entry.get("fresh_until_ms"), meta.get("fresh_until_ms"))
        self.assertEqual(entry.get("stale_until_ms"), meta.get("stale_until_ms"))

    def test_expired_entry_misses(self):
        d = self.start_daemon(name="expired")
        ns = H.unique_name("expired")
        m1 = self.set_ok(d, ns, b"expires", key="exp", ttl_ms=200, context="set expiring entry")["entry"]
        m2 = self.set_ok(d, ns, b"expires-stale", key="exp-stale", ttl_ms=200, stale_ms=300, context="set expiring stale entry")["entry"]
        end_ms = m1["fresh_until_ms"]
        if m2.get("stale_until_ms") is not None:
            end_ms = max(end_ms, m2["stale_until_ms"])
        sleep_until_ms(end_ms + 150)
        for key in ("exp", "exp-stale"):
            for allow in (None, False, True):
                label = f"allow_stale={allow}"
                g = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=allow), f"get {key} after expiry ({label})")
                self.assertEqual(g.get("state"), "miss", msg=f"{key} ({label}) must miss after expiry")
                self.assertIsNone(g.get("entry"))

    def test_delete_and_expected_version(self):
        d = self.start_daemon(name="delete")
        ns = H.unique_name("delete")
        self.set_ok(d, ns, b"deleteme", key="del", ttl_ms=60000)
        r = self.assert_ok(self.api_delete(d, ns, key="del"), "delete existing key")
        self.assertIs(r.get("deleted"), True)
        g = self.assert_ok(self.api_get(d, ns, key="del"), "get after delete")
        self.assertEqual(g.get("state"), "miss")
        r = self.assert_ok(self.api_delete(d, ns, key="del"), "delete missing key")
        self.assertIs(r.get("deleted"), False, msg="deleting a missing key must return deleted=false")

        m1 = self.set_ok(d, ns, b"v1", key="ev", ttl_ms=60000, context="set v1")["entry"]
        ver1 = m1["version"]
        r = self.assert_ok(
            self.api_delete(d, ns, key="ev", expected_version="0" * 32), "delete with mismatched expected_version"
        )
        self.assertIs(r.get("deleted"), False)
        g = self.assert_ok(self.api_get(d, ns, key="ev"), "get after mismatched delete")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"v1")
        self.assertEqual(g["entry"].get("version"), ver1)

        m2 = self.set_ok(d, ns, b"v2", key="ev", ttl_ms=60000, context="set v2")["entry"]
        ver2 = m2["version"]
        self.assertNotEqual(ver1, ver2)
        r = self.assert_ok(
            self.api_delete(d, ns, key="ev", expected_version=ver1),
            "delete with stale expected_version must not delete newer entry",
        )
        self.assertIs(r.get("deleted"), False)
        g = self.assert_ok(self.api_get(d, ns, key="ev"), "get after stale expected_version delete")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"v2")
        self.assertEqual(g["entry"].get("version"), ver2)

        r = self.assert_ok(self.api_delete(d, ns, key="ev", expected_version=ver2), "delete with matching expected_version")
        self.assertIs(r.get("deleted"), True)
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="ev"), "get after matching delete")["state"], "miss")

    def test_tag_invalidation(self):
        d = self.start_daemon(name="tags")
        ns = H.unique_name("tags")
        other_ns = H.unique_name("tagsother")
        self.set_ok(d, ns, b"a", key="ta", ttl_ms=60000, tags=["t1", "t2"])
        self.set_ok(d, ns, b"b", key="tb", ttl_ms=60000, tags=["t2"])
        self.set_ok(d, ns, b"c", key="tc", ttl_ms=60000, tags=["t3"])
        self.set_ok(d, other_ns, b"other", key="to", ttl_ms=60000, tags=["t2"])

        r = self.assert_ok(self.api_invalidate(d, ns, ["t2"]), "invalidate tag t2")
        gens = r.get("generations")
        self.assertIsInstance(gens, dict, msg=f"invalidate must return {{'generations': {{tag: n}}}}: {r}")
        self.assertIn("t2", gens)
        self.assertIsInstance(gens.get("t2"), int)
        self.assertGreaterEqual(gens["t2"], 1)

        for key in ("ta", "tb"):
            for allow in (None, True):
                g = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=allow), f"get {key} after tag invalidation")
                self.assertEqual(g.get("state"), "miss", msg=f"{key} must miss after tag t2 invalidation (allow_stale={allow})")
                self.assertIsNone(g.get("entry"))
        g = self.assert_ok(self.api_get(d, ns, key="tc"), "get untagged entry after invalidation")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"c")
        g = self.assert_ok(self.api_get(d, other_ns, key="to"), "get same tag in other namespace")
        self.assertEqual(g.get("state"), "fresh", msg="tag generations must be scoped to the namespace")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"other")

        r2 = self.assert_ok(self.api_invalidate(d, ns, ["t2"]), "invalidate tag t2 again")
        self.assertGreater(r2["generations"]["t2"], gens["t2"], msg="tag generation must increment on each invalidation")

        self.set_ok(d, ns, b"new", key="td", ttl_ms=60000, tags=["t2", "t1"])
        g = self.assert_ok(self.api_get(d, ns, key="td"), "get new entry with invalidated tag")
        self.assertEqual(g.get("state"), "fresh", msg="entries set after invalidation must be fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"new")

    def test_namespace_erase(self):
        d = self.start_daemon(name="erase")
        ns = H.unique_name("erase")
        other = H.unique_name("eraseother")
        self.set_ok(d, ns, b"one", key="e1", ttl_ms=60000, tags=["x"], subjects=["s:1"])
        self.set_ok(d, ns, b"two", key="e2", ttl_ms=60000)
        self.set_ok(d, other, b"keep", key="e1", ttl_ms=60000)

        self.assert_error(self.api_erase(d, ns, all=True, subjects=["s:1"]), 400, "invalid_input", "erase with both selectors")
        self.assert_error(self.api_erase(d, ns), 400, "invalid_input", "erase with neither selector")

        r = self.assert_ok(self.api_erase(d, ns, all=True), "erase namespace all=true")
        self.assertIsInstance(r.get("erased_entries"), int)
        self.assertEqual(r.get("erased_entries"), 2, msg=f"erased_entries should count the two entries in {ns}: {r}")
        for key in ("e1", "e2"):
            for allow in (None, True):
                g = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=allow), f"get {key} after namespace erase")
                self.assertEqual(g.get("state"), "miss", msg=f"{key} must miss after namespace erase")
        g = self.assert_ok(self.api_get(d, other, key="e1"), "get entry in other namespace after erase")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"keep")
        stats = self.assert_ok(self.api_stats(d), "stats after namespace erase")
        self.assertEqual(stats["disk"].get("entries"), 1, msg="namespace erase must delete the namespace rows from disk")

        self.set_ok(d, ns, b"again", key="e1", ttl_ms=60000)
        g = self.assert_ok(self.api_get(d, ns, key="e1"), "get after re-set into erased namespace")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"again")

    def test_subject_erase(self):
        d = self.start_daemon(name="subject")
        ns = H.unique_name("subject")
        self.set_ok(d, ns, b"s1", key="s1", ttl_ms=60000, subjects=["user:1"])
        self.set_ok(d, ns, b"s2", key="s2", ttl_ms=60000, subjects=["user:1", "user:2"])
        self.set_ok(d, ns, b"s3", key="s3", ttl_ms=60000, subjects=["user:3"])

        dup = self.set_ok(
            d, ns, b"dup", key="s4", ttl_ms=60000, subjects=["user:9", "user:9"], context="duplicate subjects must be deduplicated"
        )
        self.assertEqual(dup["entry"].get("subjects"), ["user:9"], msg="subjects must be deduplicated")

        r = self.assert_ok(self.api_erase(d, ns, subjects=["user:1"]), "erase subject user:1")
        self.assertEqual(r.get("erased_entries"), 2, msg=f"erasing user:1 should remove s1 and s2: {r}")
        for key in ("s1", "s2"):
            for allow in (None, True):
                g = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=allow), f"get {key} after subject erase")
                self.assertEqual(g.get("state"), "miss", msg=f"{key} must miss after subject erase")
        for key, expected in (("s3", b"s3"), ("s4", b"dup")):
            g = self.assert_ok(self.api_get(d, ns, key=key), f"get {key} after subject erase")
            self.assertEqual(g.get("state"), "fresh")
            self.assertEqual(H.b64d(g["entry"]["value"]), expected)

        r0 = self.assert_ok(self.api_erase(d, ns, subjects=["nobody"]), "erase subject matching no entry")
        self.assertEqual(r0.get("erased_entries"), 0)

    def test_raw_and_canonical_keys_and_jcs_order(self):
        d = self.start_daemon(name="keys")
        ns = H.unique_name("keys")
        raw_value = b"raw-value"
        canon_value = b"canonical-value"
        comp_a = {"z": 1, "a": {"y": [1, 2, {"b": True, "a": None}], "x": "é"}, "emoji": "😀"}
        comp_b = {"emoji": "😀", "a": {"x": "é", "y": [1, 2, {"a": None, "b": True}]}, "z": 1}

        raw_meta = self.set_ok(d, ns, raw_value, key="shared-name", ttl_ms=60000, context="set raw key")["entry"]
        canon_meta = self.set_ok(d, ns, canon_value, schema="schema_a", components=comp_a, ttl_ms=60000, context="set canonical key")["entry"]

        g = self.assert_ok(self.api_get(d, ns, key="shared-name"), "get raw key")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), raw_value)
        self.assertEqual(g["entry"].get("version"), raw_meta.get("version"))

        g = self.assert_ok(self.api_get(d, ns, schema="schema_a", components=comp_b), "get canonical key with reordered components")
        self.assertEqual(g.get("state"), "fresh", msg="component key order must not change the canonical key (RFC 8785 JCS)")
        self.assertEqual(H.b64d(g["entry"]["value"]), canon_value)
        self.assertEqual(g["entry"].get("version"), canon_meta.get("version"))
        self.assertEqual(g["entry"].get("checksum"), canon_meta.get("checksum"))

        # Raw and canonical keys are distinct key spaces: neither shadows the other
        self.assertEqual(self.assert_ok(self.api_get(d, ns, schema="schema_b", components=comp_b), "other schema")["state"], "miss")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, schema="schema_a", components={"a": 1}), "other components")["state"], "miss")

        value_cases = [
            ("list", [1, "a", {"b": 2, "a": 1}], [1, "a", {"a": 1, "b": 2}]),
            ("number", 42, 42),
            ("string", "hello", "hello"),
            ("bool", True, True),
            ("null", None, None),
            ("object-empty", {}, {}),
        ]
        for index, (label, comp_set, comp_get) in enumerate(value_cases):
            schema = f"schema_val_{index}"
            self.set_ok(d, ns, label.encode(), schema=schema, components=comp_set, ttl_ms=60000, context=f"set canonical components {label}")
            g = self.assert_ok(self.api_get(d, ns, schema=schema, components=comp_get), f"get canonical components {label}")
            self.assertEqual(g.get("state"), "fresh", msg=f"components={label!r} must roundtrip")
            self.assertEqual(H.b64d(g["entry"]["value"]), label.encode())

        g = self.assert_ok(self.api_get(d, ns, schema="schema_val_0", components=[1, "a", {"a": 1, "b": 3}]), "different list components")
        self.assertEqual(g.get("state"), "miss")

        # Key spec validation
        both = d.request(
            "POST",
            "/v1/set",
            {"namespace": ns, "key": {"key": "k", "schema": "s", "components": 1}, "value": H.b64e(b"x"), "ttl_ms": 1000},
        )
        self.assert_error(both, 400, "invalid_input", "key object with both raw key and schema/components")
        self.assert_error(
            d.request("POST", "/v1/get", {"namespace": ns, "key": {}}), 400, "invalid_input", "key object with neither form"
        )
        self.assert_error(
            d.request("POST", "/v1/get", {"namespace": ns, "key": {"schema": "only_schema"}}),
            400,
            "invalid_input",
            "canonical key object missing components",
        )
        self.assert_error(
            d.request("POST", "/v1/get", {"namespace": ns, "key": {"components": {"a": 1}}}),
            400,
            "invalid_input",
            "canonical key object missing schema",
        )

        # Raw key byte bounds
        self.set_ok(d, ns, b"k1024", key="k" * 1024, ttl_ms=5000, context="1024-byte raw key accepted")
        self.assert_error(self.api_set(d, ns, b"x", key="k" * 1025, ttl_ms=5000), 400, "invalid_input", "1025-byte raw key")
        mb_key = "é" * 512  # 1024 UTF-8 bytes
        self.assertEqual(len(mb_key.encode("utf-8")), 1024)
        self.set_ok(d, ns, b"mb", key=mb_key, ttl_ms=5000, context="1024-byte UTF-8 raw key accepted")
        self.assert_error(
            self.api_set(d, ns, b"x", key=mb_key + "a", ttl_ms=5000), 400, "invalid_input", "1025-byte UTF-8 raw key"
        )
        self.assert_error(self.api_get(d, ns, key=""), 400, "invalid_input", "empty raw key")

        # Schema bounds / identifier characters
        self.set_ok(d, ns, b"ok", schema="schema_1", components={"a": 1}, ttl_ms=5000, context="valid schema accepted")
        for bad_schema in ("", "bad schema!", "s" * 129):
            resp = self.api_set(d, ns, b"x", schema=bad_schema, components={"a": 1}, ttl_ms=5000)
            self.assert_error(resp, 400, "invalid_input", f"invalid schema {bad_schema[:20]!r}")

        # JCS size limit: components whose canonical JSON exceeds 64 KiB are rejected
        big = self.api_set(d, ns, b"x", schema="big_schema", components={"big": "x" * 70000}, ttl_ms=5000)
        self.assert_error(
            big,
            (400, 413, 422),
            ("invalid_input", "too_large", "policy_violation"),
            "canonical components whose JCS exceeds 64 KiB",
        )

    def test_request_validation_and_error_envelope(self):
        d = self.start_daemon(name="validation")
        ns = H.unique_name("validation")
        self.assert_error(d.request("POST", "/v1/get", raw_body="{not-json"), 400, "invalid_input", "malformed JSON body")
        shape_cases = [
            ("get missing namespace", "POST", "/v1/get", {"key": {"key": "x"}}),
            ("get missing key", "POST", "/v1/get", {"namespace": ns}),
            ("set missing value", "POST", "/v1/set", {"namespace": ns, "key": {"key": "x"}, "ttl_ms": 1000}),
            ("set missing ttl_ms", "POST", "/v1/set", {"namespace": ns, "key": {"key": "x"}, "value": H.b64e(b"x")}),
            (
                "set ttl_ms wrong type",
                "POST",
                "/v1/set",
                {"namespace": ns, "key": {"key": "x"}, "value": H.b64e(b"x"), "ttl_ms": "soon"},
            ),
            (
                "set value invalid base64",
                "POST",
                "/v1/set",
                {"namespace": ns, "key": {"key": "x"}, "value": "!!!not-base64!!!", "ttl_ms": 1000},
            ),
            (
                "get allow_stale wrong type",
                "POST",
                "/v1/get",
                {"namespace": ns, "key": {"key": "x"}, "allow_stale": "yes"},
            ),
        ]
        for label, method, path, body in shape_cases:
            resp = d.request(method, path, body)
            self.assert_error(resp, (400, 422), "invalid_input", label)
        self.assert_error(
            self.api_set(d, ns, b"x", key="p", ttl_ms=1000, persistence="sometimes"),
            400,
            "invalid_input",
            "unknown persistence mode",
        )
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="x"), "get after rejected sets")["state"], "miss")

    def test_provenance_roundtrip_defaults_and_validation(self):
        d = self.start_daemon(name="provenance")
        ns = H.unique_name("prov")
        meta = self.set_ok(d, ns, b"p0", key="p0", ttl_ms=60000)["entry"]
        prov = meta.get("provenance")
        self.assertIsInstance(prov, dict)
        self.assertEqual(prov.get("trust"), "untrusted")
        self.assertEqual(prov.get("sensitivity"), "internal")

        full = {
            "source": "suite-a",
            "producer": "integration",
            "uri": "https://example.test/item/1",
            "retrieved_at_ms": 1_700_000_000_000,
            "trust": "external",
            "sensitivity": "public",
        }
        self.set_ok(d, ns, b"p1", key="p1", ttl_ms=60000, provenance=full)
        g = self.assert_ok(self.api_get(d, ns, key="p1"), "get provenance entry")
        self.assertEqual(g.get("state"), "fresh")
        got = g["entry"].get("provenance")
        self.assertIsInstance(got, dict)
        for field, expected in full.items():
            self.assertEqual(got.get(field), expected, msg=f"provenance.{field} must roundtrip")

        for index, trust in enumerate(("trusted", "internal", "external", "untrusted")):
            meta = self.set_ok(d, ns, f"t{index}".encode(), key=f"trust-{index}", ttl_ms=60000, provenance={"trust": trust})["entry"]
            self.assertEqual(meta["provenance"].get("trust"), trust)
            self.assertEqual(meta["provenance"].get("sensitivity"), "internal")
        for index, sensitivity in enumerate(("public", "internal", "confidential", "restricted")):
            meta = self.set_ok(
                d,
                ns,
                f"s{index}".encode(),
                key=f"sens-{index}",
                ttl_ms=60000,
                provenance={"sensitivity": sensitivity},
                persistence="memory",
            )["entry"]
            self.assertEqual(meta["provenance"].get("sensitivity"), sensitivity)
            self.assertEqual(meta["provenance"].get("trust"), "untrusted")

        partial = self.set_ok(d, ns, b"p3", key="p3", ttl_ms=60000, provenance={"source": "only-source"})["entry"]["provenance"]
        self.assertEqual(partial.get("source"), "only-source")
        self.assertEqual(partial.get("trust"), "untrusted")
        self.assertEqual(partial.get("sensitivity"), "internal")

        long_uri = "https://example.test/" + "u" * (512 - len("https://example.test/"))
        self.assertEqual(len(long_uri), 512)
        self.set_ok(
            d,
            ns,
            b"bounds",
            key="prov-bounds",
            ttl_ms=60000,
            provenance={"source": "s" * 256, "producer": "p" * 128, "uri": long_uri},
            context="provenance at maximum field lengths",
        )

        invalid_cases = [
            ("trust enumeration", {"trust": "root"}),
            ("sensitivity enumeration", {"sensitivity": "secret"}),
            ("source over 256", {"source": "s" * 257}),
            ("producer over 128", {"producer": "p" * 129}),
            ("uri over 512", {"uri": "https://example.test/" + "u" * (513 - len("https://example.test/"))}),
            ("negative retrieved_at_ms", {"retrieved_at_ms": -1}),
            ("string retrieved_at_ms", {"retrieved_at_ms": "yesterday"}),
        ]
        for index, (label, prov) in enumerate(invalid_cases):
            resp = self.api_set(d, ns, b"x", key=f"bad-prov-{index}", ttl_ms=60000, provenance=prov)
            self.assert_error(resp, (400, 422), "invalid_input", f"invalid provenance: {label}")

    def test_stats_shape_and_basic_counters(self):
        d = self.start_daemon(name="stats")
        ns = H.unique_name("stats")
        d.request("GET", "/v1/stats", token=None)  # unauthorized counter
        self.set_ok(d, ns, b"st", key="k", ttl_ms=60000, tags=["tg"])
        self.assert_ok(self.api_invalidate(d, ns, ["tg"]), "invalidate for stats")

        stats = self.assert_ok(self.api_stats(d), "GET /v1/stats")
        for part in ("core", "disk", "server"):
            self.assertIsInstance(stats.get(part), dict, msg=f"stats.{part} must be an object")
        core = stats["core"]
        disk = stats["disk"]
        server = stats["server"]
        for key in ("tags_invalidated", "load_attempts", "load_coalesced"):
            self.assertIn(key, core, msg=f"core stats missing {key}: {sorted(core.keys())}")
            self.assertIsInstance(core[key], int)
        self.assertGreaterEqual(core["tags_invalidated"], 1)
        self.assertEqual(disk.get("engine"), "sqlite")
        self.assertIsInstance(disk.get("sqlite_version"), str)
        self.assertTrue(disk.get("sqlite_version"), msg="disk.sqlite_version must be a non-empty string")
        for key in (
            "entries",
            "bytes",
            "blob_files",
            "blob_bytes",
            "reads",
            "writes",
            "deletes",
            "evictions",
            "corruptions",
            "quarantined",
        ):
            self.assertIn(key, disk, msg=f"disk stats missing {key}: {sorted(disk.keys())}")
            self.assertIsInstance(disk[key], int)
            self.assertGreaterEqual(disk[key], 0)
        self.assertIs(disk.get("encryption_enabled"), False)
        self.assertGreaterEqual(disk["writes"], 1, msg="persisted set must increment disk.writes")
        for key in ("leases_acquired", "lease_waits", "lease_releases", "unauthorized"):
            self.assertIn(key, server, msg=f"server stats missing {key}: {sorted(server.keys())}")
            self.assertIsInstance(server[key], int)
        self.assertGreaterEqual(server["unauthorized"], 1)


# ===========================================================================
# 3. Python client against the live daemon (spec section 6, plan 3.1 item 3)
# ===========================================================================

class TestPythonClient(SuiteACase):
    def _new_client(self, *, home: Path | None = None, base_url: str | None = None, token: str | None = None):
        cache_client, error_cls = H.python_client_symbols()
        client = H.make_client(cache_client, home=home, base_url=base_url, token=token)
        self.addCleanup(H.close_client, client)
        return client, error_cls

    def _expect_client_error(self, fn, error_cls, *, statuses, codes, context: str):
        status_tuple = (statuses,) if isinstance(statuses, int) else tuple(statuses)
        code_tuple = (codes,) if isinstance(codes, str) else tuple(codes)
        try:
            result = fn()
        except error_cls as exc:
            code = getattr(exc, "code", None)
            status = getattr(exc, "status", None)
            message = getattr(exc, "message", None)
            self.assertIn(status, status_tuple, msg=f"{context}: unexpected AgentCacheError.status={status!r} code={code!r} message={message!r}")
            self.assertIn(code, code_tuple, msg=f"{context}: unexpected AgentCacheError.code={code!r} status={status!r} message={message!r}")
            self.assertIsInstance(message, str, msg=f"{context}: AgentCacheError.message must be str, got {type(message).__name__}")
            self.assertTrue(message.strip(), msg=f"{context}: AgentCacheError.message must not be empty")
            return exc
        except Exception as exc:  # noqa: BLE001
            self.fail(f"{context}: expected AgentCacheError, got {type(exc).__name__}: {exc}")
        else:
            self.fail(f"{context}: expected AgentCacheError, but the call returned {result!r}")

    def test_python_discovery_home_env_and_overrides(self):
        d = self.start_daemon(name="pydisc")
        empty_home = self.tmp / "empty_home"
        empty_home.mkdir()

        client, error_cls = self._new_client(home=d.home)
        self.assertEqual(stats_part(client.stats(), "disk").get("engine"), "sqlite", msg="CacheClient(home=...) discovery")

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("AGENTCACHE_TOKEN", None)
            os.environ["AGENTCACHE_HOME"] = str(d.home)
            env_client, _ = self._new_client()
            self.assertEqual(
                stats_part(env_client.stats(), "disk").get("engine"),
                "sqlite",
                msg="CacheClient() must discover daemon.json via AGENTCACHE_HOME",
            )

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("AGENTCACHE_TOKEN", None)
            os.environ["AGENTCACHE_HOME"] = str(empty_home)
            override_client, _ = self._new_client(base_url=d.url, token=d.token)
            self.assertEqual(
                stats_part(override_client.stats(), "disk").get("engine"),
                "sqlite",
                msg="explicit base_url/token must override discovery",
            )
            bad_client, _ = self._new_client(base_url=d.url, token="0" * 64)
            self._expect_client_error(
                lambda: bad_client.stats(),
                error_cls,
                statuses=401,
                codes="unauthorized",
                context="stats with explicit wrong token",
            )

    def test_python_bytes_text_json_roundtrip(self):
        d = self.start_daemon(name="pyrt")
        ns = H.unique_name("pyrt")
        client, _ = self._new_client(home=d.home)

        raw = b"\x00\x01\x02suite-a-binary\xff\xfe\x80"
        res = H.client_set(client, ns, key="bytes-key", value=raw, ttl_ms=60000)
        self.assertIs(H.obj_field(res, "stored", None), True, msg=f"SetResult.stored must be True: {res!r}")
        self.assertIs(H.obj_field(res, "persisted", None), True, msg=f"SetResult.persisted must be True for auto: {res!r}")
        g = H.client_get(client, ns, key="bytes-key")
        self.assertEqual(H.client_result_state(g), "fresh")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g)), raw)
        he = self.assert_ok(self.api_get(d, ns, key="bytes-key"), "http get bytes-key")["entry"]
        self.assertEqual(H.b64d(he["value"]), raw)

        text_value = "héllo wörld 世界 🚀\nline2"
        H.client_set(client, ns, key="text-key", value=text_value, ttl_ms=60000)
        g = H.client_get(client, ns, key="text-key")
        self.assertEqual(H.client_result_state(g), "fresh")
        entry = H.client_result_entry(g)
        self.assertEqual(H.client_entry_bytes(entry), text_value.encode("utf-8"))
        self.assertEqual(H.client_entry_text(entry), text_value)
        he = self.assert_ok(self.api_get(d, ns, key="text-key"), "http get text-key")["entry"]
        self.assertEqual(H.b64d(he["value"]), text_value.encode("utf-8"))

        obj = {"message": "héllo", "n": 3, "flag": True, "none": None, "nested": [1, 2, {"k": "v"}]}
        H.client_set(client, ns, key="json-key", value=obj, ttl_ms=60000)
        g = H.client_get(client, ns, key="json-key")
        self.assertEqual(H.client_result_state(g), "fresh")
        entry = H.client_result_entry(g)
        self.assertEqual(H.client_entry_json(entry), obj)
        self.assertEqual(json.loads(H.client_entry_bytes(entry).decode("utf-8")), obj)
        he = self.assert_ok(self.api_get(d, ns, key="json-key"), "http get json-key")["entry"]
        self.assertEqual(json.loads(H.b64d(he["value"]).decode("utf-8")), obj)

    def test_python_get_or_load_miss_hit_and_loader_types(self):
        d = self.start_daemon(name="pygol")
        ns = H.unique_name("pygol")
        client, _ = self._new_client(home=d.home)
        raw = b"gol-bytes\x00\xff"
        text_val = "gol-tëxt 世界"
        obj = {"x": 1, "y": ["a", True, None]}
        tuple_text = "# gol tuple"
        cases = [
            ("bytes", lambda: raw, raw, "application/octet-stream", None),
            ("text", lambda: text_val, text_val.encode("utf-8"), "text/plain", None),
            ("json", lambda: obj, None, "application/json", obj),
            ("tuple", lambda: (tuple_text, "text/markdown"), tuple_text.encode("utf-8"), "text/markdown", None),
        ]
        for name, factory, expected_bytes, expected_ct, expected_json in cases:
            key = f"gol-{name}"
            pre = self.assert_ok(self.api_get(d, ns, key=key), f"pre get {name}")
            self.assertEqual(pre.get("state"), "miss")
            calls = {"n": 0}

            def loader(_factory=factory, _calls=calls):
                _calls["n"] += 1
                return _factory()

            first = H.client_get_or_load(client, ns, key=key, loader=loader, ttl_ms=60000)
            self.assertEqual(calls["n"], 1, msg=f"{name}: loader must run exactly once on miss")
            self.assertEqual(H.client_result_state(first), "fresh", msg=f"{name}: state after load")
            entry1 = H.client_result_entry(first)
            self.assertIsNotNone(entry1)
            self.assertEqual(
                H.base_content_type(H.client_entry_content_type(entry1)),
                expected_ct,
                msg=f"{name}: content_type from get_or_load loader",
            )
            if expected_json is not None:
                self.assertEqual(H.client_entry_json(entry1), expected_json)
            else:
                self.assertEqual(H.client_entry_bytes(entry1), expected_bytes)
            version1 = H.obj_field(entry1, "version", None) if H.has_field(entry1, "version") else None

            second = H.client_get_or_load(client, ns, key=key, loader=loader, ttl_ms=60000)
            self.assertEqual(calls["n"], 1, msg=f"{name}: loader must not run again on a fresh hit")
            self.assertEqual(H.client_result_state(second), "fresh")
            entry2 = H.client_result_entry(second)
            if expected_json is not None:
                self.assertEqual(H.client_entry_json(entry2), expected_json)
            else:
                self.assertEqual(H.client_entry_bytes(entry2), expected_bytes)
            if version1 is not None:
                self.assertEqual(H.obj_field(entry2, "version", None), version1, msg=f"{name}: fresh hit version must match")

            http_body = self.assert_ok(self.api_get(d, ns, key=key), f"http get {name}")
            self.assertEqual(http_body.get("state"), "fresh")
            hen = http_body["entry"]
            self.assertEqual(H.base_content_type(hen.get("content_type")), expected_ct, msg=f"{name}: server content_type")
            if expected_json is not None:
                self.assertEqual(json.loads(H.b64d(hen["value"]).decode("utf-8")), expected_json)
            else:
                self.assertEqual(H.b64d(hen["value"]), expected_bytes)

    def test_python_get_or_load_coalesces_across_processes(self):
        d = self.start_daemon(name="pycoal")
        ns = H.unique_name("pycoal")
        key = "coalesce-key"
        marker_dir = self.tmp / "py_markers"
        marker_dir.mkdir()
        barrier = self.tmp / "py_go"
        value = b"py-coalesced-" + os.urandom(12)
        env = H.base_env(extra={"SUITE_A_LOADER_SLEEP": "1.2"}, home=d.home)
        existing = os.environ.get("PYTHONPATH", "")
        env["PYTHONPATH"] = os.pathsep.join([str(p) for p in H.python_client_paths()] + ([existing] if existing else []))
        procs = []
        for _ in range(4):
            procs.append(
                subprocess.Popen(
                    [
                        sys.executable,
                        "-c",
                        PY_COALESCE_SCRIPT,
                        str(d.home),
                        ns,
                        key,
                        str(marker_dir),
                        str(barrier),
                        H.b64e(value),
                        "6000",
                        "25000",
                    ],
                    cwd=str(H.REPO_ROOT),
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
                )
            )
        barrier.write_text("go", encoding="utf-8")
        outcomes = collect_procs(procs, timeout=35.0)
        total_loader_calls = 0
        for proc, rc, out, err, timed_out in outcomes:
            tail = H.redact_text(out + "\n" + err, d.secrets)[-2500:]
            self.assertFalse(timed_out, msg=f"coalescing child timed out.\n{tail}")
            self.assertEqual(rc, 0, msg=f"coalescing child failed (exit {rc}):\n{tail}")
            lines = [line for line in out.splitlines() if line.startswith("__SUITE_A_PY_RESULT__")]
            self.assertTrue(lines, msg=f"coalescing child printed no result:\n{tail}")
            res = json.loads(lines[-1][len("__SUITE_A_PY_RESULT__"):])
            self.assertEqual(res.get("state"), "fresh", msg=f"coalescing child state: {res}")
            calls = res.get("loader_calls")
            self.assertIn(calls, (0, 1), msg=f"coalescing child result: {res}")
            total_loader_calls += calls
            self.assertEqual(base64.b64decode(res["bytes_b64"]), value)
        self.assertEqual(
            total_loader_calls, 1, msg=f"the loader must execute exactly once across 4 concurrent processes (total calls={total_loader_calls})"
        )
        marker_files = list(marker_dir.iterdir())
        self.assertEqual(
            len(marker_files), 1, msg=f"loader should execute exactly once across 4 concurrent processes, ran {len(marker_files)} times"
        )
        http_body = self.assert_ok(self.api_get(d, ns, key=key), "http get after coalesced load")
        self.assertEqual(http_body.get("state"), "fresh")
        self.assertEqual(H.b64d(http_body["entry"]["value"]), value)

    def test_python_get_or_load_loader_error_releases_lease(self):
        d = self.start_daemon(name="pyerr")
        ns = H.unique_name("pyerrle")
        key = "lease-key"
        client, _ = self._new_client(home=d.home)

        def bad_loader():
            raise RuntimeError("suite-a loader failure")

        first_exc = None
        try:
            H.client_get_or_load(client, ns, key=key, loader=bad_loader, ttl_ms=60000, lease_ms=4000, wait_timeout_ms=10000)
        except Exception as exc:  # noqa: BLE001
            first_exc = exc
        self.assertIsNotNone(first_exc, "loader error must propagate to the get_or_load caller")
        if isinstance(first_exc, AssertionError) and "does not accept required keyword" in str(first_exc):
            self.fail(str(first_exc))

        http_body = self.assert_ok(self.api_get(d, ns, key=key), "get after failed loader")
        self.assertEqual(http_body.get("state"), "miss", "a failed loader must not store a value")

        calls = {"n": 0}

        def good_loader():
            calls["n"] += 1
            return b"recovered-value"

        t0 = time.monotonic()
        second = H.client_get_or_load(client, ns, key=key, loader=good_loader, ttl_ms=60000, lease_ms=4000, wait_timeout_ms=10000)
        elapsed = time.monotonic() - t0
        self.assertEqual(calls["n"], 1)
        self.assertEqual(H.client_result_state(second), "fresh")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(second)), b"recovered-value")
        self.assertLess(
            elapsed,
            2.5,
            msg=f"second get_or_load took {elapsed:.2f}s with lease_ms=4000; the failed loader likely did not release its lease promptly",
        )

    def test_python_stale_opt_in(self):
        d = self.start_daemon(name="pystale")
        ns = H.unique_name("pystale")
        key = "stale-py"
        value = b"python-stale-value"
        client, _ = self._new_client(home=d.home)
        H.client_set(client, ns, key=key, value=value, ttl_ms=400, stale_ms=6000)
        fresh_meta = self.assert_ok(self.api_get(d, ns, key=key), "http get fresh stale-key")["entry"]
        fresh_until = fresh_meta["fresh_until_ms"]
        stale_until = fresh_meta["stale_until_ms"]
        self.assertEqual(stale_until - fresh_until, 6000)
        sleep_until_ms(fresh_until + 120)
        self.assertLess(H.now_ms(), stale_until - 500, msg="test timing slipped past the stale window")

        g0 = H.client_get(client, ns, key=key)
        self.assertEqual(H.client_result_state(g0), "miss", msg="default Python get must be fresh-only")
        self.assertIsNone(H.client_result_entry(g0))
        g1 = H.client_get(client, ns, key=key, allow_stale=False)
        self.assertEqual(H.client_result_state(g1), "miss")
        self.assertIsNone(H.client_result_entry(g1))
        g2 = H.client_get(client, ns, key=key, allow_stale=True)
        self.assertEqual(H.client_result_state(g2), "stale", msg="Python get(allow_stale=True) must return state stale")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g2)), value)
        http_stale = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=True), "http stale get")
        self.assertEqual(http_stale.get("state"), "stale")
        self.assertEqual(H.b64d(http_stale["entry"]["value"]), value)

    def test_python_error_mapping(self):
        d = self.start_daemon(name="pyerrors")
        ns = H.unique_name("pyerrors")
        client, error_cls = self._new_client(home=d.home)
        exc = self._expect_client_error(
            lambda: H.client_get(client, "bad..ns", key="k"),
            error_cls,
            statuses=(0, 400),
            codes="invalid_input",
            context="get with invalid namespace",
        )
        self.assertIsInstance(exc, error_cls)
        self._expect_client_error(
            lambda: H.client_set(client, ns, key="ttl0", value=b"x", ttl_ms=0),
            error_cls,
            statuses=(0, 400, 422),
            codes=("invalid_input", "policy_violation"),
            context="set with ttl_ms=0",
        )
        cache_client, error_cls = H.python_client_symbols()
        bad = H.make_client(cache_client, base_url=d.url, token="0" * 64)
        self.addCleanup(H.close_client, bad)
        self._expect_client_error(
            lambda: H.client_get(bad, ns, key="k"),
            error_cls,
            statuses=401,
            codes="unauthorized",
            context="get with wrong token",
        )

    def test_python_stats_admin(self):
        d = self.start_daemon(name="pystats")
        ns = H.unique_name("pystats")
        key = "stats-key"
        client, _ = self._new_client(home=d.home)
        H.client_get_or_load(client, ns, key=key, loader=lambda: b"stats-value", ttl_ms=60000)
        stats = client.stats()
        core = stats_part(stats, "core")
        disk = stats_part(stats, "disk")
        server = stats_part(stats, "server")
        for name, part in (("core", core), ("disk", disk), ("server", server)):
            self.assertIsInstance(part, dict, msg=f"stats().{name} must be a mapping, got {type(part).__name__}")
        self.assertEqual(disk.get("engine"), "sqlite")
        self.assertIs(disk.get("encryption_enabled"), False)
        for field in ("entries", "bytes", "blob_files", "blob_bytes", "reads", "writes", "deletes", "evictions", "corruptions", "quarantined"):
            self.assertIn(field, disk, msg=f"DiskStats missing {field}: {sorted(disk.keys())}")
        for field in ("leases_acquired", "lease_waits", "lease_releases", "unauthorized"):
            self.assertIn(field, server, msg=f"server stats missing {field}: {sorted(server.keys())}")
        self.assertGreaterEqual(
            server.get("leases_acquired", 0), 1, msg=f"get_or_load should acquire a daemon lease: server={server}"
        )

    def test_python_delete_invalidate_and_canonical_keys(self):
        d = self.start_daemon(name="pyops")
        ns = H.unique_name("pyops")
        client, _ = self._new_client(home=d.home)
        H.client_set(client, ns, key="del-me", value=b"gone", ttl_ms=60000)
        del_res = H.client_delete(client, ns, "del-me")
        http_body = self.assert_ok(self.api_get(d, ns, key="del-me"), "get after Python client delete")
        self.assertEqual(http_body.get("state"), "miss")
        if H.has_field(del_res, "deleted"):
            self.assertIs(H.obj_field(del_res, "deleted"), True)

        self.set_ok(d, ns, b"tagged", key="tag-me", ttl_ms=60000, tags=["py-tag"])
        inv_res = client.invalidate(ns, ["py-tag"])
        http_body = self.assert_ok(self.api_get(d, ns, key="tag-me"), "get after Python client invalidate")
        self.assertEqual(http_body.get("state"), "miss")
        if H.has_field(inv_res, "generations"):
            self.assertIn("py-tag", H.obj_field(inv_res, "generations"))

        comp_a = {"z": 1, "a": {"y": 2, "x": 3}}
        comp_b = {"a": {"x": 3, "y": 2}, "z": 1}
        H.client_set(client, ns, schema="py_schema", components=comp_a, value=b"py-canonical", ttl_ms=60000)
        http_body = self.assert_ok(
            self.api_get(d, ns, schema="py_schema", components=comp_b), "http get canonical set by Python client"
        )
        self.assertEqual(http_body.get("state"), "fresh", msg="Python client canonical key must match HTTP canonical key")
        self.assertEqual(H.b64d(http_body["entry"]["value"]), b"py-canonical")

        self.set_ok(
            d,
            ns,
            b"http-canonical",
            schema="py_schema_two",
            components={"b": [1, {"d": 4, "c": 3}], "a": "é"},
            ttl_ms=60000,
        )
        g = H.client_get(client, ns, schema="py_schema_two", components={"a": "é", "b": [1, {"c": 3, "d": 4}]})
        self.assertEqual(H.client_result_state(g), "fresh", msg="Python client canonical get must ignore component key order")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g)), b"http-canonical")


# ===========================================================================
# 3b. TypeScript client against the live daemon (spec section 6, plan 3.1 item 3)
# ===========================================================================

class TestTypeScriptClient(SuiteACase):
    def _run(self, d: H.Daemon, scenario: str, **args) -> dict:
        payload = {
            "scenario": scenario,
            "url": d.url,
            "home": str(d.home),
            "token": d.token,
            "extraSecrets": d.secrets,
        }
        payload.update(args)
        return H.run_ts_driver(payload, secrets_=d.secrets + [d.token or ""], timeout=45.0)

    def test_ts_bytes_text_json_roundtrip(self):
        d = self.start_daemon(name="tsrt")
        ns = H.unique_name("tsrt")
        raw = b"\x00\x01\x02ts-binary\xff\xfe\x80"
        text_value = "héllo wörld 世界 🚀\nline2"
        json_value = {"message": "héllo", "n": 3, "flag": True, "none": None, "nested": [1, 2, {"k": "v"}]}
        res = self._run(
            d,
            "roundtrip",
            ns=ns,
            bytesKey="bytes-key",
            textKey="text-key",
            jsonKey="json-key",
            bytesB64=H.b64e(raw),
            textValue=text_value,
            jsonValue=json_value,
        )
        for label in ("bytes", "text", "json"):
            s = res.get(f"set_{label}") or {}
            self.assertIs(s.get("stored"), True, msg=f"TS SetResult.stored must be true for {label}: {s}")
            self.assertIs(s.get("persisted"), True, msg=f"TS SetResult.persisted must be true for default persistence ({label}): {s}")
        gb = res.get("get_bytes") or {}
        self.assertEqual(gb.get("state"), "fresh")
        self.assertEqual(H.b64d(gb["entry"]["bytes_b64"]), raw)
        gt = res.get("get_text") or {}
        self.assertEqual(gt.get("state"), "fresh")
        self.assertEqual(H.b64d(gt["entry"]["bytes_b64"]), text_value.encode("utf-8"))
        self.assertEqual(gt["entry"].get("text"), text_value, msg="TS entry.text should decode UTF-8 value")
        gj = res.get("get_json") or {}
        self.assertEqual(gj.get("state"), "fresh")
        self.assertTrue(res.get("json_ok"), msg=f"TS entry.json must roundtrip the JSON value: {res.get('json_error')}")

        h = self.assert_ok(self.api_get(d, ns, key="bytes-key"), "http get ts bytes-key")["entry"]
        self.assertEqual(H.b64d(h["value"]), raw)
        h = self.assert_ok(self.api_get(d, ns, key="text-key"), "http get ts text-key")["entry"]
        self.assertEqual(H.b64d(h["value"]), text_value.encode("utf-8"))
        h = self.assert_ok(self.api_get(d, ns, key="json-key"), "http get ts json-key")["entry"]
        self.assertEqual(json.loads(H.b64d(h["value"]).decode("utf-8")), json_value)

    def test_ts_get_or_load_types_and_fresh_hit(self):
        d = self.start_daemon(name="tsgol")
        ns = H.unique_name("tsgol")
        raw = b"ts-gol-bytes\x00\xff"
        text_val = "ts-gol-tëxt 世界"
        obj = {"x": 1, "y": ["a", True, None]}
        tuple_text = "# ts tuple"
        cases = [
            ("bytes", {"valueB64": H.b64e(raw)}, raw, "application/octet-stream", None),
            ("text", {"textValue": text_val}, text_val.encode("utf-8"), "text/plain", None),
            ("json", {"jsonValue": obj}, None, "application/json", obj),
            ("tuple", {"tupleText": tuple_text}, tuple_text.encode("utf-8"), "text/markdown", None),
        ]
        for kind, extra, expected_bytes, expected_ct, expected_json in cases:
            key = f"gol-{kind}"
            payload = {
                "scenario": "get_or_load",
                "url": d.url,
                "home": str(d.home),
                "token": d.token,
                "extraSecrets": d.secrets,
                "ns": ns,
                "key": key,
                "loaderKind": kind,
            }
            payload.update(extra)
            res = H.run_ts_driver(payload, secrets_=d.secrets + [d.token or ""], timeout=45.0)
            first = res.get("first") or {}
            second = res.get("second") or {}
            self.assertEqual(res.get("loader_calls_first"), 1, msg=f"{kind}: loader must run once on miss")
            self.assertEqual(first.get("state"), "fresh", msg=f"{kind}: state after load: {first}")
            self.assertIsNotNone(first.get("entry"))
            self.assertEqual(
                H.base_content_type(first["entry"].get("content_type")),
                expected_ct,
                msg=f"{kind}: content_type from getOrLoad loader",
            )
            if expected_json is not None:
                self.assertTrue(res.get("json_ok"), msg=f"{kind}: entry.json mismatch: {res.get('json_error')}")
            else:
                self.assertEqual(H.b64d(first["entry"]["bytes_b64"]), expected_bytes)
            self.assertEqual(res.get("loader_calls_second"), 0, msg=f"{kind}: loader must not run on a fresh hit")
            self.assertEqual(second.get("state"), "fresh")
            if expected_json is None:
                self.assertEqual(H.b64d(second["entry"]["bytes_b64"]), expected_bytes)

            http_body = self.assert_ok(self.api_get(d, ns, key=key), f"http get ts {kind}")
            self.assertEqual(http_body.get("state"), "fresh")
            hen = http_body["entry"]
            self.assertEqual(H.base_content_type(hen.get("content_type")), expected_ct, msg=f"{kind}: server content_type")
            if expected_json is not None:
                self.assertEqual(json.loads(H.b64d(hen["value"]).decode("utf-8")), expected_json)
            else:
                self.assertEqual(H.b64d(hen["value"]), expected_bytes)

    def test_ts_concurrent_coalesce(self):
        d = self.start_daemon(name="tscoal")
        ns = H.unique_name("tscoal")
        key = "shared-ts-key"
        marker_dir = self.tmp / "ts_markers"
        marker_dir.mkdir()
        value = b"ts-coalesced-" + os.urandom(12)
        start_at = H.now_ms() + 2500
        procs = []
        for _ in range(3):
            procs.append(
                H.spawn_ts_driver(
                    {
                        "scenario": "coalesce",
                        "url": d.url,
                        "home": str(d.home),
                        "token": d.token,
                        "extraSecrets": d.secrets,
                        "ns": ns,
                        "key": key,
                        "valueB64": H.b64e(value),
                        "markerDir": str(marker_dir),
                        "startAtMs": start_at,
                        "sleepMs": 1200,
                    }
                )
            )
        outcomes = collect_procs(procs, timeout=50.0)
        for proc, rc, out, err, timed_out in outcomes:
            tail = H.redact_text(out + "\n" + err, d.secrets)[-2500:]
            self.assertFalse(timed_out, msg=f"node coalescing child timed out.\n{tail}")
            res = H.parse_ts_output(out, err, rc, "coalesce", d.secrets + [d.token or ""])
            result = res.get("result") or {}
            self.assertEqual(result.get("state"), "fresh", msg=f"node coalescing child state: {result}")
            self.assertEqual(H.b64d((result.get("entry") or {})["bytes_b64"]), value)
        marker_files = list(marker_dir.iterdir())
        self.assertEqual(
            len(marker_files), 1, msg=f"TS loader should execute exactly once across 3 node processes, ran {len(marker_files)} times"
        )
        http_body = self.assert_ok(self.api_get(d, ns, key=key), "http get after ts coalesced load")
        self.assertEqual(http_body.get("state"), "fresh")
        self.assertEqual(H.b64d(http_body["entry"]["value"]), value)

    def test_ts_loader_error_releases_lease(self):
        d = self.start_daemon(name="tserr")
        ns = H.unique_name("tserrle")
        key = "lease-key"
        value = b"ts-recovered"
        res = self._run(d, "loader_error", ns=ns, key=key, valueB64=H.b64e(value), leaseMs=4000, waitTimeoutMs=12000)
        first_error = res.get("first_error") or {}
        self.assertTrue(first_error.get("threw"), msg=f"loader error must reject getOrLoad: {first_error}")
        self.assertTrue(str(first_error.get("message") or "").strip(), msg="loader error must carry a message")
        self.assertEqual(res.get("loader_calls_second"), 1)
        second = res.get("second") or {}
        self.assertEqual(second.get("state"), "fresh")
        self.assertEqual(H.b64d(second["entry"]["bytes_b64"]), value)
        self.assertLess(
            res.get("second_ms", 99999),
            2500,
            msg=f"second getOrLoad took {res.get('second_ms')} ms with leaseMs=4000; loader error likely did not release the lease",
        )
        http_body = self.assert_ok(self.api_get(d, ns, key=key), "http get after ts loader error recovery")
        self.assertEqual(http_body.get("state"), "fresh")
        self.assertEqual(H.b64d(http_body["entry"]["value"]), value)

    def test_ts_stale_opt_in(self):
        d = self.start_daemon(name="tsstale")
        ns = H.unique_name("tsstale")
        key = "stale-key"
        value = b"ts-stale-value"
        res = self._run(d, "stale", ns=ns, key=key, valueB64=H.b64e(value))
        self.assertEqual(
            (res.get("get_default") or {}).get("state"), "miss", msg=f"TS default get inside stale window must miss: {res.get('get_default')}"
        )
        self.assertEqual(
            (res.get("get_false") or {}).get("state"),
            "miss",
            msg=f"TS get(allowStale=false) inside stale window must miss: {res.get('get_false')}",
        )
        gt = res.get("get_true") or {}
        self.assertEqual(gt.get("state"), "stale", msg=f"TS get(allowStale=true) inside stale window must return stale: {gt}")
        self.assertEqual(H.b64d(gt["entry"]["bytes_b64"]), value)
        http_body = self.assert_ok(self.api_get(d, ns, key=key, allow_stale=True), "http stale get after ts stale test")
        self.assertEqual(http_body.get("state"), "stale")
        self.assertEqual(H.b64d(http_body["entry"]["value"]), value)

    def test_ts_errors_and_stats(self):
        d = self.start_daemon(name="tsmisc")
        ns = H.unique_name("tsmisc")
        self.set_ok(d, ns, b"ts", key="k", ttl_ms=60000)
        res = self._run(d, "errors", ns=ns, badNamespace="bad..ns")
        self.assertTrue(res.get("error_class_exported"), msg="clients/ts must export AgentCacheError (spec section 6)")
        inv = res.get("invalid_input") or {}
        self.assertTrue(inv.get("caught"), msg=f"invalid namespace must throw AgentCacheError: {inv}")
        self.assertEqual(inv.get("code"), "invalid_input", msg=f"invalid namespace error info: {inv}")
        self.assertEqual(inv.get("status"), 400, msg=f"invalid namespace error info: {inv}")
        self.assertTrue(inv.get("is_agentcache_error"), msg=f"invalid namespace error must be instanceof AgentCacheError: {inv}")
        self.assertTrue(str(inv.get("message") or "").strip(), msg="AgentCacheError.message must be non-empty")
        unauth = res.get("unauthorized") or {}
        self.assertTrue(unauth.get("caught"), msg=f"wrong token must throw AgentCacheError: {unauth}")
        self.assertEqual(unauth.get("code"), "unauthorized", msg=f"wrong token error info: {unauth}")
        self.assertEqual(unauth.get("status"), 401, msg=f"wrong token error info: {unauth}")
        self.assertTrue(unauth.get("is_agentcache_error"), msg=f"unauthorized error must be instanceof AgentCacheError: {unauth}")

        sres = self._run(d, "stats", ns=ns)
        stats = sres.get("stats") or {}
        for part in ("core", "disk", "server"):
            self.assertIsInstance(stats.get(part), dict, msg=f"TS stats().{part} missing; keys={sres.get('stats_keys')}")
        disk = stats["disk"]
        self.assertEqual(disk.get("engine"), "sqlite")
        self.assertIs(disk.get("encryption_enabled"), False)
        for field in ("entries", "bytes", "blob_files", "blob_bytes", "reads", "writes", "deletes", "evictions", "corruptions", "quarantined"):
            self.assertIn(field, disk, msg=f"TS DiskStats missing {field}: {sorted(disk.keys())}")
        disc = sres.get("discovery") or {}
        self.assertTrue(disc.get("ok"), msg=f"TS CacheClient must discover daemon.json via home option (spec section 6): {disc.get('error')}")
        self.assertEqual(disc.get("engine"), "sqlite")

    def test_ts_delete_and_invalidate(self):
        d = self.start_daemon(name="tsops")
        ns = H.unique_name("tsops")
        value = b"ts-ops-value"
        res = self._run(
            d,
            "delete_invalidate",
            ns=ns,
            deleteKey="del-key",
            tagKey="tag-key",
            tag="ts-tag",
            valueB64=H.b64e(value),
        )
        del_res = res.get("delete_result") or {}
        self.assertIs(del_res.get("deleted"), True, msg=f"TS delete() should report deleted=true for an existing key: {del_res}")
        self.assertEqual(res.get("tag_after_invalidate_state"), "miss")
        http_body = self.assert_ok(self.api_get(d, ns, key="del-key"), "http get after ts delete")
        self.assertEqual(http_body.get("state"), "miss")
        http_body = self.assert_ok(self.api_get(d, ns, key="tag-key"), "http get after ts invalidate")
        self.assertEqual(http_body.get("state"), "miss")


# ===========================================================================
# 3c. Cross-client key equivalence (plan 3.1 items 2 and 3)
# ===========================================================================

class TestClientInterop(SuiteACase):
    def _run(self, d: H.Daemon, scenario: str, **args) -> dict:
        payload = {
            "scenario": scenario,
            "url": d.url,
            "home": str(d.home),
            "token": d.token,
            "extraSecrets": d.secrets,
        }
        payload.update(args)
        return H.run_ts_driver(payload, secrets_=d.secrets + [d.token or ""], timeout=45.0)

    def test_raw_and_canonical_keys_equivalent_across_clients(self):
        d = self.start_daemon(name="interop")
        ns = H.unique_name("interop")
        cache_client, _ = H.python_client_symbols()
        py = H.make_client(cache_client, home=d.home)
        self.addCleanup(H.close_client, py)

        # HTTP raw -> TS get
        self.set_ok(d, ns, b"http-raw", key="http-raw", ttl_ms=60000)
        res = self._run(d, "get_raw", ns=ns, key="http-raw", allowStale=False)
        self.assertEqual(res["get"].get("state"), "fresh")
        self.assertEqual(H.b64d(res["get"]["entry"]["bytes_b64"]), b"http-raw")

        # Python raw -> TS get
        py_raw = b"python-raw"
        H.client_set(py, ns, key="py-raw", value=py_raw, ttl_ms=60000)
        res = self._run(d, "get_raw", ns=ns, key="py-raw", allowStale=False)
        self.assertEqual(res["get"].get("state"), "fresh")
        self.assertEqual(H.b64d(res["get"]["entry"]["bytes_b64"]), py_raw)

        # TS raw -> Python get + HTTP get
        ts_raw = b"ts-raw"
        res = self._run(d, "set_raw", ns=ns, key="ts-raw", valueB64=H.b64e(ts_raw))
        self.assertIs(res["set"].get("stored"), True, msg=f"TS set result for raw key: {res['set']}")
        g = H.client_get(py, ns, key="ts-raw")
        self.assertEqual(H.client_result_state(g), "fresh")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g)), ts_raw)
        h = self.assert_ok(self.api_get(d, ns, key="ts-raw"), "http get ts-raw")
        self.assertEqual(H.b64d(h["entry"]["value"]), ts_raw)

        # Canonical key equivalence across HTTP, Python and TypeScript with reordered components
        comp_a = {"z": 1, "a": {"y": [1, {"b": 2, "a": None}], "x": "é"}}
        comp_b = {"a": {"x": "é", "y": [1, {"a": None, "b": 2}]}, "z": 1}
        comp_c = {"a": {"y": [1, {"a": None, "b": 2}], "x": "é"}, "z": 1}

        py_canon = b"python-canonical"
        H.client_set(py, ns, schema="interop_a", components=comp_a, value=py_canon, ttl_ms=60000)
        h = self.assert_ok(self.api_get(d, ns, schema="interop_a", components=comp_b), "http get canonical set by python")
        self.assertEqual(h.get("state"), "fresh")
        self.assertEqual(H.b64d(h["entry"]["value"]), py_canon)
        res = self._run(d, "get_canonical", ns=ns, schema="interop_a", components=comp_c)
        self.assertEqual(res["get"].get("state"), "fresh", msg="TS client must resolve the same canonical key as Python/HTTP")
        self.assertEqual(H.b64d(res["get"]["entry"]["bytes_b64"]), py_canon)

        ts_canon = b"ts-canonical"
        res = self._run(d, "set_canonical", ns=ns, schema="interop_b", components=comp_b, valueB64=H.b64e(ts_canon))
        self.assertIs(res["set"].get("stored"), True, msg=f"TS set result for canonical key: {res['set']}")
        h = self.assert_ok(self.api_get(d, ns, schema="interop_b", components=comp_a), "http get canonical set by ts")
        self.assertEqual(h.get("state"), "fresh")
        self.assertEqual(H.b64d(h["entry"]["value"]), ts_canon)
        g = H.client_get(py, ns, schema="interop_b", components=comp_c)
        self.assertEqual(H.client_result_state(g), "fresh", msg="Python client must resolve the same canonical key as TS/HTTP")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g)), ts_canon)

        http_canon = b"http-canonical"
        self.set_ok(d, ns, http_canon, schema="interop_c", components=comp_c, ttl_ms=60000)
        g = H.client_get(py, ns, schema="interop_c", components=comp_a)
        self.assertEqual(H.client_result_state(g), "fresh")
        self.assertEqual(H.client_entry_bytes(H.client_result_entry(g)), http_canon)
        res = self._run(d, "get_canonical", ns=ns, schema="interop_c", components=comp_b)
        self.assertEqual(res["get"].get("state"), "fresh")
        self.assertEqual(H.b64d(res["get"]["entry"]["bytes_b64"]), http_canon)

        res = self._run(d, "get_canonical", ns=ns, schema="interop_other", components=comp_b)
        self.assertEqual(res["get"].get("state"), "miss", msg="different schema must resolve a different canonical key")


# ===========================================================================
# 4. Auth and isolation (spec sections 3.1, 5; plan 3.1 item 4)
# ===========================================================================

class TestAuthIsolation(SuiteACase):
    def setUp(self) -> None:
        super().setUp()
        self.alice_token = H.hex_token()
        self.bob_token = H.hex_token()
        self.root_token = H.hex_token()
        self.config = {
            "principals": [
                make_principal("alice", self.alice_token, ["tenant:acme/*", "shared"]),
                make_principal("bob", self.bob_token, ["tenant:globex/*"]),
                make_principal("root", self.root_token, ["*"], admin=True),
            ]
        }
        self.d = self.start_daemon(config=self.config, admin_token=self.root_token, name="auth")

    def test_config_discovery_omits_token_and_requires_config_token(self):
        d = self.d
        data = d.discovery
        self.assertEqual(data.get("version"), 1)
        self.assertNotIn("token", data, msg=f"daemon.json must omit token with --config: keys={sorted(data.keys())}")
        self.assertEqual(data.get("url"), f"http://127.0.0.1:{data.get('port')}")
        self.assertEqual(data.get("pid"), d.proc.pid)
        self.assertTrue(Path(str(data.get("cache_dir"))).is_dir())
        self.assertIsInstance(data.get("started_at_ms"), int)
        self.assert_ok(d.request("GET", "/health", token=None), "health open with config")
        self.assert_error(d.request("GET", "/v1/stats", token=None), 401, "unauthorized", "config daemon without token")
        self.assert_ok(d.request("GET", "/v1/stats", token=self.root_token), "root stats with config token")

    def test_scope_isolation_read_miss_write_403(self):
        d = self.d
        alice = self.alice_token
        bob = self.bob_token
        root = self.root_token
        ns_a = "tenant:acme/app"
        ns_b = "tenant:globex/app"

        self.assert_ok(self.api_set(d, ns_a, b"alice-secret", key="k", ttl_ms=60000, token=alice), "alice set own namespace")
        self.assert_ok(self.api_set(d, ns_b, b"bob-secret", key="k", ttl_ms=60000, token=bob), "bob set own namespace")
        self.assert_ok(self.api_set(d, "shared", b"shared-value", key="k", ttl_ms=60000, token=alice), "alice set exact allowed namespace")

        g = self.assert_ok(self.api_get(d, ns_a, key="k", token=alice), "alice read own key")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), b"alice-secret")

        g = self.assert_ok(self.api_get(d, ns_b, key="k", token=alice), "alice read bob key")
        self.assertEqual(g.get("state"), "miss", msg="unauthorized get must return an ordinary miss (200, state=miss)")
        self.assertIsNone(g.get("entry"))
        g = self.assert_ok(self.api_get(d, ns_a, key="k", token=bob), "bob read alice key")
        self.assertEqual(g.get("state"), "miss")
        self.assertIsNone(g.get("entry"))

        w = self.api_set(d, ns_b, b"intruder", key="intruder", ttl_ms=60000, token=alice)
        err = self.assert_error(w, 403, "forbidden", "alice write to bob namespace")
        self.assertTrue(err.get("message", "").strip())
        g = self.assert_ok(self.api_get(d, ns_b, key="intruder", token=bob), "bob get after alice forbidden write")
        self.assertEqual(g.get("state"), "miss", msg="forbidden write must not store anything")

        self.assert_error(self.api_delete(d, ns_b, key="k", token=alice), 403, "forbidden", "alice delete in bob namespace")
        g = self.assert_ok(self.api_get(d, ns_b, key="k", token=bob), "bob get after alice forbidden delete")
        self.assertEqual(g.get("state"), "fresh")

        self.assert_ok(self.api_set(d, ns_b, b"bob-tagged", key="tagged", ttl_ms=60000, tags=["bobtag"], token=bob), "bob set tagged")
        self.assert_error(self.api_invalidate(d, ns_b, ["bobtag"], token=alice), 403, "forbidden", "alice invalidate in bob namespace")
        g = self.assert_ok(self.api_get(d, ns_b, key="tagged", token=bob), "bob get after alice forbidden invalidate")
        self.assertEqual(g.get("state"), "fresh")

        self.assert_error(self.api_stats(d, token=alice), 403, "forbidden", "alice stats (non-admin)")
        self.assert_error(self.api_stats(d, token=bob), 403, "forbidden", "bob stats (non-admin)")

        g = self.assert_ok(self.api_get(d, ns_b, key="k", token=root), "root read bob key")
        self.assertEqual(g.get("state"), "fresh")
        er = self.assert_ok(self.api_erase(d, ns_b, all=True, token=root), "root erase bob namespace")
        self.assertEqual(er.get("erased_entries"), 2, msg=f"root erase should remove the two entries in {ns_b}: {er}")
        for key in ("k", "tagged"):
            g = self.assert_ok(self.api_get(d, ns_b, key=key, token=bob), f"bob get {key} after root erase")
            self.assertEqual(g.get("state"), "miss", msg="admin erase must invalidate the namespace for its owner")

    def test_scope_pattern_boundaries(self):
        d = self.d
        alice = self.alice_token
        bob = self.bob_token
        root = self.root_token
        for ns in ("tenant:acme", "tenant:acmex/app", "tenant:globex/app"):
            resp = self.api_set(d, ns, b"x", key="k", ttl_ms=60000, token=alice)
            self.assert_error(resp, 403, "forbidden", f"alice write outside scope: {ns}")
            g = self.assert_ok(self.api_get(d, ns, key="k", token=alice), f"alice read outside scope: {ns}")
            self.assertEqual(g.get("state"), "miss")
        self.assert_ok(self.api_set(d, "tenant:acme/deep/sub.ns", b"ok", key="k", ttl_ms=60000, token=alice), "alice deep prefix")
        self.assert_ok(self.api_set(d, "shared", b"ok", key="k", ttl_ms=60000, token=alice), "alice exact namespace")
        g = self.assert_ok(self.api_get(d, "tenant:acme/deep/sub.ns", key="k", token=alice), "alice deep read")
        self.assertEqual(g.get("state"), "fresh")
        g = self.assert_ok(self.api_get(d, "shared", key="k", token=alice), "alice exact read")
        self.assertEqual(g.get("state"), "fresh")

        self.assert_error(self.api_set(d, "tenant:globex", b"x", key="k", ttl_ms=60000, token=bob), 403, "forbidden", "bob write bare prefix")
        self.assert_ok(self.api_set(d, "tenant:globex/worker", b"ok", key="k", ttl_ms=60000, token=bob), "bob write under prefix")

        self.assert_ok(self.api_set(d, "tenant:acme/root-entry", b"root", key="k", ttl_ms=60000, token=root), "root write acme ns")
        self.assert_ok(self.api_set(d, "tenant:globex/root-entry", b"root", key="k", ttl_ms=60000, token=root), "root write globex ns")
        g = self.assert_ok(self.api_get(d, "tenant:globex/root-entry", key="k", token=root), "root read globex ns")
        self.assertEqual(g.get("state"), "fresh")

    def test_non_admin_privileged_endpoints_forbidden(self):
        d = self.d
        alice = self.alice_token
        ns = "tenant:acme/app"
        self.assert_ok(self.api_set(d, ns, b"v", key="k", ttl_ms=60000, token=alice), "alice set own key")
        self.assert_error(self.api_stats(d, token=alice), 403, "forbidden", "alice stats")
        self.assert_error(self.api_prune(d, token=alice), 403, "forbidden", "alice prune")
        self.assert_error(self.api_erase(d, ns, all=True, token=alice), 403, "forbidden", "alice erase all")
        self.assert_error(self.api_erase(d, ns, subjects=["s"], token=alice), 403, "forbidden", "alice erase subjects")
        self.assert_error(d.request("POST", "/v1/admin/shutdown", {}, token=alice), 403, "forbidden", "alice shutdown")
        self.assertTrue(d.is_running(), "non-admin shutdown must not stop the daemon")
        g = self.assert_ok(self.api_get(d, ns, key="k", token=alice), "alice get after refused erase")
        self.assertEqual(g.get("state"), "fresh")

        lease_b = d.request(
            "POST",
            "/v1/lease/acquire",
            {"namespace": "tenant:globex/app", "key": {"key": "lease-k"}, "lease_ms": 5000},
            token=alice,
        )
        self.assert_error(lease_b, 403, "forbidden", "alice lease acquire in bob namespace")
        lease_a = self.assert_ok(
            d.request(
                "POST",
                "/v1/lease/acquire",
                {"namespace": ns, "key": {"key": "lease-k"}, "lease_ms": 5000},
                token=alice,
            ),
            "alice lease acquire in own namespace",
        )
        self.assertEqual(lease_a.get("status"), "acquired")
        lease_id = lease_a.get("lease_id")
        self.assertIsInstance(lease_id, str)
        self.assertTrue(lease_id)
        self.assertIsInstance(lease_a.get("expires_at_ms"), int)
        self.assertIsInstance(lease_a.get("generations"), dict)
        rel = self.assert_ok(
            d.request("POST", "/v1/lease/release", {"lease_id": lease_id}, token=alice), "alice lease release"
        )
        self.assertIs(rel.get("released"), True)
        rel_again = self.assert_ok(
            d.request("POST", "/v1/lease/release", {"lease_id": lease_id}, token=alice), "alice lease release again"
        )
        self.assertIs(rel_again.get("released"), False, msg="releasing an already released lease must return released=false")

    def test_namespace_validation(self):
        d = self.d
        root = self.root_token
        valid = ["t1", "Tenant_1.a-b:c/d", "a" * 128, "tenant/acme"]
        invalid = [
            "",
            "-leading",
            ".leading",
            "_leading",
            "slash/",
            "double..dot",
            "star*",
            "has space",
            "quest?ion",
            "bad#hash",
            "café",
            "a" * 129,
            "..",
            "a..b/c",
            "/leading",
        ]
        for ns in valid:
            self.assert_ok(self.api_set(d, ns, b"ok", key="k", ttl_ms=60000, token=root), f"valid namespace {ns[:40]!r}")
            g = self.assert_ok(self.api_get(d, ns, key="k", token=root), f"get valid namespace {ns[:40]!r}")
            self.assertEqual(g.get("state"), "fresh")
            self.assertEqual(H.b64d(g["entry"]["value"]), b"ok")
        for ns in invalid:
            resp = self.api_set(d, ns, b"x", key="k", ttl_ms=60000, token=root)
            self.assert_error(resp, 400, "invalid_input", f"invalid namespace {ns[:40]!r} on set")
            resp = self.api_get(d, ns, key="k", token=root)
            self.assert_error(resp, 400, "invalid_input", f"invalid namespace {ns[:40]!r} on get")


# ===========================================================================
# 5. Policy, persistence and limits (spec sections 3.3, 3.6, 5; plan 3.1 item 5)
# ===========================================================================

class TestPolicyQuotas(SuiteACase):
    def test_ttl_and_stale_limits(self):
        d = self.start_daemon(name="ttl")
        ns = H.unique_name("ttl")
        meta = self.set_ok(
            d, ns, b"max", key="max", ttl_ms=H.MAX_TTL_MS, stale_ms=H.MAX_STALE_MS, context="ttl/stale at maximum limits"
        )["entry"]
        self.assertEqual(meta["fresh_until_ms"] - meta["created_at_ms"], H.MAX_TTL_MS)
        self.assertEqual(meta["stale_until_ms"] - meta["fresh_until_ms"], H.MAX_STALE_MS)

        over_cases = [
            ("ttl-over-max", {"ttl_ms": H.MAX_TTL_MS + 1}),
            ("ttl-zero", {"ttl_ms": 0}),
            ("ttl-negative", {"ttl_ms": -5}),
            ("ttl-overflow", {"ttl_ms": 2**64}),
            ("stale-over-max", {"ttl_ms": 1000, "stale_ms": H.MAX_STALE_MS + 1}),
            ("stale-negative", {"ttl_ms": 1000, "stale_ms": -1}),
        ]
        for key, fields in over_cases:
            resp = self.api_set(d, ns, b"x", key=key, **fields)
            self.assert_error(
                resp,
                (400, 413, 422),
                ("invalid_input", "policy_violation", "too_large"),
                f"rejected policy input {key}",
            )
            g = self.assert_ok(self.api_get(d, ns, key=key), f"get after rejected {key}")
            self.assertEqual(g.get("state"), "miss", msg=f"rejected set ({key}) must not store an entry")

    def test_tags_and_subjects_limits(self):
        d = self.start_daemon(name="tagslimits")
        ns = H.unique_name("tagslimits")

        tags32 = [f"tag-{i}" for i in range(32)]
        meta = self.set_ok(d, ns, b"t32", key="t32", ttl_ms=60000, tags=tags32, context="32 tags accepted")["entry"]
        self.assertEqual(set(meta.get("tags") or []), set(tags32))
        self.assertEqual(len(meta.get("tags") or []), 32)
        self.set_ok(d, ns, b"t128", key="t128", ttl_ms=60000, tags=["a" * 128], context="128-byte tag accepted")
        meta = self.set_ok(d, ns, b"notags", key="notags", ttl_ms=60000, tags=[], context="empty tag list accepted")["entry"]
        self.assertEqual(meta.get("tags"), [])

        resp = self.api_set(d, ns, b"x", key="t33", ttl_ms=60000, tags=[f"tag-{i}" for i in range(33)])
        self.assert_error(resp, (400, 413, 422), ("invalid_input", "policy_violation", "too_large"), "33 tags rejected")
        bad_tags = [
            ("empty", ""),
            ("space", "bad tag"),
            ("star", "tag*star"),
            ("question", "tag?q"),
            ("hash", "tag#h"),
            ("non-ascii", "café"),
            ("129-bytes", "a" * 129),
        ]
        for index, (label, tag) in enumerate(bad_tags):
            resp = self.api_set(d, ns, b"x", key=f"badtag-{index}", ttl_ms=60000, tags=[tag])
            self.assert_error(resp, (400, 413, 422), ("invalid_input", "policy_violation", "too_large"), f"invalid tag ({label})")

        # Duplicate tags: spec allows deterministic rejection or deduplication
        dup = self.api_set(d, ns, b"dup", key="duptag", ttl_ms=60000, tags=["dup", "dup"])
        if dup.status == 200:
            body = self.assert_ok(dup, "duplicate tags deduplicated")
            self.assertEqual(body["entry"].get("tags"), ["dup"], msg="duplicate tags must be deduplicated deterministically")
            g = self.assert_ok(self.api_get(d, ns, key="duptag"), "get deduplicated tags entry")
            self.assertEqual(g["entry"].get("tags"), ["dup"])
        else:
            self.assert_error(
                dup, (400, 413, 422), ("invalid_input", "policy_violation", "too_large"), "duplicate tags rejected"
            )

        subs32 = [f"subject-{i}" for i in range(32)]
        meta = self.set_ok(d, ns, b"s32", key="s32", ttl_ms=60000, subjects=subs32, context="32 subjects accepted")["entry"]
        self.assertEqual(len(meta.get("subjects") or []), 32)
        self.assertEqual(set(meta.get("subjects") or []), set(subs32))
        self.set_ok(d, ns, b"sub128", key="sub128", ttl_ms=60000, subjects=["s" * 128], context="128-byte subject accepted")
        meta = self.set_ok(d, ns, b"sub-empty", key="sub-empty", ttl_ms=60000, subjects=[], context="empty subject list accepted")["entry"]
        self.assertEqual(meta.get("subjects"), [])
        meta = self.set_ok(
            d, ns, b"sub-unicode", key="sub-unicode", ttl_ms=60000, subjects=["用户 42 @example"], context="subject with space/unicode accepted"
        )["entry"]
        self.assertEqual(meta.get("subjects"), ["用户 42 @example"])

        resp = self.api_set(d, ns, b"x", key="s33", ttl_ms=60000, subjects=[f"subject-{i}" for i in range(33)])
        self.assert_error(resp, (400, 413, 422), ("invalid_input", "policy_violation", "too_large"), "33 subjects rejected")
        bad_subjects = [
            ("empty", ""),
            ("newline", "bad\nsubject"),
            ("nul", "bad\x00subject"),
            ("tab", "bad\tsubject"),
            ("129-bytes", "s" * 129),
        ]
        for index, (label, subject) in enumerate(bad_subjects):
            resp = self.api_set(d, ns, b"x", key=f"badsubj-{index}", ttl_ms=60000, subjects=[subject])
            self.assert_error(
                resp, (400, 413, 422), ("invalid_input", "policy_violation", "too_large"), f"invalid subject ({label})"
            )

        meta = self.set_ok(
            d, ns, b"dupsubj", key="dupsubj", ttl_ms=60000, subjects=["user:9", "user:9"], context="duplicate subjects deduplicated"
        )["entry"]
        self.assertEqual(meta.get("subjects"), ["user:9"], msg="subjects must be deduplicated")

    def test_entry_size_over_limit_rejected(self):
        ns = H.unique_name("size")
        limit = 1024
        admin = H.hex_token()
        config = {
            "principals": [make_principal("admin", admin, ["*"], admin=True)],
            "limits": {"max_entry_bytes": limit},
            "max_entry_bytes": limit,
        }
        small = None
        try:
            small = self.start_daemon(config=config, admin_token=admin, name="smalllimit")
        except AssertionError:
            small = None  # config shape not accepted by the daemon; use the default-limit fallback below
        if small is not None:
            probe = self.api_set(small, ns, b"y" * (limit + 1), key="over", ttl_ms=60000, token=admin)
            if probe.status == 200:
                small = None  # limits override was not honored by the daemon config parser
            else:
                self.assert_error(
                    probe,
                    413,
                    ("too_large", "invalid_input", "policy_violation"),
                    "value larger than max_entry_bytes (1024) must be rejected with HTTP 413",
                )
                g = self.assert_ok(self.api_get(small, ns, key="over", token=admin), "get after oversized set")
                self.assertEqual(g.get("state"), "miss", msg="oversized entry must not be stored")
                ok = self.set_ok(
                    small, ns, b"y" * limit, key="at-limit", ttl_ms=60000, token=admin, context="value exactly at max_entry_bytes accepted"
                )
                self.assertEqual(ok["entry"].get("size_bytes"), limit)
                # Request body limit is max_entry_bytes + 1 MiB (spec section 5) -> 413
                huge_raw = (
                    b'{"namespace":"'
                    + ns.encode("utf-8")
                    + b'","key":{"key":"body-limit"},"ttl_ms":1000,"value":"'
                    + b"A" * (limit + 1024 * 1024 + 16)
                    + b'"}'
                )
                resp = small.request("POST", "/v1/set", raw_body=huge_raw, token=admin, timeout=15.0)
                self.assert_error(
                    resp,
                    413,
                    ("too_large", "invalid_input", "policy_violation"),
                    "request body larger than max_entry_bytes + 1 MiB must be rejected with HTTP 413",
                )
                return

        # Fallback: default limits; value larger than the default 16 MiB max_entry_bytes
        d = self.start_daemon(name="biglimit")
        self.set_ok(d, ns, b"baseline", key="baseline", ttl_ms=60000, context="baseline small entry")
        payload = json.dumps(
            {
                "namespace": ns,
                "key": {"key": "oversized"},
                "value": H.b64e(b"z" * (H.DEFAULT_MAX_ENTRY_BYTES + 1)),
                "ttl_ms": 60000,
            },
            separators=(",", ":"),
        ).encode("utf-8")
        try:
            resp = d.request("POST", "/v1/set", raw_body=payload, token=d.token, timeout=30.0)
        except H.TransportError:
            pass  # early rejection may close the socket while the large body is still being sent
        else:
            self.assert_error(
                resp,
                413,
                ("too_large", "invalid_input", "policy_violation"),
                "value larger than default max_entry_bytes (16 MiB) must be rejected with HTTP 413",
            )
        g = self.assert_ok(self.api_get(d, ns, key="oversized"), "get after oversized default-limit set")
        self.assertEqual(g.get("state"), "miss", msg="oversized entry must not be stored")
        hb = self.assert_ok(d.request("GET", "/health", token=None), "health after oversized request")
        self.assertEqual(hb.get("status"), "ok")

    def test_memory_only_and_disk_persistence_across_restart(self):
        d = self.start_daemon(name="persist")
        ns = H.unique_name("persist")
        mem_value = b"memory-only-value"
        disk_value = b"disk-value"
        auto_value = b"auto-value"

        r_mem = self.set_ok(d, ns, mem_value, key="mem", ttl_ms=120000, persistence="memory", context="memory persistence")
        self.assertIs(r_mem.get("persisted"), False, msg="Persistence::MemoryOnly must return persisted=false")
        self.assertIs(r_mem["entry"].get("persisted"), False)
        r_disk = self.set_ok(d, ns, disk_value, key="disk", ttl_ms=120000, persistence="disk", context="disk persistence")
        self.assertIs(r_disk.get("persisted"), True)
        self.assertIs(r_disk["entry"].get("persisted"), True)
        r_auto = self.set_ok(d, ns, auto_value, key="auto", ttl_ms=120000, context="auto persistence")
        self.assertIs(r_auto.get("persisted"), True, msg="default auto persistence of non-restricted entry must persist")

        g = self.assert_ok(self.api_get(d, ns, key="mem"), "memory get before restart")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), mem_value)

        self.graceful_stop(d)
        d2 = self.start_daemon(home=d.home, name="persist2")

        g = self.assert_ok(self.api_get(d2, ns, key="mem"), "memory get after restart")
        self.assertEqual(g.get("state"), "miss", msg="memory-only entry must not survive a daemon restart")
        g = self.assert_ok(self.api_get(d2, ns, key="mem", allow_stale=True), "memory get allow_stale after restart")
        self.assertEqual(g.get("state"), "miss")
        g = self.assert_ok(self.api_get(d2, ns, key="disk"), "disk get after restart")
        self.assertEqual(g.get("state"), "fresh", msg="Persistence::Disk entry must survive restart in a new process")
        self.assertEqual(H.b64d(g["entry"]["value"]), disk_value)
        self.assertEqual(g["entry"].get("version"), r_disk["entry"].get("version"))
        g = self.assert_ok(self.api_get(d2, ns, key="auto"), "auto get after restart")
        self.assertEqual(g.get("state"), "fresh", msg="default auto-persisted entry must survive restart")
        self.assertEqual(H.b64d(g["entry"]["value"]), auto_value)
        self.assertEqual(g["entry"].get("version"), r_auto["entry"].get("version"))

    def test_restricted_entry_without_encryption(self):
        d = self.start_daemon(name="restrict")
        ns = H.unique_name("restrict")
        value = b"restricted-plain-value"
        prov = {"sensitivity": "restricted"}

        r_auto = self.set_ok(d, ns, value, key="auto", ttl_ms=120000, provenance=prov, context="restricted auto without encryption")
        self.assertIs(r_auto.get("persisted"), False, msg="restricted + auto without encryption must be memory-only")
        self.assertIs(r_auto["entry"].get("persisted"), False)
        self.assertEqual(r_auto["entry"]["provenance"].get("sensitivity"), "restricted")
        g = self.assert_ok(self.api_get(d, ns, key="auto"), "restricted auto get from memory")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), value)

        r_auto2 = self.set_ok(
            d, ns, b"r2", key="auto2", ttl_ms=120000, provenance=prov, persistence="auto", context="restricted explicit auto without encryption"
        )
        self.assertIs(r_auto2.get("persisted"), False)
        r_mem = self.set_ok(
            d, ns, b"r3", key="mem", ttl_ms=120000, provenance=prov, persistence="memory", context="restricted memory without encryption"
        )
        self.assertIs(r_mem.get("persisted"), False)

        resp = self.api_set(d, ns, b"r4", key="disk", ttl_ms=120000, provenance=prov, persistence="disk")
        self.assert_error(
            resp, (400, 403, 422), "policy_violation", "restricted + Persistence::Disk without encryption must be a policy violation"
        )
        g = self.assert_ok(self.api_get(d, ns, key="disk"), "get after rejected restricted disk set")
        self.assertEqual(g.get("state"), "miss")

        stats = self.assert_ok(self.api_stats(d), "stats before restart")
        self.assertEqual(stats["disk"].get("entries"), 0, msg=f"restricted entries without encryption must not reach disk: {stats['disk']}")

        self.graceful_stop(d)
        d2 = self.start_daemon(home=d.home, name="restrict2")
        for key in ("auto", "auto2", "mem"):
            g = self.assert_ok(self.api_get(d2, ns, key=key), f"restricted {key} after restart")
            self.assertEqual(g.get("state"), "miss", msg=f"restricted entry {key} without encryption must not survive restart")


# ===========================================================================
# 6. Encryption at rest (spec sections 3.3, 4, 5; plan 3.1 item 6)
# ===========================================================================

class TestEncryptionAtRest(SuiteACase):
    def _start_encrypted(self, *, name: str, home: Path | None = None):
        admin = H.hex_token()
        key_hex = H.hex_token()
        config = {
            "principals": [make_principal("admin", admin, ["*"], admin=True)],
            "encryption": {"enabled": True, "active_key": "k1", "keys": {"k1": key_hex}},
        }
        d = self.start_daemon(config=config, admin_token=admin, home=home, name=name)
        return d, admin, config

    def test_small_value_encrypted_at_rest_and_restart(self):
        d, admin, config = self._start_encrypted(name="encsmall")
        ns = H.unique_name("encsmall")
        canary = ("AGENTCACHE-CANARY-" + uuid.uuid4().hex + "-" + secrets.token_hex(32)).encode("ascii")
        self.assertLess(len(canary), 65536)

        r = self.set_ok(d, ns, canary, key="small", ttl_ms=60000, token=admin, context="encrypted set")
        self.assertIs(r.get("persisted"), True)
        version = r["entry"].get("version")
        g = self.assert_ok(self.api_get(d, ns, key="small", token=admin), "encrypted get")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), canary)
        stats = self.assert_ok(self.api_stats(d, token=admin), "encrypted stats")
        self.assertIs(stats["disk"].get("encryption_enabled"), True, msg=f"disk stats: {stats['disk']}")
        self.assertGreaterEqual(stats["disk"].get("entries", 0), 1)

        self.graceful_stop(d)
        cache_dir = d.home / "cache"
        self.assertTrue((cache_dir / "cache.db").is_file(), "cache.db must exist after stopping the daemon")
        files = [p for p in cache_dir.rglob("*") if p.is_file()]
        rel_names = [str(p.relative_to(cache_dir)).replace("\\", "/") for p in files]
        needles = [("raw plaintext", canary), ("base64 plaintext", H.b64e(canary).encode("ascii"))]
        hits = scan_files(files, cache_dir, needles)
        self.assertEqual(hits, [], msg=f"plaintext canary found in files after stopping encrypted daemon: {hits}; files={rel_names}")

        d2 = self.start_daemon(config=config, admin_token=admin, home=d.home, name="encsmall2")
        g = self.assert_ok(self.api_get(d2, ns, key="small", token=admin), "encrypted get after restart")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), canary)
        self.assertEqual(g["entry"].get("version"), version)
        stats2 = self.assert_ok(self.api_stats(d2, token=admin), "encrypted stats after restart")
        self.assertIs(stats2["disk"].get("encryption_enabled"), True)

    def test_large_blob_value_encrypted_at_rest_and_restart(self):
        d, admin, config = self._start_encrypted(name="encblob")
        ns = H.unique_name("encblob")
        marker = ("AGENTCACHE-BLOB-CANARY-" + uuid.uuid4().hex + "-" + secrets.token_hex(16)).encode("ascii")
        value = (marker + b"\n") * 1400  # well above the 64 KiB default blob threshold
        self.assertGreater(len(value), 65536)

        r = self.set_ok(
            d, ns, value, key="blob", ttl_ms=60000, token=admin, persistence="disk", context="encrypted blob set"
        )
        version = r["entry"].get("version")
        g = self.assert_ok(self.api_get(d, ns, key="blob", token=admin), "encrypted blob get")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), value)
        stats = self.assert_ok(self.api_stats(d, token=admin), "blob stats")
        self.assertIs(stats["disk"].get("encryption_enabled"), True)
        self.assertGreaterEqual(
            stats["disk"].get("blob_files", 0), 1, msg=f"value larger than 64 KiB must use blob storage: disk={stats['disk']}"
        )
        self.assertGreaterEqual(stats["disk"].get("blob_bytes", 0), len(value))

        self.graceful_stop(d)
        cache_dir = d.home / "cache"
        blob_dir = cache_dir / "blobs"
        blob_files = [p for p in blob_dir.rglob("*") if p.is_file()] if blob_dir.is_dir() else []
        self.assertGreaterEqual(len(blob_files), 1, msg="expected at least one blob file under cache/blobs after storing a >64 KiB value")
        files = [p for p in cache_dir.rglob("*") if p.is_file()]
        needles = [("raw marker", marker), ("base64 marker", H.b64e(marker).encode("ascii"))]
        hits = scan_files(files, cache_dir, needles)
        rel_names = [str(p.relative_to(cache_dir)).replace("\\", "/") for p in files]
        self.assertEqual(hits, [], msg=f"blob plaintext marker found after stopping encrypted daemon: {hits}; files={rel_names}")

        d2 = self.start_daemon(config=config, admin_token=admin, home=d.home, name="encblob2")
        g = self.assert_ok(self.api_get(d2, ns, key="blob", token=admin), "blob get after restart")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), value)
        self.assertEqual(g["entry"].get("version"), version)
        stats2 = self.assert_ok(self.api_stats(d2, token=admin), "blob stats after restart")
        self.assertGreaterEqual(stats2["disk"].get("blob_files", 0), 1)
        self.assertIs(stats2["disk"].get("encryption_enabled"), True)

    def test_restricted_entry_with_encryption_persists_when_allowed(self):
        d, admin, config = self._start_encrypted(name="encrest")
        ns = H.unique_name("encrest")
        canary_disk = ("AGENTCACHE-RESTRICTED-DISK-" + uuid.uuid4().hex + "-" + secrets.token_hex(16)).encode("ascii")
        canary_auto = ("AGENTCACHE-RESTRICTED-AUTO-" + uuid.uuid4().hex + "-" + secrets.token_hex(16)).encode("ascii")
        canary_mem = ("AGENTCACHE-RESTRICTED-MEM-" + uuid.uuid4().hex + "-" + secrets.token_hex(16)).encode("ascii")
        prov = {"sensitivity": "restricted", "trust": "untrusted"}

        r1 = self.set_ok(
            d, ns, canary_disk, key="restricted-disk", ttl_ms=60000, provenance=prov, persistence="disk", token=admin,
            context="restricted disk with encryption",
        )
        self.assertIs(r1.get("persisted"), True, msg="restricted + disk + encryption enabled must persist")
        r2 = self.set_ok(
            d, ns, canary_auto, key="restricted-auto", ttl_ms=60000, provenance=prov, token=admin,
            context="restricted auto with encryption",
        )
        self.assertIs(r2.get("persisted"), True, msg="restricted + auto + encryption enabled must persist")
        r3 = self.set_ok(
            d, ns, canary_mem, key="restricted-mem", ttl_ms=60000, provenance=prov, persistence="memory", token=admin,
            context="restricted memory with encryption",
        )
        self.assertIs(r3.get("persisted"), False, msg="memory persistence is always memory-only")

        for key, value in (("restricted-disk", canary_disk), ("restricted-auto", canary_auto), ("restricted-mem", canary_mem)):
            g = self.assert_ok(self.api_get(d, ns, key=key, token=admin), f"get {key}")
            self.assertEqual(g.get("state"), "fresh")
            self.assertEqual(H.b64d(g["entry"]["value"]), value)
            self.assertEqual(g["entry"]["provenance"].get("sensitivity"), "restricted")

        stats = self.assert_ok(self.api_stats(d, token=admin), "stats restricted encrypted")
        self.assertEqual(stats["disk"].get("entries"), 2, msg="only the two persisted restricted entries may be on disk")

        self.graceful_stop(d)
        cache_dir = d.home / "cache"
        files = [p for p in cache_dir.rglob("*") if p.is_file()]
        needles = []
        for label, value in (("disk", canary_disk), ("auto", canary_auto), ("mem", canary_mem)):
            needles.append((f"{label} raw", value))
            needles.append((f"{label} base64", H.b64e(value).encode("ascii")))
        hits = scan_files(files, cache_dir, needles)
        self.assertEqual(hits, [], msg=f"restricted plaintext found at rest: {hits}")

        d2 = self.start_daemon(config=config, admin_token=admin, home=d.home, name="encrest2")
        for key, value in (("restricted-disk", canary_disk), ("restricted-auto", canary_auto)):
            g = self.assert_ok(self.api_get(d2, ns, key=key, token=admin), f"get {key} after restart")
            self.assertEqual(g.get("state"), "fresh", msg=f"restricted persisted entry {key} must survive restart with encryption")
            self.assertEqual(H.b64d(g["entry"]["value"]), value)
        g = self.assert_ok(self.api_get(d2, ns, key="restricted-mem", token=admin), "get memory-only restricted after restart")
        self.assertEqual(g.get("state"), "miss")
        stats2 = self.assert_ok(self.api_stats(d2, token=admin), "stats restricted after restart")
        self.assertEqual(stats2["disk"].get("entries"), 2)


# ===========================================================================
# 7. CLI surface (spec section 6 CLI; plan 3.1 item 7)
# ===========================================================================

class TestCli(SuiteACase):
    def test_cli_set_get_delete_roundtrip(self):
        d = self.start_daemon(name="cli1")
        ns = H.unique_name("cli")
        binary = get_binary()
        text_value = "cli-value-héllo 世界"

        proc = H.run_cli(
            binary,
            ["set", ns, "k1", "--value", text_value, "--content-type", "text/plain", "--ttl-ms", "60000"],
            home=d.home,
        )
        self.assertEqual(proc.returncode, 0, msg=f"cli set failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli set should print a confirmation on stdout")
        g = self.assert_ok(self.api_get(d, ns, key="k1"), "http get after cli set")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), text_value.encode("utf-8"))
        self.assertEqual(H.base_content_type(g["entry"]["content_type"]), "text/plain")
        self.assertEqual(g["entry"]["fresh_until_ms"] - g["entry"]["created_at_ms"], 60000)

        proc = H.run_cli(binary, ["get", ns, "k1"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli get failed: {H.describe_proc(proc, d.secrets)}")
        self.assertIn(text_value, proc.stdout or "", msg=f"cli get should print the cached value: {H.describe_proc(proc, d.secrets)}")

        proc = H.run_cli(binary, ["get", ns, "k1", "--json"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli get --json failed: {H.describe_proc(proc, d.secrets)}")
        try:
            parsed = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            self.fail(f"cli get --json did not print valid JSON ({exc}): {H.describe_proc(proc, d.secrets)}")
        if isinstance(parsed, dict) and "state" in parsed:
            self.assertEqual(parsed["state"], "fresh", msg=f"cli get --json state: {H.redact_text(str(parsed), d.secrets)}")
        serialized = json.dumps(parsed, ensure_ascii=False)
        raw_b64 = H.b64e(text_value.encode("utf-8"))
        self.assertTrue(
            (text_value in serialized) or (raw_b64 in serialized),
            msg=f"cli get --json output should include the cached value (plaintext or base64): {H.redact_text(str(parsed)[:400], d.secrets)}",
        )

        proc = H.run_cli(binary, ["delete", ns, "k1"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli delete failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli delete should print a confirmation on stdout")
        g = self.assert_ok(self.api_get(d, ns, key="k1"), "http get after cli delete")
        self.assertEqual(g.get("state"), "miss")

        proc = H.run_cli(binary, ["get", ns, "k1"], home=d.home)
        combined = H.redact_text((proc.stdout or "") + "\n" + (proc.stderr or ""), d.secrets)
        if proc.returncode == 0:
            self.assertIn("miss", combined.lower(), msg=f"cli get on a missing key exited 0 without reporting a miss: {H.describe_proc(proc, d.secrets)}")

        blob = b"\x00\x01cli-file-bytes\xff\xfe\x80"
        blob_path = self.tmp / "cli-input.bin"
        blob_path.write_bytes(blob)
        proc = H.run_cli(
            binary,
            ["set", ns, "k-file", "--file", str(blob_path), "--content-type", "application/octet-stream", "--ttl-ms", "30000"],
            home=d.home,
        )
        self.assertEqual(proc.returncode, 0, msg=f"cli set --file failed: {H.describe_proc(proc, d.secrets)}")
        g = self.assert_ok(self.api_get(d, ns, key="k-file"), "http get after cli set --file")
        self.assertEqual(g.get("state"), "fresh")
        self.assertEqual(H.b64d(g["entry"]["value"]), blob)
        self.assertEqual(H.base_content_type(g["entry"]["content_type"]), "application/octet-stream")

        proc = H.run_cli(binary, ["set", ns, "k-bad"], home=d.home)
        self.assertNotEqual(proc.returncode, 0, msg="cli set without --value/--file must fail with a nonzero exit code")
        self.assertTrue(((proc.stdout or "") + (proc.stderr or "")).strip(), "cli usage error should print a message")

    def test_cli_get_allow_stale(self):
        d = self.start_daemon(name="clistale")
        ns = H.unique_name("clistale")
        binary = get_binary()
        meta = self.set_ok(d, ns, b"cli-stale-value", key="stale", ttl_ms=300, stale_ms=8000, context="set stale entry via HTTP")["entry"]
        sleep_until_ms(meta["fresh_until_ms"] + 120)
        self.assertLess(H.now_ms(), meta["stale_until_ms"] - 500, msg="test timing slipped past the stale window")

        proc = H.run_cli(binary, ["get", ns, "stale"], home=d.home)
        combined = H.redact_text((proc.stdout or "") + "\n" + (proc.stderr or ""), d.secrets)
        self.assertNotIn(
            "cli-stale-value", proc.stdout or "", msg=f"cli get without --allow-stale must not return the stale value: {H.describe_proc(proc, d.secrets)}"
        )
        if proc.returncode == 0:
            self.assertIn("miss", combined.lower(), msg=f"cli get inside stale window exited 0 without reporting miss: {H.describe_proc(proc, d.secrets)}")

        proc = H.run_cli(binary, ["get", ns, "stale", "--allow-stale"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli get --allow-stale failed: {H.describe_proc(proc, d.secrets)}")
        self.assertIn(
            "cli-stale-value", proc.stdout or "", msg=f"cli get --allow-stale should print the stale value: {H.describe_proc(proc, d.secrets)}"
        )

        proc = H.run_cli(binary, ["get", ns, "stale", "--allow-stale", "--json"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli get --allow-stale --json failed: {H.describe_proc(proc, d.secrets)}")
        try:
            parsed = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            self.fail(f"cli get --allow-stale --json did not print valid JSON ({exc}): {H.describe_proc(proc, d.secrets)}")
        if isinstance(parsed, dict) and "state" in parsed:
            self.assertEqual(parsed["state"], "stale", msg="cli get --allow-stale --json should report state stale")

    def test_cli_invalidate_erase(self):
        d = self.start_daemon(name="cliops")
        ns = H.unique_name("cliops")
        binary = get_binary()
        self.set_ok(d, ns, b"t1v", key="t1", ttl_ms=60000, tags=["tagA", "tagB"])
        self.set_ok(d, ns, b"t2v", key="t2", ttl_ms=60000, tags=["tagC"])

        proc = H.run_cli(binary, ["invalidate", ns, "tagA"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli invalidate failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli invalidate should print output")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="t1"), "http get t1 after cli invalidate")["state"], "miss")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="t2"), "http get t2 after cli invalidate tagA")["state"], "fresh")

        proc = H.run_cli(binary, ["invalidate", ns, "tagB", "tagC"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli invalidate multiple tags failed: {H.describe_proc(proc, d.secrets)}")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="t2"), "http get t2 after cli invalidate tagC")["state"], "miss")

        self.set_ok(d, ns, b"s1", key="s1", ttl_ms=60000, subjects=["subj:1"])
        self.set_ok(d, ns, b"s2", key="s2", ttl_ms=60000, subjects=["subj:2"])
        self.set_ok(d, ns, b"s3", key="s3", ttl_ms=60000)

        proc = H.run_cli(binary, ["erase", ns, "--subject", "subj:1"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli erase --subject failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli erase should print output")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="s1"), "http get s1 after cli erase --subject")["state"], "miss")
        self.assertEqual(self.assert_ok(self.api_get(d, ns, key="s2"), "http get s2 after cli erase --subject")["state"], "fresh")

        proc = H.run_cli(binary, ["erase", ns, "--all"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli erase --all failed: {H.describe_proc(proc, d.secrets)}")
        for key in ("s2", "s3"):
            self.assertEqual(self.assert_ok(self.api_get(d, ns, key=key), f"http get {key} after cli erase --all")["state"], "miss")

        for label, args in (("no selector", ["erase", ns]), ("both selectors", ["erase", ns, "--all", "--subject", "subj:2"])):
            proc = H.run_cli(binary, args, home=d.home)
            self.assertNotEqual(proc.returncode, 0, msg=f"cli erase with {label} must fail with a nonzero exit code")
            self.assertTrue(((proc.stdout or "") + (proc.stderr or "")).strip(), f"cli erase with {label} should print an error message")

    def test_cli_prune_removes_expired_disk_entries(self):
        d = self.start_daemon(name="cliprune")
        ns = H.unique_name("cliprune")
        binary = get_binary()
        meta = self.set_ok(d, ns, b"expired-value", key="exp", ttl_ms=200, persistence="disk", context="short ttl disk entry")["entry"]
        sleep_until_ms(meta["fresh_until_ms"] + 150)
        stats = self.assert_ok(self.api_stats(d), "stats before prune")
        self.assertGreaterEqual(stats["disk"].get("entries", 0), 1, msg=f"expired disk entry should exist before prune: {stats['disk']}")

        proc = H.run_cli(binary, ["prune"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"cli prune failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli prune should print output")
        stats = self.assert_ok(self.api_stats(d), "stats after prune")
        self.assertEqual(stats["disk"].get("entries"), 0, msg=f"prune should remove expired disk rows: {stats['disk']}")

        proc = H.run_cli(binary, ["prune"], home=d.home)
        self.assertEqual(proc.returncode, 0, msg=f"second cli prune (no expired rows) failed: {H.describe_proc(proc, d.secrets)}")

    def test_cli_stats_and_doctor(self):
        d = self.start_daemon(name="clistats")
        ns = H.unique_name("clistats")
        binary = get_binary()
        self.set_ok(d, ns, b"cli-stats", key="k", ttl_ms=60000)

        proc = H.run_cli(binary, ["stats", "--home", str(d.home), "--json"], home=None, use_home_env=False)
        self.assertEqual(proc.returncode, 0, msg=f"cli stats --home --json failed: {H.describe_proc(proc, d.secrets)}")
        try:
            parsed = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            self.fail(f"cli stats --json did not print valid JSON ({exc}): {H.describe_proc(proc, d.secrets)}")
        self.assertIsInstance(parsed, dict)
        for part in ("core", "disk", "server"):
            self.assertIsInstance(parsed.get(part), dict, msg=f"cli stats --json missing {part}: keys={sorted(parsed.keys())}")
        self.assertEqual(parsed["disk"].get("engine"), "sqlite")
        self.assertIs(parsed["disk"].get("encryption_enabled"), False)

        proc_env = H.run_cli(binary, ["stats", "--json"], home=d.home)
        self.assertEqual(proc_env.returncode, 0, msg=f"cli stats --json via AGENTCACHE_HOME failed: {H.describe_proc(proc_env, d.secrets)}")
        parsed_env = json.loads(proc_env.stdout)
        self.assertEqual(parsed_env.get("disk", {}).get("engine"), "sqlite")

        bad = H.run_cli(binary, ["stats", "--home", str(d.home), "--json"], home=None, use_home_env=False, token="0" * 64)
        self.assertNotEqual(bad.returncode, 0, msg="cli stats with wrong AGENTCACHE_TOKEN must fail with nonzero exit")
        bad_out = H.redact_text((bad.stdout or "") + "\n" + (bad.stderr or ""), d.secrets).lower()
        self.assertTrue(
            any(word in bad_out for word in ("unauthorized", "401", "forbidden", "error")),
            msg=f"cli stats wrong-token output is not meaningful: {H.describe_proc(bad, d.secrets)}",
        )

        proc = H.run_cli(binary, ["doctor", "--home", str(d.home)], home=None, use_home_env=False)
        self.assertEqual(proc.returncode, 0, msg=f"cli doctor failed while daemon is running: {H.describe_proc(proc, d.secrets)}")
        out = H.redact_text((proc.stdout or "") + "\n" + (proc.stderr or ""), d.secrets)
        self.assertTrue(out.strip(), "cli doctor produced no output")
        low = out.lower()
        for word in ("health", "disk", "daemon", "lock"):
            self.assertIn(word, low, msg=f"cli doctor output should mention the {word!r} check: {H.describe_proc(proc, d.secrets)}")

    def test_cli_stop_with_config_token_override(self):
        admin = H.hex_token()
        config = {"principals": [make_principal("admin", admin, ["*"], admin=True)]}
        d = self.start_daemon(config=config, admin_token=admin, name="clistopcfg")
        binary = get_binary()

        proc = H.run_cli(binary, ["stop"], home=d.home)
        self.assertNotEqual(
            proc.returncode, 0, msg=f"cli stop without AGENTCACHE_TOKEN against a config daemon must fail: {H.describe_proc(proc, d.secrets)}"
        )
        self.assertTrue(d.is_running(), "daemon must stay running after an unauthenticated CLI stop")
        self.assertTrue((d.home / "daemon.json").exists(), "daemon.json must remain after a failed CLI stop")

        proc = H.run_cli(binary, ["stop"], home=d.home, token=admin)
        self.assertEqual(proc.returncode, 0, msg=f"cli stop with AGENTCACHE_TOKEN failed: {H.describe_proc(proc, d.secrets)}")
        self.assertTrue((proc.stdout or "").strip(), "cli stop should print output")
        self.assertTrue(d.wait_exit(10.0), msg=f"daemon did not exit after CLI stop.\n{d.diagnostics()}")
        self.assertEqual(d.proc.returncode, 0, msg=f"daemon exit code after CLI stop:\n{d.diagnostics()}")
        self.assertTrue(
            H.wait_until(lambda: not (d.home / "daemon.json").exists(), 5.0),
            msg="daemon.json was not removed after CLI stop",
        )


# ===========================================================================
# Runner: one result line per named test + final summary
# ===========================================================================

class StreamingResult(unittest.TextTestResult):
    def startTest(self, test):
        self._t0 = time.monotonic()
        super().startTest(test)

    def _emit(self, status: str, test, extra: str = "") -> None:
        elapsed = time.monotonic() - getattr(self, "_t0", time.monotonic())
        name = test.id()
        for prefix in ("suite_a.", "__main__."):
            if name.startswith(prefix):
                name = name[len(prefix):]
        print(f"[{status}] {name} ({elapsed:.2f}s){extra}", flush=True)

    def addSuccess(self, test):
        super().addSuccess(test)
        self._emit("PASS", test)

    def addFailure(self, test, err):
        super().addFailure(test, err)
        self._emit("FAIL", test)

    def addError(self, test, err):
        super().addError(test, err)
        self._emit("ERROR", test)

    def addSkip(self, test, reason):
        super().addSkip(test, reason)
        self._emit("SKIP", test, f" - {reason}")

    def addExpectedFailure(self, test, err):
        super().addExpectedFailure(test, err)
        self._emit("XFAIL", test)

    def addUnexpectedSuccess(self, test):
        super().addUnexpectedSuccess(test)
        self._emit("XPASS", test)


def filter_suite(suite: unittest.TestSuite, patterns: list[str]) -> unittest.TestSuite:
    out = unittest.TestSuite()
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            sub = filter_suite(test, patterns)
            if sub.countTestCases():
                out.addTest(sub)
        elif any(pattern in test.id().lower() for pattern in patterns):
            out.addTest(test)
    return out


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    binary = H.resolve_binary()
    if not binary.is_file():
        print(H.binary_missing_message(binary), file=sys.stderr)
        return 2
    global BINARY
    BINARY = binary

    print(f"AgentCache v0.1 integration suite A (binary: {binary})")
    print("Plan 3.1 coverage: 1 lifecycle/discovery/auth, 2 core API, 3 Python+TypeScript clients, 4 auth/isolation, 5 policy/persistence, 6 encryption at rest, 7 CLI")
    print("", flush=True)

    loader = unittest.TestLoader()
    suite = loader.loadTestsFromModule(sys.modules[__name__])
    patterns = [a.lower() for a in args if not a.startswith("-")]
    if patterns:
        suite = filter_suite(suite, patterns)
        if suite.countTestCases() == 0:
            print(f"No tests match filters: {patterns}", file=sys.stderr)
            return 2

    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=0, resultclass=StreamingResult, descriptions=False)
    result = runner.run(suite)
    total = result.testsRun
    failures = len(result.failures)
    errors = len(result.errors)
    skipped = len(result.skipped)
    expected_failures = len(result.expectedFailures)
    passed = total - failures - errors - skipped - expected_failures
    print(
        f"SUMMARY: total={total} passed={passed} failed={failures} errors={errors} skipped={skipped}"
        + (f" expected_failures={expected_failures}" if expected_failures else ""),
        flush=True,
    )
    if result.wasSuccessful():
        print("RESULT: PASS", flush=True)
        return 0
    print("RESULT: FAIL", flush=True)
    return 1


if __name__ == "__main__":
    sys.exit(main())
