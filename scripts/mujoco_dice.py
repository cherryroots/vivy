#!/usr/bin/env python3
"""3D Physics Dice Tray renderer for Vivy using MuJoCo + ffmpeg.

Reads a JSON payload from stdin:
  {
    "dice": [{"sides": 20}, {"sides": 6}, ...],
    "output_mp4": "/path/to/roll.mp4",
    "keyframe_png": "/optional/path/to/settled.png",
    "seed": 12345
  }

Supported `sides`: 2 (coin flip), 4, 6, 8, 10, 12, 20. Max 8 dice per roll.
Prints a single JSON object to stdout:
  {
    "ok": true,
    "rolls": [{"sides": 20, "value": 17, "label": "17"}, ...],
    "video_path": "/path/to/roll.mp4"
  }
"""

from __future__ import annotations

import json
import math
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import mujoco_gpu
import mujoco
import numpy as np
from PIL import Image, ImageDraw, ImageFont

VALID_SIDES = (2, 4, 6, 8, 10, 12, 20)
MAX_DICE = 8

WIDTH, HEIGHT = mujoco_gpu.gpu_size(640, 480, 960, 720)
IS_OSMESA = mujoco_gpu.IS_OSMESA
FPS = mujoco_gpu.gpu_fps(24, 24)
TIMESTEP = 0.002  # 500 Hz physics
SETTLE_LIN_VEL = 0.025  # m/s
SETTLE_ANG_VEL = 0.18  # rad/s
SETTLE_DURATION = 0.40  # seconds below threshold to declare settled
MAX_SIM_SECONDS = 5.5
HOLD_SECONDS = 0.80

TRAY_APOTHEM = 0.23  # inner flat-to-center distance (m)
WALL_HEIGHT = 0.068
WALL_THICKNESS = 0.028

# Jewel-like colors (RGBA) per die type
DIE_COLORS: dict[int, list[float]] = {
    2: [0.94, 0.76, 0.22, 1.0],   # Metallic gold coin
    4: [0.64, 0.22, 0.84, 1.0],   # Amethyst violet
    6: [0.96, 0.93, 0.86, 1.0],   # Warm ivory cream
    8: [0.10, 0.68, 0.66, 1.0],   # Vivid aquamarine
    10: [0.92, 0.54, 0.10, 1.0],  # Radiant amber topaz
    12: [0.82, 0.14, 0.24, 1.0],  # Rich ruby crimson
    20: [0.16, 0.34, 0.88, 1.0],  # Royal sapphire
}

DIE_BADGE_RGB: dict[int, tuple[int, int, int]] = {
    2: (230, 184, 52),
    4: (176, 84, 224),
    6: (238, 232, 214),
    8: (42, 186, 180),
    10: (240, 148, 36),
    12: (224, 56, 78),
    20: (66, 118, 242),
}


def _normalize(v: np.ndarray) -> np.ndarray:
    n = np.linalg.norm(v)
    return v / n if n > 0 else v


def _flat_mesh_from_polygons(
    polygons: list[list[np.ndarray]],
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[np.ndarray]]:
    """Build flat-shaded vertices, triangle indices, per-face atlas UVs, and outward normals.

    Duplicating vertices per polygon gives crisp faceted shading AND seam-free
    per-face UV mapping on polyhedral dice while preserving the exact convex
    hull for collision.
    Returns (vertices [N,3] float32, faces [M,3] int32, uvs [N,2] float32, face_normals).
    """
    verts: list[np.ndarray] = []
    tris: list[list[int]] = []
    uvs: list[list[float]] = []
    normals: list[np.ndarray] = []

    n_faces = len(polygons)
    atlas_cols = 4
    atlas_rows = max(1, (n_faces + atlas_cols - 1) // atlas_cols)

    for face_idx, poly in enumerate(polygons):
        pts = [np.asarray(p, dtype=np.float64) for p in poly]
        centroid = np.mean(pts, axis=0)
        # Ensure outward winding relative to origin
        n = np.cross(pts[1] - pts[0], pts[2] - pts[0])
        if np.dot(n, centroid) < 0:
            pts = list(reversed(pts))
            n = -n
        n = _normalize(n)
        normals.append(n)

        # Local 2D orthonormal frame in the polygon plane:
        # up_dir points from face centroid toward pts[0]; right_dir completes right-handed frame.
        up_dir = _normalize(pts[0] - centroid)
        right_dir = _normalize(np.cross(up_dir, n))
        max_r = max(float(np.linalg.norm(p - centroid)) for p in pts)
        max_r = max(max_r, 1e-6)

        col = face_idx % atlas_cols
        row = face_idx // atlas_cols

        base_idx = len(verts)
        for p in pts:
            verts.append(p)
            rel = p - centroid
            lu = 0.5 + 0.42 * (float(np.dot(rel, right_dir)) / max_r)
            lv = 0.5 - 0.42 * (float(np.dot(rel, up_dir)) / max_r)
            u = (col + lu) / atlas_cols
            v = (row + lv) / atlas_rows
            uvs.append([u, v])
        for i in range(1, len(pts) - 1):
            tris.append([base_idx, base_idx + i, base_idx + i + 1])

    return (
        np.asarray(verts, dtype=np.float32),
        np.asarray(tris, dtype=np.int32),
        np.asarray(uvs, dtype=np.float32),
        normals,
    )


def _pair_opposite_normals(normals: list[np.ndarray]) -> list[int]:
    """Assign face numbers 1..N such that opposite faces sum to N+1."""
    n = len(normals)
    values = [0] * n
    used = [False] * n
    next_low = 1
    for i in range(n):
        if used[i]:
            continue
        # Find the most opposite unused face
        best_j = -1
        best_dot = 2.0
        for j in range(i + 1, n):
            if used[j]:
                continue
            d = float(np.dot(normals[i], normals[j]))
            if d < best_dot:
                best_dot = d
                best_j = j
        values[i] = next_low
        used[i] = True
        if best_j >= 0:
            values[best_j] = (n + 1) - next_low
            used[best_j] = True
        next_low += 1
    return values


def build_d4_geometry(
    radius: float = 0.028,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[tuple[int, np.ndarray]]]:
    s = radius / math.sqrt(3.0)
    v = [
        np.array([s, s, s]),
        np.array([s, -s, -s]),
        np.array([-s, s, -s]),
        np.array([-s, -s, s]),
    ]
    # Face i is opposite vertex i; value = i + 1
    polys = [
        [v[1], v[2], v[3]],
        [v[0], v[3], v[2]],
        [v[0], v[1], v[3]],
        [v[0], v[2], v[1]],
    ]
    verts, tris, uvs, normals = _flat_mesh_from_polygons(polys)
    face_table = [(i + 1, normals[i]) for i in range(4)]
    return verts, tris, uvs, face_table


def build_d8_geometry(
    radius: float = 0.029,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[tuple[int, np.ndarray]]]:
    px = np.array([radius, 0.0, 0.0])
    nx = np.array([-radius, 0.0, 0.0])
    py = np.array([0.0, radius, 0.0])
    ny = np.array([0.0, -radius, 0.0])
    pz = np.array([0.0, 0.0, radius])
    nz = np.array([0.0, 0.0, -radius])
    polys = [
        [px, py, pz],
        [py, nx, pz],
        [nx, ny, pz],
        [ny, px, pz],
        [py, px, nz],
        [nx, py, nz],
        [ny, nx, nz],
        [px, ny, nz],
    ]
    verts, tris, uvs, normals = _flat_mesh_from_polygons(polys)
    values = _pair_opposite_normals(normals)
    return verts, tris, uvs, list(zip(values, normals))


def build_d10_geometry(
    radius: float = 0.028,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[tuple[int, np.ndarray]]]:
    """Exact planar-kite pentagonal trapezohedron."""
    h = radius * 0.96
    cos36 = (1.0 + math.sqrt(5.0)) / 4.0
    z_belt = h * (1.0 - cos36) / (1.0 + cos36)

    north = np.array([0.0, 0.0, h])
    south = np.array([0.0, 0.0, -h])
    upper = [
        np.array([radius * math.cos(2.0 * math.pi * k / 5.0), radius * math.sin(2.0 * math.pi * k / 5.0), z_belt])
        for k in range(5)
    ]
    lower = [
        np.array([
            radius * math.cos(2.0 * math.pi * (k + 0.5) / 5.0),
            radius * math.sin(2.0 * math.pi * (k + 0.5) / 5.0),
            -z_belt,
        ])
        for k in range(5)
    ]

    polys: list[list[np.ndarray]] = []
    # 5 upper kites
    for k in range(5):
        polys.append([north, upper[k], lower[k], upper[(k + 1) % 5]])
    # 5 lower kites
    for k in range(5):
        polys.append([south, lower[k], upper[(k + 1) % 5], lower[(k + 1) % 5]])

    verts, tris, uvs, normals = _flat_mesh_from_polygons(polys)
    values = _pair_opposite_normals(normals)
    return verts, tris, uvs, list(zip(values, normals))


def build_d12_geometry(
    radius: float = 0.028,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[tuple[int, np.ndarray]]]:
    phi = (1.0 + math.sqrt(5.0)) / 2.0
    inv_phi = 1.0 / phi
    raw_verts = []
    for sx in (-1.0, 1.0):
        for sy in (-1.0, 1.0):
            for sz in (-1.0, 1.0):
                raw_verts.append(np.array([sx, sy, sz]))
    for s1 in (-1.0, 1.0):
        for s2 in (-1.0, 1.0):
            raw_verts.append(np.array([0.0, s1 * inv_phi, s2 * phi]))
            raw_verts.append(np.array([s1 * inv_phi, s2 * phi, 0.0]))
            raw_verts.append(np.array([s1 * phi, 0.0, s2 * inv_phi]))

    scale = radius / math.sqrt(3.0)
    verts_3d = [v * scale for v in raw_verts]

    # Dual icosahedron vertices (exact face normals of this dodecahedron orientation)
    face_dirs = []
    for s1 in (-1.0, 1.0):
        for s2 in (-1.0, 1.0):
            face_dirs.append(_normalize(np.array([0.0, s1 * phi, s2])))
            face_dirs.append(_normalize(np.array([s1 * phi, s2, 0.0])))
            face_dirs.append(_normalize(np.array([s2, 0.0, s1 * phi])))

    polys: list[list[np.ndarray]] = []
    for n in face_dirs:
        # The 5 vertices with largest projection along n form this pentagon
        scored = sorted(verts_3d, key=lambda p: float(np.dot(p, n)), reverse=True)
        pent = scored[:5]
        center = np.mean(pent, axis=0)
        ref = _normalize(pent[0] - center)
        bitan = np.cross(n, ref)
        pent.sort(key=lambda p: math.atan2(float(np.dot(p - center, bitan)), float(np.dot(p - center, ref))))
        polys.append(pent)

    verts, tris, uvs, normals = _flat_mesh_from_polygons(polys)
    values = _pair_opposite_normals(normals)
    return verts, tris, uvs, list(zip(values, normals))


def build_d20_geometry(
    radius: float = 0.030,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, list[tuple[int, np.ndarray]]]:
    phi = (1.0 + math.sqrt(5.0)) / 2.0
    raw = []
    for s1 in (-1.0, 1.0):
        for s2 in (-1.0, 1.0):
            raw.append(np.array([0.0, s1, s2 * phi]))
            raw.append(np.array([s1, s2 * phi, 0.0]))
            raw.append(np.array([s1 * phi, 0.0, s2]))
    scale = radius / math.sqrt(1.0 + phi * phi)
    pts = [v * scale for v in raw]
    edge_len = 2.0 * scale

    polys: list[list[np.ndarray]] = []
    n_pts = len(pts)
    for i in range(n_pts):
        for j in range(i + 1, n_pts):
            if abs(np.linalg.norm(pts[i] - pts[j]) - edge_len) > 1e-4:
                continue
            for k in range(j + 1, n_pts):
                if (
                    abs(np.linalg.norm(pts[i] - pts[k]) - edge_len) <= 1e-4
                    and abs(np.linalg.norm(pts[j] - pts[k]) - edge_len) <= 1e-4
                ):
                    polys.append([pts[i], pts[j], pts[k]])

    verts, tris, uvs, normals = _flat_mesh_from_polygons(polys)
    values = _pair_opposite_normals(normals)
    return verts, tris, uvs, list(zip(values, normals))


def _make_poly_die_atlas(
    sides: int,
    values: list[int],
    base_rgba: list[float],
    path: Path,
) -> None:
    """Generate a crisp numbered UV texture atlas for a polyhedral die (d4/d8/d10/d12/d20)."""
    cell = 128
    cols = 4
    rows = max(1, (len(values) + cols - 1) // cols)
    w, h = cols * cell, rows * cell

    br = int(round(base_rgba[0] * 255))
    bg = int(round(base_rgba[1] * 255))
    bb = int(round(base_rgba[2] * 255))

    img = Image.new("RGB", (w, h), (br, bg, bb))
    draw = ImageDraw.Draw(img)

    edge_col = (max(0, br - 36), max(0, bg - 36), max(0, bb - 36))
    ink_col = (252, 246, 222)  # Warm ivory-gold engraved numeral
    shadow_col = (max(0, br - 75), max(0, bg - 75), max(0, bb - 75))

    font_size = 56 if sides <= 10 else (52 if sides == 12 else 44)
    font = _load_font(font_size)

    for idx, val in enumerate(values):
        c = idx % cols
        r = idx // cols
        x0 = c * cell
        y0 = r * cell
        cx = x0 + cell // 2
        cy = y0 + cell // 2

        draw.rectangle([x0 + 2, y0 + 2, x0 + cell - 3, y0 + cell - 3], outline=edge_col, width=4)

        label = str(val)
        bbox = draw.textbbox((0, 0), label, font=font)
        tw = bbox[2] - bbox[0]
        th = bbox[3] - bbox[1]
        tx = cx - tw // 2 - bbox[0]
        ty = cy - th // 2 - bbox[1] - (3 if (sides >= 10 and val in (6, 9)) else 0)

        draw.text((tx + 2, ty + 2), label, fill=shadow_col, font=font)
        draw.text((tx, ty), label, fill=ink_col, font=font)

        if sides >= 10 and val in (6, 9):
            bar_w = max(14, tw // 2 + 4)
            bar_y = cy + th // 2 + 4
            draw.line([(cx - bar_w // 2, bar_y), (cx + bar_w // 2, bar_y)], fill=ink_col, width=4)

    img.save(path, format="PNG")


def d6_face_table() -> list[tuple[int, np.ndarray]]:
    return [
        (1, np.array([0.0, 0.0, 1.0])),
        (6, np.array([0.0, 0.0, -1.0])),
        (2, np.array([1.0, 0.0, 0.0])),
        (5, np.array([-1.0, 0.0, 0.0])),
        (3, np.array([0.0, 1.0, 0.0])),
        (4, np.array([0.0, -1.0, 0.0])),
    ]


def d2_face_table() -> list[tuple[int, np.ndarray]]:
    return [
        (1, np.array([0.0, 0.0, 1.0])),   # Heads
        (2, np.array([0.0, 0.0, -1.0])),  # Tails
    ]


def _make_felt_texture(path: Path, rng: np.random.Generator) -> None:
    """Create a rich, seamlessly tiling finely woven emerald-green felt texture."""
    size = 512
    base = np.zeros((size, size, 3), dtype=np.float32)
    base[:, :, 0] = 14.0
    base[:, :, 1] = 84.0
    base[:, :, 2] = 46.0
    # Seamless tileable fine twill cross-hatch + soft micro-fiber noise
    yy, xx = np.mgrid[0:size, 0:size].astype(np.float32)
    t = 2.0 * math.pi / size
    fine_noise = rng.normal(0.0, 4.2, size=(size, size, 1)).astype(np.float32)
    weave = (
        1.8 * np.sin(xx * t * 64.0) * np.sin(yy * t * 64.0)
        + 1.0 * np.sin((xx + yy) * t * 48.0)
        + 1.2 * np.sin(xx * t * 4.0 + np.cos(yy * t * 4.0))
    )[:, :, None]
    arr = np.clip(base + fine_noise + weave, 0, 255).astype(np.uint8)
    Image.fromarray(arr, mode="RGB").save(path)


def _make_wood_texture(path: Path, rng: np.random.Generator, dark: bool = False) -> None:
    """Create a rich procedural walnut/mahogany wood grain texture."""
    size = 512
    yy, xx = np.mgrid[0:size, 0:size].astype(np.float32)
    # Multi-frequency walnut cathedral grain + longitudinal pores
    warp = 3.2 * np.sin(xx * 0.025) + 1.4 * np.cos(xx * 0.065 + yy * 0.012)
    ring_primary = np.sin(yy * 0.14 + warp) * 0.5 + 0.5
    ring_secondary = np.sin(yy * 0.34 + warp * 1.3 + 1.1) * 0.5 + 0.5
    grain = 0.68 * ring_primary + 0.32 * (ring_secondary ** 1.6)
    streaks = np.sin(yy * 1.25 + 0.5 * warp) * 0.5 + 0.5
    pores = rng.normal(0.0, 3.2, size=(size, size)).astype(np.float32)
    if dark:
        r = 44 + 28 * grain + 6 * streaks + pores
        g = 26 + 16 * grain + 4 * streaks + pores * 0.7
        b = 16 + 10 * grain + 2 * streaks + pores * 0.5
    else:
        r = 104 + 48 * grain + 10 * streaks + pores
        g = 56 + 29 * grain + 6 * streaks + pores * 0.7
        b = 26 + 16 * grain + 3 * streaks + pores * 0.5
    arr = np.stack([r, g, b], axis=-1)
    arr = np.clip(arr, 0, 255).astype(np.uint8)
    Image.fromarray(arr, mode="RGB").save(path)


def _make_coin_texture(path: Path, is_heads: bool) -> None:
    """Create a high-contrast metallic coin face texture (Heads or Tails)."""
    size = 256
    if is_heads:
        bg = (242, 198, 66)
        ring = (188, 138, 28)
        inner = (255, 224, 110)
        fg = (96, 58, 12)
        letter = "H"
    else:
        bg = (224, 178, 54)
        ring = (48, 62, 108)
        inner = (34, 48, 86)
        fg = (244, 214, 108)
        letter = "T"

    img = Image.new("RGB", (size, size), bg)
    draw = ImageDraw.Draw(img)
    draw.ellipse([10, 10, size - 10, size - 10], outline=ring, width=10)
    draw.ellipse([28, 28, size - 28, size - 28], fill=inner, outline=ring, width=4)

    font = _load_font(124)
    bbox = draw.textbbox((0, 0), letter, font=font)
    tw = bbox[2] - bbox[0]
    th = bbox[3] - bbox[1]
    draw.text(
        ((size - tw) / 2 - bbox[0], (size - th) / 2 - bbox[1] - 4),
        letter,
        fill=fg,
        font=font,
    )
    img.save(path)


def _load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    return mujoco_gpu.load_font(size, bold=True)


def _add_d6_pips(body: Any, half: float) -> None:
    """Attach crisp 3D visual-only pip markers to all 6 faces of a d6."""
    # 2D pip coordinates in [-1, 1] x [-1, 1] for values 1..6
    s = 0.52 * half
    pip_layouts: dict[int, list[tuple[float, float]]] = {
        1: [(0.0, 0.0)],
        2: [(-s, -s), (s, s)],
        3: [(-s, -s), (0.0, 0.0), (s, s)],
        4: [(-s, -s), (-s, s), (s, -s), (s, s)],
        5: [(-s, -s), (-s, s), (0.0, 0.0), (s, -s), (s, s)],
        6: [(-s, -s), (-s, 0.0), (-s, s), (s, -s), (s, 0.0), (s, s)],
    }
    # (value, normal, u_axis, v_axis, quat_z_to_normal)
    # Using axisangle or quat to orient cylinder Z axis along each face normal.
    sq2 = math.sqrt(0.5)
    faces = [
        (1, (0, 0, 1), (1, 0, 0), (0, 1, 0), [1.0, 0.0, 0.0, 0.0]),
        (6, (0, 0, -1), (1, 0, 0), (0, -1, 0), [0.0, 1.0, 0.0, 0.0]),
        (2, (1, 0, 0), (0, 1, 0), (0, 0, 1), [sq2, 0.0, sq2, 0.0]),
        (5, (-1, 0, 0), (0, -1, 0), (0, 0, 1), [sq2, 0.0, -sq2, 0.0]),
        (3, (0, 1, 0), (-1, 0, 0), (0, 0, 1), [sq2, -sq2, 0.0, 0.0]),
        (4, (0, -1, 0), (1, 0, 0), (0, 0, 1), [sq2, sq2, 0.0, 0.0]),
    ]
    pip_r = 0.165 * half
    pip_h = 0.00045
    for val, n, u, v, quat in faces:
        rgba = [0.76, 0.12, 0.16, 1.0] if val == 1 else [0.12, 0.12, 0.14, 1.0]
        r_use = pip_r * 1.25 if val == 1 else pip_r
        for pu, pv in pip_layouts[val]:
            pos = [
                n[0] * (half + pip_h * 0.5) + u[0] * pu + v[0] * pv,
                n[1] * (half + pip_h * 0.5) + u[1] * pu + v[1] * pv,
                n[2] * (half + pip_h * 0.5) + u[2] * pu + v[2] * pv,
            ]
            body.add_geom(
                type=mujoco.mjtGeom.mjGEOM_CYLINDER,
                size=[r_use, pip_h, 0.0],
                pos=pos,
                quat=quat,
                rgba=rgba,
                contype=0,
                conaffinity=0,
                mass=0.0,
            )


def _lookat_xyaxes(eye: np.ndarray, target: np.ndarray, up: np.ndarray = np.array([0.0, 0.0, 1.0])) -> list[float]:
    """Compute MuJoCo camera xyaxes=[x_x, x_y, x_z, y_x, y_y, y_z] looking from eye to target."""
    forward = _normalize(target - eye)
    right = _normalize(np.cross(forward, up))
    cam_up = _normalize(np.cross(right, forward))
    return [
        float(right[0]), float(right[1]), float(right[2]),
        float(cam_up[0]), float(cam_up[1]), float(cam_up[2]),
    ]


def _random_unit_quat(rng: np.random.Generator) -> list[float]:
    """Uniform random quaternion [w, x, y, z] via Shoemake's method."""
    u1, u2, u3 = rng.random(3)
    s1 = math.sqrt(1.0 - u1)
    s2 = math.sqrt(u1)
    t1 = 2.0 * math.pi * u2
    t2 = 2.0 * math.pi * u3
    return [
        s2 * math.cos(t2),
        s1 * math.sin(t1),
        s1 * math.cos(t1),
        s2 * math.sin(t2),
    ]


def build_scene(
    dice_specs: list[dict[str, Any]],
    rng: np.random.Generator,
    tex_dir: Path,
) -> tuple[mujoco.MjModel, list[dict[str, Any]]]:
    """Construct the procedural MjSpec dice tray and compile to MjModel."""
    spec = mujoco.MjSpec()
    spec.modelname = "vivy_dice_tray"

    # Physics tuning (following MuJoCo best practices)
    spec.option.timestep = TIMESTEP
    spec.option.gravity = [0.0, 0.0, -9.81]
    spec.option.integrator = mujoco.mjtIntegrator.mjINT_IMPLICITFAST
    spec.option.cone = mujoco.mjtCone.mjCONE_ELLIPTIC
    spec.option.impratio = 5.0
    spec.option.iterations = 60

    # Offscreen framebuffer, 4x MSAA anti-aliasing & crisp shadows
    spec.visual.global_.offwidth = WIDTH
    spec.visual.global_.offheight = HEIGHT
    spec.visual.quality.offsamples = 0 if IS_OSMESA else 4
    spec.visual.quality.shadowsize = 1024 if IS_OSMESA else 2048
    spec.visual.headlight.ambient = [0.16, 0.15, 0.14]
    spec.visual.headlight.diffuse = [0.22, 0.21, 0.20]
    spec.visual.headlight.specular = [0.18, 0.17, 0.16]
    spec.visual.rgba.haze = [0.08, 0.06, 0.05, 1.0]

    # Subtle warm studio gradient skybox
    spec.add_texture(
        name="studio_sky",
        type=mujoco.mjtTexture.mjTEXTURE_SKYBOX,
        builtin=mujoco.mjtBuiltin.mjBUILTIN_GRADIENT,
        rgb1=[0.16, 0.13, 0.11],
        rgb2=[0.05, 0.04, 0.04],
        width=256,
        height=256,
    )

    # Generate procedural textures
    felt_path = tex_dir / "felt.png"
    wood_path = tex_dir / "wood.png"
    table_path = tex_dir / "table.png"
    heads_path = tex_dir / "coin_heads.png"
    tails_path = tex_dir / "coin_tails.png"
    _make_felt_texture(felt_path, rng)
    _make_wood_texture(wood_path, rng, dark=False)
    _make_wood_texture(table_path, rng, dark=True)
    _make_coin_texture(heads_path, is_heads=True)
    _make_coin_texture(tails_path, is_heads=False)

    # Register textures & materials
    spec.add_texture(
        name="felt_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        file=str(felt_path),
    )
    spec.add_material(
        name="felt_mat",
        textures=["", "felt_tex", "", "", "", "", "", "", "", ""],
        texrepeat=[3.0, 3.0],
        specular=0.04,
        shininess=0.05,
        reflectance=0.0,
    )

    spec.add_texture(
        name="wood_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        file=str(wood_path),
    )
    spec.add_material(
        name="wood_mat",
        textures=["", "wood_tex", "", "", "", "", "", "", "", ""],
        texrepeat=[2.0, 1.0],
        specular=0.42,
        shininess=0.52,
        reflectance=0.04,
    )
    spec.add_material(
        name="wall_trim_mat",
        rgba=[0.52, 0.34, 0.16, 1.0],
        specular=0.68,
        shininess=0.72,
    )

    spec.add_texture(
        name="table_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        file=str(table_path),
    )
    spec.add_material(
        name="table_mat",
        textures=["", "table_tex", "", "", "", "", "", "", "", ""],
        texrepeat=[4.0, 4.0],
        specular=0.15,
        shininess=0.25,
        reflectance=0.02,
    )

    spec.add_texture(
        name="coin_heads_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        file=str(heads_path),
    )
    spec.add_material(
        name="coin_heads_mat",
        textures=["", "coin_heads_tex", "", "", "", "", "", "", "", ""],
        specular=0.95,
        shininess=0.9,
    )

    spec.add_texture(
        name="coin_tails_tex",
        type=mujoco.mjtTexture.mjTEXTURE_2D,
        file=str(tails_path),
    )
    spec.add_material(
        name="coin_tails_mat",
        textures=["", "coin_tails_tex", "", "", "", "", "", "", "", ""],
        specular=0.95,
        shininess=0.9,
    )

    # Metallic gold coin & ivory d6 materials; polyhedral dice get per-face numbered atlases below
    for s, col in DIE_COLORS.items():
        if s == 2:
            spec.add_material(
                name=f"die_mat_d{s}",
                rgba=col,
                specular=0.95,
                shininess=0.9,
            )
        elif s == 6:
            spec.add_material(
                name=f"die_mat_d{s}",
                rgba=col,
                specular=0.75,
                shininess=0.8,
            )

    # Warm 3-point studio lighting
    spec.worldbody.add_light(
        name="key_light",
        pos=[-0.34, -0.30, 0.88],
        dir=[0.34, 0.30, -0.88],
        diffuse=[0.96, 0.88, 0.78],
        specular=[0.78, 0.72, 0.64],
        ambient=[0.06, 0.05, 0.05],
        castshadow=True,
    )
    spec.worldbody.add_light(
        name="fill_light",
        pos=[0.44, 0.18, 0.66],
        dir=[-0.44, -0.18, -0.66],
        diffuse=[0.35, 0.40, 0.48],
        specular=[0.28, 0.30, 0.35],
        castshadow=False,
    )
    spec.worldbody.add_light(
        name="rim_light",
        pos=[0.0, 0.52, 0.56],
        dir=[0.0, -0.52, -0.56],
        diffuse=[0.44, 0.35, 0.26],
        specular=[0.48, 0.40, 0.30],
        castshadow=False,
    )

    # Overhead-angled camera framing the octagonal tray with room for the HUD bar
    cam_eye = np.array([0.0, -0.40, 0.57])
    cam_target = np.array([0.0, -0.025, 0.01])
    spec.worldbody.add_camera(
        name="tray_cam",
        pos=cam_eye.tolist(),
        xyaxes=_lookat_xyaxes(cam_eye, cam_target),
        fovy=45.0,
    )

    # Dark wood tabletop underneath
    spec.worldbody.add_geom(
        name="tabletop",
        type=mujoco.mjtGeom.mjGEOM_PLANE,
        pos=[0.0, 0.0, -0.024],
        size=[1.5, 1.5, 0.1],
        material="table_mat",
        contype=0,
        conaffinity=0,
    )

    # Felt tray floor (flat cylinder at z=0.0 top surface)
    felt_radius = TRAY_APOTHEM / math.cos(math.pi / 8.0) + 0.008
    spec.worldbody.add_geom(
        name="tray_felt",
        type=mujoco.mjtGeom.mjGEOM_CYLINDER,
        pos=[0.0, 0.0, -0.012],
        size=[felt_radius, 0.012, 0.0],
        material="felt_mat",
        condim=4,
        friction=[0.44, 0.010, 0.002],
        solref=[0.007, 0.56],
    )

    # Octagonal wooden walls with beveled upper rim
    side_half = (TRAY_APOTHEM + WALL_THICKNESS * 0.5) * math.tan(math.pi / 8.0) + 0.008
    wall_r = TRAY_APOTHEM + WALL_THICKNESS * 0.5
    for i in range(8):
        angle = i * (math.pi / 4.0)
        cx = wall_r * math.cos(angle)
        cy = wall_r * math.sin(angle)
        # Rotate box around Z by angle (quat = [cos(a/2), 0, 0, sin(a/2)])
        q = [math.cos(angle / 2.0), 0.0, 0.0, math.sin(angle / 2.0)]
        spec.worldbody.add_geom(
            name=f"wall_{i}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[cx, cy, WALL_HEIGHT * 0.5 - 0.012],
            quat=q,
            size=[WALL_THICKNESS * 0.5, side_half, (WALL_HEIGHT + 0.012) * 0.5],
            material="wood_mat",
            condim=3,
            friction=[0.30, 0.004, 0.001],
            solref=[0.005, 0.26],
        )
        # Subtle warm brass top bevel cap (visual only)
        spec.worldbody.add_geom(
            name=f"wall_trim_{i}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[cx, cy, WALL_HEIGHT + 0.002],
            quat=q,
            size=[WALL_THICKNESS * 0.36, side_half * 0.99, 0.003],
            material="wall_trim_mat",
            contype=0,
            conaffinity=0,
        )
        # Invisible upper guard wall so wild ricochets never escape the tray
        spec.worldbody.add_geom(
            name=f"wall_guard_{i}",
            type=mujoco.mjtGeom.mjGEOM_BOX,
            pos=[cx, cy, WALL_HEIGHT + 0.16],
            quat=q,
            size=[WALL_THICKNESS * 0.5, side_half, 0.16],
            rgba=[0.0, 0.0, 0.0, 0.0],
            condim=3,
            friction=[0.30, 0.005, 0.001],
            solref=[0.008, 0.55],
        )

    # Register UV-mapped numbered polyhedron meshes & texture atlases once per needed die type
    mesh_builders = {
        4: build_d4_geometry,
        8: build_d8_geometry,
        10: build_d10_geometry,
        12: build_d12_geometry,
        20: build_d20_geometry,
    }
    poly_face_tables: dict[int, list[tuple[int, np.ndarray]]] = {}
    needed_sides = {int(d["sides"]) for d in dice_specs}
    for s in sorted(needed_sides):
        if s in mesh_builders:
            verts, tris, uvs, face_table = mesh_builders[s]()
            values = [v for v, _ in face_table]
            atlas_path = tex_dir / f"die_atlas_d{s}.png"
            _make_poly_die_atlas(s, values, DIE_COLORS[s], atlas_path)
            tex_name = f"die_tex_d{s}"
            spec.add_texture(
                name=tex_name,
                type=mujoco.mjtTexture.mjTEXTURE_2D,
                file=str(atlas_path),
            )
            spec.add_material(
                name=f"die_mat_d{s}",
                textures=["", tex_name, "", "", "", "", "", "", "", ""],
                rgba=[1.0, 1.0, 1.0, 1.0],
                specular=0.75,
                shininess=0.8,
            )
            spec.add_mesh(
                name=f"mesh_d{s}",
                uservert=verts.flatten(),
                userface=tris.flatten(),
                usertexcoord=uvs.flatten(),
            )
            poly_face_tables[s] = face_table

    # Add dice bodies with randomized drop poses & ballistic mid-air pre-roll toward center
    n_dice = len(dice_specs)
    die_records: list[dict[str, Any]] = []
    # Pick a random throw direction across the tray
    base_throw_angle = float(rng.uniform(0.0, 2.0 * math.pi))
    base_tx = math.cos(base_throw_angle)
    base_ty = math.sin(base_throw_angle)
    base_perp_x, base_perp_y = -base_ty, base_tx

    for idx, dspec in enumerate(dice_specs):
        sides = int(dspec["sides"])
        body_name = f"die_{idx}"
        joint_name = f"die_jnt_{idx}"

        # Spawn dice on the near side of the tray (opposite the throw direction) high enough
        # for a visible mid-air pre-roll before their first bounce near the middle of the felt.
        if n_dice == 1:
            start_x = -base_tx * 0.135 + float(rng.uniform(-0.025, 0.025))
            start_y = -base_ty * 0.135 + float(rng.uniform(-0.025, 0.025))
        else:
            # Spread across a fan behind center so dice never overlap even with 8 dice
            frac = (idx / max(n_dice - 1, 1)) - 0.5  # [-0.5, +0.5]
            along_off = -0.135 + 0.032 * (idx % 2) + float(rng.uniform(-0.015, 0.015))
            perp_off = frac * min(0.18, 0.052 * (n_dice - 1)) + float(rng.uniform(-0.012, 0.012))
            start_x = base_tx * along_off + base_perp_x * perp_off
            start_y = base_ty * along_off + base_perp_y * perp_off
            # Keep spawn safely inside the octagonal tray walls
            r_xy = math.hypot(start_x, start_y)
            max_spawn_r = TRAY_APOTHEM - 0.052
            if r_xy > max_spawn_r:
                start_x *= max_spawn_r / r_xy
                start_y *= max_spawn_r / r_xy
        start_z = 0.21 + 0.034 * (idx % 3) + float(rng.uniform(0.0, 0.025))
        start_quat = _random_unit_quat(rng)

        body = spec.worldbody.add_body(
            name=body_name,
            pos=[start_x, start_y, start_z],
            quat=start_quat,
        )
        body.add_freejoint(name=joint_name)

        die_mat_name = f"die_mat_d{sides}"
        if sides == 2:
            # Metallic gold coin
            coin_r = 0.024
            coin_h = 0.0032
            body.add_geom(
                name=f"{body_name}_geom",
                type=mujoco.mjtGeom.mjGEOM_CYLINDER,
                size=[coin_r, coin_h, 0.0],
                material=die_mat_name,
                density=3500.0,
                condim=4,
                friction=[0.55, 0.012, 0.002],
                solref=[0.006, 0.34],
            )
            # Heads (+Z) & Tails (-Z) textured medallions
            body.add_geom(
                name=f"{body_name}_heads",
                type=mujoco.mjtGeom.mjGEOM_CYLINDER,
                pos=[0.0, 0.0, coin_h + 0.00025],
                size=[coin_r * 0.90, 0.00025, 0.0],
                material="coin_heads_mat",
                contype=0,
                conaffinity=0,
                mass=0.0,
            )
            body.add_geom(
                name=f"{body_name}_tails",
                type=mujoco.mjtGeom.mjGEOM_CYLINDER,
                pos=[0.0, 0.0, -(coin_h + 0.00025)],
                size=[coin_r * 0.90, 0.00025, 0.0],
                material="coin_tails_mat",
                contype=0,
                conaffinity=0,
                mass=0.0,
            )
            face_table = d2_face_table()
        elif sides == 6:
            half = 0.0205
            body.add_geom(
                name=f"{body_name}_geom",
                type=mujoco.mjtGeom.mjGEOM_BOX,
                size=[half, half, half],
                material=die_mat_name,
                density=1350.0,
                condim=4,
                friction=[0.54, 0.015, 0.003],
                solref=[0.006, 0.38],
            )
            _add_d6_pips(body, half)
            face_table = d6_face_table()
        else:
            # Tetrahedra (d4) have sharp 3-corner base contacts that can chatter if underdamped
            poly_solref = [0.008, 1.15] if sides == 4 else [0.006, 0.44]
            body.add_geom(
                name=f"{body_name}_geom",
                type=mujoco.mjtGeom.mjGEOM_MESH,
                meshname=f"mesh_d{sides}",
                material=die_mat_name,
                density=1350.0,
                condim=4,
                friction=[0.46, 0.010, 0.002],
                solref=poly_solref,
            )
            face_table = poly_face_tables[sides]

        # Gentle upward lob for a visible mid-air pre-roll, aimed so the first bounce
        # lands near the middle of the tray instead of slamming straight into the far wall.
        vz = float(rng.uniform(0.05, 0.35))
        drop_h = max(0.05, start_z - 0.022)
        t_air = (vz + math.sqrt(vz * vz + 2.0 * 9.81 * drop_h)) / 9.81

        # First-bounce target zone near the center of the felt
        target_along = float(rng.uniform(-0.045, 0.030))
        target_perp = float(rng.uniform(-0.060, 0.060))
        target_x = base_tx * target_along + base_perp_x * target_perp
        target_y = base_ty * target_along + base_perp_y * target_perp

        vx = (target_x - start_x) / t_air
        vy = (target_y - start_y) / t_air
        # Clamp horizontal speed to a natural tabletop toss (0.58..1.05 m/s)
        v_h = math.hypot(vx, vy)
        if v_h > 1.05:
            scale_v = 1.05 / v_h
            vx *= scale_v
            vy *= scale_v
        elif v_h < 0.58:
            if v_h > 1e-4:
                scale_v = 0.58 / v_h
                vx *= scale_v
                vy *= scale_v
            else:
                vx, vy = base_tx * 0.72, base_ty * 0.72
        lin_vel = [vx, vy, vz]

        # Pre-roll spin in mid-air: forward topspin along the throw axis so the die
        # rolls smoothly forward upon landing, mixed with chaotic 3D tumble for fairness.
        v_h = math.hypot(vx, vy)
        dir_x, dir_y = (vx / v_h, vy / v_h) if v_h > 1e-4 else (base_tx, base_ty)
        # Right-hand rule: rotation around (-dir_y, dir_x, 0) rolls forward along (dir_x, dir_y)
        roll_ax = np.array([-dir_y, dir_x, 0.0], dtype=np.float64)

        if sides == 2:
            ang_vel = [
                float(rng.uniform(22.0, 34.0)) * (1.0 if rng.random() > 0.5 else -1.0),
                float(rng.uniform(-8.0, 8.0)),
                float(rng.uniform(-8.0, 8.0)),
            ]
        else:
            tumble_axis = rng.normal(size=3)
            t_norm = float(np.linalg.norm(tumble_axis))
            tumble_axis = tumble_axis / t_norm if t_norm > 1e-6 else np.array([1.0, 0.0, 0.0])
            topspin = float(rng.uniform(14.0, 22.0))
            chaos = float(rng.uniform(10.0, 18.0))
            w_vec = roll_ax * topspin + tumble_axis * chaos
            ang_vel = [float(w_vec[0]), float(w_vec[1]), float(w_vec[2])]

        die_records.append(
            {
                "sides": sides,
                "body_name": body_name,
                "joint_name": joint_name,
                "face_table": face_table,
                "init_qvel": lin_vel + ang_vel,
            }
        )

    model = spec.compile()
    return model, die_records


def read_resting_face(data: mujoco.MjData, rec: dict[str, Any]) -> dict[str, Any]:
    """Compute a die's actual resting face from its world rotation matrix xmat."""
    rot = data.body(rec["body_name"]).xmat.reshape(3, 3)
    world_up = np.array([0.0, 0.0, 1.0])
    sides = rec["sides"]

    if sides == 4:
        # Tetrahedron apex convention: the face resting flat on the tray floor
        # has its outward normal pointing most downward (min dot with +Z),
        # which uniquely identifies the apex value pointing straight up.
        best_val = 1
        best_dot = 2.0
        for val, local_n in rec["face_table"]:
            world_n = rot @ local_n
            d = float(np.dot(world_n, world_up))
            if d < best_dot:
                best_dot = d
                best_val = val
    else:
        best_val = 1
        best_dot = -2.0
        for val, local_n in rec["face_table"]:
            world_n = rot @ local_n
            d = float(np.dot(world_n, world_up))
            if d > best_dot:
                best_dot = d
                best_val = val

    if sides == 2:
        label = "Heads" if best_val == 1 else "Tails"
    else:
        label = str(best_val)

    return {"sides": sides, "value": int(best_val), "label": label}


def _overlay_settled_hud(rgb: np.ndarray, rolls: list[dict[str, Any]]) -> np.ndarray:
    """Draw a sleek translucent result pill bar at the bottom of the settled frame."""
    img = Image.fromarray(rgb, mode="RGB").convert("RGBA")
    overlay = Image.new("RGBA", img.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    scale = HEIGHT / 480.0
    font = _load_font(int(round(23 * scale)))
    pill_h = int(round(44 * scale))
    dot_r = int(round(7 * scale))
    dot_space = int(round(24 * scale))
    pad_left = int(round(14 * scale))
    pad_right = int(round(16 * scale))
    gap = int(round(10 * scale))
    row_gap = int(round(9 * scale))
    radius = int(round(12 * scale))
    border_w = max(2, int(round(2.5 * scale)))

    items: list[tuple[str, tuple[int, int, int], int]] = []
    for r in rolls:
        sides = r["sides"]
        text = f"Coin: {r['label']}" if sides == 2 else f"d{sides}: {r['label']}"
        bbox = draw.textbbox((0, 0), text, font=font)
        tw = bbox[2] - bbox[0]
        items.append((text, DIE_BADGE_RGB[sides], pad_left + dot_space + tw + pad_right))

    rows: list[list[tuple[str, tuple[int, int, int], int]]] = [[]]
    max_row_w = WIDTH - int(round(28 * scale))
    cur_w = 0
    for item in items:
        w = item[2]
        if rows[-1] and cur_w + gap + w > max_row_w:
            rows.append([item])
            cur_w = w
        else:
            if rows[-1]:
                cur_w += gap
            rows[-1].append(item)
            cur_w += w

    total_h = len(rows) * pill_h + (len(rows) - 1) * row_gap
    y_start = HEIGHT - total_h - int(round(14 * scale))

    for r_idx, row in enumerate(rows):
        row_w = sum(it[2] for it in row) + gap * (len(row) - 1)
        x = (WIDTH - row_w) // 2
        y = y_start + r_idx * (pill_h + row_gap)
        for text, rgb_col, w in row:
            draw.rounded_rectangle(
                [x, y, x + w, y + pill_h],
                radius=radius,
                fill=(16, 20, 24, 222),
                outline=(*rgb_col, 245),
                width=border_w,
            )
            dot_cy = y + pill_h // 2
            draw.ellipse(
                [x + pad_left, dot_cy - dot_r, x + pad_left + dot_r * 2, dot_cy + dot_r],
                fill=(*rgb_col, 255),
            )
            bbox = draw.textbbox((0, 0), text, font=font)
            th = bbox[3] - bbox[1]
            draw.text(
                (x + pad_left + dot_space, y + (pill_h - th) / 2 - bbox[1] - 1),
                text,
                fill=(248, 248, 250, 255),
                font=font,
            )
            x += w + gap

    return np.asarray(Image.alpha_composite(img, overlay).convert("RGB"), dtype=np.uint8)


def simulate_and_render(payload: dict[str, Any]) -> dict[str, Any]:
    dice_specs = payload.get("dice")
    if not isinstance(dice_specs, list) or not dice_specs:
        raise ValueError("`dice` must be a non-empty list")
    if len(dice_specs) > MAX_DICE:
        raise ValueError(f"at most {MAX_DICE} dice per roll")
    for d in dice_specs:
        sides = d.get("sides") if isinstance(d, dict) else None
        if sides not in VALID_SIDES:
            raise ValueError(f"unsupported die sides: {sides!r} (valid: {VALID_SIDES})")

    output_mp4 = payload.get("output_mp4")
    if not isinstance(output_mp4, str) or not output_mp4:
        raise ValueError("`output_mp4` must be a non-empty path string")
    keyframe_png = payload.get("keyframe_png")
    seed = payload.get("seed")
    rng = np.random.default_rng(seed)

    with tempfile.TemporaryDirectory(prefix="vivy_dice_tex_") as tmp_tex:
        model, die_records = build_scene(dice_specs, rng, Path(tmp_tex))

    data = mujoco.MjData(model)
    for rec in die_records:
        data.joint(rec["joint_name"]).qvel[:] = rec["init_qvel"]
    mujoco.mj_forward(model, data)

    out_path = Path(output_mp4)
    out_path.parent.mkdir(parents=True, exist_ok=True)

    # Precompute geom IDs for realistic contact-driven stereo audio
    die_geom_sides: dict[int, int] = {}
    die_geom_jnt: dict[int, int] = {}
    for rec in die_records:
        gname = f"{rec['body_name']}_geom"
        try:
            gid = int(model.geom(gname).id)
            die_geom_sides[gid] = int(rec["sides"])
            die_geom_jnt[gid] = int(model.joint(rec["joint_name"]).dofadr[0])
        except KeyError:
            pass

    audio_events: list[tuple[float, str, float, float]] = []
    last_pair_sfx: dict[tuple[int, int], float] = {}
    rendered_frames = 0
    step_count = 0

    with tempfile.TemporaryDirectory(prefix="vivy-dice-av-") as av_tmp:
        raw_video_mp4 = str(Path(av_tmp) / "raw_video.mp4")
        audio_wav = str(Path(av_tmp) / "audio.wav")

        ffmpeg_cmd = [
            "ffmpeg",
            "-y",
            "-loglevel",
            "error",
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
            *mujoco_gpu.ffmpeg_h264_args(crf=20),
            raw_video_mp4,
        ]

        writer = mujoco_gpu.AsyncVideoWriter(ffmpeg_cmd)

        frame_dt = 1.0 / FPS
        next_frame_t = 0.0
        settled_elapsed = 0.0

        try:
            with mujoco_gpu.SceneRenderer(model, height=HEIGHT, width=WIDTH) as renderer:
                while data.time < MAX_SIM_SECONDS:
                    if data.time >= next_frame_t - 1e-9:
                        ready = renderer.submit_frame(data, camera="tray_cam")
                        if ready is not None:
                            writer.write(ready[0])
                            rendered_frames += 1
                        next_frame_t += frame_dt

                    mujoco.mj_step(model, data)
                    step_count += 1

                    # Sample real contacts at 250 Hz for felt thuds, wood knocks & die clatter
                    if step_count % 2 == 0 and data.ncon > 0:
                        sim_t = float(data.time)
                        for c_idx in range(data.ncon):
                            con = data.contact[c_idx]
                            g1 = int(con.geom1)
                            g2 = int(con.geom2)
                            s1 = die_geom_sides.get(g1)
                            s2 = die_geom_sides.get(g2)
                            if s1 is None and s2 is None:
                                continue
                            pair = (min(g1, g2), max(g1, g2))
                            if sim_t - last_pair_sfx.get(pair, -1.0) < 0.045:
                                continue

                            # Estimate impact speed from die linear velocity
                            v1 = (
                                data.qvel[die_geom_jnt[g1] : die_geom_jnt[g1] + 3]
                                if g1 in die_geom_jnt
                                else np.zeros(3)
                            )
                            v2 = (
                                data.qvel[die_geom_jnt[g2] : die_geom_jnt[g2] + 3]
                                if g2 in die_geom_jnt
                                else np.zeros(3)
                            )
                            rel_speed = float(np.linalg.norm(v1 - v2))
                            if rel_speed < 0.14:
                                continue

                            last_pair_sfx[pair] = sim_t
                            pan = float(con.pos[0]) / max(TRAY_APOTHEM, 0.1)
                            intensity = min(1.0, (rel_speed - 0.08) / 1.45)

                            if s1 is not None and s2 is not None:
                                kind = "coin_clink" if (s1 == 2 or s2 == 2) else "dice_clack"
                            else:
                                other_gid = g2 if s1 is not None else g1
                                die_s = s1 if s1 is not None else s2
                                other_name = (
                                    mujoco.mj_id2name(model, mujoco.mjtObj.mjOBJ_GEOM, other_gid)
                                    or ""
                                )
                                if die_s == 2 and rel_speed > 0.30:
                                    kind = "coin_clink"
                                elif "wall" in other_name or "rim" in other_name:
                                    kind = "wood_rim"
                                else:
                                    kind = "felt_thud"
                            audio_events.append((sim_t, kind, intensity, pan))

                    # Check if all dice are settled
                    all_calm = True
                    for rec in die_records:
                        qvel = data.joint(rec["joint_name"]).qvel
                        lin_speed = float(np.linalg.norm(qvel[:3]))
                        ang_speed = float(np.linalg.norm(qvel[3:]))
                        if lin_speed > SETTLE_LIN_VEL or ang_speed > SETTLE_ANG_VEL:
                            all_calm = False
                            break

                    if all_calm:
                        settled_elapsed += TIMESTEP
                        if settled_elapsed >= SETTLE_DURATION:
                            break
                    else:
                        settled_elapsed = 0.0

                tail = renderer.flush()
                if tail is not None:
                    writer.write(tail[0])
                    rendered_frames += 1

                # Read final settled faces from physics state
                rolls = [read_resting_face(data, rec) for rec in die_records]

                # Render final settled frame with crisp HUD pill bar and hold ~0.8s
                final_rgb = renderer.render_frame(data, camera="tray_cam").copy()
                hud_rgb = _overlay_settled_hud(final_rgb, rolls)

                hold_frames = max(1, int(round(HOLD_SECONDS * FPS)))
                hud_bytes = hud_rgb.tobytes()
                for _ in range(hold_frames):
                    writer.write(hud_bytes)
                    rendered_frames += 1

                if isinstance(keyframe_png, str) and keyframe_png:
                    kf_path = Path(keyframe_png)
                    kf_path.parent.mkdir(parents=True, exist_ok=True)
                    Image.fromarray(hud_rgb, mode="RGB").save(kf_path)
        except BaseException:
            writer.abort()
            raise

        writer.close()

        duration_s = rendered_frames / float(FPS)
        mujoco_gpu.synthesize_contact_wav(
            audio_events,
            duration_s,
            audio_wav,
            seed=int(rng.integers(1, 1_000_000)),
        )
        mujoco_gpu.mux_wav_into_mp4(raw_video_mp4, audio_wav, str(out_path))

    return {
        "ok": True,
        "rolls": rolls,
        "video_path": str(out_path),
    }


def run_request(payload: dict[str, Any]) -> dict[str, Any]:
    return simulate_and_render(payload)


def main() -> None:
    try:
        raw = sys.stdin.buffer.read().decode("utf-8")
        payload = json.loads(raw)
        result = simulate_and_render(payload)
        sys.stdout.write(json.dumps(result) + "\n")
    except Exception as exc:
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        sys.exit(1)


if __name__ == "__main__":
    main()
