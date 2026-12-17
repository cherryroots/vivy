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
import math
import os
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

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
MAX_OUTPUT_BYTES = 180 * 1024 * 1024
MAX_CONCURRENT = 2
MIN_TOKEN_LEN = 16
BODY_READ_TIMEOUT_SECS = 30.0
MIN_RENDER_TIMEOUT_SECS = 5
MAX_RENDER_TIMEOUT_SECS = 300
SCRIPTS_DIR = Path(__file__).resolve().parent


class BodyReadError(Exception):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.message = message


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

    # Validate & rewrite @input:<name> placeholders in input_files[] and input_file.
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


def parse_timeout_secs(raw_timeout: object, default_timeout: int) -> int:
    if raw_timeout is None:
        return default_timeout
    if isinstance(raw_timeout, bool) or not isinstance(raw_timeout, (int, float)):
        raise ValueError("timeout_secs must be a finite number")
    val = float(raw_timeout)
    if not math.isfinite(val):
        raise ValueError("timeout_secs must be a finite number")
    max_t = max(default_timeout, MAX_RENDER_TIMEOUT_SECS)
    return max(MIN_RENDER_TIMEOUT_SECS, min(max_t, int(val)))


def read_http_body(
    rfile: Any,
    headers: Any,
    conn: Any = None,
    *,
    max_bytes: int = MAX_BODY_BYTES,
    deadline_secs: float = BODY_READ_TIMEOUT_SECS,
) -> bytes:
    """Read an HTTP request body (Content-Length or chunked) under overall deadline & size bounds."""
    deadline = time.monotonic() + deadline_secs

    def _refresh_timeout() -> None:
        remaining = deadline - time.monotonic()
        if remaining <= 0.0:
            raise BodyReadError(408, "timed out reading request body")
        if conn is not None:
            conn.settimeout(remaining)

    te = (headers.get("Transfer-Encoding") or "").strip()
    is_chunked = any(part.strip().lower() == "chunked" for part in te.split(",") if part.strip())

    try:
        if is_chunked:
            chunks: list[bytes] = []
            total = 0
            while True:
                _refresh_timeout()
                size_line = rfile.readline(1024)
                if not size_line or not size_line.endswith(b"\n"):
                    raise BodyReadError(400, "invalid chunked encoding")
                size_token = size_line.split(b";", 1)[0].strip()
                try:
                    chunk_size = int(size_token, 16)
                except ValueError as exc:
                    raise BodyReadError(400, "invalid chunk size") from exc
                if chunk_size < 0:
                    raise BodyReadError(400, "invalid negative chunk size")
                if total + chunk_size > max_bytes:
                    raise BodyReadError(413, "payload too large")
                if chunk_size == 0:
                    # Consume optional trailer lines until empty line
                    for _ in range(32):
                        _refresh_timeout()
                        trailer = rfile.readline(1024)
                        if trailer in (b"\r\n", b"\n", b""):
                            break
                    break
                remaining_chunk = chunk_size
                while remaining_chunk > 0:
                    _refresh_timeout()
                    part = rfile.read(min(65536, remaining_chunk))
                    if not part:
                        raise BodyReadError(400, "unexpected EOF in chunked body")
                    chunks.append(part)
                    remaining_chunk -= len(part)
                    total += len(part)
                _refresh_timeout()
                crlf = rfile.readline(4)
                if crlf not in (b"\r\n", b"\n"):
                    raise BodyReadError(400, "missing chunk CRLF terminator")
            if total == 0:
                raise BodyReadError(400, "empty request body")
            return b"".join(chunks)

        raw_cl = headers.get("Content-Length")
        if raw_cl is None:
            raise BodyReadError(411, "missing Content-Length")
        try:
            length = int(str(raw_cl).strip())
        except ValueError as exc:
            raise BodyReadError(400, "invalid content-length") from exc
        if length <= 0:
            raise BodyReadError(400, "empty or invalid content-length")
        if length > max_bytes:
            raise BodyReadError(413, "payload too large")

        buf = bytearray()
        remaining_bytes = length
        while remaining_bytes > 0:
            _refresh_timeout()
            part = rfile.read(min(65536, remaining_bytes))
            if not part:
                raise BodyReadError(400, "incomplete request body")
            buf.extend(part)
            remaining_bytes -= len(part)
        return bytes(buf)
    except TimeoutError as exc:
        raise BodyReadError(408, "timed out reading request body") from exc


def collect_output_files(
    out_paths: dict[str, Path],
    tmp_path: Path,
    *,
    max_output_bytes: int = MAX_OUTPUT_BYTES,
) -> dict[str, str]:
    """Safely read rendered outputs (rejecting symlinks, escapes, and oversized files)."""
    tmp_resolved = tmp_path.resolve()
    files: dict[str, str] = {}
    total_bytes = 0
    for key, path in out_paths.items():
        if path.is_symlink():
            raise ValueError(f"output {key!r} must not be a symlink")
        if not path.exists():
            continue
        st = path.lstat()
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise ValueError(f"output {key!r} must be a regular file")
        resolved = path.resolve(strict=True)
        if not resolved.is_relative_to(tmp_resolved):
            raise ValueError(f"output {key!r} escapes sandbox directory")
        if st.st_size <= 0:
            continue
        total_bytes += st.st_size
        if total_bytes > max_output_bytes:
            raise ValueError(f"rendered output exceeds {max_output_bytes} byte limit")
        files[key] = base64.b64encode(resolved.read_bytes()).decode("ascii")
    return files


def _run_subprocess_with_pgkill(
    cmd: list[str],
    *,
    input_bytes: bytes,
    env: dict[str, str],
    timeout_secs: int,
) -> tuple[int, bytes, bytes]:
    popen_kwargs: dict[str, Any] = {
        "stdin": subprocess.PIPE,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "env": env,
    }
    if os.name == "posix":
        popen_kwargs["start_new_session"] = True
    elif sys.platform == "win32":
        popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP  # type: ignore[attr-defined]

    proc = subprocess.Popen(cmd, **popen_kwargs)
    try:
        stdout, stderr = proc.communicate(input=input_bytes, timeout=timeout_secs)
        return proc.returncode, stdout, stderr
    except subprocess.TimeoutExpired:
        if os.name == "posix":
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
        elif sys.platform == "win32":
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        try:
            proc.kill()
        except OSError:
            pass
        try:
            proc.communicate(timeout=2)
        except Exception:
            pass
        raise


def is_valid_token(token: str) -> bool:
    return isinstance(token, str) and len(token.strip()) >= MIN_TOKEN_LEN


def make_handler(
    token: str,
    python_exe: str,
    timeout_secs: int,
    *,
    max_body_bytes: int = MAX_BODY_BYTES,
    body_read_timeout_secs: float = BODY_READ_TIMEOUT_SECS,
    max_output_bytes: int = MAX_OUTPUT_BYTES,
    max_concurrent: int = MAX_CONCURRENT,
):
    semaphore = threading.Semaphore(max_concurrent)
    expected_token = (token or "").strip()

    class WorkerHandler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            sys.stderr.write(f"[mujoco-worker] {self.address_string()} - {fmt % args}\n")
            sys.stderr.flush()

        def _send_json(self, status: int, body: dict) -> None:
            try:
                raw = json.dumps(body, allow_nan=False).encode("utf-8")
            except ValueError as exc:
                status = 502
                raw = json.dumps(
                    {"ok": False, "error": f"non-JSON-compliant response: {exc}"},
                    allow_nan=False,
                ).encode("utf-8")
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

        def do_GET(self) -> None:
            if self.path == "/health":
                self._send_json(200, {"ok": True, "status": "ready"})
                return
            self._send_json(404, {"ok": False, "error": "not found"})

        def do_POST(self) -> None:
            if self.path != "/run":
                self._send_json(404, {"ok": False, "error": "not found"})
                return
            if not self._check_auth():
                self._send_json(401, {"ok": False, "error": "unauthorized"})
                return

            # Enforce overall body deadline & MAX_BODY_BYTES BEFORE acquiring semaphore slots.
            try:
                raw_body = read_http_body(
                    self.rfile,
                    self.headers,
                    self.connection,
                    max_bytes=max_body_bytes,
                    deadline_secs=body_read_timeout_secs,
                )
            except BodyReadError as exc:
                self._send_json(exc.status, {"ok": False, "error": exc.message})
                return

            try:
                req = json.loads(raw_body.decode("utf-8"))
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

            try:
                req_timeout = parse_timeout_secs(req.get("timeout_secs"), timeout_secs)
            except ValueError as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
                return

            with semaphore, tempfile.TemporaryDirectory(prefix="vivy-mujoco-") as tmp:
                tmp_path = Path(tmp)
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

                try:
                    sub_env = os.environ.copy()
                    sub_env["PYTHONUTF8"] = "1"
                    sub_env["PYTHONIOENCODING"] = "utf-8"
                    returncode, out_bytes, err_bytes = _run_subprocess_with_pgkill(
                        [python_exe, str(script_path)],
                        input_bytes=json.dumps(payload, allow_nan=False).encode("utf-8"),
                        env=sub_env,
                        timeout_secs=req_timeout,
                    )
                except subprocess.TimeoutExpired:
                    self._send_json(504, {"ok": False, "error": f"{script_name} timed out"})
                    return

                stdout = out_bytes.decode("utf-8", errors="replace").strip()
                stderr = err_bytes.decode("utf-8", errors="replace").strip()
                try:
                    result = json.loads(stdout)
                except Exception:  # noqa: BLE001
                    self._send_json(
                        502,
                        {
                            "ok": False,
                            "error": f"{script_name} exited {returncode}: {stderr or stdout}",
                        },
                    )
                    return

                if not isinstance(result, dict) or not result.get("ok"):
                    err_val = result.get("error", "render failed") if isinstance(result, dict) else "render failed"
                    self._send_json(200, {"ok": False, "error": err_val})
                    return

                try:
                    files = collect_output_files(
                        out_paths,
                        tmp_path,
                        max_output_bytes=max_output_bytes,
                    )
                except ValueError as exc:
                    self._send_json(502, {"ok": False, "error": str(exc)})
                    return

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
