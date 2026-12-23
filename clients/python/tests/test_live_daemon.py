"""Live-daemon tests for the AgentCache Python client.

These tests are skipped unless ``AGENTCACHE_BIN`` points to a built
``agentcache`` binary.  Each test starts ``agentcache serve --home <tmp>`` on an
ephemeral port, waits for ``daemon.json``, and stops the daemon with
``agentcache stop --home <tmp>`` (falling back to terminate/kill).
"""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from agentcache import AgentCacheError, CacheClient


def _find_binary() -> str | None:
    raw = os.environ.get("AGENTCACHE_BIN")
    if not raw:
        return None
    candidate = Path(raw)
    if candidate.is_file():
        return str(candidate.resolve())
    found = shutil.which(raw)
    return found


AGENTCACHE_BIN = _find_binary()


def _tail(path: Path, limit: int = 4000) -> str:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return "<no log>"
    return text[-limit:]


def _creationflags() -> int:
    if os.name == "nt":
        return getattr(subprocess, "CREATE_NO_WINDOW", 0)
    return 0


def _stop_via_cli(home: Path, env: dict, timeout: float = 15.0) -> subprocess.CompletedProcess:
    assert AGENTCACHE_BIN is not None
    return subprocess.run(
        [AGENTCACHE_BIN, "stop", "--home", str(home)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
        env=env,
        creationflags=_creationflags(),
    )


def _wait_for_discovery(
    home: Path, proc: subprocess.Popen, timeout: float = 15.0
) -> dict:
    daemon_json = home / "daemon.json"
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        exit_code = proc.poll()
        if exit_code is not None:
            raise AssertionError(
                f"daemon exited with code {exit_code} before writing {daemon_json}"
            )
        if daemon_json.exists():
            try:
                data = json.loads(daemon_json.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                data = None
            if isinstance(data, dict) and isinstance(data.get("url"), str):
                return data
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {daemon_json}")


def _start_daemon_process(home: Path, env: dict) -> tuple[subprocess.Popen, object, object, dict]:
    stdout_path = home / f"daemon-{time.time_ns()}.stdout.log"
    stderr_path = home / f"daemon-{time.time_ns()}.stderr.log"
    stdout_file = open(stdout_path, "wb")
    stderr_file = open(stderr_path, "wb")
    assert AGENTCACHE_BIN is not None
    proc = subprocess.Popen(
        [AGENTCACHE_BIN, "serve", "--home", str(home)],
        stdin=subprocess.DEVNULL,
        stdout=stdout_file,
        stderr=stderr_file,
        env=env,
        creationflags=_creationflags(),
    )
    try:
        discovery = _wait_for_discovery(home, proc)
    except AssertionError as exc:
        stdout_file.close()
        stderr_file.close()
        raise AssertionError(
            f"{exc}\nstdout:\n{_tail(stdout_path)}\nstderr:\n{_tail(stderr_path)}"
        ) from None
    return proc, stdout_file, stderr_file, discovery


def _shutdown_daemon(home: Path, env: dict, proc: subprocess.Popen, files: tuple) -> None:
    try:
        try:
            result = _stop_via_cli(home, env, timeout=15)
            if result.returncode != 0 and proc.poll() is None:
                proc.terminate()
        except Exception:
            if proc.poll() is None:
                proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    finally:
        for f in files:
            try:
                f.close()
            except Exception:
                pass


@contextlib.contextmanager
def _live_daemon(home: Path):
    assert AGENTCACHE_BIN is not None
    env = os.environ.copy()
    env["AGENTCACHE_HOME"] = str(home)
    env.pop("AGENTCACHE_URL", None)
    env.pop("AGENTCACHE_TOKEN", None)

    proc, stdout_file, stderr_file, discovery = _start_daemon_process(home, env)
    try:
        # Keep home-based discovery hermetic from ambient URL/token env vars.
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("AGENTCACHE_URL", None)
            os.environ.pop("AGENTCACHE_TOKEN", None)
            os.environ.pop("AGENTCACHE_HOME", None)
            yield discovery, env, proc
    finally:
        _shutdown_daemon(home, env, proc, (stdout_file, stderr_file))


@unittest.skipUnless(
    AGENTCACHE_BIN,
    "AGENTCACHE_BIN is not set to a built agentcache binary; skipping live daemon tests",
)
class LiveDaemonTests(unittest.TestCase):
    def test_set_get_stale_delete_against_live_daemon(self):
        assert AGENTCACHE_BIN is not None
        with tempfile.TemporaryDirectory(prefix="agentcache-live-") as tmp:
            home = Path(tmp)
            with _live_daemon(home) as (discovery, _env, _proc):
                self.assertEqual(discovery.get("version"), 1)
                self.assertTrue(str(discovery.get("url", "")).startswith("http://127.0.0.1:"))
                self.assertTrue((home / "daemon.json").exists())

                with CacheClient(home=home) as client:
                    set_result = client.set(
                        "live:test",
                        "greeting",
                        "hello live",
                        60000,
                        tags=["live-tag"],
                        subjects=["live-subject"],
                        content_type="text/plain; charset=utf-8",
                    )
                    self.assertTrue(set_result.stored)
                    self.assertIsInstance(set_result.entry.content_type, str)

                    fresh = client.get("live:test", "greeting")
                    self.assertEqual(fresh.state, "fresh")
                    self.assertTrue(fresh.hit)
                    self.assertFalse(fresh.loaded)
                    self.assertEqual(fresh.entry.value, b"hello live")
                    self.assertEqual(fresh.entry.text, "hello live")
                    self.assertEqual(
                        fresh.entry.content_type, "text/plain; charset=utf-8"
                    )

                    # Canonical key round trip.
                    canonical_value = {"answer": 42, "items": [1, 2, 3]}
                    canonical_set = client.set(
                        "live:test",
                        value=canonical_value,
                        ttl_ms=60000,
                        schema="live.rag.v1",
                        components={"query": "what", "top_k": 3},
                    )
                    self.assertTrue(canonical_set.stored)
                    canonical_get = client.get(
                        "live:test",
                        schema="live.rag.v1",
                        components={"query": "what", "top_k": 3},
                    )
                    self.assertEqual(canonical_get.state, "fresh")
                    self.assertEqual(canonical_get.entry.json, canonical_value)
                    self.assertEqual(
                        canonical_get.entry.content_type, "application/json"
                    )

                    # Fresh-only default vs explicit stale opt-in.
                    client.set(
                        "live:test",
                        "stale-key",
                        b"stale-body",
                        50,
                        stale_ms=10000,
                        content_type="application/octet-stream",
                    )
                    time.sleep(0.12)
                    no_stale = client.get("live:test", "stale-key")
                    self.assertEqual(no_stale.state, "miss")
                    self.assertFalse(no_stale.hit)
                    self.assertIsNone(no_stale.entry)

                    stale = client.get(
                        "live:test", "stale-key", allow_stale=True
                    )
                    self.assertEqual(stale.state, "stale")
                    self.assertTrue(stale.hit)
                    self.assertEqual(stale.entry.value, b"stale-body")

                    deleted = client.delete("live:test", "greeting")
                    self.assertTrue(deleted.deleted)
                    self.assertEqual(
                        client.get("live:test", "greeting").state, "miss"
                    )

    def test_get_or_load_loaded_flag_and_content_type(self):
        with tempfile.TemporaryDirectory(prefix="agentcache-live-gol-") as tmp:
            home = Path(tmp)
            with _live_daemon(home):
                with CacheClient(home=home) as client:
                    calls = []

                    def loader():
                        calls.append(1)
                        return "markdown body"

                    first = client.get_or_load(
                        "live:gol",
                        "doc-1",
                        loader,
                        60000,
                        content_type="text/markdown",
                    )
                    self.assertEqual(first.state, "fresh")
                    self.assertTrue(first.hit)
                    self.assertTrue(first.loaded)
                    self.assertIsNotNone(first.entry)
                    self.assertEqual(first.entry.text, "markdown body")
                    self.assertTrue(
                        first.entry.content_type.startswith("text/markdown"),
                        first.entry.content_type,
                    )
                    self.assertEqual(len(calls), 1)

                    second = client.get_or_load(
                        "live:gol",
                        "doc-1",
                        loader,
                        60000,
                        content_type="text/markdown",
                    )
                    self.assertTrue(second.hit)
                    self.assertFalse(second.loaded)
                    self.assertEqual(second.entry.text, "markdown body")
                    self.assertEqual(len(calls), 1)

                    # Plain get always leaves loaded=False.
                    plain = client.get("live:gol", "doc-1")
                    self.assertTrue(plain.hit)
                    self.assertFalse(plain.loaded)

                    # Tuple-implied content type when content_type is omitted.
                    tuple_res = client.get_or_load(
                        "live:gol",
                        "doc-tuple",
                        lambda: ("# Heading", "text/markdown"),
                        60000,
                    )
                    self.assertTrue(tuple_res.loaded)
                    self.assertTrue(tuple_res.entry.content_type.startswith("text/markdown"))
                    self.assertEqual(tuple_res.text, "# Heading")

                    # Tuple of non-MIME strings is cached as JSON.
                    pair_res = client.get_or_load(
                        "live:gol", "pair", lambda: ("a", "b"), 60000
                    )
                    self.assertTrue(pair_res.loaded)
                    self.assertEqual(pair_res.json, ["a", "b"])
                    self.assertEqual(pair_res.entry.content_type, "application/json")

    def test_schema_without_components_rejected_locally_live(self):
        with tempfile.TemporaryDirectory(prefix="agentcache-live-schema-") as tmp:
            home = Path(tmp)
            with _live_daemon(home):
                with CacheClient(home=home) as client:
                    for call in (
                        lambda: client.get("live:schema", schema="qa.v1"),
                        lambda: client.set(
                            "live:schema", schema="qa.v1", value="v", ttl_ms=60000
                        ),
                        lambda: client.delete("live:schema", schema="qa.v1"),
                        lambda: client.get_or_load(
                            "live:schema",
                            schema="qa.v1",
                            loader=lambda: "v",
                            ttl_ms=60000,
                        ),
                    ):
                        with self.assertRaises(AgentCacheError) as ctx:
                            call()
                        self.assertEqual(ctx.exception.code, "invalid_input")
                        self.assertEqual(ctx.exception.status, 0)

                    # Explicit components=None works and hashes to its own key.
                    client.set(
                        "live:schema",
                        schema="qa.v1",
                        components=None,
                        value="explicit-null",
                        ttl_ms=60000,
                    )
                    self.assertEqual(
                        client.get(
                            "live:schema", schema="qa.v1", components=None
                        ).text,
                        "explicit-null",
                    )
                    self.assertFalse(
                        client.get(
                            "live:schema", schema="qa.v1", components={}
                        ).hit
                    )

    def test_slow_loader_late_owner_lease_commit(self):
        # Requires server late-owner lease commit: a loader that slightly exceeds
        # lease_ms must still commit once while its lease record is unreplaced.
        with tempfile.TemporaryDirectory(prefix="agentcache-live-slow-") as tmp:
            home = Path(tmp)
            with _live_daemon(home):
                with CacheClient(home=home) as client:
                    calls = []

                    def slow_loader():
                        calls.append(1)
                        time.sleep(0.25)
                        return f"slow-result-{len(calls)}"

                    result = client.get_or_load(
                        "live:slow",
                        "lease-120-key",
                        slow_loader,
                        60000,
                        lease_ms=120,
                        wait_timeout_ms=10000,
                    )
                    self.assertEqual(len(calls), 1, "loader must run exactly once")
                    self.assertTrue(result.loaded)
                    self.assertEqual(result.text, "slow-result-1")

                    cached = client.get("live:slow", "lease-120-key")
                    self.assertTrue(cached.hit)
                    self.assertEqual(cached.text, "slow-result-1")

    def test_home_discovered_client_recovers_after_daemon_restart(self):
        with tempfile.TemporaryDirectory(prefix="agentcache-live-restart-") as tmp:
            home = Path(tmp)
            env = os.environ.copy()
            env["AGENTCACHE_HOME"] = str(home)
            env.pop("AGENTCACHE_URL", None)
            env.pop("AGENTCACHE_TOKEN", None)

            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("AGENTCACHE_URL", None)
                os.environ.pop("AGENTCACHE_TOKEN", None)
                os.environ.pop("AGENTCACHE_HOME", None)

                proc1, out1, err1, disc1 = _start_daemon_process(home, env)
                client = CacheClient(home=home)
                try:
                    client.set("live:restart", "k", "persisted-value", 60000)
                    # Stop daemon 1; its daemon.json is removed on graceful stop.
                    stop1 = _stop_via_cli(home, env, timeout=15)
                    self.assertEqual(stop1.returncode, 0, stop1.stderr)
                    proc1.wait(timeout=15)

                    # Start daemon 2 on a fresh ephemeral port with a new token.
                    proc2, out2, err2, disc2 = _start_daemon_process(home, env)
                    try:
                        self.assertNotEqual(disc1["url"], disc2["url"])
                        self.assertNotEqual(disc1.get("token"), disc2.get("token"))
                        # Reused client re-reads daemon.json on connection_error.
                        cached = client.get("live:restart", "k")
                        self.assertTrue(cached.hit)
                        self.assertEqual(cached.text, "persisted-value")
                        self.assertEqual(client.base_url, disc2["url"])
                    finally:
                        _shutdown_daemon(home, env, proc2, (out2, err2))
                finally:
                    client.close()
                    if proc1.poll() is None:
                        _shutdown_daemon(home, env, proc1, (out1, err1))
                    else:
                        out1.close()
                        err1.close()


if __name__ == "__main__":
    unittest.main()
