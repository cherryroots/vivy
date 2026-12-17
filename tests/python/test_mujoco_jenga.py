"""Self-contained tests for `scripts/mujoco_jenga.py` (no MuJoCo or GPU required)."""

from __future__ import annotations

import json
import math
import subprocess
import sys
import types
from pathlib import Path

import numpy as np
import pytest
from PIL import ImageFont

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco_jenga


def test_dead_palette_constants_removed() -> None:
    for name in ("WOOD_PALETTE", "HIGHLIGHT_RGBA", "TARGET_PULL_RGBA"):
        assert not hasattr(mujoco_jenga, name)


def test_initial_blocks_and_normalize_blocks_validation() -> None:
    blocks = mujoco_jenga.initial_blocks()
    assert len(blocks) == mujoco_jenga.NUM_ROWS * mujoco_jenga.SLOTS_PER_ROW
    norm = mujoco_jenga.normalize_blocks(blocks)
    assert len(norm) == len(blocks)
    for orig, got in zip(blocks, norm, strict=True):
        assert got["id"] == orig["id"]
        assert got["row"] == orig["row"]
        assert got["slot"] == orig["slot"]
        assert np.allclose(got["pos"], orig["pos"], atol=1e-6)
        assert np.allclose(got["quat"], orig["quat"], atol=1e-6)

    # Invalid row / slot / bool / non-finite / duplicate IDs
    bad = [dict(blocks[0], row=0)]
    with pytest.raises(ValueError, match="row/slot"):
        mujoco_jenga.normalize_blocks(bad)

    bad_slot = [dict(blocks[0], slot=3)]
    with pytest.raises(ValueError, match="row/slot"):
        mujoco_jenga.normalize_blocks(bad_slot)

    bad_bool = [dict(blocks[0], row=True)]
    with pytest.raises(ValueError, match="integers"):
        mujoco_jenga.normalize_blocks(bad_bool)

    bad_nan = [dict(blocks[0], pos=[math.nan, 0.0, 0.1])]
    with pytest.raises(ValueError, match="Non-finite"):
        mujoco_jenga.normalize_blocks(bad_nan)

    dup = [dict(blocks[0]), dict(blocks[0])]
    with pytest.raises(ValueError, match="Duplicate"):
        mujoco_jenga.normalize_blocks(dup)


def test_detect_collapse_pure_quaternion_and_nan_poses() -> None:
    blocks = mujoco_jenga.initial_blocks()
    collapsed, fell = mujoco_jenga.detect_collapse(blocks)
    assert (collapsed, fell) == (False, 0)

    # Non-finite pos or quat must be treated as fallen without raising or needing mujoco
    nan_pos_blocks = [dict(b) for b in blocks]
    nan_pos_blocks[5]["pos"] = [float("nan"), 0.0, 0.1]
    c_nan, f_nan = mujoco_jenga.detect_collapse(nan_pos_blocks)
    assert c_nan is True and f_nan >= 1

    zero_q_blocks = [dict(b) for b in blocks]
    zero_q_blocks[3]["quat"] = [0.0, 0.0, 0.0, 0.0]
    c_zq, f_zq = mujoco_jenga.detect_collapse(zero_q_blocks)
    assert c_zq is True and f_zq >= 1

    # Tilted block (> 45 deg around X)
    tilted = [dict(b) for b in blocks]
    s45 = math.sqrt(0.5)
    tilted[10]["quat"] = [s45, s45, 0.0, 0.0]
    c_tilt, f_tilt = mujoco_jenga.detect_collapse(tilted)
    assert c_tilt is True and f_tilt >= 1

    # Emptied interior row triggers collapse
    missing_row2 = [dict(b) for b in blocks if b["row"] != 2]
    c_empty, f_empty = mujoco_jenga.detect_collapse(missing_row2)
    assert c_empty is True and f_empty > 0


def test_project_point_guards_degenerate_frustum_and_uses_img_size() -> None:
    deg_cam = types.SimpleNamespace(
        pos=[0.0, -1.5, 0.5],
        forward=[0.0, 1.0, 0.0],
        up=[0.0, 0.0, 1.0],
        frustum_near=0.1,
        frustum_top=0.0,
        frustum_bottom=0.0,
    )
    assert mujoco_jenga.project_point(deg_cam, np.array([0.0, 0.0, 0.5])) is None

    ok_cam = types.SimpleNamespace(
        pos=[0.0, -1.5, 0.5],
        forward=[0.0, 1.0, 0.0],
        up=[0.0, 0.0, 1.0],
        frustum_near=0.1,
        frustum_top=0.05,
        frustum_bottom=-0.05,
    )
    pt = mujoco_jenga.project_point(ok_cam, np.array([0.0, 0.0, 0.5]), img_size=(800, 600))
    assert pt == pytest.approx((400.0, 300.0), abs=1e-6)


def test_lcr_visual_slot_ordering_parity_with_rust() -> None:
    # Matches `src/features/games/jenga/ui.rs::visual_slots` across all 4 angles
    expected_odd = {
        45.0: (2, 1, 0),
        135.0: (0, 1, 2),
        225.0: (0, 1, 2),
        315.0: (2, 1, 0),
    }
    expected_even = {
        45.0: (0, 1, 2),
        135.0: (0, 1, 2),
        225.0: (2, 1, 0),
        315.0: (2, 1, 0),
    }
    for angle_deg in (45.0, 135.0, 225.0, 315.0):
        angle_idx = round((angle_deg - 45.0) / 90.0) % 4
        for row, table in ((5, expected_odd), (4, expected_even)):
            is_odd = (row % 2) == 1
            reversed_lr = (angle_idx in (0, 3)) if is_odd else (angle_idx in (2, 3))
            visual_order = (2, 1, 0) if reversed_lr else (0, 1, 2)
            assert visual_order == table[angle_deg]


def _install_jenga_stubs(
    monkeypatch: pytest.MonkeyPatch,
    *,
    block_moves_out: bool,
    diverge_nan: bool = False,
) -> dict:
    blocks = mujoco_jenga.initial_blocks()
    state = {"renderer_inits": 0, "faststart_flags": []}

    class _FakeBody:
        def __init__(self, bid: str, pos: np.ndarray, quat: np.ndarray) -> None:
            self.bid = bid
            self.xpos = pos.copy()
            self.xquat = quat.copy()

    class _FakeData:
        def __init__(self, model) -> None:
            self.time = 0.0
            self.ncon = 0
            self.qpos = np.zeros(len(blocks) * 7, dtype=np.float64)
            self.qvel = np.zeros(len(blocks) * 6, dtype=np.float64)
            self.xfrc_applied = np.zeros((len(blocks) + 1, 6), dtype=np.float64)
            self._bodies = {
                b["id"]: _FakeBody(b["id"], np.array(b["pos"], dtype=np.float64), np.array(b["quat"], dtype=np.float64))
                for b in blocks
            }

        def body(self, bid: str):
            return self._bodies[bid]

        def joint(self, jname: str):
            bid = jname.removesuffix("_jnt")
            idx = next(i for i, b in enumerate(blocks) if b["id"] == bid)
            return types.SimpleNamespace(
                dofadr=[idx * 6],
                qposadr=[idx * 7],
                qvel=self.qvel[idx * 6 : idx * 6 + 6],
            )

    class _FakeModel:
        def __init__(self) -> None:
            self.opt = types.SimpleNamespace(gravity=[0.0, 0.0, -9.81])
            self.body_mass = np.ones(len(blocks) + 1, dtype=np.float64) * 0.1
            self.geom_matid = np.zeros(len(blocks) + 1, dtype=np.int32)

        def body(self, bid: str):
            idx = next(i for i, b in enumerate(blocks) if b["id"] == bid)
            return types.SimpleNamespace(id=idx + 1)

        def geom(self, gname: str):
            bid = gname.removesuffix("_geom")
            idx = next(i for i, b in enumerate(blocks) if b["id"] == bid)
            return types.SimpleNamespace(id=idx + 1)

        def joint(self, jname: str):
            bid = jname.removesuffix("_jnt")
            idx = next(i for i, b in enumerate(blocks) if b["id"] == bid)
            return types.SimpleNamespace(dofadr=[idx * 6], qposadr=[idx * 7])

        def material(self, name: str):
            return types.SimpleNamespace(id=0 if "0" in name else 1)

    target_id = "r5_c"

    def _mj_step1(_model, _data) -> None:
        pass

    def _mj_step2(_model, data: _FakeData) -> None:
        data.time += mujoco_jenga.TIMESTEP
        if diverge_nan:
            data.qpos[0] = float("nan")
            return
        if block_moves_out and data.time >= 0.12:
            # Move target block along pull direction (+X/+Y in camera direction) past clear_distance
            data._bodies[target_id].xpos[0] += 0.05
            data._bodies[target_id].xpos[1] -= 0.05

    class _FakeSpec:
        def compile(self):
            return _FakeModel()

    class _FakeWriter:
        def __init__(self, _cmd) -> None:
            pass

        def write(self, _rgb) -> None:
            pass

        def abort(self) -> None:
            pass

        def close(self) -> None:
            pass

    class _FakeRenderer:
        def __init__(self, _m, height: int, width: int) -> None:
            state["renderer_inits"] += 1
            self.h = height
            self.w = width
            self.is_filament = False

        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            pass

        def submit_frame(self, _d, camera=None, meta=None):
            return (np.zeros((self.h, self.w, 3), dtype=np.uint8), meta)

        def flush(self):
            return None

        def render_frame(self, _d, camera=None):
            return np.zeros((self.h, self.w, 3), dtype=np.uint8)

    fake_mj = types.SimpleNamespace(
        MjData=_FakeData,
        mjtCamera=types.SimpleNamespace(mjCAMERA_FREE=0),
        MjvCamera=lambda: types.SimpleNamespace(type=0, lookat=np.zeros(3), distance=1.55, azimuth=45.0, elevation=-17.0),
        mjv_defaultCamera=lambda c: None,
        mjv_camera2GLCamera=lambda m, d, c: types.SimpleNamespace(
            pos=[1.0, -1.0, 0.8],
            forward=[-0.6, 0.6, -0.3],
            up=[0.0, 0.0, 1.0],
            frustum_near=0.1,
            frustum_top=0.05,
            frustum_bottom=-0.05,
        ),
        mj_forward=lambda m, d: None,
        mj_step1=_mj_step1,
        mj_step2=_mj_step2,
        mju_rotVecQuat=lambda out, vec, quat: out.__setitem__(slice(None), mujoco_jenga._rot_vec_quat(vec, quat)),
    )

    def _ffmpeg_h264_args(crf: int = 20, preset: str = "fast", *, faststart: bool = True):
        state["faststart_flags"].append(faststart)
        return ["-c:v", "libx264"]

    fake_mgpu = types.SimpleNamespace(
        IS_OSMESA=True,
        gpu_size=lambda ow, oh, gw, gh: (ow, oh),
        gpu_fps=lambda ofps, gfps: ofps,
        load_font=lambda size, bold=True: ImageFont.load_default(),
        ffmpeg_h264_args=_ffmpeg_h264_args,
        AsyncVideoWriter=_FakeWriter,
        SceneRenderer=_FakeRenderer,
        synthesize_contact_wav=lambda events, dur, wav, seed=42: Path(wav).write_bytes(b"RIFF"),
        mux_wav_into_mp4=lambda raw, wav, out: Path(out).write_bytes(b"MP4"),
    )

    monkeypatch.setattr(mujoco_jenga, "mujoco", fake_mj)
    monkeypatch.setattr(mujoco_jenga, "mujoco_gpu", fake_mgpu)
    monkeypatch.setattr(mujoco_jenga, "build_spec", lambda *a, **kw: _FakeSpec())
    return state


def test_run_pull_jammed_block_preserved_and_reuses_renderer(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    state = _install_jenga_stubs(monkeypatch, block_moves_out=False)
    blocks = mujoco_jenga.initial_blocks()
    out_mp4 = tmp_path / "jammed.mp4"
    preview_png = tmp_path / "after.png"

    res = mujoco_jenga.run_pull(
        {
            "mode": "pull",
            "blocks": blocks,
            "target": {"row": 5, "slot": 1},
            "angle_deg": 45.0,
            "selected_row": 5,
            "output_mp4": str(out_mp4),
            "preview_png": str(preview_png),
        }
    )
    assert res["ok"] is True
    assert res["collapsed"] is False
    assert res["jammed"] is True
    # Jammed load-bearing block MUST stay in blocks!
    assert any(b["id"] == "r5_c" for b in res["blocks"])
    assert len(res["blocks"]) == len(blocks)
    # Reused existing model/data/renderer for post-pull PNG (only 1 SceneRenderer created).
    assert state["renderer_inits"] == 1
    assert state["faststart_flags"] == [False]
    assert preview_png.exists()


def test_run_pull_clean_removal_and_target_validation(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    state = _install_jenga_stubs(monkeypatch, block_moves_out=True)
    blocks = mujoco_jenga.initial_blocks()
    res = mujoco_jenga.run_pull(
        {
            "mode": "pull",
            "blocks": blocks,
            "target": {"row": 5, "slot": 1},
            "angle_deg": 45.0,
            "selected_row": 5,
            "output_mp4": str(tmp_path / "clean.mp4"),
            "preview_png": str(tmp_path / "after.png"),
        }
    )
    assert res["ok"] is True
    assert res["collapsed"] is False
    assert res["jammed"] is False
    assert not any(b["id"] == "r5_c" for b in res["blocks"])
    assert len(res["blocks"]) == len(blocks) - 1
    assert state["renderer_inits"] == 1

    # Invalid targets rejected cleanly before accessing SLOT_CODES
    for bad_target in [{"row": 0, "slot": 1}, {"row": 13, "slot": 1}, {"row": 5, "slot": -1}, {"row": 5, "slot": 3}, {"row": True, "slot": 1}]:
        with pytest.raises(ValueError):
            mujoco_jenga.run_pull(
                {
                    "mode": "pull",
                    "blocks": blocks,
                    "target": bad_target,
                    "output_mp4": str(tmp_path / "x.mp4"),
                    "preview_png": str(tmp_path / "x.png"),
                }
            )


def test_run_pull_detects_nan_divergence(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    _install_jenga_stubs(monkeypatch, block_moves_out=False, diverge_nan=True)
    with pytest.raises(ValueError, match="diverged"):
        mujoco_jenga.run_pull(
            {
                "mode": "pull",
                "blocks": mujoco_jenga.initial_blocks(),
                "target": {"row": 5, "slot": 1},
                "output_mp4": str(tmp_path / "nan.mp4"),
                "preview_png": str(tmp_path / "nan.png"),
            }
        )


def test_main_redirects_fd1_to_fd2_and_emits_single_json_line(tmp_path: Path) -> None:
    fake_mj = tmp_path / "mujoco.py"
    fake_mj.write_text(
        "import os\nos.write(1, b'JENGA_C_STDOUT\\n')\n__version__ = '0.0-noisy'\n",
        encoding="utf-8",
    )
    proc = subprocess.run(
        [sys.executable, str(SCRIPTS_DIR / "mujoco_jenga.py")],
        input=json.dumps({"mode": "bogus"}),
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
    assert "JENGA_C_STDOUT" in proc.stderr
