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

ALLOWED_OUTPUT_KEYS = frozenset({
    "output_mp4",
    "output_png",
    "output_file",
    "output_gif",
    "output_audio",
    "preview_png",
    "keyframe_png",
    "final_keyframe_png",
})

MAX_BODY_BYTES = 280 * 1024 * 1024
MAX_CONCURRENT = 2
MIN_TOKEN_LEN = 16
BODY_READ_TIMEOUT_SECS = 30.0
MIN_RENDER_TIMEOUT_SECS = 5
MAX_RENDER_TIMEOUT_SECS = 300
SCRIPTS_DIR = Path(__file__).resolve().parent


def _resolve_staged_input(val: object, staged_inputs: dict[str, str], field: str) -> str:
    if not isinstance(val, str):
        raise ValueError(f"{field} must be a staged @input:<key> string")
    if not val.startswith("@input:"):
        raise ValueError(
            f"{field} must reference a staged @input:<key>; raw host paths are not allowed"
        )
    key = val[len("@input:") :]
    if key not in staged_inputs:
        raise ValueError(f"{field} references unknown staged input {key!r}")
    return staged_inputs[key]


def prepare_payload_paths(
    payload: dict,
    staged_inputs: dict[str, str],
    output_keys: list,
    tmp_path: Path,
) -> dict[str, Path]:
    if not isinstance(output_keys, list):
        raise ValueError("output_keys must be a list of allowed output key names")
    validated_keys: list[str] = []
    for key in output_keys:
        if not isinstance(key, str) or key not in ALLOWED_OUTPUT_KEYS:
            raise ValueError(f"output key {key!r} is not allowed")
        validated_keys.append(key)

    # Validate & rewrite @input:<name> placeholders in fighters[].avatar_png, input_files[], and input_file.
    fighters = payload.get("fighters")
    if isinstance(fighters, list):
        for fighter in fighters:
            if isinstance(fighter, dict) and fighter.get("avatar_png") is not None:
                fighter["avatar_png"] = _resolve_staged_input(
                    fighter["avatar_png"], staged_inputs, "fighters[].avatar_png"
                )

    if "input_files" in payload and payload["input_files"] is not None:
        in_list = payload["input_files"]
        if not isinstance(in_list, list):
            raise ValueError("payload.input_files must be a list")
        for idx, item in enumerate(in_list):
            in_list[idx] = _resolve_staged_input(item, staged_inputs, "input_files[]")

    if "input_file" in payload and payload["input_file"] is not None:
        payload["input_file"] = _resolve_staged_input(
            payload["input_file"], staged_inputs, "input_file"
        )

    # Reject any non-null output path key in payload that was not requested in output_keys.
    requested_set = set(validated_keys)
    for allowed_key in ALLOWED_OUTPUT_KEYS:
        if allowed_key in payload and allowed_key not in requested_set:
            if payload[allowed_key] is None:
                del payload[allowed_key]
            else:
                raise ValueError(
                    f"payload output key {allowed_key!r} must be listed in output_keys"
                )

    # Allocate local temp paths for requested output keys, preserving safe extensions.
    out_paths: dict[str, Path] = {}
    for key in validated_keys:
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
    return out_paths


def is_valid_token(token: str) -> bool:
    return isinstance(token, str) and len(token.strip()) >= MIN_TOKEN_LEN


def make_handler(token: str, python_exe: str, timeout_secs: int):
    semaphore = threading.Semaphore(MAX_CONCURRENT)
    expected_token = (token or "").strip()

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
            if len(expected_token) < MIN_TOKEN_LEN:
                return False
            auth = self.headers.get("Authorization", "")
            expected = f"Bearer {expected_token}"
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

            with semaphore:
                self.connection.settimeout(BODY_READ_TIMEOUT_SECS)
                try:
                    req = json.loads(self.rfile.read(length).decode("utf-8"))
                except TimeoutError:
                    self._send_json(408, {"ok": False, "error": "timed out reading request body"})
                    return
                except Exception as exc:  # noqa: BLE001
                    self._send_json(400, {"ok": False, "error": f"invalid json: {exc}"})
                    return

                if not isinstance(req, dict):
                    self._send_json(400, {"ok": False, "error": "request body must be a JSON object"})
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
                input_files = req.get("input_files")
                if input_files is None:
                    input_files = {}
                elif not isinstance(input_files, dict):
                    self._send_json(400, {"ok": False, "error": "input_files must be a JSON object"})
                    return
                output_keys = req.get("output_keys")
                if output_keys is None:
                    output_keys = []
                elif not isinstance(output_keys, list):
                    self._send_json(400, {"ok": False, "error": "output_keys must be a JSON array"})
                    return

                with tempfile.TemporaryDirectory(prefix="vivy-mujoco-") as tmp:
                    tmp_path = Path(tmp)
                    # Write staged input files (e.g. avatar PNGs).
                    staged_inputs: dict[str, str] = {}
                    for name, b64 in input_files.items():
                        safe_name = os.path.basename(str(name))
                        if not safe_name or safe_name in (".", ".."):
                            self._send_json(400, {"ok": False, "error": f"invalid input file name {name!r}"})
                            return
                        if not isinstance(b64, str):
                            self._send_json(
                                400, {"ok": False, "error": f"invalid base64 for input {safe_name!r}"}
                            )
                            return
                        try:
                            raw_bytes = base64.b64decode(b64, validate=True)
                        except Exception as exc:  # noqa: BLE001
                            self._send_json(
                                400, {"ok": False, "error": f"invalid base64 for input {safe_name!r}: {exc}"}
                            )
                            return
                        dest = tmp_path / f"in_{safe_name}"
                        dest.write_bytes(raw_bytes)
                        staged_inputs[safe_name] = str(dest)

                    try:
                        out_paths = prepare_payload_paths(payload, staged_inputs, output_keys, tmp_path)
                    except ValueError as exc:
                        self._send_json(400, {"ok": False, "error": str(exc)})
                        return

                    req_timeout = timeout_secs
                    raw_timeout = req.get("timeout_secs")
                    if isinstance(raw_timeout, (int, float)) and not isinstance(raw_timeout, bool):
                        max_t = max(timeout_secs, MAX_RENDER_TIMEOUT_SECS)
                        req_timeout = max(MIN_RENDER_TIMEOUT_SECS, min(max_t, int(raw_timeout)))

                    try:
                        sub_env = os.environ.copy()
                        sub_env["PYTHONUTF8"] = "1"
                        sub_env["PYTHONIOENCODING"] = "utf-8"
                        proc = subprocess.run(
                            [python_exe, str(script_path)],
                            input=json.dumps(payload).encode("utf-8"),
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            env=sub_env,
                            timeout=req_timeout,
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

    if not is_valid_token(args.token):
        sys.stderr.write(
            f"error: --token / VIVY_MUJOCO_REMOTE_TOKEN must be at least {MIN_TOKEN_LEN} non-whitespace characters\n"
        )
        return 2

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
