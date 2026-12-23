"""Data models and errors for the AgentCache Python client.

The models mirror the v0.1 daemon wire format (``EntryWire``,
``EntryMetaWire`` and the operation result objects).  They support both
attribute access (``result.state``) and dict-like access
(``result["state"]``).  ``to_wire()`` returns a JSON-compatible wire dict
(``Entry.value`` base64-encoded).  ``to_dict()`` returns plain dicts for all
nested models and is JSON-serializable on result models; ``Entry.to_dict()``
alone keeps ``value`` as raw ``bytes`` (use ``Entry.to_wire()`` for JSON).
"""

from __future__ import annotations

import base64
import binascii
import builtins
import json
from collections.abc import Iterator, KeysView, Mapping
from dataclasses import dataclass, field
from typing import Any, ClassVar

__all__ = [
    "AgentCacheError",
    "Provenance",
    "EntryMeta",
    "Entry",
    "GetResult",
    "SetResult",
    "DeleteResult",
    "InvalidateResult",
    "EraseResult",
    "PruneResult",
    "ReleaseResult",
    "StatsResult",
]


class AgentCacheError(Exception):
    """Error raised by the AgentCache client.

    Attributes:
        code: Stable machine-readable error code.  Server error codes come
            from the daemon error envelope; client-side failures use
            ``invalid_input``, ``connection_error``, ``invalid_response``,
            ``timeout`` or ``closed``.
        message: Human-readable description.  Never contains the auth token.
        status: HTTP status code when the error came from an HTTP response,
            or ``0`` for non-HTTP (local or transport) errors.
    """

    code: str
    message: str
    status: int

    def __init__(self, code: str, message: str = "", status: int = 0) -> None:
        self.code = code
        self.message = message
        self.status = 0 if status is None else int(status)
        super().__init__(self._format())

    def _format(self) -> str:
        if self.status != 0:
            return f"{self.code} (HTTP {self.status}): {self.message}"
        if self.message:
            return f"{self.code}: {self.message}"
        return self.code

    def to_dict(self) -> dict[str, Any]:
        return {"code": self.code, "message": self.message, "status": self.status}


def _json_safe(value: Any) -> Any:
    """Convert nested models, mappings and sequences to JSON-compatible values."""
    if isinstance(value, (bytes, bytearray, memoryview)):
        return base64.b64encode(bytes(value)).decode("ascii")
    if isinstance(value, _ModelMapping):
        if isinstance(value, Entry):
            return value.to_wire()
        return {name: _json_safe(getattr(value, name)) for name in value._fields}
    if isinstance(value, Mapping):
        return {str(key): _json_safe(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_json_safe(item) for item in value]
    return value


class _ModelMapping(Mapping[str, Any]):
    """Small Mapping mixin so models support dict-like access."""

    _fields: ClassVar[tuple[str, ...]] = ()

    def __getitem__(self, key: str) -> Any:
        if key in self._fields:
            return getattr(self, key)
        raise KeyError(key)

    def __iter__(self) -> Iterator[str]:
        return iter(self._fields)

    def __len__(self) -> int:
        return len(self._fields)

    def __contains__(self, key: object) -> bool:
        return key in self._fields

    def keys(self) -> KeysView[str]:
        return KeysView(self)

    def to_dict(self) -> dict[str, Any]:
        """Return a recursive plain-dict representation (JSON-serializable)."""
        return {name: _json_safe(getattr(self, name)) for name in self._fields}

    def to_wire(self) -> dict[str, Any]:
        """Return a JSON-compatible wire dict (base64-encoded entry values)."""
        return {name: _json_safe(getattr(self, name)) for name in self._fields}


@dataclass
class Provenance(_ModelMapping):
    """Provenance metadata attached to an entry."""

    source: str | None = None
    producer: str | None = None
    uri: str | None = None
    retrieved_at_ms: int | None = None
    trust: str = "untrusted"
    sensitivity: str = "internal"

    _fields: ClassVar[tuple[str, ...]] = (
        "source",
        "producer",
        "uri",
        "retrieved_at_ms",
        "trust",
        "sensitivity",
    )

    @classmethod
    def from_wire(cls, data: Any) -> Provenance | None:
        if data is None:
            return None
        if isinstance(data, Provenance):
            return data
        if not isinstance(data, Mapping):
            raise ValueError("provenance must be a JSON object")
        trust = data.get("trust")
        sensitivity = data.get("sensitivity")
        return cls(
            source=data.get("source"),
            producer=data.get("producer"),
            uri=data.get("uri"),
            retrieved_at_ms=data.get("retrieved_at_ms"),
            trust="untrusted" if trust is None else trust,
            sensitivity="internal" if sensitivity is None else sensitivity,
        )


def _wire_str_list(value: Any, name: str) -> list[str]:
    if value is None:
        return []
    if isinstance(value, str):
        return [value]
    if isinstance(value, (list, tuple)):
        return list(value)
    raise ValueError(f"{name} must be an array of strings")


def _wire_opt_int(value: Any, name: str) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{name} must be an integer or null")
    return value


def _wire_int(value: Any, name: str, default: int = 0) -> int:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{name} must be an integer")
    return value


@dataclass
class EntryMeta(_ModelMapping):
    """Metadata for a cached entry (wire ``EntryMetaWire``)."""

    content_type: str = "application/octet-stream"
    size_bytes: int = 0
    created_at_ms: int = 0
    fresh_until_ms: int = 0
    stale_until_ms: int | None = None
    version: str = ""
    checksum: str = ""
    tags: list[str] = field(default_factory=list)
    subjects: list[str] = field(default_factory=list)
    provenance: Provenance | None = None
    persisted: bool = False

    _fields: ClassVar[tuple[str, ...]] = (
        "content_type",
        "size_bytes",
        "created_at_ms",
        "fresh_until_ms",
        "stale_until_ms",
        "version",
        "checksum",
        "tags",
        "subjects",
        "provenance",
        "persisted",
    )

    @classmethod
    def from_wire(cls, data: Any) -> EntryMeta:
        if isinstance(data, EntryMeta):
            return data
        if not isinstance(data, Mapping):
            raise ValueError("entry metadata must be a JSON object")
        content_type = data.get("content_type")
        version = data.get("version")
        checksum = data.get("checksum")
        return cls(
            content_type=(
                content_type
                if isinstance(content_type, str) and content_type
                else "application/octet-stream"
            ),
            size_bytes=_wire_int(data.get("size_bytes"), "size_bytes"),
            created_at_ms=_wire_int(data.get("created_at_ms"), "created_at_ms"),
            fresh_until_ms=_wire_int(data.get("fresh_until_ms"), "fresh_until_ms"),
            stale_until_ms=_wire_opt_int(data.get("stale_until_ms"), "stale_until_ms"),
            version=version if isinstance(version, str) else "",
            checksum=checksum if isinstance(checksum, str) else "",
            tags=_wire_str_list(data.get("tags"), "tags"),
            subjects=_wire_str_list(data.get("subjects"), "subjects"),
            provenance=Provenance.from_wire(data.get("provenance")),
            persisted=bool(data.get("persisted", False)),
        )


@dataclass
class Entry(EntryMeta):
    """A cached entry with its decoded ``value`` bytes.

    Decode helpers:
        ``value`` / ``bytes``: raw bytes.
        ``text``: UTF-8 decoded string.
        ``json``: JSON-decoded value.
    """

    value: bytes = b""

    _fields: ClassVar[tuple[str, ...]] = EntryMeta._fields + ("value",)

    @classmethod
    def from_wire(cls, data: Any) -> Entry:
        meta = EntryMeta.from_wire(data)
        if not isinstance(data, Mapping):
            raise ValueError("entry must be a JSON object")
        raw_value = data.get("value")
        if raw_value is None:
            raw_value = ""
        if not isinstance(raw_value, str):
            raise ValueError("entry.value must be a base64 string")
        try:
            value = base64.b64decode(raw_value.encode("ascii"), validate=True)
        except (binascii.Error, ValueError, UnicodeEncodeError) as exc:
            raise ValueError(f"entry.value is not valid base64: {exc}") from None
        return cls(
            content_type=meta.content_type,
            size_bytes=meta.size_bytes,
            created_at_ms=meta.created_at_ms,
            fresh_until_ms=meta.fresh_until_ms,
            stale_until_ms=meta.stale_until_ms,
            version=meta.version,
            checksum=meta.checksum,
            tags=meta.tags,
            subjects=meta.subjects,
            provenance=meta.provenance,
            persisted=meta.persisted,
            value=value,
        )

    @classmethod
    def from_meta(cls, meta: EntryMeta, value: bytes) -> Entry:
        return cls(
            content_type=meta.content_type,
            size_bytes=meta.size_bytes,
            created_at_ms=meta.created_at_ms,
            fresh_until_ms=meta.fresh_until_ms,
            stale_until_ms=meta.stale_until_ms,
            version=meta.version,
            checksum=meta.checksum,
            tags=list(meta.tags),
            subjects=list(meta.subjects),
            provenance=meta.provenance,
            persisted=meta.persisted,
            value=bytes(value),
        )

    @property
    def bytes(self) -> builtins.bytes:
        return self.value

    @property
    def text(self) -> str:
        return self.value.decode("utf-8")

    @property
    def json(self) -> Any:
        return json.loads(self.value.decode("utf-8"))


    def to_dict(self) -> dict[str, Any]:
        """Return a plain dict keeping ``value`` as raw bytes (not JSON-safe)."""
        result = {name: _json_safe(getattr(self, name)) for name in EntryMeta._fields}
        result["value"] = self.value
        return result


@dataclass
class GetResult(_ModelMapping):
    """Result of ``CacheClient.get`` and ``CacheClient.get_or_load``.

    ``loaded`` is ``True`` only when ``get_or_load`` ran its loader and stored
    the value in this call.  It is ``False`` on cache hits and plain ``get``.
    """

    state: str = "miss"
    entry: Entry | None = None
    loaded: bool = False

    _fields: ClassVar[tuple[str, ...]] = ("state", "entry", "loaded")

    @classmethod
    def from_wire(cls, data: Any) -> GetResult:
        if not isinstance(data, Mapping):
            raise ValueError("get response must be a JSON object")
        state = data.get("state")
        if state not in ("fresh", "stale", "miss"):
            raise ValueError(f"invalid get state: {state!r}")
        if state == "miss":
            return cls(state="miss", entry=None, loaded=False)
        raw_entry = data.get("entry")
        if raw_entry is None:
            # ``entry`` is optional on the wire.  A stale entry that the daemon
            # declines to serve (allow_stale=false) is reported as a miss.
            return cls(state="miss", entry=None, loaded=False)
        return cls(
            state=state,
            entry=Entry.from_wire(raw_entry),
            loaded=bool(data.get("loaded", False)),
        )

    @property
    def hit(self) -> bool:
        return self.state in ("fresh", "stale") and self.entry is not None

    @property
    def bytes(self) -> builtins.bytes | None:
        return self.entry.value if self.entry is not None else None

    @property
    def value(self) -> builtins.bytes | None:
        return self.entry.value if self.entry is not None else None

    @property
    def text(self) -> str | None:
        return self.entry.text if self.entry is not None else None

    @property
    def json(self) -> Any:
        return self.entry.json if self.entry is not None else None


@dataclass
class SetResult(_ModelMapping):
    """Result of ``CacheClient.set``."""

    stored: bool = False
    persisted: bool = False
    entry: EntryMeta = field(default_factory=EntryMeta)

    _fields: ClassVar[tuple[str, ...]] = ("stored", "persisted", "entry")

    @classmethod
    def from_wire(cls, data: Any) -> SetResult:
        if not isinstance(data, Mapping):
            raise ValueError("set response must be a JSON object")
        stored = data.get("stored")
        if not isinstance(stored, bool):
            raise ValueError("set response 'stored' must be a boolean")
        raw_entry = data.get("entry")
        if raw_entry is None:
            raise ValueError("set response is missing entry metadata")
        return cls(
            stored=stored,
            persisted=bool(data.get("persisted", False)),
            entry=EntryMeta.from_wire(raw_entry),
        )


@dataclass
class DeleteResult(_ModelMapping):
    """Result of ``CacheClient.delete``."""

    deleted: bool = False

    _fields: ClassVar[tuple[str, ...]] = ("deleted",)

    @classmethod
    def from_wire(cls, data: Any) -> DeleteResult:
        if not isinstance(data, Mapping):
            raise ValueError("delete response must be a JSON object")
        return cls(deleted=bool(data.get("deleted", False)))


@dataclass
class InvalidateResult(_ModelMapping):
    """Result of ``CacheClient.invalidate``."""

    generations: dict[str, int] = field(default_factory=dict)

    _fields: ClassVar[tuple[str, ...]] = ("generations",)

    @classmethod
    def from_wire(cls, data: Any) -> InvalidateResult:
        if not isinstance(data, Mapping):
            raise ValueError("invalidate response must be a JSON object")
        raw = data.get("generations", {})
        if raw is None:
            raw = {}
        if not isinstance(raw, Mapping):
            raise ValueError("invalidate response generations must be a JSON object")
        generations: dict[str, int] = {}
        for key, value in raw.items():
            if not isinstance(key, str) or isinstance(value, bool) or not isinstance(value, int):
                raise ValueError("invalid generations map in invalidate response")
            generations[key] = value
        return cls(generations=generations)


@dataclass
class EraseResult(_ModelMapping):
    """Result of ``CacheClient.erase``."""

    erased_entries: int = 0

    _fields: ClassVar[tuple[str, ...]] = ("erased_entries",)

    @classmethod
    def from_wire(cls, data: Any) -> EraseResult:
        if not isinstance(data, Mapping):
            raise ValueError("erase response must be a JSON object")
        return cls(erased_entries=_wire_int(data.get("erased_entries"), "erased_entries"))


@dataclass
class PruneResult(_ModelMapping):
    """Result of ``CacheClient.prune``."""

    erased_entries: int = 0

    _fields: ClassVar[tuple[str, ...]] = ("erased_entries",)

    @classmethod
    def from_wire(cls, data: Any) -> PruneResult:
        if not isinstance(data, Mapping):
            raise ValueError("prune response must be a JSON object")
        return cls(erased_entries=_wire_int(data.get("erased_entries"), "erased_entries"))


@dataclass
class ReleaseResult(_ModelMapping):
    """Result of ``CacheClient.release_lease``."""

    released: bool = False

    _fields: ClassVar[tuple[str, ...]] = ("released",)

    @classmethod
    def from_wire(cls, data: Any) -> ReleaseResult:
        if not isinstance(data, Mapping):
            raise ValueError("lease release response must be a JSON object")
        return cls(released=bool(data.get("released", False)))


class StatsResult(dict[str, Any]):
    """Stats returned by ``CacheClient.stats``.

    Subclasses ``dict`` for wire compatibility (``stats["core"]``) and adds
    attribute access for the standard sections (``stats.core``).
    """

    def __init__(self, data: Any = None, **kwargs: Any) -> None:
        if data is None:
            data = {}
        if not isinstance(data, Mapping):
            raise ValueError("stats response must be a JSON object")
        super().__init__(data)
        for key, value in kwargs.items():
            self[key] = value

    @property
    def core(self) -> dict[str, Any]:
        value = self.get("core", {})
        return value if isinstance(value, dict) else {}

    @property
    def disk(self) -> dict[str, Any]:
        value = self.get("disk", {})
        return value if isinstance(value, dict) else {}

    @property
    def server(self) -> dict[str, Any]:
        value = self.get("server", {})
        return value if isinstance(value, dict) else {}

    @classmethod
    def from_wire(cls, data: Any) -> StatsResult:
        return cls(data)

    def to_dict(self) -> dict[str, Any]:
        result: dict[str, Any] = _json_safe(dict(self))
        return result

    def to_wire(self) -> dict[str, Any]:
        result: dict[str, Any] = _json_safe(dict(self))
        return result
