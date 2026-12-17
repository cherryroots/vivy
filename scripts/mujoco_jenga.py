#!/usr/bin/env python3
"""Headless MuJoCo 3D Physics Jenga simulator and renderer for Vivy.

Reads a single JSON object from stdin:
  Preview mode:
    {
      "mode": "preview",
      "blocks": [...] | null,
      "angle_deg": 45.0,
      "selected_row": 5,
      "preview_png": "/path/to/preview.png"
    }
  Pull mode:
    {
      "mode": "pull",
      "blocks": [...],
      "target": {"row": 5, "slot": 1},
      "angle_deg": 45.0,
      "selected_row": 5,
      "output_mp4": "/path/to/move.mp4",
      "preview_png": "/path/to/after.png",
      "keyframe_png": "/path/to/mid.png"   # optional
    }

Writes a single JSON object to stdout:
  Preview: {"ok": true, "blocks": [...], "preview_png": "..."}
  Pull:    {"ok": true, "collapsed": bool, "fell_count": int, "blocks": [...],
            "video_path": "...", "preview_png": "..."}
  Error:   {"ok": false, "error": "..."}
"""

from __future__ import annotations

import json
import math
import os
import sys
import tempfile
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import mujoco  # type: ignore[import-not-found]

import numpy as np
from PIL import Image, ImageDraw, ImageFont

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

mujoco_gpu: Any = None
mujoco: Any = None

# ---------------------------------------------------------------------------
# Jenga tower physical constants (SI units, scaled for crisp contact physics)
# ---------------------------------------------------------------------------
NUM_ROWS = 12
SLOTS_PER_ROW = 3

# Classic Jenga ratio is 5 : 1.667 : 1 (3 widths == 1 length).
BLOCK_L = 0.30
BLOCK_W = 0.10
BLOCK_H = 0.06
BLOCK_GAP = 0.0025  # tiny lateral clearance so blocks don't bind against siblings
BLOCK_DENSITY = 650.0  # hardwood maple/birch (kg/m^3)

SLOT_CODES = ("l", "c", "r")

# Rendering parameters (updated lazily when mujoco_gpu is loaded)
IS_OSMESA: bool = (
    sys.platform.startswith("linux")
    and os.environ.get("MUJOCO_GL", "osmesa").lower() == "osmesa"
)
WIDTH, HEIGHT = (640, 480) if IS_OSMESA else (960, 720)
FPS = 24
TIMESTEP = 0.0025  # 400 Hz physics (fast & rock-solid for 12-layer stacking)


def _ensure_mujoco() -> tuple[Any, Any]:
    """Lazily import `mujoco_gpu` before `mujoco` (so OSMesa/fd redirects run first)."""
    global mujoco_gpu, mujoco, WIDTH, HEIGHT, IS_OSMESA, FPS
    if mujoco_gpu is None:
        import mujoco_gpu as _mgpu

        mujoco_gpu = _mgpu
        WIDTH, HEIGHT = mujoco_gpu.gpu_size(640, 480, 960, 720)
        IS_OSMESA = mujoco_gpu.IS_OSMESA
        FPS = mujoco_gpu.gpu_fps(24, 24)
    if mujoco is None:
        import mujoco as _mj  # type: ignore[import-not-found]

        mujoco = _mj
    return mujoco_gpu, mujoco

# Subtle per-block milling tolerances (±0.01 mm, within contact compliance so full rows
# share weight naturally) & static wood friction for the standing tower. The actively
# pulled block uses lower kinetic sliding friction (via geom priority=1) so it glides
# out smoothly instead of dragging the upper stack sideways like glue.
_TOLERANCE_PATTERN_DH = (-0.00001, 0.0, 0.00001)
_TOLERANCE_PATTERN_MU = (0.26, 0.30, 0.34)
_PULL_KINETIC_FRICTION_SCALE = 0.28  # pulled block slides at ~0.07-0.10 vs ~0.30 static tower


def _block_tolerance(row: int, slot: int) -> tuple[float, float]:
    """Return deterministic `(dh_meters, friction_mu)` for a block's `(row, slot)`."""
    perm = ((0, 1, 2), (2, 0, 1), (1, 2, 0), (1, 0, 2), (2, 1, 0), (0, 2, 1))
    p = perm[(row * 5 + 1) % len(perm)]
    idx = p[slot % 3]
    return _TOLERANCE_PATTERN_DH[idx], _TOLERANCE_PATTERN_MU[idx]


_WOOD_TEX_CACHE: list[np.ndarray] | None = None


def generate_wood_textures(size: int = 256) -> list[np.ndarray]:
    """Generate 3 procedural warm hardwood (birch/maple/oak) wood-grain textures with 6px beveled seam borders."""
    global _WOOD_TEX_CACHE
    if _WOOD_TEX_CACHE is not None:
        return _WOOD_TEX_CACHE

    # (name_seed, base_rgb, grain_dark_delta, grain_light_delta, freq_scale)
    species = [
        (101, (226.0, 190.0, 140.0), (24.0, 22.0, 18.0), (12.0, 10.0, 8.0), 1.00),  # light birch
        (202, (208.0, 158.0, 102.0), (30.0, 25.0, 18.0), (14.0, 11.0, 7.0), 1.18),  # warm maple
        (303, (180.0, 130.0, 82.0), (34.0, 26.0, 18.0), (14.0, 10.0, 6.0), 1.35),   # toasted oak
    ]

    yy, xx = np.mgrid[0:size, 0:size].astype(np.float32)
    u = xx / float(size)
    v = yy / float(size)

    # Smooth 6px darkened border mask around every face for crisp beveled seam lines
    border_px = 6.0
    dist_edge = np.minimum(
        np.minimum(xx, (size - 1.0) - xx),
        np.minimum(yy, (size - 1.0) - yy),
    )
    bevel = np.clip(dist_edge / border_px, 0.0, 1.0)
    # Smoothstep from 0.56 at outer seam edge to 1.0 at 6px inward
    bevel_shade = 0.56 + 0.44 * (bevel * bevel * (3.0 - 2.0 * bevel))
    # Subtle 1px warm chamfer highlight just inside the 6px bevel
    inner_lip = np.exp(-((dist_edge - (border_px + 1.0)) / 1.2) ** 2) * 0.04

    textures: list[np.ndarray] = []
    for seed, base_rgb, dark_delta, light_delta, fscale in species:
        rng = np.random.default_rng(seed)

        # Gentle longitudinal wave across the wood fibers (grain runs along X/u)
        phase1 = float(rng.uniform(0.0, 2.0 * math.pi))
        phase2 = float(rng.uniform(0.0, 2.0 * math.pi))
        wavy_v = (
            v * size
            + 5.5 * np.sin(2.0 * math.pi * u + phase1)
            + 2.2 * np.sin(4.0 * math.pi * u + phase2)
        )

        # Broad growth rings + medium grain streaks
        rings = np.sin(wavy_v * (0.21 * fscale) + 1.4 * np.sin(wavy_v * 0.045 + phase1))
        streaks = np.sin(wavy_v * (0.58 * fscale) + 0.7 * np.cos(2.0 * math.pi * u * 2.0 + phase2))

        # Fine longitudinal wood pores/fibers via horizontally smoothed noise
        raw_noise = rng.normal(0.0, 1.0, size=(size, size + 16)).astype(np.float32)
        cs = np.cumsum(raw_noise, axis=1)
        fibers = (cs[:, 16:] - cs[:, :-16]) / 16.0
        fibers = np.clip(fibers * 1.4, -1.0, 1.0)

        # Subtle organic tonal variation across the plank
        plank_var = (
            0.5 * np.sin(math.pi * u + phase1 * 0.3)
            + 0.5 * np.cos(math.pi * v + phase2 * 0.4)
        ) * 0.045

        grain = 0.48 * rings + 0.27 * streaks + 0.25 * fibers
        dark_mask = np.clip(-grain, 0.0, 1.0)
        light_mask = np.clip(grain, 0.0, 1.0)

        channels = []
        for c in range(3):
            val = (
                base_rgb[c] * (1.0 + plank_var + inner_lip)
                - dark_delta[c] * dark_mask
                + light_delta[c] * light_mask
            ) * bevel_shade
            channels.append(np.clip(val, 0.0, 255.0).astype(np.uint8))

        arr = np.ascontiguousarray(np.stack(channels, axis=-1))
        # Round-trip through PIL to ensure clean RGB uint8 layout
        pil_img = Image.fromarray(arr, mode="RGB")
        textures.append(np.ascontiguousarray(np.asarray(pil_img, dtype=np.uint8)))

    _WOOD_TEX_CACHE = textures
    return _WOOD_TEX_CACHE


def block_id(row: int, slot: int) -> str:
    return f"r{row}_{SLOT_CODES[slot]}"


def initial_blocks() -> list[dict]:
    """Build a fresh 12-layer (36-block) tower resting on z = 0."""
    blocks: list[dict] = []
    pitch = BLOCK_W + BLOCK_GAP
    q_x = [1.0, 0.0, 0.0, 0.0]
    s45 = math.sqrt(0.5)
    q_y = [s45, 0.0, 0.0, s45]  # +90 deg around Z

    row_step = BLOCK_H + max(_TOLERANCE_PATTERN_DH)
    for row in range(1, NUM_ROWS + 1):
        z = (row - 0.5) * row_step
        odd = (row % 2) == 1
        for slot in range(SLOTS_PER_ROW):
            offset = (slot - 1) * pitch
            if odd:
                pos = [0.0, offset, z]
                quat = list(q_x)
            else:
                pos = [offset, 0.0, z]
                quat = list(q_y)
            blocks.append({
                "id": block_id(row, slot),
                "row": row,
                "slot": slot,
                "pos": [round(v, 6) for v in pos],
                "quat": [round(v, 6) for v in quat],
            })
    return blocks


def normalize_blocks(raw_blocks: list | None) -> list[dict]:
    if not raw_blocks:
        return initial_blocks()
    if not isinstance(raw_blocks, list):
        raise ValueError("'blocks' must be a list")
    out: list[dict] = []
    seen_ids: set[str] = set()
    for item in raw_blocks:
        if not isinstance(item, dict):
            raise ValueError("Each block entry must be an object")
        raw_row = item.get("row")
        raw_slot = item.get("slot")
        if isinstance(raw_row, bool) or isinstance(raw_slot, bool):
            raise ValueError("Block row/slot must be integers")
        try:
            row = int(raw_row)  # type: ignore[arg-type]
            slot = int(raw_slot)  # type: ignore[arg-type]
        except (TypeError, ValueError) as exc:
            raise ValueError(f"Invalid block row/slot: row={raw_row!r}, slot={raw_slot!r}") from exc
        if not (1 <= row <= NUM_ROWS) or not (0 <= slot < SLOTS_PER_ROW):
            raise ValueError(f"Invalid block row/slot: row={row}, slot={slot}")
        raw_pos = item.get("pos")
        raw_quat = item.get("quat")
        if not isinstance(raw_pos, list) or not isinstance(raw_quat, list):
            raise ValueError(f"Invalid pose for block {item.get('id')}")
        try:
            pos = [float(v) for v in raw_pos]
            quat = [float(v) for v in raw_quat]
        except (TypeError, ValueError) as exc:
            raise ValueError(f"Invalid pose for block {item.get('id')}") from exc
        if len(pos) != 3 or len(quat) != 4:
            raise ValueError(f"Invalid pose for block {item.get('id')}")
        if not (all(math.isfinite(v) for v in pos) and all(math.isfinite(v) for v in quat)):
            raise ValueError(f"Non-finite pose for block {item.get('id')}")
        q_norm = math.sqrt(sum(v * v for v in quat))
        if q_norm < 1e-8:
            quat = [1.0, 0.0, 0.0, 0.0]
        else:
            quat = [v / q_norm for v in quat]
        bid = str(item.get("id") or block_id(row, slot))
        if bid in seen_ids:
            raise ValueError(f"Duplicate block id: {bid!r}")
        seen_ids.add(bid)
        out.append({
            "id": bid,
            "row": row,
            "slot": slot,
            "pos": pos,
            "quat": quat,
        })
    return out


def _rot_vec_quat(vec: np.ndarray | tuple[float, float, float], quat: np.ndarray | list[float]) -> np.ndarray:
    """Rotate 3D `vec` by quaternion `[w, x, y, z]` using pure NumPy/math (no `mujoco`)."""
    vx, vy, vz = float(vec[0]), float(vec[1]), float(vec[2])
    w, qx, qy, qz = float(quat[0]), float(quat[1]), float(quat[2]), float(quat[3])
    # t = 2 * cross(q_xyz, v)
    tx = 2.0 * (qy * vz - qz * vy)
    ty = 2.0 * (qz * vx - qx * vz)
    tz = 2.0 * (qx * vy - qy * vx)
    # v' = v + w * t + cross(q_xyz, t)
    cx = qy * tz - qz * ty
    cy = qz * tx - qx * tz
    cz = qx * ty - qy * tx
    return np.array([vx + w * tx + cx, vy + w * ty + cy, vz + w * tz + cz], dtype=np.float64)


def build_spec(
    blocks: list[dict],
    selected_row: int | None = None,
    pull_block_id: str | None = None,
) -> mujoco.MjSpec:
    """Build the MuJoCo MjSpec for the tabletop, studio lighting, and all tower blocks."""
    _, mj = _ensure_mujoco()
    spec = mj.MjSpec()
    spec.modelname = "jenga_tower"

    # Physics tuning (400 Hz implicitfast, elliptic cones, overdamped contacts for zero jiggle)
    spec.option.timestep = TIMESTEP
    spec.option.gravity = [0.0, 0.0, -9.81]
    spec.option.integrator = mj.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mj.mjtCone.mjCONE_ELLIPTIC
    spec.option.solmix = mj.mjtSolMix.mjSOLMIX_SERIES
    spec.option.impratio = 10.0
    spec.option.fricmix = mj.mjtFricMix.mjFRICMIX_GEOMETRIC
    spec.option.iterations = 60
    spec.option.noslip_iterations = 4

    # Slightly overdamped contacts (dampratio=1.35) eliminate stack micro-jiggle
    spec.default.geom.solref = [0.010, 1.35]
    spec.default.geom.solimp = [0.92, 0.98, 0.001, 0.5, 2.0]

    # Single visual configuration block (4x MSAA + 2048 shadows + studio horizon fog)
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.global_.fovy = 38.0
    spec.visual.quality.offsamples = 0 if IS_OSMESA else 4
    spec.visual.quality.shadowsize = 1024 if IS_OSMESA else 2048
    spec.visual.map.fogstart = 3.5
    spec.visual.map.fogend = 9.0
    spec.visual.rgba.fog = [0.08, 0.10, 0.15, 1.0]
    spec.visual.headlight.ambient = [0.20, 0.20, 0.21]
    spec.visual.headlight.diffuse = [0.32, 0.31, 0.30]
    spec.visual.headlight.specular = [0.14, 0.14, 0.15]

    # Studio gradient skybox & warm wooden tabletop textures
    sky_tex = spec.add_texture(
        name="studio_sky",
        type=mj.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mj.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.14, 0.17, 0.24],
        rgb2=[0.05, 0.06, 0.10],
        width=256,
        height=256,
    )
    _ = sky_tex

    table_tex = spec.add_texture(
        name="table_tex",
        type=mj.mjtTexture.mjTEXTURE_2D,
        builtin=mj.mjtBuiltin.mjBUILTIN_CHECKER,
        rgb1=[0.28, 0.20, 0.14],
        rgb2=[0.24, 0.17, 0.12],
        width=512,
        height=512,
    )
    _ = table_tex
    table_mat = spec.add_material(name="table_mat")
    table_mat.textures[mj.mjtTextureRole.mjTEXROLE_RGB] = "table_tex"
    table_mat.texrepeat = [34.0, 34.0]
    table_mat.reflectance = 0.06
    table_mat.shininess = 0.25
    table_mat.specular = 0.2

    # 3 Procedural hardwood (birch/maple/oak) textures & materials with beveled seams
    wood_arrays = generate_wood_textures(256)
    for idx, w_arr in enumerate(wood_arrays):
        tex_name = f"wood_tex_{idx}"
        spec.add_texture(
            name=tex_name,
            type=mj.mjtTexture.mjTEXTURE_2D,
            builtin=mj.mjtBuiltin.mjBUILTIN_NONE,
            width=int(w_arr.shape[1]),
            height=int(w_arr.shape[0]),
            nchannel=3,
            data=w_arr.ravel(),
        )
        w_mat = spec.add_material(
            name=f"wood_mat_{idx}",
            texuniform=False,
            specular=0.25,
            shininess=0.35,
        )
        w_mat.textures[mj.mjtTextureRole.mjTEXROLE_RGB] = tex_name
        w_mat.texrepeat = [1.0, 1.0]

    # Tinted wood-grain materials for selected row & active pulled block
    hl_mat = spec.add_material(
        name="wood_mat_highlight",
        rgba=[1.0, 0.84, 0.34, 1.0],
        texuniform=False,
        specular=0.28,
        shininess=0.38,
    )
    hl_mat.textures[mj.mjtTextureRole.mjTEXROLE_RGB] = "wood_tex_0"
    hl_mat.texrepeat = [1.0, 1.0]

    pull_mat = spec.add_material(
        name="wood_mat_pull",
        rgba=[1.0, 0.56, 0.32, 1.0],
        texuniform=False,
        specular=0.28,
        shininess=0.38,
    )
    pull_mat.textures[mj.mjtTextureRole.mjTEXROLE_RGB] = "wood_tex_0"
    pull_mat.texrepeat = [1.0, 1.0]

    mat_pad = spec.add_material(name="pad_mat", rgba=[0.19, 0.28, 0.24, 1.0])
    mat_pad.shininess = 0.1
    mat_pad.specular = 0.08

    # Studio 3-point lighting (warm key + cool fill + subtle rim)
    spec.worldbody.add_light(
        name="key_light",
        pos=[1.5, 1.15, 2.3],
        dir=[-0.52, -0.40, -0.76],
        diffuse=[0.90, 0.83, 0.74],
        specular=[0.42, 0.39, 0.34],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="fill_light",
        pos=[-1.6, 0.85, 1.5],
        dir=[0.62, -0.32, -0.58],
        diffuse=[0.30, 0.38, 0.50],
        specular=[0.12, 0.14, 0.18],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="rim_light",
        pos=[-0.2, -1.9, 1.55],
        dir=[0.08, 0.72, -0.52],
        diffuse=[0.36, 0.32, 0.28],
        specular=[0.22, 0.20, 0.18],
        castshadow=False,
    )

    # Tabletop plane (z = 0), large enough to fade smoothly into studio horizon fog
    spec.worldbody.add_geom(
        name="table_plane",
        type=mj.mjtGeom.mjGEOM_PLANE,
        size=[10.0, 10.0, 0.05],
        material="table_mat",
        condim=4,
        friction=[0.24, 0.006, 0.001],
    )

    # Wood block default class
    wood_cls = spec.add_default("wood_block", spec.default)
    wood_cls.geom.type = mj.mjtGeom.mjGEOM_BOX
    wood_cls.geom.size = [BLOCK_L / 2.0, BLOCK_W / 2.0, BLOCK_H / 2.0]
    wood_cls.geom.density = BLOCK_DENSITY
    wood_cls.geom.condim = 4
    wood_cls.geom.friction = [0.22, 0.005, 0.0005]
    wood_cls.geom.solref = [0.010, 1.35]
    wood_cls.geom.solimp = [0.92, 0.98, 0.001, 0.5, 2.0]

    for blk in blocks:
        bid = blk["id"]
        row = blk["row"]
        slot = blk["slot"]
        dh, mu = _block_tolerance(row, slot)
        body = spec.worldbody.add_body(
            name=bid,
            pos=blk["pos"],
            quat=blk["quat"],
        )
        body.add_freejoint(name=f"{bid}_jnt")

        is_pulled = pull_block_id is not None and bid == pull_block_id
        if is_pulled:
            mat_name = "wood_mat_pull"
            geom_mu = mu * _PULL_KINETIC_FRICTION_SCALE
            geom_priority = 1
        elif selected_row is not None and row == selected_row:
            mat_name = "wood_mat_highlight"
            geom_mu = mu
            geom_priority = 0
        else:
            mat_name = f"wood_mat_{(row * 2 + slot) % 3}"
            geom_mu = mu
            geom_priority = 0

        body.add_geom(
            wood_cls,
            name=f"{bid}_geom",
            size=[BLOCK_L / 2.0, BLOCK_W / 2.0, (BLOCK_H + dh) / 2.0],
            friction=[geom_mu, 0.003 if is_pulled else 0.005, 0.0005],
            priority=geom_priority,
            material=mat_name,
        )

    return spec


def make_camera(angle_deg: float, lookat_z: float = 0.36, distance: float = 1.55) -> mujoco.MjvCamera:
    _, mj = _ensure_mujoco()
    cam = mj.MjvCamera()
    mj.mjv_defaultCamera(cam)
    cam.type = mj.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = [0.0, 0.0, lookat_z]
    cam.distance = distance
    cam.azimuth = float(angle_deg)
    cam.elevation = -17.0
    return cam


def project_point(
    gl_cam: Any,
    world_pt: np.ndarray,
    img_size: tuple[int, int] | None = None,
) -> tuple[float, float] | None:
    """Project a 3D world point to 2D pixel coordinates using MuJoCo's active GL camera."""
    img_w, img_h = img_size if img_size is not None else (WIDTH, HEIGHT)
    if img_w <= 0 or img_h <= 0:
        return None

    cam_pos = np.array(gl_cam.pos, dtype=np.float64)
    forward = np.array(gl_cam.forward, dtype=np.float64)
    up = np.array(gl_cam.up, dtype=np.float64)

    f_norm = np.linalg.norm(forward)
    if f_norm < 1e-9:
        return None
    forward /= f_norm
    right = np.cross(forward, up)
    r_norm = np.linalg.norm(right)
    if r_norm < 1e-9:
        return None
    right /= r_norm
    up = np.cross(right, forward)

    rel = world_pt - cam_pos
    z_cam = float(np.dot(rel, forward))
    if z_cam <= 1e-4:
        return None

    x_cam = float(np.dot(rel, right))
    y_cam = float(np.dot(rel, up))

    near = float(gl_cam.frustum_near)
    top = float(gl_cam.frustum_top)
    bottom = float(gl_cam.frustum_bottom)
    # Derive horizontal frustum from aspect ratio
    half_h = (top - bottom) * 0.5
    if not math.isfinite(near) or not math.isfinite(half_h) or near <= 0.0 or abs(half_h) <= 1e-9:
        return None
    aspect = float(img_w) / float(img_h)
    half_w = half_h * aspect
    if abs(half_w) <= 1e-9:
        return None
    center_y = (top + bottom) * 0.5

    u_ndc = (x_cam * near / z_cam) / half_w
    v_ndc = ((y_cam * near / z_cam) - center_y) / half_h

    px = (u_ndc * 0.5 + 0.5) * img_w
    py = (0.5 - v_ndc * 0.5) * img_h
    return (px, py)


def load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    if mujoco_gpu is not None:
        return mujoco_gpu.load_font(size, bold=True)
    try:
        import mujoco_gpu as _mgpu

        return _mgpu.load_font(size, bold=True)
    except Exception:
        try:
            return ImageFont.load_default(size=size)
        except TypeError:
            return ImageFont.load_default()


def annotate_preview(
    rgb: np.ndarray,
    gl_cam: Any,
    blocks: list[dict],
    selected_row: int | None,
    angle_deg: float,
) -> Image.Image:
    """Draw crisp row-number pills along the right side of the tower and a subtle HUD."""
    img_h, img_w = int(rgb.shape[0]), int(rgb.shape[1])
    img_size = (img_w, img_h)
    img = Image.fromarray(rgb.copy()).convert("RGBA")
    overlay = Image.new("RGBA", img.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    scale = img_h / 480.0
    font_num = load_font(round(18 * scale))
    font_hud = load_font(round(20 * scale))
    font_small = load_font(round(16 * scale))

    forward = np.array(gl_cam.forward, dtype=np.float64)
    up = np.array(gl_cam.up, dtype=np.float64)
    right = np.cross(forward, up)
    r_norm = np.linalg.norm(right)
    if r_norm > 1e-9:
        right /= r_norm
    else:
        right = np.array([1.0, 0.0, 0.0])

    # Project the actual settled rightmost block of each row so every tick hits
    # dead-center on that row's visible right edge (even after settling or leaning).
    present_rows = {b["row"] for b in blocks}
    margin_y = 20.0 * scale
    tick_gap = 6.0 * scale
    tick_len = 18.0 * scale
    pill_w = round(42 * scale)
    pad_y = round(4 * scale)

    row_points: list[tuple[int, float, float]] = []
    max_edge_x = 0.0
    for row in range(1, NUM_ROWS + 1):
        row_blks = [b for b in blocks if b["row"] == row]
        if not row_blks:
            continue
        # Average settled Z of this row's blocks, anchored at the rightmost visible edge
        avg_z = float(np.mean([b["pos"][2] for b in row_blks]))
        # Use the corner of the tower footprint closest to +right (and slightly toward the camera
        # so the tick points right at the center of the visible right-hand block face).
        anchor_3d = right * (BLOCK_L * 0.68) - forward * (BLOCK_L * 0.12) + np.array([0.0, 0.0, avg_z])
        pt = project_point(gl_cam, anchor_3d, img_size=img_size)
        if pt is None:
            continue
        px, py = pt
        py = max(margin_y, min(img_h - margin_y, py))
        row_points.append((row, px, py))
        max_edge_x = max(max_edge_x, px)

    col_rx0 = min(img_w - pill_w - 10.0 * scale, max_edge_x + tick_gap + tick_len)

    for row, edge_x, py in row_points:
        is_sel = selected_row is not None and row == selected_row
        is_top_locked = row > NUM_ROWS - 2

        label = str(row)
        bbox = draw.textbbox((0, 0), label, font=font_num)
        tw = bbox[2] - bbox[0]
        th = bbox[3] - bbox[1]
        rx0 = col_rx0
        rx1 = rx0 + pill_w
        ry0 = py - th / 2 - pad_y
        ry1 = py + th / 2 + pad_y

        if is_sel:
            fill = (245, 185, 45, 245)
            outline = (255, 242, 190, 255)
            text_color = (22, 18, 12, 255)
        elif is_top_locked:
            fill = (35, 40, 52, 185)
            outline = (95, 105, 125, 175)
            text_color = (165, 175, 195, 230)
        elif row in present_rows:
            fill = (24, 30, 42, 218)
            outline = (130, 148, 178, 215)
            text_color = (242, 246, 252, 255)
        else:
            continue

        tick_x0 = min(rx0 - 6.0 * scale, edge_x + tick_gap)
        draw.line(
            [(tick_x0, py), (rx0 - 2, py)],
            fill=outline,
            width=max(2, round((2.5 if is_sel else 1.5) * scale)),
        )
        draw.rounded_rectangle(
            [rx0, ry0, rx1, ry1],
            radius=round(7 * scale),
            fill=fill,
            outline=outline,
            width=max(2, round((2.5 if is_sel else 1.5) * scale)),
        )
        cx = rx0 + pill_w / 2.0
        draw.text((cx - tw / 2 - bbox[0], py - th / 2 - bbox[1]), label, font=font_num, fill=text_color)

    # Stamp crisp L / C / R tags directly onto the visible end-caps of the selected row
    # (ordered strictly screen-left -> center -> screen-right to match the Discord pull buttons).
    visual_order = (0, 1, 2)
    if selected_row is not None:
        angle_idx = round((angle_deg - 45.0) / 90.0) % 4
        is_odd = (selected_row % 2) == 1
        reversed_lr = (angle_idx in (0, 3)) if is_odd else (angle_idx in (2, 3))
        visual_order = (2, 1, 0) if reversed_lr else (0, 1, 2)
        slot_to_tag = {visual_order[0]: "L", visual_order[1]: "C", visual_order[2]: "R"}

        cam_pos = np.array(gl_cam.pos, dtype=np.float64)
        font_slot = load_font(round(13 * scale))
        local_x = np.array([1.0, 0.0, 0.0], dtype=np.float64)
        for blk in blocks:
            if blk["row"] != selected_row:
                continue
            tag = slot_to_tag.get(blk["slot"])
            if not tag:
                continue
            b_pos = np.array(blk["pos"], dtype=np.float64)
            b_quat = np.array(blk["quat"], dtype=np.float64)
            axis_x = _rot_vec_quat(local_x, b_quat)
            if float(np.dot(axis_x, cam_pos - b_pos)) < 0.0:
                axis_x = -axis_x
            end_cap = b_pos + axis_x * (BLOCK_L * 0.505)
            pt = project_point(gl_cam, end_cap, img_size=img_size)
            if pt is None:
                continue
            spx, spy = pt
            bb = draw.textbbox((0, 0), tag, font=font_slot)
            stw = bb[2] - bb[0]
            sth = bb[3] - bb[1]
            r_tag = max(stw, sth) * 0.5 + 4.5 * scale
            draw.rounded_rectangle(
                [spx - r_tag, spy - r_tag, spx + r_tag, spy + r_tag],
                radius=round(5 * scale),
                fill=(18, 20, 28, 215),
                outline=(255, 240, 185, 245),
                width=max(1, round(1.5 * scale)),
            )
            draw.text(
                (spx - stw / 2.0 - bb[0], spy - sth / 2.0 - bb[1]),
                tag,
                font=font_slot,
                fill=(255, 224, 118, 255),
            )

    # Top-left compact HUD badge showing angle and selected row slots (screen-left to right)
    hud_lines = [f"View: {round(angle_deg) % 360}°"]
    if selected_row is not None:
        row_slots = {b["slot"] for b in blocks if b["row"] == selected_row}
        slot_str = " · ".join(
            name if slot_idx in row_slots else "—"
            for slot_idx, name in zip(visual_order, ("L", "C", "R"))
        )
        hud_lines.append(f"Row {selected_row}:  {slot_str}")

    pad = round(13 * scale)
    line_gap = round(6 * scale)
    hud_x = round(14 * scale)
    hud_y = round(14 * scale)
    line_heights = []
    line_y_offsets = []
    max_w = 0
    for i, line in enumerate(hud_lines):
        f = font_hud if i == 1 else font_small
        bb = draw.textbbox((0, 0), line, font=f)
        max_w = max(max_w, bb[2] - bb[0])
        line_heights.append(bb[3] - bb[1])
        line_y_offsets.append(bb[1])

    box_w = max_w + pad * 2
    box_h = sum(line_heights) + pad * 2 + (line_gap if len(hud_lines) > 1 else 0)
    draw.rounded_rectangle(
        [hud_x, hud_y, hud_x + box_w, hud_y + box_h],
        radius=round(10 * scale),
        fill=(18, 22, 32, 220),
        outline=(245, 185, 45, 225) if selected_row is not None else (110, 125, 150, 200),
        width=max(2, round(1.5 * scale)),
    )
    cy = hud_y + pad
    for i, line in enumerate(hud_lines):
        f = font_hud if i == 1 else font_small
        color = (255, 212, 96, 255) if i == 1 else (205, 218, 236, 245)
        draw.text((hud_x + pad, cy - line_y_offsets[i]), line, font=f, fill=color)
        cy += line_heights[i] + line_gap

    out = Image.alpha_composite(img, overlay).convert("RGB")
    return out


def extract_blocks(data: mujoco.MjData, blocks: list[dict], exclude_id: str | None = None) -> list[dict]:
    """Read current world poses from MuJoCo back into the persisted JSON block list."""
    out: list[dict] = []
    for blk in blocks:
        bid = blk["id"]
        if exclude_id is not None and bid == exclude_id:
            continue
        b = data.body(bid)
        pos = [round(float(v), 6) for v in b.xpos.copy()]
        quat = [round(float(v), 6) for v in b.xquat.copy()]
        out.append({
            "id": bid,
            "row": blk["row"],
            "slot": blk["slot"],
            "pos": pos,
            "quat": quat,
        })
    return out


def _finite_floats(seq: Any, expected_len: int) -> list[float] | None:
    if not isinstance(seq, (list, tuple)) or len(seq) != expected_len:
        return None
    out: list[float] = []
    for v in seq:
        if isinstance(v, bool):
            return None
        try:
            fv = float(v)
        except (TypeError, ValueError):
            return None
        if not math.isfinite(fv):
            return None
        out.append(fv)
    return out


def detect_collapse(blocks_after: list[dict]) -> tuple[bool, int]:
    """Detect whether any remaining block has fallen out of the tower (pure quaternion math)."""
    fell_count = 0
    rows_present = {blk["row"] for blk in blocks_after}
    max_row = max(rows_present, default=0)
    local_z = (0.0, 0.0, 1.0)

    for blk in blocks_after:
        pos_vals = _finite_floats(blk.get("pos"), 3)
        q_vals = _finite_floats(blk.get("quat"), 4)
        if pos_vals is None or q_vals is None:
            fell_count += 1
            continue

        q_norm = math.sqrt(sum(v * v for v in q_vals))
        if q_norm < 1e-12:
            fell_count += 1
            continue
        q_unit = [v / q_norm for v in q_vals]

        row = int(blk["row"])
        x, y, z = pos_vals
        expected_z = (row - 0.5) * BLOCK_H
        horiz_dist = math.hypot(x, y)

        # Check block tilt from horizontal using local Z axis rotated by unit quaternion
        world_z = _rot_vec_quat(local_z, q_unit)
        tilted_over = abs(float(world_z[2])) < 0.70  # > ~45 deg tilt

        dropped_far = z < (expected_z - 2.5 * BLOCK_H)
        hit_table_from_above = (row >= 2) and (z < 0.78 * BLOCK_H)
        outside_footprint = horiz_dist > (BLOCK_L * 0.85)
        dropped_into_empty_row = (row > 1) and (z < expected_z - 0.75 * BLOCK_H) and any(
            r not in rows_present for r in range(1, row)
        )

        if (
            dropped_far
            or hit_table_from_above
            or outside_footprint
            or tilted_over
            or dropped_into_empty_row
        ):
            fell_count += 1

    # Guard: if an interior row below max_row was completely emptied, the tower collapsed
    if fell_count == 0 and max_row > 1:
        for r in range(1, max_row):
            if r not in rows_present:
                fell_count = sum(1 for b in blocks_after if b["row"] > r)
                break

    return (fell_count > 0, fell_count)


def _coerce_float_param(val: Any, name: str) -> float:
    if isinstance(val, bool):
        raise ValueError(f"{name} must be a number, got bool")
    try:
        out = float(val)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"Invalid {name}: {val!r}") from exc
    if not math.isfinite(out):
        raise ValueError(f"Non-finite {name}: {val!r}")
    return out


def _coerce_optional_row(val: Any) -> int | None:
    if val is None:
        return None
    if isinstance(val, bool):
        raise ValueError("selected_row must be an integer")
    try:
        row = int(val)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"Invalid selected_row: {val!r}") from exc
    if not (1 <= row <= NUM_ROWS):
        raise ValueError(f"selected_row out of range (1..{NUM_ROWS}): {row}")
    return row


def run_preview(req: dict) -> dict:
    mgpu, mj = _ensure_mujoco()

    preview_png = req.get("preview_png")
    if not isinstance(preview_png, str) or not preview_png.strip():
        raise ValueError("Missing 'preview_png' path")

    angle_deg = _coerce_float_param(req.get("angle_deg", 45.0), "angle_deg")
    selected_row = _coerce_optional_row(req.get("selected_row"))

    blocks = normalize_blocks(req.get("blocks"))
    spec = build_spec(blocks, selected_row=selected_row)
    model = spec.compile()
    data = mj.MjData(model)
    mj.mj_forward(model, data)

    # Settle a fresh tower gently for 0.15s so initial contact state is exact
    if not req.get("blocks"):
        for _ in range(round(0.15 / TIMESTEP)):
            mj.mj_step(model, data)
            if not (np.all(np.isfinite(data.qpos)) and np.all(np.isfinite(data.qvel))):
                raise ValueError("Jenga preview simulation diverged (non-finite state)")
        blocks = extract_blocks(data, blocks)

    cam = make_camera(angle_deg)
    gl_cam = mj.mjv_camera2GLCamera(model, data, cam)
    with mgpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
        rgb = renderer.render_frame(data, camera=cam)
        annotated = annotate_preview(rgb, gl_cam, blocks, selected_row, angle_deg)
        annotated.save(preview_png)

    return {
        "ok": True,
        "blocks": blocks,
        "preview_png": preview_png,
    }


def run_pull(req: dict) -> dict:
    mgpu, mj = _ensure_mujoco()

    output_mp4 = req.get("output_mp4")
    if not isinstance(output_mp4, str) or not output_mp4.strip():
        raise ValueError("Missing 'output_mp4' path")

    preview_png = req.get("preview_png")
    if not isinstance(preview_png, str) or not preview_png.strip():
        raise ValueError("Missing 'preview_png' path")

    keyframe_png = req.get("keyframe_png")
    if keyframe_png is not None:
        keyframe_png = str(keyframe_png).strip() or None

    target = req.get("target")
    if not isinstance(target, dict) or "row" not in target or "slot" not in target:
        raise ValueError("Missing 'target' with 'row' and 'slot'")
    raw_t_row = target["row"]
    raw_t_slot = target["slot"]
    if isinstance(raw_t_row, bool) or isinstance(raw_t_slot, bool):
        raise ValueError("Target 'row' and 'slot' must be integers")
    try:
        t_row = int(raw_t_row)
        t_slot = int(raw_t_slot)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"Invalid target row/slot: {target!r}") from exc
    if not (1 <= t_row <= NUM_ROWS) or not (0 <= t_slot < SLOTS_PER_ROW):
        raise ValueError(
            f"Target out of range: row={t_row} (1..{NUM_ROWS}), slot={t_slot} (0..{SLOTS_PER_ROW - 1})"
        )
    t_id = block_id(t_row, t_slot)

    angle_deg = _coerce_float_param(req.get("angle_deg", 45.0), "angle_deg")
    selected_row = _coerce_optional_row(req.get("selected_row"))

    blocks = normalize_blocks(req.get("blocks"))
    if not any(b["id"] == t_id for b in blocks):
        raise ValueError(f"Target block {t_id!r} is not in the tower")

    spec = build_spec(blocks, selected_row=None, pull_block_id=t_id)
    model = spec.compile()
    data = mj.MjData(model)
    mj.mj_forward(model, data)

    # Determine pull direction along target block's local +X axis, oriented toward the camera
    target_body = data.body(t_id)
    local_x = np.array([1.0, 0.0, 0.0], dtype=np.float64)
    local_z = np.array([0.0, 0.0, 1.0], dtype=np.float64)
    world_axis = _rot_vec_quat(local_x, target_body.xquat)
    start_x_axis = world_axis.copy()
    world_axis[2] = 0.0
    norm = float(np.linalg.norm(world_axis))
    if norm < 1e-6:
        world_axis = np.array([1.0, 0.0, 0.0], dtype=np.float64)
    else:
        world_axis /= norm

    # Use MuJoCo's actual camera position so "pull" moves toward the viewer and "push"
    # pushes out the opposite (far) side of the tower.
    cam = make_camera(angle_deg)
    cam_pos = np.array(mj.mjv_camera2GLCamera(model, data, cam).pos, dtype=np.float64)
    to_cam = cam_pos - target_body.xpos
    to_cam[2] = 0.0
    if float(np.dot(world_axis, to_cam)) < 0.0:
        world_axis = -world_axis
    direction = str(req.get("direction", "pull")).strip().lower()
    if direction == "push":
        world_axis = -world_axis

    # Lateral unit vector perpendicular to pull/push direction
    lat_axis = np.array([-world_axis[1], world_axis[0], 0.0], dtype=np.float64)

    target_body_id = int(model.body(t_id).id)
    target_jnt_name = f"{t_id}_jnt"
    target_jnt_model = model.joint(target_jnt_name)
    target_dof = int(target_jnt_model.dofadr[0])
    target_qpos_adr = int(target_jnt_model.qposadr[0])
    target_jnt_qvel = data.qvel[target_dof : target_dof + 6]
    start_pos = target_body.xpos.copy()
    block_mass = float(model.body_mass[target_body_id])
    gravity_mag = abs(float(model.opt.gravity[2]))
    block_weight = block_mass * gravity_mag
    world_up = np.array([0.0, 0.0, 1.0], dtype=np.float64)

    pull_style = str(req.get("pull_style", "steady")).strip().lower()
    is_tug = pull_style == "tug"
    seed_val = req.get("seed")
    if seed_val is not None:
        if isinstance(seed_val, bool):
            raise ValueError("seed must be an integer")
        try:
            seed_int: int | None = int(seed_val)
        except (TypeError, ValueError) as exc:
            raise ValueError(f"Invalid seed: {seed_val!r}") from exc
    else:
        seed_int = None
    rng = np.random.default_rng(seed_int)
    # Risky lateral jerk during the opening yank of a tug move
    tug_lat_jerk = float(rng.uniform(-16.0, 16.0)) if is_tug else 0.0

    # Phase timing (snappy while keeping real physical extraction & wobble)
    lead_in_time = 0.08 if is_tug else 0.10
    max_pull_time = 0.90 if is_tug else 2.00
    settle_duration = 1.25 if is_tug else 1.35
    max_settle_duration = 4.50
    collapse_tail_duration = 1.10
    # Pull until trailing edge is 0.65 * BLOCK_L clear of the tower face (1.65 * BLOCK_L from start center)
    clear_distance = BLOCK_L * 1.65

    phase = "lead_in"  # "lead_in" -> "pull" -> "carry" (or "settle" if jammed)
    clear_time: float | None = None
    collapse_seen_time: float | None = None
    pull_int = 0.0
    calm_elapsed = 0.0
    pan_duration = lead_in_time + max_pull_time + settle_duration
    total_sim_end = pan_duration

    # Precompute block geom -> joint dof mapping for contact-driven wood clack & collapse audio
    block_geom_dof: dict[int, int] = {}
    block_geom_info: list[tuple[int, int, int, str]] = []
    for b in blocks:
        bid = b["id"]
        try:
            gid = int(model.geom(f"{bid}_geom").id)
            dof = int(model.joint(f"{bid}_jnt").dofadr[0])
            block_geom_dof[gid] = dof
            block_geom_info.append((gid, int(b["row"]), int(b["slot"]), bid))
        except KeyError:
            pass

    audio_events: list[tuple[float, str, float, float]] = []
    last_pair_sfx: dict[tuple[int, int], float] = {}
    last_slide_t = -1.0
    tug_whoosh_emitted = False
    step_count = 0

    with tempfile.TemporaryDirectory(prefix="vivy-jenga-av-") as av_tmp:
        raw_video_mp4 = str(Path(av_tmp) / "raw_video.mp4")
        audio_wav = str(Path(av_tmp) / "audio.wav")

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
            f"{WIDTH}x{HEIGHT}",
            "-r",
            str(FPS),
            "-i",
            "-",
            "-an",
            *mgpu.ffmpeg_h264_args(crf=20, faststart=False),
            raw_video_mp4,
        ]

        writer = mgpu.AsyncVideoWriter(ffmpeg_cmd)

        saved_keyframe = False
        fallback_keyframe_rgb: np.ndarray | None = None
        frame_idx = 0
        cur_x_buf = np.zeros(3, dtype=np.float64)
        cur_z_buf = np.zeros(3, dtype=np.float64)
        ang_vel_world = np.zeros(3, dtype=np.float64)

        def _emit_jenga_frame(rgb: np.ndarray, dist_along: float) -> None:
            nonlocal saved_keyframe, fallback_keyframe_rgb
            if keyframe_png and not saved_keyframe:
                if dist_along >= clear_distance:
                    Image.fromarray(rgb).save(keyframe_png)
                    saved_keyframe = True
                elif fallback_keyframe_rgb is None and dist_along >= BLOCK_L * 0.45:
                    fallback_keyframe_rgb = rgb.copy()
            writer.write(rgb)

        try:
            with mgpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
                while True:
                    target_time = frame_idx / float(FPS)
                    if target_time > total_sim_end + 1e-9:
                        break

                    while data.time < target_time - 1e-9:
                        mj.mj_step1(model, data)
                        data.xfrc_applied[target_body_id, :] = 0.0

                        t = float(data.time)
                        if phase == "lead_in" and t >= lead_in_time:
                            phase = "pull"

                        if phase == "pull":
                            pull_elapsed = t - lead_in_time
                            cur_pos = target_body.xpos
                            disp = cur_pos - start_pos
                            dist_along = float(np.dot(disp, world_axis))

                            if dist_along >= clear_distance:
                                phase = "carry"
                                clear_time = t
                                total_sim_end = min(total_sim_end, clear_time + settle_duration)
                            elif pull_elapsed >= max_pull_time:
                                # Block stayed jammed or tower collapsed around it: release without vanishing
                                phase = "settle"
                                clear_time = t
                                total_sim_end = min(total_sim_end, clear_time + settle_duration)

                        if phase == "pull":
                            pull_elapsed = t - lead_in_time
                            cur_pos = target_body.xpos
                            disp = cur_pos - start_pos
                            dist_along = float(np.dot(disp, world_axis))
                            lat_err = float(np.dot(disp, lat_axis))

                            vel = target_jnt_qvel[:3]
                            v_along = float(np.dot(vel, world_axis))
                            v_lat = float(np.dot(vel, lat_axis))
                            v_z = float(vel[2])

                            if is_tug:
                                ramp = min(1.0, pull_elapsed / 0.04)
                                v_target = 1.40 * ramp
                                f_cap = 280.0
                            else:
                                ramp = min(1.0, pull_elapsed / 0.18)
                                v_target = 0.56 * ramp
                                f_cap = 160.0
                            v_err = v_target - v_along
                            if v_err >= 0.0:
                                pull_int = min(1.8, pull_int + v_err * TIMESTEP)
                            else:
                                pull_int = max(0.0, pull_int + 2.5 * v_err * TIMESTEP)
                            f_pull = max(0.0, min(f_cap, 340.0 * v_err + 280.0 * pull_int))

                            # Lateral finger guidance (tight for steady, looser + twitchy for tug)
                            if is_tug:
                                jerk = tug_lat_jerk if pull_elapsed < 0.18 else 0.0
                                f_lat = max(-24.0, min(24.0, -25.0 * v_lat - 45.0 * lat_err + jerk))
                            else:
                                f_lat = max(-22.0, min(22.0, -55.0 * v_lat - 120.0 * lat_err))

                            support_blend = min(
                                1.0,
                                max(0.0, (dist_along - 0.20 * BLOCK_L) / (0.40 * BLOCK_L)),
                            )
                            z_err = float(cur_pos[2] - start_pos[2])
                            f_z = support_blend * (block_weight - 22.0 * v_z - 90.0 * z_err)
                            f_z = max(0.0, min(block_weight * 1.45, f_z))

                            force_world = world_axis * f_pull + lat_axis * f_lat + world_up * f_z
                            data.xfrc_applied[target_body_id, 0:3] = force_world

                            if support_blend > 0.0:
                                mj.mju_rotVecQuat(cur_z_buf, local_z, target_body.xquat)
                                mj.mju_rotVecQuat(cur_x_buf, local_x, target_body.xquat)
                                mj.mju_rotVecQuat(ang_vel_world, target_jnt_qvel[3:6], target_body.xquat)
                                tilt_err = np.cross(cur_z_buf, world_up)
                                yaw_err = np.cross(cur_x_buf, start_x_axis)
                                torque_world = support_blend * (
                                    3.5 * tilt_err
                                    + 2.0 * np.array([0.0, 0.0, float(yaw_err[2])], dtype=np.float64)
                                    - 0.35 * ang_vel_world
                                )
                                data.xfrc_applied[target_body_id, 3:6] = np.clip(
                                    torque_world, -2.5, 2.5
                                )

                        elif phase == "carry":
                            assert clear_time is not None
                            carry_elapsed = t - clear_time
                            cur_pos = target_body.xpos
                            disp = cur_pos - start_pos
                            dist_along = float(np.dot(disp, world_axis))
                            lat_err = float(np.dot(disp, lat_axis))

                            vel = target_jnt_qvel[:3]
                            v_along = float(np.dot(vel, world_axis))
                            v_lat = float(np.dot(vel, lat_axis))
                            v_z = float(vel[2])

                            if dist_along < 2.2 and float(cur_pos[2]) < 1.8:
                                carry_ramp = min(1.0, carry_elapsed / 0.30)
                                v_along_target = 0.36 + 0.54 * carry_ramp
                                v_z_target = 0.55 * carry_ramp
                                f_pull = max(-30.0, min(80.0, 140.0 * (v_along_target - v_along)))
                                f_lat = max(-20.0, min(20.0, -45.0 * v_lat - 60.0 * lat_err))
                                f_z = max(
                                    0.0,
                                    min(block_weight * 2.5, block_weight + 45.0 * (v_z_target - v_z)),
                                )
                            else:
                                f_pull = max(-20.0, min(20.0, -35.0 * v_along))
                                f_lat = max(-20.0, min(20.0, -35.0 * v_lat))
                                f_z = max(0.0, min(block_weight * 2.0, block_weight - 35.0 * v_z))

                            force_world = world_axis * f_pull + lat_axis * f_lat + world_up * f_z
                            data.xfrc_applied[target_body_id, 0:3] = force_world

                            mj.mju_rotVecQuat(cur_z_buf, local_z, target_body.xquat)
                            mj.mju_rotVecQuat(cur_x_buf, local_x, target_body.xquat)
                            mj.mju_rotVecQuat(ang_vel_world, target_jnt_qvel[3:6], target_body.xquat)
                            tilt_err = np.cross(cur_z_buf, world_up)
                            yaw_err = np.cross(cur_x_buf, start_x_axis)
                            torque_world = (
                                3.5 * tilt_err
                                + 2.0 * np.array([0.0, 0.0, float(yaw_err[2])], dtype=np.float64)
                                - 0.35 * ang_vel_world
                            )
                            data.xfrc_applied[target_body_id, 3:6] = np.clip(torque_world, -2.5, 2.5)

                        mj.mj_step2(model, data)
                        step_count += 1
                        if not (np.all(np.isfinite(data.qpos)) and np.all(np.isfinite(data.qvel))):
                            raise ValueError("Jenga simulation diverged (non-finite state)")

                        # Contact-driven stereo wood audio (sliding friction + block clacks + collapse cascade)
                        if phase == "pull":
                            if is_tug and not tug_whoosh_emitted:
                                tug_whoosh_emitted = True
                                audio_events.append((float(data.time), "tug_whoosh", 0.75, 0.0))
                            slide_spd = float(np.linalg.norm(target_jnt_qvel[:3]))
                            sim_t = float(data.time)
                            if slide_spd > 0.08 and sim_t - last_slide_t >= 0.055:
                                last_slide_t = sim_t
                                audio_events.append(
                                    (sim_t, "wood_slide", min(0.85, slide_spd * 0.9), 0.0)
                                )

                        if step_count % 2 == 0 and data.ncon > 0:
                            sim_t = float(data.time)
                            for c_idx in range(data.ncon):
                                con = data.contact[c_idx]
                                g1 = int(con.geom1)
                                g2 = int(con.geom2)
                                d1 = block_geom_dof.get(g1)
                                d2 = block_geom_dof.get(g2)
                                if d1 is None and d2 is None:
                                    continue
                                pair = (min(g1, g2), max(g1, g2))
                                if sim_t - last_pair_sfx.get(pair, -1.0) < 0.055:
                                    continue
                                v1 = data.qvel[d1 : d1 + 3] if d1 is not None else np.zeros(3)
                                v2 = data.qvel[d2 : d2 + 3] if d2 is not None else np.zeros(3)
                                rel_spd = float(np.linalg.norm(v1 - v2))
                                if rel_spd < 0.22:
                                    continue
                                last_pair_sfx[pair] = sim_t
                                pan = float(np.dot(con.pos, lat_axis)) / 0.45
                                intensity = min(1.0, (rel_spd - 0.14) / 1.4)
                                kind = "wood_clack" if (d1 is not None and d2 is not None) else "table_thud"
                                audio_events.append((sim_t, kind, intensity, pan))

                    # Gentle cinematic camera pan (+14 deg over the nominal move, then holds if settle extends)
                    progress = min(1.0, target_time / max(0.5, pan_duration))
                    cam.azimuth = angle_deg + 14.0 * progress

                    disp = target_body.xpos - start_pos
                    dist_along = float(np.dot(disp, world_axis))
                    ready = renderer.submit_frame(data, camera=cam, meta=dist_along)
                    if ready is not None:
                        _emit_jenga_frame(ready[0], ready[1])
                    frame_idx += 1

                    # Post-clear stability check:
                    # 1) Early-exit once the tower is genuinely still (both linear & angular speeds low)
                    # 2) If the tower is still leaning/tipping near total_sim_end, dynamically extend
                    if clear_time is not None:
                        sim_now = float(data.time)
                        tower_calm = True
                        for gid_dof in block_geom_dof.values():
                            if gid_dof == target_dof:
                                continue
                            lin_spd = float(np.linalg.norm(data.qvel[gid_dof : gid_dof + 3]))
                            ang_spd = float(np.linalg.norm(data.qvel[gid_dof + 3 : gid_dof + 6]))
                            if lin_spd > 0.012 or ang_spd > 0.030:
                                tower_calm = False
                                break

                        if tower_calm:
                            if (sim_now - clear_time) >= 0.55:
                                calm_elapsed += 1.0 / float(FPS)
                                if calm_elapsed >= 0.30:
                                    break
                        else:
                            calm_elapsed = 0.0
                            if collapse_seen_time is None and frame_idx % 4 == 0:
                                live_collapsed, _ = detect_collapse(
                                    extract_blocks(
                                        data,
                                        blocks,
                                        exclude_id=t_id if phase == "carry" else None,
                                    )
                                )
                                if live_collapsed:
                                    collapse_seen_time = sim_now
                                    total_sim_end = min(
                                        clear_time + max_settle_duration,
                                        max(total_sim_end, collapse_seen_time + collapse_tail_duration),
                                    )
                            if (
                                collapse_seen_time is None
                                and target_time + 0.15 >= total_sim_end
                                and total_sim_end < clear_time + max_settle_duration
                            ):
                                total_sim_end = min(
                                    clear_time + max_settle_duration,
                                    total_sim_end + 0.50,
                                )

                tail = renderer.flush()
                if tail is not None:
                    _emit_jenga_frame(tail[0], tail[1])

                # Fallback if the block never reached clear_distance (e.g. collapsed mid-pull)
                if keyframe_png and not saved_keyframe:
                    if fallback_keyframe_rgb is not None:
                        Image.fromarray(fallback_keyframe_rgb).save(keyframe_png)
                    else:
                        Image.fromarray(renderer.render_frame(data, camera=cam).copy()).save(keyframe_png)

                # Extract final state and detect collapse; preserve t_id if jammed!
                cleared = phase == "carry"
                blocks_after = extract_blocks(
                    data,
                    blocks,
                    exclude_id=t_id if cleared else None,
                )
                collapsed, fell_count = detect_collapse(blocks_after)
                jammed = (not cleared) and (not collapsed)

                # Reuse the existing model/data/renderer for the updated post-move PNG
                if cleared and not collapsed:
                    data.qpos[target_qpos_adr : target_qpos_adr + 3] = [0.0, 0.0, -5.0]
                    mj.mj_forward(model, data)
                if not renderer.is_filament:
                    wood_mat_ids = [int(model.material(f"wood_mat_{i}").id) for i in range(3)]
                    hl_mat_id = int(model.material("wood_mat_highlight").id)
                    for gid, b_row, b_slot, _bid in block_geom_info:
                        if not collapsed and selected_row is not None and b_row == selected_row:
                            model.geom_matid[gid] = hl_mat_id
                        else:
                            model.geom_matid[gid] = wood_mat_ids[(b_row * 2 + b_slot) % 3]

                preview_cam = make_camera(angle_deg)
                after_gl_cam = mj.mjv_camera2GLCamera(model, data, preview_cam)
                rgb = renderer.render_frame(data, camera=preview_cam)
                if collapsed:
                    Image.fromarray(rgb.copy()).save(preview_png)
                else:
                    annotated = annotate_preview(rgb, after_gl_cam, blocks_after, selected_row, angle_deg)
                    annotated.save(preview_png)

        except BaseException:
            writer.abort()
            raise

        writer.close()
        duration_s = frame_idx / float(FPS)
        mgpu.synthesize_contact_wav(
            audio_events,
            duration_s,
            audio_wav,
            seed=int(rng.integers(1, 1_000_000)),
        )
        mgpu.mux_wav_into_mp4(raw_video_mp4, audio_wav, output_mp4)

    out: dict[str, Any] = {
        "ok": True,
        "collapsed": collapsed,
        "fell_count": fell_count,
        "jammed": jammed,
        "blocks": blocks_after,
        "video_path": output_mp4,
        "preview_png": preview_png,
    }
    if keyframe_png:
        out["keyframe_png"] = keyframe_png
    return out


def run_request(req: dict) -> dict:
    mode = req.get("mode", "preview")
    if mode == "preview":
        return run_preview(req)
    if mode == "pull":
        return run_pull(req)
    raise ValueError(f"Unknown mode {mode!r}; expected 'preview' or 'pull'")


def main() -> int:
    # Redirect OS fd 1 -> fd 2 BEFORE importing mujoco_gpu / mujoco so C/C++ stdout
    # logs never corrupt the single-line JSON protocol stream.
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

        result = run_request(req)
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
