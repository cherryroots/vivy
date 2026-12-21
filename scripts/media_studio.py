#!/usr/bin/env python3
"""Safe headless media transformation & dark-theme chart engine for Vivy.

Follows the same JSON stdin/stdout + `run_request(req)` contract as Vivy's
`mujoco_*.py` scripts so it runs identically on the local VPS and over
Tailscale on the Windows GPU worker (`mujoco_hot_worker.py` / `vivy-worker.exe`).

Security guarantees:
  - ZERO shell invocation (`subprocess.run([...], shell=False)` only).
  - ZERO user-supplied ffmpeg filter strings (only fixed templates with
    strictly validated numeric parameters).
  - ZERO `eval` / `exec` / ffmpeg `drawtext` string interpolation (all captions
    are rendered via Pillow RGBA overlays composited with ffmpeg `overlay`).

Supported `"op"` values:
  - `"video_to_gif"`: trim, scale, optional Pillow meme captions, two-pass
    palettegen/paletteuse GIF with auto-downscale under 9.5 MB + preview PNG.
  - `"edit_video"`: trim, speed (`setpts` + chained `atempo`), mute, scale,
    optional Pillow meme captions, hardware-accelerated H.264 via
    `mujoco_gpu.ffmpeg_h264_args`, auto-fit under 9.8 MB + preview PNG.
  - `"edit_audio"`: trim, speed (chained `atempo`), volume dB, fade in/out,
    allowlisted DSP presets (`normalize`, `voice_clean`, `bass_boost`, `reverb`,
    `nightcore`, `slowed_reverb`), MP3 or OGG output under 9.8 MB.
  - `"audio_visualizer"`: pure-ffmpeg/Pillow audio-to-MP4 visualizer (`waveform`,
    `spectrum`, `bars`, `scope`) with theme palettes and optional title/subtitle overlay.
  - `"burn_subtitles"`: ASS subtitle burning from validated timestamped cues with
    ASS tag sanitization and `cwd=tmp` isolation.
  - `"edit_image"`: single-image edits (crop, rotate, flip, resize, grayscale,
    meme captions) and 2-6 image collages (`horizontal`, `vertical`, `grid`),
    PNG or JPG output + preview PNG.
  - `"render_chart"`: 2x supersampled dark-Discord-theme Pillow charts
    (`bar`, `hbar`, `line`, `pie`) with zero matplotlib dependency.
"""

from __future__ import annotations

import json
import math
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

from PIL import Image, ImageDraw, ImageFont, ImageOps

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

# Guard against decompression bombs on untrusted uploaded images.
Image.MAX_IMAGE_PIXELS = 40_000_000

mujoco_gpu: Any = None
try:
    import mujoco_gpu as _mujoco_gpu  # type: ignore[import-not-found]

    mujoco_gpu = _mujoco_gpu
except Exception:  # noqa: BLE001
    mujoco_gpu = None

# Default Discord upload safety caps (20 MiB standard; overridden per-request via
# `max_output_bytes` for boosted servers: 50 MiB Tier 2, 100 MiB Tier 3).
DEFAULT_MAX_MEDIA_BYTES = 20 * 1024 * 1024
HARD_MAX_MEDIA_BYTES = 100 * 1024 * 1024
MAX_IMAGE_DIM = 2048
MAX_INPUT_DIM = 8192


def _output_limits(req: dict[str, Any]) -> tuple[int, int]:
    """Return `(gif_target_bytes, hard_max_bytes)` honoring optional `max_output_bytes`."""
    raw = req.get("max_output_bytes")
    if isinstance(raw, (int, float)) and not isinstance(raw, bool):
        hard = max(1024 * 1024, min(HARD_MAX_MEDIA_BYTES, int(raw)))
    else:
        hard = DEFAULT_MAX_MEDIA_BYTES
    # Leave ~2% headroom so Discord multipart framing never trips the tier ceiling.
    hard_safe = int(hard * 0.98)
    gif_target = int(hard * 0.95)
    return gif_target, hard_safe

# Strict container allowlist / blocklist for untrusted media probed by ffprobe/ffmpeg.
SAFE_CONTAINER_FORMATS = frozenset({
    "mov",
    "mp4",
    "m4a",
    "3gp",
    "3g2",
    "mj2",
    "matroska",
    "webm",
    "avi",
    "gif",
    "ogg",
    "mp3",
    "wav",
    "flac",
    "aac",
    "adts",
    "asf",
    "flv",
    "mpeg",
    "mpegts",
    "mxf",
    "aiff",
    "opus",
    "image2",
    "png_pipe",
    "jpeg_pipe",
    "mjpeg",
    "webp_pipe",
    "webp_anim",
    "bmp_pipe",
    "tiff_pipe",
    "apng",
})
UNSAFE_CONTAINER_FORMATS = frozenset({
    "hls",
    "applehttp",
    "concat",
    "dash",
    "sdp",
    "m3u8",
    "rtsp",
    "rtp",
    "pipe",
})

# Discord dark-mode visual palette.
BG_OUTER = (30, 31, 34)        # #1E1F22
BG_CARD = (43, 45, 49)         # #2B2D31
BG_PLOT = (35, 37, 41)         # #232529
BORDER_COLOR = (56, 58, 64)    # #383A40
GRID_COLOR = (62, 65, 73)      # #3E4149
AXIS_COLOR = (104, 109, 118)   # #686D76
TEXT_PRIMARY = (242, 243, 245) # #F2F3F5
TEXT_MUTED = (181, 186, 193)   # #B5BAC1
TEXT_DIM = (148, 155, 164)     # #949BA4

CHART_PALETTE: list[tuple[int, int, int]] = [
    (88, 101, 242),   # Discord Blurple
    (35, 165, 90),    # Emerald
    (242, 101, 122),  # Coral Rose
    (250, 166, 26),   # Amber Gold
    (0, 176, 244),    # Vivid Cyan
    (155, 132, 236),  # Soft Violet
    (235, 69, 158),   # Fuchsia
    (52, 211, 153),   # Mint
    (251, 146, 60),   # Tangerine
    (96, 165, 250),   # Sky Blue
    (248, 113, 113),  # Salmon
    (163, 230, 53),   # Lime
]


def _load_font(size: int, bold: bool = True) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    """Load a crisp cross-platform TrueType font via `mujoco_gpu` or fallback."""
    size = max(8, int(size))
    if mujoco_gpu is not None:
        return mujoco_gpu.load_font(size, bold=bold)
    if bold:
        candidates = (
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        )
    else:
        candidates = (
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        )
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size=size)
            except OSError:
                continue
    try:
        return ImageFont.load_default(size=size)
    except TypeError:
        return ImageFont.load_default()


def _h264_args(crf: int = 20, preset: str = "fast") -> list[str]:
    """Return H.264 ffmpeg encoding flags (hardware-accelerated when available)."""
    if mujoco_gpu is not None:
        return list(mujoco_gpu.ffmpeg_h264_args(crf=crf, preset=preset))
    return [
        "-c:v",
        "libx264",
        "-preset",
        preset,
        "-crf",
        str(max(16, int(crf) - 2)),
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ]


def _even(n: int) -> int:
    """Round integer down to an even number (minimum 2)."""
    v = int(n)
    return max(2, v - (v % 2))


def _finite_float(val: Any, name: str, default: float | None = None) -> float | None:
    if val is None:
        return default
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        raise ValueError(f"{name} must be a number")
    f = float(val)
    if not math.isfinite(f):
        raise ValueError(f"{name} must be a finite number")
    return f


def _finite_int(val: Any, name: str, default: int | None = None) -> int | None:
    if val is None:
        return default
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        raise ValueError(f"{name} must be an integer")
    f = float(val)
    if not math.isfinite(f):
        raise ValueError(f"{name} must be finite")
    return round(f)


def _require_float(val: Any, name: str, default: float | None = None) -> float:
    out = _finite_float(val, name, default)
    if out is None:
        raise ValueError(f"{name} is required")
    return out


def _require_int(val: Any, name: str, default: int | None = None) -> int:
    out = _finite_int(val, name, default)
    if out is None:
        raise ValueError(f"{name} is required")
    return out


def _deadline_from_req(req: dict[str, Any], default_secs: float = 75.0) -> float:
    raw = req.get("timeout_secs")
    if raw is None:
        budget = default_secs
    else:
        budget = max(5.0, min(180.0, _require_float(raw, "timeout_secs", default_secs)))
    return time.monotonic() + budget


def _remaining_timeout(deadline: float, cap: int = 90) -> int:
    rem = deadline - time.monotonic()
    if rem < 2.0:
        raise RuntimeError("media processing exceeded wall-clock deadline")
    return max(2, min(cap, math.ceil(rem)))


def _clean_text(val: Any, max_len: int = 200) -> str:
    if val is None:
        return ""
    text = str(val).replace("\r\n", "\n").replace("\r", "\n")
    # Strip control characters except newlines.
    cleaned = "".join(ch for ch in text if ch == "\n" or ord(ch) >= 32).strip()
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip()
    return cleaned


def _get_input_files(req: dict[str, Any], min_count: int = 1, max_count: int = 1) -> list[str]:
    raw = req.get("input_files")
    if raw is None and req.get("input_file"):
        raw = [req["input_file"]]
    if not isinstance(raw, list):
        raise ValueError("input_files must be a list of file paths")
    paths: list[str] = []
    for item in raw:
        if not isinstance(item, str) or not item.strip():
            raise ValueError("input_files entries must be non-empty file paths")
        p = os.path.abspath(item.strip())
        if not os.path.isfile(p):
            raise ValueError(f"input file does not exist: {p}")
        paths.append(p)
    if len(paths) < min_count:
        raise ValueError(f"expected at least {min_count} input file(s), got {len(paths)}")
    if len(paths) > max_count:
        raise ValueError(f"expected at most {max_count} input file(s), got {len(paths)}")
    return paths


def _get_output_path(req: dict[str, Any], fallback_keys: tuple[str, ...] = ()) -> str:
    for key in ("output_file", *fallback_keys):
        val = req.get(key)
        if isinstance(val, str) and val.strip():
            return os.path.abspath(val.strip())
    raise ValueError("missing required output_file path")


def _ensure_distinct_output(
    input_paths: list[str],
    output_path: str,
    preview_path: Any = None,
) -> None:
    input_reals = {os.path.realpath(p) for p in input_paths}
    if os.path.realpath(output_path) in input_reals:
        raise ValueError("output_file must not overwrite an input file")
    if isinstance(preview_path, str) and preview_path.strip() and os.path.realpath(preview_path.strip()) in input_reals:
        raise ValueError("preview_png must not overwrite an input file")


def _cleanup_on_error(output_path: str, preview_path: Any = None, protected: set[str] | None = None) -> None:
    prot = {os.path.realpath(p) for p in (protected or set())}
    for candidate in (output_path, preview_path if isinstance(preview_path, str) else None):
        if not candidate or not candidate.strip():
            continue
        real_p = os.path.realpath(candidate.strip())
        if real_p in prot:
            continue
        try:
            if os.path.isfile(real_p):
                os.unlink(real_p)
        except OSError:
            pass


def _inject_protocol_whitelist(args: list[str]) -> list[str]:
    """Ensure every `-i` input receives a strict `-protocol_whitelist`."""
    out: list[str] = []
    for idx, arg in enumerate(args):
        if arg == "-i" and (idx < 2 or args[idx - 2] != "-protocol_whitelist"):
            next_arg = args[idx + 1] if idx + 1 < len(args) else ""
            proto = "pipe" if next_arg == "pipe:0" else "file"
            out.extend(["-protocol_whitelist", proto])
        out.append(arg)
    return out


def _run_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *_inject_protocol_whitelist(args)]
    res = subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=timeout,
        cwd=cwd,
        shell=False,
        check=False,
    )
    if res.returncode != 0:
        err = res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg failed (exit {res.returncode}): {err or 'unknown error'}")


_ALPHA_PIX_FMTS = frozenset({
    "rgba",
    "bgra",
    "argb",
    "abgr",
    "yuva420p",
    "yuva422p",
    "yuva444p",
    "yuva420p10le",
    "yuva422p10le",
    "yuva444p10le",
    "gbrap",
    "gbrap10le",
    "gbrap12le",
    "gbrap16le",
    "ya8",
    "ya16le",
    "ya16be",
    "pal8",
})


def _parse_fps_ratio(raw: Any) -> float | None:
    if not isinstance(raw, str) or "/" not in raw:
        return None
    num_s, den_s = raw.split("/", 1)
    try:
        num = float(num_s)
        den = float(den_s)
        if den > 0 and num > 0:
            fps = num / den
            if math.isfinite(fps) and fps > 0:
                return fps
    except ValueError:
        pass
    return None


def _probe_via_ffmpeg_stderr(path: str) -> dict[str, Any]:
    """Fallback probe using `ffmpeg -protocol_whitelist file -i <path>` stderr parsing."""
    info: dict[str, Any] = {
        "has_video": False,
        "has_audio": False,
        "duration": None,
        "width": None,
        "height": None,
        "format_name": None,
        "sample_rate": None,
        "rotation": 0,
        "has_alpha": False,
        "source_fps": None,
        "video_codec": None,
        "is_animated_webp": False,
    }
    cmd = ["ffmpeg", "-hide_banner", "-protocol_whitelist", "file", "-i", path]
    try:
        res = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=15,
            shell=False,
            check=False,
        )
        stderr = res.stderr.decode("utf-8", errors="replace")
    except Exception:  # noqa: BLE001
        return info

    m_fmt = re.search(r"Input #0,\s*([^\r\n]+?),\s*from\s+'", stderr)
    if m_fmt:
        info["format_name"] = m_fmt.group(1).strip()

    m_dur = re.search(r"Duration:\s*(\d+):(\d+):(\d+(?:\.\d+)?)", stderr)
    if m_dur:
        h, m, sec = int(m_dur.group(1)), int(m_dur.group(2)), float(m_dur.group(3))
        total = h * 3600.0 + m * 60.0 + sec
        if math.isfinite(total) and total > 0:
            info["duration"] = total

    for line in stderr.splitlines():
        if "Stream #" not in line:
            continue
        if "Video:" in line and not info["has_video"]:
            if "(attached pic)" in line.lower():
                continue
            info["has_video"] = True
            tail = line.split("Video:", 1)[1]
            m_codec = re.match(r"\s*([a-z0-9_]+)", tail.lower())
            if m_codec:
                info["video_codec"] = m_codec.group(1)
            m_dim = re.search(r"(?:,\s*|\s)(\d{1,6})x(\d{1,6})(?=[,\s\[]|$)", tail)
            if m_dim:
                info["width"] = int(m_dim.group(1))
                info["height"] = int(m_dim.group(2))
            tail_low = tail.lower()
            if any(p in tail_low for p in ("rgba", "bgra", "yuva", "pal8", "gbrap")):
                info["has_alpha"] = True
            m_fps = re.search(r"(\d+(?:\.\d+)?)\s*fps", tail)
            if m_fps:
                try:
                    info["source_fps"] = float(m_fps.group(1))
                except ValueError:
                    pass
        elif "Audio:" in line:
            info["has_audio"] = True
            if info["sample_rate"] is None:
                m_sr = re.search(r"(\d+)\s+Hz", line)
                if m_sr:
                    sr = int(m_sr.group(1))
                    if sr > 0:
                        info["sample_rate"] = sr

    _probe_animated_webp(path, info)
    return info


def _probe_animated_webp(path: str, info: dict[str, Any]) -> None:
    fmt = str(info.get("format_name") or "").lower()
    if "webp" not in fmt and not path.lower().endswith(".webp"):
        return
    try:
        with Image.open(path) as im:
            if (im.format or "").upper() == "WEBP" and getattr(im, "is_animated", False):
                info["is_animated_webp"] = True
                info["has_video"] = True
                info["format_name"] = info.get("format_name") or "webp_anim"
                info["width"], info["height"] = im.size
                info["has_alpha"] = im.mode in ("RGBA", "LA", "PA") or "transparency" in im.info
                n_frames = max(1, int(getattr(im, "n_frames", 1)))
                if info.get("duration") is None:
                    total_ms = 0
                    for idx in range(min(n_frames, 300)):
                        im.seek(idx)
                        total_ms += max(20, int(im.info.get("duration", 100) or 100))
                    if total_ms > 0:
                        info["duration"] = total_ms / 1000.0
    except Exception:  # noqa: BLE001
        pass


def _probe_media(path: str) -> dict[str, Any]:
    """Safely inspect media streams/duration with ffprobe (falling back to ffmpeg -i)."""
    info: dict[str, Any] = {
        "has_video": False,
        "has_audio": False,
        "duration": None,
        "width": None,
        "height": None,
        "format_name": None,
        "sample_rate": None,
        "rotation": 0,
        "has_alpha": False,
        "source_fps": None,
        "video_codec": None,
        "is_animated_webp": False,
    }
    cmd = [
        "ffprobe",
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format=format_name,duration:stream=codec_type,codec_name,width,height,pix_fmt,sample_rate,r_frame_rate,avg_frame_rate:stream_disposition=attached_pic:stream_tags=rotate:stream_side_data=rotation",
        "-of",
        "json",
        path,
    ]
    try:
        res = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=15,
            shell=False,
            check=False,
        )
    except FileNotFoundError:
        return _probe_via_ffmpeg_stderr(path)
    except Exception:  # noqa: BLE001
        return _probe_via_ffmpeg_stderr(path)

    if res.returncode != 0:
        return _probe_via_ffmpeg_stderr(path)
    try:
        parsed = json.loads(res.stdout.decode("utf-8", errors="replace"))
        fmt = parsed.get("format") or {}
        if isinstance(fmt.get("format_name"), str) and fmt["format_name"].strip():
            info["format_name"] = fmt["format_name"].strip()
        if fmt.get("duration") is not None:
            try:
                d = float(fmt["duration"])
                if math.isfinite(d) and d > 0:
                    info["duration"] = d
            except (TypeError, ValueError):
                pass
        for stream in parsed.get("streams") or []:
            ctype = stream.get("codec_type")
            if ctype == "video":
                disp = stream.get("disposition") or {}
                if int(disp.get("attached_pic") or 0) == 1:
                    continue
                if not info["has_video"]:
                    info["has_video"] = True
                    w = int(stream["width"]) if stream.get("width") else None
                    h = int(stream["height"]) if stream.get("height") else None
                    rot = 0
                    tags = stream.get("tags") or {}
                    raw_rot = tags.get("rotate")
                    if raw_rot is None:
                        for sd in stream.get("side_data_list") or []:
                            if isinstance(sd, dict) and sd.get("rotation") is not None:
                                raw_rot = sd.get("rotation")
                                break
                    if raw_rot is not None:
                        try:
                            rot = round(float(raw_rot)) % 360
                        except (TypeError, ValueError):
                            rot = 0
                    info["rotation"] = rot
                    if w and h and rot in (90, 270):
                        w, h = h, w
                    info["width"] = w
                    info["height"] = h
                    pix_fmt = str(stream.get("pix_fmt") or "").strip().lower()
                    info["has_alpha"] = pix_fmt in _ALPHA_PIX_FMTS
                    codec_name = str(stream.get("codec_name") or "").strip().lower()
                    info["video_codec"] = codec_name or None
                    info["source_fps"] = _parse_fps_ratio(stream.get("avg_frame_rate")) or _parse_fps_ratio(
                        stream.get("r_frame_rate")
                    )
            elif ctype == "audio":
                info["has_audio"] = True
                if info["sample_rate"] is None and stream.get("sample_rate") is not None:
                    try:
                        sr = int(float(stream["sample_rate"]))
                        if sr > 0:
                            info["sample_rate"] = sr
                    except (TypeError, ValueError):
                        pass
    except Exception:  # noqa: BLE001
        pass
    _probe_animated_webp(path, info)
    return info


def _validate_input_media(path: str, info: dict[str, Any]) -> None:
    """Reject unsafe playlist/concat containers and extreme video dimensions."""
    try:
        with open(path, "rb") as fh:
            head = fh.read(64).lstrip()
    except OSError as exc:
        raise ValueError(f"could not read input media: {exc}") from exc

    if head.startswith(b"#EXTM3U") or head.lower().startswith(b"ffconcat"):
        raise ValueError("playlist/concat media formats (HLS/M3U8/ffconcat) are not allowed")

    fmt_raw = info.get("format_name")
    if not isinstance(fmt_raw, str) or not fmt_raw.strip():
        raise ValueError("unrecognized or unsupported media container format")

    parts = {p.strip().lower() for p in fmt_raw.split(",") if p.strip()}
    if parts & UNSAFE_CONTAINER_FORMATS:
        raise ValueError(f"unsafe media container format '{fmt_raw}' is not allowed")
    if not (parts & SAFE_CONTAINER_FORMATS):
        raise ValueError(f"unsupported media container format '{fmt_raw}'")

    w, h = info.get("width"), info.get("height")
    if (w is not None and w > MAX_INPUT_DIM) or (h is not None and h > MAX_INPUT_DIM):
        raise ValueError(
            f"input video dimensions {w}x{h} exceed maximum allowed {MAX_INPUT_DIM}px"
        )


def _bounded_scale_filter(max_w: int, max_h: int) -> str:
    """Scale preserving aspect ratio inside (max_w, max_h) without upscaling, even >=2 dims, square SAR."""
    w = _even(max(2, max_w))
    h = _even(max(2, max_h))
    return (
        f"scale=w='min(iw,{w})':h='min(ih,{h})':force_original_aspect_ratio=decrease:"
        "force_divisible_by=2:flags=lanczos,setsar=1"
    )


def _compute_bounded_dimensions(src_w: int, src_h: int, max_w: int, max_h: int) -> tuple[int, int]:
    """Analytically compute `(out_w, out_h)` matching `_bounded_scale_filter(max_w, max_h)`."""
    mw = _even(max(2, max_w))
    mh = _even(max(2, max_h))
    bw = min(max(1, int(src_w)), mw)
    bh = min(max(1, int(src_h)), mh)
    if bw * src_h <= bh * src_w:
        out_w = _even(bw)
        out_h = _even(max(2, int(out_w * src_h / max(1, src_w))))
    else:
        out_h = _even(bh)
        out_w = _even(max(2, int(out_h * src_w / max(1, src_h))))
    return out_w, out_h


def build_atempo_chain(speed: float) -> list[str]:
    """Decompose an arbitrary positive speed into ffmpeg `atempo` filters in [0.5, 2.0]."""
    if not math.isfinite(speed) or speed <= 0.0:
        raise ValueError("speed must be a positive finite number")
    filters: list[str] = []
    rem = float(speed)
    while rem > 2.0:
        filters.append("atempo=2.0")
        rem /= 2.0
    while rem < 0.5:
        filters.append("atempo=0.5")
        rem /= 0.5
    filters.append(f"atempo={rem:.6f}")
    return filters


# ---------------------------------------------------------------------------
# Pillow Meme Caption Overlay (immune to ffmpeg drawtext filter injection)
# ---------------------------------------------------------------------------


def _wrap_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: ImageFont.FreeTypeFont | ImageFont.ImageFont,
    max_width: int,
    stroke_width: int = 0,
) -> list[str]:
    """Wrap text into lines that fit within `max_width` pixels."""
    lines: list[str] = []
    for paragraph in text.split("\n"):
        words = paragraph.split()
        if not words:
            continue
        current = ""
        for word in words:
            candidate = word if not current else f"{current} {word}"
            bbox = draw.textbbox((0, 0), candidate, font=font, stroke_width=stroke_width)
            if (bbox[2] - bbox[0]) <= max_width:
                current = candidate
            else:
                if current:
                    lines.append(current)
                    current = ""
                # Handle a single overly long word by breaking characters.
                wb = draw.textbbox((0, 0), word, font=font, stroke_width=stroke_width)
                if (wb[2] - wb[0]) <= max_width:
                    current = word
                else:
                    chunk = ""
                    for ch in word:
                        test = chunk + ch
                        tb = draw.textbbox((0, 0), test, font=font, stroke_width=stroke_width)
                        if (tb[2] - tb[0]) <= max_width or not chunk:
                            chunk = test
                        else:
                            lines.append(chunk)
                            chunk = ch
                    current = chunk
        if current:
            lines.append(current)
    return lines


def render_caption_overlay(
    width: int,
    height: int,
    top_text: str = "",
    bottom_text: str = "",
) -> Image.Image:
    """Render crisp outlined meme captions onto a transparent RGBA overlay."""
    overlay = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    top_clean = _clean_text(top_text, max_len=160)
    bot_clean = _clean_text(bottom_text, max_len=160)
    if not top_clean and not bot_clean:
        return overlay

    draw = ImageDraw.Draw(overlay)
    max_w = max(40, int(width * 0.90))
    base_size = max(16, min(int(width * 0.082), int(height * 0.115), 76))
    margin_y = max(10, int(height * 0.032))

    def draw_block(text: str, is_top: bool) -> None:
        if not text:
            return
        font_size = base_size
        lines: list[str] = []
        font = _load_font(font_size, bold=True)
        stroke = max(2, font_size // 11)
        # Shrink font slightly if wrapping exceeds 3 lines or 28% of frame height.
        for _ in range(5):
            font = _load_font(font_size, bold=True)
            stroke = max(2, font_size // 11)
            lines = _wrap_text(draw, text, font, max_w, stroke_width=stroke)
            line_h = int(font_size * 1.18)
            total_h = line_h * len(lines)
            if len(lines) <= 3 and total_h <= height * 0.30:
                break
            font_size = max(14, int(font_size * 0.82))

        line_h = int(font_size * 1.18)
        total_h = line_h * len(lines)
        start_y = margin_y if is_top else max(margin_y, height - margin_y - total_h)

        for idx, line in enumerate(lines):
            bbox = draw.textbbox((0, 0), line, font=font, stroke_width=stroke)
            tw = bbox[2] - bbox[0]
            x = (width - tw) // 2 - bbox[0]
            y = start_y + idx * line_h - bbox[1]
            # Subtle dark shadow for extra legibility over bright video frames.
            shadow_off = max(2, stroke // 2)
            draw.text(
                (x + shadow_off, y + shadow_off),
                line,
                font=font,
                fill=(0, 0, 0, 150),
                stroke_width=stroke,
                stroke_fill=(0, 0, 0, 150),
            )
            draw.text(
                (x, y),
                line,
                font=font,
                fill=(255, 255, 255, 255),
                stroke_width=stroke,
                stroke_fill=(14, 15, 18, 255),
            )

    draw_block(top_clean, is_top=True)
    draw_block(bot_clean, is_top=False)
    return overlay


def _extract_probe_frame(
    input_path: str,
    start: float,
    scale_filter: str,
    out_png: str,
) -> tuple[int, int]:
    """Extract a single frame at `start` with `scale_filter` and return its exact `(w, h)`."""
    args: list[str] = []
    if start > 0:
        args += ["-ss", f"{start:.3f}"]
    args += [
        "-i",
        input_path,
        "-frames:v",
        "1",
        "-vf",
        scale_filter,
        out_png,
    ]
    _run_ffmpeg(args, timeout=30)
    if not os.path.isfile(out_png) or os.path.getsize(out_png) == 0:
        raise ValueError("start time is past the end of the clip")
    with Image.open(out_png) as img:
        return img.size


def _save_preview_png(src_img: Image.Image, preview_path: str, max_side: int = 1024) -> None:
    img = src_img.convert("RGB")
    if max(img.size) > max_side:
        img.thumbnail((max_side, max_side), Image.Resampling.LANCZOS)
    img.save(preview_path, format="PNG", optimize=True)


# ---------------------------------------------------------------------------
# Operation 1: video_to_gif
# ---------------------------------------------------------------------------


def _materialize_animated_webp(path: str, tmp_dir: Path) -> str:
    """Convert animated WebP frames into a lossless temp GIF so ffmpeg can decode all frames."""
    out_gif = str(tmp_dir / "webp_frames.gif")
    frames: list[Image.Image] = []
    durations: list[int] = []
    with Image.open(path) as im:
        n_frames = min(int(getattr(im, "n_frames", 1)), 300)
        for idx in range(n_frames):
            im.seek(idx)
            frames.append(im.convert("RGBA"))
            durations.append(max(20, int(im.info.get("duration", 100) or 100)))
    if not frames:
        raise ValueError("animated WebP contains no frames")
    frames[0].save(
        out_gif,
        format="GIF",
        save_all=True,
        append_images=frames[1:],
        duration=durations,
        loop=0,
        disposal=2,
    )
    return out_gif


def op_video_to_gif(req: dict[str, Any]) -> dict[str, Any]:
    gif_target_bytes, max_media_bytes = _output_limits(req)
    deadline = _deadline_from_req(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_gif",))
    preview_path = req.get("preview_png")
    _ensure_distinct_output([input_path], output_path, preview_path)

    start = max(0.0, _require_float(req.get("start"), "start", 0.0))
    duration = max(0.2, min(15.0, _require_float(req.get("duration"), "duration", 5.0)))
    fps = max(8, min(24, _require_int(req.get("fps"), "fps", 15)))
    width = _even(max(200, min(640, _require_int(req.get("width"), "width", 480))))

    top_text = _clean_text(req.get("top_text"), max_len=160)
    bottom_text = _clean_text(req.get("bottom_text"), max_len=160)
    has_caption = bool(top_text or bottom_text)

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if not info["has_video"]:
        raise ValueError("input file contains no video stream")
    if info["duration"] is not None and start >= info["duration"]:
        raise ValueError("start time is past the end of the clip")

    try:
        with tempfile.TemporaryDirectory(prefix="vivy-gif-") as tmp:
            tmp_path = Path(tmp)
            effective_input = (
                _materialize_animated_webp(input_path, tmp_path) if info.get("is_animated_webp") else input_path
            )
            overlay_png = str(tmp_path / "overlay.png")
            probe_png = str(tmp_path / "probe.png")

            cur_w = width
            cur_fps = fps
            final_size = 0

            for attempt in range(5):
                cur_h = _even(max(200, min(640, round(640 * (cur_w / max(1, width))))))
                scale_expr = _bounded_scale_filter(cur_w, cur_h)
                if has_caption:
                    if info.get("width") and info.get("height"):
                        fw, fh = _compute_bounded_dimensions(
                            int(info["width"]),
                            int(info["height"]),
                            cur_w,
                            cur_h,
                        )
                    else:
                        fw, fh = _extract_probe_frame(effective_input, start, scale_expr, probe_png)
                    render_caption_overlay(fw, fh, top_text, bottom_text).save(overlay_png, "PNG")

                trim_args: list[str] = []
                if start > 0:
                    trim_args += ["-ss", f"{start:.3f}"]
                trim_args += ["-t", f"{duration:.3f}", "-i", effective_input]

                if has_caption:
                    gif_args = [
                        *trim_args,
                        "-i",
                        overlay_png,
                        "-filter_complex",
                        (
                            f"[0:v]setpts=PTS-STARTPTS,fps={cur_fps},{scale_expr},format=rgba[base];"
                            "[1:v]setpts=PTS-STARTPTS[ov];"
                            "[base][ov]overlay=0:0:shortest=0:format=auto,split[s0][s1];"
                            "[s0]palettegen=stats_mode=diff[p];"
                            "[s1][p]paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle"
                        ),
                        "-loop",
                        "0",
                        output_path,
                    ]
                else:
                    gif_args = [
                        *trim_args,
                        "-filter_complex",
                        (
                            f"[0:v]setpts=PTS-STARTPTS,fps={cur_fps},{scale_expr},split[s0][s1];"
                            "[s0]palettegen=stats_mode=diff[p];"
                            "[s1][p]paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle"
                        ),
                        "-loop",
                        "0",
                        output_path,
                    ]

                _run_ffmpeg(gif_args, timeout=_remaining_timeout(deadline, cap=90))
                if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
                    if start > 0:
                        raise ValueError("start time is past the end of the clip")
                    raise RuntimeError("generated GIF is empty")

                final_size = os.path.getsize(output_path)
                if final_size <= gif_target_bytes:
                    break
                next_w = _even(max(200, int(cur_w * 0.78)))
                next_fps = max(8, cur_fps - 3)
                if next_w == cur_w and next_fps == cur_fps:
                    break
                if deadline - time.monotonic() < 3.0:
                    break
                cur_w, cur_fps = next_w, next_fps
                if attempt == 4:
                    break

            if final_size == 0:
                raise RuntimeError("generated GIF is empty")
            if final_size > max_media_bytes:
                raise RuntimeError(
                    f"GIF is still too large for Discord ({final_size / 1_048_576:.1f} MB); "
                    "try a shorter duration or smaller width"
                )

            out_w, out_h = cur_w, 0
            with Image.open(output_path) as gif:
                out_w, out_h = gif.size
                n_frames = getattr(gif, "n_frames", 1)
                if isinstance(preview_path, str) and preview_path.strip():
                    try:
                        gif.seek(n_frames // 2)
                    except EOFError:
                        gif.seek(0)
                    _save_preview_png(gif, preview_path.strip())

        result: dict[str, Any] = {
            "ok": True,
            "op": "video_to_gif",
            "output_file": output_path,
            "width": out_w,
            "height": out_h,
            "fps": cur_fps,
            "duration": round(duration, 2),
            "bytes": final_size,
        }
        if isinstance(preview_path, str) and preview_path.strip():
            result["preview_png"] = preview_path.strip()
        return result
    except Exception:
        _cleanup_on_error(output_path, preview_path, protected={input_path})
        raise


# ---------------------------------------------------------------------------
# Operation 2: edit_video
# ---------------------------------------------------------------------------


def op_edit_video(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    deadline = _deadline_from_req(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_mp4",))
    preview_path = req.get("preview_png")
    _ensure_distinct_output([input_path], output_path, preview_path)

    start = max(0.0, _require_float(req.get("start"), "start", 0.0))
    duration_raw = _finite_float(req.get("duration"), "duration", None)
    duration = max(0.2, min(60.0, duration_raw)) if duration_raw is not None else 60.0

    speed = max(0.25, min(4.0, _require_float(req.get("speed"), "speed", 1.0)))
    width_raw = _finite_int(req.get("width"), "width", None)
    mute = bool(req.get("mute", False))
    top_text = _clean_text(req.get("top_text"), max_len=160)
    bottom_text = _clean_text(req.get("bottom_text"), max_len=160)
    has_caption = bool(top_text or bottom_text)
    skip_output_probe = bool(req.get("skip_output_probe", False))

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if not info["has_video"]:
        raise ValueError("input file contains no video stream")
    if info["duration"] is not None and start >= info["duration"]:
        raise ValueError("start time is past the end of the clip")
    has_audio = bool(info["has_audio"]) and not mute
    has_alpha = bool(info.get("has_alpha"))

    if width_raw is not None:
        base_w: int | None = _even(max(128, min(1280, width_raw)))
    elif info["width"] is not None:
        base_w = _even(max(128, min(1280, int(info["width"]))))
    else:
        base_w = None

    try:
        with tempfile.TemporaryDirectory(prefix="vivy-vid-") as tmp:
            tmp_path = Path(tmp)
            effective_input = (
                _materialize_animated_webp(input_path, tmp_path) if info.get("is_animated_webp") else input_path
            )
            overlay_png = str(tmp_path / "overlay.png")
            probe_png = str(tmp_path / "probe.png")

            # Fast stream-copy path for pure mute on already-H.264 MP4 inputs <= 60s & cap.
            final_size = 0
            used_w = base_w
            src_dur = info.get("duration")
            fmt_parts = {
                p.strip().lower()
                for p in str(info.get("format_name") or "").split(",")
                if p.strip()
            }
            can_stream_copy_mute = (
                mute
                and abs(speed - 1.0) <= 1e-4
                and start == 0.0
                and width_raw is None
                and not has_caption
                and not has_alpha
                and not info.get("is_animated_webp")
                and info.get("video_codec") == "h264"
                and ("mp4" in fmt_parts or "mov" in fmt_parts)
                and src_dur is not None
                and float(src_dur) <= 60.0
                and (duration_raw is None or duration_raw >= float(src_dur))
                and os.path.getsize(input_path) <= max_media_bytes
            )
            stream_copied = False
            if can_stream_copy_mute:
                try:
                    _run_ffmpeg(
                        [
                            "-i",
                            effective_input,
                            "-c:v",
                            "copy",
                            "-an",
                            "-movflags",
                            "+faststart",
                            output_path,
                        ],
                        timeout=_remaining_timeout(deadline, cap=60),
                    )
                    if os.path.isfile(output_path):
                        copied_size = os.path.getsize(output_path)
                        if 0 < copied_size <= max_media_bytes:
                            final_size = copied_size
                            stream_copied = True
                        else:
                            os.unlink(output_path)
                except Exception:  # noqa: BLE001
                    if os.path.isfile(output_path):
                        try:
                            os.unlink(output_path)
                        except OSError:
                            pass

            # Try quality levels so output always stays under Discord's size cap.
            attempts: list[tuple[int, float]] = [
                (20, 1.0),
                (26, 1.0),
                (30, 0.78),
                (34, 0.60),
            ]

            for crf, scale_mult in (() if stream_copied else attempts):
                max_h = _even(max(128, min(1280, round(1280 * scale_mult))))
                if base_w is not None:
                    cur_w = _even(max(128, min(1280, round(base_w * scale_mult))))
                    scale_expr = _bounded_scale_filter(cur_w, max_h)
                    used_w = cur_w
                elif scale_mult < 0.99:
                    cur_w = _even(round(720 * scale_mult))
                    scale_expr = _bounded_scale_filter(cur_w, max_h)
                    used_w = cur_w
                else:
                    scale_expr = _bounded_scale_filter(1280, 1280)

                if has_caption:
                    if info.get("width") and info.get("height"):
                        cap_w = cur_w if (base_w is not None or scale_mult < 0.99) else 1280
                        fw, fh = _compute_bounded_dimensions(
                            int(info["width"]),
                            int(info["height"]),
                            cap_w,
                            max_h,
                        )
                    else:
                        fw, fh = _extract_probe_frame(effective_input, start, scale_expr, probe_png)
                    render_caption_overlay(fw, fh, top_text, bottom_text).save(overlay_png, "PNG")

                # Always normalize timestamps, cap VFR frame rates at 60 fps, and scale cleanly.
                v_filters = ["setpts=PTS-STARTPTS", "fps=fps='min(60,source_fps)'", scale_expr]
                if abs(speed - 1.0) > 1e-4:
                    v_filters.append(f"setpts=(PTS-STARTPTS)/{speed:.6f}")

                cmd_args: list[str] = []
                if start > 0:
                    cmd_args += ["-ss", f"{start:.3f}"]
                cmd_args += ["-t", f"{duration:.3f}", "-i", effective_input]

                vf_prefix = ",".join(v_filters)
                if has_alpha or has_caption:
                    # Build filter_complex so alpha-bearing inputs composite onto #0F172A matte
                    # and caption overlays reset timestamps cleanly.
                    fc_parts = [f"[0:v]{vf_prefix}[scaled]"]
                    cur_label = "[scaled]"
                    if has_alpha:
                        fc_parts.append(
                            f"{cur_label}split[m_bg][m_fg];"
                            "[m_bg]format=rgb24,drawbox=x=0:y=0:w=iw:h=ih:color=#0F172A:t=fill[matte];"
                            "[matte][m_fg]overlay=0:0:shortest=0:format=auto[matted]"
                        )
                        cur_label = "[matted]"
                    if has_caption:
                        cmd_args += ["-i", overlay_png]
                        fc_parts.append("[1:v]setpts=PTS-STARTPTS[ov]")
                        fc_parts.append(f"{cur_label}[ov]overlay=0:0:shortest=0:format=auto[vout]")
                    else:
                        fc_parts.append(f"{cur_label}null[vout]")
                    cmd_args += [
                        "-filter_complex",
                        ";".join(fc_parts),
                        "-map",
                        "[vout]",
                    ]
                    if has_audio:
                        cmd_args += ["-map", "0:a?"]
                else:
                    cmd_args += ["-vf", vf_prefix]

                cmd_args += _h264_args(crf=crf, preset="fast")

                if has_audio:
                    if abs(speed - 1.0) > 1e-4:
                        a_chain = ["asetpts=PTS-STARTPTS", *build_atempo_chain(speed)]
                        cmd_args += ["-af", ",".join(a_chain)]
                    cmd_args += ["-c:a", "aac", "-b:a", "128k"]
                else:
                    cmd_args += ["-an"]

                # Hard cap output duration to 60s even when slowing down (`speed < 1.0`).
                cmd_args += ["-t", "60.0", output_path]
                _run_ffmpeg(cmd_args, timeout=_remaining_timeout(deadline, cap=120))

                if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
                    if start > 0:
                        raise ValueError("start time is past the end of the clip")
                    raise RuntimeError("rendered video is empty")

                final_size = os.path.getsize(output_path)
                if final_size <= max_media_bytes:
                    break
                if deadline - time.monotonic() < 3.0:
                    break

            if final_size == 0:
                raise RuntimeError("rendered video is empty")
            if final_size > max_media_bytes:
                raise RuntimeError(
                    f"video is still too large for Discord ({final_size / 1_048_576:.1f} MB); "
                    "try trimming duration or lowering width"
                )

            want_preview = isinstance(preview_path, str) and bool(preview_path.strip())
            if skip_output_probe and not want_preview:
                out_w = used_w or int(info.get("width") or 0)
                out_h = int(info.get("height") or 0) if stream_copied else 0
                out_dur = min(60.0, float(info.get("duration") or duration) / speed)
            else:
                out_info = _probe_media(output_path)
                if not out_info["has_video"]:
                    if start > 0:
                        raise ValueError("start time is past the end of the clip")
                    raise RuntimeError("rendered video contains no video frames")
                out_w = out_info["width"] or used_w or 0
                out_h = out_info["height"] or 0
                out_dur = out_info["duration"] or min(60.0, duration / speed)

            if want_preview:
                assert isinstance(preview_path, str)
                mid_t = max(0.0, min(out_dur * 0.45, max(0.0, out_dur - 0.1)))
                preview_scale = _bounded_scale_filter(1024, 1024)
                try:
                    _extract_probe_frame(
                        output_path,
                        mid_t,
                        preview_scale,
                        preview_path.strip(),
                    )
                except Exception:  # noqa: BLE001
                    _extract_probe_frame(
                        output_path,
                        0.0,
                        preview_scale,
                        preview_path.strip(),
                    )

        result: dict[str, Any] = {
            "ok": True,
            "op": "edit_video",
            "output_file": output_path,
            "width": out_w,
            "height": out_h,
            "duration": round(float(out_dur), 2),
            "speed": round(speed, 2),
            "bytes": final_size,
        }
        if isinstance(preview_path, str) and preview_path.strip():
            result["preview_png"] = preview_path.strip()
        return result
    except Exception:
        _cleanup_on_error(output_path, preview_path, protected={input_path})
        raise


# ---------------------------------------------------------------------------
# Operation 3: edit_audio
# ---------------------------------------------------------------------------


AUDIO_DSP_PRESETS = frozenset({
    "normalize",
    "voice_clean",
    "bass_boost",
    "reverb",
    "nightcore",
    "slowed_reverb",
})


def _audio_preset_filter(preset: str, sample_rate: int) -> tuple[str, float]:
    """Return `(ffmpeg_af_expr, tempo_multiplier)` for an allowlisted DSP preset."""
    sr = max(8000, min(192000, int(sample_rate)))
    if preset == "normalize":
        return "loudnorm=I=-14:TP=-1.5:LRA=11", 1.0
    if preset == "voice_clean":
        return (
            "highpass=f=85,afftdn=nf=-24,"
            "acompressor=threshold=-18dB:ratio=3:attack=10:release=120,"
            "loudnorm=I=-16:TP=-1.5"
        ), 1.0
    if preset == "bass_boost":
        return (
            "equalizer=f=75:t=q:w=0.9:g=6.5,equalizer=f=140:t=q:w=1.1:g=3.5,"
            "acompressor=threshold=-14dB:ratio=3,loudnorm=I=-15:TP=-1.0"
        ), 1.0
    if preset == "reverb":
        return "aecho=0.8:0.85:55|85:0.30|0.20,loudnorm=I=-16:TP=-1.5", 1.0
    if preset == "nightcore":
        return f"asetrate={sr}*1.25,aresample={sr},loudnorm=I=-15:TP=-1.5", 1.25
    if preset == "slowed_reverb":
        return f"asetrate={sr}*0.82,aresample={sr},aecho=0.8:0.88:60|95:0.35|0.25,lowpass=f=11000", 0.82
    raise ValueError(f"unsupported audio preset {preset!r}")


def _is_encoder_unavailable(err: RuntimeError) -> bool:
    msg = str(err).lower()
    return any(
        tok in msg
        for tok in (
            "unknown encoder",
            "encoder 'libopus' not found",
            "automatic encoder selection failed",
            "not found for output stream",
        )
    )


def op_edit_audio(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    deadline = _deadline_from_req(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_audio",))
    _ensure_distinct_output([input_path], output_path)

    start = max(0.0, _require_float(req.get("start"), "start", 0.0))
    duration_raw = _finite_float(req.get("duration"), "duration", None)
    duration = max(0.2, min(180.0, duration_raw)) if duration_raw is not None else 180.0

    speed = max(0.5, min(3.0, _require_float(req.get("speed"), "speed", 1.0)))
    volume_db = max(-24.0, min(18.0, _require_float(req.get("volume_db"), "volume_db", 0.0)))
    fade_in = max(0.0, min(30.0, _require_float(req.get("fade_in"), "fade_in", 0.0)))
    fade_out = max(0.0, min(30.0, _require_float(req.get("fade_out"), "fade_out", 0.0)))
    skip_output_probe = bool(req.get("skip_output_probe", False))

    raw_preset = req.get("preset")
    preset: str | None = None
    if raw_preset is not None:
        if not isinstance(raw_preset, str):
            raise ValueError("preset must be a string")
        cleaned_preset = raw_preset.strip().lower()
        if cleaned_preset:
            if cleaned_preset not in AUDIO_DSP_PRESETS:
                allowed = ", ".join(sorted(AUDIO_DSP_PRESETS))
                raise ValueError(f"unsupported audio preset {cleaned_preset!r} (expected one of: {allowed})")
            preset = cleaned_preset

    fmt = str(req.get("format") or "").strip().lower().lstrip(".")
    if not fmt:
        ext = Path(output_path).suffix.lower().lstrip(".")
        fmt = ext if ext in ("mp3", "ogg") else "mp3"
    if fmt not in ("mp3", "ogg"):
        raise ValueError("audio format must be 'mp3' or 'ogg'")

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if not info["has_audio"]:
        raise ValueError("input file contains no audio stream")
    src_dur = info["duration"]
    if src_dur is not None and start >= src_dur:
        raise ValueError("start time is past the end of the clip")
    if src_dur is not None:
        avail = max(0.1, src_dur - start)
        eff_in = min(duration, avail)
    else:
        eff_in = duration

    preset_tempo = 1.0
    afilters: list[str] = []
    if preset is not None:
        sr = int(info.get("sample_rate") or 44100)
        preset_expr, preset_tempo = _audio_preset_filter(preset, sr)
        afilters.append(preset_expr)
    est_out_dur = max(0.1, eff_in / (speed * preset_tempo))

    if abs(speed - 1.0) > 1e-4:
        afilters.append("asetpts=PTS-STARTPTS")
        afilters.extend(build_atempo_chain(speed))
    if abs(volume_db) > 1e-4:
        afilters.append(f"volume={volume_db:.2f}dB")
    if fade_in > 0.01:
        afilters.append(f"afade=t=in:st=0:d={min(fade_in, est_out_dur):.3f}")
    if fade_out > 0.01:
        fd = min(fade_out, est_out_dur)
        st = max(0.0, est_out_dur - fd)
        afilters.append(f"afade=t=out:st={st:.3f}:d={fd:.3f}")

    def encode_audio(codec_args: list[str]) -> None:
        args: list[str] = []
        if start > 0:
            args += ["-ss", f"{start:.3f}"]
        args += ["-t", f"{duration:.3f}", "-i", input_path, "-vn"]
        if afilters:
            args += ["-af", ",".join(afilters)]
        args += [*codec_args, output_path]
        _run_ffmpeg(args, timeout=_remaining_timeout(deadline, cap=90))
        if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
            if start > 0:
                raise ValueError("start time is past the end of the clip")
            raise RuntimeError("rendered audio is empty")

    try:
        if fmt == "ogg":
            try:
                encode_audio(["-c:a", "libopus", "-b:a", "128k"])
            except RuntimeError as exc:
                if not _is_encoder_unavailable(exc):
                    raise
                encode_audio(["-c:a", "libvorbis", "-q:a", "4"])
            if os.path.getsize(output_path) > max_media_bytes and deadline - time.monotonic() >= 3.0:
                try:
                    encode_audio(["-c:a", "libopus", "-b:a", "64k"])
                except RuntimeError as exc:
                    if not _is_encoder_unavailable(exc):
                        raise
                    encode_audio(["-c:a", "libvorbis", "-q:a", "2"])
        else:
            for bitrate in ("160k", "96k", "64k"):
                encode_audio(["-c:a", "libmp3lame", "-b:a", bitrate])
                if os.path.getsize(output_path) <= max_media_bytes:
                    break
                if deadline - time.monotonic() < 3.0:
                    break

        final_size = os.path.getsize(output_path)
        if final_size == 0:
            raise RuntimeError("rendered audio is empty")
        if final_size > max_media_bytes:
            raise RuntimeError(
                f"audio file is too large for Discord ({final_size / 1_048_576:.1f} MB); "
                "try a shorter duration"
            )

        if skip_output_probe:
            out_dur = est_out_dur
        else:
            out_info = _probe_media(output_path)
            if not out_info["has_audio"]:
                if start > 0:
                    raise ValueError("start time is past the end of the clip")
                raise RuntimeError("rendered audio contains no audio frames")
            out_dur = out_info["duration"] or est_out_dur
        result: dict[str, Any] = {
            "ok": True,
            "op": "edit_audio",
            "output_file": output_path,
            "format": fmt,
            "duration": round(float(out_dur), 2),
            "speed": round(speed, 2),
            "bytes": final_size,
        }
        if preset is not None:
            result["preset"] = preset
        return result
    except Exception:
        _cleanup_on_error(output_path, protected={input_path})
        raise


# ---------------------------------------------------------------------------
# Operation 4: edit_image (single image edits + 2-6 image collage)
# ---------------------------------------------------------------------------


def _build_collage(images: list[Image.Image], layout: str, padding: int) -> Image.Image:
    n = len(images)
    pad = max(0, min(64, int(padding)))
    bg = (*BG_OUTER, 255)

    if layout == "horizontal":
        target_h = min(900, max(240, min(img.height for img in images)))
        widths = [
            max(1, round(img.width * (target_h / max(1, img.height))))
            for img in images
        ]
        avail_w = max(n, MAX_IMAGE_DIM - pad * (n + 1))
        sum_w = sum(widths)
        if sum_w > avail_w:
            shrink = avail_w / max(1, sum_w)
            target_h = max(1, min(MAX_IMAGE_DIM, round(target_h * shrink)))
            widths = [max(1, min(MAX_IMAGE_DIM, round(w * shrink))) for w in widths]
            while sum(widths) > avail_w:
                widest = max(range(n), key=lambda i: widths[i])
                if widths[widest] <= 1:
                    break
                widths[widest] -= 1
        target_h = max(1, min(MAX_IMAGE_DIM, target_h))
        scaled = [
            img.resize((max(1, min(MAX_IMAGE_DIM, w)), target_h), Image.Resampling.LANCZOS)
            for img, w in zip(images, widths, strict=True)
        ]
        total_w = sum(im.width for im in scaled) + pad * (n + 1)
        total_h = target_h + pad * 2
        canvas = Image.new("RGBA", (total_w, total_h), bg)
        x = pad
        for im in scaled:
            canvas.alpha_composite(im, (x, pad))
            x += im.width + pad
        return canvas

    if layout == "vertical":
        target_w = min(900, max(240, min(img.width for img in images)))
        heights = [
            max(1, round(img.height * (target_w / max(1, img.width))))
            for img in images
        ]
        avail_h = max(n, MAX_IMAGE_DIM - pad * (n + 1))
        sum_h = sum(heights)
        if sum_h > avail_h:
            shrink = avail_h / max(1, sum_h)
            target_w = max(1, min(MAX_IMAGE_DIM, round(target_w * shrink)))
            heights = [max(1, min(MAX_IMAGE_DIM, round(h * shrink))) for h in heights]
            while sum(heights) > avail_h:
                tallest = max(range(n), key=lambda i: heights[i])
                if heights[tallest] <= 1:
                    break
                heights[tallest] -= 1
        target_w = max(1, min(MAX_IMAGE_DIM, target_w))
        scaled = [
            img.resize((target_w, max(1, min(MAX_IMAGE_DIM, h))), Image.Resampling.LANCZOS)
            for img, h in zip(images, heights, strict=True)
        ]
        total_h = sum(im.height for im in scaled) + pad * (n + 1)
        total_w = target_w + pad * 2
        canvas = Image.new("RGBA", (total_w, total_h), bg)
        y = pad
        for im in scaled:
            canvas.alpha_composite(im, (pad, y))
            y += im.height + pad
        return canvas

    # Default: "grid"
    cols = math.ceil(math.sqrt(n))
    rows = math.ceil(n / cols)
    max_cell_w = (MAX_IMAGE_DIM - pad * (cols + 1)) // cols
    max_cell_h = (MAX_IMAGE_DIM - pad * (rows + 1)) // rows
    median_w = sorted(im.width for im in images)[n // 2]
    median_h = sorted(im.height for im in images)[n // 2]
    cell_w = max(160, min(max_cell_w, median_w, 720))
    cell_h = max(160, min(max_cell_h, median_h, 720))

    canvas_w = cols * cell_w + pad * (cols + 1)
    canvas_h = rows * cell_h + pad * (rows + 1)
    canvas = Image.new("RGBA", (canvas_w, canvas_h), bg)
    draw = ImageDraw.Draw(canvas)

    for idx, im in enumerate(images):
        r = idx // cols
        c = idx % cols
        cx = pad + c * (cell_w + pad)
        cy = pad + r * (cell_h + pad)
        # Draw subtle dark card behind each cell for clean letterboxing if aspect ratios differ.
        draw.rounded_rectangle(
            [cx, cy, cx + cell_w - 1, cy + cell_h - 1],
            radius=min(10, max(4, pad // 2)),
            fill=(*BG_CARD, 255),
        )
        fitted = ImageOps.contain(im, (cell_w, cell_h), method=Image.Resampling.LANCZOS)
        ox = cx + (cell_w - fitted.width) // 2
        oy = cy + (cell_h - fitted.height) // 2
        canvas.alpha_composite(fitted, (ox, oy))
    return canvas


def op_edit_image(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    input_paths = _get_input_files(req, min_count=1, max_count=6)
    output_path = _get_output_path(req, fallback_keys=("output_png",))
    preview_path = req.get("preview_png")
    _ensure_distinct_output(input_paths, output_path, preview_path)

    try:
        loaded: list[Image.Image] = []
        is_collage = len(input_paths) >= 2
        for p in input_paths:
            with Image.open(p) as raw_img:
                if max(raw_img.size) > MAX_INPUT_DIM:
                    raise ValueError(
                        f"input image dimensions {raw_img.width}x{raw_img.height} exceed maximum allowed {MAX_INPUT_DIM}px"
                    )
                img = ImageOps.exif_transpose(raw_img).convert("RGBA")
                if max(img.size) > MAX_INPUT_DIM:
                    raise ValueError(
                        f"input image dimensions {img.width}x{img.height} exceed maximum allowed {MAX_INPUT_DIM}px"
                    )
                if is_collage and max(img.size) > MAX_IMAGE_DIM:
                    # Cap each collage input immediately in RAM to avoid ~960 MB spikes in 2g containers.
                    img.thumbnail((MAX_IMAGE_DIM, MAX_IMAGE_DIM), Image.Resampling.LANCZOS)
                loaded.append(img)

        layout = str(req.get("layout") or "").strip().lower()
        if len(loaded) >= 2:
            if not layout:
                layout = "horizontal" if len(loaded) == 2 else "grid"
            if layout not in ("horizontal", "vertical", "grid"):
                raise ValueError("collage layout must be 'horizontal', 'vertical', or 'grid'")
            padding = _require_int(req.get("padding"), "padding", 12)
            img = _build_collage(loaded, layout, padding)
        else:
            img = loaded[0]

        # Optional normalized crop_box: [x0, y0, x1, y1] in 0.0..=1.0
        crop_box = req.get("crop_box")
        if crop_box is not None:
            if not isinstance(crop_box, list) or len(crop_box) != 4:
                raise ValueError("crop_box must be [x0, y0, x1, y1] normalized in 0..1")
            x0 = _require_float(crop_box[0], "crop_box[0]")
            y0 = _require_float(crop_box[1], "crop_box[1]")
            x1 = _require_float(crop_box[2], "crop_box[2]")
            y1 = _require_float(crop_box[3], "crop_box[3]")
            if not (0.0 <= x0 < x1 <= 1.0 and 0.0 <= y0 < y1 <= 1.0):
                raise ValueError("crop_box coordinates must satisfy 0 <= x0 < x1 <= 1 and 0 <= y0 < y1 <= 1")
            w, h = img.size
            left = min(w - 1, max(0, round(x0 * w)))
            top = min(h - 1, max(0, round(y0 * h)))
            right = min(w, max(left + 1, round(x1 * w)))
            bottom = min(h, max(top + 1, round(y1 * h)))
            img = img.crop((left, top, right, bottom))

        # Optional rotation (clockwise: 0, 90, 180, 270)
        rotate_deg = _require_int(req.get("rotate_deg"), "rotate_deg", 0)
        if rotate_deg not in (0, 90, 180, 270):
            raise ValueError("rotate_deg must be one of 0, 90, 180, or 270")
        if rotate_deg == 90:
            img = img.transpose(Image.Transpose.ROTATE_270)
        elif rotate_deg == 180:
            img = img.transpose(Image.Transpose.ROTATE_180)
        elif rotate_deg == 270:
            img = img.transpose(Image.Transpose.ROTATE_90)

        # Optional flip ("h" or "v")
        flip = str(req.get("flip") or "").strip().lower()
        if flip:
            if flip == "h":
                img = img.transpose(Image.Transpose.FLIP_LEFT_RIGHT)
            elif flip == "v":
                img = img.transpose(Image.Transpose.FLIP_TOP_BOTTOM)
            else:
                raise ValueError("flip must be 'h' or 'v'")

        # Optional resize (max dimension 64..=2048, aspect-preserving)
        resize_dim = _finite_int(req.get("resize"), "resize", None)
        if resize_dim is not None:
            target = max(64, min(MAX_IMAGE_DIM, resize_dim))
            w, h = img.size
            scale = target / max(1, max(w, h))
            nw = max(1, round(w * scale))
            nh = max(1, round(h * scale))
            img = img.resize((nw, nh), Image.Resampling.LANCZOS)
        elif max(img.size) > MAX_IMAGE_DIM:
            img.thumbnail((MAX_IMAGE_DIM, MAX_IMAGE_DIM), Image.Resampling.LANCZOS)

        # Optional grayscale
        if bool(req.get("grayscale", False)):
            alpha = img.getchannel("A")
            gray = ImageOps.grayscale(img.convert("RGB")).convert("RGBA")
            gray.putalpha(alpha)
            img = gray

        # Optional meme captions via Pillow overlay
        top_text = _clean_text(req.get("top_text"), max_len=160)
        bottom_text = _clean_text(req.get("bottom_text"), max_len=160)
        if top_text or bottom_text:
            caption = render_caption_overlay(img.width, img.height, top_text, bottom_text)
            img = Image.alpha_composite(img, caption)

        fmt = str(req.get("format") or "").strip().lower().lstrip(".")
        if not fmt:
            ext = Path(output_path).suffix.lower().lstrip(".")
            fmt = "jpg" if ext in ("jpg", "jpeg") else "png"
        if fmt == "jpeg":
            fmt = "jpg"
        if fmt not in ("png", "jpg"):
            raise ValueError("image format must be 'png' or 'jpg'")

        def save_image(cur_img: Image.Image, quality: int = 92) -> int:
            if fmt == "jpg":
                bg = Image.new("RGBA", cur_img.size, (*BG_OUTER, 255))
                flat = Image.alpha_composite(bg, cur_img).convert("RGB")
                flat.save(output_path, format="JPEG", quality=quality, optimize=True)
            else:
                cur_img.save(output_path, format="PNG", optimize=True)
            return os.path.getsize(output_path)

        final_size = save_image(img, quality=92)
        if final_size > max_media_bytes:
            if fmt == "jpg":
                for q in (82, 70, 56):
                    final_size = save_image(img, quality=q)
                    if final_size <= max_media_bytes:
                        break
            if final_size > max_media_bytes:
                for side in (1600, 1200, 800, 512):
                    if max(img.size) > side:
                        img.thumbnail((side, side), Image.Resampling.LANCZOS)
                    final_size = save_image(img, quality=72)
                    if final_size <= max_media_bytes:
                        break
        if final_size > max_media_bytes:
            raise RuntimeError(
                f"image is still too large for Discord ({final_size / 1_048_576:.1f} MB)"
            )

        if isinstance(preview_path, str) and preview_path.strip():
            _save_preview_png(img, preview_path.strip())

        result: dict[str, Any] = {
            "ok": True,
            "op": "edit_image",
            "output_file": output_path,
            "format": fmt,
            "width": img.width,
            "height": img.height,
            "inputs": len(loaded),
            "bytes": final_size,
        }
        if isinstance(preview_path, str) and preview_path.strip():
            result["preview_png"] = preview_path.strip()
        return result
    except Exception:
        _cleanup_on_error(output_path, preview_path, protected=set(input_paths))
        raise


# ---------------------------------------------------------------------------
# Operation 5: render_chart (2x supersampled dark-Discord Pillow charts)
# ---------------------------------------------------------------------------


def _format_num(value: float) -> str:
    """Format a chart number cleanly without trailing noise."""
    av = abs(value)
    if av >= 1_000_000_000:
        return f"{value / 1_000_000_000:.1f}B".replace(".0B", "B")
    if av >= 1_000_000:
        return f"{value / 1_000_000:.1f}M".replace(".0M", "M")
    if av >= 10_000:
        return f"{value / 1_000:.1f}K".replace(".0K", "K")
    if abs(value - round(value)) < 1e-6:
        return f"{round(value):,}"
    if av >= 100:
        return f"{value:,.1f}"
    return f"{value:.2f}".rstrip("0").rstrip(".")


def _nice_axis_bounds(vmin: float, vmax: float, include_zero: bool = True, ticks: int = 5) -> tuple[float, float, list[float]]:
    if include_zero:
        vmin = min(0.0, vmin)
        vmax = max(0.0, vmax)
    if abs(vmax - vmin) < 1e-9:
        pad = 1.0 if abs(vmax) < 1e-9 else abs(vmax) * 0.25
        vmin = min(0.0, vmin - pad) if include_zero else vmin - pad
        vmax = vmax + pad

    span = vmax - vmin
    raw_step = span / max(2, ticks)
    mag = 10.0 ** math.floor(math.log10(raw_step))
    norm = raw_step / mag
    if norm <= 1.0:
        nice_step = 1.0 * mag
    elif norm <= 2.0:
        nice_step = 2.0 * mag
    elif norm <= 2.5:
        nice_step = 2.5 * mag
    elif norm <= 5.0:
        nice_step = 5.0 * mag
    else:
        nice_step = 10.0 * mag

    lo = math.floor(vmin / nice_step) * nice_step
    hi = math.ceil(vmax / nice_step) * nice_step
    if hi <= lo:
        hi = lo + nice_step

    vals: list[float] = []
    cur = lo
    for _ in range(24):
        vals.append(0.0 if abs(cur) < 1e-12 else cur)
        if cur >= hi - 1e-9:
            break
        cur += nice_step
    return lo, hi, vals


def _truncate_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: ImageFont.FreeTypeFont | ImageFont.ImageFont,
    max_width: int,
) -> str:
    if draw.textlength(text, font=font) <= max_width:
        return text
    ell = "…"
    out = text
    while len(out) > 1 and draw.textlength(out + ell, font=font) > max_width:
        out = out[:-1]
    return out.rstrip() + ell


def _draw_legend(
    draw: ImageDraw.ImageDraw,
    series: list[dict[str, Any]],
    x_start: int,
    y_center: int,
    max_x: int,
    font: ImageFont.FreeTypeFont | ImageFont.ImageFont,
    scale: int,
) -> None:
    x = x_start
    sw = 14 * scale
    gap = 8 * scale
    item_gap = 22 * scale
    for idx, s in enumerate(series):
        color = CHART_PALETTE[idx % len(CHART_PALETTE)]
        name = _truncate_text(draw, s["name"], font, 180 * scale)
        tw = int(draw.textlength(name, font=font))
        if x + sw + gap + tw > max_x and x > x_start:
            break
        draw.rounded_rectangle(
            [x, y_center - sw // 2, x + sw, y_center + sw // 2],
            radius=4 * scale,
            fill=color,
        )
        draw.text((x + sw + gap, y_center), name, font=font, fill=TEXT_MUTED, anchor="lm")
        x += sw + gap + tw + item_gap


def op_render_chart(req: dict[str, Any]) -> dict[str, Any]:
    output_path = _get_output_path(req, fallback_keys=("output_png",))
    preview_path = req.get("preview_png")

    chart_type = str(req.get("chart_type") or "").strip().lower()
    if chart_type not in ("bar", "hbar", "line", "pie"):
        raise ValueError("chart_type must be one of 'bar', 'hbar', 'line', or 'pie'")

    title = _clean_text(req.get("title"), max_len=120)
    if not title:
        raise ValueError("title is required")
    subtitle = _clean_text(req.get("subtitle"), max_len=180)
    y_label = _clean_text(req.get("y_label"), max_len=60)

    raw_labels = req.get("labels")
    if not isinstance(raw_labels, list) or not (1 <= len(raw_labels) <= 30):
        raise ValueError("labels must be a list of 1 to 30 strings")
    labels = [_clean_text(lb, max_len=48) or f"Item {i + 1}" for i, lb in enumerate(raw_labels)]

    raw_series = req.get("series")
    if not isinstance(raw_series, list) or not (1 <= len(raw_series) <= 5):
        raise ValueError("series must be a list of 1 to 5 series objects")

    series: list[dict[str, Any]] = []
    for idx, item in enumerate(raw_series):
        if not isinstance(item, dict):
            raise ValueError(f"series[{idx}] must be an object with 'name' and 'values'")
        name = _clean_text(item.get("name"), max_len=48) or f"Series {idx + 1}"
        vals = item.get("values")
        if not isinstance(vals, list) or len(vals) != len(labels):
            raise ValueError(
                f"series[{idx}] ('{name}') must have {len(labels)} numeric values matching labels"
            )
        parsed_vals: list[float] = []
        for v_idx, v in enumerate(vals):
            f = _require_float(v, f"series[{idx}].values[{v_idx}]")
            parsed_vals.append(f)
        series.append({"name": name, "values": parsed_vals})

    # Compute final dimensions (dynamic height for hbar with many rows).
    final_w = 1100
    if chart_type == "hbar":
        final_h = max(580, min(940, 210 + len(labels) * max(36, 26 * len(series) + 14)))
    else:
        final_h = 680

    # Render at 2x resolution and Lanczos-downsample for crisp anti-aliasing.
    s = 2
    W, H = final_w * s, final_h * s
    img = Image.new("RGBA", (W, H), (*BG_OUTER, 255))
    draw = ImageDraw.Draw(img)

    # Outer card container.
    card_pad = 22 * s
    draw.rounded_rectangle(
        [card_pad, card_pad, W - card_pad, H - card_pad],
        radius=18 * s,
        fill=(*BG_CARD, 255),
        outline=(*BORDER_COLOR, 255),
        width=2 * s,
    )

    f_title = _load_font(27 * s, bold=True)
    f_sub = _load_font(15 * s, bold=False)
    f_axis = _load_font(13 * s, bold=False)
    f_axis_bold = _load_font(14 * s, bold=True)
    f_val = _load_font(12 * s, bold=True)
    f_legend = _load_font(14 * s, bold=False)

    header_x = card_pad + 34 * s
    cur_y = card_pad + 28 * s
    title_str = _truncate_text(draw, title, f_title, W - 2 * (card_pad + 34 * s))
    draw.text((header_x, cur_y), title_str, font=f_title, fill=TEXT_PRIMARY)
    cur_y += 38 * s

    if subtitle:
        sub_str = _truncate_text(draw, subtitle, f_sub, W - 2 * (card_pad + 34 * s))
        draw.text((header_x, cur_y), sub_str, font=f_sub, fill=TEXT_MUTED)
        cur_y += 26 * s

    show_top_legend = chart_type in ("bar", "hbar", "line") and len(series) > 1
    if show_top_legend:
        cur_y += 8 * s
        _draw_legend(draw, series, header_x, cur_y + 8 * s, W - card_pad - 34 * s, f_legend, s)
        cur_y += 26 * s

    # Subtle accent divider line below header.
    cur_y += 8 * s
    draw.line(
        [(header_x, cur_y), (W - card_pad - 34 * s, cur_y)],
        fill=(*BORDER_COLOR, 255),
        width=1 * s,
    )
    cur_y += 18 * s

    all_vals = [v for sr in series for v in sr["values"]]

    if chart_type == "pie":
        values = series[0]["values"]
        if any(v < 0 for v in values):
            raise ValueError("pie chart values must be non-negative")
        total = sum(values)
        if total <= 0:
            raise ValueError("pie chart values must sum to a positive number")

        # Keep pie readable and legend strictly inside plot bounds by aggregating tail slices beyond top 11.
        if len(labels) > 12:
            ranked = sorted(
                enumerate(zip(labels, values, strict=True)),
                key=lambda item: item[1][1],
                reverse=True,
            )
            top = sorted(ranked[:11], key=lambda item: item[0])
            tail = ranked[11:]
            pie_labels = [lbl for _, (lbl, _) in top]
            pie_values = [val for _, (_, val) in top]
            other_val = sum(val for _, (_, val) in tail)
            if other_val > 0:
                pie_labels.append(f"Other ({len(tail)})")
                pie_values.append(other_val)
        else:
            pie_labels = list(labels)
            pie_values = list(values)

        plot_top = cur_y + 10 * s
        plot_bot = H - card_pad - 36 * s
        avail_h = plot_bot - plot_top
        radius = min(avail_h // 2 - 14 * s, int((W - 2 * card_pad) * 0.24))
        cx = card_pad + 54 * s + radius
        cy = plot_top + avail_h // 2

        # Draw donut slices.
        bbox = [cx - radius, cy - radius, cx + radius, cy + radius]
        angle = -90.0
        for idx, val in enumerate(pie_values):
            if val <= 0:
                continue
            sweep = (val / total) * 360.0
            color = CHART_PALETTE[idx % len(CHART_PALETTE)]
            draw.pieslice(bbox, start=angle, end=angle + sweep, fill=color, outline=(*BG_CARD, 255), width=3 * s)
            # Draw percentage on slices >= 6.5%
            pct = (val / total) * 100.0
            if pct >= 6.5:
                mid_rad = math.radians(angle + sweep / 2.0)
                tx = cx + int(radius * 0.72 * math.cos(mid_rad))
                ty = cy + int(radius * 0.72 * math.sin(mid_rad))
                pct_str = f"{pct:.0f}%"
                draw.text(
                    (tx, ty),
                    pct_str,
                    font=f_val,
                    fill=(255, 255, 255),
                    anchor="mm",
                    stroke_width=2 * s,
                    stroke_fill=(20, 22, 26),
                )
            angle += sweep

        # Inner donut hole with total readout.
        inner_r = int(radius * 0.48)
        draw.ellipse(
            [cx - inner_r, cy - inner_r, cx + inner_r, cy + inner_r],
            fill=(*BG_CARD, 255),
        )
        f_total_lbl = _load_font(13 * s, bold=False)
        f_total_val = _load_font(22 * s, bold=True)
        draw.text((cx, cy - 12 * s), "TOTAL", font=f_total_lbl, fill=TEXT_DIM, anchor="mm")
        draw.text((cx, cy + 12 * s), _format_num(total), font=f_total_val, fill=TEXT_PRIMARY, anchor="mm")

        # Right-hand legend table clamped strictly within [plot_top, plot_bot].
        leg_x = cx + radius + 54 * s
        leg_max_x = W - card_pad - 36 * s
        leg_w = max(160 * s, leg_max_x - leg_x)
        n_leg = max(1, len(pie_labels))
        row_h = min(40 * s, max(16 * s, avail_h // n_leg))
        total_leg_h = row_h * n_leg
        start_ly = max(plot_top + row_h // 2, cy - total_leg_h // 2 + row_h // 2)
        f_leg_row = _load_font(min(15, max(10, row_h // (2 * s))) * s, bold=False)
        f_leg_val = _load_font(min(14, max(10, row_h // (2 * s))) * s, bold=True)

        for idx, (lbl, val) in enumerate(zip(pie_labels, pie_values, strict=True)):
            ry = start_ly + idx * row_h
            color = CHART_PALETTE[idx % len(CHART_PALETTE)]
            sw = min(13 * s, max(8 * s, row_h - 6 * s))
            draw.rounded_rectangle(
                [leg_x, ry - sw // 2, leg_x + sw, ry + sw // 2],
                radius=4 * s,
                fill=color,
            )
            pct = (val / total) * 100.0
            val_text = f"{_format_num(val)} ({pct:.1f}%)"
            vw = int(draw.textlength(val_text, font=f_leg_val))
            name_max = max(60 * s, leg_w - sw - 26 * s - vw)
            lbl_str = _truncate_text(draw, lbl, f_leg_row, name_max)
            draw.text((leg_x + sw + 10 * s, ry), lbl_str, font=f_leg_row, fill=TEXT_PRIMARY, anchor="lm")
            draw.text((leg_max_x, ry), val_text, font=f_leg_val, fill=TEXT_MUTED, anchor="rm")

    elif chart_type == "hbar":
        # Measure longest label to size left margin neatly.
        max_lbl_w = max(int(draw.textlength(lb, font=f_axis_bold)) for lb in labels)
        left_margin = min(260 * s, max(110 * s, max_lbl_w + 26 * s))
        plot_x0 = card_pad + 26 * s + left_margin
        plot_x1 = W - card_pad - 72 * s
        plot_y0 = cur_y + 10 * s
        plot_y1 = H - card_pad - (56 * s if y_label else 42 * s)

        lo, hi, tick_vals = _nice_axis_bounds(min(all_vals), max(all_vals), include_zero=True, ticks=5)
        span = hi - lo

        n_cats = len(labels)
        n_ser = len(series)
        group_h = (plot_y1 - plot_y0) / n_cats
        pad_g = max(2.0 * s, group_h * 0.14)
        usable_g = max(float(n_ser * 2 * s), group_h - 2 * pad_g)
        bar_gap = (3 * s) if (n_ser > 1 and usable_g >= n_ser * 8 * s) else (1 * s if n_ser > 1 else 0)
        raw_bar_h = int((usable_g - bar_gap * max(0, n_ser - 1)) / n_ser)
        bar_h = max(2 * s, min(36 * s, raw_bar_h))
        if n_ser * bar_h + max(0, n_ser - 1) * bar_gap > group_h - 2:
            bar_gap = 0
            bar_h = max(2, int((group_h - 2) / n_ser))
        show_bar_values = bar_h >= 10 * s and (n_cats * n_ser) <= 45

        # Reserve inner horizontal padding for negative/positive value labels so they never collide with category labels.
        neg_vals = [v for v in all_vals if v < 0]
        inner_pad_l = (
            min(120 * s, max(int(draw.textlength(_format_num(v), font=f_val)) for v in neg_vals) + 18 * s)
            if (neg_vals and show_bar_values)
            else 0
        )
        inner_x0 = plot_x0 + inner_pad_l
        inner_x1 = plot_x1

        def x_of(v: float) -> int:
            return inner_x0 + round(((v - lo) / span) * max(1, inner_x1 - inner_x0))

        # Subtle plot background.
        draw.rounded_rectangle([plot_x0, plot_y0, plot_x1, plot_y1], radius=8 * s, fill=(*BG_PLOT, 255))

        # Vertical gridlines & tick labels.
        for tv in tick_vals:
            tx = x_of(tv)
            is_zero = abs(tv) < 1e-9
            draw.line(
                [(tx, plot_y0), (tx, plot_y1)],
                fill=(*AXIS_COLOR, 255) if is_zero else (*GRID_COLOR, 255),
                width=(2 if is_zero else 1) * s,
            )
            draw.text((tx, plot_y1 + 12 * s), _format_num(tv), font=f_axis, fill=TEXT_DIM, anchor="mt")

        if y_label:
            draw.text(
                ((plot_x0 + plot_x1) // 2, H - card_pad - 18 * s),
                y_label,
                font=f_axis_bold,
                fill=TEXT_MUTED,
                anchor="mb",
            )

        zero_x = x_of(0.0)
        f_hbar_cat = f_axis_bold if group_h >= 24 * s else _load_font(max(9, int(group_h // (2 * s))) * s, bold=True)

        for ci, lbl in enumerate(labels):
            gy0 = plot_y0 + int(ci * group_h)
            gy_mid = plot_y0 + int((ci + 0.5) * group_h)
            lbl_str = _truncate_text(draw, lbl, f_hbar_cat, left_margin - 14 * s)
            draw.text((plot_x0 - 14 * s, gy_mid), lbl_str, font=f_hbar_cat, fill=TEXT_PRIMARY, anchor="rm")

            total_bars_h = n_ser * bar_h + max(0, n_ser - 1) * bar_gap
            by_start = gy0 + int((group_h - total_bars_h) / 2)
            for si, sr in enumerate(series):
                val = sr["values"][ci]
                color = CHART_PALETTE[si % len(CHART_PALETTE)]
                vx = x_of(val)
                by0 = by_start + si * (bar_h + bar_gap)
                by1 = by0 + bar_h
                bx0, bx1 = (min(zero_x, vx), max(zero_x, vx))
                if bx1 - bx0 < 2 * s:
                    bx1 = bx0 + 2 * s
                rad = min(6 * s, bar_h // 2)
                draw.rounded_rectangle([bx0, by0, bx1, by1], radius=rad, fill=color)
                if show_bar_values:
                    val_str = _format_num(val)
                    if val >= 0:
                        draw.text((bx1 + 8 * s, (by0 + by1) // 2), val_str, font=f_val, fill=TEXT_MUTED, anchor="lm")
                    else:
                        draw.text((bx0 - 8 * s, (by0 + by1) // 2), val_str, font=f_val, fill=TEXT_MUTED, anchor="rm")

    else:
        # Vertical "bar" or "line" chart.
        include_zero = chart_type == "bar"
        lo, hi, tick_vals = _nice_axis_bounds(min(all_vals), max(all_vals), include_zero=include_zero, ticks=5)
        span = hi - lo

        max_tick_w = max(int(draw.textlength(_format_num(tv), font=f_axis)) for tv in tick_vals)
        y_lbl_pad = 26 * s if y_label else 0
        plot_x0 = card_pad + 34 * s + max_tick_w + 14 * s + y_lbl_pad
        plot_x1 = W - card_pad - 36 * s
        plot_y0 = cur_y + 18 * s
        plot_y1 = H - card_pad - 74 * s

        n_cats = len(labels)
        n_ser = len(series)
        show_bar_values = chart_type == "bar" and (n_cats * n_ser) <= 20
        inner_y0 = plot_y0 + (24 * s if show_bar_values and max(all_vals) > 0 else 0)
        inner_y1 = plot_y1 - (24 * s if show_bar_values and min(all_vals) < 0 else 0)

        def y_of(v: float) -> int:
            return inner_y1 - round(((v - lo) / span) * max(1, inner_y1 - inner_y0))

        draw.rounded_rectangle([plot_x0, plot_y0, plot_x1, plot_y1], radius=8 * s, fill=(*BG_PLOT, 255))

        # Horizontal gridlines & Y ticks.
        for tv in tick_vals:
            ty = y_of(tv)
            is_zero = abs(tv) < 1e-9
            draw.line(
                [(plot_x0, ty), (plot_x1, ty)],
                fill=(*AXIS_COLOR, 255) if is_zero else (*GRID_COLOR, 255),
                width=(2 if is_zero else 1) * s,
            )
            draw.text((plot_x0 - 12 * s, ty), _format_num(tv), font=f_axis, fill=TEXT_DIM, anchor="rm")

        # Rotated Y axis label if provided.
        if y_label:
            ytmp = Image.new("RGBA", (plot_y1 - plot_y0, 32 * s), (0, 0, 0, 0))
            ydraw = ImageDraw.Draw(ytmp)
            ydraw.text(((plot_y1 - plot_y0) // 2, 16 * s), y_label, font=f_axis_bold, fill=TEXT_MUTED, anchor="mm")
            yrot = ytmp.rotate(90, expand=True)
            img.alpha_composite(yrot, (card_pad + 18 * s, plot_y0))

        plot_w = plot_x1 - plot_x0

        if chart_type == "bar":
            group_w = plot_w / n_cats
            group_pad = max(2.0 * s, group_w * 0.14)
            usable_gw = max(float(n_ser * 2 * s), group_w - 2 * group_pad)
            inner_gap = (4 * s) if (n_ser > 1 and usable_gw >= n_ser * 10 * s) else (1 * s if n_ser > 1 else 0)
            raw_bw = int((usable_gw - inner_gap * max(0, n_ser - 1)) / n_ser)
            bar_w = max(2 * s, min(72 * s, raw_bw))
            if n_ser * bar_w + max(0, n_ser - 1) * inner_gap > group_w - 2:
                inner_gap = 0
                bar_w = max(2, int((group_w - 2) / n_ser))
            zero_y = y_of(0.0)
            show_values = show_bar_values

            if n_cats > 12:
                x_step = max(1, math.ceil(n_cats / 10))
                lbl_indices = set(range(0, n_cats, x_step))
                if (n_cats - 1) - max(lbl_indices) >= max(1, x_step // 2):
                    lbl_indices.add(n_cats - 1)
                lbl_max = max(24 * s, int(group_w * x_step * 0.90))
            else:
                lbl_indices = set(range(n_cats))
                lbl_max = max(24 * s, int(group_w * 0.92))

            for ci, lbl in enumerate(labels):
                gx_center = plot_x0 + int((ci + 0.5) * group_w)
                total_bw = n_ser * bar_w + (n_ser - 1) * inner_gap
                bx_start = gx_center - total_bw // 2

                for si, sr in enumerate(series):
                    val = sr["values"][ci]
                    color = CHART_PALETTE[si % len(CHART_PALETTE)]
                    bx0 = bx_start + si * (bar_w + inner_gap)
                    bx1 = bx0 + bar_w
                    vy = y_of(val)
                    by0, by1 = (min(vy, zero_y), max(vy, zero_y))
                    if by1 - by0 < 2 * s:
                        by0 = by1 - 2 * s
                    rad = min(7 * s, bar_w // 3, max(1, (by1 - by0) // 2))
                    draw.rounded_rectangle([bx0, by0, bx1, by1], radius=rad, fill=color)
                    if show_values:
                        val_str = _format_num(val)
                        if val >= 0:
                            draw.text(((bx0 + bx1) // 2, by0 - 6 * s), val_str, font=f_val, fill=TEXT_PRIMARY, anchor="mb")
                        else:
                            draw.text(((bx0 + bx1) // 2, by1 + 6 * s), val_str, font=f_val, fill=TEXT_PRIMARY, anchor="mt")

                if ci in lbl_indices:
                    lbl_str = _truncate_text(draw, lbl, f_axis, lbl_max)
                    draw.text((gx_center, plot_y1 + 14 * s), lbl_str, font=f_axis, fill=TEXT_MUTED, anchor="mt")

        else:
            # "line" chart with subtle area fill, smooth crisp segments, ringed dots.
            margin_x = max(24 * s, int(plot_w * 0.04))
            usable_w = max(1, plot_w - 2 * margin_x)

            def x_idx(i: int) -> int:
                if n_cats == 1:
                    return plot_x0 + plot_w // 2
                return plot_x0 + margin_x + round((i / (n_cats - 1)) * usable_w)

            # Subtle area fills first (only when 1-2 series so it stays clean).
            if n_ser <= 2 and n_cats >= 2:
                area_layer = Image.new("RGBA", (W, H), (0, 0, 0, 0))
                adraw = ImageDraw.Draw(area_layer)
                base_y = y_of(max(lo, min(hi, 0.0)))
                for si, sr in enumerate(series):
                    color = CHART_PALETTE[si % len(CHART_PALETTE)]
                    pts = [(x_idx(ci), y_of(v)) for ci, v in enumerate(sr["values"])]
                    poly = [(pts[0][0], base_y), *pts, (pts[-1][0], base_y)]
                    adraw.polygon(poly, fill=(*color, 34))
                img = Image.alpha_composite(img, area_layer)
                draw = ImageDraw.Draw(img)

            show_values = n_ser == 1 and n_cats <= 14
            for si, sr in enumerate(series):
                color = CHART_PALETTE[si % len(CHART_PALETTE)]
                pts = [(x_idx(ci), y_of(v)) for ci, v in enumerate(sr["values"])]
                if len(pts) >= 2:
                    draw.line(pts, fill=color, width=4 * s, joint="curve")
                dot_r = 6 * s
                for ci, (px, py) in enumerate(pts):
                    draw.ellipse(
                        [px - dot_r - 2 * s, py - dot_r - 2 * s, px + dot_r + 2 * s, py + dot_r + 2 * s],
                        fill=(*BG_PLOT, 255),
                    )
                    draw.ellipse([px - dot_r, py - dot_r, px + dot_r, py + dot_r], fill=color)
                    if show_values:
                        draw.text(
                            (px, py - 14 * s),
                            _format_num(sr["values"][ci]),
                            font=f_val,
                            fill=TEXT_PRIMARY,
                            anchor="mb",
                        )

            # Smart X-axis tick thinning without label collision.
            step = max(1, math.ceil(n_cats / 10))
            slot_w = max(56 * s, usable_w // max(1, min(n_cats, 10)))
            tick_indices = list(range(0, n_cats, step))
            if n_cats > 1 and tick_indices[-1] != n_cats - 1:
                prev_x = x_idx(tick_indices[-1])
                last_x = x_idx(n_cats - 1)
                if last_x - prev_x < slot_w and len(tick_indices) > 1:
                    tick_indices[-1] = n_cats - 1
                elif last_x - prev_x >= slot_w:
                    tick_indices.append(n_cats - 1)
            last_right = -(10**9)
            for ci in tick_indices:
                cx = x_idx(ci)
                lbl_str = _truncate_text(draw, labels[ci], f_axis, slot_w)
                lw = int(draw.textlength(lbl_str, font=f_axis))
                left_edge = cx - lw // 2
                if left_edge < last_right + 8 * s:
                    continue
                draw.text((cx, plot_y1 + 14 * s), lbl_str, font=f_axis, fill=TEXT_MUTED, anchor="mt")
                last_right = cx + lw // 2

    # Downsample 2x -> 1x with Lanczos for crisp anti-aliased graphics & text.
    final_img = img.convert("RGB").resize((final_w, final_h), Image.Resampling.LANCZOS)
    final_img.save(output_path, format="PNG", optimize=True)

    if isinstance(preview_path, str) and preview_path.strip() and preview_path.strip() != output_path:
        final_img.save(preview_path.strip(), format="PNG", optimize=True)

    final_size = os.path.getsize(output_path)
    result: dict[str, Any] = {
        "ok": True,
        "op": "render_chart",
        "chart_type": chart_type,
        "output_file": output_path,
        "width": final_w,
        "height": final_h,
        "bytes": final_size,
    }
    if isinstance(preview_path, str) and preview_path.strip():
        result["preview_png"] = preview_path.strip()
    return result


# ---------------------------------------------------------------------------
# Operation 6: audio_visualizer (pure-ffmpeg/Pillow audio-to-MP4 visualizer)
# ---------------------------------------------------------------------------

_VISUALIZER_STYLES = frozenset({"waveform", "spectrum", "bars", "scope"})

_VISUALIZER_THEMES: dict[str, dict[str, Any]] = {
    "teal": {
        "bg_hex": "#0F172A",
        "bg_rgb": (15, 23, 42),
        "c1": "0x2BC4B4",
        "c2": "0x5865F2",
        "rgb1": (43, 196, 180),
        "rgb2": (88, 101, 242),
    },
    "blurple": {
        "bg_hex": "#1E1F22",
        "bg_rgb": (30, 31, 34),
        "c1": "0x5865F2",
        "c2": "0xEB459E",
        "rgb1": (88, 101, 242),
        "rgb2": (235, 69, 158),
    },
    "sunset": {
        "bg_hex": "#1A121B",
        "bg_rgb": (26, 18, 27),
        "c1": "0xFAA61A",
        "c2": "0xF2657A",
        "rgb1": (250, 166, 26),
        "rgb2": (242, 101, 122),
    },
    "mono": {
        "bg_hex": "#111317",
        "bg_rgb": (17, 19, 23),
        "c1": "0xF2F3F5",
        "c2": "0x949BA4",
        "rgb1": (242, 243, 245),
        "rgb2": (148, 155, 164),
    },
}


def _parse_visualizer_resolution(req: dict[str, Any]) -> tuple[int, int]:
    raw_res = req.get("resolution")
    if raw_res is not None:
        if not isinstance(raw_res, str):
            raise ValueError("resolution must be '854x480' (480p) or '1280x720' (720p)")
        norm = raw_res.strip().lower()
        if norm in ("", "480p", "854x480"):
            return (854, 480)
        if norm in ("720p", "1280x720"):
            return (1280, 720)
        raise ValueError("resolution must be '854x480' or '1280x720'")
    raw_w = req.get("width")
    if raw_w is not None:
        w = _require_int(raw_w, "width")
        if w == 854:
            return (854, 480)
        if w == 1280:
            return (1280, 720)
        raise ValueError("visualizer width must be 854 or 1280")
    return (854, 480)


def _render_visualizer_overlay(
    width: int,
    height: int,
    title: str,
    subtitle: str,
    accent_rgb: tuple[int, int, int],
) -> Image.Image:
    """Render an optional transparent RGBA title/subtitle overlay for audio_visualizer."""
    overlay = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    if not title and not subtitle:
        return overlay
    draw = ImageDraw.Draw(overlay)
    pad_x = max(24, int(width * 0.04))
    pad_y = max(18, int(height * 0.04))
    f_title = _load_font(max(18, int(height * 0.055)), bold=True)
    f_sub = _load_font(max(13, int(height * 0.036)), bold=False)

    max_tw = width - pad_x * 2 - 24
    title_s = _truncate_text(draw, title, f_title, max_tw) if title else ""
    sub_s = _truncate_text(draw, subtitle, f_sub, max_tw) if subtitle else ""

    bar_h = 16
    if title_s:
        tb = draw.textbbox((0, 0), title_s, font=f_title)
        bar_h += round(tb[3] - tb[1]) + 8
    if sub_s:
        sb = draw.textbbox((0, 0), sub_s, font=f_sub)
        bar_h += round(sb[3] - sb[1]) + 6

    draw.rounded_rectangle(
        [pad_x - 10, pad_y - 8, width - pad_x + 10, pad_y + bar_h],
        radius=12,
        fill=(12, 14, 18, 175),
        outline=(*accent_rgb, 110),
        width=2,
    )
    draw.rounded_rectangle(
        [pad_x - 10, pad_y - 8, pad_x - 4, pad_y + bar_h],
        radius=3,
        fill=(*accent_rgb, 255),
    )

    cur_y = pad_y + 2
    if title_s:
        tb = draw.textbbox((0, 0), title_s, font=f_title)
        draw.text((pad_x + 10 - tb[0], cur_y - tb[1]), title_s, font=f_title, fill=(*TEXT_PRIMARY, 255))
        cur_y += round(tb[3] - tb[1]) + 10
    if sub_s:
        sb = draw.textbbox((0, 0), sub_s, font=f_sub)
        draw.text((pad_x + 10 - sb[0], cur_y - sb[1]), sub_s, font=f_sub, fill=(*TEXT_MUTED, 255))
    return overlay


def _render_bars_raw_mp4(
    input_path: str,
    start: float,
    duration: float,
    width: int,
    height: int,
    theme_cfg: dict[str, Any],
    overlay_img: Image.Image | None,
    raw_mp4: str,
    deadline: float,
) -> None:
    """Render a smooth Pillow+NumPy FFT spectrum bar video to `raw_mp4`."""
    import numpy as np

    sr = 22050
    fps = 24
    decode_args: list[str] = []
    if start > 0:
        decode_args += ["-ss", f"{start:.3f}"]
    decode_args += [
        "-t",
        f"{duration:.3f}",
        "-i",
        input_path,
        "-vn",
        "-ac",
        "1",
        "-ar",
        str(sr),
        "-f",
        "s16le",
        "pipe:1",
    ]
    cmd_pcm = ["ffmpeg", "-hide_banner", "-loglevel", "error", *_inject_protocol_whitelist(decode_args)]
    pcm_res = subprocess.run(
        cmd_pcm,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=_remaining_timeout(deadline, cap=60),
        shell=False,
        check=False,
    )
    if pcm_res.returncode != 0:
        err = pcm_res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg audio decode failed: {err or 'unknown error'}")

    samples = np.frombuffer(pcm_res.stdout, dtype=np.int16).astype(np.float32) / 32768.0
    if samples.size == 0:
        raise ValueError("start time is past the end of the clip")

    total_frames = max(1, min(fps * 60, round((samples.size / float(sr)) * fps)))
    hop = max(1, sr // fps)
    fft_size = 1024
    window = np.hanning(fft_size).astype(np.float32)
    freqs = np.fft.rfftfreq(fft_size, d=1.0 / sr)

    n_bars = 36
    edges = np.geomspace(60.0, 9000.0, n_bars + 1)
    bin_slices: list[tuple[int, int]] = []
    for b in range(n_bars):
        lo_idx = int(np.searchsorted(freqs, edges[b], side="left"))
        hi_idx = int(np.searchsorted(freqs, edges[b + 1], side="right"))
        if hi_idx <= lo_idx:
            hi_idx = min(len(freqs), lo_idx + 1)
        bin_slices.append((lo_idx, hi_idx))

    bg_rgb: tuple[int, int, int] = theme_cfg["bg_rgb"]
    c1: tuple[int, int, int] = theme_cfg["rgb1"]
    c2: tuple[int, int, int] = theme_cfg["rgb2"]
    bar_colors: list[tuple[int, int, int]] = []
    for b in range(n_bars):
        t = b / max(1, n_bars - 1)
        bar_colors.append((
            round(c1[0] * (1.0 - t) + c2[0] * t),
            round(c1[1] * (1.0 - t) + c2[1] * t),
            round(c1[2] * (1.0 - t) + c2[2] * t),
        ))

    base_bg = Image.new("RGBA", (width, height), (*bg_rgb, 255))
    if overlay_img is not None:
        base_bg = Image.alpha_composite(base_bg, overlay_img)
    base_rgb = base_bg.convert("RGB")

    margin_x = int(width * 0.06)
    usable_w = width - 2 * margin_x
    gap = max(3, int(usable_w / (n_bars * 4)))
    bar_w = max(4, (usable_w - gap * (n_bars - 1)) // n_bars)
    start_x = (width - (bar_w * n_bars + gap * (n_bars - 1))) // 2
    base_y = int(height * 0.86)
    max_bar_h = int(height * 0.56)

    enc_args: list[str] = [
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        f"{width}x{height}",
        "-r",
        str(fps),
        "-i",
        "pipe:0",
    ]
    if start > 0:
        enc_args += ["-ss", f"{start:.3f}"]
    enc_args += [
        "-t",
        f"{duration:.3f}",
        "-i",
        input_path,
        "-map",
        "0:v",
        "-map",
        "1:a",
        *_h264_args(crf=20, preset="fast"),
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-shortest",
        raw_mp4,
    ]
    enc_cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *_inject_protocol_whitelist(enc_args)]
    proc = subprocess.Popen(
        enc_cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        shell=False,
    )
    assert proc.stdin is not None
    smoothed = np.zeros(n_bars, dtype=np.float32)
    try:
        try:
            for fi in range(total_frames):
                center = fi * hop
                seg = samples[center : center + fft_size]
                if seg.size < fft_size:
                    padded = np.zeros(fft_size, dtype=np.float32)
                    padded[: seg.size] = seg
                    seg = padded
                spec = np.abs(np.fft.rfft(seg * window)) / (fft_size * 0.5)
                levels = np.zeros(n_bars, dtype=np.float32)
                for b, (lo_i, hi_i) in enumerate(bin_slices):
                    mag = float(np.mean(spec[lo_i:hi_i])) if hi_i > lo_i else 0.0
                    levels[b] = min(1.0, math.sqrt(max(0.0, mag * 6.5)))
                smoothed = np.maximum(levels, smoothed * 0.78)

                frame = base_rgb.copy()
                draw = ImageDraw.Draw(frame)
                for b in range(n_bars):
                    bh = max(4, round(float(smoothed[b]) * max_bar_h))
                    bx0 = start_x + b * (bar_w + gap)
                    by0 = base_y - bh
                    draw.rounded_rectangle(
                        [bx0, by0, bx0 + bar_w, base_y],
                        radius=max(2, bar_w // 3),
                        fill=bar_colors[b],
                    )
                proc.stdin.write(frame.tobytes())
        except BrokenPipeError:
            pass
        finally:
            try:
                proc.stdin.close()
            except OSError:
                pass
        stderr_b = proc.stderr.read() if proc.stderr is not None else b""
        rc = proc.wait(timeout=_remaining_timeout(deadline, cap=60))
        if rc != 0:
            err = stderr_b.decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"ffmpeg visualizer encode failed (exit {rc}): {err or 'unknown error'}")
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=5)
        except Exception:  # noqa: BLE001
            pass
        raise


def op_audio_visualizer(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    deadline = _deadline_from_req(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_mp4",))
    preview_path = req.get("preview_png")
    _ensure_distinct_output([input_path], output_path, preview_path)

    style = str(req.get("style") or "waveform").strip().lower()
    if style not in _VISUALIZER_STYLES:
        allowed = ", ".join(sorted(_VISUALIZER_STYLES))
        raise ValueError(f"unsupported visualizer style {style!r} (expected one of: {allowed})")

    theme = str(req.get("theme") or "teal").strip().lower()
    if theme not in _VISUALIZER_THEMES:
        allowed = ", ".join(sorted(_VISUALIZER_THEMES))
        raise ValueError(f"unsupported visualizer theme {theme!r} (expected one of: {allowed})")
    theme_cfg = _VISUALIZER_THEMES[theme]

    width, height = _parse_visualizer_resolution(req)
    title = _clean_text(req.get("title"), max_len=100)
    subtitle = _clean_text(req.get("subtitle"), max_len=140)
    has_overlay = bool(title or subtitle)

    start = max(0.0, _require_float(req.get("start"), "start", 0.0))
    raw_dur = _finite_float(req.get("duration"), "duration", None)
    if raw_dur is not None and not (0.5 <= raw_dur <= 60.0):
        raise ValueError("duration for audio_visualizer must be between 0.5 and 60.0 seconds")

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if not info["has_audio"]:
        raise ValueError("input file contains no audio stream")
    src_dur = info["duration"]
    if src_dur is not None and start >= src_dur:
        raise ValueError("start time is past the end of the clip")

    if raw_dur is not None:
        duration = raw_dur
    elif src_dur is not None:
        duration = max(0.5, min(60.0, src_dur - start))
    else:
        duration = 30.0

    try:
        with tempfile.TemporaryDirectory(prefix="vivy-vis-") as tmp:
            tmp_path = Path(tmp)
            overlay_png = str(tmp_path / "overlay.png")
            overlay_img: Image.Image | None = None
            if has_overlay:
                overlay_img = _render_visualizer_overlay(width, height, title, subtitle, theme_cfg["rgb1"])
                overlay_img.save(overlay_png, "PNG")

            final_size = 0
            if style == "bars":
                raw_mp4 = str(tmp_path / "bars_raw.mp4")
                _render_bars_raw_mp4(
                    input_path,
                    start,
                    duration,
                    width,
                    height,
                    theme_cfg,
                    overlay_img,
                    raw_mp4,
                    deadline,
                )
                if os.path.getsize(raw_mp4) <= max_media_bytes:
                    Path(output_path).parent.mkdir(parents=True, exist_ok=True)
                    Path(output_path).write_bytes(Path(raw_mp4).read_bytes())
                    final_size = os.path.getsize(output_path)
                else:
                    for crf in (26, 30, 34):
                        _run_ffmpeg(
                            [
                                "-i",
                                raw_mp4,
                                *_h264_args(crf=crf, preset="fast"),
                                "-c:a",
                                "copy",
                                output_path,
                            ],
                            timeout=_remaining_timeout(deadline, cap=90),
                        )
                        final_size = os.path.getsize(output_path)
                        if final_size <= max_media_bytes or deadline - time.monotonic() < 3.0:
                            break
            else:
                bg_hex = theme_cfg["bg_hex"]
                c1 = theme_cfg["c1"]
                c2 = theme_cfg["c2"]
                if style == "waveform":
                    vis_node = f"[0:a]showwaves=s={width}x{height}:mode=cline:colors={c1}|{c2}:rate=30,format=rgb24[vis_raw]"
                elif style == "spectrum":
                    vis_node = f"[0:a]showfreqs=s={width}x{height}:mode=line:fscale=log:ascale=sqrt:colors={c1}|{c2},format=rgb24[vis_raw]"
                else:
                    r, g, b = theme_cfg["rgb1"]
                    vis_node = (
                        f"[0:a]aformat=channel_layouts=stereo,"
                        f"avectorscope=s={width}x{height}:mode=lissajous:draw=line:scale=sqrt:"
                        f"rc={r}:gc={g}:bc={b},format=rgb24[vis_raw]"
                    )

                for crf in (20, 26, 30, 34):
                    cmd_args: list[str] = []
                    if start > 0:
                        cmd_args += ["-ss", f"{start:.3f}"]
                    cmd_args += ["-t", f"{duration:.3f}", "-i", input_path]

                    fc_parts = [
                        f"color=c={bg_hex}:s={width}x{height}:r=30,format=rgb24[bg]",
                        vis_node,
                        "[bg][vis_raw]blend=all_mode=lighten:shortest=1,setpts=PTS-STARTPTS[vis]",
                    ]
                    if has_overlay:
                        cmd_args += ["-i", overlay_png]
                        fc_parts.append("[1:v]setpts=PTS-STARTPTS[ov]")
                        fc_parts.append("[vis][ov]overlay=0:0:shortest=0:format=auto,format=yuv420p[vout]")
                    else:
                        fc_parts.append("[vis]format=yuv420p[vout]")

                    cmd_args += [
                        "-filter_complex",
                        ";".join(fc_parts),
                        "-map",
                        "[vout]",
                        "-map",
                        "0:a",
                        *_h264_args(crf=crf, preset="fast"),
                        "-c:a",
                        "aac",
                        "-b:a",
                        "128k",
                        "-shortest",
                        output_path,
                    ]
                    _run_ffmpeg(cmd_args, timeout=_remaining_timeout(deadline, cap=120))
                    if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
                        raise RuntimeError("rendered visualizer video is empty")
                    final_size = os.path.getsize(output_path)
                    if final_size <= max_media_bytes or deadline - time.monotonic() < 3.0:
                        break

            if final_size == 0:
                raise RuntimeError("rendered visualizer video is empty")
            if final_size > max_media_bytes:
                raise RuntimeError(
                    f"visualizer video is still too large for Discord ({final_size / 1_048_576:.1f} MB)"
                )

            want_preview = isinstance(preview_path, str) and bool(preview_path.strip())
            if bool(req.get("skip_output_probe", False)) and not want_preview:
                out_dur = duration
            else:
                out_info = _probe_media(output_path)
                if not out_info["has_video"]:
                    raise RuntimeError("rendered visualizer contains no video frames")
                out_dur = out_info["duration"] or duration

            if want_preview:
                assert isinstance(preview_path, str)
                mid_t = max(0.0, min(out_dur * 0.45, max(0.0, out_dur - 0.1)))
                _extract_probe_frame(output_path, mid_t, _bounded_scale_filter(1024, 1024), preview_path.strip())

        result: dict[str, Any] = {
            "ok": True,
            "op": "audio_visualizer",
            "output_file": output_path,
            "style": style,
            "theme": theme,
            "width": width,
            "height": height,
            "duration": round(float(out_dur), 2),
            "bytes": final_size,
        }
        if isinstance(preview_path, str) and preview_path.strip():
            result["preview_png"] = preview_path.strip()
        return result
    except Exception:
        _cleanup_on_error(output_path, preview_path, protected={input_path})
        raise


# ---------------------------------------------------------------------------
# Operation 7: burn_subtitles (ASS tag-sanitized cue rendering with cwd=tmp)
# ---------------------------------------------------------------------------

_SUBTITLE_STYLES = frozenset({"clean", "box", "bold_yellow"})


def _sanitize_ass_text(raw: Any) -> str:
    """Strip ASS override tags (`{`, `}`, `\\`) and control chars before normalizing newlines."""
    if raw is None:
        return ""
    text = str(raw).replace("\r\n", "\n").replace("\r", "\n")
    # Strip `{`, `}`, and `\` completely so user/LLM text can never inject ASS override tags.
    cleaned = "".join(ch for ch in text if ch not in ("{", "}", "\\") and (ch == "\n" or ord(ch) >= 32)).strip()
    if len(cleaned) > 300:
        cleaned = cleaned[:300].rstrip()
    if not cleaned:
        return ""
    lines = [ln.strip() for ln in cleaned.split("\n") if ln.strip()]
    return r"\N".join(lines)


_MAX_ASS_SECS = 359999.99


def _format_ass_timestamp(secs: float) -> str:
    if not math.isfinite(secs) or secs < 0.0 or secs > _MAX_ASS_SECS:
        raise ValueError(f"subtitle timestamp {secs!r} out of ASS range (0..={_MAX_ASS_SECS})")
    cs_total = max(0, round(secs * 100.0))
    cs = cs_total % 100
    s_total = cs_total // 100
    s = s_total % 60
    m_total = s_total // 60
    m = m_total % 60
    h = m_total // 60
    return f"{h}:{m:02d}:{s:02d}.{cs:02d}"


def _build_ass_document(cues: list[dict[str, Any]], style: str) -> str:
    if style == "box":
        style_line = (
            "Style: Default,DejaVu Sans,42,&H00FFFFFF,&H000000FF,&H900F172A,&HC80F172A,"
            "1,0,0,0,100,100,0,0,3,10,0,2,36,36,34,1"
        )
    elif style == "bold_yellow":
        style_line = (
            "Style: Default,DejaVu Sans,48,&H0029D4FF,&H000000FF,&H00000000,&H80000000,"
            "1,0,0,0,100,100,0,0,1,4,2,2,36,36,36,1"
        )
    else:
        style_line = (
            "Style: Default,DejaVu Sans,44,&H00FFFFFF,&H000000FF,&H00101216,&H60000000,"
            "1,0,0,0,100,100,0,0,1,3,1,2,36,36,34,1"
        )

    lines = [
        "[Script Info]",
        "ScriptType: v4.00+",
        "PlayResX: 1280",
        "PlayResY: 720",
        "WrapStyle: 0",
        "ScaledBorderAndShadow: yes",
        "",
        "[V4+ Styles]",
        (
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, "
            "Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, "
            "Alignment, MarginL, MarginR, MarginV, Encoding"
        ),
        style_line,
        "",
        "[Events]",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
    ]
    for cue in cues:
        st = _format_ass_timestamp(float(cue["start"]))
        en = _format_ass_timestamp(float(cue["end"]))
        txt = str(cue["text"])
        lines.append(f"Dialogue: 0,{st},{en},Default,,0,0,0,,{txt}")
    return "\n".join(lines) + "\n"


def op_burn_subtitles(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    deadline = _deadline_from_req(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_mp4",))
    preview_path = req.get("preview_png")
    _ensure_distinct_output([input_path], output_path, preview_path)

    style = str(req.get("style") or "clean").strip().lower()
    if style not in _SUBTITLE_STYLES:
        allowed = ", ".join(sorted(_SUBTITLE_STYLES))
        raise ValueError(f"unsupported subtitle style {style!r} (expected one of: {allowed})")

    raw_cues = req.get("cues")
    if not isinstance(raw_cues, list) or not (1 <= len(raw_cues) <= 200):
        raise ValueError("cues must be a list of 1 to 200 subtitle cue objects")

    validated_cues: list[dict[str, Any]] = []
    for idx, cue in enumerate(raw_cues):
        if not isinstance(cue, dict):
            raise ValueError(f"cues[{idx}] must be an object with start, end, and text")
        c_start = _require_float(cue.get("start"), f"cues[{idx}].start")
        c_end = _require_float(cue.get("end"), f"cues[{idx}].end")
        if c_start < 0.0 or c_end <= c_start or c_end > _MAX_ASS_SECS:
            raise ValueError(f"cues[{idx}] must satisfy 0 <= start < end <= {_MAX_ASS_SECS}")
        c_text = _sanitize_ass_text(cue.get("text"))
        if not c_text:
            raise ValueError(f"cues[{idx}].text cannot be empty")
        validated_cues.append({"start": c_start, "end": c_end, "text": c_text})

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if not info["has_video"]:
        raise ValueError("input file contains no video stream")
    has_audio = bool(info["has_audio"])
    has_alpha = bool(info.get("has_alpha"))
    ass_doc = _build_ass_document(validated_cues, style)

    try:
        with tempfile.TemporaryDirectory(prefix="vivy-subs-") as tmp:
            tmp_path = Path(tmp)
            ass_path = tmp_path / "subs.ass"
            ass_path.write_text(ass_doc, encoding="utf-8")

            attempts: list[tuple[int, float]] = [
                (20, 1.0),
                (26, 1.0),
                (30, 0.78),
                (34, 0.60),
            ]
            final_size = 0
            for crf, scale_mult in attempts:
                max_dim = _even(max(128, min(1280, round(1280 * scale_mult))))
                scale_expr = _bounded_scale_filter(max_dim, max_dim)
                v_chain = ["setpts=PTS-STARTPTS", "fps=fps='min(60,source_fps)'", scale_expr]

                cmd_args: list[str] = ["-i", input_path]
                if has_alpha:
                    fc = (
                        f"[0:v]{','.join(v_chain)},split[m_bg][m_fg];"
                        "[m_bg]format=rgb24,drawbox=x=0:y=0:w=iw:h=ih:color=#0F172A:t=fill[matte];"
                        "[matte][m_fg]overlay=0:0:shortest=0:format=auto,ass=subs.ass[vout]"
                    )
                    cmd_args += ["-filter_complex", fc, "-map", "[vout]"]
                    if has_audio:
                        cmd_args += ["-map", "0:a?"]
                else:
                    v_chain.append("ass=subs.ass")
                    cmd_args += ["-vf", ",".join(v_chain)]

                cmd_args += _h264_args(crf=crf, preset="fast")
                if has_audio:
                    cmd_args += ["-c:a", "aac", "-b:a", "128k"]
                else:
                    cmd_args += ["-an"]
                cmd_args += ["-t", "60.0", output_path]

                _run_ffmpeg(cmd_args, timeout=_remaining_timeout(deadline, cap=120), cwd=tmp)
                if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
                    raise RuntimeError("rendered subtitled video is empty")
                final_size = os.path.getsize(output_path)
                if final_size <= max_media_bytes or deadline - time.monotonic() < 3.0:
                    break

            if final_size == 0:
                raise RuntimeError("rendered subtitled video is empty")
            if final_size > max_media_bytes:
                raise RuntimeError(
                    f"subtitled video is still too large for Discord ({final_size / 1_048_576:.1f} MB)"
                )

            want_preview = isinstance(preview_path, str) and bool(preview_path.strip())
            if bool(req.get("skip_output_probe", False)) and not want_preview:
                out_info: dict[str, Any] = {"has_video": True, "duration": 1.0}
            else:
                out_info = _probe_media(output_path)
                if not out_info["has_video"]:
                    raise RuntimeError("rendered subtitled video contains no video frames")

            if want_preview:
                assert isinstance(preview_path, str)
                out_dur = float(out_info["duration"] or 1.0)
                mid_t = max(0.0, min(out_dur * 0.45, max(0.0, out_dur - 0.1)))
                _extract_probe_frame(output_path, mid_t, _bounded_scale_filter(1024, 1024), preview_path.strip())

        result: dict[str, Any] = {
            "ok": True,
            "op": "burn_subtitles",
            "output_file": output_path,
            "style": style,
            "cues": len(validated_cues),
            "bytes": final_size,
        }
        if isinstance(preview_path, str) and preview_path.strip():
            result["preview_png"] = preview_path.strip()
        return result
    except Exception:
        _cleanup_on_error(output_path, preview_path, protected={input_path})
        raise


# ---------------------------------------------------------------------------
# Entrypoint & hot-worker dispatch
# ---------------------------------------------------------------------------


_OPS = {
    "video_to_gif": op_video_to_gif,
    "edit_video": op_edit_video,
    "edit_audio": op_edit_audio,
    "edit_image": op_edit_image,
    "render_chart": op_render_chart,
    "audio_visualizer": op_audio_visualizer,
    "burn_subtitles": op_burn_subtitles,
}


def run_request(req: dict[str, Any]) -> dict[str, Any]:
    if not isinstance(req, dict):
        raise ValueError("request payload must be a JSON object")
    op = str(req.get("op") or "").strip().lower()
    handler = _OPS.get(op)
    if handler is None:
        allowed = ", ".join(sorted(_OPS))
        raise ValueError(f"unsupported op {op!r} (expected one of: {allowed})")
    return handler(req)


def main() -> int:
    try:
        raw = sys.stdin.buffer.read().decode("utf-8")
        if not raw.strip():
            raise ValueError("Empty stdin; expected JSON payload")
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise ValueError("Expected a JSON object on stdin")
        result = run_request(req)
        sys.stdout.write(json.dumps(result) + "\n")
        return 0
    except Exception as exc:  # noqa: BLE001
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
