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
import numpy as np  # noqa: E402
from PIL import Image, ImageDraw, ImageFont  # noqa: E402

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

# Rendering parameters
WIDTH = 640
HEIGHT = 480
FPS = 30
TIMESTEP = 0.002  # 2ms physics step

# Warm natural wood palette (RGBA) so adjacent blocks are visually distinct.
WOOD_PALETTE = [
    (0.86, 0.71, 0.51, 1.0),  # light birch
    (0.79, 0.61, 0.40, 1.0),  # warm maple
    (0.89, 0.76, 0.57, 1.0),  # pale pine
    (0.74, 0.55, 0.35, 1.0),  # toasted oak
]
HIGHLIGHT_RGBA = (0.98, 0.76, 0.24, 1.0)  # golden amber for selected row
TARGET_PULL_RGBA = (0.96, 0.46, 0.22, 1.0)  # warm coral-orange for block being pulled


def block_id(row: int, slot: int) -> str:
    return f"r{row}_{SLOT_CODES[slot]}"


def initial_blocks() -> list[dict]:
    """Build a fresh 12-layer (36-block) tower resting on z = 0."""
    blocks: list[dict] = []
    pitch = BLOCK_W + BLOCK_GAP
    q_x = [1.0, 0.0, 0.0, 0.0]
    s45 = math.sqrt(0.5)
    q_y = [s45, 0.0, 0.0, s45]  # +90 deg around Z

    for row in range(1, NUM_ROWS + 1):
        z = (row - 0.5) * BLOCK_H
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
    out: list[dict] = []
    for item in raw_blocks:
        row = int(item["row"])
        slot = int(item["slot"])
        if not (1 <= row <= NUM_ROWS) or not (0 <= slot < SLOTS_PER_ROW):
            raise ValueError(f"Invalid block row/slot: row={row}, slot={slot}")
        pos = [float(v) for v in item["pos"]]
        quat = [float(v) for v in item["quat"]]
        if len(pos) != 3 or len(quat) != 4:
            raise ValueError(f"Invalid pose for block {item.get('id')}")
        q_norm = math.sqrt(sum(v * v for v in quat))
        if q_norm < 1e-8:
            quat = [1.0, 0.0, 0.0, 0.0]
        else:
            quat = [v / q_norm for v in quat]
        out.append({
            "id": str(item.get("id") or block_id(row, slot)),
            "row": row,
            "slot": slot,
            "pos": pos,
            "quat": quat,
        })
    return out


def wood_rgba(row: int, slot: int) -> tuple[float, float, float, float]:
    idx = (row * 3 + slot * 5) % len(WOOD_PALETTE)
    return WOOD_PALETTE[idx]


def build_spec(
    blocks: list[dict],
    selected_row: int | None = None,
    pull_block_id: str | None = None,
) -> mujoco.MjSpec:
    """Build the MuJoCo MjSpec for the tabletop, studio lighting, and all tower blocks."""
    spec = mujoco.MjSpec()
    spec.modelname = "jenga_tower"

    # Physics tuning (implicitfast, elliptic cones, tight contacts for rock-solid stacking)
    spec.option.timestep = TIMESTEP
    spec.option.gravity = [0.0, 0.0, -9.81]
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.solmix = mujoco.mjtSolMix.mjSOLMIX_SERIES
    spec.option.impratio = 10.0
    spec.option.fricmix = mujoco.mjtFricMix.mjFRICMIX_GEOMETRIC
    spec.option.iterations = 80
    spec.option.noslip_iterations = 6

    # Default geom contact parameters
    spec.default.geom.solref = [0.004, 1.0]
    spec.default.geom.solimp = [0.92, 0.98, 0.001, 0.5, 2.0]

    # Single visual configuration block
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.global_.fovy = 38.0
    spec.visual.quality.shadowsize = 2048
    spec.visual.headlight.ambient = [0.22, 0.21, 0.20]
    spec.visual.headlight.diffuse = [0.35, 0.34, 0.32]
    spec.visual.headlight.specular = [0.15, 0.15, 0.15]

    # Studio skybox & warm wooden tabletop textures
    sky_tex = spec.add_texture(
        name="studio_sky",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.17, 0.20, 0.26],
        rgb2=[0.09, 0.11, 0.15],
        width=256,
        height=256,
    )
    _ = sky_tex

    table_tex = spec.add_texture(
        name="table_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_CHECKER,
        rgb1=[0.30, 0.22, 0.16],
        rgb2=[0.27, 0.19, 0.14],
        width=512,
        height=512,
    )
    _ = table_tex
    table_mat = spec.add_material(name="table_mat")
    table_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "table_tex"
    table_mat.texrepeat = [10.0, 10.0]
    table_mat.reflectance = 0.06
    table_mat.shininess = 0.25
    table_mat.specular = 0.2

    mat_pad = spec.add_material(name="pad_mat", rgba=[0.19, 0.28, 0.24, 1.0])
    mat_pad.shininess = 0.1
    mat_pad.specular = 0.08

    # Studio 3-point lighting
    spec.worldbody.add_light(
        name="key_light",
        pos=[1.4, 1.1, 2.2],
        dir=[-0.5, -0.4, -0.8],
        diffuse=[0.85, 0.80, 0.72],
        specular=[0.35, 0.33, 0.30],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="fill_light",
        pos=[-1.5, 0.8, 1.5],
        dir=[0.6, -0.3, -0.6],
        diffuse=[0.32, 0.36, 0.44],
        specular=[0.10, 0.10, 0.12],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="rim_light",
        pos=[0.0, -1.8, 1.4],
        dir=[0.0, 0.7, -0.5],
        diffuse=[0.35, 0.30, 0.25],
        specular=[0.15, 0.12, 0.10],
        castshadow=False,
    )

    # Tabletop plane (z = 0)
    spec.worldbody.add_geom(
        name="table_plane",
        type=mujoco.mjtGeom.mjGEOM_PLANE,
        size=[3.0, 3.0, 0.05],
        material="table_mat",
        condim=4,
        friction=[0.55, 0.01, 0.001],
    )

    # Wood block default class
    wood_cls = spec.add_default("wood_block", spec.default)
    wood_cls.geom.type = mujoco.mjtGeom.mjGEOM_BOX
    wood_cls.geom.size = [BLOCK_L / 2.0, BLOCK_W / 2.0, BLOCK_H / 2.0]
    wood_cls.geom.density = BLOCK_DENSITY
    wood_cls.geom.condim = 4
    wood_cls.geom.friction = [0.36, 0.005, 0.0005]
    wood_cls.geom.solref = [0.004, 1.0]
    wood_cls.geom.solimp = [0.92, 0.98, 0.001, 0.5, 2.0]

    for blk in blocks:
        bid = blk["id"]
        row = blk["row"]
        slot = blk["slot"]
        body = spec.worldbody.add_body(
            name=bid,
            pos=blk["pos"],
            quat=blk["quat"],
        )
        body.add_freejoint(name=f"{bid}_jnt")

        if pull_block_id is not None and bid == pull_block_id:
            rgba = list(TARGET_PULL_RGBA)
        elif selected_row is not None and row == selected_row:
            rgba = list(HIGHLIGHT_RGBA)
        else:
            rgba = list(wood_rgba(row, slot))

        body.add_geom(
            wood_cls,
            name=f"{bid}_geom",
            rgba=rgba,
        )

    return spec


def make_camera(angle_deg: float, lookat_z: float = 0.36, distance: float = 1.55) -> mujoco.MjvCamera:
    cam = mujoco.MjvCamera()
    mujoco.mjv_defaultCamera(cam)
    cam.type = mujoco.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = [0.0, 0.0, lookat_z]
    cam.distance = distance
    cam.azimuth = float(angle_deg)
    cam.elevation = -17.0
    return cam


def project_point(renderer: mujoco.Renderer, world_pt: np.ndarray) -> tuple[float, float] | None:
    """Project a 3D world point to 2D pixel coordinates using MuJoCo's active GL camera."""
    gl_cam = renderer.scene.camera[0]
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
    aspect = WIDTH / float(HEIGHT)
    half_w = half_h * aspect
    center_y = (top + bottom) * 0.5

    u_ndc = (x_cam * near / z_cam) / half_w
    v_ndc = ((y_cam * near / z_cam) - center_y) / half_h

    px = (u_ndc * 0.5 + 0.5) * WIDTH
    py = (0.5 - v_ndc * 0.5) * HEIGHT
    return (px, py)


def load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "/System/Library/Fonts/Helvetica.ttc",
        "/System/Library/Fonts/SFNS.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ]
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size=size)
            except OSError:
                continue
    return ImageFont.load_default()


def annotate_preview(
    rgb: np.ndarray,
    renderer: mujoco.Renderer,
    blocks: list[dict],
    selected_row: int | None,
    angle_deg: float,
) -> Image.Image:
    """Draw crisp row-number pills along the right side of the tower and a subtle HUD."""
    img = Image.fromarray(rgb.copy()).convert("RGBA")
    overlay = Image.new("RGBA", img.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    font_num = load_font(13)
    font_hud = load_font(14)
    font_small = load_font(12)

    gl_cam = renderer.scene.camera[0]
    forward = np.array(gl_cam.forward, dtype=np.float64)
    up = np.array(gl_cam.up, dtype=np.float64)
    right = np.cross(forward, up)
    r_norm = np.linalg.norm(right)
    if r_norm > 1e-9:
        right /= r_norm
    else:
        right = np.array([1.0, 0.0, 0.0])

    # Project each row's side anchor to screen space for clean 1..12 labels
    present_rows = {b["row"] for b in blocks}
    for row in range(1, NUM_ROWS + 1):
        z = (row - 0.5) * BLOCK_H
        anchor_3d = right * (BLOCK_L * 0.72) + np.array([0.0, 0.0, z])
        pt = project_point(renderer, anchor_3d)
        if pt is None:
            continue
        px, py = pt
        px = max(24.0, min(WIDTH - 34.0, px))
        py = max(16.0, min(HEIGHT - 16.0, py))

        is_sel = selected_row is not None and row == selected_row
        is_top_locked = row > NUM_ROWS - 2

        label = str(row)
        bbox = draw.textbbox((0, 0), label, font=font_num)
        tw = bbox[2] - bbox[0]
        th = bbox[3] - bbox[1]
        pad_x = 7
        pad_y = 3
        rx0 = px - tw / 2 - pad_x
        ry0 = py - th / 2 - pad_y
        rx1 = px + tw / 2 + pad_x
        ry1 = py + th / 2 + pad_y

        if is_sel:
            fill = (245, 185, 45, 240)
            outline = (255, 242, 190, 255)
            text_color = (22, 18, 12, 255)
        elif is_top_locked:
            fill = (35, 40, 52, 175)
            outline = (95, 105, 125, 160)
            text_color = (155, 165, 185, 220)
        elif row in present_rows:
            fill = (24, 30, 42, 205)
            outline = (120, 138, 165, 200)
            text_color = (238, 242, 248, 255)
        else:
            continue

        # Subtle tick line pointing toward the tower
        draw.line([(rx0 - 12, py), (rx0 - 2, py)], fill=outline, width=2 if is_sel else 1)
        draw.rounded_rectangle([rx0, ry0, rx1, ry1], radius=6, fill=fill, outline=outline, width=2 if is_sel else 1)
        draw.text((px - tw / 2, py - th / 2 - 1), label, font=font_num, fill=text_color)

    # Top-left compact HUD badge showing angle and selected row slots
    hud_lines = [f"View: {int(round(angle_deg)) % 360}°"]
    if selected_row is not None:
        row_slots = {b["slot"] for b in blocks if b["row"] == selected_row}
        slot_str = " · ".join(
            name if idx in row_slots else "—"
            for idx, name in enumerate(("L", "C", "R"))
        )
        hud_lines.append(f"Row {selected_row}:  {slot_str}")

    pad = 10
    line_heights = []
    max_w = 0
    for i, line in enumerate(hud_lines):
        f = font_hud if i == 1 else font_small
        bb = draw.textbbox((0, 0), line, font=f)
        max_w = max(max_w, bb[2] - bb[0])
        line_heights.append(bb[3] - bb[1])

    box_w = max_w + pad * 2
    box_h = sum(line_heights) + pad * 2 + (4 if len(hud_lines) > 1 else 0)
    draw.rounded_rectangle(
        [12, 12, 12 + box_w, 12 + box_h],
        radius=8,
        fill=(18, 22, 32, 205),
        outline=(245, 185, 45, 200) if selected_row is not None else (110, 125, 150, 180),
        width=1,
    )
    cy = 12 + pad
    for i, line in enumerate(hud_lines):
        f = font_hud if i == 1 else font_small
        color = (255, 212, 96, 255) if i == 1 else (190, 204, 224, 240)
        draw.text((12 + pad, cy), line, font=f, fill=color)
        cy += line_heights[i] + 4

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


def detect_collapse(blocks_after: list[dict]) -> tuple[bool, int]:
    """Detect whether any remaining block has fallen out of the tower."""
    fell_count = 0
    rows_present = {blk["row"] for blk in blocks_after}
    max_row = max(rows_present, default=0)

    for blk in blocks_after:
        row = blk["row"]
        x, y, z = blk["pos"]
        expected_z = (row - 0.5) * BLOCK_H
        horiz_dist = math.hypot(x, y)

        # Check block tilt from horizontal using local Z axis rotated by quat
        local_z = np.array([0.0, 0.0, 1.0], dtype=np.float64)
        world_z = np.zeros(3, dtype=np.float64)
        mujoco.mju_rotVecQuat(world_z, local_z, np.array(blk["quat"], dtype=np.float64))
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


def run_preview(req: dict) -> dict:
    preview_png = req.get("preview_png")
    if not isinstance(preview_png, str) or not preview_png.strip():
        raise ValueError("Missing 'preview_png' path")

    angle_deg = float(req.get("angle_deg", 45.0))
    selected_row = req.get("selected_row")
    if selected_row is not None:
        selected_row = int(selected_row)

    blocks = normalize_blocks(req.get("blocks"))
    spec = build_spec(blocks, selected_row=selected_row)
    model = spec.compile()
    data = mujoco.MjData(model)
    mujoco.mj_forward(model, data)

    # Settle a fresh tower gently for 0.15s so initial contact state is exact
    if not req.get("blocks"):
        for _ in range(int(round(0.15 / TIMESTEP))):
            mujoco.mj_step(model, data)
        blocks = extract_blocks(data, blocks)

    cam = make_camera(angle_deg)
    with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
        renderer.update_scene(data, camera=cam)
        rgb = renderer.render()
        annotated = annotate_preview(rgb, renderer, blocks, selected_row, angle_deg)
        annotated.save(preview_png)

    return {
        "ok": True,
        "blocks": blocks,
        "preview_png": preview_png,
    }


def run_pull(req: dict) -> dict:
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
    t_row = int(target["row"])
    t_slot = int(target["slot"])
    t_id = block_id(t_row, t_slot)

    angle_deg = float(req.get("angle_deg", 45.0))
    selected_row = req.get("selected_row")
    if selected_row is not None:
        selected_row = int(selected_row)

    blocks = normalize_blocks(req.get("blocks"))
    if not any(b["id"] == t_id for b in blocks):
        raise ValueError(f"Target block {t_id!r} is not in the tower")

    spec = build_spec(blocks, selected_row=None, pull_block_id=t_id)
    model = spec.compile()
    data = mujoco.MjData(model)
    mujoco.mj_forward(model, data)

    # Determine pull direction along target block's local +X axis, oriented toward the camera
    target_body = data.body(t_id)
    local_x = np.array([1.0, 0.0, 0.0], dtype=np.float64)
    world_axis = np.zeros(3, dtype=np.float64)
    mujoco.mju_rotVecQuat(world_axis, local_x, target_body.xquat)
    world_axis[2] = 0.0
    norm = float(np.linalg.norm(world_axis))
    if norm < 1e-6:
        world_axis = np.array([1.0, 0.0, 0.0], dtype=np.float64)
    else:
        world_axis /= norm

    # Use MuJoCo's actual camera position so the block always pulls toward the viewer
    cam = make_camera(angle_deg)
    with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as probe_renderer:
        probe_renderer.update_scene(data, camera=cam)
        cam_pos = np.array(probe_renderer.scene.camera[0].pos, dtype=np.float64)
    to_cam = cam_pos - target_body.xpos
    to_cam[2] = 0.0
    if float(np.dot(world_axis, to_cam)) < 0.0:
        world_axis = -world_axis

    # Lateral unit vector perpendicular to pull direction
    lat_axis = np.array([-world_axis[1], world_axis[0], 0.0], dtype=np.float64)

    target_body_id = int(model.body(t_id).id)
    target_jnt_name = f"{t_id}_jnt"
    start_pos = target_body.xpos.copy()

    # Phase timing: 0.20s lead-in -> up to 1.65s pull -> 2.30s settle (total ~3.8-4.2s)
    lead_in_time = 0.20
    max_pull_time = 1.65
    settle_duration = 2.30
    clear_distance = BLOCK_L * 1.18  # clear of the 0.30m tower width

    pulled_clear = False
    clear_time: float | None = None
    total_sim_end = lead_in_time + max_pull_time + settle_duration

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

    saved_keyframe = False
    frame_idx = 0

    try:
        with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
            while True:
                target_time = frame_idx / float(FPS)
                if target_time > total_sim_end + 1e-9:
                    break

                while data.time < target_time - 1e-9:
                    mujoco.mj_step1(model, data)
                    data.xfrc_applied[target_body_id, :] = 0.0

                    t = float(data.time)
                    if not pulled_clear and t >= lead_in_time:
                        pull_elapsed = t - lead_in_time
                        cur_pos = target_body.xpos
                        disp = cur_pos - start_pos
                        dist_along = float(np.dot(disp, world_axis))

                        if dist_along >= clear_distance or pull_elapsed >= max_pull_time:
                            pulled_clear = True
                            clear_time = t
                            total_sim_end = min(total_sim_end, clear_time + settle_duration)
                            # Remove pulled block cleanly below tabletop so it no longer collides
                            data.joint(target_jnt_name).qpos[:3] = [0.0, 0.0, -10.0]
                            data.joint(target_jnt_name).qpos[3:7] = [1.0, 0.0, 0.0, 0.0]
                            data.joint(target_jnt_name).qvel[:] = 0.0
                        else:
                            # Smooth velocity-controlled pull force along the block's long axis
                            ramp = min(1.0, pull_elapsed / 0.25)
                            v_target = 0.34 * ramp
                            vel = data.joint(target_jnt_name).qvel[:3]
                            v_along = float(np.dot(vel, world_axis))
                            v_lat = float(np.dot(vel, lat_axis))

                            # Proportional pull force + gentle lateral stabilization (like fingers)
                            f_pull = max(0.0, min(90.0, 260.0 * (v_target - v_along)))
                            f_lat = max(-18.0, min(18.0, -40.0 * v_lat))

                            force_world = world_axis * f_pull + lat_axis * f_lat
                            data.xfrc_applied[target_body_id, 0:3] = force_world

                    elif pulled_clear:
                        # Keep removed block parked out of the scene
                        data.joint(target_jnt_name).qpos[:3] = [0.0, 0.0, -10.0]
                        data.joint(target_jnt_name).qvel[:] = 0.0

                    mujoco.mj_step2(model, data)

                # Gentle cinematic camera pan (+12 deg over the move)
                progress = min(1.0, target_time / max(0.5, total_sim_end))
                cam.azimuth = angle_deg + 14.0 * progress

                renderer.update_scene(data, camera=cam)
                rgb = renderer.render()

                # Capture a crisp mid-pull keyframe when block is ~halfway out
                if keyframe_png and not saved_keyframe and not pulled_clear:
                    disp = target_body.xpos - start_pos
                    if float(np.dot(disp, world_axis)) >= BLOCK_L * 0.45:
                        Image.fromarray(rgb.copy()).save(keyframe_png)
                        saved_keyframe = True

                assert proc.stdin is not None
                proc.stdin.write(rgb.tobytes())
                frame_idx += 1

            # If we didn't catch mid-pull keyframe (e.g. instant clear), save final frame
            if keyframe_png and not saved_keyframe:
                renderer.update_scene(data, camera=cam)
                Image.fromarray(renderer.render().copy()).save(keyframe_png)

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

    # Extract final state of remaining blocks and detect collapse
    blocks_after = extract_blocks(data, blocks, exclude_id=t_id)
    collapsed, fell_count = detect_collapse(blocks_after)

    # Render updated post-move labeled preview PNG at the requested angle_deg
    after_spec = build_spec(
        blocks_after,
        selected_row=None if collapsed else selected_row,
    )
    after_model = after_spec.compile()
    after_data = mujoco.MjData(after_model)
    mujoco.mj_forward(after_model, after_data)
    preview_cam = make_camera(angle_deg)
    with mujoco.Renderer(after_model, height=HEIGHT, width=WIDTH) as renderer:
        renderer.update_scene(after_data, camera=preview_cam)
        rgb = renderer.render()
        if collapsed:
            Image.fromarray(rgb.copy()).save(preview_png)
        else:
            annotated = annotate_preview(rgb, renderer, blocks_after, selected_row, angle_deg)
            annotated.save(preview_png)

    out = {
        "ok": True,
        "collapsed": collapsed,
        "fell_count": fell_count,
        "blocks": blocks_after,
        "video_path": output_mp4,
        "preview_png": preview_png,
    }
    if keyframe_png:
        out["keyframe_png"] = keyframe_png
    return out


def main() -> int:
    try:
        raw = sys.stdin.read()
        if not raw.strip():
            raise ValueError("Empty stdin; expected JSON payload")
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise ValueError("Expected a JSON object on stdin")

        mode = req.get("mode", "preview")
        if mode == "preview":
            result = run_preview(req)
        elif mode == "pull":
            result = run_pull(req)
        else:
            raise ValueError(f"Unknown mode {mode!r}; expected 'preview' or 'pull'")

        sys.stdout.write(json.dumps(result) + "\n")
        return 0
    except Exception as exc:  # noqa: BLE001
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
