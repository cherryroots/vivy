"""Self-contained tests for `mujoco_hot_worker.py` and `mujoco_remote_worker.py`."""

from __future__ import annotations

import base64
import http.client
import io
import json
import os
import subprocess
import sys
import threading
import time
import types
from pathlib import Path

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco_hot_worker
import mujoco_remote_worker

# ---------------------------------------------------------------------------
# mujoco_hot_worker.py tests
# ---------------------------------------------------------------------------


def test_hot_worker_import_has_no_fd_or_mujoco_side_effects() -> None:
    code = (
        "import sys; "
        f"sys.path.insert(0, {str(SCRIPTS_DIR)!r}); "
        "import mujoco_hot_worker; "
        "assert 'mujoco' not in sys.modules; "
        "assert 'mujoco_gpu' not in sys.modules; "
        "print('CLEAN')"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "CLEAN"


def test_hot_worker_main_imports_mujoco_gpu_before_mujoco(tmp_path: Path) -> None:
    # Write stub mujoco + media_studio/render/dice/jenga modules to observe import order
    # and verify fd 1 -> fd 2 redirection happens before importing mujoco_gpu/mujoco.
    order_log = tmp_path / "order.txt"
    (tmp_path / "mujoco.py").write_text(
        f"import os\n"
        f"os.write(1, b'MUJOCO_CPP_NOISE\\n')\n"
        f"with open({str(order_log)!r}, 'a') as f:\n"
        f"    f.write('mujoco:' + os.environ.get('MUJOCO_GL', '') + '\\n')\n"
        f"__version__ = '0.0-stub'\n",
        encoding="utf-8",
    )
    (tmp_path / "mujoco_gpu.py").write_text(
        f"import os\n"
        f"os.environ['MUJOCO_GL'] = 'osmesa'\n"
        f"with open({str(order_log)!r}, 'a') as f:\n"
        f"    f.write('mujoco_gpu\\n')\n"
        f"renderer_backend_name = lambda: 'osmesa'\n"
        f"detect_h264_encoder = lambda: 'libx264'\n",
        encoding="utf-8",
    )
    for mod in ("mujoco_render", "mujoco_dice", "mujoco_jenga", "media_studio"):
        (tmp_path / f"{mod}.py").write_text(
            "run_request = lambda payload: {'ok': True, 'echo': payload}\n",
            encoding="utf-8",
        )

    runner_code = (
        f"import sys; from pathlib import Path; "
        f"sys.path.insert(0, {str(SCRIPTS_DIR)!r}); "
        f"import mujoco_hot_worker; "
        f"mujoco_hot_worker.SCRIPTS_DIR = Path({str(tmp_path)!r}); "
        f"sys.exit(mujoco_hot_worker.main())"
    )
    proc = subprocess.run(
        [sys.executable, "-c", runner_code],
        input=json.dumps({"script": "mujoco_dice.py", "payload": {"n": 1}}) + "\n",
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    lines = [json.loads(ln) for ln in proc.stdout.splitlines() if ln.strip()]
    assert lines[0]["ready"] is True
    assert lines[1] == {"ok": True, "echo": {"n": 1}}
    assert "MUJOCO_CPP_NOISE" in proc.stderr

    recorded = order_log.read_text(encoding="utf-8").splitlines()
    assert recorded[0] == "mujoco_gpu"
    assert recorded[1] == "mujoco:osmesa"


def test_hot_worker_serve_stream_survives_malformed_and_type_errors(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    gc_calls = 0
    orig_collect = mujoco_hot_worker.gc.collect

    def _counting_collect():
        nonlocal gc_calls
        gc_calls += 1
        return orig_collect()

    monkeypatch.setattr(mujoco_hot_worker.gc, "collect", _counting_collect)

    def _run_req(payload: dict):
        if payload.get("bad_scalar"):
            return int(payload["bad_scalar"])  # raises TypeError on list
        if payload.get("nan"):
            return {"ok": True, "v": float("nan")}
        return {"ok": True, "val": payload.get("val", 42)}

    loaded = {"mujoco_render.py": types.SimpleNamespace(run_request=_run_req)}
    requests = "\n".join(
        [
            "not-json",
            "[1, 2, 3]",
            json.dumps({"script": 123, "payload": {}}),
            json.dumps({"script": "unknown.py", "payload": {}}),
            json.dumps({"script": "mujoco_render.py", "payload": "bad"}),
            json.dumps({"script": "mujoco_render.py", "payload": {"bad_scalar": [1]}}),
            json.dumps({"script": "mujoco_render.py", "payload": {"nan": True}}),
            json.dumps({"script": "mujoco_render.py", "payload": {"val": 99}}),
        ]
    ) + "\n"

    in_stream = io.StringIO(requests)
    out_stream = io.StringIO()
    err_stream = io.StringIO()
    rc = mujoco_hot_worker.serve_stream(in_stream, out_stream, loaded, err_stream=err_stream)
    assert rc == 0
    assert gc_calls == 8

    responses = [json.loads(ln) for ln in out_stream.getvalue().splitlines() if ln.strip()]
    assert len(responses) == 8
    for resp in responses[:-1]:
        assert resp["ok"] is False
        assert "fatal" not in resp
    assert responses[-1] == {"ok": True, "val": 99}


def test_hot_worker_serve_stream_fatal_error_returns_1() -> None:
    def _boom(_payload: dict):
        raise RuntimeError("gpu driver lost")

    loaded = {"mujoco_render.py": types.SimpleNamespace(run_request=_boom)}
    out_stream = io.StringIO()
    err_stream = io.StringIO()
    rc = mujoco_hot_worker.serve_stream(
        io.StringIO(json.dumps({"script": "mujoco_render.py", "payload": {}}) + "\n"),
        out_stream,
        loaded,
        err_stream=err_stream,
    )
    assert rc == 1
    resp = json.loads(out_stream.getvalue().strip())
    assert resp["ok"] is False
    assert resp["fatal"] is True
    assert "RuntimeError: gpu driver lost" in resp["error"]


# ---------------------------------------------------------------------------
# mujoco_remote_worker.py tests
# ---------------------------------------------------------------------------


def test_remote_worker_allowed_scripts_timeout_and_legacy_avatar_dropped(tmp_path: Path) -> None:
    assert "media_studio.py" in mujoco_remote_worker.ALLOWED_SCRIPTS

    # parse_timeout_secs guards NaN / inf / bool
    assert mujoco_remote_worker.parse_timeout_secs(None, 60) == 60
    assert mujoco_remote_worker.parse_timeout_secs(120, 60) == 120
    for bad in (float("nan"), float("inf"), float("-inf"), True, "60"):
        with pytest.raises(ValueError, match="finite"):
            mujoco_remote_worker.parse_timeout_secs(bad, 60)

    # Legacy fighters[].avatar_png must NOT be rewritten or validated
    payload = {
        "fighters": [{"avatar_png": "/etc/passwd"}],
        "input_file": "@input:clip.mp4",
        "output_file": "out.mp4",
    }
    out_paths = mujoco_remote_worker.prepare_payload_paths(
        payload,
        {"clip.mp4": str(tmp_path / "in_clip.mp4")},
        ["output_file"],
        tmp_path,
    )
    assert payload["fighters"][0]["avatar_png"] == "/etc/passwd"
    assert payload["input_file"] == str(tmp_path / "in_clip.mp4")
    assert out_paths["output_file"].parent == tmp_path


def test_remote_worker_collect_output_files_rejects_symlinks_and_oversize(tmp_path: Path) -> None:
    secret = tmp_path / "secret.txt"
    secret.write_bytes(b"SECRET")
    out_link = tmp_path / "out_output_png.png"
    out_link.symlink_to(secret)

    with pytest.raises(ValueError, match="symlink"):
        mujoco_remote_worker.collect_output_files({"output_png": out_link}, tmp_path)

    big_file = tmp_path / "out_output_mp4.mp4"
    big_file.write_bytes(b"x" * 200)
    with pytest.raises(ValueError, match="limit"):
        mujoco_remote_worker.collect_output_files(
            {"output_mp4": big_file},
            tmp_path,
            max_output_bytes=100,
        )


def _start_test_server(
    tmp_scripts_dir: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    max_body_bytes: int = 1024 * 1024,
    body_read_timeout_secs: float = 5.0,
    max_concurrent: int = 2,
    timeout_secs: int = 10,
):
    monkeypatch.setattr(mujoco_remote_worker, "SCRIPTS_DIR", tmp_scripts_dir)
    token = "test-secret-token-123456"
    handler = mujoco_remote_worker.make_handler(
        token,
        sys.executable,
        timeout_secs,
        max_body_bytes=max_body_bytes,
        body_read_timeout_secs=body_read_timeout_secs,
        max_concurrent=max_concurrent,
    )
    srv = mujoco_remote_worker.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, srv.server_address[1], token


def test_remote_worker_http_chunked_413_before_semaphore_and_nan_timeout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "mujoco_render.py").write_text(
        "import json, sys, time\n"
        "req = json.loads(sys.stdin.read())\n"
        "if req.get('sleep'): time.sleep(req['sleep'])\n"
        "out = req.get('output_png')\n"
        "if out: open(out, 'wb').write(b'PNGDATA')\n"
        "print(json.dumps({'ok': True, 'video_path': ''}))\n",
        encoding="utf-8",
    )
    srv, port, token = _start_test_server(
        tmp_path,
        monkeypatch,
        max_body_bytes=4096,
        max_concurrent=1,
        timeout_secs=5,
    )
    try:
        # 1. Occupy the single semaphore slot with a 0.6s render in a background thread.
        bg_result: list[int] = []

        def _slow_req() -> None:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            body = json.dumps(
                {
                    "script": "mujoco_render.py",
                    "payload": {"sleep": 0.6},
                    "output_keys": ["output_png"],
                }
            ).encode("utf-8")
            conn.request(
                "POST",
                "/run",
                body=body,
                headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
            )
            bg_result.append(conn.getresponse().status)
            conn.close()

        bg_thread = threading.Thread(target=_slow_req)
        bg_thread.start()
        time.sleep(0.1)

        # 2. Send oversized Content-Length (> 4096) while semaphore is held: must get 413 immediately!
        t0 = time.monotonic()
        conn2 = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        conn2.putrequest("POST", "/run")
        conn2.putheader("Authorization", f"Bearer {token}")
        conn2.putheader("Content-Length", "99999")
        conn2.endheaders()
        resp2 = conn2.getresponse()
        assert resp2.status == 413
        conn2.close()
        assert time.monotonic() - t0 < 0.35

        bg_thread.join(timeout=5)
        assert bg_result == [200]

        # 3. Transfer-Encoding: chunked request works end-to-end and returns decoded output file.
        payload_bytes = json.dumps(
            {
                "script": "mujoco_render.py",
                "payload": {},
                "output_keys": ["output_png"],
            }
        ).encode("utf-8")
        mid = len(payload_bytes) // 2
        chunked_body = (
            f"{mid:x}\r\n".encode("ascii")
            + payload_bytes[:mid]
            + b"\r\n"
            + f"{len(payload_bytes) - mid:x}\r\n".encode("ascii")
            + payload_bytes[mid:]
            + b"\r\n0\r\n\r\n"
        )
        conn3 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        conn3.request(
            "POST",
            "/run",
            body=chunked_body,
            headers={
                "Authorization": f"Bearer {token}",
                "Transfer-Encoding": "chunked",
                "Content-Type": "application/json",
            },
        )
        resp3 = conn3.getresponse()
        assert resp3.status == 200
        data3 = json.loads(resp3.read().decode("utf-8"))
        assert data3["ok"] is True
        assert base64.b64decode(data3["files"]["output_png"]) == b"PNGDATA"
        conn3.close()

        # 4. Non-finite timeout_secs rejected with 400.
        conn4 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        conn4.request(
            "POST",
            "/run",
            body=json.dumps({"script": "mujoco_render.py", "payload": {}, "timeout_secs": "nan"}),
            headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        resp4 = conn4.getresponse()
        assert resp4.status == 400
        conn4.close()
    finally:
        srv.shutdown()
        srv.server_close()


def test_remote_worker_timeout_kills_process_group(tmp_path: Path) -> None:
    if os.name != "posix":
        pytest.skip("POSIX process group kill test")

    pid_file = tmp_path / "grandchild.pid"
    (tmp_path / "slow_child.py").write_text(
        "import subprocess, sys, time\n"
        f"p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])\n"
        f"open({str(pid_file)!r}, 'w').write(str(p.pid))\n"
        "p.wait()\n",
        encoding="utf-8",
    )

    with pytest.raises(subprocess.TimeoutExpired):
        mujoco_remote_worker._run_subprocess_with_pgkill(
            [sys.executable, str(tmp_path / "slow_child.py")],
            input_bytes=b"{}",
            env=os.environ.copy(),
            timeout_secs=1,
        )
    time.sleep(0.2)
    gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
    with pytest.raises(ProcessLookupError):
        os.kill(gc_pid, 0)
