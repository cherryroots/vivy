"""Self-contained tests for `scripts/mujoco_dice.py` (no MuJoCo or GPU required)."""

from __future__ import annotations

import json
import subprocess
import sys
import types
from pathlib import Path

import numpy as np
import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco_dice
from PIL import ImageFont


def test_polyhedra_geometry_and_d20_relative_tolerance() -> None:
    for sides, builder in [
        (4, mujoco_dice.build_d4_geometry),
        (8, mujoco_dice.build_d8_geometry),
        (10, mujoco_dice.build_d10_geometry),
        (12, mujoco_dice.build_d12_geometry),
        (20, mujoco_dice.build_d20_geometry),
    ]:
        verts, tris, uvs, face_table = builder()
        assert len(face_table) == sides
        assert len(tris) >= sides
        assert len(uvs) == len(verts)
        assert sorted(v for v, _ in face_table) == list(range(1, sides + 1))

        # Every normal must be unit-length.
        for _, n in face_table:
            assert np.linalg.norm(n) == pytest.approx(1.0, abs=1e-6)

        # Opposite faces on d8/d10/d12/d20 must sum to N + 1.
        if sides >= 8:
            by_val = {val: n for val, n in face_table}
            for val, n in face_table:
                opp = (sides + 1) - val
                assert float(np.dot(n, by_val[opp])) < -0.5

    # d20 relative tolerance must work at extreme radii too.
    _, tris_small, _, ft_small = mujoco_dice.build_d20_geometry(radius=0.001)
    assert len(ft_small) == 20
    assert len(tris_small) == 20
    _, tris_large, _, ft_large = mujoco_dice.build_d20_geometry(radius=10.0)
    assert len(ft_large) == 20
    assert len(tris_large) == 20


def test_d4_apex_corners_and_texture_atlas_ink_near_all_vertices() -> None:
    verts, _tris, uvs, face_table = mujoco_dice.build_d4_geometry()
    corners_by_face = mujoco_dice.d4_face_corners(verts, uvs, face_table)
    assert len(corners_by_face) == 4

    for f_idx, corners in enumerate(corners_by_face):
        opposite_val = f_idx + 1
        apex_vals = sorted(val for _u, _v, val in corners)
        expected = sorted(v for v in (1, 2, 3, 4) if v != opposite_val)
        assert apex_vals == expected

    atlas = mujoco_dice._make_d4_die_atlas_array(
        mujoco_dice.DIE_COLORS[4],
        verts=verts,
        uvs=uvs,
        face_table=face_table,
    )
    h, w, c = atlas.shape
    assert c == 3
    assert w == 4 * h

    # Each corner's numeral region (50% from cell center toward corner) must have bright ink pixels.
    cell = h
    for f_idx, corners in enumerate(corners_by_face):
        cx = f_idx * cell + cell / 2.0
        cy = cell / 2.0
        for u, v, _apex_val in corners:
            px = round(cx + 0.50 * (u * w - cx))
            py = round(cy + 0.50 * (v * h - cy))
            patch = atlas[max(0, py - 18) : min(h, py + 19), max(0, px - 18) : min(w, px + 19)]
            # Warm ivory ink is much brighter (G > 200) than amethyst background (G ~ 56).
            assert int(np.max(patch[:, :, 1])) > 200


def test_read_resting_face_all_die_types() -> None:
    def _fake_data(rot: np.ndarray):
        return types.SimpleNamespace(
            body=lambda _name: types.SimpleNamespace(xmat=rot.reshape(9))
        )

    # d2 & d6 with identity rotation -> +Z is value 1
    eye = np.eye(3, dtype=np.float64)
    assert mujoco_dice.read_resting_face(
        _fake_data(eye),
        {"sides": 2, "body_name": "die_0", "face_table": mujoco_dice.d2_face_table()},
    ) == {"sides": 2, "value": 1, "label": "Heads"}
    assert mujoco_dice.read_resting_face(
        _fake_data(np.diag([1.0, -1.0, -1.0])),
        {"sides": 2, "body_name": "die_0", "face_table": mujoco_dice.d2_face_table()},
    ) == {"sides": 2, "value": 2, "label": "Tails"}
    assert mujoco_dice.read_resting_face(
        _fake_data(eye),
        {"sides": 6, "body_name": "die_0", "face_table": mujoco_dice.d6_face_table()},
    )["value"] == 1

    # d4: rotate so face opposite apex `val` points straight down (-Z)
    _, _, _, d4_table = mujoco_dice.build_d4_geometry()
    for expected_val, local_n in d4_table:
        # Build rotation mapping local_n -> [0, 0, -1]
        target = np.array([0.0, 0.0, -1.0])
        v = np.cross(local_n, target)
        s = float(np.linalg.norm(v))
        c = float(np.dot(local_n, target))
        if s < 1e-8:
            rot = np.eye(3) if c > 0 else np.diag([1.0, -1.0, -1.0])
        else:
            vx = np.array([[0, -v[2], v[1]], [v[2], 0, -v[0]], [-v[1], v[0], 0]], dtype=np.float64)
            rot = np.eye(3) + vx + (vx @ vx) * ((1.0 - c) / (s * s))
        res = mujoco_dice.read_resting_face(
            _fake_data(rot),
            {"sides": 4, "body_name": "die_0", "face_table": d4_table},
        )
        assert res["value"] == expected_val


def test_build_scene_uses_ram_textures_and_skips_coins_unless_rolled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    registered_textures: list[dict] = []

    class _FakeSpec:
        def __init__(self) -> None:
            self.option = types.SimpleNamespace()
            self.visual = types.SimpleNamespace(
                global_=types.SimpleNamespace(),
                quality=types.SimpleNamespace(),
                headlight=types.SimpleNamespace(),
                rgba=types.SimpleNamespace(),
            )
            self.worldbody = types.SimpleNamespace(
                add_light=lambda **kw: None,
                add_camera=lambda **kw: None,
                add_geom=lambda **kw: None,
                add_body=lambda **kw: types.SimpleNamespace(
                    add_freejoint=lambda **k: None,
                    add_geom=lambda **k: None,
                ),
            )

        def add_texture(self, **kw) -> None:
            registered_textures.append(kw)

        def add_material(self, **kw) -> None:
            pass

        def add_mesh(self, **kw) -> None:
            pass

        def compile(self):
            return types.SimpleNamespace()

    fake_mj = types.SimpleNamespace(
        MjSpec=_FakeSpec,
        mjtIntegrator=types.SimpleNamespace(mjINT_IMPLICITFAST=0),
        mjtCone=types.SimpleNamespace(mjCONE_ELLIPTIC=0),
        mjtTexture=types.SimpleNamespace(mjTEXTURE_SKYBOX=0, mjTEXTURE_2D=1),
        mjtBuiltin=types.SimpleNamespace(mjBUILTIN_GRADIENT=0, mjBUILTIN_NONE=1),
        mjtGeom=types.SimpleNamespace(
            mjGEOM_PLANE=0,
            mjGEOM_CYLINDER=1,
            mjGEOM_BOX=2,
            mjGEOM_MESH=3,
        ),
    )
    fake_mgpu = types.SimpleNamespace(
        IS_OSMESA=True,
        gpu_size=lambda ow, oh, gw, gh: (ow, oh),
        gpu_fps=lambda ofps, gfps: ofps,
        load_font=lambda size, bold=True: ImageFont.load_default(),
    )
    monkeypatch.setattr(mujoco_dice, "mujoco", fake_mj)
    monkeypatch.setattr(mujoco_dice, "mujoco_gpu", fake_mgpu)

    # Clear coin cache to verify coins aren't generated when rolling d20 only.
    monkeypatch.setattr(mujoco_dice, "_COIN_TEX_CACHE", {})
    rng = np.random.default_rng(1)
    mujoco_dice.build_scene([{"sides": 20}], rng)

    names = {t["name"] for t in registered_textures}
    assert "coin_heads_tex" not in names
    assert "coin_tails_tex" not in names
    assert "die_tex_d20" in names
    assert len(mujoco_dice._COIN_TEX_CACHE) == 0
    for tex in registered_textures:
        if tex["name"] != "studio_sky":
            assert "file" not in tex
            assert tex.get("data") is not None

    # Rolling a coin generates & registers coin textures.
    registered_textures.clear()
    mujoco_dice.build_scene([{"sides": 2}], rng)
    names2 = {t["name"] for t in registered_textures}
    assert "coin_heads_tex" in names2
    assert "coin_tails_tex" in names2


def test_simulate_and_render_detects_nan_divergence(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    class _DummyWriter:
        def __init__(self, _cmd) -> None:
            pass

        def write(self, _frame) -> None:
            pass

        def abort(self) -> None:
            pass

        def close(self) -> None:
            pass

    class _DummyRenderer:
        def __init__(self, *_a, **_kw) -> None:
            pass

        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            pass

        def submit_frame(self, *_a, **_kw):
            return None

        def flush(self):
            return None

    fake_model = types.SimpleNamespace(
        ngeom=0,
        joint=lambda _name: types.SimpleNamespace(dofadr=[0]),
        geom=lambda _name: types.SimpleNamespace(id=0),
    )

    class _FakeData:
        def __init__(self, _m) -> None:
            self.time = 0.0
            self.ncon = 0
            self.qpos = np.zeros(7, dtype=np.float64)
            self.qvel = np.zeros(6, dtype=np.float64)

    def _mj_step(_m, data) -> None:
        data.time += 0.002
        data.qvel[0] = float("nan")

    fake_mj = types.SimpleNamespace(
        MjData=_FakeData,
        mj_forward=lambda _m, _d: None,
        mj_step=_mj_step,
        mjtObj=types.SimpleNamespace(mjOBJ_GEOM=0),
        mj_id2name=lambda _m, _t, _i: "",
    )
    fake_mgpu = types.SimpleNamespace(
        IS_OSMESA=True,
        gpu_size=lambda ow, oh, gw, gh: (ow, oh),
        gpu_fps=lambda ofps, gfps: ofps,
        ffmpeg_h264_args=lambda crf=20, faststart=True: ["-c:v", "libx264"],
        AsyncVideoWriter=_DummyWriter,
        SceneRenderer=_DummyRenderer,
    )
    monkeypatch.setattr(mujoco_dice, "mujoco", fake_mj)
    monkeypatch.setattr(mujoco_dice, "mujoco_gpu", fake_mgpu)
    monkeypatch.setattr(
        mujoco_dice,
        "build_scene",
        lambda *_a, **_kw: (
            fake_model,
            [{"sides": 6, "body_name": "die_0", "joint_name": "die_jnt_0", "init_qvel": [0] * 6}],
        ),
    )

    with pytest.raises(ValueError, match="diverged"):
        mujoco_dice.simulate_and_render(
            {"dice": [{"sides": 6}], "output_mp4": str(tmp_path / "dice.mp4")}
        )


def test_main_redirects_fd1_to_fd2_and_emits_single_json_line(tmp_path: Path) -> None:
    fake_mj = tmp_path / "mujoco.py"
    fake_mj.write_text(
        "import os\nos.write(1, b'DICE_C_STDOUT\\n')\n__version__ = '0.0-noisy'\n",
        encoding="utf-8",
    )
    proc = subprocess.run(
        [sys.executable, str(SCRIPTS_DIR / "mujoco_dice.py")],
        input=json.dumps({"dice": []}),
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin:/opt/homebrew/bin", "PYTHONPATH": f"{tmp_path}:{SCRIPTS_DIR}"},
        timeout=10,
        check=False,
    )
    assert proc.returncode == 1
    lines = [ln for ln in proc.stdout.splitlines() if ln.strip()]
    assert len(lines) == 1
    assert json.loads(lines[0])["ok"] is False
    assert "DICE_C_STDOUT" in proc.stderr
