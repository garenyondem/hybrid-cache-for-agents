"""Independent client process for suite B concurrency and lease tests.

Invoked by suite_b_helpers.run_worker_batch as:
    python suite_b_worker.py <args.json> <result.json>

Uses only Python stdlib + direct HTTP (no product client library).
"""

from __future__ import annotations

import base64
import json
import os
import sys
import time
import traceback
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from suite_b_helpers import Api, read_discovery  # noqa: E402


def b64e(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def b64d(text: str) -> bytes:
    return base64.b64decode(text)


def write_result(path, data) -> None:
    target = Path(path)
    tmp = Path(str(target) + ".tmp")
    tmp.write_text(json.dumps(data), encoding="utf-8")
    os.replace(tmp, target)


class WorkerFailure(Exception):
    pass


def acquire_with_wait(api: Api, namespace: str, key: str, lease_ms: int,
                      wait_timeout_ms: int, stats: dict) -> tuple[str, dict]:
    deadline = time.monotonic() + wait_timeout_ms / 1000.0
    while True:
        if time.monotonic() > deadline:
            raise WorkerFailure(f"lease wait timed out after {wait_timeout_ms} ms")
        resp = api.post(
            "/v1/lease/acquire",
            {"namespace": namespace, "key": key, "allow_stale": False, "lease_ms": lease_ms},
        )
        if resp.status != 200:
            raise WorkerFailure(f"lease/acquire returned HTTP {resp.status}: {resp.text[:300]}")
        body = resp.json()
        if not isinstance(body, dict):
            raise WorkerFailure("lease/acquire returned non-object body")
        status = body.get("status")
        if status == "hit":
            return "hit", body
        if status == "acquired":
            lease_id = body.get("lease_id")
            if not isinstance(lease_id, str) or not lease_id:
                raise WorkerFailure("lease/acquire status=acquired without lease_id")
            return "acquired", body
        if status == "wait":
            stats["waits"] += 1
            if stats.get("first_wait") is None:
                stats["first_wait"] = {
                    "retry_after_ms": body.get("retry_after_ms"),
                    "expires_at_ms": body.get("expires_at_ms"),
                }
            ra = body.get("retry_after_ms")
            delay = ra / 1000.0 if isinstance(ra, (int, float)) and ra > 0 else 0.05
            time.sleep(min(max(delay, 0.005), 0.25))
            continue
        raise WorkerFailure(f"lease/acquire returned unknown status {status!r}")


def mode_lease_get_or_load(api: Api, args: dict) -> dict:
    namespace = args["namespace"]
    key = args["key"]
    stats = {"waits": 0, "first_wait": None}
    started = time.time()
    status, body = acquire_with_wait(
        api, namespace, key, args.get("lease_ms", 30000), args.get("wait_timeout_ms", 30000), stats
    )
    if status == "hit":
        entry = body.get("entry") or {}
        value = b64d(entry["value"]).decode("utf-8")
        return {
            "loaded": False,
            "hit": True,
            "value": value,
            "state": body.get("state"),
            "waits": stats["waits"],
            "first_wait": stats["first_wait"],
            "finished_at": time.time(),
            "elapsed_ms": (time.time() - started) * 1000.0,
        }
    lease_id = body["lease_id"]
    value = f"{args.get('value_prefix', 'suite-b-loaded')}-{os.getpid()}"
    try:
        delay_ms = args.get("loader_delay_ms", 0)
        if delay_ms > 0:
            time.sleep(delay_ms / 1000.0)
        payload = {
            "namespace": namespace,
            "key": key,
            "value": b64e(value.encode("utf-8")),
            "ttl_ms": args.get("ttl_ms", 60000),
            "lease_id": lease_id,
        }
        if args.get("tags"):
            payload["tags"] = args["tags"]
        resp = api.post("/v1/set", payload)
        if resp.status != 200:
            raise WorkerFailure(f"set with lease_id returned HTTP {resp.status}: {resp.text[:300]}")
        rb = resp.json()
        if not isinstance(rb, dict) or not rb.get("stored"):
            raise WorkerFailure(f"set with lease_id did not report stored=true: {resp.text[:300]}")
        return {
            "loaded": True,
            "hit": False,
            "value": value,
            "waits": stats["waits"],
            "first_wait": stats["first_wait"],
            "finished_at": time.time(),
            "elapsed_ms": (time.time() - started) * 1000.0,
        }
    except Exception as exc:
        # Loader failed: release the lease so the next caller can proceed.
        try:
            api.post("/v1/lease/release", {"lease_id": lease_id})
        except Exception:
            pass
        raise WorkerFailure(f"loader failed: {exc}") from None


def mode_lease_get_or_load_error(api: Api, args: dict) -> tuple[int, dict]:
    namespace = args["namespace"]
    key = args["key"]
    stats = {"waits": 0, "first_wait": None}
    status, body = acquire_with_wait(
        api, namespace, key, args.get("lease_ms", 30000), args.get("wait_timeout_ms", 15000), stats
    )
    if status == "hit":
        return 0, {"acquired": False, "hit": True, "waits": stats["waits"], "finished_at": time.time()}
    lease_id = body["lease_id"]
    delay_ms = args.get("loader_delay_ms", 0)
    if delay_ms > 0:
        time.sleep(delay_ms / 1000.0)
    rel = api.post("/v1/lease/release", {"lease_id": lease_id})
    released = False
    if rel.status == 200:
        rb = rel.json()
        released = bool(isinstance(rb, dict) and rb.get("released"))
    return 3, {
        "acquired": True,
        "released": released,
        "release_status": rel.status,
        "waits": stats["waits"],
        "error": "simulated loader failure",
        "finished_at": time.time(),
    }


def mode_hold_lease(api: Api, args: dict) -> dict:
    namespace = args["namespace"]
    key = args["key"]
    lease_ms = args.get("lease_ms", 30000)
    resp = api.post(
        "/v1/lease/acquire",
        {"namespace": namespace, "key": key, "allow_stale": False, "lease_ms": lease_ms},
    )
    if resp.status != 200:
        raise WorkerFailure(f"lease/acquire returned HTTP {resp.status}: {resp.text[:300]}")
    body = resp.json()
    if not isinstance(body, dict) or body.get("status") != "acquired":
        raise WorkerFailure(f"holder expected status=acquired, got: {str(body)[:200]}")
    info = {
        "lease_id": body["lease_id"],
        "acquired_at": time.time(),
        "lease_ms": lease_ms,
        "expires_at_ms": body.get("expires_at_ms"),
    }
    target = Path(args["acquired_file"])
    tmp = Path(str(target) + ".tmp")
    tmp.write_text(json.dumps(info), encoding="utf-8")
    os.replace(tmp, target)
    # Stay alive until the parent kills this process.
    time.sleep(60)
    return {"note": "holder was not killed"}


def mode_set_key(api: Api, args: dict) -> dict:
    payload = {
        "namespace": args["namespace"],
        "key": args["key"],
        "value": b64e(args["value"].encode("utf-8")),
        "ttl_ms": args.get("ttl_ms", 60000),
    }
    resp = api.post("/v1/set", payload)
    if resp.status != 200:
        raise WorkerFailure(f"set returned HTTP {resp.status}: {resp.text[:300]}")
    body = resp.json()
    if not isinstance(body, dict):
        raise WorkerFailure("set returned non-object body")
    return {
        "stored": bool(body.get("stored")),
        "persisted": bool(body.get("persisted")),
        "finished_at": time.time(),
    }


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("usage: suite_b_worker.py <args.json> <result.json>", file=sys.stderr)
        return 4
    args_path, result_path = argv[1], argv[2]
    try:
        spec = json.loads(Path(args_path).read_text(encoding="utf-8"))
        start_at = spec.get("start_at") or 0
        if start_at:
            delay = float(start_at) - time.time()
            if delay > 0:
                time.sleep(delay)
        home = spec["home"]
        mode = spec["mode"]
        disc = read_discovery(home)
        api = Api(disc["url"], disc.get("token"), timeout=15.0)
        if mode == "lease_get_or_load":
            code, result = 0, mode_lease_get_or_load(api, spec)
        elif mode == "lease_get_or_load_error":
            code, result = mode_lease_get_or_load_error(api, spec)
        elif mode == "hold_lease":
            code, result = 0, mode_hold_lease(api, spec)
        elif mode == "set_key":
            code, result = 0, mode_set_key(api, spec)
        else:
            raise WorkerFailure(f"unknown worker mode {mode!r}")
        write_result(result_path, result)
        return code
    except Exception as exc:
        try:
            write_result(result_path, {"ok": False, "error": str(exc), "traceback": traceback.format_exc()})
        except Exception:
            pass
        print(f"worker error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
