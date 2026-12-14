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

import importlib
import io
import json
import os
import sys
import traceback
from pathlib import Path
from typing import Any

# Save the original stdout fd for clean JSON protocol responses and redirect
# fd 1 -> fd 2 so C/C++ libraries (like Filament's FEngine banner) write to
# stderr instead of polluting the protocol stream.
_PROTO_FD = os.dup(1)
os.dup2(2, 1)
_PROTO_OUT = os.fdopen(_PROTO_FD, "w", encoding="utf-8", buffering=1)
# Always read newline-delimited JSON requests as UTF-8 (Windows defaults sys.stdin
# to cp1252, which turns UTF-8 em dashes/smart quotes/emoji into mojibake or errors).
_PROTO_IN = io.TextIOWrapper(sys.stdin.buffer, encoding="utf-8")

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco  # noqa: E402
import mujoco_gpu  # noqa: E402

SCRIPT_MODULES: dict[str, str] = {
    "mujoco_render.py": "mujoco_render",
    "mujoco_dice.py": "mujoco_dice",
    "mujoco_jenga.py": "mujoco_jenga",
    "media_studio.py": "media_studio",
}


def _send(obj: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(obj) + "\n")
    _PROTO_OUT.flush()


def main() -> int:
    # Warm up Filament PBR context and hardware H.264 encoder probe ONCE.
    renderer = mujoco_gpu.renderer_backend_name()
    encoder = mujoco_gpu.detect_h264_encoder()

    # Pre-import all render script modules so first render is instant.
    loaded: dict[str, Any] = {}
    for script_name, mod_name in SCRIPT_MODULES.items():
        loaded[script_name] = importlib.import_module(mod_name)

    _send(
        {
            "ready": True,
            "mujoco": mujoco.__version__,
            "renderer": renderer,
            "encoder": encoder,
        }
    )

    for raw_line in _PROTO_IN:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            script = str(req.get("script", ""))
            payload = req.get("payload")
            if script not in loaded:
                _send({"ok": False, "error": f"unknown script: {script}"})
                continue
            if not isinstance(payload, dict):
                _send({"ok": False, "error": "payload must be a JSON object"})
                continue
            result = loaded[script].run_request(payload)
            _send(result)
        except ValueError as exc:
            _send({"ok": False, "error": str(exc)})
        except Exception as exc:
            sys.stderr.write(traceback.format_exc())
            sys.stderr.flush()
            _send({"ok": False, "error": f"{type(exc).__name__}: {exc}", "fatal": True})
            return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
