#!/usr/bin/env python3
"""3D Arcade Claw Machine simulator and renderer for Vivy using MuJoCo + ffmpeg.

Reads a JSON payload from stdin with one of two modes:
  - "mode": "preview"
      Builds the seeded claw machine cabinet, settles the prize pile (or loads
      saved prize poses), positions the 3-prong gantry claw at (claw_x, claw_y)
      with a laser crosshair on the pile below, renders a crisp 640x480 PNG to
      `output_png`, and prints JSON with `ok`, `png_path`, and `prizes`.
  - "mode": "drop"
      Starts from the exact saved prize poses + (claw_x, claw_y), physically
      lowers the gantry, closes the 3 articulated prongs, lifts, carries to the
      corner drop chute, releases, encodes a 640x480 @ 30fps H.264 MP4 via
      ffmpeg with an arcade HUD overlay, optionally writes `keyframe_png`, and
      prints JSON with `ok`, `won`, `near_miss`, `video_path`, and `prizes`.
"""

from __future__ import annotations

import json
import math
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

# Configure headless software OpenGL on Linux BEFORE importing mujoco.
# On macOS, leave MUJOCO_GL unset so native CGL/OpenGL is used.
if sys.platform.startswith("linux"):
    os.environ.setdefault("MUJOCO_GL", "osmesa")

import mujoco
import numpy as np
from PIL import Image, ImageDraw, ImageFont

WIDTH = 640
HEIGHT = 480
FPS = 30
TIMESTEP = 0.002  # 500 Hz physics

# Cabinet interior bounds (meters). Floor top is at Z = 0.0.
CAB_HALF_X = 0.36
CAB_HALF_Y = 0.32
CAB_HEIGHT = 0.88

# Corner drop chute at front-left: X in [-0.36, -0.14], Y in [-0.32, -0.10]
CHUTE_MAX_X = -0.14
CHUTE_MAX_Y = -0.10
CHUTE_CENTER_X = -0.25
CHUTE_CENTER_Y = -0.21
CHUTE_WALL_HEIGHT = 0.125

# Playable gantry travel bounds (meters) mapped from normalized [-1.0, 1.0].
GANTRY_MIN_X = -0.25
GANTRY_MAX_X = 0.27
GANTRY_MIN_Y = -0.22
GANTRY_MAX_Y = 0.23
CLAW_HOME_Z = 0.77  # Height of claw_head when z_slide = 0.0
PRONG_TIP_OFFSET_Z = 0.165  # Vertical distance from claw_head to prong tips

# Prize catalog for vibrant non-avatar prizes.
PRIZE_CATALOG: list[dict[str, Any]] = [
    {"name": "Golden Crown Plush", "emoji": "👑", "rarity": "Legendary", "color": [0.98, 0.78, 0.16], "shape": "sphere"},
    {"name": "Neon Cat Capsule", "emoji": "🐱", "rarity": "Epic", "color": [0.98, 0.32, 0.64], "shape": "capsule"},
    {"name": "Cyber Shiba", "emoji": "🐕", "rarity": "Rare", "color": [0.96, 0.56, 0.20], "shape": "sphere"},
    {"name": "Starlight Bear", "emoji": "🧸", "rarity": "Rare", "color": [0.46, 0.36, 0.96], "shape": "capsule"},
    {"name": "Mint Slime", "emoji": "🫧", "rarity": "Common", "color": [0.16, 0.86, 0.74], "shape": "sphere"},
    {"name": "Berry Bunny", "emoji": "🐰", "rarity": "Common", "color": [0.94, 0.42, 0.84], "shape": "capsule"},
    {"name": "Arcade Duck", "emoji": "🦆", "rarity": "Common", "color": [0.98, 0.88, 0.22], "shape": "sphere"},
    {"name": "Cobalt Robo", "emoji": "🤖", "rarity": "Rare", "color": [0.22, 0.64, 0.98], "shape": "capsule"},
    {"name": "Sakura Mochi", "emoji": "🍡", "rarity": "Common", "color": [0.98, 0.64, 0.74], "shape": "sphere"},
    {"name": "Emerald Frog", "emoji": "🐸", "rarity": "Common", "color": [0.24, 0.82, 0.42], "shape": "sphere"},
    {"name": "Cosmic Alien", "emoji": "👾", "rarity": "Epic", "color": [0.72, 0.26, 0.96], "shape": "capsule"},
    {"name": "Crimson Fox", "emoji": "🦊", "rarity": "Rare", "color": [0.94, 0.28, 0.28], "shape": "sphere"},
]


def clamp(v: float, lo: float, hi: float) -> float:
    return max(lo, min(hi, v))


def norm_to_gantry(claw_x: float, claw_y: float) -> tuple[float, float]:
    """Maps normalized [-1.0, 1.0] coordinates to cabinet gantry meters."""
    nx = clamp(float(claw_x), -1.0, 1.0)
    ny = clamp(float(claw_y), -1.0, 1.0)
    gx = 0.5 * (GANTRY_MIN_X + GANTRY_MAX_X) + nx * 0.5 * (GANTRY_MAX_X - GANTRY_MIN_X)
    gy = 0.5 * (GANTRY_MIN_Y + GANTRY_MAX_Y) + ny * 0.5 * (GANTRY_MAX_Y - GANTRY_MIN_Y)
    return gx, gy


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "/System/Library/Fonts/Supplemental/Arial Bold.ttf" if bold else "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf" if bold else "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf" if bold else "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ]
    for path in candidates:
        if os.path.isfile(path):
            try:
                return ImageFont.truetype(path, size=size)
            except Exception:
                continue
    return ImageFont.load_default()


def add_rgb_texture(spec: mujoco.MjSpec, name: str, arr: np.ndarray) -> str:
    h, w, c = arr.shape
    tex = spec.add_texture(
        name=name,
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        width=w,
        height=h,
        nchannel=c,
    )
    tex.data = np.ascontiguousarray(arr, dtype=np.uint8).tobytes()
    return name


def make_floor_texture(size: int = 256) -> np.ndarray:
    """Dark neon-arcade checkered floor with subtle cyan/magenta grid accents."""
    y, x = np.mgrid[0:size, 0:size]
    tile = 32
    checker = ((x // tile) + (y // tile)) % 2
    img = np.zeros((size, size, 3), dtype=np.uint8)
    img[checker == 0] = [26, 24, 48]
    img[checker == 1] = [36, 32, 66]

    # Subtle glowing grid lines every 32px
    grid = (x % tile < 2) | (y % tile < 2)
    img[grid] = [56, 68, 118]
    return img


def make_backwall_texture(width: int = 512, height: int = 512) -> np.ndarray:
    """Vibrant synthwave/arcade back wall with subtle starbursts and neon stripes."""
    img = Image.new("RGB", (width, height), (18, 14, 38))
    draw = ImageDraw.Draw(img)

    # Vertical gradient from deep purple-navy at top to warm magenta-indigo near base.
    for row in range(height):
        t = row / max(1, height - 1)
        r = int(16 + 44 * (t ** 1.6))
        g = int(14 + 18 * (1.0 - abs(t - 0.55) * 1.8))
        b = int(42 + 48 * (1.0 - t * 0.4))
        draw.line([(0, row), (width, row)], fill=(clamp_u8(r), clamp_u8(g), clamp_u8(b)))

    # Retro arcade diagonal neon stripes in the background
    for offset in range(-height, width, 64):
        draw.line([(offset, height), (offset + height // 2, 0)], fill=(38, 28, 78), width=6)

    # Neon marquee accent bars near top
    draw.rectangle([20, 26, width - 20, 36], fill=(0, 232, 255))
    draw.rectangle([20, 44, width - 20, 50], fill=(255, 58, 162))

    # Subtle glowing arcade title on back glass
    font_big = load_font(44, bold=True)
    font_sub = load_font(20, bold=True)
    title = "VIVY ARCADE"
    tb = draw.textbbox((0, 0), title, font=font_big)
    tw = tb[2] - tb[0]
    tx = (width - tw) // 2
    draw.text((tx + 2, 74), title, font=font_big, fill=(255, 46, 151))
    draw.text((tx, 72), title, font=font_big, fill=(130, 248, 255))

    sub = "- 3D CLAW CATCHER -"
    sb = draw.textbbox((0, 0), sub, font=font_sub)
    sw = sb[2] - sb[0]
    draw.text(((width - sw) // 2, 130), sub, font=font_sub, fill=(255, 214, 72))

    # Decorative stars
    stars = [(65, 190, 8), (445, 185, 9), (90, 310, 6), (420, 325, 7), (256, 210, 5)]
    for sx, sy, sr in stars:
        draw.ellipse([sx - sr, sy - sr, sx + sr, sy + sr], fill=(255, 224, 102))

    return np.asarray(img, dtype=np.uint8)


def clamp_u8(v: float) -> int:
    return int(max(0, min(255, round(v))))


def make_prize_texture(
    color: list[float],
    avatar_png: str | None,
    index: int,
    rarity: str,
    size: int = 128,
) -> np.ndarray:
    """Creates a crisp capsule/plushie texture (avatar-wrapped or stylized kawaii face)."""
    base_rgb = tuple(clamp_u8(c * 255.0) for c in color[:3])
    light_rgb = tuple(clamp_u8(c * 255.0 * 0.55 + 115.0) for c in color[:3])
    dark_rgb = tuple(clamp_u8(c * 255.0 * 0.55) for c in color[:3])

    if avatar_png and os.path.isfile(avatar_png):
        try:
            with Image.open(avatar_png) as src:
                av = src.convert("RGB")
                w, h = av.size
                side = min(w, h)
                av = av.crop(((w - side) // 2, (h - side) // 2, (w + side) // 2, (h + side) // 2))
                # Place avatar centered inside a glossy gachapon capsule band.
                canvas = Image.new("RGB", (size, size), base_rgb)
                draw = ImageDraw.Draw(canvas)
                # Bottom half frosted white gachapon shell
                draw.rectangle([0, int(size * 0.78), size, size], fill=(242, 245, 252))
                draw.rectangle([0, int(size * 0.74), size, int(size * 0.80)], fill=(255, 220, 80))
                av_size = int(size * 0.66)
                av = av.resize((av_size, av_size), Image.Resampling.LANCZOS)
                off = (size - av_size) // 2
                canvas.paste(av, (off, int(size * 0.06)))
                draw.rectangle(
                    [off - 2, int(size * 0.06) - 2, off + av_size + 1, int(size * 0.06) + av_size + 1],
                    outline=(255, 255, 255),
                    width=3,
                )
                return np.asarray(canvas, dtype=np.uint8)
        except Exception:
            pass

    # Stylized kawaii plushie / gachapon capsule texture
    img = Image.new("RGB", (size, size), base_rgb)
    draw = ImageDraw.Draw(img)

    # Two-tone gachapon equatorial band
    draw.rectangle([0, int(size * 0.66), size, size], fill=(244, 244, 250))
    draw.rectangle([0, int(size * 0.62), size, int(size * 0.69)], fill=dark_rgb)

    # Gloss highlight stripe near top
    draw.ellipse([int(size * 0.15), int(size * 0.08), int(size * 0.85), int(size * 0.24)], fill=light_rgb)

    # Cute face in the upper-middle band
    eye_y = int(size * 0.36)
    draw.ellipse([int(size * 0.28), eye_y - 7, int(size * 0.39), eye_y + 7], fill=(24, 22, 34))
    draw.ellipse([int(size * 0.61), eye_y - 7, int(size * 0.72), eye_y + 7], fill=(24, 22, 34))
    # Eye sparkles
    draw.ellipse([int(size * 0.31), eye_y - 5, int(size * 0.35), eye_y - 1], fill=(255, 255, 255))
    draw.ellipse([int(size * 0.64), eye_y - 5, int(size * 0.68), eye_y - 1], fill=(255, 255, 255))
    # Rosy cheeks
    draw.ellipse([int(size * 0.17), eye_y + 5, int(size * 0.29), eye_y + 13], fill=(255, 148, 168))
    draw.ellipse([int(size * 0.71), eye_y + 5, int(size * 0.83), eye_y + 13], fill=(255, 148, 168))
    # Happy smile
    draw.arc([int(size * 0.40), eye_y + 4, int(size * 0.60), eye_y + 19], start=15, end=165, fill=(32, 24, 34), width=3)

    # Gold star badge for Epic/Legendary prizes
    if rarity in ("Epic", "Legendary"):
        draw.ellipse([int(size * 0.43), int(size * 0.74), int(size * 0.57), int(size * 0.88)], fill=(255, 210, 48))

    return np.asarray(img, dtype=np.uint8)


def generate_initial_prizes(
    seed: int,
    avatars: list[dict[str, Any]] | None = None,
    count: int = 11,
) -> list[dict[str, Any]]:
    """Deterministically creates the prize list and initial spawn positions."""
    rng = np.random.default_rng(int(seed) & 0xFFFFFFFF)
    avatars = avatars or []

    # Choose prizes from catalog, mixing in any provided server member avatars.
    indices = rng.permutation(len(PRIZE_CATALOG)).tolist()
    prizes: list[dict[str, Any]] = []

    # Spawn grid slots outside the front-left drop chute so they settle into a rich pile.
    base_slots = [
        (0.02, -0.14), (0.16, -0.14), (0.26, -0.08),
        (-0.02, 0.00), (0.12, 0.01), (0.24, 0.06),
        (-0.22, 0.08), (-0.08, 0.14), (0.06, 0.15),
        (0.20, 0.18), (-0.18, 0.20), (0.02, -0.04),
    ]
    rng.shuffle(base_slots)

    for i in range(count):
        cat = PRIZE_CATALOG[indices[i % len(indices)]]
        name = cat["name"]
        emoji = cat["emoji"]
        rarity = cat["rarity"]
        color = list(cat["color"])
        shape = cat["shape"]
        avatar_png = None

        if i < len(avatars) and isinstance(avatars[i], dict):
            av_name = str(avatars[i].get("name", "")).strip()
            av_path = avatars[i].get("avatar_png")
            if av_name:
                name = f"{av_name} Plush"
                emoji = "🧸"
                rarity = "Rare" if i > 0 else "Epic"
            if isinstance(av_path, str) and av_path:
                avatar_png = av_path

        sx, sy = base_slots[i % len(base_slots)]
        jx = float(rng.uniform(-0.022, 0.022))
        jy = float(rng.uniform(-0.022, 0.022))
        layer = i // 7
        sz = 0.075 + layer * 0.11 + float(rng.uniform(0.0, 0.025))
        radius = 0.048 if shape == "capsule" else 0.052

        # Keep spawn strictly outside the chute opening.
        px = clamp(sx + jx, -0.28, 0.28)
        py = clamp(sy + jy, -0.24, 0.24)
        if px < CHUTE_MAX_X + 0.06 and py < CHUTE_MAX_Y + 0.06:
            px = abs(px) + 0.05

        # Random gentle orientation quaternion
        yaw = float(rng.uniform(-math.pi, math.pi))
        pitch = float(rng.uniform(-0.35, 0.35))
        q = np.zeros(4, dtype=np.float64)
        mujoco.mju_euler2Quat(q, np.array([pitch, 0.0, yaw], dtype=np.float64), "xyz")

        prizes.append(
            {
                "id": i,
                "name": name,
                "emoji": emoji,
                "rarity": rarity,
                "color": color,
                "shape": shape,
                "radius": radius,
                "avatar_png": avatar_png,
                "qpos": [px, py, sz, float(q[0]), float(q[1]), float(q[2]), float(q[3])],
            }
        )

    return prizes


def build_claw_spec(
    prizes: list[dict[str, Any]],
    show_laser: bool,
    laser_target_z: float = 0.06,
) -> mujoco.MjSpec:
    """Builds the complete MuJoCo MjSpec for the 3D arcade claw machine."""
    spec = mujoco.MjSpec()
    spec.modelname = "arcade_claw_machine"

    # Baseline physics tuning (implicitfast, elliptic cones, proper armature/damping).
    spec.option.timestep = TIMESTEP
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.solmix = mujoco.mjtSolMix.mjSOLMIX_SERIES
    spec.option.fricmix = mujoco.mjtFricMix.mjFRICMIX_GEOMETRIC
    spec.option.impratio = 10.0
    spec.option.gravity = [0.0, 0.0, -9.81]

    spec.default.geom.solref = [0.006, 1.0]
    spec.default.geom.friction = [0.85, 0.015, 0.001]
    spec.default.joint.armature = 0.008
    jnt_vec = isinstance(spec.default.joint.damping, np.ndarray)

    def jval(v: float) -> Any:
        return [v, v, v] if jnt_vec else v

    spec.default.joint.damping = jval(0.12)

    # Single visual configuration block.
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.global_.fovy = 42.0
    spec.visual.map.znear = 0.05
    spec.visual.map.zfar = 20.0
    spec.visual.quality.shadowsize = 2048
    spec.visual.headlight.ambient = [0.24, 0.24, 0.30]
    spec.visual.headlight.diffuse = [0.30, 0.30, 0.34]
    spec.visual.headlight.specular = [0.16, 0.16, 0.20]

    # Dark neon arcade room skybox.
    spec.add_texture(
        name="arcade_sky",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.07, 0.05, 0.16],
        rgb2=[0.02, 0.02, 0.05],
        width=256,
        height=256,
    )

    # Bright interior arcade cabinet lighting (overhead LEDs + warm key + neon rim).
    spec.worldbody.add_light(
        name="cabinet_top_led",
        pos=[0.0, -0.05, 1.35],
        dir=[0.0, 0.05, -1.0],
        diffuse=[0.85, 0.85, 0.92],
        specular=[0.35, 0.35, 0.40],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="front_fill",
        pos=[0.55, -1.25, 0.78],
        dir=[-0.35, 0.85, -0.35],
        diffuse=[0.48, 0.50, 0.62],
        specular=[0.18, 0.18, 0.22],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="neon_pink_accent",
        pos=[-0.85, -0.45, 0.65],
        dir=[0.75, 0.35, -0.55],
        diffuse=[0.42, 0.18, 0.36],
        specular=[0.20, 0.10, 0.18],
        castshadow=False,
    )

    # Floor & back wall textures.
    add_rgb_texture(spec, "floor_tex", make_floor_texture(256))
    floor_mat = spec.add_material(name="floor_mat")
    floor_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "floor_tex"
    floor_mat.specular = 0.25
    floor_mat.shininess = 0.4
    floor_mat.texuniform = True
    floor_mat.texrepeat = [2.5, 2.5]

    add_rgb_texture(spec, "backwall_tex", make_backwall_texture(512, 512))
    back_mat = spec.add_material(name="back_mat")
    back_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "backwall_tex"
    back_mat.specular = 0.12
    back_mat.shininess = 0.2
    back_mat.texuniform = False
    back_mat.texrepeat = [1.0, 1.0]

    # --- Static Cabinet Geometry ---
    # 1. Main floor slabs (leaving a real open drop chute at front-left).
    floor_thick = 0.025
    # Right slab: X in [-0.14, 0.36], Y in [-0.32, 0.32]
    rx_mid = 0.5 * (CHUTE_MAX_X + CAB_HALF_X)
    rx_half = 0.5 * (CAB_HALF_X - CHUTE_MAX_X)
    spec.worldbody.add_geom(
        name="floor_right",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[rx_mid, 0.0, -floor_thick],
        size=[rx_half, CAB_HALF_Y, floor_thick],
        material="floor_mat",
        friction=[0.85, 0.02, 0.002],
    )
    # Back-left slab: X in [-0.36, -0.14], Y in [-0.10, 0.32]
    blx_mid = 0.5 * (-CAB_HALF_X + CHUTE_MAX_X)
    blx_half = 0.5 * (CHUTE_MAX_X - (-CAB_HALF_X))
    bly_mid = 0.5 * (CHUTE_MAX_Y + CAB_HALF_Y)
    bly_half = 0.5 * (CAB_HALF_Y - CHUTE_MAX_Y)
    spec.worldbody.add_geom(
        name="floor_backleft",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[blx_mid, bly_mid, -floor_thick],
        size=[blx_half, bly_half, floor_thick],
        material="floor_mat",
        friction=[0.85, 0.02, 0.002],
    )

    # Chute collection bin floor below the chute hole.
    spec.worldbody.add_geom(
        name="chute_bin_floor",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CHUTE_CENTER_X, CHUTE_CENTER_Y, -0.22],
        size=[0.14, 0.14, 0.02],
        rgba=[0.08, 0.16, 0.24, 1.0],
    )
    # Glowing neon rim around the chute top opening!
    chute_wall_t = 0.008
    # Right inner wall of chute (at X = CHUTE_MAX_X)
    spec.worldbody.add_geom(
        name="chute_wall_right",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CHUTE_MAX_X + chute_wall_t, CHUTE_CENTER_Y, CHUTE_WALL_HEIGHT * 0.5 - 0.02],
        size=[chute_wall_t, 0.11, CHUTE_WALL_HEIGHT * 0.5 + 0.02],
        rgba=[0.18, 0.92, 0.96, 0.36],
    )
    # Back inner wall of chute (at Y = CHUTE_MAX_Y)
    spec.worldbody.add_geom(
        name="chute_wall_back",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CHUTE_CENTER_X, CHUTE_MAX_Y + chute_wall_t, CHUTE_WALL_HEIGHT * 0.5 - 0.02],
        size=[0.11, chute_wall_t, CHUTE_WALL_HEIGHT * 0.5 + 0.02],
        rgba=[0.18, 0.92, 0.96, 0.36],
    )
    # Bright glowing cyan top trim bars on the chute lip (visual only)
    spec.worldbody.add_geom(
        name="chute_rim_right",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CHUTE_MAX_X + chute_wall_t, CHUTE_CENTER_Y, CHUTE_WALL_HEIGHT],
        size=[0.011, 0.115, 0.008],
        rgba=[0.0, 0.95, 1.0, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    spec.worldbody.add_geom(
        name="chute_rim_back",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CHUTE_CENTER_X, CHUTE_MAX_Y + chute_wall_t, CHUTE_WALL_HEIGHT],
        size=[0.115, 0.011, 0.008],
        rgba=[0.0, 0.95, 1.0, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )

    # 2. Arcade cabinet walls (back wall textured, side/front glass walls).
    wall_t = 0.014
    spec.worldbody.add_geom(
        name="wall_back",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, CAB_HALF_Y + wall_t, CAB_HEIGHT * 0.5],
        size=[CAB_HALF_X + wall_t, wall_t, CAB_HEIGHT * 0.5],
        material="back_mat",
    )
    # Left and right translucent glass walls
    spec.worldbody.add_geom(
        name="wall_left",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[-(CAB_HALF_X + wall_t), 0.0, CAB_HEIGHT * 0.5],
        size=[wall_t, CAB_HALF_Y, CAB_HEIGHT * 0.5],
        rgba=[0.65, 0.88, 1.0, 0.14],
    )
    spec.worldbody.add_geom(
        name="wall_right",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[CAB_HALF_X + wall_t, 0.0, CAB_HEIGHT * 0.5],
        size=[wall_t, CAB_HALF_Y, CAB_HEIGHT * 0.5],
        rgba=[0.65, 0.88, 1.0, 0.14],
    )
    # Front glass wall: invisible collision plane so camera view is crystal clear!
    spec.worldbody.add_geom(
        name="wall_front_collider",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -(CAB_HALF_Y + wall_t), CAB_HEIGHT * 0.5],
        size=[CAB_HALF_X + wall_t, wall_t, CAB_HEIGHT * 0.5],
        rgba=[0.8, 0.95, 1.0, 0.0],
    )

    # 3. Neon corner pillars, base cabinet skirt, and top arcade marquee frame (visual only).
    pillar_coords = [
        (-CAB_HALF_X - 0.015, -CAB_HALF_Y - 0.015),
        (CAB_HALF_X + 0.015, -CAB_HALF_Y - 0.015),
        (-CAB_HALF_X - 0.015, CAB_HALF_Y + 0.015),
        (CAB_HALF_X + 0.015, CAB_HALF_Y + 0.015),
    ]
    for idx, (px, py) in enumerate(pillar_coords):
        spec.worldbody.add_geom(
            name=f"pillar_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px, py, CAB_HEIGHT * 0.5 - 0.06],
            size=[0.022, 0.022, CAB_HEIGHT * 0.5 + 0.06],
            rgba=[0.16, 0.14, 0.28, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Neon LED strip along the front-facing inner edge of each corner pillar
        sx = 0.014 if px < 0 else -0.014
        sy = -0.020 if py < 0 else 0.0
        strip_color = [1.0, 0.18, 0.62, 1.0] if idx % 2 == 0 else [0.0, 0.92, 1.0, 1.0]
        spec.worldbody.add_geom(
            name=f"pillar_led_{idx}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[px + sx, py + sy, CAB_HEIGHT * 0.5],
            size=[0.006, 0.007, CAB_HEIGHT * 0.46],
            rgba=strip_color,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # Bottom arcade cabinet console apron & neon trim
    spec.worldbody.add_geom(
        name="base_apron_front",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -CAB_HALF_Y - 0.012, -0.14],
        size=[CAB_HALF_X + 0.035, 0.022, 0.12],
        rgba=[0.14, 0.12, 0.26, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    spec.worldbody.add_geom(
        name="base_neon_bar",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -CAB_HALF_Y - 0.032, -0.025],
        size=[CAB_HALF_X + 0.03, 0.008, 0.012],
        rgba=[1.0, 0.22, 0.64, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    # Top canopy rail frame & fixed Y gantry tracks
    spec.worldbody.add_geom(
        name="top_trim_front",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -CAB_HALF_Y - 0.012, CAB_HEIGHT + 0.01],
        size=[CAB_HALF_X + 0.035, 0.024, 0.028],
        rgba=[0.18, 0.14, 0.34, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    spec.worldbody.add_geom(
        name="top_neon_bar",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, -CAB_HALF_Y - 0.034, CAB_HEIGHT - 0.005],
        size=[CAB_HALF_X + 0.025, 0.006, 0.009],
        rgba=[0.0, 0.94, 1.0, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    for side_idx, rx in enumerate([-CAB_HALF_X + 0.02, CAB_HALF_X - 0.02]):
        spec.worldbody.add_geom(
            name=f"y_rail_{side_idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[rx, 0.0, CAB_HEIGHT - 0.05],
            euler=[90.0, 0.0, 0.0],
            size=[0.011, CAB_HALF_Y - 0.01, 0.0],
            rgba=[0.78, 0.82, 0.90, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    # --- Articulated 3-Prong Gantry Claw (declared BEFORE prizes for O(N) Cholesky) ---
    gantry_y = spec.worldbody.add_body(name="gantry_y", pos=[0.0, 0.0, CAB_HEIGHT - 0.05])
    gantry_y.add_joint(
        name="slide_y",
        type=mujoco.mjtJoint.mjJNT_SLIDE,
        axis=[0.0, 1.0, 0.0],
        range=[-0.28, 0.28],
        armature=0.05,
        damping=2.0,
    )
    gantry_y.add_geom(
        name="bridge_bar",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, 0.0],
        euler=[0.0, 90.0, 0.0],
        size=[0.012, CAB_HALF_X - 0.02, 0.0],
        rgba=[0.84, 0.88, 0.94, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.15,
    )

    gantry_x = gantry_y.add_body(name="gantry_x", pos=[0.0, 0.0, -0.02])
    gantry_x.add_joint(
        name="slide_x",
        type=mujoco.mjtJoint.mjJNT_SLIDE,
        axis=[1.0, 0.0, 0.0],
        range=[-0.30, 0.30],
        armature=0.05,
        damping=2.0,
    )
    gantry_x.add_geom(
        name="trolley_box",
        type=mujoco.mjtGeom.mjGEOM_BOX,
        pos=[0.0, 0.0, 0.0],
        size=[0.044, 0.044, 0.022],
        rgba=[0.96, 0.24, 0.56, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.15,
    )

    # Preview-mode laser sight & target crosshair directly beneath the trolley.
    if show_laser:
        top_z = CLAW_HOME_Z - 0.05
        beam_h = max(0.05, (top_z - laser_target_z) * 0.5)
        beam_mid_z = (laser_target_z + top_z) * 0.5 - (CAB_HEIGHT - 0.07)
        gantry_x.add_geom(
            name="laser_beam",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, beam_mid_z],
            size=[0.004, beam_h, 0.0],
            rgba=[1.0, 0.16, 0.32, 0.55],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        dot_z = laser_target_z + 0.008 - (CAB_HEIGHT - 0.07)
        gantry_x.add_geom(
            name="laser_dot_core",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, dot_z],
            size=[0.018, 0.004, 0.0],
            rgba=[1.0, 0.15, 0.28, 0.95],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        gantry_x.add_geom(
            name="laser_dot_ring",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, dot_z - 0.001],
            size=[0.048, 0.0025, 0.0],
            rgba=[0.0, 0.95, 1.0, 0.52],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    claw_head = gantry_x.add_body(name="claw_head", pos=[0.0, 0.0, CLAW_HOME_Z - (CAB_HEIGHT - 0.07)])
    claw_head.add_joint(
        name="slide_z",
        type=mujoco.mjtJoint.mjJNT_SLIDE,
        axis=[0.0, 0.0, 1.0],
        range=[-0.64, 0.02],
        armature=0.04,
        damping=2.2,
    )
    # Retracting cable rod rising up into the trolley (visual only)
    claw_head.add_geom(
        name="claw_cable",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, 0.32],
        size=[0.0055, 0.32, 0.0],
        rgba=[0.72, 0.76, 0.84, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    # Metallic dome hub of the claw
    claw_head.add_geom(
        name="claw_hub",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, 0.0],
        size=[0.036, 0.022, 0.0],
        rgba=[0.84, 0.88, 0.94, 1.0],
        mass=0.20,
    )
    claw_head.add_geom(
        name="claw_hub_cap",
        type=mujoco.mjtGeom.mjGEOM_SPHERE,
        pos=[0.0, 0.0, -0.018],
        size=[0.032, 0.0, 0.0],
        rgba=[0.0, 0.86, 0.96, 1.0],
        contype=0,
        conaffinity=0,
        mass=0.0,
    )

    # 3 articulated prongs spaced 120° around Z.
    for p_idx in range(3):
        angle_deg = p_idx * 120.0 + 30.0
        rad = math.radians(angle_deg)
        mount_r = 0.032
        mx = math.cos(rad) * mount_r
        my = math.sin(rad) * mount_r

        prong = claw_head.add_body(
            name=f"prong_{p_idx}",
            pos=[mx, my, -0.016],
            euler=[0.0, 0.0, angle_deg],
        )
        # Positive rotation around -Y swings the -Z prong outward in +X (open).
        prong.add_joint(
            name=f"prong_hinge_{p_idx}",
            type=mujoco.mjtJoint.mjJNT_HINGE,
            axis=[0.0, -1.0, 0.0],
            range=[-0.32, 0.72],
            armature=0.006,
            damping=0.08,
        )
        # Upper prong arm: angles outward (+X) and downward (-Z)
        prong.add_geom(
            name=f"prong_upper_{p_idx}",
            type=mujoco.mjtGeom.mjGEOM_CAPSULE,
            fromto=[0.0, 0.0, 0.0, 0.056, 0.0, -0.072],
            size=[0.0085, 0.0, 0.0],
            rgba=[0.86, 0.90, 0.96, 1.0],
            mass=0.03,
            condim=4,
            friction=[1.1, 0.02, 0.001],
        )
        # Lower curved hook: angles inward (-X) and downward (-Z) to cradle prizes
        prong.add_geom(
            name=f"prong_lower_{p_idx}",
            type=mujoco.mjtGeom.mjGEOM_CAPSULE,
            fromto=[0.056, 0.0, -0.072, 0.018, 0.0, -0.148],
            size=[0.0085, 0.0, 0.0],
            rgba=[0.86, 0.90, 0.96, 1.0],
            mass=0.03,
            condim=4,
            friction=[1.3, 0.025, 0.002],
        )
        # High-friction rubberized neon grip tip
        prong.add_geom(
            name=f"prong_tip_{p_idx}",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            pos=[0.015, 0.0, -0.150],
            size=[0.012, 0.0, 0.0],
            rgba=[1.0, 0.24, 0.54, 1.0],
            mass=0.015,
            condim=4,
            friction=[1.6, 0.03, 0.002],
        )

    # Actuators (explicitly setting trntype=mjTRN_JOINT per spec_editing skill).
    for act_name, jnt_name, kp, flim, crange in [
        ("act_y", "slide_y", 380.0, 45.0, [-0.28, 0.28]),
        ("act_x", "slide_x", 380.0, 45.0, [-0.30, 0.30]),
        ("act_z", "slide_z", 320.0, 50.0, [-0.64, 0.02]),
    ]:
        act = spec.add_actuator(
            name=act_name,
            target=jnt_name,
            trntype=mujoco.mjtTrn.mjTRN_JOINT,
        )
        act.set_to_position(kp=kp, dampratio=1.0)
        act.forcelimited = True
        act.forcerange = [-flim, flim]
        act.ctrllimited = True
        act.ctrlrange = crange

    for p_idx in range(3):
        act = spec.add_actuator(
            name=f"act_prong_{p_idx}",
            target=f"prong_hinge_{p_idx}",
            trntype=mujoco.mjtTrn.mjTRN_JOINT,
        )
        act.set_to_position(kp=14.0, dampratio=1.0)
        act.forcelimited = True
        # Realistic arcade grip torque: lifts centered prizes reliably, but off-center grabs can slip!
        act.forcerange = [-2.8, 2.8]
        act.ctrllimited = True
        act.ctrlrange = [-0.32, 0.72]

    # --- Prize Bodies ---
    for i, prize in enumerate(prizes):
        qpos = prize["qpos"]
        radius = float(prize.get("radius", 0.050))
        shape = str(prize.get("shape", "sphere"))
        color = prize.get("color", [0.95, 0.4, 0.7])
        rarity = str(prize.get("rarity", "Common"))
        avatar_png = prize.get("avatar_png")

        tex_arr = make_prize_texture(color, avatar_png, i, rarity, size=128)
        tex_name = f"prize_tex_{i}"
        add_rgb_texture(spec, tex_name, tex_arr)
        mat = spec.add_material(name=f"prize_mat_{i}")
        mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = tex_name
        mat.specular = 0.38
        mat.shininess = 0.55

        body = spec.worldbody.add_body(
            name=f"prize_{i}",
            pos=[float(qpos[0]), float(qpos[1]), float(qpos[2])],
            quat=[float(qpos[3]), float(qpos[4]), float(qpos[5]), float(qpos[6])],
        )
        body.add_freejoint(name=f"prize_jnt_{i}")

        if shape == "capsule":
            body.add_geom(
                name=f"prize_geom_{i}",
                type=mujoco.mjtGeom.mjGEOM_CAPSULE,
                size=[radius * 0.86, radius * 0.42, 0.0],
                material=f"prize_mat_{i}",
                mass=0.075,
                condim=4,
                friction=[1.0, 0.02, 0.002],
            )
        else:
            body.add_geom(
                name=f"prize_geom_{i}",
                type=mujoco.mjtGeom.mjGEOM_SPHERE,
                size=[radius, 0.0, 0.0],
                material=f"prize_mat_{i}",
                mass=0.078,
                condim=4,
                friction=[1.0, 0.02, 0.002],
            )

    return spec


def make_camera(azimuth: float = 90.0, elevation: float = -18.0, distance: float = 1.52) -> mujoco.MjvCamera:
    """Front-angled arcade cabinet camera looking squarely into the glass box."""
    cam = mujoco.MjvCamera()
    cam.type = mujoco.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = [0.0, 0.0, 0.36]
    cam.distance = distance
    cam.azimuth = azimuth
    cam.elevation = elevation
    return cam


def surface_height_under_claw(prizes: list[dict[str, Any]], gx: float, gy: float) -> float:
    """Estimates the highest prize top (or floor) directly beneath (gx, gy)."""
    best_z = 0.01
    for p in prizes:
        px, py, pz = float(p["qpos"][0]), float(p["qpos"][1]), float(p["qpos"][2])
        r = float(p.get("radius", 0.05))
        if math.hypot(px - gx, py - gy) <= r * 1.45:
            best_z = max(best_z, pz + r)
    return best_z


def extract_prizes_state(
    prizes: list[dict[str, Any]],
    data: mujoco.MjData,
) -> list[dict[str, Any]]:
    """Reads current world qpos for every prize body via named access."""
    out: list[dict[str, Any]] = []
    for i, prize in enumerate(prizes):
        q = data.joint(f"prize_jnt_{i}").qpos.copy()
        entry = dict(prize)
        entry["qpos"] = [round(float(v), 5) for v in q]
        out.append(entry)
    return out


def draw_hud(
    frame: np.ndarray,
    status_text: str,
    accent_rgb: tuple[int, int, int],
    claw_x: float,
    claw_y: float,
    bottom_hint: str | None = None,
    banner: tuple[str, tuple[int, int, int]] | None = None,
) -> np.ndarray:
    """Overlays a clean neon arcade HUD onto a 640x480 RGB frame."""
    img = Image.fromarray(frame).convert("RGBA")
    overlay = Image.new("RGBA", img.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    font_title = load_font(17, bold=True)
    font_small = load_font(13, bold=True)
    font_banner = load_font(28, bold=True)

    # Top translucent bar
    draw.rectangle([0, 0, WIDTH, 36], fill=(12, 10, 26, 200))
    draw.rectangle([0, 35, WIDTH, 38], fill=(*accent_rgb, 240))

    draw.text((14, 9), "CLAW MACHINE", font=font_title, fill=(245, 248, 255, 255))

    # Status pill in center
    sb = draw.textbbox((0, 0), status_text, font=font_small)
    sw = sb[2] - sb[0]
    sx = (WIDTH - sw) // 2
    draw.rounded_rectangle([sx - 12, 7, sx + sw + 12, 29], radius=8, fill=(*accent_rgb, 230))
    draw.text((sx, 10), status_text, font=font_small, fill=(14, 12, 24, 255))

    # Coordinate badge on right
    coord_txt = f"X {claw_x:+.2f}  Y {claw_y:+.2f}"
    cb = draw.textbbox((0, 0), coord_txt, font=font_small)
    cw = cb[2] - cb[0]
    draw.text((WIDTH - cw - 14, 11), coord_txt, font=font_small, fill=(170, 235, 255, 255))

    # Optional bottom hint bar (used in preview mode)
    if bottom_hint:
        draw.rectangle([0, HEIGHT - 28, WIDTH, HEIGHT], fill=(12, 10, 26, 185))
        hb = draw.textbbox((0, 0), bottom_hint, font=font_small)
        hw = hb[2] - hb[0]
        draw.text(((WIDTH - hw) // 2, HEIGHT - 21), bottom_hint, font=font_small, fill=(215, 224, 245, 255))

    # Optional center victory/miss banner
    if banner:
        b_text, b_color = banner
        bb = draw.textbbox((0, 0), b_text, font=font_banner)
        bw = bb[2] - bb[0]
        bh = bb[3] - bb[1]
        bx = (WIDTH - bw) // 2
        by = (HEIGHT - bh) // 2 - 14
        draw.rounded_rectangle(
            [bx - 24, by - 14, bx + bw + 24, by + bh + 16],
            radius=14,
            fill=(14, 12, 28, 225),
            outline=(*b_color, 255),
            width=3,
        )
        draw.text((bx, by), b_text, font=font_banner, fill=(*b_color, 255))

    composed = Image.alpha_composite(img, overlay).convert("RGB")
    return np.asarray(composed, dtype=np.uint8)


def run_preview(payload: dict[str, Any]) -> dict[str, Any]:
    seed = int(payload.get("seed", 42))
    claw_x = clamp(float(payload.get("claw_x", 0.0)), -1.0, 1.0)
    claw_y = clamp(float(payload.get("claw_y", 0.0)), -1.0, 1.0)
    output_png = str(payload.get("output_png", ""))
    if not output_png:
        raise ValueError("preview mode requires output_png")

    raw_prizes = payload.get("prizes")
    needs_settle = not (isinstance(raw_prizes, list) and len(raw_prizes) > 0)
    if needs_settle:
        prizes = generate_initial_prizes(seed=seed, avatars=payload.get("avatars"))
    else:
        prizes = raw_prizes

    gx, gy = norm_to_gantry(claw_x, claw_y)

    # If initial spawn, settle the prize pile first so laser height is exact.
    if needs_settle:
        settle_spec = build_claw_spec(prizes, show_laser=False)
        model = settle_spec.compile()
        data = mujoco.MjData(model)
        data.joint("slide_x").qpos = gx
        data.joint("slide_y").qpos = gy
        data.joint("slide_z").qpos = 0.0
        for p_idx in range(3):
            data.joint(f"prong_hinge_{p_idx}").qpos = 0.42
            data.actuator(f"act_prong_{p_idx}").ctrl = 0.42
        data.actuator("act_x").ctrl = gx
        data.actuator("act_y").ctrl = gy
        data.actuator("act_z").ctrl = 0.0
        mujoco.mj_forward(model, data)

        # 0.7s of settling (350 steps) — fast and lets all prizes come to rest.
        for _ in range(350):
            mujoco.mj_step(model, data)
        prizes = extract_prizes_state(prizes, data)

    # Build preview spec with exact laser crosshair height on top of the pile.
    laser_z = surface_height_under_claw(prizes, gx, gy)
    spec = build_claw_spec(prizes, show_laser=True, laser_target_z=laser_z)
    model = spec.compile()
    data = mujoco.MjData(model)

    data.joint("slide_x").qpos = gx
    data.joint("slide_y").qpos = gy
    data.joint("slide_z").qpos = 0.0
    for p_idx in range(3):
        data.joint(f"prong_hinge_{p_idx}").qpos = 0.42
    mujoco.mj_forward(model, data)

    cam = make_camera(azimuth=90.0, elevation=-17.5, distance=1.50)
    with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
        renderer.update_scene(data, camera=cam)
        rgb = renderer.render().copy()

    hud_rgb = draw_hud(
        rgb,
        status_text="AIMING",
        accent_rgb=(0, 232, 255),
        claw_x=claw_x,
        claw_y=claw_y,
        bottom_hint="Use the D-Pad to position the laser, then press DROP CLAW!",
    )

    Path(output_png).parent.mkdir(parents=True, exist_ok=True)
    Image.fromarray(hud_rgb).save(output_png, format="PNG", optimize=True)

    return {
        "ok": True,
        "png_path": output_png,
        "prizes": prizes,
    }


def smoothstep(t: float) -> float:
    t = clamp(t, 0.0, 1.0)
    return t * t * (3.0 - 2.0 * t)


def run_drop(payload: dict[str, Any]) -> dict[str, Any]:
    seed = int(payload.get("seed", 42))
    claw_x = clamp(float(payload.get("claw_x", 0.0)), -1.0, 1.0)
    claw_y = clamp(float(payload.get("claw_y", 0.0)), -1.0, 1.0)
    output_mp4 = str(payload.get("output_mp4", ""))
    keyframe_png = payload.get("keyframe_png")
    if not output_mp4:
        raise ValueError("drop mode requires output_mp4")

    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")

    raw_prizes = payload.get("prizes")
    if not (isinstance(raw_prizes, list) and len(raw_prizes) > 0):
        # Fallback: generate and settle if caller didn't pass settled prizes.
        prizes = generate_initial_prizes(seed=seed, avatars=payload.get("avatars"))
        s_spec = build_claw_spec(prizes, show_laser=False)
        s_model = s_spec.compile()
        s_data = mujoco.MjData(s_model)
        s_data.actuator("act_z").ctrl = 0.0
        for p_idx in range(3):
            s_data.actuator(f"act_prong_{p_idx}").ctrl = 0.42
        for _ in range(350):
            mujoco.mj_step(s_model, s_data)
        prizes = extract_prizes_state(prizes, s_data)
    else:
        prizes = raw_prizes

    gx, gy = norm_to_gantry(claw_x, claw_y)
    surface_z = surface_height_under_claw(prizes, gx, gy)

    # Lower so the curved prong pocket wraps around the center of the top prize at (gx, gy).
    # Prong tips sit ~0.165m below claw_head; claw_head starts at CLAW_HOME_Z (0.77).
    # We want prong tips near max(0.018, surface_z - 0.095).
    desired_tip_z = max(0.018, surface_z - 0.092)
    drop_z_target = clamp((desired_tip_z + PRONG_TIP_OFFSET_Z) - CLAW_HOME_Z, -0.60, -0.20)

    spec = build_claw_spec(prizes, show_laser=False)
    model = spec.compile()
    data = mujoco.MjData(model)

    # Initialize gantry at aimed (gx, gy), raised, prongs open.
    data.joint("slide_x").qpos = gx
    data.joint("slide_y").qpos = gy
    data.joint("slide_z").qpos = 0.0
    data.actuator("act_x").ctrl = gx
    data.actuator("act_y").ctrl = gy
    data.actuator("act_z").ctrl = 0.0
    for p_idx in range(3):
        data.joint(f"prong_hinge_{p_idx}").qpos = 0.56
        data.actuator(f"act_prong_{p_idx}").ctrl = 0.56
    mujoco.mj_forward(model, data)

    # Record initial Z of every prize to detect near-misses.
    init_z = [float(data.body(f"prize_{i}").xpos[2]) for i in range(len(prizes))]
    max_z = list(init_z)
    won_indices: set[int] = set()

    # Phase timeline (total 6.5s -> 195 frames @ 30fps).
    t_aim = 0.30
    t_lower_end = 1.55
    t_grab_end = 2.35
    t_lift_end = 3.60
    t_carry_end = 5.05
    t_total = 6.50

    steps_per_frame = max(1, int(round((1.0 / FPS) / TIMESTEP)))
    total_frames = int(round(t_total * FPS))

    Path(output_mp4).parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        ffmpeg,
        "-y",
        "-f", "rawvideo",
        "-vcodec", "rawvideo",
        "-s", f"{WIDTH}x{HEIGHT}",
        "-pix_fmt", "rgb24",
        "-r", str(FPS),
        "-i", "-",
        "-an",
        "-vcodec", "libx264",
        "-pix_fmt", "yuv420p",
        "-movflags", "+faststart",
        "-preset", "fast",
        "-crf", "23",
        output_mp4,
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE)

    keyframe_saved = False
    best_lift_frame: np.ndarray | None = None
    best_lift_delta = -1.0

    try:
        with mujoco.Renderer(model, height=HEIGHT, width=WIDTH) as renderer:
            for frame_idx in range(total_frames):
                t = frame_idx / FPS

                # Determine gantry & prong targets for current phase.
                if t < t_aim:
                    tx, ty, tz, tp = gx, gy, 0.0, 0.58
                    phase_label, accent = "LOCKING ON...", (0, 232, 255)
                elif t < t_lower_end:
                    u = smoothstep((t - t_aim) / (t_lower_end - t_aim))
                    tx, ty, tz, tp = gx, gy, drop_z_target * u, 0.58
                    phase_label, accent = "LOWERING...", (255, 208, 48)
                elif t < t_grab_end:
                    u = smoothstep((t - t_lower_end) / (t_grab_end - t_lower_end))
                    tx, ty, tz = gx, gy, drop_z_target
                    tp = 0.58 + (-0.22 - 0.58) * u
                    phase_label, accent = "GRABBING!", (255, 62, 154)
                elif t < t_lift_end:
                    u = smoothstep((t - t_grab_end) / (t_lift_end - t_grab_end))
                    tx, ty = gx, gy
                    tz = drop_z_target * (1.0 - u)
                    tp = -0.22
                    phase_label, accent = "LIFTING!", (168, 96, 255)
                elif t < t_carry_end:
                    u = smoothstep((t - t_lift_end) / (t_carry_end - t_lift_end))
                    tx = gx + (CHUTE_CENTER_X - gx) * u
                    ty = gy + (CHUTE_CENTER_Y - gy) * u
                    tz = 0.0
                    tp = -0.22
                    phase_label, accent = "TO CHUTE!", (0, 232, 255)
                else:
                    u = smoothstep((t - t_carry_end) / 0.35)
                    tx, ty, tz = CHUTE_CENTER_X, CHUTE_CENTER_Y, 0.0
                    tp = -0.22 + (0.62 - (-0.22)) * u
                    phase_label, accent = "RELEASE!", (72, 238, 142)

                # Step physics for this frame.
                for _ in range(steps_per_frame):
                    data.actuator("act_x").ctrl = tx
                    data.actuator("act_y").ctrl = ty
                    data.actuator("act_z").ctrl = tz
                    for p_idx in range(3):
                        data.actuator(f"act_prong_{p_idx}").ctrl = tp
                    mujoco.mj_step(model, data)

                # Track lifted prizes & chute wins.
                frame_lift_delta = 0.0
                for i in range(len(prizes)):
                    pos = data.body(f"prize_{i}").xpos
                    pz = float(pos[2])
                    if pz > max_z[i]:
                        max_z[i] = pz
                    frame_lift_delta = max(frame_lift_delta, pz - init_z[i])
                    if (
                        float(pos[0]) < CHUTE_MAX_X + 0.005
                        and float(pos[1]) < CHUTE_MAX_Y + 0.005
                        and pz < 0.055
                    ):
                        won_indices.add(i)

                # Subtle dynamic camera pan that follows the action slightly.
                cam_az = 90.0 + math.sin(t * 0.45) * 4.5
                cam = make_camera(azimuth=cam_az, elevation=-17.5, distance=1.50)
                renderer.update_scene(data, camera=cam)
                rgb = renderer.render().copy()

                banner = None
                if t >= t_carry_end + 0.55:
                    if won_indices:
                        banner = ("PRIZE WON!", (72, 245, 148))
                        phase_label, accent = "WINNER!", (72, 245, 148)
                    elif any((max_z[i] - init_z[i]) > 0.10 for i in range(len(prizes))):
                        banner = ("SO CLOSE! SLIPPED!", (255, 184, 48))
                        phase_label, accent = "NEAR MISS!", (255, 184, 48)
                    else:
                        banner = ("EMPTY GRAB!", (255, 92, 118))
                        phase_label, accent = "MISS!", (255, 92, 118)

                hud_rgb = draw_hud(
                    rgb,
                    status_text=phase_label,
                    accent_rgb=accent,
                    claw_x=claw_x,
                    claw_y=claw_y,
                    banner=banner,
                )

                # Save the most dramatic mid-lift frame as keyframe_png.
                if t_grab_end <= t <= t_carry_end and frame_lift_delta > best_lift_delta:
                    best_lift_delta = frame_lift_delta
                    best_lift_frame = hud_rgb.copy()
                elif not keyframe_saved and t >= 3.10 and best_lift_frame is None:
                    best_lift_frame = hud_rgb.copy()

                assert proc.stdin is not None
                proc.stdin.write(hud_rgb.tobytes())

        if keyframe_png and best_lift_frame is not None:
            Path(keyframe_png).parent.mkdir(parents=True, exist_ok=True)
            Image.fromarray(best_lift_frame).save(keyframe_png, format="PNG", optimize=True)
            keyframe_saved = True
    finally:
        if proc.stdin:
            proc.stdin.close()
        stderr_out = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"ffmpeg exited with status {ret}: {stderr_out.strip()}")

    won_list = [
        {
            "id": prizes[i]["id"],
            "name": prizes[i]["name"],
            "emoji": prizes[i]["emoji"],
            "rarity": prizes[i]["rarity"],
        }
        for i in sorted(won_indices)
    ]
    near_miss = (len(won_list) == 0) and any(
        (max_z[i] - init_z[i]) > 0.10 for i in range(len(prizes))
    )

    # Filter out won prizes so a subsequent play could even continue if desired.
    remaining_prizes = extract_prizes_state(prizes, data)

    return {
        "ok": True,
        "won": won_list,
        "near_miss": bool(near_miss),
        "video_path": output_mp4,
        "keyframe_saved": keyframe_saved,
        "prizes": remaining_prizes,
    }


def main() -> None:
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw)
        mode = str(payload.get("mode", "preview")).strip().lower()
        if mode == "preview":
            result = run_preview(payload)
        elif mode == "drop":
            result = run_drop(payload)
        else:
            raise ValueError(f"unknown mode: {mode!r} (expected 'preview' or 'drop')")
        print(json.dumps(result))
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        sys.exit(1)


if __name__ == "__main__":
    main()
