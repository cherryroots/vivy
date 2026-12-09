#!/usr/bin/env python3
"""3D Ragdoll Sumo / Duel arena simulator and renderer for Vivy.

Reads a JSON match specification from stdin, simulates articulated ragdoll
fighters battling on a raised circular sumo dohyo with hazards in MuJoCo,
renders a 640x480 @ 30fps MP4 via ffmpeg, and prints the match result as JSON.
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

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import mujoco_gpu
import mujoco
import numpy as np
from PIL import Image, ImageDraw, ImageFont

WIDTH, HEIGHT = mujoco_gpu.gpu_size(640, 480, 960, 720)
IS_OSMESA = mujoco_gpu.IS_OSMESA
FPS = mujoco_gpu.gpu_fps(24, 40)
TIMESTEP = 0.002
RING_RADIUS = 2.6
RING_HALF_THICKNESS = 0.18
RING_OUT_Z = -0.6
POST_WIN_SECONDS = 1.2
MAX_DURATION_SECONDS = 10.0

DEFAULT_PALETTE = [
    [0.92, 0.28, 0.28],  # Crimson
    [0.24, 0.62, 0.96],  # Azure
    [0.22, 0.80, 0.52],  # Emerald
    [0.96, 0.74, 0.18],  # Gold
    [0.72, 0.36, 0.94],  # Violet
    [0.98, 0.48, 0.20],  # Tangerine
    [0.18, 0.82, 0.84],  # Teal
    [0.95, 0.40, 0.72],  # Rose
]


def normalize_color(raw: Any, index: int) -> list[float]:
    if isinstance(raw, (list, tuple)) and len(raw) >= 3:
        vals = [float(raw[0]), float(raw[1]), float(raw[2])]
        if max(vals) > 1.0:
            vals = [v / 255.0 for v in vals]
        return [max(0.0, min(1.0, v)) for v in vals]
    return list(DEFAULT_PALETTE[index % len(DEFAULT_PALETTE)])


def make_dohyo_texture(size: int = 512) -> np.ndarray:
    """Generates a rich compacted clay/wood-grain sumo dohyo top texture with tawara border."""
    y, x = np.mgrid[0:size, 0:size].astype(np.float32)
    cx = (size - 1) * 0.5
    nx = (x - cx) / cx
    ny = (y - cx) / cx
    r = np.sqrt(nx * nx + ny * ny)
    theta = np.arctan2(ny, nx)

    # Richer multi-layer compacted clay + warm hinoki wood-grain undertones.
    rng = np.random.default_rng(42)
    clay_speckle = rng.normal(0.0, 0.018, size=(size, size)).astype(np.float32)
    wood_grain = 0.022 * np.sin(ny * 44.0 + 1.8 * np.sin(nx * 5.0))
    concentric = (
        0.024 * np.sin(r * 58.0 + 0.5 * np.sin(theta * 7.0))
        + 0.014 * np.cos(nx * 31.0) * np.sin(ny * 31.0)
    )
    grain = concentric + wood_grain + clay_speckle
    radial_shade = 1.0 - 0.13 * np.clip(r, 0.0, 1.0) ** 2

    base = np.zeros((size, size, 3), dtype=np.float32)
    base[:, :, 0] = (0.72 + grain) * radial_shade
    base[:, :, 1] = (0.56 + grain * 0.84) * radial_shade
    base[:, :, 2] = (0.37 + grain * 0.62) * radial_shade

    # Outer timber apron darkened with warm walnut/cedar wood grain outside the tawara ring.
    outer = r > 0.91
    apron_grain = 0.92 + 0.08 * np.sin(theta * 24.0 + r * 40.0)
    base[outer, 0] *= 0.64 * apron_grain[outer]
    base[outer, 1] *= 0.52 * apron_grain[outer]
    base[outer, 2] *= 0.40 * apron_grain[outer]

    # Crisp woven straw-bale tawara border ring around r = 0.855..0.925.
    tawara = (r >= 0.855) & (r <= 0.925)
    stripe = 0.88 + 0.12 * np.sin(theta * 42.0)
    bale_shade = 1.0 - 0.14 * np.abs((r - 0.89) / 0.035)
    base[tawara, 0] = 0.96 * stripe[tawara] * bale_shade[tawara]
    base[tawara, 1] = 0.93 * stripe[tawara] * bale_shade[tawara]
    base[tawara, 2] = 0.86 * stripe[tawara] * bale_shade[tawara]

    # Subtle inner crimson danger band just inside the tawara.
    inner_ring = (r >= 0.835) & (r < 0.855)
    base[inner_ring] = np.array([0.76, 0.26, 0.20], dtype=np.float32)

    # Traditional white shikiri-sen starting lines near the center.
    line_y = np.abs(ny) < 0.18
    line_x = ((nx > -0.22) & (nx < -0.175)) | ((nx > 0.175) & (nx < 0.22))
    shikiri = line_y & line_x
    base[shikiri] = np.array([0.96, 0.95, 0.91], dtype=np.float32)

    # Subtle center medallion ring.
    center_ring = (r >= 0.09) & (r <= 0.11)
    base[center_ring] = np.array([0.74, 0.56, 0.36], dtype=np.float32)

    return np.clip(base * 255.0, 0, 255).astype(np.uint8)


def make_sweeper_texture(width: int = 128, height: int = 256) -> np.ndarray:
    """Bright red and yellow hazard stripes along the rotating sweeper bar."""
    y, x = np.mgrid[0:height, 0:width]
    band = ((y + x // 2) // 24) % 2
    img = np.zeros((height, width, 3), dtype=np.uint8)
    img[band == 0] = [232, 42, 34]
    img[band == 1] = [252, 210, 32]
    return img


def make_face_texture(avatar_png: str | None, color: list[float], name: str, size: int = 128) -> np.ndarray:
    """Loads the fighter's Discord avatar or draws a crisp stylized sumo face."""
    if avatar_png and os.path.isfile(avatar_png):
        try:
            with Image.open(avatar_png) as src:
                img = src.convert("RGB")
                # Center-crop to square before resizing.
                w, h = img.size
                side = min(w, h)
                left = (w - side) // 2
                top = (h - side) // 2
                img = img.crop((left, top, left + side, top + side))
                img = img.resize((size, size), Image.Resampling.LANCZOS)
                # Add a thin colored border frame so the fighter color ties in cleanly.
                draw = ImageDraw.Draw(img)
                border_rgb = tuple(int(c * 255) for c in color)
                for b in range(5):
                    draw.rectangle([b, b, size - 1 - b, size - 1 - b], outline=border_rgb)
                return np.asarray(img, dtype=np.uint8)
        except Exception:
            pass

    # Stylized expressive face fallback when no avatar PNG is available.
    bg = tuple(int(min(255, c * 215 + 40)) for c in color)
    img = Image.new("RGB", (size, size), bg)
    draw = ImageDraw.Draw(img)
    # Warm skin-tinted face circle.
    pad = int(size * 0.12)
    draw.ellipse([pad, pad, size - pad, size - pad], fill=(246, 220, 194))
    # Colored hachimaki headband across forehead.
    band_rgb = tuple(int(c * 255) for c in color)
    draw.rectangle([0, int(size * 0.14), size, int(size * 0.30)], fill=band_rgb)
    # Determined eyes and eyebrows.
    eye_y = int(size * 0.48)
    draw.ellipse([int(size * 0.28), eye_y - 7, int(size * 0.40), eye_y + 7], fill=(28, 28, 34))
    draw.ellipse([int(size * 0.60), eye_y - 7, int(size * 0.72), eye_y + 7], fill=(28, 28, 34))
    draw.line([int(size * 0.25), eye_y - 14, int(size * 0.42), eye_y - 9], fill=(35, 30, 30), width=4)
    draw.line([int(size * 0.75), eye_y - 14, int(size * 0.58), eye_y - 9], fill=(35, 30, 30), width=4)
    # Rosy cheeks and fierce sumo grin.
    draw.ellipse([int(size * 0.18), int(size * 0.56), int(size * 0.30), int(size * 0.66)], fill=(238, 150, 145))
    draw.ellipse([int(size * 0.70), int(size * 0.56), int(size * 0.82), int(size * 0.66)], fill=(238, 150, 145))
    draw.arc([int(size * 0.36), int(size * 0.60), int(size * 0.64), int(size * 0.78)], start=10, end=170, fill=(45, 25, 25), width=4)
    return np.asarray(img, dtype=np.uint8)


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


def build_arena_spec(
    fighters: list[dict[str, Any]],
    hazard: str,
    rng: np.random.Generator,
) -> tuple[mujoco.MjSpec, list[str], list[str], bool]:
    """Constructs the procedural MjSpec for the sumo dohyo, hazards, and ragdolls."""
    spec = mujoco.MjSpec()
    spec.modelname = "ragdoll_sumo"

    # Stable, fast physics tuning.
    spec.option.timestep = TIMESTEP
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.fricmix = mujoco.mjtFricMix.mjFRICMIX_GEOMETRIC
    spec.option.impratio = 5.0
    spec.option.gravity = [0.0, 0.0, -9.81]

    spec.default.geom.solref = [0.015, 1.0]
    spec.default.geom.friction = [0.65, 0.01, 0.001]
    spec.default.joint.armature = 0.05
    jnt_vec = isinstance(spec.default.joint.damping, np.ndarray)

    def jval(v: float) -> Any:
        return [v, v, v] if jnt_vec else v

    spec.default.joint.damping = jval(1.2)

    # Visual settings: crisp 4x MSAA offscreen buffer & high-res shadows.
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.global_.fovy = 42.0
    spec.visual.map.znear = 0.05
    spec.visual.map.zfar = 60.0
    spec.visual.quality.offsamples = 0 if IS_OSMESA else 4
    spec.visual.quality.shadowsize = 1024 if IS_OSMESA else 2048
    spec.visual.headlight.ambient = [0.16, 0.16, 0.22]
    spec.visual.headlight.diffuse = [0.18, 0.18, 0.22]
    spec.visual.headlight.specular = [0.12, 0.12, 0.14]

    # Dramatic arena twilight gradient skybox so the lit dohyo & fighters pop.
    sky = spec.add_texture(
        name="void_sky",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.12, 0.14, 0.24],
        rgb2=[0.03, 0.03, 0.07],
        width=256,
        height=256,
    )
    _ = sky

    # Warm overhead arena spotlight + soft front fill + cool rim light.
    spec.worldbody.add_light(
        name="key_light",
        pos=[2.6, -2.8, 7.0],
        dir=[-0.34, 0.36, -0.87],
        diffuse=[0.78, 0.72, 0.62],
        specular=[0.46, 0.42, 0.34],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="fill_light",
        pos=[-4.2, -3.0, 4.2],
        dir=[0.62, 0.42, -0.66],
        diffuse=[0.38, 0.45, 0.58],
        specular=[0.16, 0.19, 0.25],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="rim_light",
        pos=[0.0, 5.4, 4.0],
        dir=[0.0, -0.78, -0.62],
        diffuse=[0.42, 0.58, 0.88],
        specular=[0.45, 0.60, 0.85],
        castshadow=False,
    )

    # Dohyo & arena materials.
    dohyo_arr = make_dohyo_texture(512)
    add_rgb_texture(spec, "dohyo_tex", dohyo_arr)
    dohyo_mat = spec.add_material(name="dohyo_mat")
    dohyo_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "dohyo_tex"
    dohyo_mat.specular = 0.16
    dohyo_mat.shininess = 0.26
    dohyo_mat.texuniform = False
    dohyo_mat.texrepeat = [1.0, 1.0]

    spec.add_material(
        name="pedestal_mat",
        rgba=[0.18, 0.16, 0.22, 1.0],
        specular=0.28,
        shininess=0.38,
    )
    spec.add_material(
        name="trim_mat",
        rgba=[0.92, 0.70, 0.24, 1.0],
        specular=0.92,
        shininess=0.88,
    )
    spec.add_material(
        name="lantern_mat",
        rgba=[1.0, 0.62, 0.24, 1.0],
        emission=0.45,
        specular=0.5,
        shininess=0.6,
    )
    spec.add_material(
        name="boulder_mat",
        rgba=[0.28, 0.26, 0.34, 1.0],
        specular=0.82,
        shininess=0.80,
    )
    spec.add_material(
        name="magma_mat",
        rgba=[1.0, 0.44, 0.14, 1.0],
        emission=0.40,
        specular=0.65,
        shininess=0.72,
    )

    # Raised circular sumo dohyo ring (top surface at z = 0.0).
    spec.worldbody.add_geom(
        name="dohyo_ring",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, -RING_HALF_THICKNESS],
        size=[RING_RADIUS, RING_HALF_THICKNESS, 0.0],
        material="dohyo_mat",
        friction=[0.42, 0.008, 0.001],
    )
    # Dark carved stone pedestal beneath the dohyo (visual depth).
    spec.worldbody.add_geom(
        name="dohyo_pedestal",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, -0.52],
        size=[RING_RADIUS * 0.86, 0.16, 0.0],
        material="pedestal_mat",
        contype=0,
        conaffinity=0,
        mass=0.0,
    )
    # Metallic gold trim ring around the pedestal base (visual only).
    spec.worldbody.add_geom(
        name="dohyo_trim",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, -0.365],
        size=[RING_RADIUS * 1.01, 0.025, 0.0],
        material="trim_mat",
        contype=0,
        conaffinity=0,
        mass=0.0,
    )

    # Subtle decorative corner pillars floating in the twilight outside the ring (visual only).
    for idx, angle_deg in enumerate([45, 135, 225, 315]):
        ang = math.radians(angle_deg)
        px = math.cos(ang) * 3.85
        py = math.sin(ang) * 3.85
        spec.worldbody.add_geom(
            name=f"void_pillar_{idx}",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[px, py, -1.6],
            size=[0.14, 1.2, 0.0],
            material="pedestal_mat",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        spec.worldbody.add_geom(
            name=f"void_lantern_{idx}",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            pos=[px, py, -0.32],
            size=[0.16, 0.0, 0.0],
            material="lantern_mat",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

    use_sweeper = hazard in ("sweeper", "chaos")
    use_boulders = hazard in ("boulders", "chaos")

    # Declare high-contact hub body (sweeper) BEFORE independent ragdoll bodies.
    if use_sweeper:
        sweeper_arr = make_sweeper_texture()
        add_rgb_texture(spec, "sweeper_tex", sweeper_arr)
        sweeper_mat = spec.add_material(name="sweeper_mat")
        sweeper_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = "sweeper_tex"
        sweeper_mat.specular = 0.35
        sweeper_mat.shininess = 0.45
        sweeper_mat.texrepeat = [1.0, 2.0]

        hub = spec.worldbody.add_body(name="sweeper_hub", pos=[0.0, 0.0, 0.42])
        hub.add_joint(
            name="sweeper_spin",
            type=mujoco.mjtJoint.mjJNT_HINGE,
            axis=[0.0, 0.0, 1.0],
            damping=jval(0.5),
            armature=0.5,
        )
        # Central cap cylinder.
        hub.add_geom(
            name="sweeper_cap",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, -0.14],
            size=[0.24, 0.20, 0.0],
            rgba=[0.22, 0.22, 0.26, 1.0],
            mass=8.0,
        )
        hub.add_geom(
            name="sweeper_beacon",
            type=mujoco.mjtGeom.mjGEOM_SPHERE,
            pos=[0.0, 0.0, 0.08],
            size=[0.13, 0.0, 0.0],
            rgba=[1.0, 0.28, 0.16, 1.0],
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Rotating sweeper bar (extends from center out to near the edge).
        hub.add_geom(
            name="sweeper_bar",
            type=mujoco.mjtGeom.mjGEOM_CAPSULE,
            fromto=[-0.35, 0.0, 0.0, 2.42, 0.0, 0.0],
            size=[0.11, 0.0, 0.0],
            material="sweeper_mat",
            mass=18.0,
            friction=[0.25, 0.01, 0.001],
        )
        vel_act = spec.add_actuator(
            name="sweeper_motor",
            target="sweeper_spin",
            trntype=mujoco.mjtTrn.mjTRN_JOINT,
        )
        vel_act.set_to_velocity(kv=95.0)
        vel_act.forcelimited = True
        vel_act.forcerange = [-380.0, 380.0]

    # Articulated ragdoll fighters arranged in a circle facing the center.
    n = len(fighters)
    spawn_radius = 1.20 if n == 2 else min(1.75, 1.18 + 0.09 * n)
    base_angle = float(rng.uniform(0.0, 2.0 * math.pi))
    torso_names: list[str] = []

    for i, f in enumerate(fighters):
        color = normalize_color(f.get("color"), i)
        dark_accent = [c * 0.45 for c in color]
        skin = [0.95, 0.82, 0.70, 1.0]
        accent_rgba = [color[0], color[1], color[2], 1.0]
        belt_rgba = [dark_accent[0], dark_accent[1], dark_accent[2], 1.0]

        face_arr = make_face_texture(f.get("avatar_png"), color, str(f.get("name", f"P{i+1}")))
        tex_name = f"face_tex_{i}"
        add_rgb_texture(spec, tex_name, face_arr)
        face_mat = spec.add_material(name=f"face_mat_{i}")
        face_mat.textures[mujoco.mjtTextureRole.mjTEXROLE_RGB] = tex_name
        face_mat.specular = 0.22
        face_mat.shininess = 0.35
        face_mat.texuniform = False
        face_mat.texrepeat = [1.0, 1.0]

        angle = base_angle + (2.0 * math.pi * i) / n
        fx = math.cos(angle) * spawn_radius
        fy = math.sin(angle) * spawn_radius
        # Face inward toward center (+X is fighter's front).
        yaw = angle + math.pi
        quat = [math.cos(yaw * 0.5), 0.0, 0.0, math.sin(yaw * 0.5)]

        prefix = f"f{i}_"
        torso_name = f"{prefix}torso"
        torso_names.append(torso_name)

        torso = spec.worldbody.add_body(
            name=torso_name,
            pos=[fx, fy, 0.90],
            quat=quat,
        )
        torso.add_freejoint(name=f"{prefix}root")
        # Round sumo torso.
        torso.add_geom(
            name=f"{prefix}belly",
            type=mujoco.mjtGeom.mjGEOM_CAPSULE,
            fromto=[0.0, 0.0, -0.14, 0.0, 0.0, 0.16],
            size=[0.20, 0.0, 0.0],
            rgba=skin,
            mass=6.0,
        )
        # Colored sumo mawashi (belt) around waist.
        torso.add_geom(
            name=f"{prefix}mawashi",
            type=mujoco.mjtGeom.mjGEOM_CYLINDER,
            pos=[0.0, 0.0, -0.14],
            size=[0.215, 0.095, 0.0],
            rgba=accent_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )
        # Textured avatar crest on the chest (front & back).
        torso.add_geom(
            name=f"{prefix}crest",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.05],
            size=[0.205, 0.12, 0.12],
            material=f"face_mat_{i}",
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

        # Expressive oversized head with Discord avatar texture + colored hachimaki headband!
        head = torso.add_body(name=f"{prefix}head", pos=[0.0, 0.0, 0.44])
        head.add_joint(
            name=f"{prefix}neck",
            type=mujoco.mjtJoint.mjJNT_BALL,
            damping=jval(1.8),
            stiffness=jval(6.0),
            armature=0.05,
        )
        head.add_geom(
            name=f"{prefix}head_box",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            size=[0.165, 0.165, 0.165],
            material=f"face_mat_{i}",
            mass=1.6,
        )
        head.add_geom(
            name=f"{prefix}headband",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[0.0, 0.0, 0.13],
            size=[0.178, 0.178, 0.04],
            rgba=accent_rgba,
            contype=0,
            conaffinity=0,
            mass=0.0,
        )

        # Left & right articulated arms (upper arm + forearm).
        for side, sign in (("l", 1.0), ("r", -1.0)):
            uarm = torso.add_body(
                name=f"{prefix}uarm_{side}",
                pos=[0.02, sign * 0.26, 0.16],
            )
            uarm.add_joint(
                name=f"{prefix}shoulder_{side}",
                type=mujoco.mjtJoint.mjJNT_BALL,
                damping=jval(1.0),
                stiffness=jval(2.2),
                armature=0.04,
            )
            uarm.add_geom(
                name=f"{prefix}uarm_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_CAPSULE,
                fromto=[0.0, 0.0, 0.0, 0.14, sign * 0.14, -0.06],
                size=[0.075, 0.0, 0.0],
                rgba=accent_rgba,
                mass=0.85,
            )

            larm = uarm.add_body(
                name=f"{prefix}larm_{side}",
                pos=[0.14, sign * 0.14, -0.06],
            )
            larm.add_joint(
                name=f"{prefix}elbow_{side}",
                type=mujoco.mjtJoint.mjJNT_HINGE,
                axis=[0.0, 0.0, sign],
                range=[-1.6, 0.3],
                damping=jval(0.7),
                stiffness=jval(1.0),
                armature=0.03,
            )
            larm.add_geom(
                name=f"{prefix}larm_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_CAPSULE,
                fromto=[0.0, 0.0, 0.0, 0.20, -sign * 0.04, 0.0],
                size=[0.068, 0.0, 0.0],
                rgba=skin,
                mass=0.65,
            )
            # Colored boxing/sumo hand mitten.
            larm.add_geom(
                name=f"{prefix}hand_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_SPHERE,
                pos=[0.22, -sign * 0.04, 0.0],
                size=[0.082, 0.0, 0.0],
                rgba=belt_rgba,
                contype=0,
                conaffinity=0,
                mass=0.0,
            )

        # Left & right articulated legs (thigh + shin).
        for side, sign in (("l", 1.0), ("r", -1.0)):
            uleg = torso.add_body(
                name=f"{prefix}uleg_{side}",
                pos=[0.0, sign * 0.13, -0.24],
            )
            uleg.add_joint(
                name=f"{prefix}hip_{side}",
                type=mujoco.mjtJoint.mjJNT_BALL,
                damping=jval(1.5),
                stiffness=jval(4.0),
                armature=0.05,
            )
            uleg.add_geom(
                name=f"{prefix}uleg_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_CAPSULE,
                fromto=[0.0, 0.0, 0.0, 0.0, sign * 0.03, -0.26],
                size=[0.088, 0.0, 0.0],
                rgba=skin,
                mass=1.2,
            )

            lleg = uleg.add_body(
                name=f"{prefix}lleg_{side}",
                pos=[0.0, sign * 0.03, -0.26],
            )
            lleg.add_joint(
                name=f"{prefix}knee_{side}",
                type=mujoco.mjtJoint.mjJNT_HINGE,
                axis=[0.0, 1.0, 0.0],
                range=[-0.1, 1.7],
                damping=jval(1.0),
                stiffness=jval(2.0),
                armature=0.04,
            )
            lleg.add_geom(
                name=f"{prefix}lleg_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_CAPSULE,
                fromto=[0.0, 0.0, 0.0, 0.0, 0.0, -0.26],
                size=[0.075, 0.0, 0.0],
                rgba=accent_rgba,
                mass=0.95,
            )
            lleg.add_geom(
                name=f"{prefix}foot_{side}_g",
                type=mujoco.mjtGeom.mjGEOM_BOX,
                pos=[0.04, 0.0, -0.28],
                size=[0.11, 0.075, 0.045],
                rgba=belt_rgba,
                mass=0.6,
                friction=[0.42, 0.01, 0.001],
            )

    # Pre-allocated heavy boulders parked out of view until scheduled drop times.
    boulder_names: list[str] = []
    if use_boulders:
        num_boulders = 6
        for b in range(num_boulders):
            bname = f"boulder_{b}"
            boulder_names.append(bname)
            radius = float(rng.uniform(0.28, 0.37))
            body = spec.worldbody.add_body(
                name=bname,
                pos=[25.0 + b * 2.0, 25.0, 20.0],
            )
            body.add_freejoint(name=f"{bname}_jnt")
            body.add_geom(
                name=f"{bname}_g",
                type=mujoco.mjtGeom.mjGEOM_SPHERE,
                size=[radius, 0.0, 0.0],
                material="boulder_mat",
                mass=28.0 + b * 2.5,
                friction=[0.45, 0.01, 0.001],
            )
            # Glowing magma seam stripe on boulder for high contrast against the twilight arena.
            body.add_geom(
                name=f"{bname}_band",
                type=mujoco.mjtGeom.mjGEOM_CYLINDER,
                size=[radius * 1.01, 0.045, 0.0],
                material="magma_mat",
                contype=0,
                conaffinity=0,
                mass=0.0,
            )

    return spec, torso_names, boulder_names, use_sweeper


def load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ]
    for path in candidates:
        if os.path.isfile(path):
            try:
                return ImageFont.truetype(path, size)
            except Exception:
                continue
    return ImageFont.load_default()


def make_hud_overlay(
    width: int,
    height: int,
    fighters: list[dict[str, Any]],
    eliminated: set[int] | frozenset[int],
    banner: str | None,
    banner_color: tuple[int, int, int],
    elapsed: float,
    hazard: str,
    font_sm: ImageFont.FreeTypeFont | ImageFont.ImageFont,
    font_lg: ImageFont.FreeTypeFont | ImageFont.ImageFont,
) -> Image.Image:
    """Renders the semi-transparent roster bar and banner onto an RGBA overlay."""
    overlay = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    # Top-left compact match badge.
    hazard_label = {"sweeper": "SWEEPER", "boulders": "BOULDERS", "chaos": "CHAOS"}.get(
        hazard, hazard.upper()
    )
    badge = f"SUMO · {hazard_label} · {elapsed:04.1f}s"
    draw.rounded_rectangle([12, 10, 224, 36], radius=8, fill=(14, 16, 24, 175))
    draw.text((22, 16), badge, fill=(235, 240, 248, 255), font=font_sm)

    # Bottom roster strip.
    bar_h = 44 if len(fighters) <= 4 else 68
    draw.rectangle([0, HEIGHT - bar_h, WIDTH, HEIGHT], fill=(12, 14, 22, 195))

    cols = min(len(fighters), 4)
    col_w = (WIDTH - 24) // max(cols, 1)
    for i, f in enumerate(fighters):
        row = i // 4
        col = i % 4
        x0 = 14 + col * col_w
        y0 = HEIGHT - bar_h + 10 + row * 28
        rgb = tuple(int(c * 255) for c in normalize_color(f.get("color"), i))
        is_out = i in eliminated
        dot_color = (90, 94, 106, 180) if is_out else (*rgb, 255)
        text_color = (125, 130, 145, 200) if is_out else (242, 245, 250, 255)
        draw.ellipse([x0, y0 + 2, x0 + 12, y0 + 14], fill=dot_color)
        label = str(f.get("name", f"P{i+1}"))[:13]
        if is_out:
            label = f"{label} [KO]"
        draw.text((x0 + 18, y0), label, fill=text_color, font=font_sm)

    # Center-bottom action banner (elimination or victory).
    if banner:
        bbox = draw.textbbox((0, 0), banner, font=font_lg)
        tw = bbox[2] - bbox[0]
        th = bbox[3] - bbox[1]
        bx0 = (WIDTH - tw) // 2 - 18
        by0 = HEIGHT - bar_h - th - 26
        bx1 = (WIDTH + tw) // 2 + 18
        by1 = HEIGHT - bar_h - 8
        draw.rounded_rectangle([bx0, by0, bx1, by1], radius=10, fill=(14, 16, 26, 215), outline=(*banner_color, 255), width=2)
        draw.text(((WIDTH - tw) // 2, by0 + 6), banner, fill=(255, 255, 255, 255), font=font_lg)

    return overlay


def run_match(payload: dict[str, Any]) -> dict[str, Any]:
    fighters = payload.get("fighters")
    if not isinstance(fighters, list) or not (2 <= len(fighters) <= 8):
        raise ValueError("fighters must be a list of 2 to 8 fighters")

    hazard = str(payload.get("hazard", "chaos")).lower().strip()
    if hazard not in ("sweeper", "boulders", "chaos"):
        raise ValueError(f"unsupported hazard: {hazard}")

    output_mp4 = payload.get("output_mp4")
    if not output_mp4:
        raise ValueError("output_mp4 is required")
    keyframe_png = payload.get("keyframe_png")

    seed = payload.get("seed")
    if seed is None:
        seed = int.from_bytes(os.urandom(4), "little")
    rng = np.random.default_rng(int(seed))

    ffmpeg_bin = shutil.which("ffmpeg")
    if not ffmpeg_bin:
        raise RuntimeError("ffmpeg not found in PATH")

    Path(output_mp4).parent.mkdir(parents=True, exist_ok=True)
    if keyframe_png:
        Path(keyframe_png).parent.mkdir(parents=True, exist_ok=True)

    spec, torso_names, boulder_names, use_sweeper = build_arena_spec(fighters, hazard, rng)
    model = spec.compile()
    data = mujoco.MjData(model)
    mujoco.mj_forward(model, data)

    # Precompute per-fighter phases for lively, varied sumo tussling.
    n = len(fighters)
    lunge_phases = rng.uniform(0.0, 2.0 * math.pi, size=n)
    lunge_freqs = rng.uniform(2.6, 4.2, size=n)

    # Schedule boulder drops over the match.
    boulder_drop_times = [1.1 + 1.35 * idx for idx in range(len(boulder_names))]
    boulder_dropped = [False] * len(boulder_names)

    eliminated: set[int] = set()
    eliminations: list[dict[str, Any]] = []
    win_detected_at: float | None = None
    last_banner: tuple[str, tuple[int, int, int], float] | None = None

    font_sm = load_font(14)
    font_lg = load_font(20)

    # Camera: smooth angled overview framing the entire 2.6m ring.
    cam = mujoco.MjvCamera()
    cam.type = mujoco.mjtCamera.mjCAMERA_FREE
    cam.lookat[:] = [0.0, 0.0, 0.35]
    cam.distance = 6.7
    cam.elevation = -28.0
    base_azimuth = 135.0

    steps_per_frame = max(1, int(round((1.0 / FPS) / TIMESTEP)))
    max_frames = int(round(MAX_DURATION_SECONDS * FPS))

    ffmpeg_cmd = [
        ffmpeg_bin,
        "-y",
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
        *mujoco_gpu.ffmpeg_h264_args(crf=21),
        str(output_mp4),
    ]
    writer = mujoco_gpu.AsyncVideoWriter(ffmpeg_cmd)
    hud_cache = mujoco_gpu.CachedHudOverlay()

    keyframe_saved = False
    fallback_keyframe: np.ndarray | None = None
    final_time = 0.0

    def _emit_sumo_frame(rgb: np.ndarray, meta: tuple) -> None:
        nonlocal keyframe_saved, fallback_keyframe
        f_idx, f_t, elim_snap, b_text, b_col, elim_count = meta
        hud_key = (round(f_t, 1), elim_snap, b_text, b_col)

        def _apply_hud(buf: np.ndarray) -> None:
            hud_cache.apply(
                buf,
                hud_key,
                lambda w, h: make_hud_overlay(
                    w, h, fighters, elim_snap, b_text, b_col, f_t, hazard, font_sm, font_lg
                ),
            )

        need_kf_now = bool(
            keyframe_png and not keyframe_saved and (f_t >= 2.6 or elim_count >= 1)
        )
        need_kf_fb = bool(keyframe_png and f_idx == int(1.5 * FPS))
        if need_kf_now or need_kf_fb:
            # Composite synchronously only for the 1-2 frames we snapshot as PNG.
            _apply_hud(rgb)
            if need_kf_fb:
                fallback_keyframe = rgb.copy()
            if need_kf_now:
                Image.fromarray(rgb).save(keyframe_png)
                keyframe_saved = True
            writer.write(rgb)
        else:
            writer.write(rgb, _apply_hud)

    try:
        with mujoco_gpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
            for frame_idx in range(max_frames):
                t = data.time
                final_time = t

                # Stop 1.2s after 1 (or 0) fighter remains.
                if win_detected_at is not None and (t - win_detected_at) >= POST_WIN_SECONDS:
                    break

                # Determine HUD banner for this frame.
                banner_text: str | None = None
                banner_col = (245, 195, 65)
                if win_detected_at is not None:
                    alive_now = [i for i in range(n) if i not in eliminated]
                    w_idx = alive_now[0] if alive_now else eliminations[-1]["fighter_index"]
                    w_name = str(fighters[w_idx].get("name", f"P{w_idx+1}"))
                    banner_text = f"WINNER: {w_name}!"
                    c = normalize_color(fighters[w_idx].get("color"), w_idx)
                    banner_col = (int(c[0] * 255), int(c[1] * 255), int(c[2] * 255))
                elif last_banner is not None and (t - last_banner[2]) < 1.4:
                    banner_text, banner_col, _ = last_banner

                # Submit current frame asynchronously (overlaps GPU render + physics + encode).
                cam.azimuth = base_azimuth + t * 8.0
                frame_meta = (
                    frame_idx,
                    float(t),
                    frozenset(eliminated),
                    banner_text,
                    banner_col,
                    len(eliminations),
                )
                ready = renderer.submit_frame(data, camera=cam, meta=frame_meta)
                if ready is not None:
                    _emit_sumo_frame(ready[0], ready[1])

                # Advance physics to exact next video frame timestamp (keeps 40fps 100% real-time).
                target_next_t = (frame_idx + 1) / float(FPS)
                while data.time < target_next_t - 1e-9:
                    t_now = data.time

                    # Drop scheduled boulders BEFORE mj_step1 so kinematics & contacts stay consistent.
                    for b_idx, bname in enumerate(boulder_names):
                        if not boulder_dropped[b_idx] and t_now >= boulder_drop_times[b_idx]:
                            boulder_dropped[b_idx] = True
                            alive_ids = [i for i in range(n) if i not in eliminated]
                            if alive_ids:
                                target_f = alive_ids[int(rng.integers(0, len(alive_ids)))]
                                tpos = data.body(torso_names[target_f]).xpos
                                drop_x = float(np.clip(tpos[0] + rng.uniform(-0.5, 0.5), -1.7, 1.7))
                                drop_y = float(np.clip(tpos[1] + rng.uniform(-0.5, 0.5), -1.7, 1.7))
                            else:
                                drop_x = float(rng.uniform(-1.4, 1.4))
                                drop_y = float(rng.uniform(-1.4, 1.4))
                            jnt = data.joint(f"{bname}_jnt")
                            jnt.qpos = [drop_x, drop_y, 3.8, 1.0, 0.0, 0.0, 0.0]
                            jnt.qvel = [
                                float(rng.uniform(-0.8, 0.8)),
                                float(rng.uniform(-0.8, 0.8)),
                                -2.0,
                                float(rng.uniform(-2.5, 2.5)),
                                float(rng.uniform(-2.5, 2.5)),
                                0.0,
                            ]

                    mujoco.mj_step1(model, data)
                    data.xfrc_applied[:] = 0.0

                    # Ramp up sweeper speed smoothly over the match.
                    if use_sweeper:
                        target_omega = 2.0 + 0.45 * t_now
                        data.actuator("sweeper_motor").ctrl = target_omega

                    # Gather alive fighter positions for sumo tussling forces.
                    alive_indices = [i for i in range(n) if i not in eliminated]
                    positions = {
                        i: data.body(torso_names[i]).xpos.copy() for i in alive_indices
                    }

                    for i in alive_indices:
                        pos = positions[i]
                        # Ring-out check.
                        if pos[2] < RING_OUT_Z:
                            eliminated.add(i)
                            eliminations.append(
                                {"fighter_index": i, "at_secs": round(float(t_now), 2)}
                            )
                            fname = str(fighters[i].get("name", f"P{i+1}"))
                            c = normalize_color(fighters[i].get("color"), i)
                            last_banner = (
                                f"RING OUT: {fname}!",
                                (int(c[0] * 255), int(c[1] * 255), int(c[2] * 255)),
                                float(t_now),
                            )
                            if len(eliminated) >= n - 1 and win_detected_at is None:
                                win_detected_at = float(t_now)
                            continue

                        # Only apply sumo drive forces while still on/near the ring.
                        radial = math.hypot(pos[0], pos[1])
                        if pos[2] < -0.15 or radial > RING_RADIUS + 0.35:
                            continue

                        torso_view = data.body(torso_names[i])
                        vel = torso_view.cvel[3:6]  # linear velocity in world frame
                        ang_vel = torso_view.cvel[0:3]  # angular velocity
                        xmat = torso_view.xmat.reshape(3, 3)

                        # 1. Gentle uprighting torque so ragdolls wobble & fight upright.
                        up_body = xmat[:, 2]
                        tilt_axis = np.cross(up_body, np.array([0.0, 0.0, 1.0]))
                        upright_torque = 48.0 * tilt_axis - 6.0 * ang_vel

                        # 2. Shoving force toward nearest opponent + gentle center bias.
                        fx_force = 0.0
                        fy_force = 0.0
                        fz_force = 0.0

                        opponents = [j for j in alive_indices if j != i and j not in eliminated]
                        if opponents:
                            nearest = min(
                                opponents,
                                key=lambda j: math.hypot(
                                    positions[j][0] - pos[0], positions[j][1] - pos[1]
                                ),
                            )
                            dx = positions[nearest][0] - pos[0]
                            dy = positions[nearest][1] - pos[1]
                            dist = math.hypot(dx, dy) + 1e-6
                            ux, uy = dx / dist, dy / dist

                            # Periodic sumo lunge bursts so collisions feel punchy.
                            pulse = 1.0 + 0.9 * max(
                                0.0, math.sin(t_now * lunge_freqs[i] + lunge_phases[i])
                            )
                            if dist > 0.72:
                                drive = 125.0 * pulse
                                fx_force += ux * drive
                                fy_force += uy * drive
                            else:
                                # Close-range sumo palm shove! Push opponent away along radial/tangent.
                                shove = 175.0 * pulse
                                fx_force += ux * shove
                                fy_force += uy * shove
                                opp_view = data.body(torso_names[nearest])
                                # Add reciprocal shove impulse on opponent torso.
                                opp_view.xfrc_applied[0] += ux * shove * 0.85
                                opp_view.xfrc_applied[1] += uy * shove * 0.85
                                opp_view.xfrc_applied[2] += 45.0 * pulse

                            # Yaw torque to face the opponent.
                            front = xmat[:, 0]
                            yaw_err = front[0] * uy - front[1] * ux
                            upright_torque[2] += 18.0 * yaw_err

                            # Little upward hop when lunging close to an opponent.
                            if dist < 1.1 and pos[2] < 0.95:
                                fz_force += 42.0 * max(
                                    0.0, math.sin(t_now * lunge_freqs[i] + lunge_phases[i])
                                )

                        # Mild horizontal damping so speeds stay comedic, not supersonic.
                        fx_force -= 6.0 * vel[0]
                        fy_force -= 6.0 * vel[1]

                        # Lift assist if torso is below normal standing height on the ring.
                        if pos[2] < 0.78 and radial < RING_RADIUS - 0.1:
                            fz_force += (0.78 - pos[2]) * 165.0

                        wrench = np.array(
                            [
                                np.clip(fx_force, -280.0, 280.0),
                                np.clip(fy_force, -280.0, 280.0),
                                np.clip(fz_force, -180.0, 200.0),
                                np.clip(upright_torque[0], -90.0, 90.0),
                                np.clip(upright_torque[1], -90.0, 90.0),
                                np.clip(upright_torque[2], -90.0, 90.0),
                            ],
                            dtype=np.float64,
                        )
                        if np.all(np.isfinite(wrench)):
                            torso_view.xfrc_applied += wrench

                    mujoco.mj_step2(model, data)

            tail = renderer.flush()
            if tail is not None:
                _emit_sumo_frame(tail[0], tail[1])

        if keyframe_png and not keyframe_saved and fallback_keyframe is not None:
            Image.fromarray(fallback_keyframe).save(keyframe_png)
    except BaseException:
        writer.abort()
        raise

    writer.close()

    # Determine winner.
    survivors = [i for i in range(n) if i not in eliminated]
    if len(survivors) == 1:
        winner_index = survivors[0]
    elif len(survivors) > 1:
        # Closest to center wins; tie-break by highest z.
        def score_survivor(idx: int) -> tuple[float, float]:
            p = data.body(torso_names[idx]).xpos
            return (math.hypot(float(p[0]), float(p[1])), -float(p[2]))

        winner_index = min(survivors, key=score_survivor)
    else:
        winner_index = eliminations[-1]["fighter_index"] if eliminations else 0

    return {
        "ok": True,
        "winner_index": int(winner_index),
        "eliminations": eliminations,
        "duration_secs": round(float(final_time), 2),
        "video_path": str(output_mp4),
    }


def run_request(payload: dict[str, Any]) -> dict[str, Any]:
    return run_match(payload)


def main() -> None:
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw)
        result = run_match(payload)
        print(json.dumps(result))
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        sys.exit(1)


if __name__ == "__main__":
    main()
