"""Stdlib-only helpers for AgentCache integration suite C.

Covers process lifecycle/cleanup (including MCP auto-started grandchildren),
loopback HTTP mocks, raw socket HTTP parsing, MCP stdio JSON-RPC, and Node.js
subprocess execution against clients/ts/dist. Never prints bearer tokens.
"""

from __future__ import annotations

import atexit
import base64
import ctypes
import hashlib
import http.client
import http.server
import json
import os
import queue
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
PY_CLIENT_DIR = REPO_ROOT / "clients" / "python"
TS_DIST_JS = REPO_ROOT / "clients" / "ts" / "dist" / "index.js"
TS_MODULE_URL = TS_DIST_JS.as_uri()

MODERN_VERSION = "2026-07-28"
META_PROTOCOL_VERSION = "io.modelcontextprotocol/protocolVersion"
META_CLIENT_CAPABILITIES = "io.modelcontextprotocol/clientCapabilities"

MAX_TTL_MS = 7 * 24 * 60 * 60 * 1000


def resolve_binary() -> Path:
    override = os.environ.get("AGENTCACHE_BIN", "").strip()
    if override:
        return Path(override).expanduser().resolve()
    name = "agentcache.exe" if os.name == "nt" else "agentcache"
    return (REPO_ROOT / "target" / "release" / name).resolve()


BINARY = resolve_binary()


# ---------------------------------------------------------------------------
# Secret redaction
# ---------------------------------------------------------------------------

_SECRETS: set[str] = set()
_SECRETS_LOCK = threading.Lock()
_BEARER_RE = re.compile(r"(?i)(bearer\s+)(?!token\b)[A-Za-z0-9._~+/=-]{6,}")


def register_secret(value: Any) -> None:
    if isinstance(value, str) and len(value) >= 4:
        with _SECRETS_LOCK:
            _SECRETS.add(value)


def redact(text: Any) -> str:
    if text is None:
        return ""
    if isinstance(text, (bytes, bytearray)):
        out = bytes(text).decode("utf-8", errors="replace")
    else:
        out = str(text)
    with _SECRETS_LOCK:
        secrets_sorted = sorted(_SECRETS, key=len, reverse=True)
    for secret in secrets_sorted:
        if secret in out:
            out = out.replace(secret, "[REDACTED]")
    return _BEARER_RE.sub(lambda m: m.group(1) + "[REDACTED]", out)


def snippet(text: Any, limit: int = 900) -> str:
    s = redact(text).replace("\r\n", "\n").replace("\r", "\n").strip()
    if len(s) > limit:
        return s[:limit] + f"... (+{len(s) - limit} chars)"
    return s if s else "<empty>"


def hex_token(nbytes: int = 24) -> str:
    tok = secrets.token_hex(nbytes)
    register_secret(tok)
    return tok


def b64e(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def b64d(text: str) -> bytes:
    return base64.b64decode(text.encode("ascii"), validate=True)


def now_ms() -> int:
    return int(time.time() * 1000)


# ---------------------------------------------------------------------------
# Process, PID, environment helpers
# ---------------------------------------------------------------------------

if os.name == "nt":
    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.OpenProcess.argtypes = [
        ctypes.c_uint32,
        ctypes.c_int,
        ctypes.c_uint32,
    ]
    _kernel32.OpenProcess.restype = ctypes.c_void_p
    _kernel32.GetExitCodeProcess.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_uint32),
    ]
    _kernel32.GetExitCodeProcess.restype = ctypes.c_int
    _kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    _kernel32.CloseHandle.restype = ctypes.c_int


def pid_alive(pid: Any) -> bool:
    try:
        pid_int = int(pid)
    except (TypeError, ValueError):
        return False
    if pid_int <= 0:
        return False
    if os.name == "nt":
        handle = _kernel32.OpenProcess(0x1000, False, pid_int)
        if not handle:
            return False
        try:
            code = ctypes.c_uint32(0)
            if not _kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return False
            return code.value == 259
        finally:
            _kernel32.CloseHandle(handle)
    try:
        os.kill(pid_int, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False


def is_agentcache_pid(pid: int) -> bool:
    """Best-effort verification that a PID belongs to an agentcache binary."""
    if not pid_alive(pid):
        return False
    if os.name == "nt":
        try:
            cp = subprocess.run(
                ["tasklist", "/FI", f"PID eq {pid}", "/FO", "CSV", "/NH"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=6,
            )
            out = cp.stdout.lower()
            return "agentcache" in out and f'"{pid}"' in out
        except Exception:
            return False
    try:
        comm = Path(f"/proc/{pid}/comm").read_text(encoding="utf-8", errors="replace").strip()
        return "agentcache" in comm
    except Exception:
        return False


def force_kill_pid(pid: int, only_agentcache: bool = True) -> None:
    if pid <= 0 or not pid_alive(pid):
        return
    if only_agentcache and not is_agentcache_pid(pid):
        return
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(pid), "/T", "/F"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )
        except Exception:
            pass
    else:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def terminate_proc(proc: subprocess.Popen | None, timeout: float = 5.0) -> None:
    if proc is None:
        return
    try:
        if proc.poll() is None:
            try:
                proc.terminate()
            except Exception:
                pass
            try:
                proc.wait(timeout=timeout)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
                try:
                    proc.wait(timeout=5.0)
                except Exception:
                    pass
    finally:
        for stream_name in ("stdin", "stdout", "stderr"):
            stream = getattr(proc, stream_name, None)
            if stream is not None:
                try:
                    stream.close()
                except Exception:
                    pass


def close_socket(sock: socket.socket | None) -> None:
    if sock is None:
        return
    try:
        sock.close()
    except Exception:
        pass


def base_env(
    extra: dict[str, Any] | None = None,
    *,
    keep_agentcache: bool = False,
) -> dict[str, str]:
    env = dict(os.environ)
    if not keep_agentcache:
        for key in ("AGENTCACHE_URL", "AGENTCACHE_TOKEN", "AGENTCACHE_HOME"):
            env.pop(key, None)
    env["PYTHONIOENCODING"] = "utf-8"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["NO_COLOR"] = "1"
    if extra:
        for key, value in extra.items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = str(value)
    return env


# Global registries for atexit failsafe cleanup.
_TRACK_LOCK = threading.Lock()
_TRACKED_PROCS: set[subprocess.Popen] = set()
_TRACKED_HOMES: dict[Path, str | None] = {}
_TRACKED_ROOTS: set[Path] = set()


def track_proc(proc: subprocess.Popen) -> subprocess.Popen:
    with _TRACK_LOCK:
        _TRACKED_PROCS.add(proc)
    return proc


def untrack_proc(proc: subprocess.Popen) -> None:
    with _TRACK_LOCK:
        _TRACKED_PROCS.discard(proc)


def track_root(root: Path) -> Path:
    with _TRACK_LOCK:
        _TRACKED_ROOTS.add(Path(root))
    return root


def untrack_root(root: Path) -> None:
    with _TRACK_LOCK:
        _TRACKED_ROOTS.discard(Path(root))


def track_home(home: Path, token: str | None = None) -> Path:
    with _TRACK_LOCK:
        _TRACKED_HOMES[Path(home)] = token
    return home


def untrack_home(home: Path) -> None:
    with _TRACK_LOCK:
        _TRACKED_HOMES.pop(Path(home), None)


def rmtree_robust(path: Path, attempts: int = 40, delay: float = 0.15) -> None:
    path = Path(path)
    if not path.exists():
        return
    for _ in range(attempts):
        try:
            shutil.rmtree(path)
            return
        except FileNotFoundError:
            return
        except OSError:
            time.sleep(delay)
    try:
        shutil.rmtree(path, ignore_errors=True)
    except Exception:
        pass


def sweep_tracked() -> None:
    """Best-effort cleanup of every tracked process, home daemon, and temp root."""
    # 1. Kill tracked child processes (MCP servers, Node, serve daemons).
    with _TRACK_LOCK:
        procs = list(_TRACKED_PROCS)
    for proc in procs:
        try:
            if proc.poll() is None:
                proc.kill()
        except Exception:
            pass
    for proc in procs:
        try:
            proc.wait(timeout=5)
        except Exception:
            pass
    # 2. Stop daemons recorded in daemon.json for tracked homes (incl. MCP auto-starts).
    with _TRACK_LOCK:
        homes = list(_TRACKED_HOMES.items())
    for home, token in homes:
        try:
            stop_home_daemon(home, token=token)
        except Exception:
            pass
    with _TRACK_LOCK:
        _TRACKED_PROCS.clear()
        _TRACKED_HOMES.clear()
    # 3. Remove temporary roots.
    with _TRACK_LOCK:
        roots = list(_TRACKED_ROOTS)
        _TRACKED_ROOTS.clear()
    for root in roots:
        try:
            rmtree_robust(root, attempts=20, delay=0.1)
        except Exception:
            pass


atexit.register(sweep_tracked)


# ---------------------------------------------------------------------------
# HTTP helpers (loopback, no proxy, never follow redirects)
# ---------------------------------------------------------------------------


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: N802
        return None


_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def http_raw(
    method: str,
    url: str,
    *,
    raw_body: bytes | None = None,
    json_body: Any = None,
    token: str | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict[str, str], bytes]:
    hdrs: dict[str, str] = {"Accept": "application/json"}
    data = raw_body
    if json_body is not None:
        data = json.dumps(json_body, separators=(",", ":"), allow_nan=False).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    elif raw_body is not None:
        hdrs["Content-Type"] = "application/json"
    if token is not None:
        hdrs["Authorization"] = f"Bearer {token}"
    if headers:
        hdrs.update(headers)
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            body = resp.read()
            hdict = {k.lower(): v for k, v in resp.headers.items()}
            return int(resp.status), hdict, body
    except urllib.error.HTTPError as exc:
        try:
            body = exc.read()
        except Exception:
            body = b""
        hdict = {k.lower(): v for k, v in (exc.headers.items() if exc.headers else [])}
        return int(exc.code), hdict, body


def http_json(
    method: str,
    url: str,
    *,
    raw_body: bytes | None = None,
    json_body: Any = None,
    token: str | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 5.0,
) -> tuple[int, Any, bytes]:
    status, _, body = http_raw(
        method,
        url,
        raw_body=raw_body,
        json_body=json_body,
        token=token,
        headers=headers,
        timeout=timeout,
    )
    parsed = None
    if body:
        try:
            parsed = json.loads(body.decode("utf-8"))
        except Exception:
            parsed = None
    return status, parsed, body


def fetch_health(url: str, timeout: float = 2.0) -> tuple[int | None, Any]:
    try:
        status, parsed, _ = http_json("GET", str(url).rstrip("/") + "/health", timeout=timeout)
        return status, parsed
    except Exception:
        return None, None


def error_code_of(parsed: Any) -> str | None:
    if isinstance(parsed, dict) and isinstance(parsed.get("error"), dict):
        code = parsed["error"].get("code")
        return code if isinstance(code, str) else None
    return None


# ---------------------------------------------------------------------------
# Raw TCP HTTP response reader (detects connection resets cleanly)
# ---------------------------------------------------------------------------


def read_http_response(sock: socket.socket, timeout: float = 10.0) -> tuple[int, dict[str, str], bytes]:
    sock.settimeout(timeout)
    buf = bytearray()
    while b"\r\n\r\n" not in buf:
        try:
            chunk = sock.recv(65536)
        except ConnectionResetError as exc:
            raise AssertionError(
                f"connection reset while reading response headers (TCP RST, got {len(buf)} bytes): {exc}"
            ) from None
        if not chunk:
            raise AssertionError(f"EOF before complete HTTP headers (got {len(buf)} bytes)")
        buf.extend(chunk)
        if len(buf) > 256 * 1024:
            raise AssertionError("HTTP response headers exceeded 256 KiB")
    head, _, rest = bytes(buf).partition(b"\r\n\r\n")
    lines = head.decode("iso-8859-1").split("\r\n")
    status_parts = lines[0].split(" ")
    if len(status_parts) < 2 or not status_parts[1].isdigit():
        raise AssertionError(f"malformed HTTP status line: {lines[0]!r}")
    status = int(status_parts[1])
    hdrs: dict[str, str] = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            hdrs[k.strip().lower()] = v.strip()
    body = bytearray(rest)
    if "content-length" in hdrs:
        need = int(hdrs["content-length"])
        while len(body) < need:
            try:
                chunk = sock.recv(65536)
            except ConnectionResetError as exc:
                raise AssertionError(
                    f"connection reset mid-body ({len(body)}/{need} bytes): {exc}"
                ) from None
            if not chunk:
                raise AssertionError(f"EOF mid-body ({len(body)}/{need} bytes)")
            body.extend(chunk)
        body = body[:need]
    elif "chunked" in hdrs.get("transfer-encoding", "").lower():
        # Minimal chunked reader.
        raw = bytes(body)
        out = bytearray()
        pos = 0
        while True:
            while b"\r\n" not in raw[pos:]:
                chunk = sock.recv(65536)
                if not chunk:
                    raise AssertionError("EOF in chunked encoding size")
                raw += chunk
            crlf = raw.index(b"\r\n", pos)
            size = int(raw[pos:crlf].split(b";")[0], 16)
            pos = crlf + 2
            if size == 0:
                break
            while len(raw) < pos + size + 2:
                chunk = sock.recv(65536)
                if not chunk:
                    raise AssertionError("EOF in chunked body")
                raw += chunk
            out.extend(raw[pos : pos + size])
            pos += size + 2
        body = out
    return status, hdrs, bytes(body)


# ---------------------------------------------------------------------------
# Mock loopback HTTP server
# ---------------------------------------------------------------------------

Responder = Callable[[str, str, dict[str, str], bytes], tuple[int, dict[str, str] | None, bytes | str | dict]]


class MockHTTPServer:
    """Threaded HTTP/1.1 loopback server recording every incoming request."""

    def __init__(self, responder: Responder | None = None) -> None:
        self._lock = threading.Lock()
        self.requests: list[dict[str, Any]] = []
        self.responder: Responder = responder or self._default_responder
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _handle(self) -> None:
                try:
                    length_str = self.headers.get("Content-Length", "0")
                    length = int(length_str) if length_str.isdigit() else 0
                    body = self.rfile.read(length) if length > 0 else b""
                    hdrs = {k.lower(): v for k, v in self.headers.items()}
                    with outer._lock:
                        outer.requests.append(
                            {
                                "method": self.command,
                                "path": self.path,
                                "headers": hdrs,
                                "body": body,
                                "time": time.monotonic(),
                            }
                        )
                    status, out_hdrs, out_body = outer.responder(
                        self.command, self.path, hdrs, body
                    )
                    if isinstance(out_body, dict) or isinstance(out_body, list):
                        payload = json.dumps(out_body, separators=(",", ":")).encode("utf-8")
                        out_hdrs = dict(out_hdrs or {})
                        out_hdrs.setdefault("Content-Type", "application/json")
                    elif isinstance(out_body, str):
                        payload = out_body.encode("utf-8")
                        out_hdrs = dict(out_hdrs or {})
                        out_hdrs.setdefault("Content-Type", "application/json")
                    else:
                        payload = out_body or b""
                        out_hdrs = dict(out_hdrs or {})
                    out_hdrs.setdefault("Content-Length", str(len(payload)))
                    self.send_response(status)
                    for k, v in out_hdrs.items():
                        self.send_header(k, v)
                    self.end_headers()
                    if payload and self.command != "HEAD":
                        self.wfile.write(payload)
                        self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError, ValueError):
                    self.close_connection = True

            do_GET = _handle
            do_POST = _handle
            do_PUT = _handle
            do_DELETE = _handle
            do_HEAD = _handle

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self._thread.start()
        self.port = int(self._server.server_address[1])
        self.url = f"http://127.0.0.1:{self.port}"

    @staticmethod
    def _default_responder(method: str, path: str, headers: dict[str, str], body: bytes):
        if path == "/health":
            return 200, None, {"status": "ok"}
        return 200, None, {"state": "miss"}

    @property
    def request_count(self) -> int:
        with self._lock:
            return len(self.requests)

    def snapshot_requests(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self.requests)

    def close(self) -> None:
        try:
            self._server.shutdown()
        except Exception:
            pass
        try:
            self._server.server_close()
        except Exception:
            pass
        self._thread.join(timeout=3.0)


# ---------------------------------------------------------------------------
# Discovery & daemon lifecycle
# ---------------------------------------------------------------------------


class DaemonStartError(RuntimeError):
    pass


def read_daemon_json(home: Path) -> dict[str, Any] | None:
    path = Path(home) / "daemon.json"
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None
    if isinstance(data, dict):
        tok = data.get("token")
        if isinstance(tok, str):
            register_secret(tok)
        return data
    return None


def stop_home_daemon(home: Path, token: str | None = None, timeout: float = 14.0) -> None:
    """Stop a daemon for `home` (incl. MCP auto-started ones); escalate safely."""
    home = Path(home)
    deadline = time.monotonic() + timeout
    disc = read_daemon_json(home)
    pid = disc.get("pid") if isinstance(disc, dict) else None
    effective_token = token or (disc.get("token") if isinstance(disc, dict) else None)
    if isinstance(effective_token, str) and effective_token:
        register_secret(effective_token)

    # First pass: graceful CLI stop when discovery file or known token exists.
    if disc is not None or token is not None:
        env = base_env()
        cmd = [str(BINARY), "stop", "--home", str(home)]
        if effective_token:
            cmd += ["--token", str(effective_token)]
        try:
            subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=env,
                timeout=max(1.0, min(8.0, deadline - time.monotonic())),
            )
        except Exception:
            pass

    # Wait for process exit (and brief grace for daemon.json removal).
    proc_gone_since: float | None = None
    while time.monotonic() < deadline:
        pid_ok = (not isinstance(pid, int)) or (not pid_alive(pid))
        disc_gone = not (home / "daemon.json").exists()
        if pid_ok and disc_gone:
            return
        if pid_ok:
            if proc_gone_since is None:
                proc_gone_since = time.monotonic()
            elif time.monotonic() - proc_gone_since >= 1.0:
                return
        else:
            proc_gone_since = None
        time.sleep(0.1)

    # Re-read pid in case daemon.json changed during stop.
    disc = read_daemon_json(home)
    if isinstance(disc, dict) and isinstance(disc.get("pid"), int):
        pid = disc["pid"]
    if isinstance(pid, int) and pid_alive(pid):
        force_kill_pid(pid, only_agentcache=True)
        kill_deadline = time.monotonic() + 5.0
        while time.monotonic() < kill_deadline and pid_alive(pid):
            time.sleep(0.05)


class TestDaemon:
    """A `agentcache serve` child process with log files and known admin token."""

    def __init__(
        self,
        home: Path,
        *,
        config: dict[str, Any] | None = None,
        config_path: Path | None = None,
        port: int | None = None,
        token: str | None = None,
        env_extra: dict[str, Any] | None = None,
        log_dir: Path | None = None,
        label: str = "daemon",
    ) -> None:
        self.home = Path(home)
        self.config = config
        self.config_path = Path(config_path) if config_path is not None else None
        self.port = port
        self.explicit_token = token
        self.env_extra = dict(env_extra or {})
        self.log_dir = Path(log_dir) if log_dir is not None else (self.home.parent / "logs")
        self.label = label
        self.proc: subprocess.Popen | None = None
        self.discovery: dict[str, Any] = {}
        self.url: str = ""
        self.token: str | None = token
        self.stdout_path = self.log_dir / f"{label}-{secrets.token_hex(4)}.stdout.log"
        self.stderr_path = self.log_dir / f"{label}-{secrets.token_hex(4)}.stderr.log"
        self._stopped = False

    def _resolve_config_and_token(self) -> tuple[Path | None, str | None]:
        cfg_path = self.config_path
        token = self.explicit_token
        if self.config is not None:
            self.log_dir.mkdir(parents=True, exist_ok=True)
            if cfg_path is None:
                cfg_path = self.log_dir / f"config-{self.label}-{secrets.token_hex(4)}.json"
            cfg_path.parent.mkdir(parents=True, exist_ok=True)
            cfg_path.write_text(
                json.dumps(self.config, ensure_ascii=False, indent=2), encoding="utf-8"
            )
            self.config_path = cfg_path
        if self.config is not None and token is None:
            for p in self.config.get("principals", []) or []:
                if isinstance(p, dict) and p.get("admin") is True and isinstance(p.get("token"), str):
                    token = p["token"]
                    break
        if token:
            register_secret(token)
        return cfg_path, token

    def start(self, timeout: float = 15.0) -> "TestDaemon":
        self.home.mkdir(parents=True, exist_ok=True)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        cfg_path, resolved_token = self._resolve_config_and_token()
        cmd = [str(BINARY), "serve", "--home", str(self.home)]
        if cfg_path is not None:
            cmd += ["--config", str(cfg_path)]
        if self.port is not None:
            cmd += ["--port", str(self.port)]
        env = base_env(self.env_extra)
        with open(self.stdout_path, "wb") as out_f, open(self.stderr_path, "wb") as err_f:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=out_f,
                stderr=err_f,
                cwd=str(REPO_ROOT),
                env=env,
            )
        self.proc = proc
        track_proc(proc)
        track_home(self.home, resolved_token)

        deadline = time.monotonic() + timeout
        last_note = "not polled"
        try:
            while time.monotonic() < deadline:
                rc = proc.poll()
                if rc is not None:
                    raise DaemonStartError(
                        f"{self.label} exited early rc={rc}; stderr={self.stderr_tail()}"
                    )
                disc = read_daemon_json(self.home)
                if disc and disc.get("pid") == proc.pid and isinstance(disc.get("url"), str):
                    url = str(disc["url"]).rstrip("/")
                    status, body = fetch_health(url, timeout=1.0)
                    if status == 200 and isinstance(body, dict) and body.get("status") == "ok":
                        self.discovery = disc
                        self.url = url
                        self.token = resolved_token or disc.get("token") or token
                        if self.token:
                            register_secret(self.token)
                        track_home(self.home, self.token)
                        return self
                    last_note = f"health status={status} on {url}"
                else:
                    last_note = f"discovery={snippet(json.dumps(disc) if disc else None, 300)}"
                time.sleep(0.05)
        except Exception:
            self.force_cleanup()
            raise
        self.force_cleanup()
        raise DaemonStartError(
            f"{self.label} not ready within {timeout}s: {last_note}; stderr={self.stderr_tail()}"
        )

    @property
    def pid(self) -> int | None:
        return self.proc.pid if self.proc is not None else None

    def stderr_tail(self, limit: int = 1200) -> str:
        try:
            raw = self.stderr_path.read_bytes()
            return snippet(raw[-limit:], limit)
        except Exception:
            return "<no stderr log>"

    def stats(self, token: str | None = None) -> dict[str, Any]:
        use_token = token if token is not None else self.token
        status, body, raw = http_json(
            "GET", self.url + "/v1/stats", token=use_token, timeout=10.0
        )
        if status != 200 or not isinstance(body, dict):
            raise AssertionError(
                f"{self.label} GET /v1/stats failed: HTTP {status} {snippet(raw, 400)}"
            )
        return body

    def py_client(self, **kwargs: Any):
        from agentcache import CacheClient

        if "base_url" not in kwargs and "home" not in kwargs:
            kwargs["base_url"] = self.url
        if "token" not in kwargs and self.token is not None:
            kwargs["token"] = self.token
        kwargs.setdefault("timeout", 10.0)
        return CacheClient(**kwargs)

    def stop(self, timeout: float = 15.0) -> None:
        if self._stopped:
            return
        self._stopped = True
        proc = self.proc
        if proc is not None and proc.poll() is None:
            env = base_env()
            cmd = [str(BINARY), "stop", "--home", str(self.home)]
            if self.token:
                cmd += ["--token", self.token]
            try:
                subprocess.run(
                    cmd,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    env=env,
                    timeout=min(8.0, timeout),
                )
            except Exception:
                pass
            try:
                proc.wait(timeout=max(2.0, timeout - 6.0))
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                    proc.wait(timeout=5.0)
                except Exception:
                    pass
        if proc is not None:
            untrack_proc(proc)

    def force_cleanup(self) -> None:
        proc = self.proc
        if proc is not None and proc.poll() is None:
            terminate_proc(proc, timeout=3.0)
        if proc is not None:
            untrack_proc(proc)


# ---------------------------------------------------------------------------
# SQLite read-only inspection for encrypted home tests
# ---------------------------------------------------------------------------


def sqlite_readonly_scalar(home: Path, sql: str, params: tuple[Any, ...] = ()) -> Any:
    db_path = Path(home) / "cache" / "cache.db"
    uri = db_path.resolve().as_uri() + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=5.0)
    try:
        row = conn.execute(sql, params).fetchone()
        return row[0] if row else None
    finally:
        conn.close()


def snapshot_disk_safety(home: Path) -> dict[str, Any]:
    home = Path(home)
    cache_dir = home / "cache"
    db_path = cache_dir / "cache.db"
    db_bytes = db_path.read_bytes()
    blobs = {}
    blobs_dir = cache_dir / "blobs"
    if blobs_dir.is_dir():
        for p in sorted(blobs_dir.rglob("*")):
            if p.is_file():
                blobs[str(p.relative_to(cache_dir))] = hashlib.sha256(p.read_bytes()).hexdigest()
    quarantine_dir = cache_dir / "quarantine"
    q_files = (
        sorted(str(p.relative_to(cache_dir)) for p in quarantine_dir.rglob("*") if p.is_file())
        if quarantine_dir.is_dir()
        else []
    )
    entry_count = sqlite_readonly_scalar(home, "SELECT COUNT(*) FROM entries")
    enc_mode = sqlite_readonly_scalar(home, "SELECT value FROM meta WHERE key = 'encryption_mode'")
    return {
        "db_sha256": hashlib.sha256(db_bytes).hexdigest(),
        "db_size": len(db_bytes),
        "blobs": blobs,
        "quarantine_files": q_files,
        "entry_count": entry_count,
        "encryption_mode": enc_mode,
    }


# ---------------------------------------------------------------------------
# MCP stdio JSON-RPC helper
# ---------------------------------------------------------------------------


class McpEOFError(RuntimeError):
    pass


class McpProcess:
    def __init__(
        self,
        args: list[str],
        *,
        env: dict[str, str] | None = None,
        extra_cli_prefix: list[str] | None = None,
    ) -> None:
        cmd = [str(BINARY), "mcp"] + list(extra_cli_prefix or []) + list(args)
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            cwd=str(REPO_ROOT),
            env=env or base_env(),
        )
        track_proc(self.proc)
        self._q: queue.Queue[str | None] = queue.Queue()
        self.raw_lines: list[str] = []
        self.stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()
        self._next_id = 1
        self._id_lock = threading.Lock()
        self._t_out = threading.Thread(target=self._pump_stdout, daemon=True)
        self._t_err = threading.Thread(target=self._pump_stderr, daemon=True)
        self._t_out.start()
        self._t_err.start()

    @property
    def pid(self) -> int:
        return self.proc.pid

    def _pump_stdout(self) -> None:
        try:
            stream = self.proc.stdout
            if stream is not None:
                for line in stream:
                    self.raw_lines.append(line.rstrip("\r\n"))
                    self._q.put(line.rstrip("\r\n"))
        except Exception:
            pass
        finally:
            self._q.put(None)

    def _pump_stderr(self) -> None:
        try:
            stream = self.proc.stderr
            if stream is not None:
                for line in stream:
                    with self._stderr_lock:
                        if len(self.stderr_lines) < 2000:
                            self.stderr_lines.append(line.rstrip("\r\n"))
        except Exception:
            pass

    def stderr_text(self) -> str:
        with self._stderr_lock:
            return "\n".join(self.stderr_lines)

    def send(self, obj: dict[str, Any]) -> None:
        stdin = self.proc.stdin
        if stdin is None or stdin.closed:
            raise McpEOFError(f"MCP stdin closed; rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 400)}")
        line = json.dumps(obj, separators=(",", ":"), ensure_ascii=False)
        try:
            stdin.write(line + "\n")
            stdin.flush()
        except (BrokenPipeError, OSError, ValueError) as exc:
            raise McpEOFError(
                f"MCP stdin write failed ({exc}); rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 400)}"
            ) from None

    def read_message(self, timeout: float = 20.0) -> dict[str, Any]:
        try:
            raw = self._q.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError(
                f"timed out after {timeout}s waiting for MCP response; rc={self.proc.poll()} "
                f"stderr={snippet(self.stderr_text(), 500)}"
            ) from None
        if raw is None:
            # Give stderr pump thread a brief moment to drain trailing error lines.
            time.sleep(0.05)
            raise McpEOFError(
                f"MCP stdout EOF; rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 700)}"
            )
        if not raw.strip():
            raise AssertionError(f"MCP stdout emitted blank line: {raw!r}")
        try:
            msg = json.loads(raw)
        except Exception as exc:
            raise AssertionError(f"MCP stdout line is not valid JSON ({exc}): {snippet(raw, 300)}") from None
        if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
            raise AssertionError(f"MCP stdout line is not JSON-RPC 2.0: {snippet(raw, 300)}")
        return msg

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        meta: bool = True,
        timeout: float = 20.0,
    ) -> dict[str, Any]:
        with self._id_lock:
            rid = self._next_id
            self._next_id += 1
        p: dict[str, Any] = dict(params) if isinstance(params, dict) else {}
        if meta:
            m = dict(p.get("_meta") or {})
            m.setdefault(META_PROTOCOL_VERSION, MODERN_VERSION)
            m.setdefault(META_CLIENT_CAPABILITIES, {})
            p["_meta"] = m
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": rid, "method": method}
        if p or meta:
            msg["params"] = p
        self.send(msg)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"timed out waiting for MCP response id={rid}; stderr={snippet(self.stderr_text(), 400)}"
                )
            resp = self.read_message(remaining)
            if resp.get("id") == rid and ("result" in resp or "error" in resp):
                return resp

    def call_tool(self, name: str, arguments: dict[str, Any], timeout: float = 20.0) -> dict[str, Any]:
        msg = self.request("tools/call", {"name": name, "arguments": arguments}, timeout=timeout)
        if "error" in msg:
            raise AssertionError(f"tools/call {name} JSON-RPC error: {snippet(json.dumps(msg), 700)}")
        result = msg.get("result")
        if not isinstance(result, dict):
            raise AssertionError(f"tools/call {name} missing result object: {snippet(json.dumps(msg), 500)}")
        if result.get("isError") is True:
            content = result.get("content")
            text = content[0].get("text") if isinstance(content, list) and content and isinstance(content[0], dict) else None
            raise AssertionError(f"tools/call {name} isError=true: {snippet(text or json.dumps(result), 600)}")
        structured = result.get("structuredContent")
        if isinstance(structured, dict):
            return structured
        content = result.get("content")
        if isinstance(content, list) and content and isinstance(content[0], dict):
            try:
                parsed = json.loads(content[0].get("text", ""))
                if isinstance(parsed, dict):
                    return parsed
            except Exception:
                pass
        raise AssertionError(f"tools/call {name} lacks structuredContent: {snippet(json.dumps(result), 500)}")

    def close_stdin(self) -> None:
        stdin = self.proc.stdin
        if stdin is not None and not stdin.closed:
            try:
                stdin.close()
            except Exception:
                pass

    def finish(self, timeout: float = 10.0) -> int:
        self.close_stdin()
        rc = self.proc.wait(timeout=timeout)
        self._t_out.join(timeout=2.0)
        self._t_err.join(timeout=2.0)
        untrack_proc(self.proc)
        for s in (self.proc.stdout, self.proc.stderr):
            if s is not None:
                try:
                    s.close()
                except Exception:
                    pass
        return rc

    def cleanup(self) -> None:
        terminate_proc(self.proc, timeout=3.0)
        untrack_proc(self.proc)


def mcp_tool_text_or_structured(msg_result: dict[str, Any]) -> Any:
    if "structuredContent" in msg_result:
        return msg_result["structuredContent"]
    content = msg_result.get("content") or []
    if content and isinstance(content[0], dict):
        return json.loads(content[0]["text"])
    raise AssertionError(f"unexpected MCP tool result: {snippet(json.dumps(msg_result), 400)}")


# ---------------------------------------------------------------------------
# Node.js helpers (ESM against clients/ts/dist/index.js)
# ---------------------------------------------------------------------------


def run_node(
    script: str,
    *,
    env: dict[str, str] | None = None,
    timeout: float = 30.0,
) -> subprocess.CompletedProcess:
    cmd = ["node", "--input-type=module", "-e", script]
    return subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env or base_env(),
        cwd=str(REPO_ROOT),
        timeout=timeout,
    )


def parse_last_json(stdout: str, label: str = "node") -> Any:
    lines = [ln for ln in (stdout or "").splitlines() if ln.strip()]
    if not lines:
        raise AssertionError(f"{label}: stdout was empty (expected JSON result)")
    try:
        return json.loads(lines[-1])
    except Exception as exc:
        raise AssertionError(
            f"{label}: last stdout line is not JSON ({exc}): {snippet(lines[-1], 500)}"
        ) from None


class NodeSession:
    """Long-lived Node process speaking JSON lines over stdin/stdout."""

    def __init__(self, script: str, *, env: dict[str, str] | None = None) -> None:
        self.proc = subprocess.Popen(
            ["node", "--input-type=module", "-e", script],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            cwd=str(REPO_ROOT),
            env=env or base_env(),
        )
        track_proc(self.proc)
        self._q: queue.Queue[str | None] = queue.Queue()
        self.stderr_text_buf: list[str] = []
        self._t_out = threading.Thread(target=self._pump_out, daemon=True)
        self._t_err = threading.Thread(target=self._pump_err, daemon=True)
        self._t_out.start()
        self._t_err.start()

    def _pump_out(self) -> None:
        try:
            if self.proc.stdout is not None:
                for line in self.proc.stdout:
                    self._q.put(line.rstrip("\r\n"))
        except Exception:
            pass
        finally:
            self._q.put(None)

    def _pump_err(self) -> None:
        try:
            if self.proc.stderr is not None:
                for line in self.proc.stderr:
                    self.stderr_text_buf.append(line.rstrip("\r\n"))
        except Exception:
            pass

    def call(self, payload: dict[str, Any], timeout: float = 20.0) -> Any:
        if self.proc.poll() is not None:
            raise AssertionError(
                f"Node session exited rc={self.proc.returncode}; stderr={snippet(chr(10).join(self.stderr_text_buf), 600)}"
            )
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(payload, separators=(",", ":")) + "\n")
        self.proc.stdin.flush()
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"timed out waiting for Node session response; stderr={snippet(chr(10).join(self.stderr_text_buf), 500)}"
                )
            try:
                line = self._q.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError(f"timed out after {timeout}s waiting for Node session line") from None
            if line is None:
                raise AssertionError(
                    f"Node session stdout closed; rc={self.proc.poll()}; stderr={snippet(chr(10).join(self.stderr_text_buf), 600)}"
                )
            if not line.strip():
                continue
            try:
                return json.loads(line)
            except Exception:
                raise AssertionError(f"Node session emitted non-JSON line: {snippet(line, 400)}")

    def close(self) -> None:
        terminate_proc(self.proc, timeout=3.0)
        untrack_proc(self.proc)


def process_working_set_bytes(pid: int) -> int | None:
    """Return resident working set / RSS in bytes."""
    if os.name == "nt":
        class _PMC(ctypes.Structure):
            _fields_ = [
                ("cb", ctypes.c_uint32),
                ("PageFaultCount", ctypes.c_uint32),
                ("PeakWorkingSetSize", ctypes.c_size_t),
                ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t),
                ("PeakPagefileUsage", ctypes.c_size_t),
            ]

        kernel32 = ctypes.windll.kernel32
        psapi = ctypes.windll.psapi
        kernel32.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
        kernel32.OpenProcess.restype = ctypes.c_void_p
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        psapi.GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.POINTER(_PMC), ctypes.c_uint32]
        psapi.GetProcessMemoryInfo.restype = ctypes.c_int

        handle = kernel32.OpenProcess(0x0400 | 0x0010, False, int(pid))
        if not handle:
            return None
        try:
            counters = _PMC()
            counters.cb = ctypes.sizeof(_PMC)
            if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
                return None
            return int(counters.WorkingSetSize)
        finally:
            kernel32.CloseHandle(handle)
    try:
        text = Path(f"/proc/{int(pid)}/status").read_text(encoding="utf-8", errors="replace")
        for line in text.splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    except Exception:
        pass
    return None
