"""Helper layer for AgentCache integration suite A (Python stdlib only).

All assertions in suite A come from docs/v0.1-spec.md and docs/v0.1-plan.md
section 3.1. This module contains process management, temporary homes, HTTP
helpers and small redaction utilities. It never logs bearer tokens.
"""

from __future__ import annotations

import base64
import hashlib
import http.client
import inspect
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
TS_DRIVER = HERE / "suite_a_ts_driver.mjs"
TS_RESULT_MARKER = "__SUITE_A_TS_RESULT__"

DEFAULT_BINARY = REPO_ROOT / "target" / "debug" / (
    "agentcache.exe" if os.name == "nt" else "agentcache"
)

REDACTED = "[REDACTED]"
MISSING = object()
USE_DEFAULT_TOKEN = object()

MAX_TTL_MS = 7 * 24 * 60 * 60 * 1000  # 604_800_000, spec 3.3
MAX_STALE_MS = 24 * 60 * 60 * 1000  # 86_400_000, spec 3.3
DEFAULT_MAX_ENTRY_BYTES = 16 * 1024 * 1024

_BEARER_RE = re.compile(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]+")
_SENSITIVE_KEYS = {"token", "authorization", "password", "secret", "api_key", "apikey"}


# ---------------------------------------------------------------------------
# Binary discovery / preflight
# ---------------------------------------------------------------------------

def resolve_binary() -> Path:
    env = os.environ.get("AGENTCACHE_BIN", "").strip()
    if env:
        return Path(env).expanduser()
    return DEFAULT_BINARY


def binary_missing_message(binary: Path) -> str:
    return (
        f"agentcache binary not built: {binary} does not exist. "
        "Build it first (for example: cargo build --workspace) or set "
        "AGENTCACHE_BIN to the agentcache executable."
    )


# ---------------------------------------------------------------------------
# Small utilities
# ---------------------------------------------------------------------------

def now_ms() -> int:
    return int(time.time() * 1000)


def b64e(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def b64d(data: str) -> bytes:
    return base64.b64decode(data, validate=True)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def unique_name(prefix: str = "suitea") -> str:
    return f"{prefix}.{uuid.uuid4().hex[:14]}"


def hex_token() -> str:
    return secrets.token_hex(32)


def wait_until(predicate, timeout: float, interval: float = 0.05) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if predicate():
                return True
        except Exception:
            pass
        time.sleep(interval)
    try:
        return bool(predicate())
    except Exception:
        return False


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def rule(title: str) -> None:
    print(f"\n--- {title} ---", flush=True)


# ---------------------------------------------------------------------------
# Redaction and diagnostics
# ---------------------------------------------------------------------------

def redact_text(text: Any, secrets_: list[str] | None = None) -> str:
    if text is None:
        return ""
    out = str(text)
    for secret in secrets_ or []:
        if secret:
            out = out.replace(str(secret), REDACTED)
    out = _BEARER_RE.sub(lambda m: m.group(1) + REDACTED, out)
    return out


def redact_obj(obj: Any) -> Any:
    if isinstance(obj, dict):
        out: dict[Any, Any] = {}
        for key, value in obj.items():
            low = str(key).lower()
            if low in _SENSITIVE_KEYS:
                out[key] = REDACTED
            elif low in ("value", "bytes") and isinstance(value, (str, bytes)):
                out[key] = f"<redacted {len(value)} chars>"
            else:
                out[key] = redact_obj(value)
        return out
    if isinstance(obj, (list, tuple)):
        return [redact_obj(item) for item in obj]
    if isinstance(obj, str):
        return redact_text(obj)
    return obj


def collect_secrets(obj: Any, out: list[str]) -> None:
    """Collect token-like strings from a config dict so diagnostics can redact them."""
    if isinstance(obj, dict):
        for key, value in obj.items():
            low = str(key).lower()
            if low in _SENSITIVE_KEYS and isinstance(value, str):
                out.append(value)
            elif low == "keys" and isinstance(value, dict):
                for key_value in value.values():
                    if isinstance(key_value, str):
                        out.append(key_value)
            else:
                collect_secrets(value, out)
    elif isinstance(obj, list):
        for item in obj:
            collect_secrets(item, out)


def describe_proc(proc, secrets_: list[str] | None = None, limit: int = 1600) -> str:
    stdout = redact_text(proc.stdout or "", secrets_)[-limit:]
    stderr = redact_text(proc.stderr or "", secrets_)[-limit:]
    return f"exit={proc.returncode}\nstdout: {stdout}\nstderr: {stderr}"


def base_env(
    extra: dict[str, str] | None = None,
    *,
    home: Path | None = None,
    token: str | None = None,
) -> dict[str, str]:
    env = os.environ.copy()
    for key in ("AGENTCACHE_TOKEN", "AGENTCACHE_HOME"):
        env.pop(key, None)
    env["NO_COLOR"] = "1"
    if home is not None:
        env["AGENTCACHE_HOME"] = str(home)
    if token is not None:
        env["AGENTCACHE_TOKEN"] = token
    if extra:
        for key, value in extra.items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = str(value)
    return env


# ---------------------------------------------------------------------------
# HTTP response wrapper
# ---------------------------------------------------------------------------

@dataclass
class HttpResponse:
    status: int
    headers: dict[str, str]
    text: str
    json: Any = None
    secrets: list[str] = field(default_factory=list)

    def describe(self, extra_secrets: list[str] | None = None, limit: int = 1800) -> str:
        secs = list(self.secrets) + list(extra_secrets or [])
        if self.json is not None:
            body = json.dumps(redact_obj(self.json), ensure_ascii=False)
        else:
            body = redact_text(self.text, secs)
        body = redact_text(body, secs)
        if len(body) > limit:
            body = body[:limit] + "...<truncated>"
        return f"HTTP {self.status} body={body}"


class TransportError(AssertionError):
    """Raised when the HTTP exchange itself fails (connection reset, timeout, ...)."""


# ---------------------------------------------------------------------------
# Daemon process
# ---------------------------------------------------------------------------

class Daemon:
    """A real `agentcache serve` subprocess bound to loopback with a temporary home."""

    def __init__(
        self,
        binary: Path,
        home: Path,
        *,
        config: dict | None = None,
        port: int | None = None,
        admin_token: str | None = None,
        label: str = "daemon",
        env_extra: dict[str, str] | None = None,
        use_home_flag: bool = True,
    ) -> None:
        self.binary = Path(binary)
        self.home = Path(home)
        self.config = config
        self.port_arg = port
        self.admin_token = admin_token
        self.env_extra = dict(env_extra or {})
        self.label = label
        self.use_home_flag = use_home_flag
        self.token: str | None = None
        self.discovery: dict | None = None
        self.url: str | None = None
        self.port: int | None = None
        self.proc: subprocess.Popen | None = None
        self._out_path = self.home.parent / f"{self.home.name}.{label}.out.log"
        self._err_path = self.home.parent / f"{self.home.name}.{label}.err.log"
        self._secrets: list[str] = []
        if admin_token:
            self._secrets.append(admin_token)
        if config is not None:
            collect_secrets(config, self._secrets)

    # -- secrets ---------------------------------------------------------
    @property
    def secrets(self) -> list[str]:
        out = list(self._secrets)
        if self.token and self.token not in out:
            out.append(self.token)
        if self.admin_token and self.admin_token not in out:
            out.append(self.admin_token)
        return out

    # -- lifecycle -------------------------------------------------------
    def start(self, timeout: float = 25.0) -> "Daemon":
        self.home.mkdir(parents=True, exist_ok=True)
        args = [str(self.binary), "serve"]
        if self.use_home_flag:
            args += ["--home", str(self.home)]
        if self.config is not None:
            config_path = self.home / "suite_a_config.json"
            config_path.write_text(json.dumps(self.config, indent=2), encoding="utf-8")
            args += ["--config", str(config_path)]
        if self.port_arg is not None:
            args += ["--port", str(self.port_arg)]
        env = base_env(self.env_extra, home=self.home)
        out_fh = open(self._out_path, "wb")
        err_fh = open(self._err_path, "wb")
        try:
            self.proc = subprocess.Popen(
                args,
                cwd=str(REPO_ROOT),
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=out_fh,
                stderr=err_fh,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
        finally:
            out_fh.close()
            err_fh.close()

        deadline = time.monotonic() + timeout
        disc_path = self.home / "daemon.json"
        last_problem = "daemon.json not found"
        while time.monotonic() < deadline:
            rc = self.proc.poll()
            if rc is not None:
                raise AssertionError(
                    f"daemon exited early with code {rc} while waiting for health.\n{self.diagnostics()}"
                )
            if disc_path.is_file():
                try:
                    data = json.loads(disc_path.read_text(encoding="utf-8"))
                    url = str(data["url"])
                    port = int(data["port"])
                    token = data.get("token")
                    if token:
                        if str(token) not in self._secrets:
                            self._secrets.append(str(token))
                    host_part = url.split("://", 1)[-1]
                    host = host_part.split(":", 1)[0]
                    conn = http.client.HTTPConnection(host or "127.0.0.1", port, timeout=2.0)
                    try:
                        conn.request("GET", "/health")
                        resp = conn.getresponse()
                        body = resp.read()
                        if resp.status == 200 and json.loads(body.decode("utf-8")).get("status") == "ok":
                            self.discovery = data
                            self.url = url
                            self.port = port
                            self.token = token
                            if self.admin_token is None and isinstance(token, str):
                                self.admin_token = token
                            return self
                        last_problem = f"/health returned HTTP {resp.status}"
                    finally:
                        conn.close()
                except Exception as exc:  # discovery file still being written, etc.
                    last_problem = f"discovery/health not ready: {type(exc).__name__}: {redact_text(exc, self._secrets)}"
            time.sleep(0.05)

        self.kill()
        raise AssertionError(
            f"daemon did not become healthy within {timeout}s ({last_problem}).\n{self.diagnostics()}"
        )

    def wait_exit(self, timeout: float) -> bool:
        if self.proc is None:
            return True
        if self.proc.poll() is not None:
            return True
        try:
            self.proc.wait(timeout=timeout)
            return True
        except subprocess.TimeoutExpired:
            return False

    def is_running(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def kill(self) -> None:
        if self.proc is None:
            return
        if self.proc.poll() is None:
            try:
                self.proc.terminate()
            except Exception:
                pass
            if not self.wait_exit(2.0):
                try:
                    self.proc.kill()
                except Exception:
                    pass
                self.wait_exit(3.0)

    def shutdown_admin(self, timeout: float = 10.0) -> HttpResponse:
        if not self.admin_token:
            raise AssertionError("no admin token configured for this daemon")
        return self.request("POST", "/v1/admin/shutdown", {}, token=self.admin_token, timeout=timeout)

    def stop(self, graceful: bool = True, timeout: float = 10.0) -> None:
        if self.proc is None:
            return
        if self.proc.poll() is not None:
            return
        if graceful and self.admin_token:
            sent = False
            try:
                resp = self.request("POST", "/v1/admin/shutdown", {}, token=self.admin_token, timeout=3.0)
                sent = resp.status == 200
            except Exception:
                sent = False
            if sent and self.wait_exit(timeout):
                return
        try:
            self.proc.terminate()
        except Exception:
            pass
        if not self.wait_exit(3.0):
            try:
                self.proc.kill()
            except Exception:
                pass
            self.wait_exit(3.0)

    def diagnostics(self, tail: int = 4000) -> str:
        parts = [f"exit_code={self.proc.poll() if self.proc is not None else None}", f"home={self.home}"]
        for name, path in (("stdout", self._out_path), ("stderr", self._err_path)):
            try:
                text = path.read_text(encoding="utf-8", errors="replace")[-tail:]
            except OSError:
                text = "<no log>"
            parts.append(f"{name} tail:\n{redact_text(text, self.secrets)}")
        return "\n".join(parts)

    # -- HTTP ------------------------------------------------------------
    def request(
        self,
        method: str,
        path: str,
        body: Any = None,
        *,
        token: Any = USE_DEFAULT_TOKEN,
        timeout: float = 10.0,
        raw_body: bytes | str | None = None,
        headers: dict[str, str] | None = None,
    ) -> HttpResponse:
        if self.port is None:
            raise AssertionError("daemon is not started")
        hdrs: dict[str, str] = {"Accept": "application/json"}
        data: bytes | None = None
        if raw_body is not None:
            data = raw_body if isinstance(raw_body, bytes) else raw_body.encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        elif body is not None:
            data = json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        tok = self.token if token is USE_DEFAULT_TOKEN else token
        if tok is not None:
            hdrs["Authorization"] = f"Bearer {tok}"
        if headers:
            for key, value in headers.items():
                if value is None:
                    hdrs.pop(key, None)
                else:
                    hdrs[key] = value
        conn = http.client.HTTPConnection("127.0.0.1", int(self.port), timeout=timeout)
        try:
            conn.request(method, path, body=data, headers=hdrs)
            raw_resp = conn.getresponse()
            raw = raw_resp.read()
            status = raw_resp.status
            resp_headers = {k.lower(): v for k, v in raw_resp.getheaders()}
        except Exception as exc:
            raise TransportError(
                f"HTTP {method} {path} failed: {type(exc).__name__}: {redact_text(exc, self.secrets)}"
            ) from None
        finally:
            conn.close()
        text = raw.decode("utf-8", errors="replace")
        parsed: Any = None
        if text.strip():
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError:
                parsed = None
        return HttpResponse(status, resp_headers, text, parsed, list(self.secrets))


def start_daemon_for_cleanup(case, *args, **kwargs) -> Daemon:
    """Create and start a Daemon, registering its cleanup on a unittest.TestCase."""
    daemon = Daemon(*args, **kwargs)
    case.addCleanup(daemon.stop, False)
    daemon.start()
    return daemon


# ---------------------------------------------------------------------------
# CLI runner
# ---------------------------------------------------------------------------

def run_cli(
    binary: Path,
    args: list[str],
    *,
    home: Path | None = None,
    use_home_env: bool = True,
    token: str | None = None,
    env_extra: dict[str, str] | None = None,
    timeout: float = 25.0,
) -> subprocess.CompletedProcess:
    env = base_env(env_extra, home=home if use_home_env else None, token=token)
    cmd = [str(binary), *args]
    try:
        return subprocess.run(
            cmd,
            cwd=str(REPO_ROOT),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
    except subprocess.TimeoutExpired as exc:
        raise AssertionError(
            f"CLI command timed out after {timeout}s: agentcache {' '.join(args)}"
        ) from exc


# ---------------------------------------------------------------------------
# Python client adapters (spec section 6)
# ---------------------------------------------------------------------------

def python_client_paths() -> list[Path]:
    return [REPO_ROOT / "clients" / "python" / "src", REPO_ROOT / "clients" / "python"]


def import_python_agentcache():
    for path in python_client_paths():
        if path.is_dir() and str(path) not in sys.path:
            sys.path.insert(0, str(path))
    try:
        import agentcache  # type: ignore
    except Exception as exc:
        raise AssertionError(
            "Python client layout mismatch: package `agentcache` could not be imported. "
            f"Looked on sys.path entries from {[str(p) for p in python_client_paths()]} "
            "(spec section 2/6: clients/python with package `agentcache`). "
            f"Import error: {type(exc).__name__}: {exc}"
        ) from exc
    return agentcache


def python_client_symbols():
    module = import_python_agentcache()

    def find(name: str):
        obj = getattr(module, name, None)
        if obj is not None:
            return obj
        client_mod = sys.modules.get("agentcache.client")
        if client_mod is not None:
            return getattr(client_mod, name, None)
        return None

    cache_client = find("CacheClient")
    if cache_client is None:
        raise AssertionError(
            "Python client package `agentcache` does not export CacheClient (spec section 6). "
            f"Available names: {[n for n in dir(module) if not n.startswith('_')][:40]}"
        )
    error_cls = find("AgentCacheError")
    if error_cls is None:
        raise AssertionError(
            "Python client package `agentcache` does not export AgentCacheError (spec section 6). "
            f"Available names: {[n for n in dir(module) if not n.startswith('_')][:40]}"
        )
    return cache_client, error_cls


def make_client(cache_client_cls, *, home: Path | None = None, base_url: str | None = None, token: str | None = None):
    kwargs: dict[str, Any] = {}
    if home is not None:
        kwargs["home"] = str(home)
    if base_url is not None:
        kwargs["base_url"] = base_url
    if token is not None:
        kwargs["token"] = token
    try:
        return cache_client_cls(**kwargs)
    except TypeError as exc:
        raise AssertionError(
            "CacheClient constructor does not accept the keyword arguments "
            f"{sorted(kwargs)} (spec section 6: CacheClient(base_url=None, token=None, home=None)): {exc}"
        ) from exc


def close_client(client) -> None:
    fn = getattr(client, "close", None)
    if callable(fn):
        try:
            fn()
        except Exception:
            pass


def has_field(obj: Any, name: str) -> bool:
    if isinstance(obj, dict):
        return name in obj
    return hasattr(obj, name)


def field_names(obj: Any) -> list[str]:
    if isinstance(obj, dict):
        return [str(k) for k in obj.keys()][:40]
    names = [n for n in dir(obj) if not n.startswith("_")]
    return names[:40]


def _raw_field(obj: Any, name: str) -> Any:
    if isinstance(obj, dict):
        return obj[name]
    return getattr(obj, name)


def obj_field(obj: Any, name: str, default: Any = MISSING) -> Any:
    if has_field(obj, name):
        return _raw_field(obj, name)
    if default is not MISSING:
        return default
    raise AssertionError(
        f"Object of type {type(obj).__name__} has no field {name!r}; available: {field_names(obj)}"
    )


def call_filtered(fn, args: tuple, kwargs: dict, label: str):
    """Call a client method with keyword arguments it declares; fail clearly if one is missing."""
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return fn(*args, **kwargs)
    params = sig.parameters
    accepts_var_kw = any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values())
    filtered: dict[str, Any] = {}
    for key, value in kwargs.items():
        if accepts_var_kw or key in params:
            filtered[key] = value
        else:
            raise AssertionError(
                f"Client method `{label}` does not accept required keyword `{key}` "
                f"(signature: {sig}); spec section 6 requires this option."
            )
    return fn(*args, **filtered)


def client_set(
    client,
    namespace: str,
    *,
    key: str | None = None,
    schema: str | None = None,
    components: Any = None,
    value: Any,
    ttl_ms: int | None = 60000,
    **options,
):
    kws: dict[str, Any] = {"value": value}
    if ttl_ms is not None:
        kws["ttl_ms"] = ttl_ms
    if schema is not None or components is not None:
        if schema is not None:
            kws["schema"] = schema
        if components is not None:
            kws["components"] = components
    else:
        kws["key"] = key
    kws.update(options)
    return call_filtered(client.set, (namespace,), kws, "CacheClient.set")


def client_get(
    client,
    namespace: str,
    *,
    key: str | None = None,
    schema: str | None = None,
    components: Any = None,
    allow_stale: bool | None = None,
):
    kws: dict[str, Any] = {}
    if schema is not None:
        kws["schema"] = schema
    if components is not None:
        kws["components"] = components
    if allow_stale is not None:
        kws["allow_stale"] = allow_stale
    if key is None:
        return call_filtered(client.get, (namespace,), kws, "CacheClient.get")
    return call_filtered(client.get, (namespace, key), kws, "CacheClient.get")


def client_get_or_load(
    client,
    namespace: str,
    *,
    key: str | None = None,
    schema: str | None = None,
    components: Any = None,
    loader,
    ttl_ms: int = 60000,
    **options,
):
    kws: dict[str, Any] = {"loader": loader, "ttl_ms": ttl_ms}
    if schema is not None or components is not None:
        if schema is not None:
            kws["schema"] = schema
        if components is not None:
            kws["components"] = components
    else:
        kws["key"] = key
    kws.update(options)
    return call_filtered(client.get_or_load, (namespace,), kws, "CacheClient.get_or_load")


def client_delete(client, namespace: str, key: str, **options):
    kws = {k: v for k, v in options.items() if v is not None}
    return call_filtered(client.delete, (namespace, key), kws, "CacheClient.delete")


def client_result_state(result: Any) -> Any:
    return obj_field(result, "state")


def client_result_entry(result: Any) -> Any:
    return obj_field(result, "entry", None)


def _entry_value(entry: Any, name: str) -> Any:
    if not has_field(entry, name):
        return MISSING
    value = _raw_field(entry, name)
    if callable(value):
        value = value()
    return value


def client_entry_bytes(entry: Any) -> bytes:
    if entry is None:
        raise AssertionError("client result has no entry (got None)")
    if isinstance(entry, (bytes, bytearray, memoryview)):
        return bytes(entry)
    value = _entry_value(entry, "bytes")
    if value is not MISSING and value is not None:
        if isinstance(value, (bytes, bytearray, memoryview)):
            return bytes(value)
        if isinstance(value, str):
            try:
                return base64.b64decode(value, validate=True)
            except Exception:
                return value.encode("utf-8")
    value = _entry_value(entry, "value")
    if value is not MISSING and value is not None:
        if isinstance(value, (bytes, bytearray, memoryview)):
            return bytes(value)
        if isinstance(value, str):
            return value.encode("utf-8")
    raise AssertionError(
        f"Cannot extract bytes from client entry type {type(entry).__name__}; fields: {field_names(entry)}"
    )


def client_entry_text(entry: Any) -> str:
    value = _entry_value(entry, "text")
    if value is not MISSING and isinstance(value, str):
        return value
    return client_entry_bytes(entry).decode("utf-8")


def client_entry_json(entry: Any) -> Any:
    value = _entry_value(entry, "json")
    if value is not MISSING:
        return value
    return json.loads(client_entry_bytes(entry).decode("utf-8"))


def client_entry_content_type(entry: Any) -> str:
    for name in ("content_type", "contentType"):
        value = _entry_value(entry, name)
        if value is not MISSING and value is not None:
            return str(value)
    raise AssertionError(
        f"Client entry of type {type(entry).__name__} exposes no content_type; fields: {field_names(entry)}"
    )


def base_content_type(value: Any) -> str:
    return str(value or "").split(";", 1)[0].strip().lower()


def to_plain(obj: Any) -> Any:
    if obj is None or isinstance(obj, (str, int, float, bool)):
        return obj
    if isinstance(obj, dict):
        return {str(k): to_plain(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple)):
        return [to_plain(v) for v in obj]
    if hasattr(obj, "__dict__"):
        return {k: to_plain(v) for k, v in vars(obj).items()}
    return obj


# ---------------------------------------------------------------------------
# TypeScript client driver
# ---------------------------------------------------------------------------

def ts_driver_command(args: dict) -> tuple[list[str], dict[str, str]]:
    node = shutil.which("node")
    if not node:
        raise AssertionError(
            "Node.js was not found on PATH. The TypeScript client tests require Node >= 20 "
            "(spec section 6: clients/ts uses global fetch)."
        )
    payload = dict(args)
    payload.setdefault("repo", str(REPO_ROOT))
    env = os.environ.copy()
    for key in ("AGENTCACHE_TOKEN", "AGENTCACHE_HOME"):
        env.pop(key, None)
    env["AGENTCACHE_TS_ARGS"] = json.dumps(payload, ensure_ascii=False)
    return [node, str(TS_DRIVER)], env


def parse_ts_output(
    stdout: str,
    stderr: str,
    returncode: int | None,
    scenario: str,
    secrets_: list[str] | None = None,
) -> dict:
    parsed = None
    for line in (stdout or "").splitlines():
        if line.startswith(TS_RESULT_MARKER):
            try:
                parsed = json.loads(line[len(TS_RESULT_MARKER):])
            except json.JSONDecodeError:
                parsed = None
    if parsed is None:
        diag = redact_text(((stdout or "") + "\n" + (stderr or ""))[-3000:], secrets_)
        raise AssertionError(
            f"TypeScript driver produced no result (exit {returncode}, scenario {scenario!r}).\nOutput:\n{diag}"
        )
    if not parsed.get("ok"):
        raise AssertionError(
            f"TypeScript client scenario {scenario!r} failed: "
            f"{redact_text(str(parsed.get('error')), secrets_)}"
        )
    return parsed.get("result", {})


def run_ts_driver(args: dict, *, secrets_: list[str] | None = None, timeout: float = 40.0) -> dict:
    cmd, env = ts_driver_command(args)
    scenario = str(args.get("scenario"))
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(REPO_ROOT),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
    except subprocess.TimeoutExpired as exc:
        raise AssertionError(
            f"TypeScript driver timed out after {timeout}s (scenario {scenario!r})."
        ) from exc
    return parse_ts_output(proc.stdout, proc.stderr, proc.returncode, scenario, secrets_)


def spawn_ts_driver(args: dict) -> subprocess.Popen:
    cmd, env = ts_driver_command(args)
    return subprocess.Popen(
        cmd,
        cwd=str(REPO_ROOT),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
