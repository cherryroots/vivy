#!/usr/bin/env python3
"""Persistent hot Python worker process for Vivy's GPU render server.

Keeps Python, MuJoCo, Filament PBR (`mjrf.Context`), NumPy, Pillow, hardware
encoder detection, and all 5 `mujoco_*.py` modules warm in memory so renders
skip the ~1.2-1.5s Python cold-start penalty on every request.

Protocol (newline-delimited JSON on original stdin/stdout):
  - At startup, redirects OS fd 1 -> fd 2 so Filament/MuJoCo C++ stdout logs
    never corrupt the JSON protocol stream on `proto_out`.
  - Emits one startup line:
      {"ready": true, "mujoco": "4.1.0", "renderer": "filament", "encoder": "h264_amf"}
  - For each request line `{"script": "mujoco_dice.py", "payload": {...}}`:
      emits one JSON line with the script's `run_request(payload)` dict.
"""

from __future__ import annotations

import gc
import importlib
import io
import json
import os
import sys
import traceback
from pathlib import Path
from typing import Any, TextIO

SCRIPTS_DIR = Path(__file__).resolve().parent

SCRIPT_MODULES: dict[str, str] = {
    "mujoco_render.py": "mujoco_render",
    "mujoco_dice.py": "mujoco_dice",
    "mujoco_jenga.py": "mujoco_jenga",
    "media_studio.py": "media_studio",
}


def _send_line(out_stream: TextIO, obj: dict[str, Any]) -> None:
    try:
        encoded = json.dumps(obj, allow_nan=False)
    except ValueError as exc:
        encoded = json.dumps(
            {"ok": False, "error": str(exc) or type(exc).__name__},
            allow_nan=False,
        )
    out_stream.write(encoded + "\n")
    out_stream.flush()


def _parse_request_line(line: str) -> tuple[str, dict[str, Any]]:
    req = json.loads(line)
    if not isinstance(req, dict):
        raise ValueError("request must be a JSON object")
    raw_script = req.get("script")
    if not isinstance(raw_script, str) or not raw_script:
        raise ValueError("script must be a non-empty string")
    payload = req.get("payload")
    if not isinstance(payload, dict):
        raise ValueError("payload must be a JSON object")
    return raw_script, payload


def serve_stream(
    in_stream: TextIO,
    out_stream: TextIO,
    loaded: dict[str, Any],
    *,
    err_stream: TextIO | None = None,
) -> int:
    """Process newline-delimited JSON render requests from `in_stream` to `out_stream`."""
    err = err_stream if err_stream is not None else sys.stderr
    for raw_line in in_stream:
        line = raw_line.strip()
        if not line:
            continue
        try:
            script, payload = _parse_request_line(line)
            if script not in loaded:
                _send_line(out_stream, {"ok": False, "error": f"unknown script: {script}"})
                continue
            try:
                result = loaded[script].run_request(payload)
            except TypeError as exc:
                # Coerce bad scalar types in request payloads to ValueError so the warm
                # worker is not killed by malformed client inputs.
                raise ValueError(str(exc) or "invalid scalar type in payload") from exc
            if not isinstance(result, dict):
                raise RuntimeError(f"{script} returned non-dict result: {type(result).__name__}")
            _send_line(out_stream, result)
        except ValueError as exc:
            _send_line(out_stream, {"ok": False, "error": str(exc) or type(exc).__name__})
        except Exception as exc:  # noqa: BLE001
            err.write(traceback.format_exc())
            err.flush()
            _send_line(
                out_stream,
                {
                    "ok": False,
                    "error": f"{type(exc).__name__}: {exc}",
                    "fatal": True,
                },
            )
            return 1
        finally:
            gc.collect()
    return 0


def main() -> int:
    # Save the original stdout fd for clean JSON protocol responses and redirect
    # fd 1 -> fd 2 BEFORE importing mujoco_gpu / mujoco so C/C++ stdout logs
    # never pollute the JSON protocol stream.
    proto_fd = os.dup(1)
    os.dup2(2, 1)
    proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
    # Always read newline-delimited JSON requests as UTF-8 (Windows defaults sys.stdin
    # to cp1252, which turns UTF-8 em dashes/smart quotes/emoji into mojibake or errors).
    proto_in = io.TextIOWrapper(sys.stdin.buffer, encoding="utf-8")

    try:
        if str(SCRIPTS_DIR) not in sys.path:
            sys.path.insert(0, str(SCRIPTS_DIR))

        # Import mujoco_gpu BEFORE mujoco so MUJOCO_GL=osmesa is configured on Linux.
        import mujoco_gpu

        mujoco = importlib.import_module("mujoco")

        # Warm up Filament PBR context and hardware H.264 encoder probe ONCE.
        renderer = mujoco_gpu.renderer_backend_name()
        encoder = mujoco_gpu.detect_h264_encoder()

        # Pre-import all render script modules so first render is instant.
        loaded: dict[str, Any] = {}
        for script_name, mod_name in SCRIPT_MODULES.items():
            loaded[script_name] = importlib.import_module(mod_name)

        _send_line(
            proto_out,
            {
                "ready": True,
                "mujoco": mujoco.__version__,
                "renderer": renderer,
                "encoder": encoder,
            },
        )

        return serve_stream(proto_in, proto_out, loaded, err_stream=sys.stderr)
    finally:
        try:
            proto_out.flush()
        except OSError:
            pass
        try:
            os.dup2(proto_fd, 1)
        except OSError:
            pass
        try:
            proto_out.close()
        except OSError:
            pass


if __name__ == "__main__":
    sys.exit(main())
