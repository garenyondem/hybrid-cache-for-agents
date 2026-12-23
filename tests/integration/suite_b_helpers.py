"""Shared helpers for integration suite B (MCP, resilience, concurrency, lifecycle).

Python 3.13 stdlib only. All assertions are derived from docs/v0.1-spec.md and
docs/v0.1-plan.md (section 3.2). Never prints auth tokens: all failure snippets
pass through redact()/snippet().
"""

from __future__ import annotations

import base64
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

REPO_ROOT = Path(__file__).resolve().parents[2]

MODERN_VERSION = "2026-07-28"
LEGACY_VERSION = "2025-11-25"
META_PROTOCOL_VERSION = "io.modelcontextprotocol/protocolVersion"
META_CLIENT_CAPABILITIES = "io.modelcontextprotocol/clientCapabilities"

DAEMON_START_TIMEOUT = 15.0
HTTP_TIMEOUT = 10.0
MCP_READ_TIMEOUT = 15.0
PROCESS_EXIT_TIMEOUT = 10.0

# Loopback HTTP only; ignore any system proxy configuration.
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))

_SECRETS: set[str] = set()


# ---------------------------------------------------------------------------
# Binary resolution, redaction, small utilities
# ---------------------------------------------------------------------------

def default_binary_path() -> Path:
    env = os.environ.get("AGENTCACHE_BIN")
    if env:
        return Path(env).expanduser()
    name = "agentcache.exe" if os.name == "nt" else "agentcache"
    return REPO_ROOT / "target" / "debug" / name


def register_secret(value) -> None:
    if isinstance(value, str) and len(value) >= 8:
        _SECRETS.add(value)


def redact(text) -> str:
    if text is None:
        return ""
    out = text.decode("utf-8", errors="replace") if isinstance(text, (bytes, bytearray)) else str(text)
    out = re.sub(r"(?i)(Bearer\s+)[A-Za-z0-9._~+/=-]+", r"\1[REDACTED]", out)
    for secret in list(_SECRETS):
        if secret and secret in out:
            out = out.replace(secret, "[REDACTED]")
    return out


def snippet(text, limit: int = 600) -> str:
    """Return a compact, sanitized, length-bounded text fragment for failures."""
    if text is None:
        return "<empty>"
    if isinstance(text, (bytes, bytearray)):
        text = bytes(text).decode("utf-8", errors="replace")
    s = redact(str(text)).replace("\r\n", "\n").replace("\r", "\n").strip()
    s = re.sub(r"[ \t]+", " ", s)
    if not s:
        return "<empty>"
    if len(s) > limit:
        return s[:limit] + f"... (+{len(s) - limit} chars)"
    return s


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def unb64(text: str) -> bytes:
    return base64.b64decode(text, validate=True)


def poll_until(predicate, timeout: float, interval: float = 0.05):
    """Call predicate until truthy or timeout. Return the last predicate value."""
    deadline = time.monotonic() + timeout
    last = None
    while True:
        last = predicate()
        if last:
            return last
        if time.monotonic() >= deadline:
            return last
        time.sleep(interval)


def free_dead_port() -> int:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])
    finally:
        sock.close()


def read_file_text(path: Path) -> str:
    try:
        return Path(path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return ""


def read_tail(path: Path, limit: int = 600) -> str:
    text = read_file_text(path)
    if len(text) > limit * 2:
        text = text[-(limit * 2):]
    return snippet(text, limit)


# ---------------------------------------------------------------------------
# Process helpers
# ---------------------------------------------------------------------------

if os.name == "nt":
    import ctypes
    from ctypes import wintypes

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.OpenProcess.restype = wintypes.HANDLE
    _kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    _kernel32.GetExitCodeProcess.restype = wintypes.BOOL
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL
    _PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    _STILL_ACTIVE = 259


def pid_alive(pid: int) -> bool:
    try:
        pid = int(pid)
    except (TypeError, ValueError):
        return False
    if pid <= 0:
        return False
    if os.name == "nt":
        handle = _kernel32.OpenProcess(_PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            return False
        try:
            code = wintypes.DWORD()
            if not _kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return False
            return code.value == _STILL_ACTIVE
        finally:
            _kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False


def force_kill_pid(pid: int) -> None:
    try:
        pid = int(pid)
    except (TypeError, ValueError):
        return
    if pid <= 0:
        return
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(pid), "/F", "/T"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )
        except Exception:
            pass
        return
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def terminate_process(proc: subprocess.Popen, timeout: float = 5.0) -> None:
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
    except Exception:
        pass
    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        proc.kill()
    except Exception:
        pass
    try:
        proc.wait(timeout=timeout)
    except Exception:
        pass


# ---------------------------------------------------------------------------
# HTTP (urllib, stdlib only)
# ---------------------------------------------------------------------------

class TransportError(Exception):
    pass


class HttpResponse:
    def __init__(self, status: int, body: bytes):
        self.status = int(status)
        self.body = body

    @property
    def text(self) -> str:
        return self.body.decode("utf-8", errors="replace")

    def json(self):
        try:
            return json.loads(self.text)
        except Exception:
            return None

    def error_code(self):
        body = self.json()
        if isinstance(body, dict) and isinstance(body.get("error"), dict):
            return body["error"].get("code")
        return None

    def describe(self, limit: int = 500) -> str:
        return snippet(f"HTTP {self.status} body={self.text}", limit)


class Api:
    """Minimal direct HTTP client for the daemon API."""

    def __init__(self, base_url: str, token: str | None = None, timeout: float = HTTP_TIMEOUT):
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.timeout = timeout
        if token:
            register_secret(token)

    def request(self, method: str, path: str, body=None, timeout: float | None = None, auth: bool = True) -> HttpResponse:
        data = None
        headers = {"Accept": "application/json"}
        if body is not None:
            data = json.dumps(body, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if auth and self.token is not None:
            headers["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(self.base_url + path, data=data, headers=headers, method=method)
        try:
            with _OPENER.open(req, timeout=self.timeout if timeout is None else timeout) as resp:
                return HttpResponse(resp.status, resp.read())
        except urllib.error.HTTPError as exc:
            try:
                raw = exc.read()
            except Exception:
                raw = b""
            return HttpResponse(exc.code, raw)
        except Exception as exc:  # URLError, OSError, TimeoutError, http.client errors
            raise TransportError(f"{method} {path} failed: {snippet(str(exc), 200)}") from None

    def get(self, path: str, **kw) -> HttpResponse:
        return self.request("GET", path, None, **kw)

    def post(self, path: str, body=None, **kw) -> HttpResponse:
        return self.request("POST", path, {} if body is None else body, **kw)


def fetch_health(base_url: str, timeout: float = 2.0):
    """GET <url>/health without auth. Return (status, body) or (None, None)."""
    try:
        req = urllib.request.Request(str(base_url).rstrip("/") + "/health", method="GET")
        with _OPENER.open(req, timeout=timeout) as resp:
            raw = resp.read()
            return resp.status, json.loads(raw.decode("utf-8"))
    except urllib.error.HTTPError as exc:
        try:
            body = json.loads(exc.read().decode("utf-8"))
        except Exception:
            body = None
        return exc.code, body
    except Exception:
        return None, None


# ---------------------------------------------------------------------------
# Discovery + daemon process management
# ---------------------------------------------------------------------------

def discovery_path(home) -> Path:
    return Path(home) / "daemon.json"


def read_discovery(home) -> dict:
    data = json.loads(discovery_path(home).read_text(encoding="utf-8"))
    if isinstance(data, dict):
        register_secret(data.get("token"))
    return data


class DaemonStartError(RuntimeError):
    pass


class Daemon:
    """A real `agentcache serve --home <home>` subprocess."""

    def __init__(self, binary, home, proc, log_dir, stdout_path: Path, stderr_path: Path, token_override=None):
        self.binary = Path(binary)
        self.home = Path(home)
        self.proc = proc
        self.log_dir = Path(log_dir)
        self.stdout_path = stdout_path
        self.stderr_path = stderr_path
        self.token_override = token_override
        self.discovery: dict = {}
        self.url: str | None = None
        self.token: str | None = token_override
        self._cleaned = False

    @classmethod
    def start(cls, binary, home, config: dict | None = None, token: str | None = None,
              log_dir=None, timeout: float = DAEMON_START_TIMEOUT) -> "Daemon":
        home = Path(home)
        home.mkdir(parents=True, exist_ok=True)
        if log_dir is None:
            log_dir = home.parent / "logs"
        log_dir = Path(log_dir)
        log_dir.mkdir(parents=True, exist_ok=True)
        tag = secrets.token_hex(4)
        cmd = [str(binary), "serve", "--home", str(home)]
        if config is not None:
            cfg_path = log_dir / f"config-{tag}.json"
            cfg_path.write_text(json.dumps(config), encoding="utf-8")
            cmd += ["--config", str(cfg_path)]
        out_path = log_dir / f"daemon-{tag}.stdout.log"
        err_path = log_dir / f"daemon-{tag}.stderr.log"
        with open(out_path, "wb") as out_f, open(err_path, "wb") as err_f:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=out_f,
                stderr=err_f,
                cwd=str(REPO_ROOT),
            )
        daemon = cls(binary, home, proc, log_dir, out_path, err_path, token_override=token)
        try:
            daemon._wait_ready(timeout)
        except Exception:
            daemon.cleanup()
            raise
        return daemon

    def _wait_ready(self, timeout: float) -> None:
        deadline = time.monotonic() + timeout
        last_discovery = "<missing>"
        while True:
            if self.proc.poll() is not None:
                raise DaemonStartError(
                    f"daemon exited early rc={self.proc.returncode}; "
                    f"stderr={self.stderr_tail()}; discovery={last_discovery}"
                )
            try:
                disc = read_discovery(self.home)
            except Exception:
                disc = None
            if isinstance(disc, dict):
                last_discovery = snippet(json.dumps(disc), 400)
                url = disc.get("url")
                pid = disc.get("pid")
                if (
                    disc.get("version") == 1
                    and isinstance(url, str)
                    and url.startswith("http://127.0.0.1:")
                    and isinstance(disc.get("port"), int)
                    and pid == self.proc.pid
                ):
                    status, body = fetch_health(url, timeout=1.0)
                    if (
                        status == 200
                        and isinstance(body, dict)
                        and body.get("status") == "ok"
                        and body.get("name") == "agentcache"
                        and body.get("protocol") == 1
                    ):
                        self.discovery = disc
                        self.url = url.rstrip("/")
                        self.token = disc.get("token") or self.token_override
                        if self.token:
                            register_secret(self.token)
                        return
            if time.monotonic() >= deadline:
                raise DaemonStartError(
                    f"daemon not ready within {timeout}s (pid={self.proc.pid}); "
                    f"stderr={self.stderr_tail()}; discovery={last_discovery}"
                )
            time.sleep(0.05)

    def refresh(self) -> dict:
        disc = read_discovery(self.home)
        self.discovery = disc
        self.url = str(disc["url"]).rstrip("/")
        self.token = disc.get("token") or self.token_override
        return disc

    def api(self) -> Api:
        if not self.url:
            self.refresh()
        return Api(self.url, self.token)

    def get(self, path: str, **kw) -> HttpResponse:
        return self.api().get(path, **kw)

    def post(self, path: str, body=None, **kw) -> HttpResponse:
        return self.api().post(path, body, **kw)

    def stats(self) -> dict:
        resp = self.get("/v1/stats")
        if resp.status != 200:
            raise AssertionError(f"GET /v1/stats failed: {resp.describe()}")
        body = resp.json()
        if not isinstance(body, dict):
            raise AssertionError(f"GET /v1/stats returned non-object: {resp.describe()}")
        return body

    def health(self):
        return fetch_health(self.url or "", timeout=2.0)

    def wait_exit(self, timeout: float = PROCESS_EXIT_TIMEOUT):
        try:
            return self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return None

    def graceful_shutdown(self, timeout: float = PROCESS_EXIT_TIMEOUT):
        if self.proc.poll() is not None:
            return self.proc.poll()
        try:
            self.post("/v1/admin/shutdown", {}, timeout=5.0)
        except TransportError:
            pass
        return self.wait_exit(timeout)

    def stderr_tail(self, limit: int = 600) -> str:
        return read_tail(self.stderr_path, limit)

    def stdout_tail(self, limit: int = 600) -> str:
        return read_tail(self.stdout_path, limit)

    def cleanup(self) -> None:
        if self._cleaned:
            return
        self._cleaned = True
        if self.proc.poll() is None:
            terminate_process(self.proc, timeout=5.0)


def stop_external_daemon(home, timeout: float = 10.0) -> None:
    """Stop a daemon that was auto-started by `agentcache mcp` (not our child)."""
    home = Path(home)
    disc = {}
    try:
        if discovery_path(home).exists():
            disc = read_discovery(home)
    except Exception:
        disc = {}
    token = disc.get("token") if isinstance(disc, dict) else None
    url = disc.get("url") if isinstance(disc, dict) else None
    pid = disc.get("pid") if isinstance(disc, dict) else None
    if url and token:
        try:
            Api(url, token, timeout=3.0).post("/v1/admin/shutdown", {})
        except Exception:
            pass
    deadline = time.monotonic() + timeout
    if isinstance(pid, int) and pid > 0:
        while time.monotonic() < deadline and pid_alive(pid):
            time.sleep(0.05)
        if pid_alive(pid):
            force_kill_pid(pid)
    # Give a killed process a moment to disappear.
    if isinstance(pid, int) and pid > 0:
        poll_until(lambda: not pid_alive(pid), timeout=3.0, interval=0.05)


# ---------------------------------------------------------------------------
# Disk / corruption helpers
# ---------------------------------------------------------------------------

def cache_dir_for(home) -> Path:
    return Path(home) / "cache"


def find_blob_files(home) -> list[Path]:
    root = Path(home) / "cache" / "blobs"
    if not root.is_dir():
        return []
    return sorted(p.resolve() for p in root.rglob("*") if p.is_file())


def corrupt_file_bytes(path, count: int = 8) -> None:
    path = Path(path)
    data = bytearray(path.read_bytes())
    if not data:
        raise RuntimeError(f"cannot corrupt empty file: {path}")
    start = max(0, len(data) // 2 - count // 2)
    for i in range(count):
        idx = (start + i) % len(data)
        data[idx] ^= 0xFF
    path.write_bytes(bytes(data))


def truncate_file(path, fraction: float = 0.5) -> None:
    path = Path(path)
    data = path.read_bytes()
    if len(data) <= 2:
        path.write_bytes(b"")
        return
    new_len = max(1, int(len(data) * fraction))
    path.write_bytes(data[:new_len])


class InlineCorruptionError(RuntimeError):
    pass


def _quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def _flip_bytes_at(val: bytes, idx: int, count: int) -> bytes:
    data = bytearray(val)
    for i in range(count):
        if idx + i < len(data):
            data[idx + i] ^= 0xFF
    return bytes(data)


def _flip_b64_like(val, idx: int, length: int, is_text: bool):
    alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    for pos in range(idx, min(idx + length, len(val))):
        ch = val[pos]
        if ch == "=" or ch == 61:
            continue
        replacement = "A" if ch not in ("A", 65) else "B"
        if is_text:
            return val[:pos] + replacement + val[pos + 1:]
        return val[:pos] + replacement.encode("ascii") + val[pos + 1:]
    # No non-padding character inside the region: flip the first character.
    if is_text:
        return ("B" if val[idx] != "B" else "C") + val[idx + 1:]
    return (b"B" if val[idx:idx + 1] != b"B" else b"C") + val[idx + 1:]


def corrupt_inline_sqlite_value(db_path, marker_text: str) -> str:
    """Find the SQLite cell that stores marker_text and corrupt it in place.

    Schema-agnostic: scans every user table and every blob/text column.
    Returns "table.column" on success; raises InlineCorruptionError otherwise.
    """
    db_path = Path(db_path)
    marker = marker_text.encode("utf-8")
    # For base64-encoded inline values, search for an aligned prefix (multiple of 3 bytes).
    b64_prefix_len = max(3, (min(len(marker), 24) // 3) * 3)
    marker_b64 = base64.b64encode(marker[:b64_prefix_len])
    marker_b64_text = marker_b64.decode("ascii")
    diag: list[str] = []
    conn = sqlite3.connect(str(db_path), timeout=10.0)
    try:
        tables = [
            r[0]
            for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
        ]
        if not tables:
            raise InlineCorruptionError(f"SQLite database {db_path} has no user tables")
        for table in tables:
            qt = _quote_ident(table)
            try:
                cols = [r[1] for r in conn.execute(f"PRAGMA table_info({qt})")]
            except sqlite3.Error as exc:
                diag.append(f"{table}: table_info failed ({exc})")
                continue
            for col in cols:
                qc = _quote_ident(col)
                try:
                    rows = conn.execute(
                        f"SELECT {qc} FROM {qt} WHERE typeof({qc}) IN ('blob','text')"
                    ).fetchall()
                except sqlite3.Error as exc:
                    diag.append(f"{table}.{col}: select failed ({exc})")
                    continue
                for (val,) in rows:
                    if val is None:
                        continue
                    new_val = None
                    if isinstance(val, bytes):
                        if marker in val:
                            idx = val.index(marker)
                            new_val = _flip_bytes_at(val, idx, min(8, len(marker)))
                        elif marker_b64 in val:
                            idx = val.index(marker_b64)
                            new_val = _flip_b64_like(val, idx, len(marker_b64), is_text=False)
                    elif isinstance(val, str):
                        if marker_text in val:
                            idx = val.index(marker_text)
                            flipped = ("X" if marker_text[0] != "X" else "Y") + marker_text[1:]
                            new_val = val[:idx] + flipped + val[idx + len(marker_text):]
                        elif marker_b64_text in val:
                            idx = val.index(marker_b64_text)
                            new_val = _flip_b64_like(val, idx, len(marker_b64_text), is_text=True)
                    if new_val is None or new_val == val:
                        continue
                    cur = conn.execute(f"UPDATE {qt} SET {qc} = ? WHERE {qc} = ?", (new_val, val))
                    changed = cur.rowcount
                    conn.commit()
                    try:
                        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
                    except sqlite3.Error:
                        pass
                    if changed < 1:
                        raise InlineCorruptionError(
                            f"found marker in {table}.{col} but UPDATE changed 0 rows"
                        )
                    return f"{table}.{col}"
        detail = "; ".join(diag) if diag else ", ".join(tables)
        raise InlineCorruptionError(
            f"no inline SQLite value containing the test marker was found in {db_path}; scanned: {detail}"
        )
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Worker batch launcher
# ---------------------------------------------------------------------------

WORKER_SCRIPT = Path(__file__).resolve().with_name("suite_b_worker.py")


def run_worker_batch(home, mode: str, arg_dicts: list[dict], timeout: float = 60.0) -> list[dict]:
    """Spawn one independent Python process per arg dict and collect results."""
    run_dir = Path(tempfile.mkdtemp(prefix="suite-b-workers-"))
    try:
        procs: list[tuple[subprocess.Popen, Path]] = []
        env = dict(os.environ)
        env["PYTHONIOENCODING"] = "utf-8"
        for i, args in enumerate(arg_dicts):
            args_path = run_dir / f"args-{i}.json"
            result_path = run_dir / f"result-{i}.json"
            spec = {"home": str(home), "mode": mode}
            spec.update(args)
            args_path.write_text(json.dumps(spec), encoding="utf-8")
            proc = subprocess.Popen(
                [sys.executable, str(WORKER_SCRIPT), str(args_path), str(result_path)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=env,
                cwd=str(WORKER_SCRIPT.parent),
            )
            procs.append((proc, result_path))
        deadline = time.monotonic() + timeout
        outputs: list[dict] = []
        for proc, result_path in procs:
            remaining = max(0.1, deadline - time.monotonic())
            try:
                out, err = proc.communicate(timeout=remaining)
            except subprocess.TimeoutExpired:
                for other, _ in procs:
                    if other.poll() is None:
                        try:
                            other.kill()
                        except Exception:
                            pass
                for other, _ in procs:
                    try:
                        other.wait(timeout=5)
                    except Exception:
                        pass
                raise AssertionError(f"worker mode={mode!r} did not finish within {timeout}s")
            result = None
            if result_path.exists():
                try:
                    result = json.loads(result_path.read_text(encoding="utf-8"))
                except Exception as exc:
                    result = {"_parse_error": str(exc)}
            outputs.append({"rc": proc.returncode, "stdout": out, "stderr": err, "result": result})
        return outputs
    finally:
        shutil.rmtree(str(run_dir), ignore_errors=True)


# ---------------------------------------------------------------------------
# MCP stdio session
# ---------------------------------------------------------------------------

_EOF = object()


class McpClosed(Exception):
    pass


class McpProtocolError(AssertionError):
    pass


class McpSession:
    """Newline-delimited JSON-RPC 2.0 client over `agentcache mcp` stdio."""

    def __init__(self, binary, home=None, url: str | None = None, token: str | None = None):
        cmd = [str(binary), "mcp"]
        if home is not None:
            cmd += ["--home", str(home)]
        if url:
            cmd += ["--url", url]
        if token:
            cmd += ["--token", token]
            register_secret(token)
        env = dict(os.environ)
        env["PYTHONIOENCODING"] = "utf-8"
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
            env=env,
        )
        self._q: queue.Queue = queue.Queue()
        self.raw_lines: list[str] = []
        self.received_messages: list[dict] = []
        self.stderr_lines: list[str] = []
        self.server_notifications: list[dict] = []
        self.stray_responses: list[dict] = []
        self._next_id = 1
        self.finished = False
        self._stdout_thread = threading.Thread(target=self._pump_stdout, daemon=True)
        self._stderr_thread = threading.Thread(target=self._pump_stderr, daemon=True)
        self._stdout_thread.start()
        self._stderr_thread.start()

    def _pump_stdout(self) -> None:
        try:
            stream = self.proc.stdout
            if stream is not None:
                for line in stream:
                    self._q.put(line.rstrip("\r\n"))
        except Exception:
            pass
        finally:
            self._q.put(_EOF)

    def _pump_stderr(self) -> None:
        try:
            stream = self.proc.stderr
            if stream is not None:
                for line in stream:
                    if len(self.stderr_lines) < 500:
                        self.stderr_lines.append(line.rstrip("\r\n"))
        except Exception:
            pass

    def stderr_text(self) -> str:
        return "\n".join(self.stderr_lines)

    def send(self, obj: dict) -> None:
        stdin = self.proc.stdin
        if stdin is None or stdin.closed:
            raise McpClosed(f"MCP stdin is closed; stderr={snippet(self.stderr_text(), 300)}")
        line = json.dumps(obj, separators=(",", ":"), ensure_ascii=False)
        if "\n" in line or "\r" in line:
            raise ValueError("JSON-RPC message must be one line")
        try:
            stdin.write(line + "\n")
            stdin.flush()
        except (BrokenPipeError, OSError, ValueError) as exc:
            raise McpClosed(
                f"MCP stdin write failed ({exc}); rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 300)}"
            ) from None

    def _parse_line(self, raw: str) -> dict:
        raw = raw.rstrip("\r\n")
        if "\n" in raw or "\r" in raw:
            raise McpProtocolError(f"MCP stdout line contains embedded newline: {snippet(raw, 300)}")
        if not raw.strip():
            raise McpProtocolError("MCP server wrote a blank line to stdout")
        try:
            msg = json.loads(raw)
        except Exception as exc:
            raise McpProtocolError(f"MCP stdout line is not valid JSON ({exc}): {snippet(raw, 300)}")
        if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
            raise McpProtocolError(f"MCP stdout line is not a JSON-RPC 2.0 object: {snippet(raw, 300)}")
        has_result = "result" in msg
        has_error = "error" in msg
        has_method = "method" in msg
        if has_result and has_error:
            raise McpProtocolError(f"JSON-RPC message has both result and error: {snippet(raw, 300)}")
        if not (has_result or has_error or has_method):
            raise McpProtocolError(f"JSON-RPC message has neither result/error nor method: {snippet(raw, 300)}")
        return msg

    def read_message(self, timeout: float = MCP_READ_TIMEOUT) -> dict:
        try:
            raw = self._q.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError(
                f"timed out after {timeout}s waiting for MCP message; "
                f"rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 400)}"
            ) from None
        if raw is _EOF:
            raise McpClosed(
                f"MCP stdout closed; rc={self.proc.poll()} stderr={snippet(self.stderr_text(), 400)}"
            )
        self.raw_lines.append(raw)
        msg = self._parse_line(raw)
        self.received_messages.append(msg)
        return msg

    def _await_response(self, rid, timeout: float) -> dict:
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"timed out waiting for response id={rid}; stderr={snippet(self.stderr_text(), 400)}"
                )
            msg = self.read_message(remaining)
            if "method" in msg and "id" not in msg:
                self.server_notifications.append(msg)
                continue
            is_response = ("result" in msg) or ("error" in msg)
            if is_response and msg.get("id") == rid:
                return msg
            self.stray_responses.append(msg)

    def request(self, method: str, params=None, *, meta: bool = True, version: str = MODERN_VERSION,
                rid=None, timeout: float = MCP_READ_TIMEOUT) -> dict:
        if rid is None:
            rid = self._next_id
            self._next_id += 1
        else:
            self._next_id = max(self._next_id, rid + 1)
        p = dict(params) if isinstance(params, dict) else {}
        if meta:
            m = dict(p.get("_meta") or {})
            m.setdefault(META_PROTOCOL_VERSION, version)
            m.setdefault(META_CLIENT_CAPABILITIES, {})
            p["_meta"] = m
        msg = {"jsonrpc": "2.0", "id": rid, "method": method}
        if p:
            msg["params"] = p
        self.send(msg)
        return self._await_response(rid, timeout)

    def legacy_request(self, method: str, params=None, *, rid=None, timeout: float = MCP_READ_TIMEOUT) -> dict:
        return self.request(method, params, meta=False, rid=rid, timeout=timeout)

    def notify(self, method: str, params=None) -> None:
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.send(msg)

    def close_stdin(self) -> None:
        stdin = self.proc.stdin
        if stdin is not None and not stdin.closed:
            try:
                stdin.close()
            except Exception:
                pass

    def _drain_stdout(self) -> None:
        while True:
            try:
                raw = self._q.get_nowait()
            except queue.Empty:
                return
            if raw is _EOF:
                return
            self.raw_lines.append(raw)

    def assert_protocol_clean(self) -> None:
        for raw in self.raw_lines:
            self._parse_line(raw)

    def finish(self, timeout: float = PROCESS_EXIT_TIMEOUT) -> int:
        """Close stdin, require prompt exit, validate every stdout line."""
        self.close_stdin()
        try:
            rc = self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.close()
            raise AssertionError(
                f"MCP server did not exit within {timeout}s after stdin closed; "
                f"stderr={snippet(self.stderr_text(), 400)}"
            )
        self.finished = True
        self._stdout_thread.join(timeout=2.0)
        self._stderr_thread.join(timeout=1.0)
        self._drain_stdout()
        self.assert_protocol_clean()
        return rc

    def close(self) -> None:
        if self.proc.poll() is None:
            self.close_stdin()
            try:
                self.proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                terminate_process(self.proc, timeout=3.0)
        for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                if stream is not None and not stream.closed:
                    stream.close()
            except Exception:
                pass
