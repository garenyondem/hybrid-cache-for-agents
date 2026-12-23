"""Stdlib-only HTTP client for the AgentCache local daemon (v0.1)."""

from __future__ import annotations

import base64
import http.client
import json
import math
import os
import re
import threading
import time
from collections.abc import Mapping
from pathlib import Path
from typing import Any, Callable, Iterable, TypeVar, overload
from urllib.parse import urlsplit

from .models import (
    AgentCacheError,
    DeleteResult,
    Entry,
    EraseResult,
    GetResult,
    InvalidateResult,
    PruneResult,
    Provenance,
    ReleaseResult,
    SetResult,
    StatsResult,
)

__all__ = ["CacheClient", "AgentCacheError", "resolve_home"]

DEFAULT_DISCOVERY_FILENAME = "daemon.json"
DEFAULT_HOME_DIRNAME = ".agentcache"
DEFAULT_HTTP_TIMEOUT_SECONDS = 30.0
USER_AGENT = "agentcache-python/0.1.0"
MAX_RESPONSE_BYTES = 64 * 1024 * 1024 + 1024

_MAX_KEY_UTF8_BYTES = 1024
_MAX_LEASE_INVALID_RETRIES = 5
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
_MIME_CONTENT_TYPE_RE = re.compile(
    r"[A-Za-z0-9!#$%&'*+.^_`|~-]+/[A-Za-z0-9!#$%&'*+.^_`|~-]+(?:\s*;[^\r\n]+)?"
)

_UNSET = object()
_T = TypeVar("_T")

_PROVENANCE_KEYS = ("source", "producer", "uri", "retrieved_at_ms", "trust", "sensitivity")


def _local_error(message: str) -> AgentCacheError:
    return AgentCacheError("invalid_input", message, 0)


def _redact_text(text: str, *tokens: str | None) -> str:
    for token in tokens:
        if token:
            text = text.replace(token, "[redacted]")
    return text


def _fallback_code_for_status(status: int) -> str:
    """Mirror ``agentcache_protocol::fallback_code_for_status``."""
    if status == 400:
        return "invalid_input"
    if status == 401:
        return "unauthorized"
    if status == 403:
        return "forbidden"
    if status == 404:
        return "not_found"
    if status == 409:
        return "lease_invalid"
    if status == 413:
        return "too_large"
    if status == 422:
        return "policy_violation"
    if status == 429:
        return "rate_limited"
    if 300 <= status <= 399:
        return "invalid_response"
    if 500 <= status <= 599:
        return "internal"
    return "invalid_input"


def _validate_base_url(base_url: Any) -> tuple[str, str, int]:
    """Validate a loopback HTTP base URL and return ``(base_url, host, port)``."""
    if not isinstance(base_url, str) or not base_url or base_url != base_url.strip():
        raise _local_error("base_url must be a non-empty URL string without whitespace")
    try:
        parts = urlsplit(base_url)
    except ValueError as exc:
        raise _local_error(f"Invalid base_url: {exc}") from None
    if parts.scheme != "http":
        raise _local_error(
            "base_url must use http:// on loopback (https:// and other schemes are not supported)"
        )
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise _local_error("base_url must not contain userinfo")
    if parts.query or parts.fragment:
        raise _local_error("base_url must not contain a query or fragment")
    if parts.path not in ("", "/"):
        raise _local_error("base_url must not contain a path other than '/'")
    if parts.netloc.endswith(":"):
        raise _local_error("base_url port must be an integer in 1..65535")
    host = parts.hostname or ""
    if host not in _LOOPBACK_HOSTS:
        raise _local_error(
            "base_url host must be 127.0.0.1, localhost, or ::1 (loopback only)"
        )
    try:
        parsed_port = parts.port
    except ValueError as exc:
        raise _local_error(f"Invalid base_url port: {exc}") from None
    port = 80 if parsed_port is None else parsed_port
    if not (1 <= port <= 65535):
        raise _local_error("base_url port must be an integer in 1..65535")
    host_for_url = f"[{host}]" if ":" in host else host
    return f"http://{host_for_url}:{port}", host, port


def resolve_home(home: str | os.PathLike[str] | None = None) -> Path:
    """Resolve the AgentCache home directory.

    Order: explicit ``home``, ``AGENTCACHE_HOME``, ``~/.agentcache``.
    """
    if home is not None:
        return Path(home).expanduser()
    env_home = os.environ.get("AGENTCACHE_HOME")
    if env_home:
        return Path(env_home).expanduser()
    return Path.home() / DEFAULT_HOME_DIRNAME


def _validate_namespace(namespace: Any) -> None:
    if not isinstance(namespace, str) or not namespace:
        raise _local_error("namespace must be a non-empty string")


def _validate_ttl_ms(ttl_ms: Any) -> int:
    if isinstance(ttl_ms, bool) or not isinstance(ttl_ms, int) or ttl_ms < 1:
        raise _local_error("ttl_ms must be an integer >= 1")
    return ttl_ms


def _validate_stale_ms(stale_ms: Any) -> int:
    if isinstance(stale_ms, bool) or not isinstance(stale_ms, int) or stale_ms < 0:
        raise _local_error("stale_ms must be an integer >= 0")
    return stale_ms


def _key_fields(key: Any, schema: Any, components: Any = _UNSET) -> dict[str, Any]:
    """Build exactly one key wire representation: raw key or canonical key."""
    if key is not None:
        if schema is not None or components is not _UNSET:
            raise _local_error("Provide either 'key' or 'schema' + 'components', not both")
        if not isinstance(key, str):
            raise _local_error("key must be a string of 1..1024 UTF-8 bytes")
        key_len = len(key.encode("utf-8"))
        if not (1 <= key_len <= _MAX_KEY_UTF8_BYTES):
            raise _local_error("key must be 1..1024 UTF-8 bytes (non-empty)")
        return {"key": key}
    if schema is not None:
        if not isinstance(schema, str) or not schema:
            raise _local_error("schema must be a non-empty string")
        if components is _UNSET:
            raise _local_error(
                "components is required when schema is given "
                "(pass components=None explicitly for JSON null)"
            )
        return {"schema": schema, "components": components}
    if components is not _UNSET:
        raise _local_error("components requires schema; provide schema + components together")
    raise _local_error("Provide either 'key' or both 'schema' and 'components'")


def _encode_value(value: Any, content_type: str | None = None) -> tuple[bytes, str]:
    """Convert bytes, str or a JSON-serializable value to bytes + content type."""
    if content_type is not None and (
        not isinstance(content_type, str) or not content_type
    ):
        raise _local_error("content_type must be a non-empty string or None")
    if isinstance(value, (bytes, bytearray, memoryview)):
        raw = bytes(value)
        default_content_type = "application/octet-stream"
    elif isinstance(value, str):
        raw = value.encode("utf-8")
        default_content_type = "text/plain; charset=utf-8"
    else:
        try:
            text = json.dumps(
                value,
                ensure_ascii=False,
                separators=(",", ":"),
                allow_nan=False,
            )
        except (TypeError, ValueError) as exc:
            raise _local_error(
                f"Value must be bytes, str, or JSON-serializable without NaN/Infinity: {exc}"
            ) from None
        raw = text.encode("utf-8")
        default_content_type = "application/json"
    return raw, content_type if content_type is not None else default_content_type


def _encode_loader_result(
    result: Any, content_type: str | None = None
) -> tuple[bytes, str]:
    """Convert a loader result, including an optional ``(value, content_type)`` tuple.

    A 2-tuple is a content-type wrapper only when its second item is a string
    matching MIME ``type/subtype``.  Explicit ``content_type`` wins over the tuple.
    """
    if (
        isinstance(result, tuple)
        and len(result) == 2
        and isinstance(result[1], str)
        and _MIME_CONTENT_TYPE_RE.fullmatch(result[1]) is not None
    ):
        return _encode_value(
            result[0], content_type if content_type is not None else result[1]
        )
    return _encode_value(result, content_type)


def _listify(value: Any, name: str) -> list[str]:
    if isinstance(value, str):
        return [value]
    if isinstance(value, (bytes, bytearray)):
        raise _local_error(f"{name} must be a string or an iterable of strings")
    try:
        items = list(value)
    except TypeError:
        raise _local_error(f"{name} must be a string or an iterable of strings") from None
    if not all(isinstance(item, str) for item in items):
        raise _local_error(f"{name} must contain only strings")
    return items


def _provenance_payload(provenance: Any) -> dict[str, Any] | None:
    if provenance is None:
        return None
    if isinstance(provenance, Provenance):
        payload: dict[str, Any] = {}
        for key in _PROVENANCE_KEYS:
            value = getattr(provenance, key)
            if value is not None:
                payload[key] = value
    elif isinstance(provenance, Mapping):
        unknown = [str(key) for key in provenance if key not in _PROVENANCE_KEYS]
        if unknown:
            raise _local_error(f"Unknown provenance field(s): {', '.join(sorted(unknown))}")
        payload = {}
        for key in _PROVENANCE_KEYS:
            if key in provenance and provenance[key] is not None:
                payload[key] = provenance[key]
    else:
        raise _local_error("provenance must be a Provenance, a mapping, or None")

    for key, value in payload.items():
        if key == "retrieved_at_ms":
            if isinstance(value, bool) or not isinstance(value, int):
                raise _local_error("provenance.retrieved_at_ms must be an integer")
        elif not isinstance(value, str):
            raise _local_error(f"provenance.{key} must be a string")
    return payload


def _build_set_payload(
    namespace: Any,
    key_fields: dict[str, Any],
    value_bytes: bytes,
    content_type: str,
    ttl_ms: Any,
    *,
    stale_ms: Any = 0,
    tags: Any = None,
    subjects: Any = None,
    provenance: Any = None,
    persistence: Any = "auto",
    lease_id: str | None = None,
) -> dict[str, Any]:
    _validate_namespace(namespace)
    _validate_ttl_ms(ttl_ms)
    _validate_stale_ms(stale_ms)
    if persistence not in ("auto", "memory", "disk"):
        raise _local_error("persistence must be 'auto', 'memory', or 'disk'")
    if lease_id is not None and (not isinstance(lease_id, str) or not lease_id):
        raise _local_error("lease_id must be a non-empty string")
    payload: dict[str, Any] = {
        "namespace": namespace,
        **key_fields,
        "value": base64.b64encode(value_bytes).decode("ascii"),
        "content_type": content_type,
        "ttl_ms": ttl_ms,
        "persistence": persistence,
    }
    if stale_ms != 0:
        payload["stale_ms"] = stale_ms
    if tags is not None:
        tag_list = _listify(tags, "tags")
        if tag_list:
            payload["tags"] = tag_list
    if subjects is not None:
        subject_list = _listify(subjects, "subjects")
        if subject_list:
            payload["subjects"] = subject_list
    prov_payload = _provenance_payload(provenance)
    if prov_payload is not None:
        payload["provenance"] = prov_payload
    if lease_id is not None:
        payload["lease_id"] = lease_id
    return payload


def _read_discovery_file(path: Path, *, required: bool) -> dict[str, Any] | None:
    try:
        raw_text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        if required:
            raise AgentCacheError(
                "connection_error",
                f"AgentCache daemon discovery file is missing: {path}. "
                "Start the daemon with 'agentcache serve' or pass base_url.",
                0,
            ) from None
        return None
    except OSError as exc:
        if required:
            raise AgentCacheError(
                "connection_error",
                f"Cannot read AgentCache discovery file {path}: {exc}",
                0,
            ) from None
        return None

    try:
        parsed = json.loads(raw_text)
    except ValueError as exc:
        if required:
            raise AgentCacheError(
                "invalid_response",
                f"Invalid AgentCache discovery file {path}: {exc}",
                0,
            ) from None
        return None
    if not isinstance(parsed, dict):
        if required:
            raise AgentCacheError(
                "invalid_response",
                f"Invalid AgentCache discovery file {path}: expected a JSON object",
                0,
            )
        return None
    return parsed


class CacheClient:
    """Blocking client for the AgentCache local daemon.

    Discovery precedence (URL and token):
    1. Explicit ``base_url`` and ``token``.
    2. ``AGENTCACHE_URL`` and ``AGENTCACHE_TOKEN``.
    3. ``<home>/daemon.json`` (``home`` argument, then ``AGENTCACHE_HOME``,
       then ``~/.agentcache``).

    A token from ``daemon.json`` is only paired with a ``base_url`` or
    ``AGENTCACHE_URL`` when ``daemon.json``'s URL matches it.  URLs must be
    loopback HTTP (``127.0.0.1``, ``localhost`` or ``[::1]``).
    """

    def __init__(
        self,
        base_url: str | None = None,
        token: str | None = None,
        home: str | os.PathLike[str] | None = None,
        *,
        timeout: float = DEFAULT_HTTP_TIMEOUT_SECONDS,
    ) -> None:
        self._home = resolve_home(home)
        self._closed = False
        if (
            isinstance(timeout, bool)
            or not isinstance(timeout, (int, float))
            or not math.isfinite(timeout)
            or timeout <= 0
        ):
            raise _local_error("timeout must be a number greater than 0")
        self._timeout = float(timeout)
        self._lock = threading.Lock()
        self._conn: http.client.HTTPConnection | None = None

        discovery_path = self._home / DEFAULT_DISCOVERY_FILENAME
        discovered_cache: list[dict[str, Any] | None] = []

        def get_discovered(required: bool) -> dict[str, Any] | None:
            if discovered_cache:
                cached = discovered_cache[0]
                if cached is None and required:
                    # Re-read if the first lookup was optional and found nothing.
                    result = _read_discovery_file(discovery_path, required=True)
                    discovered_cache[0] = result
                    return result
                return cached
            result = _read_discovery_file(discovery_path, required=required)
            discovered_cache.append(result)
            return result

        env_url = os.environ.get("AGENTCACHE_URL") or None
        env_token = os.environ.get("AGENTCACHE_TOKEN") or None

        if base_url is not None:
            self._base_url, self._host, self._port = _validate_base_url(base_url)
            self._url_source = "explicit"
        elif env_url is not None:
            self._base_url, self._host, self._port = _validate_base_url(env_url)
            self._url_source = "env"
        else:
            discovered = get_discovered(required=True)
            assert discovered is not None
            discovered_url = discovered.get("url")
            if not isinstance(discovered_url, str) or not discovered_url:
                raise AgentCacheError(
                    "connection_error",
                    f"AgentCache daemon discovery file is missing or has no url: "
                    f"{discovery_path}. Start the daemon with 'agentcache serve' "
                    "or pass base_url.",
                    0,
                )
            self._base_url, self._host, self._port = _validate_base_url(discovered_url)
            self._url_source = "discovery"

        if token is not None:
            if not isinstance(token, str):
                raise _local_error("token must be a string or None")
            self._token: str | None = token
            self._token_source = "explicit"
        elif env_token is not None:
            self._token = env_token
            self._token_source = "env"
        else:
            discovered = get_discovered(required=self._url_source == "discovery")
            can_borrow = False
            if discovered is not None:
                if self._url_source == "discovery":
                    can_borrow = True
                else:
                    d_url = discovered.get("url")
                    if isinstance(d_url, str) and d_url:
                        try:
                            d_norm, _, _ = _validate_base_url(d_url)
                            can_borrow = d_norm == self._base_url
                        except AgentCacheError:
                            can_borrow = False
            borrowed_token: str | None = None
            if can_borrow and discovered is not None:
                raw_tok = discovered.get("token")
                if raw_tok is not None:
                    if not isinstance(raw_tok, str):
                        raise AgentCacheError(
                            "invalid_response",
                            f"Invalid 'token' field in AgentCache discovery file {discovery_path}",
                            0,
                        )
                    borrowed_token = raw_tok
            self._token = borrowed_token
            self._token_source = "discovery" if borrowed_token is not None else "none"

        if self._token is None and self._url_source in ("explicit", "env"):
            raise _local_error(
                "token is required when base_url is set explicitly "
                "(or via AGENTCACHE_URL) unless token/AGENTCACHE_TOKEN is given "
                "or daemon.json matches that URL and provides a token"
            )

    @property
    def base_url(self) -> str:
        return self._base_url

    @property
    def home(self) -> Path:
        return self._home

    def __repr__(self) -> str:
        # Deliberately omit the token.
        return f"CacheClient(base_url={self._base_url!r}, home={str(self._home)!r})"

    def __enter__(self) -> CacheClient:
        return self

    def __exit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        self.close()

    def close(self) -> None:
        """Close the persistent HTTP connection and mark the client closed."""
        with self._lock:
            self._closed = True
            self._close_conn_locked()

    def _ensure_open(self) -> None:
        if self._closed:
            raise AgentCacheError("closed", "CacheClient is closed", 0)

    def _close_conn_locked(self) -> None:
        conn = self._conn
        self._conn = None
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass

    # ------------------------------------------------------------------
    # Transport
    # ------------------------------------------------------------------

    def _headers_locked(self) -> dict[str, str]:
        headers = {
            "Accept": "application/json",
            "Content-Type": "application/json",
            "User-Agent": USER_AGENT,
        }
        if self._token is not None:
            headers["Authorization"] = f"Bearer {self._token}"
        return headers

    def _redact(self, text: str) -> str:
        return _redact_text(text, self._token)

    def _parse_error_body(self, raw: bytes, status: int, reason: Any = None) -> AgentCacheError:
        text = raw.decode("utf-8", errors="replace").strip()
        code: str | None = None
        message: str | None = None
        if text:
            try:
                parsed = json.loads(text)
            except ValueError:
                parsed = None
            if isinstance(parsed, dict):
                error = parsed.get("error")
                if isinstance(error, dict):
                    raw_code = error.get("code")
                    raw_message = error.get("message")
                    if isinstance(raw_code, str) and raw_code:
                        code = raw_code
                    if isinstance(raw_message, str):
                        message = raw_message
        if code is None:
            code = _fallback_code_for_status(status)
        if message is None:
            message = text[:500] if text else (str(reason) if reason else f"HTTP {status}")
        return AgentCacheError(code, self._redact(message), int(status))

    def _exchange_locked(
        self, method: str, path: str, data: bytes | None, timeout: float
    ) -> tuple[int, Any, bytes]:
        """Run one HTTP exchange (plus one stale-socket reconnect) under ``self._lock``."""
        retried_stale = False
        while True:
            self._ensure_open()
            if self._conn is None:
                self._conn = http.client.HTTPConnection(
                    self._host, self._port, timeout=timeout
                )
            conn = self._conn
            is_reused = conn.sock is not None
            conn.timeout = timeout
            if is_reused and conn.sock is not None:
                try:
                    conn.sock.settimeout(timeout)
                except OSError:
                    pass
            try:
                conn.request(method, path, body=data, headers=self._headers_locked())
                resp = conn.getresponse()
            except (
                http.client.RemoteDisconnected,
                ConnectionResetError,
                ConnectionAbortedError,
                BrokenPipeError,
            ) as exc:
                self._close_conn_locked()
                if is_reused and not retried_stale:
                    retried_stale = True
                    continue
                raise AgentCacheError(
                    "connection_error",
                    self._redact(
                        f"Could not reach AgentCache daemon at {self._base_url}: {exc}"
                    ),
                    0,
                ) from None
            except TimeoutError as exc:
                self._close_conn_locked()
                raise AgentCacheError(
                    "connection_error",
                    self._redact(
                        f"Timed out waiting for AgentCache daemon at {self._base_url}: "
                        f"{exc or 'timeout'}"
                    ),
                    0,
                ) from None
            except http.client.HTTPException as exc:
                self._close_conn_locked()
                raise AgentCacheError(
                    "connection_error",
                    self._redact(
                        f"HTTP transport error talking to {self._base_url}: {exc}"
                    ),
                    0,
                ) from None
            except OSError as exc:
                self._close_conn_locked()
                raise AgentCacheError(
                    "connection_error",
                    self._redact(
                        f"Could not reach AgentCache daemon at {self._base_url}: {exc}"
                    ),
                    0,
                ) from None

            try:
                headers = resp.getheaders()
                cl_values = [
                    value.strip()
                    for (name, value) in headers
                    if name.lower() == "content-length"
                ]
                if len(set(cl_values)) > 1:
                    raise AgentCacheError(
                        "invalid_response",
                        f"Conflicting Content-Length headers from daemon: {cl_values}",
                        0,
                    )
                declared_length: int | None = None
                if cl_values and not resp.chunked:
                    cl_text = cl_values[0]
                    if not cl_text.isdigit():
                        raise AgentCacheError(
                            "invalid_response",
                            f"Invalid Content-Length header from daemon: {cl_text!r}",
                            0,
                        )
                    declared_length = int(cl_text)
                    if declared_length > MAX_RESPONSE_BYTES:
                        raise AgentCacheError(
                            "invalid_response",
                            f"Response from daemon exceeds maximum size of "
                            f"{MAX_RESPONSE_BYTES} bytes",
                            0,
                        )
                try:
                    raw = resp.read(MAX_RESPONSE_BYTES + 1)
                except http.client.IncompleteRead:
                    raise AgentCacheError(
                        "invalid_response",
                        f"Truncated response body from daemon for {method} {path}",
                        0,
                    ) from None
                except TimeoutError as exc:
                    raise AgentCacheError(
                        "connection_error",
                        self._redact(
                            f"Timed out reading response from {self._base_url}: "
                            f"{exc or 'timeout'}"
                        ),
                        0,
                    ) from None
                except http.client.HTTPException as exc:
                    raise AgentCacheError(
                        "invalid_response",
                        f"Invalid HTTP body framing from daemon: {exc}",
                        0,
                    ) from None
                except OSError as exc:
                    raise AgentCacheError(
                        "connection_error",
                        self._redact(
                            f"Connection failed while reading response from "
                            f"{self._base_url}: {exc}"
                        ),
                        0,
                    ) from None

                if len(raw) > MAX_RESPONSE_BYTES:
                    raise AgentCacheError(
                        "invalid_response",
                        f"Response from daemon exceeds maximum size of "
                        f"{MAX_RESPONSE_BYTES} bytes",
                        0,
                    )
                if declared_length is not None and len(raw) != declared_length:
                    raise AgentCacheError(
                        "invalid_response",
                        f"Response Content-Length mismatch from daemon: expected "
                        f"{declared_length} bytes, received {len(raw)}",
                        0,
                    )
                if resp.will_close or not resp.isclosed():
                    self._close_conn_locked()
                return resp.status, resp.reason, raw
            except BaseException:
                # On any failure after headers, close broken socket so the next
                # call cannot read leftover bytes from a desynchronized stream.
                if self._conn is not None:
                    self._close_conn_locked()
                raise
            finally:
                try:
                    resp.close()
                except Exception:
                    pass

    def _do_http(
        self,
        method: str,
        path: str,
        data: bytes | None,
        timeout: float,
        parser: Callable[[Any], Any] | None,
    ) -> Any:
        with self._lock:
            self._ensure_open()
            status, reason, raw = self._exchange_locked(method, path, data, timeout)

        if not (200 <= status < 300):
            # Includes 3xx redirects: never followed, never forward Authorization.
            raise self._parse_error_body(raw, status, reason)

        if not raw:
            raise AgentCacheError(
                "invalid_response", f"Empty response from daemon for {method} {path}", 0
            )
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, ValueError) as exc:
            raise AgentCacheError(
                "invalid_response",
                self._redact(f"Daemon returned invalid JSON for {method} {path}: {exc}"),
                0,
            ) from None
        if parser is None:
            return parsed
        try:
            return parser(parsed)
        except AgentCacheError:
            raise
        except (ValueError, TypeError, KeyError, AttributeError) as exc:
            raise AgentCacheError(
                "invalid_response",
                self._redact(f"Invalid response from daemon for {method} {path}: {exc}"),
                0,
            ) from None

    def _recover_from_discovery(self, exc: AgentCacheError) -> bool:
        """Re-read ``daemon.json`` once after a connection failure or stale token.

        Returns True when URL or discovery token changed and a retry is allowed.
        """
        # Close the failed/old connection before touching disk or retrying.
        with self._lock:
            self._close_conn_locked()

        info = _read_discovery_file(
            self._home / DEFAULT_DISCOVERY_FILENAME, required=False
        )
        if info is None:
            return False

        new_base: str | None = None
        new_host: str | None = None
        new_port: int | None = None
        raw_url = info.get("url")
        if isinstance(raw_url, str) and raw_url:
            try:
                new_base, new_host, new_port = _validate_base_url(raw_url)
            except AgentCacheError:
                return False

        raw_token = info.get("token")
        new_discovery_token = raw_token if isinstance(raw_token, str) else None

        with self._lock:
            if self._closed:
                return False
            changed = False
            # Only home-discovered URLs may switch endpoints; never switch an
            # explicit base_url or AGENTCACHE_URL to another daemon's address.
            if (
                self._url_source == "discovery"
                and new_base is not None
                and new_port is not None
                and new_base != self._base_url
            ):
                self._base_url = new_base
                self._host = new_host if new_host is not None else self._host
                self._port = new_port
                changed = True
            # Never overwrite an explicit or environment token.
            if (
                self._token_source == "discovery"
                and new_discovery_token != self._token
            ):
                self._token = new_discovery_token
                changed = True
            return changed

    @overload
    def _request(
        self,
        method: str,
        path: str,
        payload: Any = None,
        *,
        parser: Callable[[Any], _T],
        timeout: float | None = None,
    ) -> _T: ...

    @overload
    def _request(
        self,
        method: str,
        path: str,
        payload: Any = None,
        *,
        parser: None = None,
        timeout: float | None = None,
    ) -> Any: ...

    def _request(
        self,
        method: str,
        path: str,
        payload: Any = None,
        *,
        parser: Callable[[Any], Any] | None = None,
        timeout: float | None = None,
    ) -> Any:
        self._ensure_open()
        data: bytes | None = None
        if payload is not None:
            try:
                data = json.dumps(
                    payload,
                    separators=(",", ":"),
                    ensure_ascii=False,
                    allow_nan=False,
                ).encode("utf-8")
            except (TypeError, ValueError) as exc:
                raise _local_error(
                    f"Request payload is not JSON-serializable without NaN/Infinity: {exc}"
                ) from None
        request_timeout = self._timeout if timeout is None else float(timeout)
        try:
            return self._do_http(method, path, data, request_timeout, parser)
        except AgentCacheError as exc:
            should_recover = (
                exc.code == "connection_error" and self._url_source == "discovery"
            ) or (
                exc.status == 401
                and exc.code == "unauthorized"
                and self._token_source == "discovery"
            )
            if should_recover and self._recover_from_discovery(exc):
                return self._do_http(method, path, data, request_timeout, parser)
            raise

    # ------------------------------------------------------------------
    # Cache operations
    # ------------------------------------------------------------------

    def get(
        self,
        namespace: str,
        key: Any = None,
        *,
        schema: Any = None,
        components: Any = _UNSET,
        allow_stale: bool = False,
    ) -> GetResult:
        self._ensure_open()
        _validate_namespace(namespace)
        key_fields = _key_fields(key, schema, components)
        payload = {
            "namespace": namespace,
            **key_fields,
            "allow_stale": bool(allow_stale),
        }
        return self._request("POST", "/v1/get", payload, parser=GetResult.from_wire)

    def set(
        self,
        namespace: str,
        key: Any = None,
        value: Any = _UNSET,
        ttl_ms: Any = None,
        *,
        schema: Any = None,
        components: Any = _UNSET,
        content_type: str | None = None,
        stale_ms: Any = 0,
        tags: Iterable[str] | str | None = None,
        subjects: Iterable[str] | str | None = None,
        provenance: Provenance | Mapping[str, Any] | None = None,
        persistence: str = "auto",
        lease_id: str | None = None,
    ) -> SetResult:
        self._ensure_open()
        _validate_namespace(namespace)
        key_fields = _key_fields(key, schema, components)
        if value is _UNSET:
            raise _local_error("value is required")
        _validate_ttl_ms(ttl_ms)
        value_bytes, resolved_content_type = _encode_value(value, content_type)
        payload = _build_set_payload(
            namespace,
            key_fields,
            value_bytes,
            resolved_content_type,
            ttl_ms,
            stale_ms=stale_ms,
            tags=tags,
            subjects=subjects,
            provenance=provenance,
            persistence=persistence,
            lease_id=lease_id,
        )
        return self._request("POST", "/v1/set", payload, parser=SetResult.from_wire)

    def delete(
        self,
        namespace: str,
        key: Any = None,
        *,
        schema: Any = None,
        components: Any = _UNSET,
        expected_version: str | None = None,
    ) -> DeleteResult:
        self._ensure_open()
        _validate_namespace(namespace)
        key_fields = _key_fields(key, schema, components)
        if expected_version is not None and not isinstance(expected_version, str):
            raise _local_error("expected_version must be a string or None")
        payload: dict[str, Any] = {"namespace": namespace, **key_fields}
        if expected_version is not None:
            payload["expected_version"] = expected_version
        return self._request("POST", "/v1/delete", payload, parser=DeleteResult.from_wire)

    def invalidate(self, namespace: str, tags: Iterable[str] | str) -> InvalidateResult:
        self._ensure_open()
        _validate_namespace(namespace)
        if tags is None:
            raise _local_error("tags must be a non-empty list of strings")
        tag_list = _listify(tags, "tags")
        if not tag_list:
            raise _local_error("tags must be non-empty")
        payload = {"namespace": namespace, "tags": tag_list}
        return self._request(
            "POST", "/v1/invalidate", payload, parser=InvalidateResult.from_wire
        )

    def erase(
        self,
        namespace: str,
        subjects: Iterable[str] | str | None = None,
        all: bool = False,
    ) -> EraseResult:
        self._ensure_open()
        _validate_namespace(namespace)
        if all:
            if subjects is not None:
                raise _local_error("erase accepts either all=True or subjects, not both")
            payload: dict[str, Any] = {"namespace": namespace, "all": True}
        else:
            if subjects is None:
                raise _local_error("erase requires all=True or a non-empty subjects list")
            subject_list = _listify(subjects, "subjects")
            if not subject_list:
                raise _local_error("erase requires all=True or a non-empty subjects list")
            payload = {"namespace": namespace, "subjects": subject_list}
        return self._request("POST", "/v1/erase", payload, parser=EraseResult.from_wire)

    def prune(self) -> PruneResult:
        self._ensure_open()
        return self._request("POST", "/v1/prune", {}, parser=PruneResult.from_wire)

    def stats(self) -> StatsResult:
        self._ensure_open()
        return self._request("GET", "/v1/stats", parser=StatsResult.from_wire)

    # ------------------------------------------------------------------
    # Leases / single-flight
    # ------------------------------------------------------------------

    def _lease_acquire(
        self,
        namespace: str,
        key_fields: dict[str, Any],
        allow_stale: bool,
        lease_ms: Any,
        *,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        payload = {
            "namespace": namespace,
            **key_fields,
            "allow_stale": bool(allow_stale),
            "lease_ms": lease_ms,
        }
        data = self._request(
            "POST", "/v1/lease/acquire", payload, parser=None, timeout=timeout
        )
        if not isinstance(data, dict):
            raise AgentCacheError(
                "invalid_response", "lease acquire response must be a JSON object", 0
            )
        return data

    def _lease_release(
        self, lease_id: str, *, timeout: float | None = None
    ) -> ReleaseResult:
        return self._request(
            "POST",
            "/v1/lease/release",
            {"lease_id": lease_id},
            parser=ReleaseResult.from_wire,
            timeout=timeout,
        )

    def release_lease(self, lease_id: str) -> ReleaseResult:
        """Release a lease explicitly.  ``get_or_load`` releases leases itself."""
        if not isinstance(lease_id, str) or not lease_id:
            raise _local_error("lease_id must be a non-empty string")
        return self._lease_release(lease_id)

    def _release_quietly(self, lease_id: str, *, timeout: float | None = None) -> None:
        budget = (
            min(self._timeout, 0.5)
            if timeout is None
            else max(0.005, min(self._timeout, timeout))
        )
        try:
            self._lease_release(lease_id, timeout=budget)
        except Exception:
            # Best effort cleanup; never mask the original loader/request error.
            pass

    def get_or_load(
        self,
        namespace: str,
        key: Any = None,
        loader: Callable[[], Any] | None = None,
        ttl_ms: Any = None,
        *,
        schema: Any = None,
        components: Any = _UNSET,
        content_type: str | None = None,
        stale_ms: Any = 0,
        tags: Iterable[str] | str | None = None,
        subjects: Iterable[str] | str | None = None,
        provenance: Provenance | Mapping[str, Any] | None = None,
        persistence: str = "auto",
        allow_stale: bool = False,
        lease_ms: int = 30000,
        wait_timeout_ms: int = 30000,
    ) -> GetResult:
        """Return a cached entry or compute and store it under a daemon lease.

        ``loaded`` on the returned :class:`GetResult` is ``True`` only when this
        call ran ``loader`` and stored its result; lease hits have ``loaded=False``.
        ``wait_timeout_ms`` bounds lease acquisition, waiting and ``set`` HTTP
        calls, and is also the budget for bounded ``lease_invalid`` retries.
        """
        self._ensure_open()
        _validate_namespace(namespace)
        key_fields = _key_fields(key, schema, components)
        if loader is None or not callable(loader):
            raise _local_error("loader must be callable")
        _validate_ttl_ms(ttl_ms)
        if content_type is not None and (
            not isinstance(content_type, str) or not content_type
        ):
            raise _local_error("content_type must be a non-empty string or None")
        if isinstance(lease_ms, bool) or not isinstance(lease_ms, int) or lease_ms < 1:
            raise _local_error("lease_ms must be an integer >= 1")
        if wait_timeout_ms is None:
            wait_timeout_ms = 30000
        if (
            isinstance(wait_timeout_ms, bool)
            or not isinstance(wait_timeout_ms, int)
            or wait_timeout_ms < 0
        ):
            raise _local_error("wait_timeout_ms must be an integer >= 0")
        # Validate tags/subjects/provenance/persistence/stale_ms before any HTTP call.
        _build_set_payload(
            namespace,
            key_fields,
            b"",
            "application/octet-stream",
            ttl_ms,
            stale_ms=stale_ms,
            tags=tags,
            subjects=subjects,
            provenance=provenance,
            persistence=persistence,
        )

        deadline = time.monotonic() + wait_timeout_ms / 1000.0
        lease_invalid_retries = 0

        def timeout_error() -> AgentCacheError:
            return AgentCacheError(
                "timeout",
                f"Timed out after {wait_timeout_ms} ms waiting for AgentCache load "
                f"in namespace {namespace!r}",
                0,
            )

        def call_timeout_or_raise() -> float:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise timeout_error()
            return min(self._timeout, remaining)

        def handle_invalid_lease(lease_id: str, error: AgentCacheError) -> None:
            """Release lease; retry with backoff or raise ``timeout``/server error."""
            nonlocal lease_invalid_retries
            self._release_quietly(
                lease_id, timeout=max(0.005, deadline - time.monotonic())
            )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise timeout_error() from None
            if lease_invalid_retries >= _MAX_LEASE_INVALID_RETRIES:
                # Retry count exhausted while budget remains: keep server code/status.
                raise error
            lease_invalid_retries += 1
            backoff = min(0.05 * lease_invalid_retries, 0.2)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise timeout_error() from None
            time.sleep(min(backoff, remaining))
            if time.monotonic() >= deadline:
                raise timeout_error()

        while True:
            acq_timeout = call_timeout_or_raise()
            try:
                response = self._lease_acquire(
                    namespace,
                    key_fields,
                    allow_stale,
                    lease_ms,
                    timeout=acq_timeout,
                )
            except AgentCacheError as exc:
                if exc.code == "connection_error" and (deadline - time.monotonic()) <= 0.01:
                    raise timeout_error() from None
                raise

            status = response.get("status")

            if status == "hit":
                try:
                    result = GetResult.from_wire(response)
                    return GetResult(
                        state=result.state, entry=result.entry, loaded=False
                    )
                except (ValueError, TypeError, KeyError, AttributeError) as exc:
                    raise AgentCacheError(
                        "invalid_response", f"Invalid lease hit response: {exc}", 0
                    ) from None

            if status == "wait":
                retry_after_ms = response.get("retry_after_ms", 50)
                if (
                    isinstance(retry_after_ms, bool)
                    or not isinstance(retry_after_ms, (int, float))
                    or not math.isfinite(retry_after_ms)
                    or retry_after_ms < 0
                ):
                    raise AgentCacheError(
                        "invalid_response",
                        "lease acquire wait response has invalid retry_after_ms",
                        0,
                    )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise timeout_error()
                time.sleep(min(retry_after_ms / 1000.0, remaining))
                if time.monotonic() >= deadline:
                    raise timeout_error()
                continue

            if status != "acquired":
                raise AgentCacheError(
                    "invalid_response",
                    f"Unexpected lease acquire status: {status!r}",
                    0,
                )

            lease_id = response.get("lease_id")
            if not isinstance(lease_id, str) or not lease_id:
                raise AgentCacheError(
                    "invalid_response", "lease acquire response is missing lease_id", 0
                )

            # Never start the loader once wait_timeout_ms budget has elapsed.
            if time.monotonic() >= deadline:
                self._release_quietly(lease_id)
                raise timeout_error()

            try:
                loaded_value = loader()
                value_bytes, resolved_content_type = _encode_loader_result(
                    loaded_value, content_type
                )
            except BaseException:
                self._release_quietly(lease_id)
                raise

            # Commit via set, bounded by remaining wait_timeout_ms budget.  Do not
            # reject locally on expires_at_ms: the daemon commits for the original
            # lease holder while the lease record remains unreplaced.
            try:
                set_timeout = call_timeout_or_raise()
            except AgentCacheError:
                self._release_quietly(lease_id)
                raise

            payload = _build_set_payload(
                namespace,
                key_fields,
                value_bytes,
                resolved_content_type,
                ttl_ms,
                stale_ms=stale_ms,
                tags=tags,
                subjects=subjects,
                provenance=provenance,
                persistence=persistence,
                lease_id=lease_id,
            )
            try:
                set_result: SetResult = self._request(
                    "POST", "/v1/set", payload, parser=SetResult.from_wire, timeout=set_timeout
                )
            except AgentCacheError as exc:
                if exc.code == "lease_invalid":
                    handle_invalid_lease(lease_id, exc)
                    continue
                self._release_quietly(lease_id)
                if exc.code == "connection_error" and (
                    deadline - time.monotonic()
                ) <= 0.01:
                    raise timeout_error() from None
                raise
            except BaseException:
                self._release_quietly(lease_id)
                raise

            if not set_result.stored:
                self._release_quietly(lease_id)
                raise AgentCacheError(
                    "invalid_response",
                    "AgentCache daemon reported stored=false for the loader result",
                    0,
                )

            entry = Entry.from_meta(set_result.entry, value_bytes)
            return GetResult(state="fresh", entry=entry, loaded=True)
