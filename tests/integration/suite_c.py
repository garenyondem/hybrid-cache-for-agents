#!/usr/bin/env python3
"""Black-box regression suite C for AgentCache reliability, security, and DX fixes.

Python 3.13 stdlib only. Starts real daemons, MCP servers, mock loopback servers,
and Node.js subprocesses (clients/ts/dist) against temporary homes.

Binary resolution: AGENTCACHE_BIN override, otherwise target/release/agentcache[.exe].
Exit code 0 only when every test passes.
"""

from __future__ import annotations

import contextlib
import http.client
import io
import json
import os
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urlsplit

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import suite_c_helpers as H  # noqa: E402

for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

# Make the stdlib Python SDK importable when running this file directly, and also
# export PYTHONPATH for child Python subprocesses.
if str(H.PY_CLIENT_DIR) not in sys.path:
    sys.path.insert(0, str(H.PY_CLIENT_DIR))
os.environ["PYTHONPATH"] = str(H.PY_CLIENT_DIR) + (
    os.pathsep + os.environ["PYTHONPATH"] if os.environ.get("PYTHONPATH") else ""
)
os.environ["PYTHONIOENCODING"] = "utf-8"
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

from agentcache import AgentCacheError, CacheClient  # noqa: E402


# ---------------------------------------------------------------------------
# Custom unittest result class (never shadows self.errors / self.failures lists)
# ---------------------------------------------------------------------------


class SuiteCResult(unittest.TextTestResult):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.passed_count = 0
        self.failed_count = 0
        self.errored_count = 0
        self.skipped_count = 0
        self._start_times: dict[str, float] = {}

    @staticmethod
    def _name(test: unittest.TestCase) -> str:
        return test.id().split(".")[-1]

    def startTest(self, test: unittest.TestCase) -> None:
        super().startTest(test)
        self._start_times[test.id()] = time.monotonic()

    def _elapsed(self, test: unittest.TestCase) -> float:
        return time.monotonic() - self._start_times.get(test.id(), time.monotonic())

    def _print_detail(self, err) -> None:
        text = "".join(traceback.format_exception(*err))
        text = H.redact(text)
        if len(text) > 7000:
            text = text[:7000] + "\n... <traceback truncated>"
        print(text.rstrip(), flush=True)

    def addSuccess(self, test: unittest.TestCase) -> None:
        super().addSuccess(test)
        self.passed_count += 1
        print(f"[PASS] {self._name(test)} ({self._elapsed(test):.2f}s)", flush=True)

    def addFailure(self, test: unittest.TestCase, err) -> None:
        super().addFailure(test, err)
        self.failed_count += 1
        print(f"[FAIL] {self._name(test)} ({self._elapsed(test):.2f}s)", flush=True)
        self._print_detail(err)

    def addError(self, test: unittest.TestCase, err) -> None:
        super().addError(test, err)
        self.errored_count += 1
        print(f"[ERROR] {self._name(test)} ({self._elapsed(test):.2f}s)", flush=True)
        self._print_detail(err)

    def addSkip(self, test: unittest.TestCase, reason: str) -> None:
        super().addSkip(test, reason)
        self.skipped_count += 1
        print(f"[SKIP] {self._name(test)}: {H.snippet(reason, 200)}", flush=True)

    def addUnexpectedSuccess(self, test: unittest.TestCase) -> None:
        super().addUnexpectedSuccess(test)
        self.failed_count += 1
        print(f"[FAIL] {self._name(test)} (unexpected success)", flush=True)

    def printErrors(self) -> None:  # details already printed in addFailure/addError
        return


# ---------------------------------------------------------------------------
# Base TestCase
# ---------------------------------------------------------------------------


class SuiteCBase(unittest.TestCase):
    maxDiff = None

    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="agentcache-suite-c-")).resolve()
        H.track_root(self.root)
        # Registered FIRST so it runs LAST in LIFO cleanup order.
        self.addCleanup(self._cleanup_root)

    def _cleanup_root(self) -> None:
        H.rmtree_robust(self.root)
        H.untrack_root(self.root)

    @contextlib.contextmanager
    def clean_sdk_env(self, **overrides: str | None):
        saved = {k: os.environ.get(k) for k in ("AGENTCACHE_URL", "AGENTCACHE_TOKEN", "AGENTCACHE_HOME")}
        try:
            for k in saved:
                os.environ.pop(k, None)
            for k, v in overrides.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = str(v)
            yield
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def make_home(self, name: str = "home", token: str | None = None) -> Path:
        home = self.root / name
        home.mkdir(parents=True, exist_ok=True)
        H.track_home(home, token)
        if token:
            H.register_secret(token)

        def _clean(h: Path = home, t: str | None = token) -> None:
            try:
                H.stop_home_daemon(h, token=t)
            finally:
                H.untrack_home(h)

        self.addCleanup(_clean)
        return home

    def register_home_dir(self, home: Path, token: str | None = None) -> Path:
        home = Path(home)
        H.track_home(home, token)
        self.addCleanup(H.stop_home_daemon, home, token)
        return home

    def write_config(self, name: str, cfg: dict) -> Path:
        cfg_dir = self.root / "configs"
        cfg_dir.mkdir(parents=True, exist_ok=True)
        path = cfg_dir / f"{name}-{secrets.token_hex(3)}.json"
        path.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")
        return path

    def start_daemon(
        self,
        home: Path,
        *,
        config: dict | None = None,
        config_path: Path | None = None,
        token: str | None = None,
        port: int | None = None,
        env_extra: dict | None = None,
        label: str = "d",
        timeout: float = 15.0,
    ) -> H.TestDaemon:
        d = H.TestDaemon(
            Path(home),
            config=config,
            config_path=config_path,
            port=port,
            token=token,
            env_extra=env_extra,
            log_dir=self.root / "logs",
            label=label,
        )
        self.addCleanup(d.force_cleanup)
        self.addCleanup(d.stop)
        d.start(timeout=timeout)
        H.track_home(d.home, d.token)
        return d

    def start_mcp(self, args: list[str], env: dict[str, str] | None = None) -> H.McpProcess:
        m = H.McpProcess(args, env=env)
        self.addCleanup(m.cleanup)
        return m

    def make_mock(self, responder: H.Responder | None = None) -> H.MockHTTPServer:
        srv = H.MockHTTPServer(responder)
        self.addCleanup(srv.close)
        return srv

    def run_cli(
        self,
        args: list,
        *,
        env: dict[str, str] | None = None,
        timeout: float = 15.0,
        input_text: str | None = None,
    ) -> subprocess.CompletedProcess:
        kwargs: dict = dict(
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env if env is not None else H.base_env(),
            cwd=str(H.REPO_ROOT),
            timeout=timeout,
        )
        if input_text is None:
            kwargs["stdin"] = subprocess.DEVNULL
        else:
            kwargs["input"] = input_text
        return subprocess.run([str(H.BINARY)] + [str(a) for a in args], **kwargs)

    def run_py_script(self, script: str, env: dict[str, str]) -> subprocess.CompletedProcess:
        full_env = dict(env)
        full_env["PYTHONPATH"] = str(H.PY_CLIENT_DIR) + (
            os.pathsep + full_env["PYTHONPATH"] if full_env.get("PYTHONPATH") else ""
        )
        full_env["PYTHONIOENCODING"] = "utf-8"
        full_env["PYTHONDONTWRITEBYTECODE"] = "1"
        return subprocess.run(
            [sys.executable, "-c", script],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=full_env,
            cwd=str(H.REPO_ROOT),
            timeout=30.0,
        )

    def assert_health_ok(self, url: str, label: str = "daemon") -> dict:
        status, body = H.fetch_health(url, timeout=3.0)
        self.assertEqual(status, 200, f"{label}: GET /health expected 200, got {status} body={H.snippet(body)}")
        self.assertIsInstance(body, dict, f"{label}: /health body not object: {H.snippet(body)}")
        self.assertEqual(body.get("status"), "ok", f"{label}: /health status != ok: {H.snippet(body)}")
        return body

    def assert_json_valid_lines(self, raw_lines: list[str], label: str) -> list[dict]:
        parsed = []
        for idx, line in enumerate(raw_lines):
            self.assertTrue(line.strip(), f"{label}: blank line at stdout line {idx}")
            try:
                obj = json.loads(line)
            except Exception as exc:
                self.fail(f"{label}: non-JSON stdout line {idx} ({exc}): {H.snippet(line, 300)}")
            self.assertIsInstance(obj, dict, f"{label}: stdout line {idx} not a JSON object")
            self.assertEqual(obj.get("jsonrpc"), "2.0", f"{label}: stdout line {idx} not JSON-RPC 2.0")
            parsed.append(obj)
        return parsed

    def assert_cache_entry_matches(self, g: dict, expected_bytes: bytes, label: str) -> None:
        self.assertIsInstance(g, dict, f"{label}: cache_get result not dict")
        self.assertEqual(g.get("state"), "fresh", f"{label}: expected fresh state, got {H.snippet(json.dumps(g), 400)}")
        entry = g.get("entry")
        self.assertIsInstance(entry, dict, f"{label}: missing entry object: {H.snippet(json.dumps(g), 400)}")
        self.assertEqual(H.b64d(entry["value"]), expected_bytes, f"{label}: base64 entry value mismatch")


def _enc_config(admin_token: str, max_ttl_ms: int = 100000) -> dict:
    key_hex = secrets.token_hex(32)
    H.register_secret(key_hex)
    return {
        "port": 0,
        "limits": {"max_ttl_ms": max_ttl_ms},
        "principals": [{"name": "admin", "token": admin_token, "namespaces": ["*"], "admin": True}],
        "encryption": {"enabled": True, "active_key": "k1", "keys": {"k1": key_hex}},
    }


# ---------------------------------------------------------------------------
# 28 focused black-box regression tests
# ---------------------------------------------------------------------------


class SuiteCTests(SuiteCBase):

    # 1. Uptime guard
    def test_01_uptime_guard(self):
        home = self.make_home("uptime-home")
        d = self.start_daemon(home, label="uptime")
        t0 = time.monotonic()
        self.assert_health_ok(d.url, "initial")
        time.sleep(2.5)
        self.assertIsNone(d.proc.poll(), f"daemon exited early at ~2.5s with rc={d.proc.returncode}")
        self.assertTrue((home / "daemon.json").exists(), "daemon.json missing at ~2.5s")
        self.assert_health_ok(d.url, "2.5s")

        remaining = 6.1 - (time.monotonic() - t0)
        if remaining > 0:
            time.sleep(remaining)
        self.assertGreater(time.monotonic() - t0, 5.5)
        self.assertIsNone(
            d.proc.poll(),
            f"daemon self-terminated during normal uptime (>5.5s) rc={d.proc.poll()} stderr={d.stderr_tail()}",
        )
        self.assertTrue((home / "daemon.json").is_file(), "daemon.json removed while daemon still running at >6s")
        self.assert_health_ok(d.url, "6.1s")

        cp = self.run_cli(["stop", "--home", str(home)], timeout=12.0)
        self.assertEqual(cp.returncode, 0, f"agentcache stop failed: stdout={H.snippet(cp.stdout)} stderr={H.snippet(cp.stderr)}")
        rc = d.proc.wait(timeout=10.0)
        self.assertEqual(rc, 0, f"daemon process exited nonzero after clean stop: {rc} stderr={d.stderr_tail()}")
        self.assertFalse((home / "daemon.json").exists(), "daemon.json still present after clean stop")

    # 2a. Python cross-origin token non-borrowing + explicit base_url/token positive
    def test_02_py_cross_origin_token_non_borrowing(self):
        home_a = self.make_home("home-a")
        d_a = self.start_daemon(home_a, label="originA")
        mock_b = self.make_mock()

        def expect_local_refusal(fn, label: str) -> None:
            err = None
            try:
                fn()
            except AgentCacheError as exc:
                err = exc
            self.assertIsNotNone(err, f"{label}: expected AgentCacheError local refusal, but call succeeded")
            self.assertEqual(err.code, "invalid_input", f"{label}: code={err.code} msg={H.snippet(err.message, 300)}")
            self.assertEqual(err.status, 0, f"{label}: expected status=0, got {err.status}")

        with self.clean_sdk_env(AGENTCACHE_URL=mock_b.url):
            holder = {}

            def env_url_case():
                c = CacheClient(home=str(home_a), timeout=5.0)
                holder["c"] = c
                try:
                    c.get("ns", "k")
                finally:
                    c.close()

            expect_local_refusal(env_url_case, "AGENTCACHE_URL to mock B without token")
            self.assertEqual(mock_b.request_count, 0, "mock B received requests during env URL refusal")

            def explicit_base_url_case():
                c = CacheClient(base_url=mock_b.url, home=str(home_a), timeout=5.0)
                holder["c2"] = c
                try:
                    c.set("ns", "k", "x", ttl_ms=60000)
                finally:
                    c.close()

            expect_local_refusal(explicit_base_url_case, "explicit base_url to mock B without token")
            self.assertEqual(mock_b.request_count, 0, "mock B received requests during base_url refusal")

        # Positive: explicit base_url + explicit token on real daemon A.
        with self.clean_sdk_env(AGENTCACHE_URL=mock_b.url):
            c_real = CacheClient(base_url=d_a.url, token=d_a.token, home=str(home_a), timeout=5.0)
            try:
                c_real.set("ns", "pos-real", "real-daemon-value", ttl_ms=60000)
                g = c_real.get("ns", "pos-real")
                self.assertEqual(g.state, "fresh")
                self.assertEqual(g.entry.text, "real-daemon-value")
            finally:
                c_real.close()

        # Positive: explicit base_url + explicit token to mock C sends Authorization only to C.
        mock_c = self.make_mock()
        tok_c = H.hex_token(16)
        with self.clean_sdk_env(AGENTCACHE_URL=mock_b.url):
            c_mc = CacheClient(base_url=mock_c.url, token=tok_c, home=str(home_a), timeout=5.0)
            try:
                g = c_mc.get("ns", "k")
                self.assertEqual(g.state, "miss")
            finally:
                c_mc.close()
        self.assertEqual(mock_c.request_count, 1, "mock C should have received exactly one request")
        auth = mock_c.snapshot_requests()[0]["headers"].get("authorization")
        self.assertEqual(auth, f"Bearer {tok_c}", "Authorization header not sent to intended mock C")
        self.assertEqual(mock_b.request_count, 0, "mock B still must have zero requests after positive checks")

    # 2b. TS cross-origin token non-borrowing + explicit baseUrl/token positive
    def test_03_ts_cross_origin_token_non_borrowing(self):
        home_a = self.make_home("home-ts-a")
        d_a = self.start_daemon(home_a, label="originATs")
        mock_b = self.make_mock()
        mock_c = self.make_mock()
        tok_c = H.hex_token(16)

        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const out = {{ cases: {{}} }};
async function capture(name, fn) {{
  try {{
    await fn();
    out.cases[name] = {{ threw: false }};
  }} catch (err) {{
    out.cases[name] = {{
      threw: true,
      isAse: err instanceof AgentCacheError,
      code: err?.code ?? null,
      status: err?.status ?? null,
      msg: String(err?.message ?? err),
    }};
  }}
}}
await capture("envUrlGet", async () => {{
  const c = new CacheClient({{ home: {json.dumps(str(home_a))} }});
  try {{ await c.get("ns", "k"); }} finally {{ c.close(); }}
}});
await capture("envUrlSet", async () => {{
  const c = new CacheClient({{ home: {json.dumps(str(home_a))} }});
  try {{ await c.set("ns", "k", "v", {{ ttlMs: 60000 }}); }} finally {{ c.close(); }}
}});
await capture("baseUrlGet", async () => {{
  const c = new CacheClient({{ baseUrl: {json.dumps(mock_b.url)}, home: {json.dumps(str(home_a))} }});
  try {{ await c.get("ns", "k"); }} finally {{ c.close(); }}
}});
// Positive to real daemon A with explicit baseUrl + token.
const cr = new CacheClient({{ baseUrl: {json.dumps(d_a.url)}, token: {json.dumps(d_a.token)}, home: {json.dumps(str(home_a))} }});
await cr.set("ns", "pos-ts", "ts-explicit-ok", {{ ttlMs: 60000 }});
const gr = await cr.get("ns", "pos-ts");
out.posReal = {{ state: gr.state, text: gr.state !== "miss" ? gr.entry.text() : null }};
cr.close();
// Positive to mock C with explicit baseUrl + token.
const cc = new CacheClient({{ baseUrl: {json.dumps(mock_c.url)}, token: {json.dumps(tok_c)}, home: {json.dumps(str(home_a))} }});
const gc = await cc.get("ns", "k");
out.posMock = {{ state: gc.state }};
cc.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        env = H.base_env({"AGENTCACHE_URL": mock_b.url})
        cp = H.run_node(script, env=env, timeout=30.0)
        self.assertEqual(cp.returncode, 0, f"node script failed: stderr={H.snippet(cp.stderr, 800)}")
        out = H.parse_last_json(cp.stdout)
        for name in ("envUrlGet", "envUrlSet", "baseUrlGet"):
            c = out["cases"][name]
            self.assertTrue(c.get("threw"), f"{name}: expected local refusal, got success: {c}")
            self.assertTrue(c.get("isAse"), f"{name}: thrown error not AgentCacheError: {c}")
            self.assertEqual(c.get("code"), "invalid_input", f"{name}: code={c.get('code')}")
            self.assertEqual(c.get("status"), 0, f"{name}: status={c.get('status')}")
        self.assertEqual(out["posReal"], {"state": "fresh", "text": "ts-explicit-ok"})
        self.assertEqual(out["posMock"], {"state": "miss"})
        self.assertEqual(mock_b.request_count, 0, "mock B must record zero requests")
        self.assertEqual(mock_c.request_count, 1)
        self.assertEqual(mock_c.snapshot_requests()[0]["headers"].get("authorization"), f"Bearer {tok_c}")

    # 2c. CLI cross-origin token non-borrowing
    def test_04_cli_cross_origin_token_non_borrowing(self):
        home_a = self.make_home("home-cli-a")
        d_a = self.start_daemon(home_a, label="cliOriginA")
        mock_b = self.make_mock()

        cp1 = self.run_cli(
            ["get", "--url", mock_b.url, "--home", str(home_a), "ns", "k", "--json"],
            env=H.base_env(),
            timeout=15.0,
        )
        self.assertNotEqual(cp1.returncode, 0, f"CLI get --url <mockB> --home <homeA> unexpectedly succeeded: {H.snippet(cp1.stdout)}")
        self.assertEqual(mock_b.request_count, 0, "mock B got requests from CLI --url refusal")
        self.assertNotIn(str(d_a.token), cp1.stderr)
        self.assertTrue(cp1.stderr.strip(), "CLI refusal should print a clear stderr error")

        cp2 = self.run_cli(
            ["get", "ns", "k", "--json"],
            env=H.base_env({"AGENTCACHE_URL": mock_b.url, "AGENTCACHE_HOME": str(home_a)}),
            timeout=15.0,
        )
        self.assertNotEqual(cp2.returncode, 0, "CLI AGENTCACHE_URL cross-origin without token unexpectedly succeeded")
        self.assertEqual(mock_b.request_count, 0, "mock B got requests from CLI AGENTCACHE_URL refusal")

    # 3. Redirect blocking
    def test_05_redirect_blocking(self):
        target = self.make_mock()
        redir = self.make_mock(
            responder=lambda m, p, h, b: (302, {"Location": target.url + p}, b"")
        )
        tok = H.hex_token(16)

        c_py = CacheClient(base_url=redir.url, token=tok, timeout=5.0)
        try:
            with self.assertRaises(AgentCacheError, msg="Python client followed or accepted 302 redirect"):
                c_py.get("ns", "k")
        finally:
            c_py.close()
        self.assertEqual(target.request_count, 0, "redirect target received Python client request (Authorization leak risk)")

        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const c = new CacheClient({{ baseUrl: {json.dumps(redir.url)}, token: {json.dumps(tok)}, timeoutMs: 5000 }});
const out = {{}};
try {{ await c.get("ns", "k"); out.getRejected = false; }} catch (e) {{ out.getRejected = true; out.getIsAse = e instanceof AgentCacheError; out.getCode = e?.code; }}
try {{ await c.set("ns", "k", "v", {{ ttlMs: 60000 }}); out.setRejected = false; }} catch (e) {{ out.setRejected = true; out.setIsAse = e instanceof AgentCacheError; }}
c.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=20.0)
        self.assertEqual(cp.returncode, 0, f"node redirect test crashed: {H.snippet(cp.stderr, 600)}")
        out = H.parse_last_json(cp.stdout)
        self.assertTrue(out.get("getRejected") and out.get("getIsAse"), f"TS get did not reject with AgentCacheError on 302: {out}")
        self.assertTrue(out.get("setRejected") and out.get("setIsAse"), f"TS set did not reject with AgentCacheError on 302: {out}")
        self.assertGreaterEqual(redir.request_count, 3, "redirect source mock should have received the client requests")
        self.assertEqual(target.request_count, 0, "redirect target received TS requests (must be zero)")

    # 4. Token redaction
    def test_06_token_redaction_py_and_ts(self):
        actual_token = "toksecret" + H.hex_token(20)
        H.register_secret(actual_token)
        mock = self.make_mock(
            responder=lambda m, p, h, b: (
                400,
                None,
                {"error": {"code": "invalid_input", "message": f"bad token {actual_token}"}},
            )
        )

        c = CacheClient(base_url=mock.url, token=actual_token, timeout=5.0)
        try:
            err = None
            try:
                c.get("ns", "k")
            except AgentCacheError as exc:
                err = exc
            self.assertIsNotNone(err, "expected AgentCacheError from 400 mock")
            self.assertEqual(err.code, "invalid_input")
            self.assertEqual(err.status, 400)
            for label, val in (
                ("message", err.message),
                ("str(err)", str(err)),
                ("args", repr(err.args)),
                ("repr(err)", repr(err)),
            ):
                self.assertNotIn(actual_token, val, f"token leaked in Python error {label}")
            self.assertIn("[redacted]", err.message, f"expected [redacted] replacement in message: {H.snippet(err.message)}")
        finally:
            c.close()

        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const tok = {json.dumps(actual_token)};
const c = new CacheClient({{ baseUrl: {json.dumps(mock.url)}, token: tok }});
let out;
try {{
  await c.get("ns", "k");
  out = {{ threw: false }};
}} catch (err) {{
  out = {{
    threw: true,
    isAse: err instanceof AgentCacheError,
    code: err?.code,
    status: err?.status,
    leakMessage: String(err?.message ?? "").includes(tok),
    leakString: String(err).includes(tok),
    leakStack: String(err?.stack ?? "").includes(tok),
    leakCause: String(err?.cause?.stack ?? err?.cause?.message ?? err?.cause ?? "").includes(tok),
    hasRedacted: String(err?.message ?? "").includes("[redacted]"),
  }};
}}
c.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=20.0)
        self.assertEqual(cp.returncode, 0, f"node redaction script failed: {H.snippet(cp.stderr, 600)}")
        out = H.parse_last_json(cp.stdout)
        self.assertTrue(out.get("threw") and out.get("isAse"), f"TS did not throw AgentCacheError: {out}")
        self.assertEqual(out.get("code"), "invalid_input")
        self.assertEqual(out.get("status"), 400)
        for field in ("leakMessage", "leakString", "leakStack", "leakCause"):
            self.assertFalse(out.get(field), f"token leaked in TS error field {field}")
        self.assertTrue(out.get("hasRedacted"), f"TS message lacked [redacted]: {out}")

    # 5a. Python/TS env parity
    def test_07_py_ts_env_parity(self):
        home = self.make_home("env-parity-home")
        admin_tok = H.hex_token(24)
        cfg = {
            "port": 0,
            "principals": [{"name": "admin", "token": admin_tok, "namespaces": ["*"], "admin": True}],
        }
        d = self.start_daemon(home, config=cfg, label="envcfg")
        disc = H.read_daemon_json(home)
        self.assertIsNotNone(disc)
        self.assertNotIn("token", disc, "config-mode daemon.json must omit token")

        env1 = H.base_env({"AGENTCACHE_URL": d.url, "AGENTCACHE_TOKEN": admin_tok})
        py_script = f"""
import json
from agentcache import CacheClient
c = CacheClient(home={json.dumps(str(home))}, timeout=10.0)
try:
    c.set("env-ns", "py-env", "py-env-val", ttl_ms=60000)
    g = c.get("env-ns", "py-env")
    print(json.dumps({{"state": g.state, "text": g.entry.text if g.entry else None}}))
finally:
    c.close()
"""
        cp_py = self.run_py_script(py_script, env1)
        self.assertEqual(cp_py.returncode, 0, f"Python env parity failed: stderr={H.snippet(cp_py.stderr, 800)}")
        out_py = H.parse_last_json(cp_py.stdout, "py-env")
        self.assertEqual(out_py, {"state": "fresh", "text": "py-env-val"})

        ts_script = f"""
import {{ CacheClient }} from {json.dumps(H.TS_MODULE_URL)};
const c = new CacheClient({{ home: {json.dumps(str(home))} }});
try {{
  await c.set("env-ns", "ts-env", "ts-env-val", {{ ttlMs: 60000 }});
  const g = await c.get("env-ns", "ts-env");
  process.stdout.write(JSON.stringify({{ state: g.state, text: g.state !== "miss" ? g.entry.text() : null }}) + "\\n");
}} finally {{
  c.close();
}}
"""
        cp_ts = H.run_node(ts_script, env=env1, timeout=25.0)
        self.assertEqual(cp_ts.returncode, 0, f"TS env parity failed: stderr={H.snippet(cp_ts.stderr, 800)}")
        self.assertEqual(H.parse_last_json(cp_ts.stdout, "ts-env"), {"state": "fresh", "text": "ts-env-val"})

        # Token-only env parity (URL from daemon.json in `home`, token from AGENTCACHE_TOKEN).
        env2 = H.base_env({"AGENTCACHE_TOKEN": admin_tok})
        cp_py2 = self.run_py_script(
            f"""
import json
from agentcache import CacheClient
with CacheClient(home={json.dumps(str(home))}, timeout=10.0) as c:
    g = c.get("env-ns", "ts-env")
    print(json.dumps({{"state": g.state, "text": g.entry.text if g.entry else None}}))
""",
            env2,
        )
        self.assertEqual(cp_py2.returncode, 0, f"Python token-only env failed: {H.snippet(cp_py2.stderr, 600)}")
        self.assertEqual(H.parse_last_json(cp_py2.stdout, "py-env2"), {"state": "fresh", "text": "ts-env-val"})

        cp_ts2 = H.run_node(
            ts_script.replace(
                'await c.set("env-ns", "ts-env", "ts-env-val", { ttlMs: 60000 });',
                'await c.set("env-ns", "ts-env-2", "ts-env-val-2", { ttlMs: 60000 });',
            ).replace('c.get("env-ns", "ts-env")', 'c.get("env-ns", "ts-env-2")').replace(
                '"ts-env-val"', '"ts-env-val-2"'
            ),
            env=env2,
            timeout=25.0,
        )
        self.assertEqual(cp_ts2.returncode, 0, f"TS token-only env failed: {H.snippet(cp_ts2.stderr, 600)}")
        self.assertEqual(H.parse_last_json(cp_ts2.stdout, "ts-env2"), {"state": "fresh", "text": "ts-env-val-2"})

    # 5b. Python home-discovered client restart recovery (same client instance)
    def test_08_py_restart_recovery(self):
        home = self.make_home("restart-py-home")
        d1 = self.start_daemon(home, label="rpy1")
        old_port = urlsplit(d1.url).port
        old_token = d1.token

        with self.clean_sdk_env():
            client = CacheClient(home=str(home), timeout=8.0)
            self.addCleanup(client.close)
            client.set("rns", "k-before", "py-before-restart", ttl_ms=600000)
            self.assertEqual(client.get("rns", "k-before").entry.text, "py-before-restart")
            self.assertEqual(client.base_url, d1.url)

            d1.stop()
            self.assertIsNotNone(d1.proc.poll(), "daemon 1 did not exit on stop")
            self.assertFalse((home / "daemon.json").exists(), "daemon.json still exists after stop")

            blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            self.addCleanup(H.close_socket, blocker)
            blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 0)
            blocker.bind(("127.0.0.1", old_port))
            blocker.listen(1)

            d2 = self.start_daemon(home, label="rpy2")
            H.close_socket(blocker)
            self.assertNotEqual(d2.token, old_token, "restart must generate a new token")
            self.assertNotEqual(urlsplit(d2.url).port, old_port, "restart must bind a new ephemeral port")
            self.assertNotEqual(d2.url, old_url if (old_url := client.base_url) else None)

            # Same Python CacheClient instance must recover via daemon.json without recreation.
            s = client.set("rns", "k-after", "py-after-restart", ttl_ms=600000)
            self.assertTrue(s.stored)
            self.assertEqual(client.get("rns", "k-after").entry.text, "py-after-restart")
            self.assertEqual(client.get("rns", "k-before").entry.text, "py-before-restart")
            self.assertEqual(client.base_url.rstrip("/"), d2.url.rstrip("/"))

    # 5c. TypeScript home-discovered client restart recovery (same client instance)
    def test_09_ts_restart_recovery(self):
        home = self.make_home("restart-ts-home")
        d1 = self.start_daemon(home, label="rts1")
        old_port = urlsplit(d1.url).port
        old_token = d1.token

        script = f"""
import {{ CacheClient }} from {json.dumps(H.TS_MODULE_URL)};
import readline from "node:readline";
const client = new CacheClient({{ home: {json.dumps(str(home))}, timeoutMs: 8000 }});
const rl = readline.createInterface({{ input: process.stdin }});
let chain = Promise.resolve();
function reply(obj) {{ process.stdout.write(JSON.stringify(obj) + "\\n"); }}
rl.on("line", (line) => {{
  chain = chain.then(async () => {{
    const cmd = JSON.parse(line);
    try {{
      if (cmd.op === "phase1") {{
        await client.set("rns", "ts-before", "ts-before-restart", {{ ttlMs: 600000 }});
        const g = await client.get("rns", "ts-before");
        reply({{ ok: true, text: g.state !== "miss" ? g.entry.text() : null }});
      }} else if (cmd.op === "phase2") {{
        await client.set("rns", "ts-after", "ts-after-restart", {{ ttlMs: 600000 }});
        const g1 = await client.get("rns", "ts-after");
        const g0 = await client.get("rns", "ts-before");
        reply({{
          ok: true,
          afterText: g1.state !== "miss" ? g1.entry.text() : null,
          beforeText: g0.state !== "miss" ? g0.entry.text() : null,
        }});
      }} else if (cmd.op === "quit") {{
        client.close();
        reply({{ ok: true, bye: true }});
        rl.close();
        process.stdin.destroy();
      }}
    }} catch (err) {{
      reply({{ ok: false, code: err?.code ?? null, status: err?.status ?? null, message: String(err?.message ?? err) }});
    }}
  }});
}});
"""
        env = H.base_env({"HOME": os.environ.get("HOME", "")})
        ns = H.NodeSession(script, env=env)
        self.addCleanup(ns.close)
        with self.clean_sdk_env():
            # NodeSession inherits base_env without AGENTCACHE_URL/TOKEN already;
            # explicit clean env for extra safety:
            pass

        r1 = ns.call({"op": "phase1"}, timeout=20.0)
        self.assertTrue(r1.get("ok") and r1.get("text") == "ts-before-restart", f"TS phase1 failed: {r1}")

        d1.stop()
        self.assertIsNotNone(d1.proc.poll())

        blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.addCleanup(H.close_socket, blocker)
        blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 0)
        blocker.bind(("127.0.0.1", old_port))
        blocker.listen(1)
        d2 = self.start_daemon(home, label="rts2")
        H.close_socket(blocker)
        self.assertNotEqual(d2.token, old_token)
        self.assertNotEqual(urlsplit(d2.url).port, old_port)

        r2 = ns.call({"op": "phase2"}, timeout=20.0)
        self.assertTrue(r2.get("ok"), f"TS restart recovery failed (same client instance): {r2}")
        self.assertEqual(r2.get("afterText"), "ts-after-restart")
        self.assertEqual(r2.get("beforeText"), "ts-before-restart")

        rq = ns.call({"op": "quit"}, timeout=5.0)
        self.assertTrue(rq.get("ok"))
        self.assertEqual(ns.proc.wait(timeout=5.0), 0, "Node session did not exit cleanly with code 0")
        H.untrack_proc(ns.proc)

    # 6. Encrypted home keyless-open protection
    def test_10_encrypted_home_keyless_protection(self):
        home = self.make_home("enc-keyless-home")
        admin_tok = H.hex_token(24)
        cfg = _enc_config(admin_tok, max_ttl_ms=100000)
        cfg_path = self.write_config("enc-keyless", cfg)

        inline_val = b"INLINE-ENCRYPTED-VALUE-7f3a91c2e8b4d6f0"
        blob_val = ("BLOB-ENCRYPTED-CHUNK-0123456789abcdef-" * 6000).encode("utf-8")
        self.assertGreater(len(blob_val), 100000)  # well above 64 KiB blob threshold

        d = self.start_daemon(home, config_path=cfg_path, token=admin_tok, label="enc1")
        c = d.py_client()
        try:
            s1 = c.set("enc-ns", "inline-key", inline_val, ttl_ms=60000, persistence="disk")
            s2 = c.set("enc-ns", "blob-key", blob_val, ttl_ms=60000, persistence="disk")
            self.assertTrue(s1.persisted and s1.entry.persisted, f"inline set not persisted: {s1}")
            self.assertTrue(s2.persisted and s2.entry.persisted, f"blob set not persisted: {s2}")
            st = c.stats()
            self.assertTrue(st["disk"]["encryption_enabled"], f"encryption_enabled not true: {st['disk']}")
            self.assertEqual(st["disk"]["corruptions"], 0)
        finally:
            c.close()

        # Confirm plaintext actually encrypted at rest before stopping.
        db_raw = (home / "cache" / "cache.db").read_bytes()
        self.assertNotIn(inline_val, db_raw, "inline value stored in plaintext in cache.db despite encryption")
        blob_dir = home / "cache" / "blobs"
        blob_files = list(blob_dir.glob("*")) if blob_dir.is_dir() else []
        self.assertTrue(blob_files, "no blob files written for large value")
        for bf in blob_files:
            self.assertNotIn(b"0123456789abcdef-0123456789abcdef", bf.read_bytes(), "blob stored unencrypted")

        d.stop()
        self.assertIsNotNone(d.proc.poll(), "encrypted daemon did not exit")
        self.assertFalse((home / "daemon.json").exists())

        snap_before = H.snapshot_disk_safety(home)
        self.assertEqual(snap_before["encryption_mode"], "enabled")
        self.assertEqual(snap_before["entry_count"], 2, f"expected 2 disk entries, got {snap_before['entry_count']}")

        t0 = time.monotonic()
        kp = subprocess.run(
            [str(H.BINARY), "serve", "--home", str(home)],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=H.base_env(),
            cwd=str(H.REPO_ROOT),
            timeout=10.0,
        )
        elapsed = time.monotonic() - t0
        self.assertNotEqual(kp.returncode, 0, f"keyless serve on encrypted home unexpectedly succeeded (elapsed={elapsed:.2f}s)")
        self.assertLess(elapsed, 10.0, f"keyless serve took too long to fail: {elapsed:.2f}s")
        self.assertTrue(kp.stderr.strip(), f"keyless failure had empty stderr: stdout={H.snippet(kp.stdout)}")
        self.assertIn("encryption", kp.stderr.lower(), f"stderr lacks clear encryption message: {H.snippet(kp.stderr, 600)}")
        self.assertNotIn(admin_tok, kp.stderr)
        self.assertFalse((home / "daemon.json").exists(), "failed keyless open left daemon.json behind")

        snap_after = H.snapshot_disk_safety(home)
        self.assertEqual(snap_after["db_sha256"], snap_before["db_sha256"], "cache.db bytes changed during failed keyless open")
        self.assertEqual(snap_after["blobs"], snap_before["blobs"], "blob files changed during failed keyless open")
        self.assertEqual(snap_after["entry_count"], snap_before["entry_count"], "DB row count changed during keyless open")
        self.assertEqual(snap_after["quarantine_files"], snap_before["quarantine_files"], "quarantine files created during keyless open")

        d2 = self.start_daemon(home, config_path=cfg_path, token=admin_tok, label="enc2")
        c2 = d2.py_client()
        try:
            g1 = c2.get("enc-ns", "inline-key")
            self.assertEqual(g1.state, "fresh")
            self.assertEqual(g1.entry.value, inline_val)
            g2 = c2.get("enc-ns", "blob-key")
            self.assertEqual(g2.state, "fresh")
            self.assertEqual(g2.entry.value, blob_val)
            st2 = c2.stats()
            self.assertEqual(st2["disk"]["corruptions"], 0, f"corruptions > 0 after keyless refusal: {st2['disk']}")
            self.assertTrue(st2["disk"]["encryption_enabled"])
        finally:
            c2.close()

    # 7a. MCP auto-start uses daemon-mode.json saved config for encrypted home
    def test_11_mcp_saved_config_autostart(self):
        home = self.make_home("mcp-saved-cfg-home")
        admin_tok = H.hex_token(24)
        cfg = _enc_config(admin_tok, max_ttl_ms=100000)
        cfg_path = self.write_config("mcp-saved-cfg", cfg)

        inline_val = "mcp-inline-secret-üñíçødé".encode("utf-8")
        blob_val = ("MCP-BLOB-VALUE-ABCDEF0123456789-" * 6000).encode("utf-8")

        d = self.start_daemon(home, config_path=cfg_path, token=admin_tok, label="mscp0")
        c = d.py_client()
        try:
            c.set("enc-ns", "inline-key", inline_val, ttl_ms=60000, persistence="disk")
            c.set("enc-ns", "blob-key", blob_val, ttl_ms=60000, persistence="disk")
        finally:
            c.close()
        d.stop()
        self.assertIsNotNone(d.proc.poll())
        self.assertFalse((home / "daemon.json").exists())

        # Run MCP without --config, only AGENTCACHE_TOKEN env.
        m = self.start_mcp(["--home", str(home)], env=H.base_env({"AGENTCACHE_TOKEN": admin_tok}))
        disc = m.request("server/discover", {}, timeout=20.0)
        self.assertIn("result", disc, f"server/discover failed: {H.snippet(json.dumps(disc), 500)}")

        g_inline = m.call_tool("cache_get", {"namespace": "enc-ns", "key": "inline-key"}, timeout=15.0)
        self.assert_cache_entry_matches(g_inline, inline_val, "MCP inline-key after auto-start")
        self.assertEqual(g_inline.get("text"), inline_val.decode("utf-8"), "MCP inline-key text mismatch")

        g_blob = m.call_tool("cache_get", {"namespace": "enc-ns", "key": "blob-key"}, timeout=15.0)
        self.assert_cache_entry_matches(g_blob, blob_val, "MCP blob-key after auto-start")
        self.assertEqual(g_blob.get("text"), blob_val.decode("utf-8"), "MCP blob-key text mismatch")

        dj = H.read_daemon_json(home)
        self.assertIsNotNone(dj, "auto-started daemon.json missing")
        self.assertFalse(dj.get("token"), f"config auto-started daemon.json must not contain token: {list(dj.keys())}")
        mode = json.loads((home / "daemon-mode.json").read_text(encoding="utf-8"))
        self.assertTrue(mode.get("encryption_enabled"), f"daemon-mode.json encryption_enabled false: {mode}")
        self.assertTrue(mode.get("config_path"), f"daemon-mode.json missing config_path: {mode}")
        self.assertEqual(Path(mode["config_path"]).resolve(), cfg_path.resolve())

        st, body, _ = H.http_json("GET", dj["url"] + "/v1/stats", token=admin_tok, timeout=5.0)
        self.assertEqual(st, 200)
        self.assertTrue(body["disk"]["encryption_enabled"], "auto-started daemon is not running with encryption")
        self.assertEqual(body["disk"]["corruptions"], 0)

        rc = m.finish(timeout=10.0)
        self.assertEqual(rc, 0, f"MCP exited nonzero on stdin EOF: rc={rc} stderr={H.snippet(m.stderr_text(), 400)}")
        self.assert_json_valid_lines(m.raw_lines, "MCP saved config stdout")
        self.assertEqual(len(m.raw_lines), 3, f"expected exactly 3 JSON-RPC responses on stdout, got {len(m.raw_lines)}")

        H.stop_home_daemon(home, token=admin_tok, timeout=15.0)
        self.assertFalse((home / "daemon.json").exists(), "daemon.json still present after stopping auto-started daemon")

        d2 = self.start_daemon(home, config_path=cfg_path, token=admin_tok, label="mscp2")
        c2 = d2.py_client()
        try:
            self.assertEqual(c2.get("enc-ns", "inline-key").entry.value, inline_val)
            self.assertEqual(c2.get("enc-ns", "blob-key").entry.value, blob_val)
            self.assertEqual(c2.get("enc-ns", "inline-key").state, "fresh")
            self.assertEqual(c2.get("enc-ns", "blob-key").state, "fresh")
            self.assertEqual(c2.stats()["disk"]["corruptions"], 0)
        finally:
            c2.close()

    # 7b/7c. MCP missing config safety + explicit --config flag
    def test_12_mcp_missing_config_safety_and_config_flag(self):
        home = self.make_home("mcp-missing-base")
        admin_tok = H.hex_token(24)
        cfg = _enc_config(admin_tok, max_ttl_ms=100000)
        cfg_path = self.write_config("mcp-missing-cfg", cfg)

        inline_val = b"missing-cfg-inline-secret-value"
        blob_val = ("MISSING-CFG-BLOB-9876543210-" * 6000).encode("utf-8")

        d = self.start_daemon(home, config_path=cfg_path, token=admin_tok, label="mmb")
        c = d.py_client()
        try:
            c.set("enc-ns", "inline-key", inline_val, ttl_ms=60000, persistence="disk")
            c.set("enc-ns", "blob-key", blob_val, ttl_ms=60000, persistence="disk")
        finally:
            c.close()
        d.stop()
        self.assertIsNotNone(d.proc.poll())
        self.assertFalse((home / "daemon.json").exists())

        # Part 1: fresh copy with daemon-mode.json config_path pointing to a missing file.
        copy1 = self.root / "copy-missing-cfg"
        shutil.copytree(home, copy1)
        self.register_home_dir(copy1, token=admin_tok)
        mode_path1 = copy1 / "daemon-mode.json"
        mode1 = json.loads(mode_path1.read_text(encoding="utf-8"))
        mode1["config_path"] = str(self.root / "no-such-dir" / "missing-config.json")
        mode1["encryption_enabled"] = True
        mode_path1.write_text(json.dumps(mode1), encoding="utf-8")

        snap1_before = H.snapshot_disk_safety(copy1)
        t0 = time.monotonic()
        cp1 = self.run_cli(
            ["mcp", "--home", str(copy1)],
            env=H.base_env({"AGENTCACHE_TOKEN": admin_tok}),
            timeout=15.0,
            input_text="",
        )
        elapsed1 = time.monotonic() - t0
        self.assertNotEqual(cp1.returncode, 0, f"MCP with missing recorded config unexpectedly succeeded")
        self.assertLess(elapsed1, 5.0, f"MCP missing-config refusal should be immediate, took {elapsed1:.2f}s")
        self.assertTrue(cp1.stderr.strip(), "MCP missing-config failure produced empty stderr")
        low_err1 = cp1.stderr.lower()
        self.assertIn("config", low_err1, f"stderr should mention config: {H.snippet(cp1.stderr)}")
        self.assertIn("exist", low_err1, f"stderr should explain config does not exist: {H.snippet(cp1.stderr)}")
        self.assertNotIn(admin_tok, cp1.stderr)
        self.assertEqual(cp1.stdout.strip(), "", f"MCP wrote to stdout on startup failure: {H.snippet(cp1.stdout)}")

        snap1_after = H.snapshot_disk_safety(copy1)
        self.assertEqual(snap1_after, snap1_before, "cache DB/blobs/quarantine changed during failed MCP start")
        self.assertFalse((copy1 / "daemon.json").exists(), "missing-config failure spawned a daemon")

        d1 = self.start_daemon(copy1, config_path=cfg_path, token=admin_tok, label="mmb-copy1")
        c1 = d1.py_client()
        try:
            g1 = c1.get("enc-ns", "inline-key")
            self.assertEqual(g1.state, "fresh")
            self.assertEqual(g1.entry.value, inline_val)
            g2 = c1.get("enc-ns", "blob-key")
            self.assertEqual(g2.state, "fresh")
            self.assertEqual(g2.entry.value, blob_val)
            self.assertEqual(c1.stats()["disk"]["corruptions"], 0)
        finally:
            c1.close()
        d1.stop()

        # Part 2: encryption_enabled=true, config_path=null, no config.json -> immediate refusal.
        copy2 = self.root / "copy-null-cfg"
        shutil.copytree(home, copy2)
        self.register_home_dir(copy2, token=admin_tok)
        (copy2 / "daemon-mode.json").write_text(
            json.dumps({"version": 1, "config_path": None, "encryption_enabled": True}), encoding="utf-8"
        )
        snap2_before = H.snapshot_disk_safety(copy2)
        t0 = time.monotonic()
        cp2 = self.run_cli(
            ["mcp", "--home", str(copy2)],
            env=H.base_env({"AGENTCACHE_TOKEN": admin_tok}),
            timeout=15.0,
            input_text="",
        )
        elapsed2 = time.monotonic() - t0
        self.assertNotEqual(cp2.returncode, 0)
        self.assertLess(elapsed2, 5.0, f"encryption guard refusal took {elapsed2:.2f}s")
        self.assertTrue("encryption" in cp2.stderr.lower() or "config" in cp2.stderr.lower(), f"unclear stderr: {H.snippet(cp2.stderr)}")
        snap2_after = H.snapshot_disk_safety(copy2)
        self.assertEqual(snap2_after, snap2_before, "cache data modified during encryption-guard refusal")

        # Part 3: daemon-mode.json absent; mcp --home <home> --config <cfg> passes config.
        copy3 = self.root / "copy-explicit-flag"
        shutil.copytree(home, copy3)
        self.register_home_dir(copy3, token=admin_tok)
        (copy3 / "daemon-mode.json").unlink()
        self.assertFalse((copy3 / "daemon-mode.json").exists())
        self.assertFalse((copy3 / "config.json").exists())

        m3 = self.start_mcp(
            ["--home", str(copy3), "--config", str(cfg_path)],
            env=H.base_env({"AGENTCACHE_TOKEN": admin_tok}),
        )
        g3a = m3.call_tool("cache_get", {"namespace": "enc-ns", "key": "inline-key"}, timeout=20.0)
        self.assert_cache_entry_matches(g3a, inline_val, "MCP --config inline-key")
        g3b = m3.call_tool("cache_get", {"namespace": "enc-ns", "key": "blob-key"}, timeout=20.0)
        self.assert_cache_entry_matches(g3b, blob_val, "MCP --config blob-key")

        dj3 = H.read_daemon_json(copy3)
        self.assertIsNotNone(dj3)
        self.assertFalse(dj3.get("token"), "mcp --config auto-started daemon.json must omit token")
        mode3 = json.loads((copy3 / "daemon-mode.json").read_text(encoding="utf-8"))
        self.assertTrue(mode3.get("encryption_enabled"))
        self.assertEqual(Path(mode3["config_path"]).resolve(), cfg_path.resolve())

        rc3 = m3.finish(timeout=10.0)
        self.assertEqual(rc3, 0, f"MCP --config exited nonzero: {rc3} stderr={H.snippet(m3.stderr_text(), 400)}")
        H.stop_home_daemon(copy3, token=admin_tok, timeout=15.0)

    # 8. Concurrent MCP auto-start race (4 concurrent processes)
    def test_13_concurrent_mcp_autostart_race(self):
        home = self.make_home("mcp-race-home")
        self.assertFalse((home / "daemon.json").exists())

        mcps = []
        for i in range(4):
            m = self.start_mcp(["--home", str(home)], env=H.base_env())
            mcps.append(m)

        barrier_start = threading.Barrier(4)
        barrier_written = threading.Barrier(4)
        outcomes: list[dict | None] = [None] * 4
        failures: list[str | None] = [None] * 4

        def worker(i: int) -> None:
            m = mcps[i]
            try:
                barrier_start.wait(timeout=10.0)
                disc = m.request("server/discover", {}, timeout=25.0)
                if "error" in disc or not isinstance(disc.get("result"), dict):
                    raise AssertionError(f"[mcp {i}] server/discover failed: {H.snippet(json.dumps(disc), 500)}")
                val = f"race-value-{i}-{secrets.token_hex(8)}"
                s = m.call_tool(
                    "cache_set",
                    {
                        "namespace": "race-ns",
                        "key": f"race-key-{i}",
                        "value": val,
                        "ttl_ms": 60000,
                    },
                    timeout=20.0,
                )
                if s.get("stored") is not True:
                    raise AssertionError(f"[mcp {i}] cache_set stored != True: {H.snippet(json.dumps(s), 400)}")
                g = m.call_tool(
                    "cache_get",
                    {"namespace": "race-ns", "key": f"race-key-{i}"},
                    timeout=20.0,
                )
                self_val = g.get("text")
                if g.get("state") != "fresh" or self_val != val:
                    raise AssertionError(f"[mcp {i}] own cache_get mismatch: {H.snippet(json.dumps(g), 400)}")
                barrier_written.wait(timeout=15.0)
                other = (i + 1) % 4
                # Verify cross-visibility via stats/daemon URL identity + cross read once writer is known.
                outcomes[i] = {"val": val, "own_ok": True, "other": other}
            except Exception as exc:
                failures[i] = f"{type(exc).__name__}: {H.snippet(str(exc), 800)}"

        threads = [threading.Thread(target=worker, args=(i,), daemon=True) for i in range(4)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=45.0)
        alive = [i for i, t in enumerate(threads) if t.is_alive()]

        # Cross-read values across processes using HTTP API against the single daemon to avoid ordering races.
        dj = H.read_daemon_json(home)
        extra_diag = ""
        if dj is None or dj.get("token") is None:
            extra_diag = f"daemon.json={dj}; auto log={self._auto_log_tail(home)}"
        else:
            api_url = dj["url"].rstrip("/")
            api_tok = dj["token"]
            for i in range(4):
                if outcomes[i] is None:
                    continue
                st, body, raw = H.http_json(
                    "POST",
                    api_url + "/v1/get",
                    json_body={"namespace": "race-ns", "key": f"race-key-{i}", "allow_stale": False},
                    token=api_tok,
                    timeout=5.0,
                )
                got_val = None
                if isinstance(body, dict) and isinstance(body.get("entry"), dict):
                    try:
                        got_val = H.b64d(body["entry"]["value"]).decode("utf-8")
                    except Exception:
                        got_val = None
                if st != 200 or got_val != outcomes[i]["val"]:
                    failures[i] = (failures[i] or "") + f" cross-check via daemon API failed for key {i}: HTTP {st}, got={got_val!r}"

        self.assertEqual(
            alive,
            [],
            f"worker threads hung: {alive}; failures={failures}; stderrs={[H.snippet(m.stderr_text(), 300) for m in mcps]} auto_log={self._auto_log_tail(home)}",
        )
        self.assertEqual(
            failures,
            [None, None, None, None],
            f"MCP concurrent auto-start race failures={failures}; stderrs={[H.snippet(m.stderr_text(), 300) for m in mcps]} auto_log={self._auto_log_tail(home)} {extra_diag}",
        )

        self.assertIsNotNone(dj)
        daemon_pid = dj["pid"]
        self.assertTrue(H.pid_alive(daemon_pid), f"shared daemon pid {daemon_pid} is not alive")
        self.assertNotIn(daemon_pid, [m.pid for m in mcps])
        self.assert_health_ok(dj["url"], "shared race daemon")

        # Also cross-read via MCP tools (all keys now committed) to confirm all 4 MCP clients share the daemon.
        for i in range(4):
            other = (i + 1) % 4
            g_other = mcps[i].call_tool(
                "cache_get",
                {"namespace": "race-ns", "key": f"race-key-{other}"},
                timeout=10.0,
            )
            self.assertEqual(g_other.get("text"), outcomes[other]["val"], f"MCP {i} could not read MCP {other}'s key from shared daemon")

        # Close all stdio pipes cleanly with no hangs.
        for m in mcps:
            m.close_stdin()
        for i, m in enumerate(mcps):
            rc = m.proc.wait(timeout=10.0)
            self.assertEqual(rc, 0, f"MCP {i} did not exit 0 on stdin EOF: rc={rc} stderr={H.snippet(m.stderr_text(), 400)}")
            m._t_out.join(timeout=2.0)
            m._t_err.join(timeout=2.0)
            for stream in (m.proc.stdout, m.proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass
            H.untrack_proc(m.proc)
            parsed = self.assert_json_valid_lines(m.raw_lines, f"MCP {i} stdout")
            # Each MCP handled 4 requests: discover (id 1), set (2), own get (3), cross get (4).
            self.assertEqual(
                sorted(p.get("id") for p in parsed),
                [1, 2, 3, 4],
                f"MCP {i} expected 4 JSON-RPC responses with ids 1..4, got {len(parsed)} lines",
            )

        cp_stop = self.run_cli(["stop", "--home", str(home)], timeout=15.0)
        self.assertEqual(cp_stop.returncode, 0, f"stop after race failed: {H.snippet(cp_stop.stdout)} {H.snippet(cp_stop.stderr)}")
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and H.pid_alive(daemon_pid):
            time.sleep(0.05)
        self.assertFalse(H.pid_alive(daemon_pid), f"daemon pid {daemon_pid} still running after stop")
        self.assertFalse((home / "daemon.json").exists())

    def _auto_log_tail(self, home: Path) -> str:
        p = Path(home) / "daemon-auto.log"
        try:
            data = p.read_bytes()
            return H.snippet(data[-2000:], 1500)
        except Exception:
            return "<no daemon-auto.log>"

    # 9a. MCP AGENTCACHE_URL / AGENTCACHE_TOKEN isolation with --home
    def test_14_mcp_env_url_isolation(self):
        home_b = self.make_home("other-daemon-b")
        d_b = self.start_daemon(home_b, label="otherB")
        tok_b = d_b.token
        cb = d_b.py_client()
        try:
            cb.set("b-ns", "b-marker", "belongs-to-B", ttl_ms=60000)
        finally:
            cb.close()

        # Part 1: ambient AGENTCACHE_URL=http://127.0.0.1:1 (no token override) must be ignored when --home is set.
        home_f1 = self.make_home("fresh-home-url-only")
        m1 = self.start_mcp(["--home", str(home_f1)], env=H.base_env({"AGENTCACHE_URL": "http://127.0.0.1:1"}))
        disc1 = m1.request("server/discover", {}, timeout=20.0)
        self.assertIn("result", disc1, f"MCP discover failed with dead ambient AGENTCACHE_URL + --home: {H.snippet(json.dumps(disc1), 400)}")
        m1.call_tool("cache_set", {"namespace": "iso", "key": "k1", "value": "hello-fresh-home", "ttl_ms": 60000})
        g1 = m1.call_tool("cache_get", {"namespace": "iso", "key": "k1"})
        self.assertEqual(g1.get("text"), "hello-fresh-home")
        dj1 = H.read_daemon_json(home_f1)
        self.assertIsNotNone(dj1, "MCP did not auto-start daemon on <fresh-home>")
        self.assertNotEqual(str(dj1["url"]).rstrip("/"), "http://127.0.0.1:1")
        self.assertEqual(self.mcp_pid_matches_home(m1.pid, dj1["pid"]), False)
        self.assertEqual(m1.finish(timeout=10.0), 0, f"MCP 1 failed on stdin EOF: {H.snippet(m1.stderr_text(), 300)}")
        H.stop_home_daemon(home_f1, timeout=15.0)

        # Part 2: ambient AGENTCACHE_URL=http://127.0.0.1:1 AND AGENTCACHE_TOKEN=another daemon's token.
        home_f2 = self.make_home("fresh-home-with-other-token")
        m2 = self.start_mcp(
            ["--home", str(home_f2)],
            env=H.base_env({"AGENTCACHE_URL": "http://127.0.0.1:1", "AGENTCACHE_TOKEN": tok_b}),
        )
        t0 = time.monotonic()
        part2_error = None
        try:
            disc2 = m2.request("server/discover", {}, timeout=18.0)
            if "error" in disc2:
                raise AssertionError(f"server/discover returned JSON-RPC error: {H.snippet(json.dumps(disc2), 400)}")
            m2.call_tool(
                "cache_set",
                {"namespace": "iso", "key": "k2", "value": "value-on-fresh-f2", "ttl_ms": 60000},
                timeout=15.0,
            )
            g2 = m2.call_tool("cache_get", {"namespace": "iso", "key": "k2"}, timeout=15.0)
            if g2.get("text") != "value-on-fresh-f2":
                raise AssertionError(f"cache_get roundtrip mismatch on fresh home: {H.snippet(json.dumps(g2), 400)}")
        except Exception as exc:
            part2_error = exc

        elapsed2 = time.monotonic() - t0
        if part2_error is not None:
            try:
                m2.proc.wait(timeout=6.0)
            except Exception:
                pass
            stderr = m2.stderr_text()
            dj2 = H.read_daemon_json(home_f2)
            orphan_running = False
            if dj2 and dj2.get("url"):
                orphan_running = H.fetch_health(dj2["url"], timeout=1.0)[0] == 200
            token_in_stderr = tok_b in stderr
            own_token_status = None
            if dj2 and dj2.get("token"):
                own_token_status, _, _ = H.http_json(
                    "POST",
                    str(dj2["url"]).rstrip("/") + "/v1/get",
                    json_body={"namespace": "iso", "key": "probe", "allow_stale": False},
                    token=dj2["token"],
                    timeout=3.0,
                )
            self.fail(
                "MCP --home <fresh-home> with ambient AGENTCACHE_URL=http://127.0.0.1:1 and "
                "AGENTCACHE_TOKEN=<another daemon's token> failed to connect/operate on <fresh-home>.\n"
                f"  error: {type(part2_error).__name__}: {H.snippet(str(part2_error), 600)}\n"
                f"  elapsed_s: {elapsed2:.2f}\n"
                f"  mcp_rc: {m2.proc.poll()}\n"
                f"  stderr: {H.snippet(stderr, 1200)}\n"
                f"  daemon_json_left: {dj2 is not None}\n"
                f"  spawned_daemon_still_healthy_after_mcp_exit: {orphan_running}\n"
                f"  spawned_daemon_http_status_with_own_daemon_json_token: {own_token_status}\n"
                f"  token_in_stderr: {token_in_stderr}\n"
                "  note: spec §7 line 323 designates AGENTCACHE_TOKEN as a token override, which conflicts "
                "with pairing it to ambient AGENTCACHE_URL here; lead to triage."
            )

        dj2 = H.read_daemon_json(home_f2)
        self.assertIsNotNone(dj2)
        self.assertNotEqual(str(dj2["url"]).rstrip("/"), "http://127.0.0.1:1")
        self.assertNotEqual(str(dj2["url"]).rstrip("/"), d_b.url.rstrip("/"))
        # Verify key k2 landed on home F2's daemon and NOT on daemon B.
        if dj2.get("token"):
            c_f2 = CacheClient(base_url=dj2["url"], token=dj2["token"], timeout=5.0)
            try:
                gf2 = c_f2.get("iso", "k2")
                self.assertEqual(gf2.state, "fresh")
                self.assertEqual(gf2.entry.text, "value-on-fresh-f2")
            finally:
                c_f2.close()
        else:
            # Config-less auto-started daemon is generated-token mode; token expected in daemon.json.
            self.fail("auto-started daemon.json for generated-token home unexpectedly lacks token")
        cb2 = d_b.py_client()
        try:
            self.assertEqual(cb2.get("b-ns", "b-marker").entry.text, "belongs-to-B")
            self.assertEqual(cb2.get("iso", "k2").state, "miss", "key intended for fresh home was written to daemon B")
        finally:
            cb2.close()
        self.assertEqual(m2.finish(timeout=10.0), 0)

    @staticmethod
    def mcp_pid_matches_home(mcp_pid: int, daemon_pid: int) -> bool:
        return int(mcp_pid) == int(daemon_pid)

    # 9b. MCP value_encoding inference + text field
    def test_15_mcp_value_encoding_and_text(self):
        home = self.make_home("mcp-encoding-home")
        d = self.start_daemon(home, label="enc-mcp-d")
        m = self.start_mcp(["--home", str(home)], env=H.base_env())
        m.request("server/discover", {}, timeout=15.0)

        # String values with omitted value_encoding.
        for key, text in (("k-test", "test"), ("k-hello", "hello")):
            s = m.call_tool("cache_set", {"namespace": "enc-ns", "key": key, "value": text, "ttl_ms": 60000})
            self.assertTrue(s.get("stored"), f"cache_set failed for {key}: {s}")
            g = m.call_tool("cache_get", {"namespace": "enc-ns", "key": key})
            self.assert_cache_entry_matches(g, text.encode("utf-8"), f"omitted value_encoding {text!r}")
            self.assertEqual(g.get("text"), text, f"cache_get structuredContent.text mismatch for {key}: {g}")
            self.assertEqual(g["entry"].get("content_type"), "text/plain; charset=utf-8", f"unexpected content_type for utf8 inference: {g['entry'].get('content_type')}")

        # Non-string JSON value with omitted value_encoding.
        s_json = m.call_tool("cache_set", {"namespace": "enc-ns", "key": "k-json", "value": {"a": 1}, "ttl_ms": 60000})
        self.assertTrue(s_json.get("stored"))
        g_json = m.call_tool("cache_get", {"namespace": "enc-ns", "key": "k-json"})
        self.assertEqual(g_json.get("state"), "fresh")
        raw_json_bytes = H.b64d(g_json["entry"]["value"])
        self.assertEqual(json.loads(raw_json_bytes.decode("utf-8")), {"a": 1}, "non-string value did not roundtrip JSON")
        self.assertEqual(g_json.get("text"), '{"a":1}', f"text for JSON value mismatch: {g_json.get('text')!r}")
        self.assertEqual(g_json["entry"].get("content_type"), "application/json")

        # Explicit base64 encoding.
        b64_val = b"explicit base64 payload"
        m.call_tool(
            "cache_set",
            {
                "namespace": "enc-ns",
                "key": "k-b64",
                "value": H.b64e(b64_val),
                "value_encoding": "base64",
                "ttl_ms": 60000,
            },
        )
        g_b64 = m.call_tool("cache_get", {"namespace": "enc-ns", "key": "k-b64"})
        self.assert_cache_entry_matches(g_b64, b64_val, "explicit base64")
        self.assertEqual(g_b64.get("text"), b64_val.decode("utf-8"))

        # Non-UTF-8 binary value omits top-level "text" but keeps base64 entry.value.
        bin_val = b"\xff\xfe\x00\x80\x01"
        m.call_tool(
            "cache_set",
            {
                "namespace": "enc-ns",
                "key": "k-bin",
                "value": H.b64e(bin_val),
                "value_encoding": "base64",
                "ttl_ms": 60000,
            },
        )
        g_bin = m.call_tool("cache_get", {"namespace": "enc-ns", "key": "k-bin"})
        self.assert_cache_entry_matches(g_bin, bin_val, "non-utf8 binary")
        self.assertNotIn("text", g_bin, "non-UTF-8 binary cache_get must omit top-level text")

        # Structured content matches content[0].text JSON and entry stays unchanged shape.
        raw_msg = m.request("tools/call", {"name": "cache_get", "arguments": {"namespace": "enc-ns", "key": "k-hello"}}, timeout=10.0)
        res = raw_msg["result"]
        self.assertEqual(json.loads(res["content"][0]["text"]), res["structuredContent"])
        self.assertIn("value", res["structuredContent"]["entry"])
        self.assertEqual(H.b64d(res["structuredContent"]["entry"]["value"]), b"hello")

        self.assertEqual(m.finish(timeout=10.0), 0, f"MCP encoding session failed clean exit: {H.snippet(m.stderr_text(), 400)}")
        self.assert_json_valid_lines(m.raw_lines, "encoding MCP stdout")

    # 10a. Python lease slow-loader late commit
    def test_16_py_slow_loader_late_commit(self):
        home = self.make_home("slow-py-home")
        d = self.start_daemon(home, label="slowpy")
        client = d.py_client()
        self.addCleanup(client.close)
        calls: list[float] = []

        def loader():
            calls.append(time.monotonic())
            time.sleep(0.35)
            return "py-late-commit-value"

        r = client.get_or_load("slow-ns", "slow-py-key", loader, ttl_ms=60000, lease_ms=150, wait_timeout_ms=10000)
        self.assertEqual(len(calls), 1, f"loader must run EXACTLY once on slow late commit, ran {len(calls)} times")
        self.assertTrue(r.loaded, f"expected loaded=True on loader commit, got loaded={r.loaded}")
        self.assertEqual(r.state, "fresh")
        self.assertEqual(r.entry.value, b"py-late-commit-value")
        g = client.get("slow-ns", "slow-py-key")
        self.assertEqual(g.state, "fresh")
        self.assertEqual(g.entry.value, b"py-late-commit-value")
        self.assertFalse(g.loaded)

    # 10b. TS lease slow-loader late commit
    def test_17_ts_slow_loader_late_commit(self):
        home = self.make_home("slow-ts-home")
        d = self.start_daemon(home, label="slowts")
        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const c = new CacheClient({{ baseUrl: {json.dumps(d.url)}, token: {json.dumps(d.token)} }});
let loaderCalls = 0;
const out = {{}};
try {{
  const t0 = Date.now();
  const r = await c.getOrLoad("slow-ns", "slow-ts-key", async () => {{
    loaderCalls++;
    await new Promise((res) => setTimeout(res, 350));
    return "ts-late-commit-value";
  }}, {{ ttlMs: 60000, leaseMs: 150, waitTimeoutMs: 10000 }});
  out.elapsedMs = Date.now() - t0;
  out.loaderCalls = loaderCalls;
  out.loaded = r.loaded;
  out.state = r.state;
  out.text = r.entry?.text();
  const g = await c.get("slow-ns", "slow-ts-key");
  out.getState = g.state;
  out.getText = g.state !== "miss" ? g.entry.text() : null;
}} catch (err) {{
  out.caught = {{ code: err?.code, status: err?.status, message: String(err?.message ?? err), loaderCalls }};
}}
c.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=30.0)
        self.assertEqual(cp.returncode, 0, f"node slow loader crashed: {H.snippet(cp.stderr, 600)}")
        out = H.parse_last_json(cp.stdout)
        self.assertNotIn("caught", out, f"TS slow-loader getOrLoad threw: {out.get('caught')}")
        self.assertEqual(out.get("loaderCalls"), 1, f"TS loader must run exactly once, ran {out.get('loaderCalls')}")
        self.assertTrue(out.get("loaded"), f"expected loaded=true, got {out}")
        self.assertEqual(out.get("state"), "fresh")
        self.assertEqual(out.get("text"), "ts-late-commit-value")
        self.assertEqual(out.get("getState"), "fresh")
        self.assertEqual(out.get("getText"), "ts-late-commit-value")

    # 10c. TS lease_invalid retry storm guard against always-409 mock
    def test_18_ts_lease_invalid_storm_guard(self):
        counter = {"lease": 0}

        def responder(method: str, path: str, headers: dict, body: bytes):
            if path.startswith("/v1/lease/acquire"):
                counter["lease"] += 1
                return (
                    200,
                    None,
                    {
                        "status": "acquired",
                        "lease_id": f"storm-lease-{counter['lease']}",
                        "expires_at_ms": H.now_ms() + 60000,
                    },
                )
            if path.startswith("/v1/set"):
                return 409, None, {"error": {"code": "lease_invalid", "message": "invalid"}}
            if path.startswith("/v1/lease/release"):
                return 200, None, {"released": True}
            if path.startswith("/v1/get"):
                return 200, None, {"state": "miss"}
            if path == "/health":
                return 200, None, {"status": "ok"}
            return 200, None, {"state": "miss"}

        mock = self.make_mock(responder=responder)
        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const c = new CacheClient({{ baseUrl: {json.dumps(mock.url)}, token: {json.dumps(H.hex_token(12))}, timeoutMs: 5000 }});
let loaderCalls = 0;
const t0 = Date.now();
let out;
try {{
  await c.getOrLoad("ns", "storm-key", () => {{
    loaderCalls++;
    return "val-" + loaderCalls;
  }}, {{ ttlMs: 10000, waitTimeoutMs: 400 }});
  out = {{ threw: false, loaderCalls, elapsedMs: Date.now() - t0 }};
}} catch (err) {{
  out = {{
    threw: true,
    isAse: err instanceof AgentCacheError,
    code: err?.code ?? null,
    status: err?.status ?? null,
    loaderCalls,
    elapsedMs: Date.now() - t0,
  }};
}}
c.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=15.0)
        self.assertEqual(cp.returncode, 0, f"node storm guard script crashed: {H.snippet(cp.stderr, 600)}")
        out = H.parse_last_json(cp.stdout)
        self.assertTrue(out.get("threw"), f"expected getOrLoad to fail on always-409 mock, got success: {out}")
        self.assertTrue(out.get("isAse"), f"expected AgentCacheError instance, got {out}")
        self.assertLessEqual(out["loaderCalls"], 8, f"loader ran too many times in retry storm: {out['loaderCalls']} (limit 8)")
        self.assertGreaterEqual(out["loaderCalls"], 1, "loader should have run at least once on acquired lease")
        self.assertLess(out["elapsedMs"], 2000, f"retry storm took too long: {out['elapsedMs']} ms (limit 2000 ms)")

    # 11a. Python wait_timeout_ms budget bounds acquire HTTP call
    def test_19_py_wait_timeout_budget(self):
        def responder(method: str, path: str, headers: dict, body: bytes):
            if path.startswith("/v1/lease/acquire"):
                time.sleep(1.2)
                return 200, None, {"status": "acquired", "lease_id": "late-lease-py", "expires_at_ms": H.now_ms() + 60000}
            if path.startswith("/v1/get"):
                return 200, None, {"state": "miss"}
            if path.startswith("/v1/lease/release"):
                return 200, None, {"released": True}
            return 200, None, {"stored": True, "persisted": True, "entry": {"version": "0" * 32}}

        mock = self.make_mock(responder=responder)
        client = CacheClient(base_url=mock.url, token=H.hex_token(12), timeout=10.0)
        self.addCleanup(client.close)
        loader_calls = 0

        def loader():
            nonlocal loader_calls
            loader_calls += 1
            return "should-not-run"

        t0 = time.monotonic()
        err = None
        try:
            client.get_or_load("ns", "budget-py", loader, ttl_ms=10000, wait_timeout_ms=200)
        except AgentCacheError as exc:
            err = exc
        elapsed = time.monotonic() - t0
        self.assertIsNotNone(err, "get_or_load with delayed acquire must fail after wait_timeout_ms")
        self.assertLess(elapsed, 0.9, f"wait_timeout_ms=200 not honored promptly: took {elapsed:.3f}s (acquire delay is 1.2s)")
        self.assertEqual(loader_calls, 0, f"loader must never run after budget deadline, ran {loader_calls} times")
        self.assertEqual(err.status, 0, f"non-HTTP budget error must have status=0, got {err.status} (code={err.code})")
        set_reqs = [r for r in mock.snapshot_requests() if r["path"].startswith("/v1/set")]
        self.assertEqual(len(set_reqs), 0, "mock received /v1/set after budget timeout")

    # 11b. TypeScript waitTimeoutMs budget bounds acquire HTTP call
    def test_20_ts_wait_timeout_budget(self):
        def responder(method: str, path: str, headers: dict, body: bytes):
            if path.startswith("/v1/lease/acquire"):
                time.sleep(1.2)
                return 200, None, {"status": "acquired", "lease_id": "late-lease-ts", "expires_at_ms": H.now_ms() + 60000}
            if path.startswith("/v1/get"):
                return 200, None, {"state": "miss"}
            if path.startswith("/v1/lease/release"):
                return 200, None, {"released": True}
            return 200, None, {"stored": True, "persisted": True, "entry": {"version": "0" * 32}}

        mock = self.make_mock(responder=responder)
        script = f"""
import {{ CacheClient, AgentCacheError }} from {json.dumps(H.TS_MODULE_URL)};
const c = new CacheClient({{ baseUrl: {json.dumps(mock.url)}, token: {json.dumps(H.hex_token(12))}, timeoutMs: 10000 }});
let loaderCalls = 0;
const t0 = Date.now();
let out;
try {{
  await c.getOrLoad("ns", "budget-ts", () => {{ loaderCalls++; return "nope"; }}, {{ ttlMs: 10000, waitTimeoutMs: 200 }});
  out = {{ threw: false, loaderCalls, elapsedMs: Date.now() - t0 }};
}} catch (err) {{
  out = {{
    threw: true,
    isAse: err instanceof AgentCacheError,
    code: err?.code ?? null,
    status: err?.status ?? null,
    loaderCalls,
    elapsedMs: Date.now() - t0,
  }};
}}
c.close();
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=15.0)
        self.assertEqual(cp.returncode, 0, f"node budget script crashed: {H.snippet(cp.stderr, 600)}")
        out = H.parse_last_json(cp.stdout)
        self.assertTrue(out.get("threw") and out.get("isAse"), f"expected AgentCacheError on budget timeout, got {out}")
        self.assertLess(out["elapsedMs"], 900, f"waitTimeoutMs=200 not honored promptly: {out['elapsedMs']} ms (acquire delay 1200 ms)")
        self.assertEqual(out["loaderCalls"], 0, f"TS loader must not run after budget deadline: ran {out['loaderCalls']}")
        self.assertEqual(out.get("status"), 0, f"expected status=0 on budget timeout, got {out.get('status')}")
        set_reqs = [r for r in mock.snapshot_requests() if r["path"].startswith("/v1/set")]
        self.assertEqual(len(set_reqs), 0)

    # 12. Duplicate JSON keys over HTTP
    def test_21_duplicate_json_keys_http(self):
        home = self.make_home("dup-http-home")
        d = self.start_daemon(home, label="dupd")
        tok = d.token

        cases = [
            ("/v1/get", b'{"namespace":"dup-ns","schema":"ds","components":{"a":1,"a":2}}', "duplicate components.a"),
            ("/v1/get", b'{"namespace":"dup-ns","schema":"ds","components":{"outer":{"a":1,"a":2}}}', "nested duplicate key"),
            ("/v1/set", b'{"namespace":"dup-ns","namespace":"other-ns","key":"dup-k","value":"aGk=","ttl_ms":60000}', "duplicate top-level namespace"),
        ]
        for path, raw_body, label in cases:
            status, parsed, raw = H.http_json(
                "POST", d.url + path, raw_body=raw_body, token=tok, timeout=10.0
            )
            self.assertEqual(status, 400, f"{label}: expected HTTP 400, got HTTP {status} body={H.snippet(raw, 400)}")
            self.assertEqual(H.error_code_of(parsed), "invalid_input", f"{label}: expected invalid_input envelope, got {H.snippet(raw, 400)}")
            self.assertIsInstance(parsed.get("error", {}).get("message"), str)

        self.assert_health_ok(d.url, "after duplicate-key rejections")
        c = d.py_client()
        try:
            self.assertEqual(c.get("dup-ns", "dup-k").state, "miss", "duplicate-namespace /v1/set was partially applied")
            c.set("dup-ns", "healthy-key", "still-works", ttl_ms=60000)
            self.assertEqual(c.get("dup-ns", "healthy-key").entry.text, "still-works")
        finally:
            c.close()

    # 13. Pre-JCS cap and scope-before-JCS
    def test_22_scope_before_jcs_and_caps(self):
        home = self.make_home("scope-jcs-home")
        admin_tok = H.hex_token(24)
        user_tok = H.hex_token(24)
        cfg = {
            "port": 0,
            "principals": [
                {"name": "admin", "token": admin_tok, "namespaces": ["*"], "admin": True},
                {"name": "tenant-user", "token": user_tok, "namespaces": ["tenant:allowed/*"], "admin": False},
            ],
        }
        d = self.start_daemon(home, config=cfg, label="scoped")
        host = "127.0.0.1"
        port = int(urlsplit(d.url).port)

        # Warmup small request to stabilize RSS baseline.
        st_w, b_w, _ = H.http_json(
            "POST",
            d.url + "/v1/get",
            json_body={"namespace": "tenant:secret/warm", "key": "w"},
            token=user_tok,
            timeout=5.0,
        )
        self.assertEqual(st_w, 200)
        time.sleep(0.2)
        rss0 = H.process_working_set_bytes(d.pid)
        self.assertIsNotNone(rss0, "could not read daemon RSS baseline")

        big_val = "x" * (700 * 1024)
        bodies = [
            json.dumps(
                {"namespace": "tenant:secret/item", "schema": "bigschema", "components": {"payload": big_val}},
                separators=(",", ":"),
            ).encode("utf-8")
            for _ in range(8)
        ]
        for body in bodies:
            self.assertGreater(len(body), 650 * 1024)
            self.assertLess(len(body), 1024 * 1024)  # under 1 MiB key-only endpoint body limit

        barrier = threading.Barrier(8)
        results: list[tuple | None] = [None] * 8

        def send_big(i: int) -> None:
            t_start = time.monotonic()
            conn = None
            try:
                barrier.wait(timeout=5.0)
                conn = http.client.HTTPConnection(host, port, timeout=10.0)
                conn.request(
                    "POST",
                    "/v1/get",
                    body=bodies[i],
                    headers={
                        "Content-Type": "application/json",
                        "Authorization": f"Bearer {user_tok}",
                        "Connection": "close",
                    },
                )
                resp = conn.getresponse()
                raw = resp.read()
                results[i] = (resp.status, raw, time.monotonic() - t_start)
            except Exception as exc:
                results[i] = (-1, f"{type(exc).__name__}: {exc}".encode("utf-8"), time.monotonic() - t_start)
            finally:
                if conn is not None:
                    conn.close()

        threads = [threading.Thread(target=send_big, args=(i,), daemon=True) for i in range(8)]
        t_burst0 = time.monotonic()
        peak_rss = rss0
        for t in threads:
            t.start()
        while any(t.is_alive() for t in threads):
            cur = H.process_working_set_bytes(d.pid)
            if cur is not None:
                peak_rss = max(peak_rss, cur)
            time.sleep(0.02)
        for t in threads:
            t.join(timeout=2.0)
        burst_elapsed = time.monotonic() - t_burst0

        for i, r in enumerate(results):
            self.assertIsNotNone(r, f"request {i} produced no result")
            status, raw, dt = r
            self.assertEqual(status, 200, f"out-of-scope big get {i} expected 200 miss, got {status} body={H.snippet(raw, 300)}")
            parsed = json.loads(raw.decode("utf-8"))
            self.assertEqual(parsed.get("state"), "miss", f"out-of-scope big get {i} expected state=miss: {parsed}")
            self.assertFalse(parsed.get("entry"), f"out-of-scope big get {i} returned an entry")
            self.assertLess(dt, 3.0, f"out-of-scope big get {i} took {dt:.3f}s (too slow)")

        self.assertLess(burst_elapsed, 5.0, f"8 concurrent out-of-scope requests took {burst_elapsed:.2f}s")
        t_h0 = time.monotonic()
        self.assert_health_ok(d.url, "health after big out-of-scope burst")
        self.assertLess(time.monotonic() - t_h0, 1.5, "/health slow after big request burst")
        rss_end = H.process_working_set_bytes(d.pid) or peak_rss
        growth = max(peak_rss, rss_end) - rss0
        self.assertLess(growth, 200 * 1024 * 1024, f"daemon RSS grew by {growth / 1048576:.1f} MiB (>200 MiB) during burst")

        # In-scope JCS > 64 KiB (70,000 bytes -> passes 128 KiB compact pre-check, fails 64 KiB JCS).
        st_jcs, b_jcs, raw_jcs = H.http_json(
            "POST",
            d.url + "/v1/get",
            json_body={"namespace": "tenant:allowed/inscope", "schema": "ds", "components": "a" * 70000},
            token=user_tok,
            timeout=10.0,
        )
        self.assertEqual(st_jcs, 413, f"expected HTTP 413 for >64 KiB JCS in-scope, got {st_jcs} {H.snippet(raw_jcs, 300)}")
        self.assertEqual(H.error_code_of(b_jcs), "too_large", f"expected too_large code, got {b_jcs}")

        # In-scope compact JSON > 128 KiB pre-JCS streaming cap.
        st_pre, b_pre, raw_pre = H.http_json(
            "POST",
            d.url + "/v1/get",
            json_body={"namespace": "tenant:allowed/inscope", "schema": "ds", "components": {"pad": "b" * 140000}},
            token=user_tok,
            timeout=10.0,
        )
        self.assertEqual(st_pre, 413, f"expected HTTP 413 for >128 KiB compact components, got {st_pre} {H.snippet(raw_pre, 300)}")
        self.assertEqual(H.error_code_of(b_pre), "too_large")

        # Normal in-scope request still works.
        st_ok, b_ok, _ = H.http_json(
            "POST",
            d.url + "/v1/get",
            json_body={"namespace": "tenant:allowed/inscope", "key": "small"},
            token=user_tok,
            timeout=5.0,
        )
        self.assertEqual(st_ok, 200)
        self.assertEqual(b_ok.get("state"), "miss")

    # 14. Early 401 body drain (4 MiB wrong-token upload)
    def test_23_early_401_body_drain(self):
        home = self.make_home("drain-401-home")
        d = self.start_daemon(home, label="drain401")
        port = int(urlsplit(d.url).port)
        body = b"Z" * (4 * 1024 * 1024)

        for attempt in range(3):
            sock = socket.create_connection(("127.0.0.1", port), timeout=10.0)
            try:
                hdr = (
                    f"POST /v1/set HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{port}\r\n"
                    f"Authorization: Bearer wrong-token-{secrets.token_hex(12)}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\n"
                    f"Connection: close\r\n"
                    f"\r\n"
                ).encode("iso-8859-1")
                try:
                    sock.sendall(hdr)
                    for off in range(0, len(body), 65536):
                        sock.sendall(body[off : off + 65536])
                except OSError as exc:
                    self.fail(f"attempt {attempt}: failed to send full 4 MiB body before response (server closed socket early): {exc}")
                status, hdrs, rbody = H.read_http_response(sock, timeout=10.0)
                self.assertEqual(status, 401, f"attempt {attempt}: expected HTTP 401, got {status} body={H.snippet(rbody, 300)}")
                parsed = json.loads(rbody.decode("utf-8"))
                self.assertEqual(H.error_code_of(parsed), "unauthorized", f"attempt {attempt}: expected unauthorized envelope, got {parsed}")
            finally:
                H.close_socket(sock)

        self.assert_health_ok(d.url, "after 401 drain tests")

    # 15. Graceful shutdown with partial-body trickle + idempotent stop
    def test_24_partial_body_shutdown_and_stop_idempotent(self):
        home = self.make_home("trickle-home")
        d = self.start_daemon(home, label="trickle")
        port = int(urlsplit(d.url).port)
        self.assertIsNotNone(d.token)

        sock = socket.create_connection(("127.0.0.1", port), timeout=5.0)
        self.addCleanup(H.close_socket, sock)
        hdr = (
            f"POST /v1/set HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            f"Authorization: Bearer {d.token}\r\n"
            f"Content-Type: application/json\r\n"
            f"Content-Length: 500000\r\n"
            f"Connection: keep-alive\r\n"
            f"\r\n"
        ).encode("iso-8859-1")
        partial = b'{"namespace":"trickle","key":"p","value":"'
        sock.sendall(hdr + partial)
        time.sleep(0.3)  # ensure daemon handler is waiting on the incomplete body

        t0 = time.monotonic()
        cp = self.run_cli(["stop", "--home", str(home)], env=H.base_env(), timeout=10.0)
        stop_elapsed = time.monotonic() - t0
        self.assertEqual(cp.returncode, 0, f"trickle stop failed rc={cp.returncode}: {H.snippet(cp.stdout)} {H.snippet(cp.stderr)}")
        self.assertLess(stop_elapsed, 5.0, f"agentcache stop itself was not prompt: {stop_elapsed:.2f}s")

        try:
            rc = d.proc.wait(timeout=8.0)
        except subprocess.TimeoutExpired:
            self.fail(f"daemon did not exit within 8s of stop with open partial-body client (trickle wedged shutdown); stderr={d.stderr_tail()}")
        total_elapsed = time.monotonic() - t0
        self.assertLess(total_elapsed, 7.0, f"daemon took {total_elapsed:.2f}s to exit after stop with trickle body (>~7s)")
        self.assertEqual(rc, 0, f"daemon exited with nonzero code after graceful shutdown: rc={rc} stderr={d.stderr_tail()}")
        self.assertFalse((home / "daemon.json").exists(), "daemon.json not removed after graceful shutdown with trickle client")

        H.close_socket(sock)

        cp2 = self.run_cli(["stop", "--home", str(home)], env=H.base_env(), timeout=10.0)
        self.assertEqual(cp2.returncode, 0, f"second stop when daemon down must exit 0, got {cp2.returncode}: {H.snippet(cp2.stderr)}")
        self.assertIn("daemon not running", cp2.stdout.lower(), f"second stop should print 'daemon not running': {H.snippet(cp2.stdout)}")

    # 16. Expected-version and memory-only over HTTP
    def test_25_expected_version_and_memory_only(self):
        home1 = self.make_home("ev-home")
        d1 = self.start_daemon(home1, label="ev1")
        c1 = d1.py_client()
        try:
            s1 = c1.set("ev-ns", "ev-key", b"v1-disk-value", ttl_ms=60000, persistence="disk")
            self.assertTrue(s1.persisted, f"expected disk persistence for v1: {s1}")
            v1_ver = s1.entry.version
            s2 = c1.set("ev-ns", "ev-key", b"v2-mem-value", ttl_ms=60000, persistence="memory")
            self.assertFalse(s2.persisted, f"memory-only set must report persisted=false: {s2}")
            v2_ver = s2.entry.version
            self.assertNotEqual(v1_ver, v2_ver)

            del_v1 = c1.delete("ev-ns", "ev-key", expected_version=v1_ver)
            self.assertFalse(del_v1.deleted, "delete(expected_version=v1) must not delete current memory-only v2")
            g = c1.get("ev-ns", "ev-key")
            self.assertEqual(g.state, "fresh")
            self.assertEqual(g.entry.value, b"v2-mem-value")
            self.assertEqual(g.entry.version, v2_ver)

            del_v2 = c1.delete("ev-ns", "ev-key", expected_version=v2_ver)
            self.assertTrue(del_v2.deleted, "delete(expected_version=v2) should delete current v2")
            self.assertEqual(c1.get("ev-ns", "ev-key").state, "miss", "get after delete(expected_version=v2) should miss")

            # Resurrection check: old disk row deleted by memory-only set.
            c1.set("ev-ns", "res-key", b"old-disk-row-payload", ttl_ms=600000, persistence="disk")
            sm = c1.set("ev-ns", "res-key", b"new-memory-row-payload", ttl_ms=600000, persistence="memory")
            self.assertFalse(sm.persisted)
            self.assertEqual(c1.get("ev-ns", "res-key").entry.value, b"new-memory-row-payload")
        finally:
            c1.close()

        d1.stop()
        self.assertIsNotNone(d1.proc.poll())
        d1b = self.start_daemon(home1, label="ev1b")
        c1b = d1b.py_client()
        try:
            g_res = c1b.get("ev-ns", "res-key")
            self.assertEqual(g_res.state, "miss", f"old disk value resurrected after restart (L1 gone): {g_res.entry.text if g_res.entry else None}")
            self.assertEqual(c1b.get("ev-ns", "res-key", allow_stale=True).state, "miss", "old disk row still present on disk after memory-only overwrite")
        finally:
            c1b.close()

        # Oversized memory-only set with small max_memory_bytes: 422 policy_violation, keeps existing disk entry.
        home2 = self.make_home("mem-limit-home")
        admin_tok2 = H.hex_token(24)
        cfg2 = {
            "port": 0,
            "limits": {"max_memory_bytes": 1024},
            "principals": [{"name": "admin", "token": admin_tok2, "namespaces": ["*"], "admin": True}],
        }
        d2 = self.start_daemon(home2, config=cfg2, label="ml1")
        c2 = d2.py_client()
        try:
            sd = c2.set("mem-ns", "keep-disk", b"x" * 100, ttl_ms=60000, persistence="disk")
            self.assertTrue(sd.persisted)
            err = None
            try:
                c2.set("mem-ns", "keep-disk", b"y" * 2048, ttl_ms=60000, persistence="memory")
            except AgentCacheError as exc:
                err = exc
            self.assertIsNotNone(err, "oversized memory-only set must fail, not succeed")
            self.assertEqual(err.status, 422, f"expected HTTP 422, got {err.status} code={err.code}")
            self.assertEqual(err.code, "policy_violation", f"expected policy_violation, got {err.code}")
            self.assertEqual(c2.get("mem-ns", "keep-disk").entry.value, b"x" * 100, "L1 entry clobbered by failed memory-only set")
        finally:
            c2.close()

        d2.stop()
        self.assertIsNotNone(d2.proc.poll())
        d2b = self.start_daemon(home2, config_path=d2.config_path, token=admin_tok2, label="ml2")
        c2b = d2b.py_client()
        try:
            g_disk = c2b.get("mem-ns", "keep-disk")
            self.assertEqual(g_disk.state, "fresh", "existing disk entry was erased by failed memory-only set")
            self.assertEqual(g_disk.entry.value, b"x" * 100)
        finally:
            c2b.close()

    # 17. CLI --url, doctor lock accuracy, and control-char token config validation
    def test_26_cli_url_doctor_and_token_validation(self):
        home_a = self.make_home("cli-url-home-a")
        home_b = self.make_home("cli-url-home-b")
        d_a = self.start_daemon(home_a, label="cliA")
        d_b = self.start_daemon(home_b, label="cliB")
        ca = d_a.py_client()
        try:
            ca.set("ns", "cli-key", b"cli-value-123", ttl_ms=60000)
        finally:
            ca.close()

        # get --url <url> --token <token> without --home token match.
        cp1 = self.run_cli(
            ["get", "--url", d_a.url, "--token", d_a.token, "ns", "cli-key", "--json"],
            env=H.base_env(),
            timeout=15.0,
        )
        self.assertEqual(cp1.returncode, 0, f"CLI get --url --token failed: stderr={H.snippet(cp1.stderr, 500)}")
        body1 = json.loads(cp1.stdout)
        self.assertEqual(H.b64d(body1["entry"]["value"]), b"cli-value-123")

        # Even with --home pointing to another daemon's home, explicit --url/--token win.
        cp2 = self.run_cli(
            ["get", "ns", "cli-key", "--url", d_a.url, "--token", d_a.token, "--home", str(home_b), "--json"],
            env=H.base_env(),
            timeout=15.0,
        )
        self.assertEqual(cp2.returncode, 0, f"CLI get with --home B and --url A failed: {H.snippet(cp2.stderr, 500)}")
        self.assertEqual(H.b64d(json.loads(cp2.stdout)["entry"]["value"]), b"cli-value-123")

        # doctor while daemon running -> lock held, exit 0.
        doc_run = self.run_cli(["doctor", "--home", str(home_a)], timeout=15.0)
        self.assertEqual(doc_run.returncode, 0, f"doctor (running) expected exit 0: {H.snippet(doc_run.stdout, 800)}")
        self.assertIn("lock: held", doc_run.stdout, f"doctor running should report lock: held: {H.snippet(doc_run.stdout)}")
        doc_run_j = self.run_cli(["doctor", "--home", str(home_a), "--json"], timeout=15.0)
        self.assertEqual(doc_run_j.returncode, 0)
        rep_run = json.loads(doc_run_j.stdout)
        self.assertEqual(rep_run["lock"]["state"], "held")
        self.assertTrue(rep_run["daemon"]["running"])
        self.assertTrue(rep_run["ok"])

        # doctor after daemon exits -> lock free, daemon not running, exit nonzero.
        d_a.stop()
        self.assertIsNotNone(d_a.proc.poll())
        doc_down = self.run_cli(["doctor", "--home", str(home_a)], timeout=15.0)
        self.assertNotEqual(doc_down.returncode, 0, "doctor after daemon exit must return nonzero when daemon down")
        self.assertNotIn("lock: held", doc_down.stdout, f"doctor after daemon exit still says lock held: {H.snippet(doc_down.stdout)}")
        self.assertTrue("lock: free" in doc_down.stdout or "lock: missing" in doc_down.stdout, f"expected lock free/missing: {H.snippet(doc_down.stdout)}")
        doc_down_j = self.run_cli(["doctor", "--home", str(home_a), "--json"], timeout=15.0)
        rep_down = json.loads(doc_down_j.stdout)
        self.assertIn(rep_down["lock"]["state"], ("free", "missing"))
        self.assertFalse(rep_down["daemon"]["running"])
        self.assertFalse(rep_down["ok"])

        # Config token with \x01 control char fails startup validation with clear stderr.
        ctrl_tok = f"badctrl\x01{secrets.token_hex(8)}"
        H.register_secret(ctrl_tok)
        bad_cfg = {
            "port": 0,
            "principals": [{"name": "admin", "token": ctrl_tok, "namespaces": ["*"], "admin": True}],
        }
        bad_cfg_path = self.write_config("bad-ctrl-token", bad_cfg)
        home_bad = self.make_home("bad-token-home")
        t0 = time.monotonic()
        cp_bad = self.run_cli(
            ["serve", "--home", str(home_bad), "--config", str(bad_cfg_path)],
            timeout=10.0,
        )
        elapsed_bad = time.monotonic() - t0
        self.assertNotEqual(cp_bad.returncode, 0, "serve with \\x01 in token must fail config validation")
        self.assertLess(elapsed_bad, 5.0, f"config token validation failure took {elapsed_bad:.2f}s")
        self.assertTrue(cp_bad.stderr.strip(), "config token validation failure had empty stderr")
        low = cp_bad.stderr.lower()
        self.assertIn("token", low, f"stderr should mention token: {H.snippet(cp_bad.stderr)}")
        self.assertTrue("printable" in low or "ascii" in low, f"stderr should explain ASCII/printable rule: {H.snippet(cp_bad.stderr)}")
        self.assertNotIn(ctrl_tok, cp_bad.stderr, "stderr leaked invalid config token value")
        self.assertFalse((home_bad / "daemon.json").exists())

        # Keep d_b referenced so linters/readers see daemon B was intentionally started for cross-home check.
        self.assert_health_ok(d_b.url, "daemon B still healthy")

    # 18a. Python SDK contracts
    def test_27_py_sdk_contracts(self):
        home = self.make_home("py-contract-home")
        d = self.start_daemon(home, label="pyct")
        with self.clean_sdk_env():
            client = d.py_client()
            try:
                # loaded True first, False second (and on get).
                calls1 = []
                calls2 = []
                r1 = client.get_or_load("ct-ns", "gol-key", lambda: calls1.append(1) or "loaded-value", ttl_ms=60000)
                self.assertTrue(r1.loaded, "first get_or_load should have loaded=True")
                self.assertTrue(r1.hit)
                self.assertEqual(len(calls1), 1)
                r2 = client.get_or_load("ct-ns", "gol-key", lambda: calls2.append(1) or "other", ttl_ms=60000)
                self.assertFalse(r2.loaded, "second get_or_load (cache hit) should have loaded=False")
                self.assertTrue(r2.hit)
                self.assertEqual(calls2, [], "second loader must not run on cache hit")
                self.assertEqual(r2.entry.value, b"loaded-value")
                self.assertFalse(client.get("ct-ns", "gol-key").loaded, "plain get must have loaded=False")

                # content_type keyword on set and get_or_load.
                client.set("ct-ns", "ct-set-key", "hello", ttl_ms=60000, content_type="text/x-custom-set")
                g_ct = client.get("ct-ns", "ct-set-key")
                self.assertEqual(g_ct.entry.content_type, "text/x-custom-set")
                self.assertEqual(g_ct.entry.value, b"hello")
                client.get_or_load("ct-ns", "ct-gol-key", lambda: "world", ttl_ms=60000, content_type="text/x-custom-gol")
                self.assertEqual(client.get("ct-ns", "ct-gol-key").entry.content_type, "text/x-custom-gol")

                # schema without components raises local invalid_input (status=0, no HTTP), components=None works.
                req_before = client.stats()["server"]["requests"]
                local_errors = []
                for fn in (
                    lambda: client.get("ct-ns", schema="ct_schema"),
                    lambda: client.set("ct-ns", schema="ct_schema", value="x", ttl_ms=10000),
                    lambda: client.get_or_load("ct-ns", schema="ct_schema", loader=lambda: "y", ttl_ms=10000),
                ):
                    try:
                        fn()
                    except AgentCacheError as exc:
                        local_errors.append(exc)
                    else:
                        self.fail("expected local invalid_input for schema without components, call succeeded")
                for exc in local_errors:
                    self.assertEqual(exc.code, "invalid_input")
                    self.assertEqual(exc.status, 0, f"local validation error must have status=0, got {exc.status}: {exc.message}")
                req_after = client.stats()["server"]["requests"]
                self.assertLessEqual(req_after - req_before, 2, "local validation failures leaked HTTP requests to daemon")

                s_null = client.set("ct-ns", schema="ct_schema", components=None, value=b"null-components-val", ttl_ms=60000)
                self.assertTrue(s_null.stored)
                g_null = client.get("ct-ns", schema="ct_schema", components=None)
                self.assertEqual(g_null.state, "fresh")
                self.assertEqual(g_null.entry.value, b"null-components-val")
                client.set("ct-ns", schema="ct_schema", components={}, value=b"empty-obj-val", ttl_ms=60000)
                self.assertEqual(client.get("ct-ns", schema="ct_schema", components=None).entry.value, b"null-components-val")
                self.assertEqual(client.get("ct-ns", schema="ct_schema", components={}).entry.value, b"empty-obj-val")

                # ("a", "b") loader tuple stays JSON array (not MIME content-type wrapper).
                client.get_or_load("ct-ns", "tuple-plain", lambda: ("a", "b"), ttl_ms=60000)
                g_tuple = client.get("ct-ns", "tuple-plain")
                self.assertEqual(g_tuple.entry.json, ["a", "b"], f"('a','b') tuple must serialize as JSON array, got {g_tuple.entry.value!r}")
                self.assertEqual(g_tuple.entry.content_type, "application/json")
                client.get_or_load("ct-ns", "tuple-mime", lambda: ("mime-body", "text/plain"), ttl_ms=60000)
                g_mime = client.get("ct-ns", "tuple-mime")
                self.assertEqual(g_mime.entry.value, b"mime-body")
                self.assertEqual(g_mime.entry.content_type, "text/plain")

                # Non-loopback http:// URLs rejected locally before network.
                for bad_url in ("http://example.com:8080", "http://192.0.2.55:12345", "https://127.0.0.1:9999"):
                    t0 = time.monotonic()
                    c_bad = None
                    caught = None
                    try:
                        c_bad = CacheClient(base_url=bad_url, token="tok-nonloopback", timeout=0.8)
                        c_bad.get("ns", "k")
                    except AgentCacheError as exc:
                        caught = exc
                    finally:
                        if c_bad is not None:
                            c_bad.close()
                    dt = time.monotonic() - t0
                    self.assertIsNotNone(caught, f"non-loopback/invalid URL {bad_url} was not rejected")
                    self.assertEqual(caught.code, "invalid_input", f"{bad_url}: expected invalid_input, got {caught.code}")
                    self.assertEqual(caught.status, 0, f"{bad_url}: expected status=0, got {caught.status}")
                    self.assertLess(dt, 2.0, f"{bad_url}: rejection took {dt:.2f}s (network attempted?)")
            finally:
                client.close()

    # 18b. TypeScript SDK contracts
    def test_28_ts_sdk_contracts(self):
        home = self.make_home("ts-contract-home")
        d = self.start_daemon(home, label="tsct")
        script = f"""
import {{ CacheClient, AgentCacheError, withContentType }} from {json.dumps(H.TS_MODULE_URL)};
import assert from "node:assert";
const c = new CacheClient({{ baseUrl: {json.dumps(d.url)}, token: {json.dumps(d.token)} }});
const out = {{}};
try {{
  // loaded flag semantics.
  let l1 = 0, l2 = 0;
  const r1 = await c.getOrLoad("tsct", "gol", () => {{ l1++; return "ts-loaded"; }}, {{ ttlMs: 60000 }});
  const r2 = await c.getOrLoad("tsct", "gol", () => {{ l2++; return "ts-other"; }}, {{ ttlMs: 60000 }});
  out.loadedFlags = r1.loaded === true && r2.loaded === false && l1 === 1 && l2 === 0 && r2.entry.text() === "ts-loaded";

  // contentType option.
  await c.set("tsct", "ct-set", "plain", {{ ttlMs: 60000, contentType: "text/x-ts-custom" }});
  const gct = await c.get("tsct", "ct-set");
  out.contentTypeOpt = gct.state !== "miss" && gct.entry.contentType === "text/x-ts-custom" && gct.entry.text() === "plain";

  // withContentType branded wrapper vs plain {{ value, contentType }} JSON object.
  await c.set("tsct", "wrapped", withContentType("hello-ct", "text/x-wrapped"), {{ ttlMs: 60000 }});
  const gw = await c.get("tsct", "wrapped");
  out.withContentTypeOk = gw.state !== "miss" && gw.entry.text() === "hello-ct" && gw.entry.contentType === "text/x-wrapped";

  const plainObj = {{ value: "hello-ct", contentType: "text/x-wrapped" }};
  await c.set("tsct", "plain-obj", plainObj, {{ ttlMs: 60000 }});
  const gp = await c.get("tsct", "plain-obj");
  assert.deepStrictEqual(gp.state !== "miss" ? gp.entry.json() : null, plainObj);
  out.plainObjCachedAsJson = gp.state !== "miss" && gp.entry.contentType === "application/json";

  // Non-loopback URLs and non-HTTP schemes rejected locally (invalid_input, status=0, fast).
  out.urlRejections = [];
  for (const bad of ["http://example.com:8080", "http://192.0.2.99:12345", "https://127.0.0.1:9999"]) {{
    const t0 = Date.now();
    let caught = null;
    try {{
      const cb = new CacheClient({{ baseUrl: bad, token: "t" }});
      try {{ await cb.get("ns", "k"); }} finally {{ cb.close(); }}
    }} catch (e) {{ caught = e; }}
    out.urlRejections.push({{
      bad,
      isAse: caught instanceof AgentCacheError,
      code: caught?.code ?? null,
      status: caught?.status ?? null,
      ms: Date.now() - t0,
    }});
  }}

  // NaN and empty invalidate tags rejected locally.
  try {{ await c.set("tsct", "nan", NaN, {{ ttlMs: 60000 }}); out.nanRejected = false; }} catch (e) {{ out.nanRejected = e instanceof AgentCacheError && e.code === "invalid_input" && e.status === 0; }}
  try {{ await c.invalidate("tsct", []); out.emptyTagsRejected = false; }} catch (e) {{ out.emptyTagsRejected = e instanceof AgentCacheError && e.code === "invalid_input" && e.status === 0; }}

  // stats() snake_case wire shape.
  const st = await c.stats();
  out.statsSnakeCase = typeof st.disk?.encryption_enabled === "boolean" && !("encryptionEnabled" in st.disk);
}} finally {{
  c.close();
}}
process.stdout.write(JSON.stringify(out) + "\\n");
"""
        cp = H.run_node(script, env=H.base_env(), timeout=30.0)
        self.assertEqual(cp.returncode, 0, f"TS contracts script failed: stderr={H.snippet(cp.stderr, 800)} stdout={H.snippet(cp.stdout, 400)}")
        out = H.parse_last_json(cp.stdout)
        for flag in ("loadedFlags", "contentTypeOpt", "withContentTypeOk", "plainObjCachedAsJson", "nanRejected", "emptyTagsRejected", "statsSnakeCase"):
            self.assertTrue(out.get(flag), f"TS contract '{flag}' failed: {H.snippet(json.dumps(out), 1200)}")
        for r in out.get("urlRejections", []):
            self.assertTrue(r["isAse"], f"non-loopback {r['bad']} did not raise AgentCacheError: {r}")
            self.assertEqual(r["code"], "invalid_input", f"{r['bad']}: code={r['code']}")
            self.assertEqual(r["status"], 0, f"{r['bad']}: status={r['status']}")
            self.assertLess(r["ms"], 1500, f"{r['bad']}: local rejection took {r['ms']}ms")


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass

    print(f"AgentCache Suite C — binary: {H.BINARY}", flush=True)
    print(f"TypeScript dist: {H.TS_DIST_JS}", flush=True)

    missing = []
    if not H.BINARY.is_file():
        missing.append(f"binary missing: {H.BINARY} (set AGENTCACHE_BIN or build release binary)")
    if not H.TS_DIST_JS.is_file():
        missing.append(f"TS dist missing: {H.TS_DIST_JS}")
    if shutil.which("node") is None:
        missing.append("node executable not found on PATH")
    if missing:
        for m in missing:
            print(f"[ERROR] preflight: {m}", flush=True)
        print("SUMMARY: total=0 passed=0 failed=0 errors=1 skipped=0", flush=True)
        return 1

    loader = unittest.TestLoader()
    requested = sys.argv[1:]
    if requested:
        suite = unittest.TestSuite()
        for name in requested:
            method = name if name.startswith("test_") else f"test_{name}"
            if not hasattr(SuiteCTests, method):
                print(f"[ERROR] unknown test: {name}", flush=True)
                print("SUMMARY: total=0 passed=0 failed=0 errors=1 skipped=0", flush=True)
                return 1
            suite.addTest(SuiteCTests(method))
    else:
        suite = loader.loadTestsFromTestCase(SuiteCTests)
    runner = unittest.TextTestRunner(stream=io.StringIO(), resultclass=SuiteCResult, verbosity=0)
    t0 = time.monotonic()
    try:
        result: SuiteCResult = runner.run(suite)
    finally:
        H.sweep_tracked()
    elapsed = time.monotonic() - t0

    total = result.passed_count + result.failed_count + result.errored_count + result.skipped_count
    print(f"Elapsed: {elapsed:.2f}s", flush=True)
    print(
        f"SUMMARY: total={total} passed={result.passed_count} failed={result.failed_count} "
        f"errors={result.errored_count} skipped={result.skipped_count}",
        flush=True,
    )
    if result.failed_count == 0 and result.errored_count == 0 and result.skipped_count == 0 and total > 0:
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
