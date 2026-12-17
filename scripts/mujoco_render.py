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
    "initial_velocities": [],
    "controls": [],
    "keyframe_png": null,
    "final_keyframe_png": null
  }

Writes a single JSON object to stdout:
  {"ok": true, "video_path": "...", "frames": 150, "duration": 5.0}
or on error:
  {"ok": false, "error": "..."}
"""

from __future__ import annotations

import json
import math
import os
import re
import sys
from pathlib import Path
from typing import Any

import numpy as np
from PIL import Image

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

mujoco_gpu: Any = None
mujoco: Any = None

_IS_OSMESA_DEFAULT: bool = (
    sys.platform.startswith("linux")
    and os.environ.get("MUJOCO_GL", "osmesa").lower() == "osmesa"
)

MIN_DURATION = 0.5
MAX_DURATION = 10.0
MIN_FPS = 15
MAX_FPS = 30 if _IS_OSMESA_DEFAULT else 60
MIN_DIM = 64
MAX_DIM = 720 if _IS_OSMESA_DEFAULT else 1280
MAX_STEPS = 20_000
MAX_MJCF_BYTES = 64 * 1024


def _ensure_mujoco() -> tuple[Any, Any]:
    """Lazily import `mujoco_gpu` before `mujoco` (so OSMesa/fd redirects run first)."""
    global mujoco_gpu, mujoco, MAX_FPS, MAX_DIM
    if mujoco_gpu is None:
        import mujoco_gpu as _mgpu

        mujoco_gpu = _mgpu
        MAX_FPS = 30 if mujoco_gpu.IS_OSMESA else 60
        MAX_DIM = 720 if mujoco_gpu.IS_OSMESA else 1280
    if mujoco is None:
        import mujoco as _mj  # type: ignore[import-not-found]

        mujoco = _mj
    return mujoco_gpu, mujoco

_FORBIDDEN_TAG_RE = re.compile(r"<\s*(include|plugin|extension)(?=[\s>/]|$)", re.IGNORECASE)
_FORBIDDEN_FILE_ATTR_RE = re.compile(r"(?<![a-z0-9_-])(file[a-z0-9_-]*)\s*=", re.IGNORECASE)
_FORBIDDEN_DIR_ATTR_RE = re.compile(
    r"(?<![a-z0-9_-])(meshdir|texturedir|assetdir|content_type)\s*=",
    re.IGNORECASE,
)


def validate_mjcf(xml: str) -> None:
    """Validate untrusted MJCF XML before loading it into MuJoCo.

    Mirrors `src/util/mujoco.rs::validate_mjcf` so remote/hot workers reject
    external file references and plugins even if invoked directly.
    """
    if not isinstance(xml, str) or not xml.strip():
        raise ValueError("MJCF XML is empty")
    raw_len = len(xml.encode("utf-8"))
    if raw_len > MAX_MJCF_BYTES:
        raise ValueError(f"MJCF XML is too large ({raw_len} bytes; maximum is {MAX_MJCF_BYTES} bytes)")
    lower = xml.lower()
    if "<mujoco" not in lower:
        raise ValueError("MJCF XML must contain a <mujoco> root element")
    if "<!entity" in lower or "<!doctype" in lower:
        raise ValueError("MJCF XML must not contain DOCTYPE or ENTITY declarations")
    tag_match = _FORBIDDEN_TAG_RE.search(xml)
    if tag_match:
        raise ValueError(f"MJCF XML must not use <{tag_match.group(1).lower()}> elements")
    file_attr_match = _FORBIDDEN_FILE_ATTR_RE.search(xml)
    if file_attr_match:
        raise ValueError(
            f"MJCF XML must not use the '{file_attr_match.group(1).lower()}' attribute "
            "(external file references are forbidden)"
        )
    dir_attr_match = _FORBIDDEN_DIR_ATTR_RE.search(xml)
    if dir_attr_match:
        raise ValueError(
            f"MJCF XML must not use the '{dir_attr_match.group(1).lower()}' attribute "
            "(external file references are forbidden)"
        )


def clamp_even(value: float, low: int, high: int) -> int:
    if isinstance(value, bool):
        raise ValueError("Expected integer dimension, got bool")
    try:
        iv = int(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"Invalid integer dimension: {value!r}") from exc
    clamped = max(low, min(high, iv))
    # libx264 with yuv420p requires even width and height.
    return clamped - (clamped % 2)


def make_default_camera(model: mujoco.MjModel) -> mujoco.MjvCamera:
    _, mj = _ensure_mujoco()
    cam = mj.MjvCamera()
    mj.mjv_defaultCamera(cam)
    cam.type = mj.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = model.stat.center
    extent = float(model.stat.extent)
    if not math.isfinite(extent) or extent <= 0.0:
        extent = 2.0
    cam.distance = max(extent * 1.8, 1.5)
    cam.azimuth = 135.0
    cam.elevation = -25.0
    return cam


def resolve_camera(model: mujoco.MjModel, camera_name: str | None):
    """Returns `(camera, mode)` where `mode` is `'static'` or `'orbit'`."""
    _, mj = _ensure_mujoco()
    if camera_name:
        if camera_name.lower() == "orbit":
            return make_default_camera(model), "orbit"
        if camera_name.lower().startswith("track:"):
            body_name = camera_name.split(":", 1)[1].strip()
            try:
                body = model.body(body_name)
            except KeyError as exc:
                available = [model.body(i).name for i in range(1, model.nbody) if model.body(i).name]
                hint = f" (available bodies: {', '.join(available[:12])})" if available else ""
                raise ValueError(f"Unknown body {body_name!r} for track camera{hint}") from exc
            cam = make_default_camera(model)
            cam.type = mj.mjtCamera.mjCAMERA_TRACKING
            cam.trackbodyid = body.id
            cam.distance = max(min(cam.distance, 3.5), 1.6)
            return cam, "static"
        try:
            # Named access verifies the camera exists without using mj_name2id.
            model.camera(camera_name)
        except KeyError as exc:
            available = [model.camera(i).name for i in range(model.ncam)]
            hint = f" (available: {', '.join(available)})" if available else " (model has no named cameras)"
            raise ValueError(f"Unknown camera {camera_name!r}{hint}") from exc
        return camera_name, "static"
    if model.ncam > 0:
        return 0, "static"
    return make_default_camera(model), "static"


def _coerce_finite_float(val: Any, label: str) -> float:
    if isinstance(val, bool):
        raise ValueError(f"Expected numeric {label}, got bool")
    try:
        num = float(val)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"Invalid numeric {label}: {val!r}") from exc
    if not math.isfinite(num):
        raise ValueError(f"Non-finite {label}: {val!r}")
    return num


def apply_initial_velocities(model: mujoco.MjModel, data: mujoco.MjData, specs: list) -> None:
    _, mj = _ensure_mujoco()
    for item in specs:
        if not isinstance(item, dict):
            raise ValueError("Each entry in 'initial_velocities' must be an object")
        body_name = item.get("body")
        joint_name = item.get("joint")
        if body_name:
            try:
                body = model.body(str(body_name))
            except KeyError as exc:
                raise ValueError(f"Unknown body {body_name!r} in initial_velocities") from exc
            jnt_adr = int(body.jntadr[0]) if hasattr(body.jntadr, "__len__") else int(body.jntadr)
            jnt_num = int(body.jntnum[0]) if hasattr(body.jntnum, "__len__") else int(body.jntnum)
            free_jnt = None
            for j in range(jnt_adr, jnt_adr + jnt_num):
                if model.jnt_type[j] == mj.mjtJoint.mjJNT_FREE:
                    free_jnt = j
                    break
            if free_jnt is None:
                raise ValueError(f"Body {body_name!r} has no <freejoint/> for initial_velocities")
            dof = int(model.jnt_dofadr[free_jnt])
            linear = item.get("linear")
            if linear is not None:
                if not isinstance(linear, list) or len(linear) != 3:
                    raise ValueError(f"'linear' for {body_name!r} must be [vx, vy, vz]")
                lin_vals = [_coerce_finite_float(v, f"linear velocity for {body_name!r}") for v in linear]
                data.qvel[dof : dof + 3] = lin_vals
            angular = item.get("angular")
            if angular is not None:
                if not isinstance(angular, list) or len(angular) != 3:
                    raise ValueError(f"'angular' for {body_name!r} must be [wx, wy, wz]")
                ang_vals = [_coerce_finite_float(v, f"angular velocity for {body_name!r}") for v in angular]
                data.qvel[dof + 3 : dof + 6] = ang_vals
        elif joint_name:
            try:
                jnt = model.joint(str(joint_name))
            except KeyError as exc:
                raise ValueError(f"Unknown joint {joint_name!r} in initial_velocities") from exc
            jnt_id = int(jnt.id[0]) if hasattr(jnt.id, "__len__") else int(jnt.id)
            jnt_type = (
                int(jnt.type[0])
                if hasattr(jnt, "type") and hasattr(jnt.type, "__len__")
                else int(jnt.type)
                if hasattr(jnt, "type")
                else int(model.jnt_type[jnt_id])
            )
            if jnt_type not in (mj.mjtJoint.mjJNT_HINGE, mj.mjtJoint.mjJNT_SLIDE):
                raise ValueError(
                    f"Joint {joint_name!r} is not a 1-DOF hinge/slide joint; use 'body' for freejoints"
                )
            dof = int(jnt.dofadr[0]) if hasattr(jnt.dofadr, "__len__") else int(jnt.dofadr)
            nv = int(getattr(model, "nv", len(data.qvel)))
            if dof < 0 or dof >= nv:
                raise ValueError(f"Invalid DOF index {dof} for joint {joint_name!r}")
            vel = _coerce_finite_float(item.get("velocity", 0.0), f"velocity for joint {joint_name!r}")
            data.qvel[dof] = vel
        else:
            raise ValueError("Each entry in 'initial_velocities' must specify 'body' or 'joint'")


def parse_controls(model: mujoco.MjModel, specs: list, duration: float) -> list[dict]:
    parsed: list[dict] = []
    for item in specs:
        if not isinstance(item, dict):
            raise ValueError("Each entry in 'controls' must be an object")
        act_name = item.get("actuator")
        if not isinstance(act_name, str) or not act_name.strip():
            raise ValueError("Each control entry must specify 'actuator'")
        try:
            act = model.actuator(act_name.strip())
        except KeyError as exc:
            available = [model.actuator(i).name for i in range(model.nu)]
            hint = f" (available: {', '.join(available)})" if available else " (model has no actuators)"
            raise ValueError(f"Unknown actuator {act_name!r}{hint}") from exc
        start = _coerce_finite_float(item.get("start", 0.0), f"start for actuator {act_name!r}")
        end = _coerce_finite_float(item.get("end", duration), f"end for actuator {act_name!r}")
        value = _coerce_finite_float(item.get("value", 0.0), f"value for actuator {act_name!r}")
        amp = _coerce_finite_float(item.get("amp", 0.0), f"amp for actuator {act_name!r}")
        freq = _coerce_finite_float(item.get("freq", 1.0), f"freq for actuator {act_name!r}")
        phase = _coerce_finite_float(item.get("phase", 0.0), f"phase for actuator {act_name!r}")
        parsed.append({
            "id": int(act.id),
            "start": start,
            "end": end,
            "value": value,
            "amp": amp,
            "freq": freq,
            "phase": phase,
        })
    return parsed


def apply_controls(data: mujoco.MjData, controls: list[dict]) -> None:
    if not controls:
        return
    data.ctrl[:] = 0.0
    t = float(data.time)
    for c in controls:
        if c["start"] <= t <= c["end"]:
            val = c["value"]
            if c["amp"] != 0.0:
                val += c["amp"] * math.sin(2.0 * math.pi * c["freq"] * (t - c["start"]) + c["phase"])
            data.ctrl[c["id"]] = val


def render_simulation(req: dict) -> dict:
    mgpu, mj = _ensure_mujoco()

    mjcf = req.get("mjcf")
    if not isinstance(mjcf, str) or not mjcf.strip():
        raise ValueError("Missing or empty 'mjcf' XML string")

    output_mp4 = req.get("output_mp4")
    if not isinstance(output_mp4, str) or not output_mp4.strip():
        raise ValueError("Missing or empty 'output_mp4' path")

    duration = _coerce_finite_float(req.get("duration", 5.0), "'duration'")
    duration = max(MIN_DURATION, min(MAX_DURATION, duration))

    raw_fps = req.get("fps")
    if raw_fps is None:
        fps = 24
    else:
        if isinstance(raw_fps, bool):
            raise ValueError("Invalid 'fps': bool is not allowed")
        fps = int(raw_fps)
    fps = max(MIN_FPS, min(MAX_FPS, fps))

    default_w, default_h = mgpu.gpu_size(640, 480, 960, 720)
    raw_w = req.get("width")
    raw_h = req.get("height")
    if isinstance(raw_w, bool) or isinstance(raw_h, bool):
        raise ValueError("Invalid 'width' or 'height': bool is not allowed")
    width = clamp_even(default_w if raw_w is None else raw_w, MIN_DIM, MAX_DIM)
    height = clamp_even(default_h if raw_h is None else raw_h, MIN_DIM, MAX_DIM)

    camera_name = req.get("camera")
    if camera_name is not None:
        camera_name = str(camera_name).strip() or None

    keyframe_png = req.get("keyframe_png")
    if keyframe_png is not None:
        keyframe_png = str(keyframe_png).strip() or None

    final_keyframe_png = req.get("final_keyframe_png")
    if final_keyframe_png is not None:
        final_keyframe_png = str(final_keyframe_png).strip() or None

    init_vels = req.get("initial_velocities") or []
    if not isinstance(init_vels, list):
        raise ValueError("'initial_velocities' must be a list")

    control_specs = req.get("controls") or []
    if not isinstance(control_specs, list):
        raise ValueError("'controls' must be a list")

    validate_mjcf(mjcf)
    model = mj.MjModel.from_xml_string(mjcf)
    data = mj.MjData(model)

    apply_initial_velocities(model, data, init_vels)
    controls = parse_controls(model, control_specs, duration)

    timestep = float(model.opt.timestep)
    if not math.isfinite(timestep) or timestep <= 0.0:
        raise ValueError(f"Invalid model timestep: {timestep}")

    estimated_steps = math.ceil(duration / timestep)
    if estimated_steps > MAX_STEPS:
        raise ValueError(
            f"Simulation requires {estimated_steps} physics steps (cap is {MAX_STEPS}); "
            f"increase <option timestep=\"...\"/> or shorten duration."
        )

    # Unconditionally cap offscreen framebuffer and quality settings so untrusted MJCFs
    # cannot allocate huge GPU/OSMesa render targets or MSAA buffers.
    model.vis.global_.offwidth = width
    model.vis.global_.offheight = height
    if mgpu.IS_OSMESA:
        model.vis.quality.offsamples = 0
        model.vis.quality.shadowsize = min(int(model.vis.quality.shadowsize), 1024)
    else:
        model.vis.quality.offsamples = min(int(model.vis.quality.offsamples), 4)
        model.vis.quality.shadowsize = min(int(model.vis.quality.shadowsize), 2048)

    # Clamp in case the backend still enforces smaller limits.
    width = clamp_even(min(width, int(model.vis.global_.offwidth)), MIN_DIM, MAX_DIM)
    height = clamp_even(min(height, int(model.vis.global_.offheight)), MIN_DIM, MAX_DIM)

    camera, camera_mode = resolve_camera(model, camera_name)
    base_azimuth = float(camera.azimuth) if camera_mode == "orbit" else 0.0
    apply_controls(data, controls)
    mj.mj_forward(model, data)

    total_frames = max(1, round(duration * fps))
    keyframe_idx = min(total_frames - 1, max(0, int(total_frames * 0.4)))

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
        *mgpu.ffmpeg_h264_args(crf=18),
        output_mp4,
    ]

    writer = mgpu.AsyncVideoWriter(ffmpeg_cmd)

    def _handle_frame(rgb: object, idx: int) -> None:
        if keyframe_png and idx == keyframe_idx:
            Image.fromarray(rgb).save(keyframe_png)
        if final_keyframe_png and idx == total_frames - 1:
            Image.fromarray(rgb).save(final_keyframe_png)
        writer.write(rgb)

    steps_taken = 0
    try:
        with mgpu.SceneRenderer(model, height=height, width=width) as renderer:
            for frame_idx in range(total_frames):
                target_time = frame_idx / fps
                while data.time < target_time - 1e-9 and steps_taken < MAX_STEPS:
                    apply_controls(data, controls)
                    mj.mj_step(model, data)
                    steps_taken += 1
                    if not (np.all(np.isfinite(data.qpos)) and np.all(np.isfinite(data.qvel))):
                        raise ValueError("Simulation diverged (non-finite state)")

                if camera_mode == "orbit":
                    progress = frame_idx / max(1, total_frames - 1)
                    camera.azimuth = base_azimuth + 360.0 * progress

                ready = renderer.submit_frame(data, camera=camera, meta=frame_idx)
                if ready is not None:
                    _handle_frame(ready[0], ready[1])

            tail = renderer.flush()
            if tail is not None:
                _handle_frame(tail[0], tail[1])
    except BaseException:
        writer.abort()
        raise

    writer.close()

    return {
        "ok": True,
        "video_path": output_mp4,
        "frames": total_frames,
        "duration": round(total_frames / fps, 3),
        "width": width,
        "height": height,
    }


def run_request(req: dict) -> dict:
    return render_simulation(req)


def main() -> int:
    # Save original stdout fd for clean single-line JSON output and redirect
    # fd 1 -> fd 2 BEFORE importing mujoco_gpu / mujoco so C/C++ stdout logs
    # never corrupt the JSON protocol stream.
    proto_fd = os.dup(1)
    os.dup2(2, 1)
    proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
    try:
        _ensure_mujoco()
        raw = sys.stdin.buffer.read().decode("utf-8")
        if not raw.strip():
            raise ValueError("Empty stdin; expected JSON payload")
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise ValueError("Expected a JSON object on stdin")
        result = render_simulation(req)
        proto_out.write(json.dumps(result, allow_nan=False) + "\n")
        proto_out.flush()
        return 0
    except Exception as exc:  # noqa: BLE001
        err_msg = str(exc) or type(exc).__name__
        proto_out.write(json.dumps({"ok": False, "error": err_msg}, allow_nan=False) + "\n")
        proto_out.flush()
        return 1
    finally:
        try:
            os.dup2(proto_fd, 1)
        except OSError:
            pass
        try:
            proto_out.close()
        except OSError:
            pass


if __name__ == "__main__":
    sys.exit(main())
