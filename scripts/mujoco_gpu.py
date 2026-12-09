#!/usr/bin/env python3
"""Shared GPU rendering (Filament PBR `mjrf`) & hardware H.264 helper for Vivy's MuJoCo scripts.

On headless Linux servers (`MUJOCO_GL=osmesa`), this module keeps the fast,
lightweight CPU settings (classic OpenGL renderer, 24 fps, `libx264`).
On desktop GPUs (such as Windows with an AMD RX 7900 XTX or macOS Metal), it
automatically enables:
  - MuJoCo Filament PBR (`mujoco.mjrf`) with a persistent context reused across
    renders in the hot worker pool (falls back cleanly to `mujoco.Renderer`)
  - Hardware H.264 encoding (`h264_amf` / `h264_nvenc` / `h264_qsv` /
    `h264_videotoolbox`, falling back to `libx264`), always `yuv420p` +
    `+faststart` for 100% universal Discord inline playback
  - Higher resolution & 60 fps presets tuned for desktop GPU headroom
"""

from __future__ import annotations

import importlib
import os
import subprocess
import sys
from typing import Any

if sys.platform.startswith("linux") and "MUJOCO_GL" not in os.environ:
    os.environ["MUJOCO_GL"] = "osmesa"

import mujoco  # noqa: E402
import numpy as np  # noqa: E402

IS_OSMESA: bool = (
    sys.platform.startswith("linux")
    and os.environ.get("MUJOCO_GL", "").lower() == "osmesa"
)

USE_GPU_HD: bool = (not IS_OSMESA) and os.environ.get("VIVY_MUJOCO_HD", "1") != "0"
USE_PBR: bool = (not IS_OSMESA) and os.environ.get("VIVY_MUJOCO_PBR", "1") != "0"

_FILAMENT_TRIED: bool = False
_FILAMENT_CTX: Any = None
_FILAMENT_MOD: Any = None
_FILAMENT_RENDERER_MOD: Any = None
_CACHED_ENCODER: str | None = None


def gpu_fps(osmesa_fps: int = 24, gpu_default: int = 60) -> int:
    """Return target FPS for the current backend (overridable via VIVY_MUJOCO_FPS)."""
    if IS_OSMESA:
        return osmesa_fps
    raw = os.environ.get("VIVY_MUJOCO_FPS", "").strip()
    if raw.isdigit():
        return max(15, min(60, int(raw)))
    return gpu_default if USE_GPU_HD else 30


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


def ffmpeg_h264_args(crf: int = 23, preset: str = "fast") -> list[str]:
    """Return `ffmpeg` H.264 output arguments for the active GPU/CPU encoder.

    Always outputs `yuv420p` + `+faststart` for universal Discord inline playback
    across Windows, macOS, Linux, Android, and iOS.
    """
    codec = detect_h264_encoder()
    if codec == "h264_amf":
        return [
            "-c:v",
            "h264_amf",
            "-quality",
            "balanced",
            "-rc",
            "cqp",
            "-qp_i",
            str(crf),
            "-qp_p",
            str(crf + 2),
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ]
    if codec == "h264_nvenc":
        return [
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            str(crf),
            "-b:v",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ]
    if codec == "h264_qsv":
        return [
            "-c:v",
            "h264_qsv",
            "-global_quality",
            str(crf),
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ]
    if codec == "h264_videotoolbox":
        # VideoToolbox uses a 1..100 quality scale (higher = better).
        q = max(45, min(85, 100 - crf * 2 + 12))
        return [
            "-c:v",
            "h264_videotoolbox",
            "-q:v",
            str(q),
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ]
    return [
        "-c:v",
        "libx264",
        "-preset",
        preset,
        "-crf",
        str(crf),
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ]


class SceneRenderer:
    """Drop-in replacement for `mujoco.Renderer` that uses Filament PBR on GPU.

    Falls back automatically to classic `mujoco.Renderer` on OSMesa or if
    Filament initialization fails for any reason.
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
        self._model = model
        self._width = int(width)
        self._height = int(height)
        self._use_filament = False
        self._gl_renderer: mujoco.Renderer | None = None
        self._fr: Any = None
        self._resources: Any = None
        self._lights: Any = None
        self._renderables: Any = None
        self._view: Any = None
        self._buf: np.ndarray | None = None
        self._default_opt = mujoco.MjvOption()
        mujoco.mjv_defaultOption(self._default_opt)

        filament = get_filament_context()
        if filament is not None:
            ctx, mjrf, fr_mod = filament
            try:
                ctx.set_clear_color(list(clear_color))
                r = fr_mod.Renderer(ctx)
                scn = r.scene("main")
                scn.configure_from_model(model)
                resources = mjrf.ModelResources(ctx, model)
                lights = mjrf.ModelLights(scn, resources)
                renderables = mjrf.ModelRenderables(scn, resources)
                buf = np.empty((self._height, self._width, 3), dtype=np.uint8)
                r.target("out", buf)
                view = fr_mod.View(
                    scene="main",
                    target="out",
                    post_processing=True,
                    reflections=True,
                    shadows=True,
                    skybox=True,
                    haze=True,
                    headlight=True,
                    headlight_color=(0.98, 0.99, 1.0),
                    headlight_intensity=float(headlight_intensity),
                )
                self._use_filament = True
                self._fr = r
                self._resources = resources
                self._lights = lights
                self._renderables = renderables
                self._view = view
                self._buf = buf
                return
            except Exception:
                # Fall through cleanly to classic OpenGL renderer.
                self._cleanup_filament()

        self._gl_renderer = mujoco.Renderer(model, height=self._height, width=self._width)

    @property
    def is_filament(self) -> bool:
        return self._use_filament

    def render_frame(
        self,
        data: mujoco.MjData,
        camera: mujoco.MjvCamera | str | int | None = None,
        scene_option: mujoco.MjvOption | None = None,
    ) -> np.ndarray:
        """Render one H×W×3 uint8 RGB frame from the given camera."""
        if not self._use_filament:
            assert self._gl_renderer is not None
            if camera is None:
                self._gl_renderer.update_scene(data, scene_option=scene_option)
            else:
                self._gl_renderer.update_scene(
                    data, camera=camera, scene_option=scene_option
                )
            return self._gl_renderer.render()

        opt = scene_option if scene_option is not None else self._default_opt
        vcam = self._to_mjv_camera(camera)
        self._renderables.set_options(opt)
        self._lights.update(data)
        self._renderables.update(data)
        self._view.camera = mujoco.mjv_camera2GLCamera(self._model, data, vcam)
        self._fr.render([self._view])
        assert self._buf is not None
        return self._buf.copy()

    def _to_mjv_camera(
        self,
        camera: mujoco.MjvCamera | str | int | None,
    ) -> mujoco.MjvCamera:
        if isinstance(camera, mujoco.MjvCamera):
            return camera
        vcam = mujoco.MjvCamera()
        mujoco.mjv_defaultCamera(vcam)
        if isinstance(camera, str):
            vcam.type = mujoco.mjtCamera.mjCAMERA_FIXED
            vcam.fixedcamid = int(self._model.camera(camera).id)
        elif isinstance(camera, int) and camera >= 0:
            vcam.type = mujoco.mjtCamera.mjCAMERA_FIXED
            vcam.fixedcamid = camera
        return vcam

    def _cleanup_filament(self) -> None:
        self._view = None
        self._renderables = None
        self._lights = None
        self._resources = None
        self._fr = None
        self._buf = None
        self._use_filament = False

    def close(self) -> None:
        if self._gl_renderer is not None:
            try:
                self._gl_renderer.close()
            except Exception:
                pass
            self._gl_renderer = None
        self._cleanup_filament()

    def __enter__(self) -> SceneRenderer:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()
