"""Self-contained tests for `scripts/mujoco_gpu.py` (no MuJoCo or GPU required)."""

from __future__ import annotations

import math
import os
import subprocess
import sys
import time
import wave
from pathlib import Path

import numpy as np
import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco_gpu


def test_import_without_mujoco_and_dead_class_removed() -> None:
    assert not hasattr(mujoco_gpu, "CachedHudOverlay")

    # Verify fresh import works even when `mujoco` is blocked in sys.modules.
    code = (
        "import sys; sys.modules['mujoco'] = None; "
        f"sys.path.insert(0, {str(SCRIPTS_DIR)!r}); "
        "import mujoco_gpu; "
        "assert not hasattr(mujoco_gpu, 'CachedHudOverlay'); "
        "print('OK')"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "OK"


def test_detect_h264_encoder_validates_override(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(mujoco_gpu, "_CACHED_ENCODER", None)
    monkeypatch.setenv("VIVY_MUJOCO_HWENC", "libx264")
    assert mujoco_gpu.detect_h264_encoder() == "libx264"

    monkeypatch.setattr(mujoco_gpu, "_CACHED_ENCODER", None)
    monkeypatch.setenv("VIVY_MUJOCO_HWENC", "invalid_codec;rm -rf /")
    with pytest.raises(ValueError, match="Unsupported VIVY_MUJOCO_HWENC"):
        mujoco_gpu.detect_h264_encoder()


def test_ffmpeg_h264_args_faststart_flag(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(mujoco_gpu, "_CACHED_ENCODER", "libx264")
    with_fs = mujoco_gpu.ffmpeg_h264_args(crf=20, faststart=True)
    assert "-movflags" in with_fs
    assert "+faststart" in with_fs

    without_fs = mujoco_gpu.ffmpeg_h264_args(crf=20, faststart=False)
    assert "-movflags" not in without_fs
    assert "+faststart" not in without_fs


def test_synthesize_contact_wav_guards_nan_and_tiny_sample_rate(tmp_path: Path) -> None:
    wav_ok = tmp_path / "events.wav"
    events = [
        (0.01, "felt_thud", 0.6, -0.5),
        (0.05, "wood_rim", 0.7, 0.2),
        (0.10, "dice_clack", 0.8, 0.4),
        (0.15, "coin_clink", 0.9, -0.2),
        (0.20, "wood_slide", 0.5, 0.0),
        (0.25, "wood_clack", 0.6, 0.3),
        (0.30, "table_thud", 0.7, -0.3),
        (0.35, "tug_whoosh", 0.8, 0.0),
        # Non-finite values must be skipped safely rather than poisoning the PCM buffer.
        (float("nan"), "dice_clack", 0.8, 0.0),
        (0.12, "dice_clack", float("nan"), 0.0),
        (0.14, "dice_clack", 0.5, float("inf")),
        (float("-inf"), "wood_clack", 0.5, 0.0),
    ]
    mujoco_gpu.synthesize_contact_wav(events, 0.5, str(wav_ok), sample_rate=44100)
    with wave.open(str(wav_ok), "rb") as wf:
        assert wf.getnchannels() == 2
        assert wf.getframerate() == 44100
        assert wf.getnframes() > 0

    # Tiny positive sample_rate where int(dur * sr) == 0 must not crash np.convolve.
    wav_tiny = tmp_path / "tiny.wav"
    mujoco_gpu.synthesize_contact_wav(
        [(0.05, "felt_thud", 0.8, 0.0), (0.10, "wood_slide", 0.7, 0.1)],
        0.5,
        str(wav_tiny),
        sample_rate=10,
    )
    with wave.open(str(wav_tiny), "rb") as wf:
        assert wf.getframerate() == 10
        assert wf.getnframes() >= 1

    with pytest.raises(ValueError, match="sample_rate"):
        mujoco_gpu.synthesize_contact_wav([], 0.5, str(tmp_path / "bad.wav"), sample_rate=0)

    with pytest.raises(ValueError, match="duration_s"):
        mujoco_gpu.synthesize_contact_wav([], math.nan, str(tmp_path / "nan.wav"))


def test_async_video_writer_no_deadlock_on_early_crash_and_large_stderr() -> None:
    # Child emits >128 KiB to stderr and exits 1 immediately without reading stdin.
    py_fail = (
        "import sys; "
        "sys.stderr.buffer.write(b'E' * 131072); "
        "sys.stderr.buffer.flush(); "
        "sys.exit(1)"
    )
    writer = mujoco_gpu.AsyncVideoWriter([sys.executable, "-c", py_fail], max_queue=2)
    frame = np.zeros((16, 16, 3), dtype=np.uint8)

    t0 = time.monotonic()
    with pytest.raises((RuntimeError, BrokenPipeError, OSError)):
        for _ in range(20):
            writer.write(frame)
            time.sleep(0.02)
        writer.close()
    elapsed = time.monotonic() - t0
    assert elapsed < 5.0
    writer.abort()
    assert writer._proc.stderr is None or writer._proc.stderr.closed


def test_async_video_writer_normal_write_and_close() -> None:
    py_sink = "import sys; data = sys.stdin.buffer.read(); assert len(data) == 3 * 16 * 16 * 3"
    writer = mujoco_gpu.AsyncVideoWriter([sys.executable, "-c", py_sink], max_queue=2)
    for idx in range(3):
        frame = np.full((16, 16, 3), idx, dtype=np.uint8)
        writer.write(frame)
    writer.close()
    assert writer._proc.stderr is None or writer._proc.stderr.closed
    assert os.getpid() > 0
