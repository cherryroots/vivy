#!/usr/bin/env python3
"""Headless 3D MuJoCo Pachinko Parlor simulator, renderer, and arcade audio synthesizer for Vivy.

Reads a single JSON object from stdin:
  Preview mode:
    {
      "mode": "preview",
      "lane": 2,                # 0..=4 (Far Left .. Far Right)
      "power": "medium",        # "soft" | "medium" | "full"
      "output_png": "/path/to/preview.png"
    }

  Drop mode:
    {
      "mode": "drop",
      "lane": 2,
      "power": "medium",
      "num_balls": 30,          # 1..=50 (default 30)
      "players": null,          # optional list of player names (1 ball per player)
      "seed": null,             # optional RNG seed
      "output_mp4": "/path/to/pachinko.mp4",
      "keyframe_png": null      # optional PNG path for mid-action highlight frame
    }

Writes a single JSON object to stdout:
  Preview: {"ok": true, "image_path": "..."}
  Drop:    {"ok": true, "balls": [...], "total_points": ..., "video_path": "..."}
  Error:   {"ok": false, "error": "..."}
"""

import json
import math
import os
import random
import subprocess
import sys
import tempfile
import wave
from pathlib import Path

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import mujoco_gpu  # noqa: E402
import mujoco  # noqa: E402
import numpy as np  # noqa: E402
from PIL import Image, ImageDraw, ImageFont  # noqa: E402

WIDTH, HEIGHT = mujoco_gpu.gpu_size(480, 720, 720, 1080)
IS_OSMESA = mujoco_gpu.IS_OSMESA
FPS = mujoco_gpu.gpu_fps(24, 24)
TIMESTEP = 0.002
MAX_SIM_SECONDS = 9.5
HOLD_SECONDS = 1.0
BASE_POINTS = 100
DEFAULT_BALLS = 30
MAX_BALLS = 50

# Audio synthesis settings
AUDIO_SR = 44100

# Board dimensions in board-local coordinates (tall Japanese parlor proportions):
#   X: horizontal (-BOARD_W/2 .. +BOARD_W/2)
#   Y: depth (+Y is toward backboard, -Y is toward front glass/camera)
#   Z: along the board (-BOARD_H/2 bottom .. +BOARD_H/2 top)
BOARD_W = 1.24
BOARD_H = 2.08
BOARD_TILT_DEG = -11.0  # Tilts top of board away from camera so balls stay against backboard
BOARD_WORLD_POS = np.array([0.0, 0.0, 1.15], dtype=np.float64)

BALL_R = 0.021
BACKBOARD_SURFACE_Y = 0.028
GLASS_SURFACE_Y = -0.030

LANE_XS = [-0.44, -0.22, 0.0, 0.22, 0.44]
LANE_NAMES = ["Far Left", "Left", "Center", "Right", "Far Right"]

POWER_CONFIGS = {
    "soft": {
        "label": "Soft",
        "vz": -0.35,
        "vx_jitter": 0.26,
        "rgba": [0.16, 0.90, 0.48, 1.0],
        "rgb": (46, 224, 128),
    },
    "medium": {
        "label": "Medium",
        "vz": -1.10,
        "vx_jitter": 0.65,
        "rgba": [1.0, 0.82, 0.16, 1.0],
        "rgb": (255, 212, 54),
    },
    "full": {
        "label": "Max",
        "vz": -2.15,
        "vx_jitter": 1.20,
        "rgba": [1.0, 0.28, 0.24, 1.0],
        "rgb": (255, 82, 72),
    },
}

POCKETS = [
    {"multiplier": 0, "short": "0x", "label": "0x", "rgba": [0.24, 0.26, 0.32, 1.0], "pill": (72, 76, 90)},
    {"multiplier": 1, "short": "1x", "label": "1x", "rgba": [0.10, 0.36, 0.90, 1.0], "pill": (38, 118, 224)},
    {"multiplier": 2, "short": "2x", "label": "2x", "rgba": [0.08, 0.74, 0.40, 1.0], "pill": (28, 178, 118)},
    {"multiplier": 10, "short": "10x", "label": "10x JACKPOT", "rgba": [1.0, 0.78, 0.10, 1.0], "pill": (245, 182, 20)},
    {"multiplier": 2, "short": "2x", "label": "2x", "rgba": [0.08, 0.74, 0.40, 1.0], "pill": (28, 178, 118)},
    {"multiplier": 1, "short": "1x", "label": "1x", "rgba": [0.10, 0.36, 0.90, 1.0], "pill": (38, 118, 224)},
    {"multiplier": 0, "short": "0x", "label": "0x", "rgba": [0.24, 0.26, 0.32, 1.0], "pill": (72, 76, 90)},
]

# 3 motorized spinning pinwheels in a classic triangle parlor layout
PINWHEEL_CENTERS = [
    (-0.28, 0.24, 3.8, [0.98, 0.28, 0.26, 1.0]),   # Upper-left crimson
    (0.28, 0.24, -3.8, [0.14, 0.86, 1.00, 1.0]),   # Upper-right electric cyan
    (0.00, -0.22, 4.2, [1.00, 0.74, 0.18, 1.0]),   # Lower-center imperial gold
]

# 4 glowing neon bumper posts
BUMPER_POSTS = [
    (-0.24, 0.56, 0.040, [1.00, 0.18, 0.56, 1.0]),  # Upper-left hot pink
    (0.24, 0.56, 0.040, [1.00, 0.18, 0.56, 1.0]),   # Upper-right hot pink
    (-0.38, -0.26, 0.042, [0.16, 0.92, 0.98, 1.0]), # Lower-left electric cyan
    (0.38, -0.26, 0.042, [0.16, 0.92, 0.98, 1.0]),  # Lower-right electric cyan
]

POCKET_TOP_Z = -0.74
POCKET_FLOOR_Z = -1.02

_PARLOR_BACKBOARD_TEX_CACHE: np.ndarray | None = None


def generate_parlor_backboard_texture(width: int = 512, height: int = 768) -> np.ndarray:
    """Generate an ornate Japanese parlor backboard texture (crimson sunburst, geometric motif, gold trim, neon rim dots)."""
    global _PARLOR_BACKBOARD_TEX_CACHE
    if _PARLOR_BACKBOARD_TEX_CACHE is not None:
        return _PARLOR_BACKBOARD_TEX_CACHE

    yy, xx = np.mgrid[0:height, 0:width].astype(np.float32)
    u = xx / float(width - 1)
    v = yy / float(height - 1)

    # Radial sunburst centered slightly above mid-board
    cx, cy = 0.5, 0.44
    dx = (u - cx) * (width / float(height))
    dy = v - cy
    dist = np.sqrt(dx * dx + dy * dy)
    angle = np.arctan2(dy, dx)

    # Rich deep crimson/burgundy radial vignette + 24 soft sunburst rays
    vignette = np.clip(1.0 - dist * 1.18, 0.0, 1.0)
    rays = 0.5 + 0.5 * np.cos(24.0 * angle)
    ray_strength = np.clip(dist * 3.2, 0.0, 1.0) * (0.35 + 0.65 * vignette)

    base_r = 46.0 + 94.0 * vignette + 36.0 * rays * ray_strength
    base_g = 7.0 + 18.0 * vignette + 10.0 * rays * ray_strength
    base_b = 20.0 + 24.0 * vignette + 12.0 * rays * ray_strength

    # Subtle geometric Japanese parlor diamond / wave lattice motif
    cell = 32.0
    gx = np.abs((xx % cell) - cell * 0.5) / (cell * 0.5)
    gy = np.abs((yy % cell) - cell * 0.5) / (cell * 0.5)
    diamond_edge = np.exp(-((gx + gy - 0.88) / 0.085) ** 2)
    wave_rings = 0.5 + 0.5 * np.cos(dist * 58.0)
    motif = 0.55 * diamond_edge + 0.22 * wave_rings * np.clip(1.0 - dist * 1.4, 0.0, 1.0)

    base_r = np.clip(base_r + motif * 28.0, 0.0, 255.0)
    base_g = np.clip(base_g + motif * 16.0, 0.0, 255.0)
    base_b = np.clip(base_b + motif * 10.0, 0.0, 255.0)

    rgb = np.stack([base_r, base_g, base_b], axis=-1).astype(np.uint8)
    img = Image.fromarray(rgb, mode="RGB").convert("RGBA")
    overlay = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    # Central parlor gold medallion rings
    mcx, mcy = int(cx * width), int(cy * height)
    for rad, col, w in [
        (145, (238, 190, 74, 65), 2),
        (136, (255, 224, 128, 45), 1),
        (82, (242, 196, 82, 80), 2),
    ]:
        draw.ellipse([mcx - rad, mcy - rad, mcx + rad, mcy + rad], outline=col, width=w)

    # Ornate warm gold double border frame + corner flourishes
    gold_outer = (232, 184, 66, 220)
    gold_inner = (255, 224, 124, 170)
    draw.rectangle([10, 10, width - 11, height - 11], outline=gold_outer, width=3)
    draw.rectangle([28, 22, width - 29, height - 23], outline=gold_inner, width=2)
    draw.rectangle([34, 28, width - 35, height - 29], outline=(210, 152, 48, 95), width=1)

    for corner_x in (28, width - 29):
        for corner_y in (22, height - 23):
            draw.polygon(
                [
                    (corner_x, corner_y - 10),
                    (corner_x + 10, corner_y),
                    (corner_x, corner_y + 10),
                    (corner_x - 10, corner_y),
                ],
                fill=(248, 204, 86, 210),
                outline=(255, 242, 180, 240),
            )

    # Glowing neon arcade rim dots along left and right edges
    rim_colors = [
        (255, 212, 68),   # warm gold
        (255, 62, 152),   # neon hot pink
        (46, 232, 255),   # electric cyan
    ]
    num_dots = 24
    for i in range(num_dots):
        dy_pos = int(42 + i * (height - 84) / float(num_dots - 1))
        r_c, g_c, b_c = rim_colors[i % len(rim_colors)]
        for dx_pos in (19, width - 20):
            draw.ellipse(
                [dx_pos - 9, dy_pos - 9, dx_pos + 9, dy_pos + 9],
                fill=(r_c, g_c, b_c, 55),
            )
            draw.ellipse(
                [dx_pos - 5, dy_pos - 5, dx_pos + 5, dy_pos + 5],
                fill=(r_c, g_c, b_c, 195),
            )
            draw.ellipse(
                [dx_pos - 2, dy_pos - 2, dx_pos + 2, dy_pos + 2],
                fill=(255, 252, 238, 255),
            )

    out = Image.alpha_composite(img, overlay).convert("RGB")
    _PARLOR_BACKBOARD_TEX_CACHE = np.ascontiguousarray(np.asarray(out, dtype=np.uint8))
    return _PARLOR_BACKBOARD_TEX_CACHE


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    return mujoco_gpu.load_font(size, bold=bold)


def board_rot_matrix() -> np.ndarray:
    rad = math.radians(BOARD_TILT_DEG)
    c, s = math.cos(rad), math.sin(rad)
    return np.array(
        [
            [1.0, 0.0, 0.0],
            [0.0, c, -s],
            [0.0, s, c],
        ],
        dtype=np.float64,
    )


def local_to_world(local_xyz: list[float] | np.ndarray) -> np.ndarray:
    return BOARD_WORLD_POS + board_rot_matrix() @ np.asarray(local_xyz, dtype=np.float64)


def world_to_local(world_xyz: np.ndarray) -> np.ndarray:
    return board_rot_matrix().T @ (np.asarray(world_xyz, dtype=np.float64) - BOARD_WORLD_POS)


def generate_peg_positions() -> list[tuple[float, float]]:
    """Generate 12 staggered rows of dense brass nail pegs (~95-105 pins), clear of pinwheels & bumpers."""
    pegs: list[tuple[float, float]] = []
    row_zs = [0.78, 0.65, 0.52, 0.39, 0.26, 0.13, 0.00, -0.13, -0.26, -0.39, -0.52, -0.63]
    even_xs = [-0.52, -0.416, -0.312, -0.208, -0.104, 0.0, 0.104, 0.208, 0.312, 0.416, 0.52]
    odd_xs = [-0.468, -0.364, -0.260, -0.156, -0.052, 0.052, 0.156, 0.260, 0.364, 0.468]
    for row_idx, z in enumerate(row_zs):
        xs = even_xs if row_idx % 2 == 0 else odd_xs
        for x in xs:
            too_close = False
            for px, pz, _vel, _rgba in PINWHEEL_CENTERS:
                if math.hypot(x - px, z - pz) < 0.145:
                    too_close = True
                    break
            if not too_close:
                for bx, bz, br, _ in BUMPER_POSTS:
                    if math.hypot(x - bx, z - bz) < br + 0.068:
                        too_close = True
                        break
            if not too_close:
                pegs.append((round(x, 4), round(z, 4)))
    return pegs


def build_spec(
    mode: str,
    lane: int,
    power: str,
    ball_specs: list[dict],
) -> mujoco.MjSpec:
    spec = mujoco.MjSpec()
    spec.modelname = "vivy_pachinko_deluxe"
    spec.compiler.degree = True

    # Physics options: implicitfast with lively elastic steel-on-brass contacts
    spec.option.timestep = TIMESTEP
    spec.option.gravity = [0.0, 0.0, -9.81]
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.impratio = 5.0

    # Visual / offscreen settings (480x720 portrait, 4x MSAA + crisp 2048 shadows)
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.quality.offsamples = 0 if IS_OSMESA else 4
    spec.visual.quality.shadowsize = 1024 if IS_OSMESA else 2048
    spec.visual.headlight.ambient = [0.22, 0.20, 0.26]
    spec.visual.headlight.diffuse = [0.38, 0.37, 0.42]
    spec.visual.headlight.specular = [0.26, 0.26, 0.28]

    # Textures & materials
    spec.add_texture(
        name="sky_tex",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.09, 0.05, 0.17],
        rgb2=[0.015, 0.01, 0.035],
        width=256,
        height=256,
    )

    backboard_arr = generate_parlor_backboard_texture(512, 768)
    spec.add_texture(
        name="parlor_backboard_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_NONE,
        width=int(backboard_arr.shape[1]),
        height=int(backboard_arr.shape[0]),
        nchannel=3,
        data=backboard_arr.ravel(),
    )
    backboard_mat = spec.add_material(
        name="backboard_mat",
        texuniform=False,
        specular=0.15,
        shininess=0.35,
    )
    backboard_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "parlor_backboard_tex"
    backboard_mat.texrepeat = [1, 1]

    spec.add_material(name="brass_mat", rgba=[0.98, 0.80, 0.28, 1.0], specular=0.85, shininess=0.75)
    spec.add_material(name="gold_trim_mat", rgba=[1.00, 0.82, 0.24, 1.0], specular=0.92, shininess=0.85)
    spec.add_material(name="cabinet_mat", rgba=[0.09, 0.04, 0.08, 1.0], specular=0.55, shininess=0.60)
    spec.add_material(
        name="chrome_ball_mat",
        rgba=[0.93, 0.96, 1.00, 1.0],
        specular=0.95,
        shininess=0.9,
        reflectance=0.15,
    )
    spec.add_material(
        name="gold_ball_mat",
        rgba=[1.00, 0.83, 0.24, 1.0],
        specular=0.95,
        shininess=0.9,
        reflectance=0.15,
    )

    # Balanced 3-point parlor lighting (warm key + cool fill + gentle specular highlight)
    spec.worldbody.add_light(
        name="key_light",
        pos=[0.4, -2.3, 2.9],
        dir=[-0.12, 0.62, -0.78],
        diffuse=[0.94, 0.86, 0.78],
        specular=[0.88, 0.84, 0.76],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="fill_light",
        pos=[-2.1, -2.0, 1.3],
        dir=[0.62, 0.62, -0.18],
        diffuse=[0.30, 0.44, 0.66],
        specular=[0.22, 0.30, 0.44],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="spec_highlight",
        pos=[1.8, -1.9, 2.2],
        dir=[-0.55, 0.58, -0.42],
        diffuse=[0.26, 0.24, 0.28],
        specular=[0.52, 0.48, 0.42],
        castshadow=False,
    )

    # Portrait front camera framing the entire tall parlor cabinet
    cam_pos = np.array([0.0, -3.12, 1.24], dtype=np.float64)
    cam_target = np.array([0.0, 0.0, 1.13], dtype=np.float64)
    forward = cam_target - cam_pos
    forward /= np.linalg.norm(forward)
    right = np.cross(forward, np.array([0.0, 0.0, 1.0]))
    right /= np.linalg.norm(right)
    up = np.cross(right, forward)
    spec.worldbody.add_camera(
        name="main",
        pos=cam_pos.tolist(),
        xyaxes=[
            float(right[0]),
            float(right[1]),
            float(right[2]),
            float(up[0]),
            float(up[1]),
            float(up[2]),
        ],
        fovy=42.0,
    )

    # Tilted Pachinko cabinet body (static, child of worldbody)
    board = spec.worldbody.add_body(
        name="board_frame",
        pos=BOARD_WORLD_POS.tolist(),
        euler=[BOARD_TILT_DEG, 0.0, 0.0],
    )

    # Backboard (thick box so fast balls never tunnel)
    board.add_geom(
        name="backboard",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, BACKBOARD_SURFACE_Y + 0.040, 0.0],
        size=[BOARD_W / 2.0 + 0.04, 0.040, BOARD_H / 2.0 + 0.04],
        material="backboard_mat",
        friction=[0.06, 0.004, 0.001],
        solref=[0.009, 0.90],
    )

    # Invisible collision-only front glass barrier (group=2 hidden during render)
    board.add_geom(
        name="front_glass",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, GLASS_SURFACE_Y - 0.040, 0.0],
        size=[BOARD_W / 2.0 + 0.06, 0.040, BOARD_H / 2.0 + 0.14],
        rgba=[0.85, 0.95, 1.0, 0.08],
        group=2,
        friction=[0.02, 0.002, 0.0005],
        solref=[0.009, 0.88],
    )

    # Outer Japanese arcade cabinet frame + gleaming gold trim
    frame_half_d = 0.050
    frame_y = 0.010
    wall_t = 0.046
    for side, sx in [("left", -(BOARD_W / 2.0 + wall_t)), ("right", BOARD_W / 2.0 + wall_t)]:
        board.add_geom(
            name=f"wall_{side}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[sx, frame_y, 0.0],
            size=[wall_t, frame_half_d, BOARD_H / 2.0 + 0.06],
            material="cabinet_mat",
            friction=[0.07, 0.005, 0.001],
            solref=[0.008, 0.45],
        )
        trim_x = -(BOARD_W / 2.0 + 0.008) if side == "left" else (BOARD_W / 2.0 + 0.008)
        board.add_geom(
            name=f"trim_{side}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[trim_x, -0.036, 0.0],
            size=[0.012, 0.008, BOARD_H / 2.0 + 0.04],
            material="gold_trim_mat",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Top & bottom cabinet headers
    board.add_geom(
        name="wall_top",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, frame_y, BOARD_H / 2.0 + 0.055],
        size=[BOARD_W / 2.0 + wall_t * 2.0, frame_half_d, 0.045],
        material="cabinet_mat",
        solref=[0.006, 0.80],
    )
    board.add_geom(
        name="trim_top",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -0.036, BOARD_H / 2.0 + 0.025],
        size=[BOARD_W / 2.0 + 0.02, 0.008, 0.012],
        material="gold_trim_mat",
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    board.add_geom(
        name="wall_bottom",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, frame_y, POCKET_FLOOR_Z - 0.045],
        size=[BOARD_W / 2.0 + wall_t * 2.0, frame_half_d, 0.045],
        material="cabinet_mat",
        friction=[0.45, 0.02, 0.005],
        solref=[0.006, 0.90],
    )

    # Side deflector kickers / rails along left & right walls
    for side, sx, tilt_y in [
        ("left", -BOARD_W / 2.0 + 0.014, 24.0),
        ("right", BOARD_W / 2.0 - 0.014, -24.0),
    ]:
        for idx, wz in enumerate([0.66, 0.34, 0.02, -0.30, -0.58]):
            board.add_geom(
                name=f"wedge_{side}_{idx}",
                type=mujoco.mjtGeom.mjGEOM_BOX,
                pos=[sx, 0.0, wz],
                euler=[0.0, tilt_y, 0.0],
                size=[0.018, 0.029, 0.050],
                material="brass_mat",
                solref=[0.008, 0.35],
            )

    # Classic angled top-corner parlor guide rails
    for side, sx, tilt_y in [
        ("left", -BOARD_W / 2.0 + 0.065, 38.0),
        ("right", BOARD_W / 2.0 - 0.065, -38.0),
    ]:
        board.add_geom(
            name=f"top_rail_{side}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[sx, 0.0, BOARD_H / 2.0 - 0.055],
            euler=[0.0, tilt_y, 0.0],
            size=[0.014, 0.029, 0.105],
            material="gold_trim_mat",
            solref=[0.008, 0.38],
        )

    # Dense staggered brass nail pegs (12 rows, ~95-105 pins)
    cyl_y_quat = [0.70710678, 0.70710678, 0.0, 0.0]
    peg_positions = generate_peg_positions()
    for idx, (px, pz) in enumerate(peg_positions):
        board.add_geom(
            name=f"peg_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[px, 0.0, pz],
            quat=cyl_y_quat,
            size=[0.0095, 0.029],
            material="brass_mat",
            friction=[0.05, 0.004, 0.001],
            solref=[0.008, 0.36],
        )

    # 4 Glowing neon arcade bumper posts
    for idx, (bx, bz, br, brgba) in enumerate(BUMPER_POSTS):
        board.add_geom(
            name=f"bumper_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[bx, 0.0, bz],
            quat=cyl_y_quat,
            size=[br, 0.029],
            rgba=brgba,
            friction=[0.04, 0.004, 0.001],
            solref=[0.007, 0.24],
        )
        # Bright glowing white-gold center cap
        board.add_geom(
            name=f"bumper_cap_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[bx, -0.028, bz],
            quat=cyl_y_quat,
            size=[br * 0.54, 0.004],
            rgba=[1.0, 0.97, 0.86, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # 3 Motorized spinning pinwheels
    for idx, (wx, wz, _vel, paddle_rgba) in enumerate(PINWHEEL_CENTERS):
        pw = board.add_body(name=f"pinwheel_{idx}", pos=[wx, 0.0, wz])
        pw.add_joint(
            name=f"pinwheel_jnt_{idx}",
            type=mujoco.mjtJoint.mjJNT_HINGE,
            axis=[0.0, 1.0, 0.0],
            damping=0.03,
            armature=0.010,
        )
        pw.add_geom(
            name=f"pinwheel_hub_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, 0.0],
            quat=cyl_y_quat,
            size=[0.022, 0.028],
            material="gold_trim_mat",
            solref=[0.008, 0.45],
        )
        pw.add_geom(
            name=f"pinwheel_bar_a_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.0],
            size=[0.098, 0.025, 0.0085],
            rgba=paddle_rgba,
            friction=[0.10, 0.005, 0.001],
            solref=[0.008, 0.45],
        )
        pw.add_geom(
            name=f"pinwheel_bar_b_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.0],
            size=[0.0085, 0.025, 0.098],
            rgba=paddle_rgba,
            friction=[0.10, 0.005, 0.001],
            solref=[0.008, 0.45],
        )
        act = spec.add_actuator(
            name=f"pinwheel_motor_{idx}",
            target=f"pinwheel_jnt_{idx}",
            trntype=mujoco.mjtTrn.mjTRN_JOINT,
        )
        act.set_to_velocity(kv=1.8)

    # 7 Luminous multiplier pockets at the bottom
    pocket_w = BOARD_W / len(POCKETS)
    pocket_h = POCKET_TOP_Z - POCKET_FLOOR_Z
    pocket_center_z = (POCKET_TOP_Z + POCKET_FLOOR_Z) / 2.0

    for idx, pocket in enumerate(POCKETS):
        px = -BOARD_W / 2.0 + (idx + 0.5) * pocket_w
        board.add_geom(
            name=f"pocket_back_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px, BACKBOARD_SURFACE_Y - 0.002, pocket_center_z],
            size=[pocket_w * 0.45, 0.003, pocket_h * 0.47],
            rgba=pocket["rgba"],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        board.add_geom(
            name=f"pocket_floor_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px, 0.0, POCKET_FLOOR_Z + 0.004],
            size=[pocket_w * 0.46, 0.026, 0.004],
            rgba=pocket["rgba"],
            friction=[0.55, 0.02, 0.005],
            solref=[0.008, 0.92],
        )

    # 6 Pocket divider walls with rounded brass caps
    for i in range(1, len(POCKETS)):
        dx = -BOARD_W / 2.0 + i * pocket_w
        is_jackpot_edge = i in (3, 4)
        div_rgba = [1.0, 0.82, 0.22, 1.0] if is_jackpot_edge else [0.82, 0.68, 0.30, 1.0]
        board.add_geom(
            name=f"divider_{i}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[dx, 0.0, pocket_center_z],
            size=[0.0065, 0.029, pocket_h / 2.0],
            rgba=div_rgba,
            friction=[0.12, 0.005, 0.001],
            solref=[0.008, 0.45],
        )
        board.add_geom(
            name=f"divider_cap_{i}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[dx, 0.0, POCKET_TOP_Z],
            quat=cyl_y_quat,
            size=[0.0085, 0.029],
            material="brass_mat",
            solref=[0.008, 0.36],
        )

    # Lane markers along the top rail
    power_cfg = POWER_CONFIGS[power]
    for idx, lx in enumerate(LANE_XS):
        active = idx == lane
        board.add_geom(
            name=f"lane_dot_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[lx, -0.032, BOARD_H / 2.0 + 0.025],
            quat=cyl_y_quat,
            size=[0.017 if active else 0.010, 0.006],
            rgba=power_cfg["rgba"] if active else [0.42, 0.38, 0.34, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Preview mode: bright launch indicator arrow + hovering chrome preview ball
    if mode == "preview":
        lx = LANE_XS[lane]
        arrow_rgba = power_cfg["rgba"]
        board.add_geom(
            name="launch_arrow_shaft",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx, -0.008, 0.97],
            size=[0.014, 0.012, 0.044],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        board.add_geom(
            name="launch_arrow_left",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx - 0.019, -0.008, 0.922],
            euler=[0.0, 42.0, 0.0],
            size=[0.033, 0.012, 0.012],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        board.add_geom(
            name="launch_arrow_right",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx + 0.019, -0.008, 0.922],
            euler=[0.0, -42.0, 0.0],
            size=[0.033, 0.012, 0.012],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        board.add_geom(
            name="preview_ball",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            pos=[lx, 0.001, 0.865],
            size=[BALL_R],
            material="chrome_ball_mat",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Drop mode: dynamic freejoint chrome & gold steel pachinko balls
    for b in ball_specs:
        idx = b["index"]
        # Spawn unlaunched balls far behind the cabinet in an isolated staging rack
        wpos = b["park_world_pos"]
        ball_body = spec.worldbody.add_body(name=f"ball_{idx}", pos=wpos)
        ball_body.add_freejoint(name=f"ball_jnt_{idx}")
        ball_body.add_geom(
            name=f"ball_geom_{idx}",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            size=[BALL_R],
            material=b["material"],
            density=7800.0,  # Steel pachinko ball
            friction=[0.05, 0.004, 0.001],
            solref=[0.008, 0.38],
        )

    return spec


def project_world_point(
    model: mujoco.MjModel,
    data: mujoco.MjData,
    cam_name: str,
    world_pt: np.ndarray,
) -> tuple[float, float] | None:
    """Project a 3D world point to 2D image pixels for the named MuJoCo camera."""
    cam_data = data.camera(cam_name)
    cam_pos = cam_data.xpos
    cam_mat = cam_data.xmat.reshape(3, 3)
    rel = world_pt - cam_pos
    cam_coords = cam_mat.T @ rel
    z_depth = -float(cam_coords[2])
    if z_depth <= 1e-4:
        return None
    fovy = math.radians(float(model.camera(cam_name).fovy[0]))
    fy = (HEIGHT / 2.0) / math.tan(fovy / 2.0)
    u = WIDTH / 2.0 + (float(cam_coords[0]) / z_depth) * fy
    v = HEIGHT / 2.0 - (float(cam_coords[1]) / z_depth) * fy
    return (u, v)


def compute_pocket_screen_anchors(model: mujoco.MjModel, data: mujoco.MjData) -> list[tuple[int, int]]:
    pocket_w = BOARD_W / len(POCKETS)
    anchors: list[tuple[int, int]] = []
    for idx in range(len(POCKETS)):
        px = -BOARD_W / 2.0 + (idx + 0.5) * pocket_w
        wpt = local_to_world([px, -0.040, POCKET_FLOOR_Z - 0.048])
        proj = project_world_point(model, data, "main", wpt)
        if proj is None:
            anchors.append((int(WIDTH * (idx + 0.5) / len(POCKETS)), HEIGHT - 32))
        else:
            anchors.append((int(round(proj[0])), int(round(proj[1]))))
    return anchors


def draw_pocket_labels(
    img: Image.Image,
    anchors: list[tuple[int, int]],
    font_sm: ImageFont.ImageFont,
    font_xs: ImageFont.ImageFont,
    lit_pockets: set[int] | None = None,
) -> None:
    draw = ImageDraw.Draw(img, "RGBA")
    lit = lit_pockets or set()
    scale = WIDTH / 480.0
    for idx, (cx, cy) in enumerate(anchors):
        pocket = POCKETS[idx]
        is_jackpot = pocket["multiplier"] == 10
        is_lit = idx in lit
        text = pocket["short"]
        pill_w = int(round((66 if is_jackpot else 50) * scale))
        pill_h = int(round((30 if is_jackpot else 27) * scale))
        x0 = max(3, min(WIDTH - pill_w - 3, cx - pill_w // 2))
        y0 = max(4, min(HEIGHT - pill_h - int(round(22 * scale)), cy - pill_h // 2 - 2))
        r, g, b = pocket["pill"]
        fill = (min(255, r + 48), min(255, g + 48), min(255, b + 48), 248) if is_lit else (r, g, b, 236)
        outline = (255, 246, 172, 255) if (is_jackpot or is_lit) else (255, 255, 255, 190)
        draw.rounded_rectangle(
            [x0, y0, x0 + pill_w, y0 + pill_h],
            radius=int(round(8 * scale)),
            fill=fill,
            outline=outline,
            width=max(2, int(round((2.5 if (is_jackpot or is_lit) else 1.5) * scale))),
        )
        bbox = draw.textbbox((0, 0), text, font=font_sm)
        tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
        tx = x0 + (pill_w - tw) / 2 - bbox[0]
        ty = y0 + (pill_h - th) / 2 - bbox[1]
        text_color = (24, 14, 2, 255) if is_jackpot else (255, 255, 255, 255)
        draw.text((tx, ty), text, font=font_sm, fill=text_color)

        if is_jackpot:
            jp_text = "JACKPOT"
            jbox = draw.textbbox((0, 0), jp_text, font=font_xs)
            jw = jbox[2] - jbox[0]
            jx = cx - jw / 2 - jbox[0]
            jy = y0 + pill_h + int(round(3 * scale)) - jbox[1]
            draw.text((jx + 2, jy + 2), jp_text, font=font_xs, fill=(0, 0, 0, 240))
            draw.text((jx, jy), jp_text, font=font_xs, fill=(255, 226, 74, 255))


def draw_preview_hud(
    img: Image.Image,
    lane: int,
    power: str,
    anchors: list[tuple[int, int]],
    fonts: dict,
) -> Image.Image:
    draw = ImageDraw.Draw(img, "RGBA")
    scale = WIDTH / 480.0
    bar_h = int(round(52 * scale))
    pad_x = int(round(14 * scale))
    draw.rectangle([0, 0, WIDTH, bar_h], fill=(12, 8, 22, 226))
    draw.line([(0, bar_h), (WIDTH, bar_h)], fill=(245, 194, 58, 205), width=max(2, int(round(2.5 * scale))))

    tbox = draw.textbbox((0, 0), "PACHINKO", font=fonts["title"])
    th = tbox[3] - tbox[1]
    draw.text((pad_x, (bar_h - th) / 2 - tbox[1]), "PACHINKO", font=fonts["title"], fill=(255, 214, 78, 255))

    power_cfg = POWER_CONFIGS[power]
    info = f"{LANE_NAMES[lane]}  •  {power_cfg['label']}"
    bbox = draw.textbbox((0, 0), info, font=fonts["hud"])
    iw, ih = bbox[2] - bbox[0], bbox[3] - bbox[1]
    draw.text((WIDTH - iw - pad_x, (bar_h - ih) / 2 - bbox[1]), info, font=fonts["hud"], fill=(240, 242, 252, 255))

    draw_pocket_labels(img, anchors, fonts["pill"], fonts["tiny"])
    return img


def draw_drop_hud(
    img: Image.Image,
    anchors: list[tuple[int, int]],
    settled_pockets: dict[int, int],
    total_points: int,
    num_balls: int,
    is_final_hold: bool,
    jackpot_count: int,
    jackpot_flash_frames: int,
    fonts: dict,
) -> Image.Image:
    draw = ImageDraw.Draw(img, "RGBA")
    scale = WIDTH / 480.0
    bar_h = int(round(52 * scale))
    pad_x_bar = int(round(14 * scale))
    draw.rectangle([0, 0, WIDTH, bar_h], fill=(12, 8, 22, 228))
    draw.line([(0, bar_h), (WIDTH, bar_h)], fill=(245, 194, 58, 215), width=max(2, int(round(2.5 * scale))))

    tbox = draw.textbbox((0, 0), "PACHINKO", font=fonts["title"])
    th = tbox[3] - tbox[1]
    draw.text((pad_x_bar, (bar_h - th) / 2 - tbox[1]), "PACHINKO", font=fonts["title"], fill=(255, 214, 78, 255))

    settled_count = len(settled_pockets)
    status = f"{settled_count}/{num_balls}  •  {total_points:,} pts"
    bbox = draw.textbbox((0, 0), status, font=fonts["hud"])
    sw, sh = bbox[2] - bbox[0], bbox[3] - bbox[1]
    draw.text((WIDTH - sw - pad_x_bar, (bar_h - sh) / 2 - bbox[1]), status, font=fonts["hud"], fill=(245, 248, 255, 255))

    draw_pocket_labels(img, anchors, fonts["pill"], fonts["tiny"], set(settled_pockets.values()))

    hit_jackpot = jackpot_count > 0
    show_flash = jackpot_flash_frames > 0 and not is_final_hold

    if show_flash:
        pulse = (jackpot_flash_frames // 3) % 2 == 0
        banner = "★ JACKPOT! ★" if jackpot_count <= 1 else f"★ JACKPOT! ×{jackpot_count} ★"
        bb = draw.textbbox((0, 0), banner, font=fonts["banner"])
        bw, bh = bb[2] - bb[0], bb[3] - bb[1]
        pad_x, pad_y = int(round(24 * scale)), int(round(12 * scale))
        bx0 = (WIDTH - bw) / 2 - pad_x
        by0 = bar_h + int(round(14 * scale))
        bx1 = (WIDTH + bw) / 2 + pad_x
        by1 = by0 + bh + pad_y * 2
        fill = (255, 196, 28, 248) if pulse else (240, 152, 16, 236)
        outline = (255, 255, 220, 255) if pulse else (255, 232, 128, 255)
        draw.rounded_rectangle([bx0 - 4, by0 - 4, bx1 + 4, by1 + 4], radius=int(round(15 * scale)), outline=(255, 214, 60, 150), width=4)
        draw.rounded_rectangle([bx0, by0, bx1, by1], radius=int(round(12 * scale)), fill=fill, outline=outline, width=3)
        draw.text((bx0 + pad_x - bb[0], by0 + pad_y - bb[1]), banner, font=fonts["banner"], fill=(26, 12, 2, 255))
    elif is_final_hold:
        if hit_jackpot:
            banner = f"★ JACKPOT! ×{jackpot_count} ★" if jackpot_count > 1 else "★ JACKPOT! ★"
        else:
            banner = f"TOTAL: {total_points:,} PTS"
        bb = draw.textbbox((0, 0), banner, font=fonts["banner"])
        bw, bh = bb[2] - bb[0], bb[3] - bb[1]
        pad_x, pad_y = int(round(24 * scale)), int(round(12 * scale))
        bx0 = (WIDTH - bw) / 2 - pad_x
        by0 = bar_h + int(round(14 * scale))
        bx1 = (WIDTH + bw) / 2 + pad_x
        by1 = by0 + bh + pad_y * 2
        fill = (248, 184, 20, 244) if hit_jackpot else (20, 16, 36, 236)
        outline = (255, 250, 196, 255) if hit_jackpot else (245, 194, 58, 235)
        text_col = (26, 14, 2, 255) if hit_jackpot else (255, 230, 120, 255)
        draw.rounded_rectangle([bx0, by0, bx1, by1], radius=int(round(12 * scale)), fill=fill, outline=outline, width=3)
        draw.text((bx0 + pad_x - bb[0], by0 + pad_y - bb[1]), banner, font=fonts["banner"], fill=text_col)

    return img


def pocket_index_for_x(local_x: float) -> int:
    pocket_w = BOARD_W / len(POCKETS)
    raw = int(math.floor((local_x + BOARD_W / 2.0) / pocket_w))
    return max(0, min(len(POCKETS) - 1, raw))


def synthesize_audio_wav(
    events: list[tuple[float, str, float, float]],
    duration_s: float,
    wav_path: str,
    seed: int = 42,
) -> None:
    """Synthesize a crisp 44.1 kHz stereo WAV track from contact/scoring events in pure numpy."""
    total_samples = max(1, int(math.ceil(duration_s * AUDIO_SR)))
    buf = np.zeros((total_samples, 2), dtype=np.float32)
    rng = np.random.default_rng(seed)

    def mix_mono(start_idx: int, mono: np.ndarray, pan: float) -> None:
        if start_idx >= total_samples or mono.size == 0:
            return
        end_idx = min(total_samples, start_idx + mono.size)
        seg = mono[: end_idx - start_idx]
        # Constant-power stereo pan (-1.0 left .. +1.0 right)
        p = max(-0.85, min(0.85, pan))
        angle = (p + 1.0) * (math.pi * 0.25)
        buf[start_idx:end_idx, 0] += seg * math.cos(angle)
        buf[start_idx:end_idx, 1] += seg * math.sin(angle)

    for time_s, kind, intensity, pan in events:
        if time_s < 0.0 or time_s >= duration_s:
            continue
        start = int(time_s * AUDIO_SR)
        amp = float(max(0.15, min(1.0, intensity)))

        if kind == "peg":
            # Bright metallic brass nail clink/tink (2.6 - 4.4 kHz bell partials, ~25ms decay)
            dur = 0.036
            n = int(dur * AUDIO_SR)
            t = np.arange(n, dtype=np.float32) / AUDIO_SR
            f0 = float(rng.uniform(2650.0, 4350.0))
            env = np.exp(-t / 0.0085) * np.minimum(1.0, t / 0.0008)
            wave_sig = (
                0.62 * np.sin(2.0 * math.pi * f0 * t)
                + 0.28 * np.sin(2.0 * math.pi * (f0 * 1.53) * t)
                + 0.14 * np.sin(2.0 * math.pi * (f0 * 2.41) * t)
            )
            mix_mono(start, (wave_sig * env * (0.34 * amp)).astype(np.float32), pan)

        elif kind == "bumper":
            # Punchy arcade synth ding/boing
            dur = 0.11
            n = int(dur * AUDIO_SR)
            t = np.arange(n, dtype=np.float32) / AUDIO_SR
            f_start = float(rng.uniform(620.0, 760.0))
            f_end = f_start * 1.75
            # Exponential pitch sweep up
            phase = 2.0 * math.pi * (f_end * t + (f_start - f_end) * 0.025 * (1.0 - np.exp(-t / 0.025)))
            env = np.exp(-t / 0.035) * np.minimum(1.0, t / 0.002)
            wave_sig = 0.70 * np.sin(phase) + 0.30 * np.sin(2.0 * phase)
            mix_mono(start, (wave_sig * env * (0.56 * amp)).astype(np.float32), pan)

        elif kind == "pinwheel":
            # Snappy mechanical/arcade tick-bop
            dur = 0.065
            n = int(dur * AUDIO_SR)
            t = np.arange(n, dtype=np.float32) / AUDIO_SR
            f_start = float(rng.uniform(960.0, 1180.0))
            f_end = f_start * 0.65
            phase = 2.0 * math.pi * (f_end * t + (f_start - f_end) * 0.018 * (1.0 - np.exp(-t / 0.018)))
            env = np.exp(-t / 0.018) * np.minimum(1.0, t / 0.001)
            wave_sig = 0.72 * np.sin(phase) + 0.28 * np.sin(2.5 * phase)
            mix_mono(start, (wave_sig * env * (0.44 * amp)).astype(np.float32), pan)

        elif kind == "pocket":
            # Crisp two-note arcade ka-ching chime
            notes = [1046.5, 1567.98] if intensity >= 0.75 else [880.0, 1318.51]
            for note_idx, freq in enumerate(notes):
                n_start = start + int(note_idx * 0.052 * AUDIO_SR)
                dur = 0.14
                n = int(dur * AUDIO_SR)
                t = np.arange(n, dtype=np.float32) / AUDIO_SR
                env = np.exp(-t / 0.042) * np.minimum(1.0, t / 0.002)
                wave_sig = (
                    0.68 * np.sin(2.0 * math.pi * freq * t)
                    + 0.24 * np.sin(2.0 * math.pi * (freq * 2.0) * t)
                    + 0.10 * np.sin(2.0 * math.pi * (freq * 3.0) * t)
                )
                mix_mono(n_start, (wave_sig * env * (0.48 * amp)).astype(np.float32), pan * 0.6)

        elif kind == "jackpot":
            # Celebratory sparkling ascending arcade fanfare arpeggio!
            notes = [1046.50, 1318.51, 1567.98, 1975.53, 2093.00, 2637.02]
            for note_idx, freq in enumerate(notes):
                n_start = start + int(note_idx * 0.048 * AUDIO_SR)
                is_last = note_idx == len(notes) - 1
                dur = 0.34 if is_last else 0.16
                tau = 0.11 if is_last else 0.052
                n = int(dur * AUDIO_SR)
                t = np.arange(n, dtype=np.float32) / AUDIO_SR
                env = np.exp(-t / tau) * np.minimum(1.0, t / 0.002)
                wave_sig = (
                    0.62 * np.sin(2.0 * math.pi * freq * t)
                    + 0.26 * np.sin(2.0 * math.pi * (freq * 2.0) * t)
                    + 0.14 * np.sin(2.0 * math.pi * (freq * 3.0) * t)
                )
                note_pan = -0.35 + 0.70 * (note_idx / max(1, len(notes) - 1))
                mix_mono(n_start, (wave_sig * env * 0.58).astype(np.float32), note_pan)

    # Gentle soft-limiting so dense 30-ball cascades stay crisp without digital clipping
    peak = float(np.max(np.abs(buf)))
    if peak > 0.0:
        buf = np.tanh(buf * 1.15)
        post_peak = float(np.max(np.abs(buf)))
        if post_peak > 0.94:
            buf *= 0.94 / post_peak

    pcm = np.clip(buf * 32767.0, -32768, 32767).astype(np.int16)
    with wave.open(wav_path, "wb") as wf:
        wf.setnchannels(2)
        wf.setsampwidth(2)
        wf.setframerate(AUDIO_SR)
        wf.writeframes(pcm.tobytes())


def render_preview(req: dict) -> dict:
    lane = max(0, min(len(LANE_XS) - 1, int(req.get("lane", 2))))
    power = str(req.get("power", "medium")).lower()
    if power not in POWER_CONFIGS:
        power = "medium"
    output_png = req.get("output_png")
    if not output_png:
        raise ValueError("preview mode requires 'output_png'")

    spec = build_spec("preview", lane, power, [])
    model = spec.compile()
    data = mujoco.MjData(model)
    mujoco.mj_forward(model, data)

    anchors = compute_pocket_screen_anchors(model, data)
    opt = mujoco.MjvOption()
    opt.geomgroup[2] = False  # Hide collision-only front glass

    with mujoco_gpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
        rgb = renderer.render_frame(data, camera="main", scene_option=opt).copy()

    scale = WIDTH / 480.0
    fonts = {
        "title": load_font(int(round(24 * scale)), bold=True),
        "hud": load_font(int(round(19 * scale)), bold=True),
        "pill": load_font(int(round(17 * scale)), bold=True),
        "tiny": load_font(int(round(13 * scale)), bold=True),
    }
    img = Image.fromarray(rgb)
    draw_preview_hud(img, lane, power, anchors, fonts)
    os.makedirs(os.path.dirname(os.path.abspath(output_png)), exist_ok=True)
    img.save(output_png, format="PNG")
    return {"ok": True, "image_path": output_png}


def render_drop(req: dict) -> dict:
    lane = max(0, min(len(LANE_XS) - 1, int(req.get("lane", 2))))
    power = str(req.get("power", "medium")).lower()
    if power not in POWER_CONFIGS:
        power = "medium"
    output_mp4 = req.get("output_mp4")
    if not output_mp4:
        raise ValueError("drop mode requires 'output_mp4'")
    keyframe_png = req.get("keyframe_png")

    players = req.get("players")
    if isinstance(players, list) and players:
        num_balls = max(1, min(MAX_BALLS, len(players)))
    else:
        num_balls = max(1, min(MAX_BALLS, int(req.get("num_balls", DEFAULT_BALLS))))
        players = None

    seed = req.get("seed")
    rng = random.Random(seed) if seed is not None else random.Random()
    audio_seed = rng.randint(1, 1_000_000)
    power_cfg = POWER_CONFIGS[power]

    # Build streaming launch plan (~10 balls/sec over first ~3s for 30 balls)
    lane_x = LANE_XS[lane]
    launch_interval = 0.095 if num_balls >= 12 else 0.14
    ball_specs: list[dict] = []
    for i in range(num_balls):
        spread_x = rng.uniform(-0.048, 0.048)
        bx = max(-BOARD_W / 2.0 + 0.08, min(BOARD_W / 2.0 - 0.08, lane_x + spread_x))
        bz = 0.93 + rng.uniform(-0.015, 0.015)
        # 2 chrome silver : 1 imperial gold mix for classic pachinko parlor gleam
        material = "gold_ball_mat" if (i % 3 == 2) else "chrome_ball_mat"
        ball_specs.append(
            {
                "index": i,
                "launch_time": i * launch_interval,
                "local_spawn": [bx, 0.001, bz],
                "park_world_pos": [0.0, 6.0 + i * 0.14, 4.0],
                "material": material,
                "player": str(players[i]) if players else None,
            }
        )

    spec = build_spec("drop", lane, power, ball_specs)
    model = spec.compile()
    data = mujoco.MjData(model)

    # Pre-resolve joint/body/geom IDs for fast simulation loop & contact sound detection
    rot = board_rot_matrix()
    ball_jnt_qpos_adr = [int(model.joint(f"ball_jnt_{i}").qposadr[0]) for i in range(num_balls)]
    ball_jnt_qvel_adr = [int(model.joint(f"ball_jnt_{i}").dofadr[0]) for i in range(num_balls)]
    ball_body_ids = [int(model.body(f"ball_{i}").id) for i in range(num_balls)]
    ball_geom_to_idx = {int(model.geom(f"ball_geom_{i}").id): i for i in range(num_balls)}

    geom_sound_kind: dict[int, str] = {}
    for gid in range(model.ngeom):
        gname = mujoco.mj_id2name(model, mujoco.mjtObj.mjOBJ_GEOM, gid) or ""
        if gname.startswith("peg_") or gname.startswith("wedge_") or gname.startswith("divider_cap_"):
            geom_sound_kind[gid] = "peg"
        elif gname.startswith("bumper_"):
            geom_sound_kind[gid] = "bumper"
        elif gname.startswith("pinwheel_"):
            geom_sound_kind[gid] = "pinwheel"

    # Spin the 3 motorized pinwheels
    for idx, (_wx, _wz, omega, _rgba) in enumerate(PINWHEEL_CENTERS):
        data.actuator(f"pinwheel_motor_{idx}").ctrl = omega

    mujoco.mj_forward(model, data)
    anchors = compute_pocket_screen_anchors(model, data)

    opt = mujoco.MjvOption()
    opt.geomgroup[2] = False  # Hide collision-only front glass

    scale = WIDTH / 480.0
    fonts = {
        "title": load_font(int(round(24 * scale)), bold=True),
        "hud": load_font(int(round(19 * scale)), bold=True),
        "pill": load_font(int(round(17 * scale)), bold=True),
        "tiny": load_font(int(round(13 * scale)), bold=True),
        "banner": load_font(int(round(30 * scale)), bold=True),
    }

    steps_per_frame = max(1, int(round(1.0 / (FPS * TIMESTEP))))
    max_frames = int(round(MAX_SIM_SECONDS * FPS))
    hold_frames = int(round(HOLD_SECONDS * FPS))

    launched = [False] * num_balls
    settled_pockets: dict[int, int] = {}
    settle_counters = [0] * num_balls
    jackpot_flash_frames = 0
    best_action_frame: Image.Image | None = None
    best_action_score = -1.0

    # Audio event collection with gentle throttling
    audio_events: list[tuple[float, str, float, float]] = []
    last_global_sound: dict[str, float] = {}
    last_pair_sound: dict[tuple[int, int], float] = {}
    min_global_gap = {
        "peg": 0.020,
        "bumper": 0.050,
        "pinwheel": 0.060,
        "pocket": 0.055,
        "jackpot": 0.140,
    }

    def launch_ball(idx: int) -> None:
        b = ball_specs[idx]
        spawn_local = list(b["local_spawn"])
        # Ensure clean non-overlapping spawn if a previous ball bounced near the chute
        for j in range(num_balls):
            if launched[j]:
                other_local = world_to_local(data.xpos[ball_body_ids[j]])
                if math.hypot(spawn_local[0] - other_local[0], spawn_local[2] - other_local[2]) < BALL_R * 2.4:
                    spawn_local[0] = max(
                        -BOARD_W / 2.0 + 0.08,
                        min(BOARD_W / 2.0 - 0.08, spawn_local[0] + (0.06 if idx % 2 == 0 else -0.06)),
                    )
        wpos = local_to_world(spawn_local)
        qadr = ball_jnt_qpos_adr[idx]
        vadr = ball_jnt_qvel_adr[idx]
        data.qpos[qadr : qadr + 3] = wpos
        data.qpos[qadr + 3 : qadr + 7] = [1.0, 0.0, 0.0, 0.0]

        vx_local = rng.uniform(-power_cfg["vx_jitter"], power_cfg["vx_jitter"])
        vz_local = power_cfg["vz"] + rng.uniform(-0.22, 0.18)
        v_world = rot @ np.array([vx_local, 0.06, vz_local], dtype=np.float64)
        data.qvel[vadr : vadr + 3] = v_world
        data.qvel[vadr + 3 : vadr + 6] = [
            rng.uniform(-5.0, 5.0),
            rng.uniform(-5.0, 5.0),
            rng.uniform(-5.0, 5.0),
        ]
        launched[idx] = True

    def park_unlaunched_balls() -> None:
        for i in range(num_balls):
            if not launched[i]:
                qadr = ball_jnt_qpos_adr[i]
                vadr = ball_jnt_qvel_adr[i]
                data.qpos[qadr : qadr + 3] = ball_specs[i]["park_world_pos"]
                data.qpos[qadr + 3 : qadr + 7] = [1.0, 0.0, 0.0, 0.0]
                data.qvel[vadr : vadr + 6] = 0.0

    os.makedirs(os.path.dirname(os.path.abspath(output_mp4)), exist_ok=True)
    rendered_frames = 0

    with tempfile.TemporaryDirectory(prefix="vivy_pachinko_") as tmpdir:
        raw_video_mp4 = os.path.join(tmpdir, "video_only.mp4")
        audio_wav = os.path.join(tmpdir, "arcade_sfx.wav")

        ffmpeg_video_cmd = [
            "ffmpeg",
            "-y",
            "-f",
            "rawvideo",
            "-vcodec",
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
            *mujoco_gpu.ffmpeg_h264_args(crf=21),
            raw_video_mp4,
        ]

        writer = mujoco_gpu.AsyncVideoWriter(ffmpeg_video_cmd)
        hud_cache = mujoco_gpu.CachedHudOverlay()
        last_rgb_for_kf: np.ndarray | None = None

        def _emit_pachinko_frame(rgb: np.ndarray, meta: tuple) -> None:
            nonlocal best_action_score, best_action_frame, rendered_frames, last_rgb_for_kf
            (
                f_idx,
                settled_snap,
                pts,
                is_hold,
                jp_cnt,
                jp_flash,
                mid_cnt,
            ) = meta
            show_flash = jp_flash > 0 and not is_hold
            pulse = (jp_flash // 3) % 2 == 0 if show_flash else False
            hud_key = (
                len(settled_snap),
                frozenset(settled_snap.values()),
                pts,
                is_hold,
                jp_cnt,
                show_flash,
                pulse,
            )

            def _apply_hud(buf: np.ndarray) -> None:
                hud_cache.apply(
                    buf,
                    hud_key,
                    lambda w, h: draw_drop_hud(
                        Image.new("RGBA", (w, h), (0, 0, 0, 0)),
                        anchors,
                        settled_snap,
                        pts,
                        num_balls,
                        is_final_hold=is_hold,
                        jackpot_count=jp_cnt,
                        jackpot_flash_frames=jp_flash,
                        fonts=fonts,
                    ),
                )

            if keyframe_png and not is_hold and f_idx >= 35:
                action_score = (
                    mid_cnt * 10.0
                    + (4.0 if jp_flash > 0 else 0.0)
                    + (2.0 if 60 <= f_idx <= 125 else 0.0)
                )
                if action_score > best_action_score:
                    best_action_score = action_score
                    _apply_hud(rgb)
                    best_action_frame = Image.fromarray(rgb.copy())
                    writer.write(rgb)
                    rendered_frames += 1
                    return

            if keyframe_png and is_hold:
                last_rgb_for_kf = rgb.copy()
                _apply_hud(last_rgb_for_kf)

            writer.write(rgb, _apply_hud)
            rendered_frames += 1

        try:
            with mujoco_gpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
                for frame_idx in range(max_frames):
                    target_next_t = (frame_idx + 1) / float(FPS)
                    step_i = 0
                    while data.time < target_next_t - 1e-9:
                        sim_t = float(data.time)
                        # Stream balls onto the board according to their launch schedule
                        for i in range(num_balls):
                            if not launched[i] and sim_t >= ball_specs[i]["launch_time"]:
                                launch_ball(i)
                        park_unlaunched_balls()
                        mujoco.mj_step(model, data)
                        step_i += 1

                        # Sample real MuJoCo contacts every 2nd step (250 Hz) for crisp audio SFX
                        if step_i % 2 == 0 and data.ncon > 0:
                            sim_t = float(data.time)
                            for c_idx in range(data.ncon):
                                con = data.contact[c_idx]
                                g1 = int(con.geom1)
                                g2 = int(con.geom2)
                                b_idx = ball_geom_to_idx.get(g1)
                                other = g2
                                if b_idx is None:
                                    b_idx = ball_geom_to_idx.get(g2)
                                    other = g1
                                if b_idx is None or not launched[b_idx]:
                                    continue
                                kind = geom_sound_kind.get(other)
                                if kind is None:
                                    continue

                                pair_key = (b_idx, other)
                                if sim_t - last_pair_sound.get(pair_key, -1.0) < 0.048:
                                    continue
                                if sim_t - last_global_sound.get(kind, -1.0) < min_global_gap[kind]:
                                    continue

                                vadr = ball_jnt_qvel_adr[b_idx]
                                speed = float(np.linalg.norm(data.qvel[vadr : vadr + 3]))
                                if speed < 0.28:
                                    continue
                                intensity = min(1.0, max(0.22, speed / 2.6))
                                bx_world = float(data.xpos[ball_body_ids[b_idx]][0])
                                pan = max(-1.0, min(1.0, bx_world / (BOARD_W * 0.5)))

                                last_pair_sound[pair_key] = sim_t
                                last_global_sound[kind] = sim_t
                                audio_events.append((sim_t, kind, intensity, pan))

                    # Track active balls & detect pocket landings
                    mid_board_count = 0
                    sim_t = float(data.time)
                    for i in range(num_balls):
                        if not launched[i]:
                            continue
                        lpos = world_to_local(data.xpos[ball_body_ids[i]])
                        vadr = ball_jnt_qvel_adr[i]
                        vel = float(np.linalg.norm(data.qvel[vadr : vadr + 3]))
                        if -0.72 <= lpos[2] <= 0.80:
                            mid_board_count += 1
                        if lpos[2] < POCKET_TOP_Z - 0.02 and vel < 0.24:
                            settle_counters[i] += 1
                            if settle_counters[i] >= 6 and i not in settled_pockets:
                                p_idx = pocket_index_for_x(float(lpos[0]))
                                settled_pockets[i] = p_idx
                                mult = POCKETS[p_idx]["multiplier"]
                                pan = max(-1.0, min(1.0, float(lpos[0]) / (BOARD_W * 0.5)))
                                if mult >= 10:
                                    jackpot_flash_frames = 36
                                    if sim_t - last_global_sound.get("jackpot", -1.0) >= min_global_gap["jackpot"]:
                                        last_global_sound["jackpot"] = sim_t
                                        audio_events.append((sim_t, "jackpot", 1.0, pan))
                                elif mult > 0:
                                    if sim_t - last_global_sound.get("pocket", -1.0) >= min_global_gap["pocket"]:
                                        last_global_sound["pocket"] = sim_t
                                        audio_events.append((sim_t, "pocket", 0.85 if mult >= 2 else 0.60, pan))
                        else:
                            settle_counters[i] = 0

                    running_points = sum(
                        POCKETS[p]["multiplier"] * BASE_POINTS for p in settled_pockets.values()
                    )
                    jackpot_count = sum(
                        1 for p in settled_pockets.values() if POCKETS[p]["multiplier"] >= 10
                    )

                    frame_meta = (
                        frame_idx,
                        dict(settled_pockets),
                        running_points,
                        False,
                        jackpot_count,
                        jackpot_flash_frames,
                        mid_board_count,
                    )
                    if jackpot_flash_frames > 0:
                        jackpot_flash_frames -= 1

                    ready = renderer.submit_frame(
                        data, camera="main", scene_option=opt, meta=frame_meta
                    )
                    if ready is not None:
                        _emit_pachinko_frame(ready[0], ready[1])

                    if len(settled_pockets) == num_balls and all(launched) and frame_idx >= 45:
                        break

                # Finalize any balls still rolling at timeout
                for i in range(num_balls):
                    if i not in settled_pockets:
                        lpos = world_to_local(data.xpos[ball_body_ids[i]])
                        settled_pockets[i] = pocket_index_for_x(float(lpos[0]))

                total_points = sum(
                    POCKETS[p]["multiplier"] * BASE_POINTS for p in settled_pockets.values()
                )
                jackpot_count = sum(
                    1 for p in settled_pockets.values() if POCKETS[p]["multiplier"] >= 10
                )

                # Hold final 1.0s with celebration banner while pinwheels gently keep spinning
                final_settled_snap = dict(settled_pockets)
                for _ in range(hold_frames):
                    hold_target_t = float(data.time) + 1.0 / float(FPS)
                    while data.time < hold_target_t - 1e-9:
                        mujoco.mj_step(model, data)
                    hold_meta = (
                        -1,
                        final_settled_snap,
                        total_points,
                        True,
                        jackpot_count,
                        0,
                        0,
                    )
                    ready = renderer.submit_frame(
                        data, camera="main", scene_option=opt, meta=hold_meta
                    )
                    if ready is not None:
                        _emit_pachinko_frame(ready[0], ready[1])

                tail = renderer.flush()
                if tail is not None:
                    _emit_pachinko_frame(tail[0], tail[1])

                if keyframe_png:
                    os.makedirs(os.path.dirname(os.path.abspath(keyframe_png)), exist_ok=True)
                    kf_img = best_action_frame or (
                        Image.fromarray(last_rgb_for_kf) if last_rgb_for_kf is not None else None
                    )
                    if kf_img is not None:
                        kf_img.save(keyframe_png, format="PNG")
        except BaseException:
            writer.abort()
            raise

        writer.close()

        # Synthesize 44.1 kHz stereo arcade WAV and mux into final MP4
        total_duration_s = rendered_frames / float(FPS)
        synthesize_audio_wav(audio_events, total_duration_s, audio_wav, seed=audio_seed)

        mux_cmd = [
            "ffmpeg",
            "-y",
            "-i",
            raw_video_mp4,
            "-i",
            audio_wav,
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
        mux_res = subprocess.run(mux_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, check=False)
        if mux_res.returncode != 0:
            err_txt = mux_res.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"ffmpeg audio mux failed (exit {mux_res.returncode}): {err_txt}")

    balls_out = []
    for i in range(num_balls):
        p_idx = settled_pockets[i]
        p = POCKETS[p_idx]
        entry = {
            "index": i,
            "pocket": p_idx,
            "multiplier": p["multiplier"],
            "label": p["label"],
            "points": p["multiplier"] * BASE_POINTS,
        }
        if ball_specs[i]["player"] is not None:
            entry["player"] = ball_specs[i]["player"]
        balls_out.append(entry)

    return {
        "ok": True,
        "balls": balls_out,
        "total_points": total_points,
        "video_path": output_mp4,
    }


def run_request(req: dict) -> dict:
    mode = str(req.get("mode", "preview")).lower()
    if mode == "preview":
        return render_preview(req)
    if mode == "drop":
        return render_drop(req)
    raise ValueError(f"Unknown mode {mode!r}; expected 'preview' or 'drop'")


def main() -> None:
    try:
        raw = sys.stdin.read()
        req = json.loads(raw) if raw.strip() else {}
        result = run_request(req)
        print(json.dumps(result))
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        sys.exit(1)


if __name__ == "__main__":
    main()
