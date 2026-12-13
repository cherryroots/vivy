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
    MP3 or OGG output under 9.8 MB.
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
from pathlib import Path
from typing import Any

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

from PIL import Image, ImageDraw, ImageFont, ImageOps  # noqa: E402

# Guard against decompression bombs on untrusted uploaded images.
Image.MAX_IMAGE_PIXELS = 40_000_000

try:
    import mujoco_gpu  # type: ignore[import-not-found]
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
    return int(round(f))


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
        p = item.strip()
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
            return val.strip()
    raise ValueError("missing required output_file path")


def _inject_protocol_whitelist(args: list[str]) -> list[str]:
    """Ensure every `-i` input receives `-protocol_whitelist file`."""
    out: list[str] = []
    for idx, arg in enumerate(args):
        if arg == "-i" and (idx < 2 or args[idx - 2] != "-protocol_whitelist"):
            out.extend(["-protocol_whitelist", "file"])
        out.append(arg)
    return out


def _run_ffmpeg(args: list[str], timeout: int = 120) -> None:
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *_inject_protocol_whitelist(args)]
    res = subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
        shell=False,
        check=False,
    )
    if res.returncode != 0:
        err = res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg failed (exit {res.returncode}): {err or 'unknown error'}")


def _probe_via_ffmpeg_stderr(path: str) -> dict[str, Any]:
    """Fallback probe using `ffmpeg -protocol_whitelist file -i <path>` stderr parsing."""
    info: dict[str, Any] = {
        "has_video": False,
        "has_audio": False,
        "duration": None,
        "width": None,
        "height": None,
        "format_name": None,
    }
    cmd = ["ffmpeg", "-hide_banner", "-protocol_whitelist", "file", "-i", path]
    try:
        res = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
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
            info["has_video"] = True
            tail = line.split("Video:", 1)[1]
            m_dim = re.search(r"(?:,\s*|\s)(\d{1,6})x(\d{1,6})(?=[,\s\[]|$)", tail)
            if m_dim:
                info["width"] = int(m_dim.group(1))
                info["height"] = int(m_dim.group(2))
        elif "Audio:" in line:
            info["has_audio"] = True

    return info


def _probe_media(path: str) -> dict[str, Any]:
    """Safely inspect media streams/duration with ffprobe (falling back to ffmpeg -i)."""
    info: dict[str, Any] = {
        "has_video": False,
        "has_audio": False,
        "duration": None,
        "width": None,
        "height": None,
        "format_name": None,
    }
    cmd = [
        "ffprobe",
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format=format_name,duration:stream=codec_type,width,height",
        "-of",
        "json",
        path,
    ]
    try:
        res = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=15,
            shell=False,
            check=False,
        )
    except FileNotFoundError:
        return _probe_via_ffmpeg_stderr(path)
    except Exception:  # noqa: BLE001
        return info

    if res.returncode != 0:
        return info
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
            if ctype == "video" and not info["has_video"]:
                info["has_video"] = True
                if stream.get("width") and stream.get("height"):
                    info["width"] = int(stream["width"])
                    info["height"] = int(stream["height"])
            elif ctype == "audio":
                info["has_audio"] = True
    except Exception:  # noqa: BLE001
        pass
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
    """Scale preserving aspect ratio inside (max_w, max_h) with even >=2 output dims."""
    w = _even(max(2, max_w))
    h = _even(max(2, max_h))
    return (
        f"scale=w={w}:h={h}:force_original_aspect_ratio=decrease:flags=lanczos,"
        "scale=w='max(2,trunc(iw/2)*2)':h='max(2,trunc(ih/2)*2)'"
    )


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
            x = (width - tw) // 2
            y = start_y + idx * line_h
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


def op_video_to_gif(req: dict[str, Any]) -> dict[str, Any]:
    gif_target_bytes, max_media_bytes = _output_limits(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_gif",))
    preview_path = req.get("preview_png")

    start = max(0.0, _finite_float(req.get("start"), "start", 0.0) or 0.0)
    duration = _finite_float(req.get("duration"), "duration", 5.0)
    assert duration is not None
    duration = max(0.2, min(15.0, duration))

    fps = _finite_int(req.get("fps"), "fps", 15)
    assert fps is not None
    fps = max(8, min(24, fps))

    width = _finite_int(req.get("width"), "width", 480)
    assert width is not None
    width = _even(max(200, min(640, width)))

    top_text = _clean_text(req.get("top_text"), max_len=160)
    bottom_text = _clean_text(req.get("bottom_text"), max_len=160)
    has_caption = bool(top_text or bottom_text)

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if info["duration"] is not None and start >= info["duration"]:
        raise ValueError("start time is past the end of the clip")

    with tempfile.TemporaryDirectory(prefix="vivy-gif-") as tmp:
        tmp_path = Path(tmp)
        palette_png = str(tmp_path / "palette.png")
        overlay_png = str(tmp_path / "overlay.png")
        probe_png = str(tmp_path / "probe.png")

        cur_w = width
        cur_fps = fps
        final_size = 0

        for attempt in range(5):
            cur_h = _even(max(200, min(640, int(round(640 * (cur_w / max(1, width)))))))
            scale_expr = _bounded_scale_filter(cur_w, cur_h)
            if has_caption:
                fw, fh = _extract_probe_frame(input_path, start, scale_expr, probe_png)
                render_caption_overlay(fw, fh, top_text, bottom_text).save(overlay_png, "PNG")

            trim_args: list[str] = []
            if start > 0:
                trim_args += ["-ss", f"{start:.3f}"]
            trim_args += ["-t", f"{duration:.3f}", "-i", input_path]

            if has_caption:
                pass1_args = [
                    *trim_args,
                    "-i",
                    overlay_png,
                    "-filter_complex",
                    f"[0:v]fps={cur_fps},{scale_expr}[base];"
                    "[base][1:v]overlay=0:0:shortest=0,palettegen=stats_mode=diff",
                    palette_png,
                ]
                pass2_args = [
                    *trim_args,
                    "-i",
                    overlay_png,
                    "-i",
                    palette_png,
                    "-filter_complex",
                    f"[0:v]fps={cur_fps},{scale_expr}[base];"
                    "[base][1:v]overlay=0:0:shortest=0[cap];"
                    "[cap][2:v]paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle",
                    "-loop",
                    "0",
                    output_path,
                ]
            else:
                pass1_args = [
                    *trim_args,
                    "-vf",
                    f"fps={cur_fps},{scale_expr},palettegen=stats_mode=diff",
                    palette_png,
                ]
                pass2_args = [
                    *trim_args,
                    "-i",
                    palette_png,
                    "-filter_complex",
                    f"[0:v]fps={cur_fps},{scale_expr}[x];"
                    "[x][1:v]paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle",
                    "-loop",
                    "0",
                    output_path,
                ]

            _run_ffmpeg(pass1_args, timeout=90)
            if not os.path.isfile(palette_png) or os.path.getsize(palette_png) == 0:
                raise ValueError("start time is past the end of the clip")
            _run_ffmpeg(pass2_args, timeout=90)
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


# ---------------------------------------------------------------------------
# Operation 2: edit_video
# ---------------------------------------------------------------------------


def op_edit_video(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_mp4",))
    preview_path = req.get("preview_png")

    start = max(0.0, _finite_float(req.get("start"), "start", 0.0) or 0.0)
    duration_raw = _finite_float(req.get("duration"), "duration", None)
    duration = max(0.2, min(60.0, duration_raw)) if duration_raw is not None else 60.0

    speed = _finite_float(req.get("speed"), "speed", 1.0)
    assert speed is not None
    speed = max(0.25, min(4.0, speed))

    width_raw = _finite_int(req.get("width"), "width", None)
    mute = bool(req.get("mute", False))
    top_text = _clean_text(req.get("top_text"), max_len=160)
    bottom_text = _clean_text(req.get("bottom_text"), max_len=160)
    has_caption = bool(top_text or bottom_text)

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    if info["duration"] is not None and start >= info["duration"]:
        raise ValueError("start time is past the end of the clip")
    has_audio = bool(info["has_audio"]) and not mute

    if width_raw is not None:
        base_w: int | None = _even(max(128, min(1280, width_raw)))
    elif info["width"] is not None:
        base_w = _even(max(128, min(1280, int(info["width"]))))
    else:
        base_w = None

    with tempfile.TemporaryDirectory(prefix="vivy-vid-") as tmp:
        tmp_path = Path(tmp)
        overlay_png = str(tmp_path / "overlay.png")
        probe_png = str(tmp_path / "probe.png")

        # Try quality levels so output always stays under Discord's 9.8 MB cap.
        attempts: list[tuple[int, float]] = [
            (20, 1.0),
            (26, 1.0),
            (30, 0.78),
            (34, 0.60),
        ]
        final_size = 0
        used_w = base_w

        for crf, scale_mult in attempts:
            max_h = _even(max(128, min(1280, int(round(1280 * scale_mult)))))
            if base_w is not None:
                cur_w = _even(max(128, min(1280, int(round(base_w * scale_mult)))))
                scale_expr = _bounded_scale_filter(cur_w, max_h)
                used_w = cur_w
            elif scale_mult < 0.99:
                cur_w = _even(int(round(720 * scale_mult)))
                scale_expr = _bounded_scale_filter(cur_w, max_h)
                used_w = cur_w
            else:
                scale_expr = _bounded_scale_filter(1280, 1280)

            if has_caption:
                fw, fh = _extract_probe_frame(input_path, start, scale_expr, probe_png)
                render_caption_overlay(fw, fh, top_text, bottom_text).save(overlay_png, "PNG")

            v_filters = [scale_expr]
            if abs(speed - 1.0) > 1e-4:
                v_filters.append(f"setpts=(PTS-STARTPTS)/{speed:.6f}")
            vf_chain = ",".join(v_filters)

            cmd_args: list[str] = []
            if start > 0:
                cmd_args += ["-ss", f"{start:.3f}"]
            cmd_args += ["-t", f"{duration:.3f}", "-i", input_path]

            if has_caption:
                cmd_args += [
                    "-i",
                    overlay_png,
                    "-filter_complex",
                    f"[0:v]{vf_chain}[base];[base][1:v]overlay=0:0[vout]",
                    "-map",
                    "[vout]",
                ]
                if has_audio:
                    cmd_args += ["-map", "0:a?"]
            else:
                cmd_args += ["-vf", vf_chain]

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
            _run_ffmpeg(cmd_args, timeout=120)

            if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
                if start > 0:
                    raise ValueError("start time is past the end of the clip")
                raise RuntimeError("rendered video is empty")

            final_size = os.path.getsize(output_path)
            if final_size <= max_media_bytes:
                break

        if final_size == 0:
            raise RuntimeError("rendered video is empty")
        if final_size > max_media_bytes:
            raise RuntimeError(
                f"video is still too large for Discord ({final_size / 1_048_576:.1f} MB); "
                "try trimming duration or lowering width"
            )

        out_info = _probe_media(output_path)
        if not out_info["has_video"]:
            if start > 0:
                raise ValueError("start time is past the end of the clip")
            raise RuntimeError("rendered video contains no video frames")
        out_w = out_info["width"] or used_w or 0
        out_h = out_info["height"] or 0
        out_dur = out_info["duration"] or min(60.0, duration / speed)

        if isinstance(preview_path, str) and preview_path.strip():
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


# ---------------------------------------------------------------------------
# Operation 3: edit_audio
# ---------------------------------------------------------------------------


def op_edit_audio(req: dict[str, Any]) -> dict[str, Any]:
    _, max_media_bytes = _output_limits(req)
    input_path = _get_input_files(req, min_count=1, max_count=1)[0]
    output_path = _get_output_path(req, fallback_keys=("output_audio",))

    start = max(0.0, _finite_float(req.get("start"), "start", 0.0) or 0.0)
    duration_raw = _finite_float(req.get("duration"), "duration", None)
    duration = max(0.2, min(180.0, duration_raw)) if duration_raw is not None else 180.0

    speed = _finite_float(req.get("speed"), "speed", 1.0)
    assert speed is not None
    speed = max(0.5, min(3.0, speed))

    volume_db = _finite_float(req.get("volume_db"), "volume_db", 0.0)
    assert volume_db is not None
    volume_db = max(-24.0, min(18.0, volume_db))

    fade_in = max(0.0, min(30.0, _finite_float(req.get("fade_in"), "fade_in", 0.0) or 0.0))
    fade_out = max(0.0, min(30.0, _finite_float(req.get("fade_out"), "fade_out", 0.0) or 0.0))

    fmt = str(req.get("format") or "").strip().lower().lstrip(".")
    if not fmt:
        ext = Path(output_path).suffix.lower().lstrip(".")
        fmt = ext if ext in ("mp3", "ogg") else "mp3"
    if fmt not in ("mp3", "ogg"):
        raise ValueError("audio format must be 'mp3' or 'ogg'")

    info = _probe_media(input_path)
    _validate_input_media(input_path, info)
    src_dur = info["duration"]
    if src_dur is not None and start >= src_dur:
        raise ValueError("start time is past the end of the clip")
    if src_dur is not None:
        avail = max(0.1, src_dur - start)
        eff_in = min(duration, avail)
    else:
        eff_in = duration
    est_out_dur = max(0.1, eff_in / speed)

    afilters: list[str] = []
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
        _run_ffmpeg(args, timeout=90)
        if not os.path.isfile(output_path) or os.path.getsize(output_path) == 0:
            if start > 0:
                raise ValueError("start time is past the end of the clip")
            raise RuntimeError("rendered audio is empty")

    if fmt == "ogg":
        try:
            encode_audio(["-c:a", "libopus", "-b:a", "128k"])
        except RuntimeError:
            encode_audio(["-c:a", "libvorbis", "-q:a", "4"])
        if os.path.getsize(output_path) > max_media_bytes:
            try:
                encode_audio(["-c:a", "libopus", "-b:a", "64k"])
            except RuntimeError:
                encode_audio(["-c:a", "libvorbis", "-q:a", "2"])
    else:
        for bitrate in ("160k", "96k", "64k"):
            encode_audio(["-c:a", "libmp3lame", "-b:a", bitrate])
            if os.path.getsize(output_path) <= max_media_bytes:
                break

    final_size = os.path.getsize(output_path)
    if final_size == 0:
        raise RuntimeError("rendered audio is empty")
    if final_size > max_media_bytes:
        raise RuntimeError(
            f"audio file is too large for Discord ({final_size / 1_048_576:.1f} MB); "
            "try a shorter duration"
        )

    out_info = _probe_media(output_path)
    if not out_info["has_audio"]:
        if start > 0:
            raise ValueError("start time is past the end of the clip")
        raise RuntimeError("rendered audio contains no audio frames")
    out_dur = out_info["duration"] or est_out_dur
    return {
        "ok": True,
        "op": "edit_audio",
        "output_file": output_path,
        "format": fmt,
        "duration": round(float(out_dur), 2),
        "speed": round(speed, 2),
        "bytes": final_size,
    }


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
            max(1, int(round(img.width * (target_h / max(1, img.height)))))
            for img in images
        ]
        avail_w = max(n, MAX_IMAGE_DIM - pad * (n + 1))
        sum_w = sum(widths)
        if sum_w > avail_w:
            shrink = avail_w / max(1, sum_w)
            target_h = max(1, min(MAX_IMAGE_DIM, int(round(target_h * shrink))))
            widths = [max(1, min(MAX_IMAGE_DIM, int(round(w * shrink)))) for w in widths]
            while sum(widths) > avail_w:
                widest = max(range(n), key=lambda i: widths[i])
                if widths[widest] <= 1:
                    break
                widths[widest] -= 1
        target_h = max(1, min(MAX_IMAGE_DIM, target_h))
        scaled = [
            img.resize((max(1, min(MAX_IMAGE_DIM, w)), target_h), Image.Resampling.LANCZOS)
            for img, w in zip(images, widths)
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
            max(1, int(round(img.height * (target_w / max(1, img.width)))))
            for img in images
        ]
        avail_h = max(n, MAX_IMAGE_DIM - pad * (n + 1))
        sum_h = sum(heights)
        if sum_h > avail_h:
            shrink = avail_h / max(1, sum_h)
            target_w = max(1, min(MAX_IMAGE_DIM, int(round(target_w * shrink))))
            heights = [max(1, min(MAX_IMAGE_DIM, int(round(h * shrink)))) for h in heights]
            while sum(heights) > avail_h:
                tallest = max(range(n), key=lambda i: heights[i])
                if heights[tallest] <= 1:
                    break
                heights[tallest] -= 1
        target_w = max(1, min(MAX_IMAGE_DIM, target_w))
        scaled = [
            img.resize((target_w, max(1, min(MAX_IMAGE_DIM, h))), Image.Resampling.LANCZOS)
            for img, h in zip(images, heights)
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

    loaded: list[Image.Image] = []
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
            loaded.append(img)

    layout = str(req.get("layout") or "").strip().lower()
    if len(loaded) >= 2:
        if not layout:
            layout = "horizontal" if len(loaded) == 2 else "grid"
        if layout not in ("horizontal", "vertical", "grid"):
            raise ValueError("collage layout must be 'horizontal', 'vertical', or 'grid'")
        padding = _finite_int(req.get("padding"), "padding", 12)
        assert padding is not None
        img = _build_collage(loaded, layout, padding)
    else:
        img = loaded[0]

    # Optional normalized crop_box: [x0, y0, x1, y1] in 0.0..=1.0
    crop_box = req.get("crop_box")
    if crop_box is not None:
        if not isinstance(crop_box, list) or len(crop_box) != 4:
            raise ValueError("crop_box must be [x0, y0, x1, y1] normalized in 0..1")
        vals = [_finite_float(v, "crop_box", 0.0) for v in crop_box]
        x0, y0, x1, y1 = (vals[0] or 0.0, vals[1] or 0.0, vals[2] or 0.0, vals[3] or 0.0)
        if not (0.0 <= x0 < x1 <= 1.0 and 0.0 <= y0 < y1 <= 1.0):
            raise ValueError("crop_box coordinates must satisfy 0 <= x0 < x1 <= 1 and 0 <= y0 < y1 <= 1")
        w, h = img.size
        left = int(round(x0 * w))
        top = int(round(y0 * h))
        right = max(left + 1, int(round(x1 * w)))
        bottom = max(top + 1, int(round(y1 * h)))
        img = img.crop((left, top, right, bottom))

    # Optional rotation (clockwise: 0, 90, 180, 270)
    rotate_deg = _finite_int(req.get("rotate_deg"), "rotate_deg", 0) or 0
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
        nw = max(1, int(round(w * scale)))
        nh = max(1, int(round(h * scale)))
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

    if fmt == "jpg":
        bg = Image.new("RGBA", img.size, (*BG_OUTER, 255))
        flat = Image.alpha_composite(bg, img).convert("RGB")
        flat.save(output_path, format="JPEG", quality=92, optimize=True)
    else:
        img.save(output_path, format="PNG", optimize=True)

    final_size = os.path.getsize(output_path)
    if final_size > max_media_bytes and fmt == "png":
        # Re-save slightly smaller if PNG somehow exceeded Discord's cap.
        img.thumbnail((1600, 1600), Image.Resampling.LANCZOS)
        img.save(output_path, format="PNG", optimize=True)
        final_size = os.path.getsize(output_path)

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
        return f"{int(round(value)):,}"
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
            f = _finite_float(v, f"series[{idx}].values[{v_idx}]")
            assert f is not None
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
                enumerate(zip(labels, values)),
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

        for idx, (lbl, val) in enumerate(zip(pie_labels, pie_values)):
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
            return inner_x0 + int(round(((v - lo) / span) * max(1, inner_x1 - inner_x0)))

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
            return inner_y1 - int(round(((v - lo) / span) * max(1, inner_y1 - inner_y0)))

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
                return plot_x0 + margin_x + int(round((i / (n_cats - 1)) * usable_w))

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

            # Smart X-axis tick thinning when many labels are present.
            step = max(1, math.ceil(n_cats / 10))
            slot_w = max(56 * s, usable_w // max(1, min(n_cats, 10)))
            for ci in range(0, n_cats, step):
                lbl_str = _truncate_text(draw, labels[ci], f_axis, slot_w)
                draw.text((x_idx(ci), plot_y1 + 14 * s), lbl_str, font=f_axis, fill=TEXT_MUTED, anchor="mt")
            if (n_cats - 1) % step != 0 and n_cats > 1:
                lbl_str = _truncate_text(draw, labels[-1], f_axis, slot_w)
                draw.text((x_idx(n_cats - 1), plot_y1 + 14 * s), lbl_str, font=f_axis, fill=TEXT_MUTED, anchor="mt")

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
# Entrypoint & hot-worker dispatch
# ---------------------------------------------------------------------------


_OPS = {
    "video_to_gif": op_video_to_gif,
    "edit_video": op_edit_video,
    "edit_audio": op_edit_audio,
    "edit_image": op_edit_image,
    "render_chart": op_render_chart,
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
