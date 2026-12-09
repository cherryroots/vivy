#!/usr/bin/env python3
"""Headless MuJoCo MJCF simulator and MP4 renderer for Vivy.

Reads a single JSON object from stdin:
  {
    "mjcf": "<xml>",
    "output_mp4": "/path/to/out.mp4",
    "duration": 5.0,
    "fps": 30,
    "width": 640,
    "height": 480,
    "camera": null,
    "keyframe_png": null
  }

Writes a single JSON object to stdout:
  {"ok": true, "video_path": "...", "frames": 150, "duration": 5.0}
or on error:
  {"ok": false, "error": "..."}
"""

import json
import math
import os
import subprocess
import sys

# Configure headless OpenGL on Linux BEFORE importing mujoco.
# On macOS, leave MUJOCO_GL unset so the native CGL backend is used.
if sys.platform.startswith("linux"):
    os.environ.setdefault("MUJOCO_GL", "osmesa")

import mujoco  # noqa: E402
from PIL import Image  # noqa: E402

MIN_DURATION = 0.5
MAX_DURATION = 10.0
MIN_FPS = 15
MAX_FPS = 30
MIN_DIM = 64
MAX_DIM = 720
MAX_STEPS = 20_000


def clamp_even(value: int, low: int, high: int) -> int:
    clamped = max(low, min(high, int(value)))
    # libx264 with yuv420p requires even width and height.
    return clamped - (clamped % 2)


def make_default_camera(model: mujoco.MjModel) -> mujoco.MjvCamera:
    cam = mujoco.MjvCamera()
    mujoco.mjv_defaultCamera(cam)
    cam.type = mujoco.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = model.stat.center
    extent = float(model.stat.extent)
    if not math.isfinite(extent) or extent <= 0.0:
        extent = 2.0
    cam.distance = max(extent * 1.8, 1.5)
    cam.azimuth = 135.0
    cam.elevation = -25.0
    return cam


def resolve_camera(model: mujoco.MjModel, camera_name: str | None):
    if camera_name:
        try:
            # Named access verifies the camera exists without using mj_name2id.
            model.camera(camera_name)
        except KeyError as exc:
            available = [model.camera(i).name for i in range(model.ncam)]
            hint = f" (available: {', '.join(available)})" if available else " (model has no named cameras)"
            raise ValueError(f"Unknown camera {camera_name!r}{hint}") from exc
        return camera_name
    if model.ncam > 0:
        return 0
    return make_default_camera(model)


def render_simulation(req: dict) -> dict:
    mjcf = req.get("mjcf")
    if not isinstance(mjcf, str) or not mjcf.strip():
        raise ValueError("Missing or empty 'mjcf' XML string")

    output_mp4 = req.get("output_mp4")
    if not isinstance(output_mp4, str) or not output_mp4.strip():
        raise ValueError("Missing or empty 'output_mp4' path")

    duration = float(req.get("duration", 5.0))
    if not math.isfinite(duration):
        raise ValueError("Invalid non-finite 'duration'")
    duration = max(MIN_DURATION, min(MAX_DURATION, duration))

    fps = int(req.get("fps", 30))
    fps = max(MIN_FPS, min(MAX_FPS, fps))

    width = clamp_even(req.get("width", 640), MIN_DIM, MAX_DIM)
    height = clamp_even(req.get("height", 480), MIN_DIM, MAX_DIM)

    camera_name = req.get("camera")
    if camera_name is not None:
        camera_name = str(camera_name).strip() or None

    keyframe_png = req.get("keyframe_png")
    if keyframe_png is not None:
        keyframe_png = str(keyframe_png).strip() or None

    model = mujoco.MjModel.from_xml_string(mjcf)
    data = mujoco.MjData(model)

    timestep = float(model.opt.timestep)
    if not math.isfinite(timestep) or timestep <= 0.0:
        raise ValueError(f"Invalid model timestep: {timestep}")

    estimated_steps = math.ceil(duration / timestep)
    if estimated_steps > MAX_STEPS:
        raise ValueError(
            f"Simulation requires {estimated_steps} physics steps (cap is {MAX_STEPS}); "
            f"increase <option timestep=\"...\"/> or shorten duration."
        )

    # Ensure the offscreen framebuffer is large enough for the requested dimensions.
    if model.vis.global_.offwidth < width:
        model.vis.global_.offwidth = width
    if model.vis.global_.offheight < height:
        model.vis.global_.offheight = height

    # Clamp in case the backend still enforces smaller limits.
    width = clamp_even(min(width, int(model.vis.global_.offwidth)), MIN_DIM, MAX_DIM)
    height = clamp_even(min(height, int(model.vis.global_.offheight)), MIN_DIM, MAX_DIM)

    camera = resolve_camera(model, camera_name)
    mujoco.mj_forward(model, data)

    total_frames = max(1, int(round(duration * fps)))
    keyframe_idx = min(total_frames - 1, max(0, total_frames // 3))

    ffmpeg_cmd = [
        "ffmpeg",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        f"{width}x{height}",
        "-r",
        str(fps),
        "-i",
        "-",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        output_mp4,
    ]

    proc = subprocess.Popen(
        ffmpeg_cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )

    steps_taken = 0
    try:
        with mujoco.Renderer(model, height=height, width=width) as renderer:
            for frame_idx in range(total_frames):
                target_time = frame_idx / fps
                while data.time < target_time - 1e-9 and steps_taken < MAX_STEPS:
                    mujoco.mj_step(model, data)
                    steps_taken += 1
                    if not math.isfinite(float(data.time)):
                        raise ValueError("Simulation diverged (non-finite time)")

                renderer.update_scene(data, camera=camera)
                rgb = renderer.render()

                if keyframe_png and frame_idx == keyframe_idx:
                    Image.fromarray(rgb.copy()).save(keyframe_png)

                assert proc.stdin is not None
                proc.stdin.write(rgb.tobytes())
    except BaseException:
        if proc.stdin is not None:
            try:
                proc.stdin.close()
            except OSError:
                pass
        proc.kill()
        proc.wait()
        raise

    assert proc.stdin is not None
    proc.stdin.close()
    stderr_bytes = proc.stderr.read() if proc.stderr is not None else b""
    returncode = proc.wait()
    if returncode != 0:
        err_msg = stderr_bytes.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg exited with status {returncode}: {err_msg}")

    return {
        "ok": True,
        "video_path": output_mp4,
        "frames": total_frames,
        "duration": round(total_frames / fps, 3),
    }


def main() -> int:
    try:
        raw = sys.stdin.read()
        if not raw.strip():
            raise ValueError("Empty stdin; expected JSON payload")
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise ValueError("Expected a JSON object on stdin")
        result = render_simulation(req)
        sys.stdout.write(json.dumps(result) + "\n")
        return 0
    except Exception as exc:  # noqa: BLE001
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
