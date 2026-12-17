from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from PIL import Image, ImageDraw

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"
SANDBOX_DIR = REPO_ROOT / "sandbox"

for _dir in (SCRIPTS_DIR, SANDBOX_DIR):
    s = str(_dir)
    if s not in sys.path:
        sys.path.insert(0, s)


def has_ffmpeg() -> bool:
    return shutil.which("ffmpeg") is not None


def ffmpeg_has_filter(name: str) -> bool:
    if not has_ffmpeg():
        return False
    res = subprocess.run(
        ["ffmpeg", "-hide_banner", "-filters"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=False,
    )
    return f" {name} " in res.stdout


def _run(cmd: list[str]) -> None:
    res = subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(f"command failed ({' '.join(cmd)}): {res.stderr}")


@pytest.fixture
def synthetic_mp4(tmp_path: Path) -> Path:
    if not has_ffmpeg():
        pytest.skip("ffmpeg not available")
    out = tmp_path / "sample.mp4"
    _run([
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240:rate=24:duration=2.5",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=2.5",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "96k",
        "-shortest",
        str(out),
    ])
    return out


@pytest.fixture
def odd_silent_mp4(tmp_path: Path) -> Path:
    if not has_ffmpeg():
        pytest.skip("ffmpeg not available")
    out = tmp_path / "odd_silent.mov"
    _run([
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=#2bc4b4:size=321x241:rate=24:duration=1.5",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv444p",
        "-an",
        str(out),
    ])
    return out


@pytest.fixture
def transparent_gif(tmp_path: Path) -> Path:
    out = tmp_path / "transparent.gif"
    frames: list[Image.Image] = []
    for idx in range(6):
        im = Image.new("RGBA", (160, 120), (0, 0, 0, 0))
        draw = ImageDraw.Draw(im)
        x = 20 + idx * 18
        draw.ellipse([x, 35, x + 45, 80], fill=(43, 196, 180, 255))
        frames.append(im)
    frames[0].save(
        out,
        format="GIF",
        save_all=True,
        append_images=frames[1:],
        duration=120,
        loop=0,
        disposal=2,
        transparency=0,
    )
    return out


@pytest.fixture
def vfr_webm(tmp_path: Path) -> Path:
    if not has_ffmpeg():
        pytest.skip("ffmpeg not available")
    out = tmp_path / "vfr.webm"
    # Use a 1000-fps container timebase / VFR-like rapid frame timestamps.
    _run([
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=#5865f2:size=320x240:rate=120:duration=0.6",
        "-c:v",
        "libvpx-vp9",
        "-b:v",
        "200k",
        "-an",
        str(out),
    ])
    return out


@pytest.fixture
def synthetic_mp3(tmp_path: Path) -> Path:
    if not has_ffmpeg():
        pytest.skip("ffmpeg not available")
    out = tmp_path / "tone.mp3"
    _run([
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=2.5",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        str(out),
    ])
    return out


@pytest.fixture
def synthetic_ogg(tmp_path: Path) -> Path:
    if not has_ffmpeg():
        pytest.skip("ffmpeg not available")
    out = tmp_path / "tone.ogg"
    try:
        _run([
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:sample_rate=44100:duration=2.0",
            "-c:a",
            "libopus",
            "-b:a",
            "96k",
            str(out),
        ])
    except RuntimeError:
        _run([
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:sample_rate=44100:duration=2.0",
            "-c:a",
            "libvorbis",
            "-q:a",
            "3",
            str(out),
        ])
    return out


@pytest.fixture
def rgba_png(tmp_path: Path) -> Path:
    out = tmp_path / "rgba.png"
    im = Image.new("RGBA", (240, 180), (0, 0, 0, 0))
    draw = ImageDraw.Draw(im)
    draw.rounded_rectangle([24, 24, 216, 156], radius=18, fill=(88, 101, 242, 255))
    im.save(out, format="PNG")
    return out


@pytest.fixture
def animated_webp(tmp_path: Path) -> Path:
    out = tmp_path / "anim.webp"
    frames: list[Image.Image] = []
    for idx in range(4):
        im = Image.new("RGBA", (128, 128), (30, 31, 34, 255))
        draw = ImageDraw.Draw(im)
        draw.rectangle([16 + idx * 16, 32, 64 + idx * 16, 96], fill=(43, 196, 180, 255))
        frames.append(im)
    frames[0].save(
        out,
        format="WEBP",
        save_all=True,
        append_images=frames[1:],
        duration=150,
        loop=0,
    )
    return out


@pytest.fixture
def hostile_m3u8(tmp_path: Path) -> Path:
    p = tmp_path / "evil.m3u8"
    p.write_text("#EXTM3U\n#EXT-X-VERSION:3\nhttp://127.0.0.1/secret.ts\n", encoding="utf-8")
    return p


@pytest.fixture
def hostile_ffconcat(tmp_path: Path) -> Path:
    p = tmp_path / "evil.txt"
    p.write_text("ffconcat version 1.0\nfile '/etc/passwd'\n", encoding="utf-8")
    return p


def _ensure_env_safe() -> None:
    os.environ.setdefault("PYTHONUTF8", "1")


_ensure_env_safe()
