#!/usr/bin/env python3
"""Remote MuJoCo GPU worker HTTP server (designed for Tailscale offload).

Binds strictly to a specific host IP (e.g. your PC's Tailscale 100.x.y.z IP), verifies a
Bearer token, runs only whitelisted `scripts/mujoco_*.py` scripts in isolated temp dirs,
and returns their JSON output plus base64-encoded rendered files (MP4/PNG).

Usage:
  python scripts/mujoco_remote_worker.py --host 100.x.y.z --port 8765 --token <secret>
"""

import argparse
import base64
import hmac
import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ALLOWED_SCRIPTS = {
    "mujoco_render.py",
    "mujoco_dice.py",
    "mujoco_jenga.py",
    "media_studio.py",
}

MAX_BODY_BYTES = 48 * 1024 * 1024
MAX_CONCURRENT = 2
SCRIPTS_DIR = Path(__file__).resolve().parent


def make_handler(token: str, python_exe: str, timeout_secs: int):
    semaphore = threading.Semaphore(MAX_CONCURRENT)

    class WorkerHandler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            sys.stderr.write(f"[mujoco-worker] {self.address_string()} - {fmt % args}\n")
            sys.stderr.flush()

        def _send_json(self, status: int, body: dict) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _check_auth(self) -> bool:
            if not token:
                return True
            auth = self.headers.get("Authorization", "")
            expected = f"Bearer {token}"
            return hmac.compare_digest(auth.encode("utf-8"), expected.encode("utf-8"))

        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/health":
                self._send_json(200, {"ok": True, "status": "ready"})
                return
            self._send_json(404, {"ok": False, "error": "not found"})

        def do_POST(self) -> None:  # noqa: N802
            if self.path != "/run":
                self._send_json(404, {"ok": False, "error": "not found"})
                return
            if not self._check_auth():
                self._send_json(401, {"ok": False, "error": "unauthorized"})
                return

            try:
                length = int(self.headers.get("Content-Length", "0"))
            except ValueError:
                self._send_json(400, {"ok": False, "error": "invalid content-length"})
                return
            if length <= 0 or length > MAX_BODY_BYTES:
                self._send_json(413, {"ok": False, "error": "payload too large or empty"})
                return

            try:
                req = json.loads(self.rfile.read(length).decode("utf-8"))
            except Exception as exc:  # noqa: BLE001
                self._send_json(400, {"ok": False, "error": f"invalid json: {exc}"})
                return

            script_name = os.path.basename(str(req.get("script", "")))
            if script_name not in ALLOWED_SCRIPTS:
                self._send_json(400, {"ok": False, "error": f"script {script_name!r} not allowed"})
                return
            script_path = SCRIPTS_DIR / script_name
            if not script_path.exists():
                self._send_json(500, {"ok": False, "error": f"missing script {script_name}"})
                return

            payload = req.get("payload")
            if not isinstance(payload, dict):
                self._send_json(400, {"ok": False, "error": "payload must be a JSON object"})
                return
            input_files = req.get("input_files") or {}
            output_keys = req.get("output_keys") or []

            with semaphore, tempfile.TemporaryDirectory(prefix="vivy-mujoco-") as tmp:
                tmp_path = Path(tmp)
                # Write staged input files (e.g. avatar PNGs).
                staged_inputs: dict[str, str] = {}
                for name, b64 in input_files.items():
                    safe_name = os.path.basename(str(name))
                    if not safe_name:
                        continue
                    dest = tmp_path / f"in_{safe_name}"
                    dest.write_bytes(base64.b64decode(b64))
                    staged_inputs[safe_name] = str(dest)

                # Rewrite @input:<name> placeholders in fighters[].avatar_png, input_files[], and input_file.
                fighters = payload.get("fighters")
                if isinstance(fighters, list):
                    for fighter in fighters:
                        if isinstance(fighter, dict):
                            av = fighter.get("avatar_png")
                            if isinstance(av, str) and av.startswith("@input:"):
                                key = av[len("@input:") :]
                                if key in staged_inputs:
                                    fighter["avatar_png"] = staged_inputs[key]

                in_list = payload.get("input_files")
                if isinstance(in_list, list):
                    for idx, item in enumerate(in_list):
                        if isinstance(item, str) and item.startswith("@input:"):
                            key = item[len("@input:") :]
                            if key in staged_inputs:
                                in_list[idx] = staged_inputs[key]

                in_single = payload.get("input_file")
                if isinstance(in_single, str) and in_single.startswith("@input:"):
                    key = in_single[len("@input:") :]
                    if key in staged_inputs:
                        payload["input_file"] = staged_inputs[key]

                # Allocate local temp paths for requested output keys, preserving safe extensions.
                out_paths: dict[str, Path] = {}
                for key in output_keys:
                    if not isinstance(key, str):
                        continue
                    req_val = payload.get(key)
                    ext = ""
                    if isinstance(req_val, str):
                        cand = Path(req_val).suffix.lower()
                        if cand.startswith(".") and 2 <= len(cand) <= 9 and cand[1:].isalnum():
                            ext = cand
                    if not ext:
                        if "mp4" in key:
                            ext = ".mp4"
                        elif "gif" in key:
                            ext = ".gif"
                        elif "audio" in key:
                            ext = ".mp3"
                        else:
                            ext = ".png"
                    p = tmp_path / f"out_{key}{ext}"
                    payload[key] = str(p)
                    out_paths[key] = p

                try:
                    proc = subprocess.run(
                        [python_exe, str(script_path)],
                        input=json.dumps(payload).encode("utf-8"),
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        timeout=timeout_secs,
                        check=False,
                    )
                except subprocess.TimeoutExpired:
                    self._send_json(504, {"ok": False, "error": f"{script_name} timed out"})
                    return

                stdout = proc.stdout.decode("utf-8", errors="replace").strip()
                stderr = proc.stderr.decode("utf-8", errors="replace").strip()
                try:
                    result = json.loads(stdout)
                except Exception:  # noqa: BLE001
                    self._send_json(
                        502,
                        {
                            "ok": False,
                            "error": f"{script_name} exited {proc.returncode}: {stderr or stdout}",
                        },
                    )
                    return

                if not result.get("ok"):
                    self._send_json(200, {"ok": False, "error": result.get("error", "render failed")})
                    return

                files: dict[str, str] = {}
                for key, path in out_paths.items():
                    if path.exists() and path.stat().st_size > 0:
                        files[key] = base64.b64encode(path.read_bytes()).decode("ascii")

                self._send_json(200, {"ok": True, "result": result, "files": files})

    return WorkerHandler


def main() -> int:
    parser = argparse.ArgumentParser(description="Vivy remote MuJoCo GPU worker")
    parser.add_argument("--host", default=os.environ.get("VIVY_WORKER_HOST", "127.0.0.1"))
    parser.add_argument("--port", type=int, default=int(os.environ.get("VIVY_WORKER_PORT", "8765")))
    parser.add_argument("--token", default=os.environ.get("VIVY_MUJOCO_REMOTE_TOKEN", ""))
    parser.add_argument("--python", default=sys.executable)
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()

    server = ThreadingHTTPServer((args.host, args.port), make_handler(args.token, args.python, args.timeout))
    print(f"Vivy MuJoCo worker listening on http://{args.host}:{args.port} (python: {args.python})", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
