#!/usr/bin/env python3
"""Headless 3D MuJoCo Pachinko / Plinko simulator and renderer for Vivy.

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
      "num_balls": 3,           # 1..=8 (default 3)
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

# Configure headless OpenGL on Linux BEFORE importing mujoco.
# On macOS, leave MUJOCO_GL unset so the native CGL backend is used.
if sys.platform.startswith("linux"):
    os.environ.setdefault("MUJOCO_GL", "osmesa")

import mujoco  # noqa: E402
import numpy as np  # noqa: E402
from PIL import Image, ImageDraw, ImageFont  # noqa: E402

WIDTH = 640
HEIGHT = 480
FPS = 30
TIMESTEP = 0.002
MAX_SIM_SECONDS = 7.5
HOLD_SECONDS = 0.8
BASE_POINTS = 100

# Board dimensions in board-local coordinates:
#   X: horizontal (-BOARD_W/2 .. +BOARD_W/2)
#   Y: depth (+Y is toward backboard, -Y is toward front glass/camera)
#   Z: along the board (-BOARD_H/2 bottom .. +BOARD_H/2 top)
BOARD_W = 1.12
BOARD_H = 1.44
BOARD_TILT_DEG = -12.0  # Tilts top of board away from camera so balls rest on backboard
BOARD_WORLD_POS = np.array([0.0, 0.0, 0.86], dtype=np.float64)

BALL_R = 0.025
BACKBOARD_SURFACE_Y = 0.030
GLASS_SURFACE_Y = -0.032

LANE_XS = [-0.40, -0.20, 0.0, 0.20, 0.40]
LANE_NAMES = ["Far Left", "Left", "Center", "Right", "Far Right"]

POWER_CONFIGS = {
    "soft": {
        "label": "Soft",
        "vz": -0.35,
        "vx_jitter": 0.22,
        "rgba": [0.16, 0.90, 0.48, 1.0],
        "rgb": (46, 224, 128),
    },
    "medium": {
        "label": "Medium",
        "vz": -1.05,
        "vx_jitter": 0.60,
        "rgba": [1.0, 0.82, 0.16, 1.0],
        "rgb": (255, 212, 54),
    },
    "full": {
        "label": "Max",
        "vz": -2.10,
        "vx_jitter": 1.15,
        "rgba": [1.0, 0.28, 0.24, 1.0],
        "rgb": (255, 82, 72),
    },
}

POCKETS = [
    {"multiplier": 0, "short": "0x", "label": "0x", "rgba": [0.30, 0.32, 0.38, 1.0], "pill": (74, 78, 92)},
    {"multiplier": 1, "short": "1x", "label": "1x", "rgba": [0.18, 0.52, 0.92, 1.0], "pill": (45, 130, 224)},
    {"multiplier": 2, "short": "2x", "label": "2x", "rgba": [0.14, 0.78, 0.56, 1.0], "pill": (34, 186, 136)},
    {"multiplier": 10, "short": "10x", "label": "10x JACKPOT", "rgba": [1.0, 0.76, 0.12, 1.0], "pill": (245, 180, 20)},
    {"multiplier": 2, "short": "2x", "label": "2x", "rgba": [0.14, 0.78, 0.56, 1.0], "pill": (34, 186, 136)},
    {"multiplier": 1, "short": "1x", "label": "1x", "rgba": [0.18, 0.52, 0.92, 1.0], "pill": (45, 130, 224)},
    {"multiplier": 0, "short": "0x", "label": "0x", "rgba": [0.30, 0.32, 0.38, 1.0], "pill": (74, 78, 92)},
]

BALL_COLORS = [
    [0.92, 0.95, 1.00, 1.0],   # Chrome silver
    [1.00, 0.42, 0.62, 1.0],   # Sakura rose
    [0.22, 0.90, 1.00, 1.0],   # Electric cyan
    [1.00, 0.84, 0.22, 1.0],   # Imperial gold
    [0.42, 0.96, 0.52, 1.0],   # Jade emerald
    [0.78, 0.48, 1.00, 1.0],   # Neon violet
    [1.00, 0.56, 0.20, 1.0],   # Tangerine
    [0.98, 0.28, 0.34, 1.0],   # Crimson
]

PINWHEEL_CENTERS = [
    (-0.24, 0.04, 3.4),    # (x, z, angular_vel rad/s)
    (0.24, 0.04, -3.4),
]

BUMPER_POSTS = [
    (0.0, 0.26, 0.046, [1.0, 0.22, 0.54, 1.0]),    # Hot pink center bumper
    (-0.34, -0.19, 0.042, [0.16, 0.88, 1.0, 1.0]),  # Cyan left bumper
    (0.34, -0.19, 0.042, [0.16, 0.88, 1.0, 1.0]),   # Cyan right bumper
]

POCKET_TOP_Z = -0.46
POCKET_FLOOR_Z = -0.70


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        ]
        if bold
        else [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ]
    )
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size=size)
            except OSError:
                continue
    return ImageFont.load_default()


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
    """Generate symmetric staggered brass pegs while keeping clear of pinwheels and bumpers."""
    pegs: list[tuple[float, float]] = []
    row_zs = [0.48, 0.37, 0.26, 0.15, -0.09, -0.21, -0.33]
    even_xs = [-0.432, -0.288, -0.144, 0.0, 0.144, 0.288, 0.432]
    odd_xs = [-0.360, -0.216, -0.072, 0.072, 0.216, 0.360]
    for row_idx, z in enumerate(row_zs):
        xs = even_xs if row_idx % 2 == 0 else odd_xs
        for x in xs:
            too_close = False
            for px, pz, _ in PINWHEEL_CENTERS:
                if math.hypot(x - px, z - pz) < 0.165:
                    too_close = True
                    break
            if not too_close:
                for bx, bz, br, _ in BUMPER_POSTS:
                    if math.hypot(x - bx, z - bz) < br + 0.082:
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
    spec.modelname = "vivy_pachinko"
    spec.compiler.degree = True

    # Physics options: implicitfast with lively elastic contacts
    spec.option.timestep = TIMESTEP
    spec.option.gravity = [0.0, 0.0, -9.81]
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.impratio = 5.0

    # Visual / offscreen settings
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.headlight.ambient = [0.26, 0.26, 0.30]
    spec.visual.headlight.diffuse = [0.45, 0.45, 0.48]
    spec.visual.headlight.specular = [0.25, 0.25, 0.25]

    # Textures & materials
    sky_tex = spec.add_texture(
        name="sky_tex",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.09, 0.07, 0.16],
        rgb2=[0.02, 0.02, 0.05],
        width=64,
        height=64,
    )
    _ = sky_tex

    wood_tex = spec.add_texture(
        name="wood_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_CHECKER,
        rgb1=[0.20, 0.08, 0.10],
        rgb2=[0.16, 0.06, 0.08],
        width=256,
        height=256,
    )
    _ = wood_tex
    wood_mat = spec.add_material(name="backboard_mat", specular=0.45, shininess=0.55)
    wood_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "wood_tex"
    wood_mat.texrepeat = [6, 8]

    spec.add_material(name="brass_mat", rgba=[0.96, 0.77, 0.26, 1.0], specular=0.95, shininess=0.90)
    spec.add_material(name="gold_trim_mat", rgba=[0.98, 0.80, 0.24, 1.0], specular=0.90, shininess=0.85)
    spec.add_material(name="cabinet_mat", rgba=[0.11, 0.05, 0.08, 1.0], specular=0.55, shininess=0.60)
    spec.add_material(name="chrome_mat", rgba=[0.92, 0.95, 1.0, 1.0], specular=1.0, shininess=0.95)

    # Studio arcade lighting
    spec.worldbody.add_light(
        name="key_light",
        pos=[0.0, -1.6, 2.3],
        dir=[0.0, 0.65, -0.76],
        diffuse=[0.95, 0.90, 0.82],
        specular=[0.8, 0.8, 0.75],
    )
    spec.worldbody.add_light(
        name="fill_left",
        pos=[-1.6, -1.5, 1.1],
        dir=[0.6, 0.6, -0.2],
        diffuse=[0.35, 0.46, 0.60],
        specular=[0.25, 0.30, 0.40],
    )
    spec.worldbody.add_light(
        name="fill_right",
        pos=[1.6, -1.5, 1.1],
        dir=[-0.6, 0.6, -0.2],
        diffuse=[0.52, 0.42, 0.30],
        specular=[0.35, 0.30, 0.20],
    )

    # Main front camera looking squarely at the tilted arcade cabinet
    cam_pos = np.array([0.0, -2.18, 0.93], dtype=np.float64)
    cam_target = np.array([0.0, 0.0, 0.84], dtype=np.float64)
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
        fovy=41.0,
    )

    # Tilted Pachinko cabinet body (static, child of worldbody)
    board = spec.worldbody.add_body(
        name="board_frame",
        pos=BOARD_WORLD_POS.tolist(),
        euler=[BOARD_TILT_DEG, 0.0, 0.0],
    )

    # Backboard
    board.add_geom(
        name="backboard",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, BACKBOARD_SURFACE_Y + 0.025, 0.0],
        size=[BOARD_W / 2.0 + 0.02, 0.025, BOARD_H / 2.0 + 0.02],
        material="backboard_mat",
        friction=[0.08, 0.005, 0.001],
        solref=[0.006, 0.85],
    )

    # Invisible collision-only front glass barrier (group=2 hidden during render)
    board.add_geom(
        name="front_glass",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, GLASS_SURFACE_Y - 0.020, 0.0],
        size=[BOARD_W / 2.0 + 0.04, 0.020, BOARD_H / 2.0 + 0.10],
        rgba=[0.85, 0.95, 1.0, 0.08],
        group=2,
        friction=[0.02, 0.002, 0.0005],
        solref=[0.006, 0.80],
    )

    # Outer Japanese arcade wooden cabinet frame + gold trim
    frame_half_d = 0.055
    frame_y = 0.012
    wall_t = 0.045
    # Left & Right cabinet walls
    for side, sx in [("left", -(BOARD_W / 2.0 + wall_t)), ("right", BOARD_W / 2.0 + wall_t)]:
        board.add_geom(
            name=f"wall_{side}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[sx, frame_y, 0.0],
            size=[wall_t, frame_half_d, BOARD_H / 2.0 + 0.06],
            material="cabinet_mat",
            friction=[0.08, 0.005, 0.001],
            solref=[0.005, 0.30],
        )
        # Glowing gold accent strip along inner cabinet edge
        trim_x = -(BOARD_W / 2.0 + 0.008) if side == "left" else (BOARD_W / 2.0 + 0.008)
        board.add_geom(
            name=f"trim_{side}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[trim_x, -0.040, 0.0],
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
        solref=[0.006, 0.8],
    )
    board.add_geom(
        name="trim_top",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -0.040, BOARD_H / 2.0 + 0.025],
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

    # Subtle side deflector wedges so balls never hug the far edges
    for side, sx, tilt_y in [("left", -BOARD_W / 2.0 + 0.012, 22.0), ("right", BOARD_W / 2.0 - 0.012, -22.0)]:
        for idx, wz in enumerate([0.32, -0.06, -0.34]):
            board.add_geom(
                name=f"wedge_{side}_{idx}",
                type=mujoco.mjtGeom.mjGEOM_BOX,
                pos=[sx, 0.0, wz],
                euler=[0.0, tilt_y, 0.0],
                size=[0.018, 0.031, 0.045],
                material="brass_mat",
                solref=[0.005, 0.25],
            )

    # Staggered brass pegs (cylinders oriented along local Y)
    cyl_y_quat = [0.70710678, 0.70710678, 0.0, 0.0]
    peg_positions = generate_peg_positions()
    for idx, (px, pz) in enumerate(peg_positions):
        board.add_geom(
            name=f"peg_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[px, 0.0, pz],
            quat=cyl_y_quat,
            size=[0.011, 0.031],
            material="brass_mat",
            friction=[0.06, 0.005, 0.001],
            solref=[0.005, 0.24],
        )

    # Bright arcade bumper posts
    for idx, (bx, bz, br, brgba) in enumerate(BUMPER_POSTS):
        board.add_geom(
            name=f"bumper_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[bx, 0.0, bz],
            quat=cyl_y_quat,
            size=[br, 0.031],
            rgba=brgba,
            friction=[0.04, 0.005, 0.001],
            solref=[0.004, 0.14],
        )
        # Bright white-gold inner ring on front face
        board.add_geom(
            name=f"bumper_cap_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[bx, -0.029, bz],
            quat=cyl_y_quat,
            size=[br * 0.56, 0.004],
            rgba=[1.0, 0.96, 0.82, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # 2 Motorized spinning pinwheels / windmills in the middle
    for idx, (wx, wz, _vel) in enumerate(PINWHEEL_CENTERS):
        pw = board.add_body(name=f"pinwheel_{idx}", pos=[wx, 0.0, wz])
        pw.add_joint(
            name=f"pinwheel_jnt_{idx}",
            type=mujoco.mjtJoint.mjJNT_HINGE,
            axis=[0.0, 1.0, 0.0],
            damping=0.02,
            armature=0.008,
        )
        # Central hub
        pw.add_geom(
            name=f"pinwheel_hub_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, 0.0],
            quat=cyl_y_quat,
            size=[0.026, 0.030],
            material="gold_trim_mat",
            solref=[0.005, 0.35],
        )
        # 4 paddles radiating outward (two crossing bars)
        paddle_rgba = [0.98, 0.34, 0.24, 1.0] if idx == 0 else [0.16, 0.82, 0.96, 1.0]
        pw.add_geom(
            name=f"pinwheel_bar_a_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.0],
            size=[0.115, 0.026, 0.010],
            rgba=paddle_rgba,
            friction=[0.12, 0.005, 0.001],
            solref=[0.005, 0.35],
        )
        pw.add_geom(
            name=f"pinwheel_bar_b_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.0],
            size=[0.010, 0.026, 0.115],
            rgba=paddle_rgba,
            friction=[0.12, 0.005, 0.001],
            solref=[0.005, 0.35],
        )
        # Velocity motor for steady arcade spin
        act = spec.add_actuator(
            name=f"pinwheel_motor_{idx}",
            target=f"pinwheel_jnt_{idx}",
            trntype=mujoco.mjtTrn.mjTRN_JOINT,
        )
        act.set_to_velocity(kv=1.8)

    # 7 Glowing multiplier pockets at the bottom
    pocket_w = BOARD_W / len(POCKETS)
    pocket_h = POCKET_TOP_Z - POCKET_FLOOR_Z
    pocket_center_z = (POCKET_TOP_Z + POCKET_FLOOR_Z) / 2.0

    for idx, pocket in enumerate(POCKETS):
        px = -BOARD_W / 2.0 + (idx + 0.5) * pocket_w
        # Glowing colored backplate inside each pocket
        board.add_geom(
            name=f"pocket_back_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px, BACKBOARD_SURFACE_Y - 0.002, pocket_center_z],
            size=[pocket_w * 0.45, 0.003, pocket_h * 0.46],
            rgba=pocket["rgba"],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Colored floor strip
        board.add_geom(
            name=f"pocket_floor_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px, 0.0, POCKET_FLOOR_Z + 0.004],
            size=[pocket_w * 0.46, 0.030, 0.004],
            rgba=pocket["rgba"],
            friction=[0.55, 0.02, 0.005],
            solref=[0.008, 0.92],
        )

    # 6 Pocket divider walls with rounded brass caps
    for i in range(1, len(POCKETS)):
        dx = -BOARD_W / 2.0 + i * pocket_w
        is_jackpot_edge = i in (3, 4)
        div_rgba = [1.0, 0.80, 0.22, 1.0] if is_jackpot_edge else [0.80, 0.66, 0.30, 1.0]
        board.add_geom(
            name=f"divider_{i}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[dx, 0.0, pocket_center_z],
            size=[0.007, 0.031, pocket_h / 2.0],
            rgba=div_rgba,
            friction=[0.12, 0.005, 0.001],
            solref=[0.005, 0.40],
        )
        board.add_geom(
            name=f"divider_cap_{i}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[dx, 0.0, POCKET_TOP_Z],
            quat=cyl_y_quat,
            size=[0.009, 0.031],
            material="brass_mat",
            solref=[0.005, 0.28],
        )

    # Lane markers along the top rail (5 subtle dots, active lane glows bright)
    power_cfg = POWER_CONFIGS[power]
    for idx, lx in enumerate(LANE_XS):
        active = idx == lane
        board.add_geom(
            name=f"lane_dot_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[lx, -0.036, BOARD_H / 2.0 + 0.025],
            quat=cyl_y_quat,
            size=[0.016 if active else 0.010, 0.006],
            rgba=power_cfg["rgba"] if active else [0.42, 0.38, 0.34, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Preview mode: bright launch indicator arrow + hovering preview ball
    if mode == "preview":
        lx = LANE_XS[lane]
        arrow_rgba = power_cfg["rgba"]
        # Arrow shaft
        board.add_geom(
            name="launch_arrow_shaft",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx, -0.010, 0.66],
            size=[0.014, 0.014, 0.042],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Arrow chevron head (two angled bars forming a V pointing down)
        board.add_geom(
            name="launch_arrow_left",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx - 0.018, -0.010, 0.615],
            euler=[0.0, 42.0, 0.0],
            size=[0.032, 0.014, 0.012],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        board.add_geom(
            name="launch_arrow_right",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[lx + 0.018, -0.010, 0.615],
            euler=[0.0, -42.0, 0.0],
            size=[0.032, 0.014, 0.012],
            rgba=arrow_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Preview metallic ball right below arrow
        board.add_geom(
            name="preview_ball",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            pos=[lx, 0.002, 0.555],
            size=[BALL_R],
            material="chrome_mat",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Drop mode: dynamic freejoint pachinko balls in worldbody
    for b in ball_specs:
        idx = b["index"]
        wpos = local_to_world(b["local_pos"])
        ball_body = spec.worldbody.add_body(name=f"ball_{idx}", pos=wpos.tolist())
        ball_body.add_freejoint(name=f"ball_jnt_{idx}")
        ball_body.add_geom(
            name=f"ball_geom_{idx}",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            size=[BALL_R],
            rgba=b["rgba"],
            density=7800.0,  # Steel pachinko ball
            friction=[0.06, 0.005, 0.001],
            solref=[0.005, 0.25],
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
    cam_mat = cam_data.xmat.reshape(3, 3)  # Columns are camera +X, +Y, +Z in world
    rel = world_pt - cam_pos
    cam_coords = cam_mat.T @ rel
    # MuJoCo camera looks down -Z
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
        wpt = local_to_world([px, -0.042, POCKET_FLOOR_Z - 0.032])
        proj = project_world_point(model, data, "main", wpt)
        if proj is None:
            anchors.append((int(WIDTH * (idx + 0.5) / len(POCKETS)), HEIGHT - 28))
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
    for idx, (cx, cy) in enumerate(anchors):
        pocket = POCKETS[idx]
        is_jackpot = pocket["multiplier"] == 10
        is_lit = idx in lit
        text = pocket["short"]
        pill_w = 54 if is_jackpot else 42
        pill_h = 22 if is_jackpot else 20
        x0 = max(4, min(WIDTH - pill_w - 4, cx - pill_w // 2))
        y0 = max(4, min(HEIGHT - pill_h - 15, cy - pill_h // 2 - 4))
        r, g, b = pocket["pill"]
        fill = (min(255, r + 45), min(255, g + 45), min(255, b + 45), 245) if is_lit else (r, g, b, 232)
        outline = (255, 245, 170, 255) if (is_jackpot or is_lit) else (255, 255, 255, 175)
        draw.rounded_rectangle(
            [x0, y0, x0 + pill_w, y0 + pill_h],
            radius=6,
            fill=fill,
            outline=outline,
            width=2 if (is_jackpot or is_lit) else 1,
        )
        bbox = draw.textbbox((0, 0), text, font=font_sm)
        tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
        tx = x0 + (pill_w - tw) / 2
        ty = y0 + (pill_h - th) / 2 - bbox[1]
        text_color = (24, 16, 4, 255) if is_jackpot else (255, 255, 255, 255)
        draw.text((tx, ty), text, font=font_sm, fill=text_color)

        if is_jackpot:
            jp_text = "JACKPOT"
            jbox = draw.textbbox((0, 0), jp_text, font=font_xs)
            jw = jbox[2] - jbox[0]
            jx = cx - jw / 2
            jy = y0 + pill_h + 2
            draw.text((jx + 1, jy + 1), jp_text, font=font_xs, fill=(0, 0, 0, 230))
            draw.text((jx, jy), jp_text, font=font_xs, fill=(255, 224, 72, 255))


def draw_preview_hud(
    img: Image.Image,
    lane: int,
    power: str,
    anchors: list[tuple[int, int]],
    fonts: dict,
) -> Image.Image:
    draw = ImageDraw.Draw(img, "RGBA")
    # Semi-transparent top arcade header bar
    draw.rectangle([0, 0, WIDTH, 34], fill=(12, 10, 22, 210))
    draw.line([(0, 34), (WIDTH, 34)], fill=(245, 194, 58, 180), width=2)

    draw.text((14, 7), "PACHINKO", font=fonts["title"], fill=(255, 214, 78, 255))

    power_cfg = POWER_CONFIGS[power]
    info = f"Lane: {LANE_NAMES[lane]}   •   Power: {power_cfg['label']}"
    bbox = draw.textbbox((0, 0), info, font=fonts["hud"])
    iw = bbox[2] - bbox[0]
    draw.text((WIDTH - iw - 14, 9), info, font=fonts["hud"], fill=(240, 242, 250, 255))

    draw_pocket_labels(img, anchors, fonts["pill"], fonts["tiny"])
    return img


def draw_drop_hud(
    img: Image.Image,
    anchors: list[tuple[int, int]],
    settled_pockets: dict[int, int],
    total_points: int,
    num_balls: int,
    is_final_hold: bool,
    hit_jackpot: bool,
    fonts: dict,
) -> Image.Image:
    draw = ImageDraw.Draw(img, "RGBA")
    draw.rectangle([0, 0, WIDTH, 34], fill=(12, 10, 22, 215))
    draw.line([(0, 34), (WIDTH, 34)], fill=(245, 194, 58, 190), width=2)

    draw.text((14, 7), "PACHINKO", font=fonts["title"], fill=(255, 214, 78, 255))

    settled_count = len(settled_pockets)
    status = f"Balls: {settled_count}/{num_balls}   •   Score: {total_points:,} pts"
    bbox = draw.textbbox((0, 0), status, font=fonts["hud"])
    sw = bbox[2] - bbox[0]
    draw.text((WIDTH - sw - 14, 9), status, font=fonts["hud"], fill=(245, 248, 255, 255))

    draw_pocket_labels(img, anchors, fonts["pill"], fonts["tiny"], set(settled_pockets.values()))

    if is_final_hold:
        banner = "★ JACKPOT! ★" if hit_jackpot else f"TOTAL: {total_points:,} PTS"
        bb = draw.textbbox((0, 0), banner, font=fonts["banner"])
        bw, bh = bb[2] - bb[0], bb[3] - bb[1]
        pad_x, pad_y = 22, 10
        bx0 = (WIDTH - bw) / 2 - pad_x
        by0 = 46
        bx1 = (WIDTH + bw) / 2 + pad_x
        by1 = by0 + bh + pad_y * 2
        fill = (245, 178, 18, 235) if hit_jackpot else (22, 20, 38, 225)
        outline = (255, 248, 190, 255) if hit_jackpot else (245, 194, 58, 220)
        text_col = (26, 14, 2, 255) if hit_jackpot else (255, 230, 120, 255)
        draw.rounded_rectangle([bx0, by0, bx1, by1], radius=10, fill=fill, outline=outline, width=2)
        draw.text((bx0 + pad_x, by0 + pad_y - bb[1]), banner, font=fonts["banner"], fill=text_col)

    return img


def pocket_index_for_x(local_x: float) -> int:
    pocket_w = BOARD_W / len(POCKETS)
    raw = int(math.floor((local_x + BOARD_W / 2.0) / pocket_w))
    return max(0, min(len(POCKETS) - 1, raw))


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

    with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
        renderer.update_scene(data, camera="main", scene_option=opt)
        rgb = renderer.render().copy()

    fonts = {
        "title": load_font(18, bold=True),
        "hud": load_font(14, bold=True),
        "pill": load_font(13, bold=True),
        "tiny": load_font(9, bold=True),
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
        num_balls = max(1, min(8, len(players)))
    else:
        num_balls = max(1, min(8, int(req.get("num_balls", 3))))
        players = None

    seed = req.get("seed")
    rng = random.Random(seed) if seed is not None else random.Random()
    power_cfg = POWER_CONFIGS[power]

    # Build staggered spawn positions at the selected launch lane
    lane_x = LANE_XS[lane]
    ball_specs: list[dict] = []
    for i in range(num_balls):
        # Slight horizontal & vertical stagger so balls don't intersect at t=0
        spread_x = (i - (num_balls - 1) / 2.0) * 0.056
        bx = max(-BOARD_W / 2.0 + 0.06, min(BOARD_W / 2.0 - 0.06, lane_x + spread_x))
        bz = 0.62 + (i % 2) * 0.055
        ball_specs.append(
            {
                "index": i,
                "local_pos": [bx, 0.002, bz],
                "rgba": BALL_COLORS[i % len(BALL_COLORS)],
                "player": str(players[i]) if players else None,
            }
        )

    spec = build_spec("drop", lane, power, ball_specs)
    model = spec.compile()
    data = mujoco.MjData(model)

    # Apply initial launch velocities in world coordinates
    rot = board_rot_matrix()
    for b in ball_specs:
        i = b["index"]
        vx_local = rng.uniform(-power_cfg["vx_jitter"], power_cfg["vx_jitter"])
        vz_local = power_cfg["vz"] + rng.uniform(-0.20, 0.15)
        v_world = rot @ np.array([vx_local, 0.05, vz_local], dtype=np.float64)
        jnt_vel = data.joint(f"ball_jnt_{i}").qvel
        jnt_vel[0:3] = v_world
        jnt_vel[3:6] = [
            rng.uniform(-4.0, 4.0),
            rng.uniform(-4.0, 4.0),
            rng.uniform(-4.0, 4.0),
        ]

    # Spin the two motorized pinwheels
    for idx, (_wx, _wz, omega) in enumerate(PINWHEEL_CENTERS):
        data.actuator(f"pinwheel_motor_{idx}").ctrl = omega

    mujoco.mj_forward(model, data)
    anchors = compute_pocket_screen_anchors(model, data)

    opt = mujoco.MjvOption()
    opt.geomgroup[2] = False  # Hide collision-only front glass

    fonts = {
        "title": load_font(18, bold=True),
        "hud": load_font(14, bold=True),
        "pill": load_font(13, bold=True),
        "tiny": load_font(9, bold=True),
        "banner": load_font(22, bold=True),
    }

    steps_per_frame = max(1, int(round(1.0 / (FPS * TIMESTEP))))
    max_frames = int(round(MAX_SIM_SECONDS * FPS))
    hold_frames = int(round(HOLD_SECONDS * FPS))

    os.makedirs(os.path.dirname(os.path.abspath(output_mp4)), exist_ok=True)
    ffmpeg_cmd = [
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
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        output_mp4,
    ]

    settled_pockets: dict[int, int] = {}
    settle_counters = [0] * num_balls
    best_action_frame: Image.Image | None = None
    best_action_score = -1.0

    proc = subprocess.Popen(
        ffmpeg_cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin is not None

    try:
        with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
            for frame_idx in range(max_frames):
                for _ in range(steps_per_frame):
                    mujoco.mj_step(model, data)

                # Track ball positions in board-local coordinates
                mid_board_count = 0
                for i in range(num_balls):
                    lpos = world_to_local(data.body(f"ball_{i}").xpos)
                    vel = float(np.linalg.norm(data.joint(f"ball_jnt_{i}").qvel[0:3]))
                    if -0.45 <= lpos[2] <= 0.45:
                        mid_board_count += 1
                    if lpos[2] < POCKET_TOP_Z - 0.04 and vel < 0.16:
                        settle_counters[i] += 1
                        if settle_counters[i] >= 8 and i not in settled_pockets:
                            settled_pockets[i] = pocket_index_for_x(float(lpos[0]))
                    else:
                        settle_counters[i] = 0

                running_points = sum(
                    POCKETS[p]["multiplier"] * BASE_POINTS for p in settled_pockets.values()
                )
                hit_jackpot = any(POCKETS[p]["multiplier"] == 10 for p in settled_pockets.values())

                renderer.update_scene(data, camera="main", scene_option=opt)
                rgb = renderer.render().copy()
                img = Image.fromarray(rgb)
                draw_drop_hud(
                    img,
                    anchors,
                    settled_pockets,
                    running_points,
                    num_balls,
                    is_final_hold=False,
                    hit_jackpot=hit_jackpot,
                    fonts=fonts,
                )

                # Capture a vibrant mid-action keyframe when balls are bouncing among pegs/pinwheels
                action_score = mid_board_count * 10.0 + (1.0 if 15 <= frame_idx <= 75 else 0.0)
                if keyframe_png and action_score > best_action_score and frame_idx >= 12:
                    best_action_score = action_score
                    best_action_frame = img.copy()

                proc.stdin.write(img.tobytes())

                # Once all balls have settled, finish simulation early
                if len(settled_pockets) == num_balls and frame_idx >= 30:
                    break

            # Finalize any balls that didn't fully settle before timeout
            for i in range(num_balls):
                if i not in settled_pockets:
                    lpos = world_to_local(data.body(f"ball_{i}").xpos)
                    settled_pockets[i] = pocket_index_for_x(float(lpos[0]))

            total_points = sum(
                POCKETS[p]["multiplier"] * BASE_POINTS for p in settled_pockets.values()
            )
            hit_jackpot = any(POCKETS[p]["multiplier"] == 10 for p in settled_pockets.values())

            # Hold final 0.8s with celebration banner while pinwheels gently keep spinning
            for _ in range(hold_frames):
                for _ in range(steps_per_frame):
                    mujoco.mj_step(model, data)
                renderer.update_scene(data, camera="main", scene_option=opt)
                rgb = renderer.render().copy()
                img = Image.fromarray(rgb)
                draw_drop_hud(
                    img,
                    anchors,
                    settled_pockets,
                    total_points,
                    num_balls,
                    is_final_hold=True,
                    hit_jackpot=hit_jackpot,
                    fonts=fonts,
                )
                proc.stdin.write(img.tobytes())

            if keyframe_png:
                os.makedirs(os.path.dirname(os.path.abspath(keyframe_png)), exist_ok=True)
                (best_action_frame or img).save(keyframe_png, format="PNG")
    finally:
        proc.stdin.close()
        stderr_out = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"ffmpeg failed (exit {ret}): {stderr_out.strip()}")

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


def main() -> None:
    try:
        raw = sys.stdin.read()
        req = json.loads(raw) if raw.strip() else {}
        mode = str(req.get("mode", "preview")).lower()
        if mode == "preview":
            result = render_preview(req)
        elif mode == "drop":
            result = render_drop(req)
        else:
            raise ValueError(f"Unknown mode {mode!r}; expected 'preview' or 'drop'")
        print(json.dumps(result))
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        sys.exit(1)


if __name__ == "__main__":
    main()
