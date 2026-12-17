#!/usr/bin/env python3
"""Shared GPU rendering (Filament PBR `mjrf`) & hardware H.264 helper for Vivy's MuJoCo scripts.

On headless Linux servers (`MUJOCO_GL=osmesa`), this module keeps the fast,
lightweight CPU settings (classic OpenGL renderer, 24 fps, `libx264`).
On desktop GPUs (such as Windows with an AMD RX 7900 XTX or macOS Metal), it
automatically enables:
  - Async double-buffered MuJoCo Filament PBR (`mujoco.mjrf`) with a persistent
    context reused across renders in the hot worker pool (falls back cleanly to
    classic `mujoco.Renderer`)
  - Background zero-copy `AsyncVideoWriter` thread so GPU rendering, physics
    stepping, and hardware H.264 encoding all run in parallel
  - Hardware H.264 encoding (`h264_amf` / `h264_nvenc` / `h264_qsv` /
    `h264_videotoolbox`, falling back to `libx264`), always `yuv420p` +
    `+faststart` for universal Discord inline playback
"""

from __future__ import annotations

import importlib
import math
import os
import queue
import subprocess
import sys
import threading
import wave
from collections.abc import Callable
from typing import TYPE_CHECKING, Any

if sys.platform.startswith("linux") and "MUJOCO_GL" not in os.environ:
    os.environ["MUJOCO_GL"] = "osmesa"

import numpy as np
from PIL import ImageFont

if TYPE_CHECKING:
    from typing import Self

    import mujoco  # type: ignore[import-not-found]

IS_OSMESA: bool = (
    sys.platform.startswith("linux")
    and os.environ.get("MUJOCO_GL", "").lower() == "osmesa"
)

USE_GPU_HD: bool = (not IS_OSMESA) and os.environ.get("VIVY_MUJOCO_HD", "1") != "0"
USE_PBR: bool = (not IS_OSMESA) and os.environ.get("VIVY_MUJOCO_PBR", "1") != "0"

VALID_H264_ENCODERS: frozenset[str] = frozenset({
    "h264_amf",
    "h264_nvenc",
    "h264_qsv",
    "h264_videotoolbox",
    "libx264",
})

_MAX_STDERR_BYTES: int = 64 * 1024

_FILAMENT_TRIED: bool = False
_FILAMENT_CTX: Any = None
_FILAMENT_MOD: Any = None
_FILAMENT_RENDERER_MOD: Any = None
_CACHED_ENCODER: str | None = None


def _require_mujoco() -> Any:
    """Lazily import `mujoco` so pure audio/video/font helpers work without MuJoCo installed."""
    import mujoco  # type: ignore[import-not-found]

    return mujoco


def load_font(size: int, bold: bool = True) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    """Load a crisp cross-platform TrueType font (Windows, macOS, Linux) at `size` px."""
    if bold:
        candidates = (
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            r"C:\Windows\Fonts\calibrib.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/SFNS.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        )
    else:
        candidates = (
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\calibri.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/SFNS.ttf",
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


def gpu_fps(osmesa_fps: int = 24, gpu_default: int = 24) -> int:
    """Return target FPS for the current backend (overridable via VIVY_MUJOCO_FPS)."""
    if IS_OSMESA:
        return osmesa_fps
    raw = os.environ.get("VIVY_MUJOCO_FPS", "").strip()
    if raw.isdigit():
        return max(15, min(60, int(raw)))
    return gpu_default


def gpu_size(
    osmesa_w: int,
    osmesa_h: int,
    gpu_w: int,
    gpu_h: int,
) -> tuple[int, int]:
    """Return `(width, height)` for the current backend."""
    if USE_GPU_HD:
        return gpu_w, gpu_h
    return osmesa_w, osmesa_h


def get_filament_context() -> tuple[Any, Any, Any] | None:
    """Lazily create and cache a single `mjrf.Context` for this Python process."""
    global _FILAMENT_TRIED, _FILAMENT_CTX, _FILAMENT_MOD, _FILAMENT_RENDERER_MOD
    if not USE_PBR:
        return None
    if _FILAMENT_TRIED:
        if _FILAMENT_CTX is not None:
            return _FILAMENT_CTX, _FILAMENT_MOD, _FILAMENT_RENDERER_MOD
        return None
    _FILAMENT_TRIED = True

    try:
        mjrf = importlib.import_module("mujoco.mjrf")
        fr = importlib.import_module("mujoco.rendering.filament.renderer")
    except Exception:
        return None

    if sys.platform == "darwin":
        configs = [
            mjrf.ContextConfig(graphics_api=mjrf.GraphicsApi.GRAPHICS_API_OPENGL),
        ]
    else:
        configs = [
            mjrf.ContextConfig(graphics_api=mjrf.GraphicsApi.GRAPHICS_API_DEFAULT),
            mjrf.ContextConfig(graphics_api=mjrf.GraphicsApi.GRAPHICS_API_OPENGL),
            mjrf.ContextConfig(
                graphics_api=mjrf.GraphicsApi.GRAPHICS_API_VULKAN,
                software_rendering=False,
            ),
        ]

    for cfg in configs:
        try:
            ctx = mjrf.Context(cfg)
            _FILAMENT_CTX = ctx
            _FILAMENT_MOD = mjrf
            _FILAMENT_RENDERER_MOD = fr
            return ctx, mjrf, fr
        except Exception:
            continue

    return None


def renderer_backend_name() -> str:
    """Return `'filament'` if Filament PBR is active, else `'opengl'`/`'osmesa'`."""
    if IS_OSMESA:
        return "osmesa"
    if get_filament_context() is not None:
        return "filament"
    return "opengl"


def _probe_encoder(codec: str) -> bool:
    """Verify `ffmpeg` can actually initialize a hardware H.264 encoder on this GPU."""
    cmd = [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=128x128:r=30:d=0.05",
        "-c:v",
        codec,
        "-pix_fmt",
        "yuv420p",
        "-f",
        "null",
        "-",
    ]
    try:
        res = subprocess.run(
            cmd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=6,
            check=False,
        )
        return res.returncode == 0
    except Exception:
        return False


def detect_h264_encoder() -> str:
    """Auto-detect and cache the fastest working H.264 encoder for `ffmpeg`."""
    global _CACHED_ENCODER
    if _CACHED_ENCODER is not None:
        return _CACHED_ENCODER

    override = os.environ.get("VIVY_MUJOCO_HWENC", "auto").strip().lower()
    if override and override != "auto":
        if override not in VALID_H264_ENCODERS:
            valid = ", ".join(sorted(VALID_H264_ENCODERS))
            raise ValueError(
                f"Unsupported VIVY_MUJOCO_HWENC={override!r}; expected 'auto' or one of: {valid}"
            )
        _CACHED_ENCODER = override
        return _CACHED_ENCODER

    if IS_OSMESA:
        _CACHED_ENCODER = "libx264"
        return _CACHED_ENCODER

    if sys.platform == "win32":
        candidates = ("h264_amf", "h264_nvenc", "h264_qsv")
    elif sys.platform == "darwin":
        candidates = ("h264_videotoolbox",)
    else:
        candidates = ("h264_nvenc",)

    for codec in candidates:
        if _probe_encoder(codec):
            _CACHED_ENCODER = codec
            return _CACHED_ENCODER

    _CACHED_ENCODER = "libx264"
    return _CACHED_ENCODER


def ffmpeg_h264_args(
    crf: int = 18,
    preset: str = "fast",
    *,
    faststart: bool = True,
) -> list[str]:
    """Return `ffmpeg` H.264 output arguments for the active GPU/CPU encoder.

    Tuned for crisp, artifact-free quality while staying well under Discord's
    10 MB upload cap, and always outputting `yuv420p` (plus `+faststart` when
    `faststart=True` for universal Discord inline playback).
    """
    codec = detect_h264_encoder()
    if codec == "h264_amf":
        # AMD AMF needs a lower QP than x264 CRF to avoid macroblocking on
        # smooth PBR gradients and wood textures.
        qp_i = max(12, crf - 6)
        qp_p = max(14, crf - 5)
        args = [
            "-c:v",
            "h264_amf",
            "-quality",
            "quality",
            "-profile:v",
            "high",
            "-rc",
            "cqp",
            "-qp_i",
            str(qp_i),
            "-qp_p",
            str(qp_p),
            "-pix_fmt",
            "yuv420p",
        ]
    elif codec == "h264_nvenc":
        cq = max(14, crf - 3)
        args = [
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p5",
            "-profile:v",
            "high",
            "-rc",
            "vbr",
            "-cq",
            str(cq),
            "-b:v",
            "0",
            "-pix_fmt",
            "yuv420p",
        ]
    elif codec == "h264_qsv":
        args = [
            "-c:v",
            "h264_qsv",
            "-global_quality",
            str(max(15, crf - 3)),
            "-pix_fmt",
            "yuv420p",
        ]
    elif codec == "h264_videotoolbox":
        q = max(65, min(90, 100 - crf + 2))
        args = [
            "-c:v",
            "h264_videotoolbox",
            "-q:v",
            str(q),
            "-pix_fmt",
            "yuv420p",
        ]
    else:
        args = [
            "-c:v",
            "libx264",
            "-preset",
            preset,
            "-crf",
            str(max(16, crf - 2)),
            "-pix_fmt",
            "yuv420p",
        ]

    if faststart:
        args.extend(["-movflags", "+faststart"])
    return args


class AsyncVideoWriter:
    """Background `ffmpeg` pipe writer so GPU rendering and encoding overlap.

    Accepts raw contiguous uint8 RGB NumPy arrays (plus an optional per-frame
    in-place callback) and writes their `memoryview` directly to `ffmpeg`'s
    stdin without `.tobytes()` copies. Drains `stderr` asynchronously up to 64 KiB
    and polls failure state so early `ffmpeg` crashes never deadlock `write()`.
    """

    def __init__(self, ffmpeg_cmd: list[str], max_queue: int = 6) -> None:
        self._proc = subprocess.Popen(
            ffmpeg_cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        self._queue: queue.Queue[
            tuple[np.ndarray | bytes | memoryview, Callable[[np.ndarray], None] | None] | None
        ] = queue.Queue(maxsize=max_queue)
        self._error: BaseException | None = None
        self._failed = threading.Event()
        self._closed = False
        self._stderr_buf = bytearray()
        self._stderr_thread = threading.Thread(target=self._drain_stderr, daemon=True)
        self._stderr_thread.start()
        self._thread = threading.Thread(target=self._worker, daemon=True)
        self._thread.start()

    def _drain_stderr(self) -> None:
        stderr = self._proc.stderr
        if stderr is None:
            return
        try:
            while True:
                chunk = stderr.read(4096)
                if not chunk:
                    break
                remaining = _MAX_STDERR_BYTES - len(self._stderr_buf)
                if remaining > 0:
                    self._stderr_buf.extend(chunk[:remaining])
        except OSError:
            pass

    def _clear_queue(self) -> None:
        while True:
            try:
                self._queue.get_nowait()
            except queue.Empty:
                break

    def _raise_failure(self) -> None:
        if self._error is not None:
            raise self._error
        self._stderr_thread.join(timeout=0.5)
        err_msg = bytes(self._stderr_buf).decode("utf-8", errors="replace").strip()
        ret = self._proc.poll()
        if ret is not None:
            raise RuntimeError(f"ffmpeg exited with status {ret}: {err_msg}")
        raise RuntimeError(f"ffmpeg writer failed: {err_msg}" if err_msg else "ffmpeg writer failed")

    def _worker(self) -> None:
        stdin = self._proc.stdin
        assert stdin is not None
        try:
            while True:
                item = self._queue.get()
                if item is None:
                    break
                frame, transform = item
                if transform is not None and isinstance(frame, np.ndarray):
                    transform(frame)
                if isinstance(frame, np.ndarray):
                    if not frame.flags["C_CONTIGUOUS"]:
                        frame = np.ascontiguousarray(frame)
                    stdin.write(memoryview(frame))
                else:
                    stdin.write(frame)
        except BaseException as exc:  # noqa: BLE001
            self._error = exc
            self._failed.set()
        finally:
            try:
                stdin.close()
            except OSError:
                pass

    def write(
        self,
        frame: np.ndarray | bytes | memoryview,
        transform: Callable[[np.ndarray], None] | None = None,
    ) -> None:
        if self._closed:
            raise RuntimeError("AsyncVideoWriter is closed")
        while True:
            if self._failed.is_set() or self._error is not None or self._proc.poll() is not None:
                self._failed.set()
                self._raise_failure()
            try:
                self._queue.put((frame, transform), timeout=0.1)
                return
            except queue.Full:
                continue

    def _close_stderr(self) -> None:
        if self._proc.stderr is not None:
            try:
                self._proc.stderr.close()
            except OSError:
                pass

    def abort(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._failed.set()
        self._clear_queue()
        try:
            self._queue.put_nowait(None)
        except queue.Full:
            pass
        try:
            self._proc.kill()
        except OSError:
            pass
        try:
            self._proc.wait(timeout=2.0)
        except Exception:
            pass
        self._thread.join(timeout=2.0)
        self._stderr_thread.join(timeout=1.0)
        self._close_stderr()

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        sent_sentinel = False
        while not sent_sentinel:
            if self._failed.is_set() or self._error is not None or self._proc.poll() is not None:
                self._failed.set()
                self._clear_queue()
                try:
                    self._queue.put_nowait(None)
                except queue.Full:
                    pass
                sent_sentinel = True
            else:
                try:
                    self._queue.put(None, timeout=0.1)
                    sent_sentinel = True
                except queue.Full:
                    continue

        self._thread.join(timeout=5.0)
        ret = self._proc.wait()
        self._stderr_thread.join(timeout=2.0)
        self._close_stderr()
        err_msg = bytes(self._stderr_buf).decode("utf-8", errors="replace").strip()
        if ret != 0:
            raise RuntimeError(f"ffmpeg exited with status {ret}: {err_msg}")
        if self._error is not None:
            raise self._error


class SceneRenderer:
    """Drop-in replacement for `mujoco.Renderer` with async double-buffered Filament PBR.

    - Single-frame API: `render_frame(data, camera, scene_option)`
    - Pipelined video API: `submit_frame(data, camera, scene_option, meta)` + `flush()`
      keeps 2 Filament render targets in flight so the GPU renders frame `N`
      while the CPU steps physics and writes frame `N-1` to `AsyncVideoWriter`.
    """

    def __init__(
        self,
        model: mujoco.MjModel,
        height: int,
        width: int,
        *,
        headlight_intensity: float = 1200.0,
        clear_color: tuple[float, float, float] = (0.06, 0.07, 0.10),
    ) -> None:
        mj = _require_mujoco()
        self._mujoco = mj
        self._model = model
        self._width = int(width)
        self._height = int(height)
        self._headlight_intensity = float(headlight_intensity)
        self._use_filament = False
        self._gl_renderer: Any = None
        self._ctx: Any = None
        self._mjrf: Any = None
        self._scene: Any = None
        self._resources: Any = None
        self._lights: Any = None
        self._renderables: Any = None
        self._slots: list[tuple[Any, Any, np.ndarray]] = []
        self._slot_idx = 0
        self._pending: tuple[Any, np.ndarray, Any] | None = None
        self._default_opt = mj.MjvOption()
        mj.mjv_defaultOption(self._default_opt)

        filament = get_filament_context()
        if filament is not None:
            ctx, mjrf, _fr_mod = filament
            try:
                ctx.set_clear_color(list(clear_color))
                scn = ctx.create_scene(mjrf.SceneParams())
                scn.configure_from_model(model)
                resources = mjrf.ModelResources(ctx, model)
                lights = mjrf.ModelLights(scn, resources)
                renderables = mjrf.ModelRenderables(scn, resources)

                slots: list[tuple[Any, Any, np.ndarray]] = []
                for _ in range(2):
                    buf = np.empty((self._height, self._width, 3), dtype=np.uint8)
                    tgt = ctx.create_render_target(
                        mjrf.RenderTargetConfig(
                            color_format=mjrf.PixelFormat.PIXEL_FORMAT_RGB8
                        )
                    )
                    tgt.resize(self._width, self._height)
                    rd = mjrf.ReadRequest(target=tgt)
                    rd.set_buffer(buf)
                    slots.append((tgt, rd, buf))

                self._use_filament = True
                self._ctx = ctx
                self._mjrf = mjrf
                self._scene = scn
                self._resources = resources
                self._lights = lights
                self._renderables = renderables
                self._slots = slots
                return
            except Exception:
                self._cleanup_filament()

        self._gl_renderer = mj.Renderer(model, height=self._height, width=self._width)

    @property
    def is_filament(self) -> bool:
        return self._use_filament

    def _build_request(
        self,
        data: mujoco.MjData,
        camera: mujoco.MjvCamera | str | int | None,
        target: Any,
    ) -> Any:
        vcam = self._to_mjv_camera(camera)
        gl_cam = self._mujoco.mjv_camera2GLCamera(self._model, data, vcam)
        mjrf = self._mjrf
        req = mjrf.RenderRequest()
        req.scene = self._scene
        req.target = target
        req.camera = mjrf.Camera(
            pos=gl_cam.pos,
            forward=gl_cam.forward,
            up=gl_cam.up,
            frustum_bottom=gl_cam.frustum_bottom,
            frustum_top=gl_cam.frustum_top,
            frustum_near=gl_cam.frustum_near,
            frustum_far=gl_cam.frustum_far,
            frustum_center=gl_cam.frustum_center,
            frustum_width=gl_cam.frustum_width,
            orthographic=gl_cam.orthographic,
            projection=gl_cam.projection,
            distortion=gl_cam.distortion,
        )
        req.viewport.left = 0
        req.viewport.bottom = 0
        req.viewport.width = self._width
        req.viewport.height = self._height
        req.draw_mode = mjrf.DrawMode.DRAW_MODE_DEFAULT
        req.post_processing = True
        req.reflections = True
        req.shadows = True
        req.skybox = True
        req.haze = True
        req.headlight = True
        req.headlight_color = (0.98, 0.99, 1.0)
        req.headlight_intensity = self._headlight_intensity
        return req

    def render_frame(
        self,
        data: mujoco.MjData,
        camera: mujoco.MjvCamera | str | int | None = None,
        scene_option: mujoco.MjvOption | None = None,
    ) -> np.ndarray:
        """Synchronously render one H×W×3 uint8 RGB frame (for single stills/previews)."""
        if not self._use_filament:
            assert self._gl_renderer is not None
            if camera is None:
                self._gl_renderer.update_scene(data, scene_option=scene_option)
            else:
                self._gl_renderer.update_scene(
                    data, camera=camera, scene_option=scene_option
                )
            return self._gl_renderer.render()

        if self._pending is not None:
            self._ctx.wait_for_frame(self._pending[0])
            self._pending = None

        opt = scene_option if scene_option is not None else self._default_opt
        self._renderables.set_options(opt)
        self._lights.update(data)
        self._renderables.update(data)
        tgt, rd, buf = self._slots[0]
        req = self._build_request(data, camera, tgt)
        frame = self._ctx.render([req], [rd])
        self._ctx.wait_for_frame(frame)
        return buf.copy()

    def submit_frame(
        self,
        data: mujoco.MjData,
        camera: mujoco.MjvCamera | str | int | None = None,
        scene_option: mujoco.MjvOption | None = None,
        meta: Any = None,
    ) -> tuple[np.ndarray, Any] | None:
        """Submit frame `N` asynchronously and return completed frame `N-1` (if any).

        On classic OpenGL / OSMesa, renders synchronously and returns `(rgb, meta)`
        immediately so callers share the exact same loop.
        """
        if not self._use_filament:
            assert self._gl_renderer is not None
            if camera is None:
                self._gl_renderer.update_scene(data, scene_option=scene_option)
            else:
                self._gl_renderer.update_scene(
                    data, camera=camera, scene_option=scene_option
                )
            return (self._gl_renderer.render().copy(), meta)

        opt = scene_option if scene_option is not None else self._default_opt
        self._renderables.set_options(opt)
        self._lights.update(data)
        self._renderables.update(data)

        tgt, rd, buf = self._slots[self._slot_idx]
        self._slot_idx ^= 1
        req = self._build_request(data, camera, tgt)
        frame_handle = self._ctx.render([req], [rd])

        ready: tuple[np.ndarray, Any] | None = None
        if self._pending is not None:
            prev_handle, prev_buf, prev_meta = self._pending
            self._ctx.wait_for_frame(prev_handle)
            ready = (prev_buf.copy(), prev_meta)

        self._pending = (frame_handle, buf, meta)
        return ready

    def flush(self) -> tuple[np.ndarray, Any] | None:
        """Wait for and return the final in-flight async frame (if any)."""
        if self._pending is None:
            return None
        prev_handle, prev_buf, prev_meta = self._pending
        self._pending = None
        self._ctx.wait_for_frame(prev_handle)
        return (prev_buf.copy(), prev_meta)

    def _to_mjv_camera(
        self,
        camera: mujoco.MjvCamera | str | int | None,
    ) -> Any:
        mj = self._mujoco
        if isinstance(camera, mj.MjvCamera):
            return camera
        vcam = mj.MjvCamera()
        mj.mjv_defaultCamera(vcam)
        if isinstance(camera, str):
            vcam.type = mj.mjtCamera.mjCAMERA_FIXED
            vcam.fixedcamid = int(self._model.camera(camera).id)
        elif isinstance(camera, int) and camera >= 0:
            vcam.type = mj.mjtCamera.mjCAMERA_FIXED
            vcam.fixedcamid = camera
        return vcam

    def _cleanup_filament(self) -> None:
        if self._pending is not None and self._ctx is not None:
            try:
                self._ctx.wait_for_frame(self._pending[0])
            except Exception:
                pass
        self._pending = None
        self._slots = []
        self._renderables = None
        self._lights = None
        self._resources = None
        self._scene = None
        self._mjrf = None
        self._ctx = None
        self._use_filament = False

    def close(self) -> None:
        if self._gl_renderer is not None:
            try:
                self._gl_renderer.close()
            except Exception:
                pass
            self._gl_renderer = None
        self._cleanup_filament()

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


def synthesize_contact_wav(
    events: list[tuple[float, str, float, float]],
    duration_s: float,
    wav_path: str,
    *,
    seed: int = 42,
    sample_rate: int = 44100,
) -> None:
    """Synthesize physics contact events into a 44.1 kHz 16-bit stereo WAV file.

    Each event is `(time_s, kind, intensity_0_to_1, pan_neg1_to_pos1)`.
    Supported kinds:
      - Dice: `felt_thud`, `wood_rim`, `dice_clack`, `coin_clink`
      - Jenga: `wood_slide`, `wood_clack`, `table_thud`, `tug_whoosh`
    """
    if isinstance(sample_rate, bool) or not isinstance(sample_rate, (int, np.integer)) or int(sample_rate) <= 0:
        raise ValueError(f"sample_rate must be a positive integer, got {sample_rate!r}")
    sr = int(sample_rate)
    if not math.isfinite(duration_s) or duration_s < 0.0:
        raise ValueError(f"duration_s must be finite and non-negative, got {duration_s!r}")

    n_samples = max(1, sr // 2, round((duration_s + 0.25) * sr))
    left = np.zeros(n_samples, dtype=np.float32)
    right = np.zeros(n_samples, dtype=np.float32)
    rng = np.random.default_rng(seed)

    for ev_t, kind, intensity, pan in events:
        if not (math.isfinite(ev_t) and math.isfinite(intensity) and math.isfinite(pan)):
            continue
        start = int(ev_t * sr)
        if start < 0 or start >= n_samples:
            continue
        amp = float(np.clip(intensity, 0.05, 1.0))
        pan_c = float(np.clip(pan, -0.85, 0.85))
        gain_l = amp * float(np.sqrt(0.5 * (1.0 - pan_c)))
        gain_r = amp * float(np.sqrt(0.5 * (1.0 + pan_c)))

        if kind == "felt_thud":
            dur = 0.045
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f0 = float(rng.uniform(135.0, 195.0))
            env = np.exp(-t * 85.0)
            noise = rng.normal(0.0, 0.25, n).astype(np.float32)
            # Soft 1-pole low-pass on noise for felt warmth
            noise = np.convolve(noise, np.array([0.25, 0.5, 0.25], dtype=np.float32), mode="same")
            sig = (0.75 * np.sin(2.0 * np.pi * f0 * t) + noise) * env * 0.55
        elif kind == "wood_rim":
            dur = 0.055
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f1 = float(rng.uniform(480.0, 620.0))
            f2 = f1 * float(rng.uniform(2.1, 2.4))
            env = np.exp(-t * 70.0)
            click = rng.normal(0.0, 0.35, n).astype(np.float32) * np.exp(-t * 280.0)
            sig = (
                0.65 * np.sin(2.0 * np.pi * f1 * t)
                + 0.35 * np.sin(2.0 * np.pi * f2 * t)
                + click
            ) * env * 0.62
        elif kind == "dice_clack":
            dur = 0.030
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f1 = float(rng.uniform(1750.0, 2550.0))
            f2 = f1 * float(rng.uniform(1.8, 2.25))
            env = np.exp(-t * 145.0)
            click = rng.normal(0.0, 0.4, n).astype(np.float32) * np.exp(-t * 420.0)
            sig = (
                0.55 * np.sin(2.0 * np.pi * f1 * t)
                + 0.30 * np.sin(2.0 * np.pi * f2 * t)
                + click
            ) * env * 0.58
        elif kind == "coin_clink":
            dur = 0.22
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f1 = float(rng.uniform(3300.0, 3850.0))
            f2 = f1 * 1.54
            f3 = f1 * 2.31
            sig = (
                0.55 * np.sin(2.0 * np.pi * f1 * t) * np.exp(-t * 16.0)
                + 0.30 * np.sin(2.0 * np.pi * f2 * t) * np.exp(-t * 24.0)
                + 0.18 * np.sin(2.0 * np.pi * f3 * t) * np.exp(-t * 36.0)
            ) * 0.50
        elif kind == "wood_slide":
            dur = 0.065
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            env = np.sin(np.pi * t / dur) ** 1.5
            raw = rng.normal(0.0, 1.0, n).astype(np.float32)
            # Warm wooden scrape band (~700-1100 Hz)
            carrier = np.sin(2.0 * np.pi * float(rng.uniform(720.0, 1080.0)) * t)
            smooth = np.convolve(raw, np.array([0.2, 0.6, 0.2], dtype=np.float32), mode="same")
            sig = (0.45 * smooth * carrier + 0.25 * smooth) * env * 0.22
        elif kind == "wood_clack":
            dur = 0.050
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f1 = float(rng.uniform(720.0, 960.0))
            f2 = f1 * float(rng.uniform(2.05, 2.35))
            f3 = f1 * 3.45
            env = np.exp(-t * 82.0)
            click = rng.normal(0.0, 0.35, n).astype(np.float32) * np.exp(-t * 320.0)
            sig = (
                0.55 * np.sin(2.0 * np.pi * f1 * t)
                + 0.30 * np.sin(2.0 * np.pi * f2 * t)
                + 0.15 * np.sin(2.0 * np.pi * f3 * t) * np.exp(-t * 140.0)
                + click
            ) * env * 0.62
        elif kind == "table_thud":
            dur = 0.075
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            f1 = float(rng.uniform(210.0, 290.0))
            f2 = f1 * 2.6
            env = np.exp(-t * 52.0)
            click = rng.normal(0.0, 0.3, n).astype(np.float32) * np.exp(-t * 240.0)
            sig = (
                0.70 * np.sin(2.0 * np.pi * f1 * t)
                + 0.30 * np.sin(2.0 * np.pi * f2 * t) * np.exp(-t * 90.0)
                + click
            ) * env * 0.68
        elif kind == "tug_whoosh":
            dur = 0.090
            n = int(dur * sr)
            if n <= 0:
                continue
            t = np.arange(n, dtype=np.float32) / sr
            env = np.sin(np.pi * t / dur) * np.exp(-t * 14.0)
            raw = rng.normal(0.0, 1.0, n).astype(np.float32)
            sweep = np.sin(2.0 * np.pi * (420.0 + 900.0 * (t / dur)) * t)
            sig = (0.35 * raw * sweep + 0.30 * sweep) * env * 0.35
        else:
            continue

        if not np.all(np.isfinite(sig)):
            continue
        end = min(n_samples, start + len(sig))
        seg = sig[: end - start]
        left[start:end] += seg * gain_l
        right[start:end] += seg * gain_r

    # Soft tanh limiter so dense clatters/collapses never clip harshly
    left = np.tanh(left * 1.15) * 0.88
    right = np.tanh(right * 1.15) * 0.88

    stereo = np.empty(n_samples * 2, dtype=np.int16)
    stereo[0::2] = np.clip(left * 32767.0, -32768, 32767).astype(np.int16)
    stereo[1::2] = np.clip(right * 32767.0, -32768, 32767).astype(np.int16)

    with wave.open(wav_path, "wb") as wf:
        wf.setnchannels(2)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(stereo.tobytes())


def mux_wav_into_mp4(raw_video_mp4: str, wav_path: str, output_mp4: str) -> None:
    """Losslessly copy H.264 video stream and mux 44.1 kHz stereo AAC audio."""
    cmd = [
        "ffmpeg",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        raw_video_mp4,
        "-i",
        wav_path,
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-shortest",
        output_mp4,
    ]
    res = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, check=False)
    if res.returncode != 0:
        err = res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg audio mux failed (exit {res.returncode}): {err}")
