"""Self-contained tests for `scripts/mujoco_render.py` (no MuJoCo or GPU required)."""

from __future__ import annotations

import json
import math
import subprocess
import sys
import types
from pathlib import Path

import numpy as np
import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[2] / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mujoco_render


class _FakeJointEnum:
    mjJNT_FREE = 0
    mjJNT_BALL = 1
    mjJNT_SLIDE = 2
    mjJNT_HINGE = 3


class _FakeCameraEnum:
    mjCAMERA_FREE = 0
    mjCAMERA_TRACKING = 1
    mjCAMERA_FIXED = 2


class _FakeCam:
    def __init__(self) -> None:
        self.type = 0
        self.lookat = np.zeros(3, dtype=np.float64)
        self.distance = 2.0
        self.azimuth = 135.0
        self.elevation = -25.0
        self.trackbodyid = 0


def _make_stub_mujoco(*, diverge_nan: bool = False) -> types.SimpleNamespace:
    def _from_xml_string(_xml: str):
        class _Global:
            offwidth = 16384
            offheight = 16384

        class _Quality:
            offsamples = 64
            shadowsize = 16384

        class _Vis:
            global_ = _Global()
            quality = _Quality()

        class _Opt:
            timestep = 0.01

        class _Stat:
            center = np.zeros(3)
            extent = 1.0

        class _Model:
            def __init__(self) -> None:
                self.vis = _Vis()
                self.opt = _Opt()
                self.stat = _Stat()
                self.ncam = 0
                self.nu = 0
                self.nv = 7
                self.jnt_type = [0, 3]
                self.jnt_dofadr = [0, 6]

            def body(self, name: str):
                if name == "box":
                    return types.SimpleNamespace(jntadr=[0], jntnum=[1], id=1)
                raise KeyError(name)

            def joint(self, name: str):
                if name == "hinge_j":
                    return types.SimpleNamespace(id=[1], type=[3], dofadr=[6])
                if name == "free_j":
                    return types.SimpleNamespace(id=[0], type=[0], dofadr=[0])
                raise KeyError(name)

        return _Model()

    class _MjData:
        def __init__(self, model) -> None:
            self.time = 0.0
            self.qpos = np.zeros(model.nv + 1, dtype=np.float64)
            self.qvel = np.zeros(model.nv, dtype=np.float64)
            self.ctrl = np.zeros(0, dtype=np.float64)

    def _mj_step(model, data) -> None:
        data.time += model.opt.timestep
        if diverge_nan:
            data.qpos[0] = float("nan")

    return types.SimpleNamespace(
        __version__="0.0-stub",
        mjtJoint=_FakeJointEnum,
        mjtCamera=_FakeCameraEnum,
        MjvCamera=_FakeCam,
        mjv_defaultCamera=lambda c: None,
        MjModel=types.SimpleNamespace(from_xml_string=_from_xml_string),
        MjData=_MjData,
        mj_forward=lambda m, d: None,
        mj_step=_mj_step,
    )


def test_validate_mjcf_parity_with_rust() -> None:
    mujoco_render.validate_mjcf("<mujoco><worldbody><body name='b'/></worldbody></mujoco>")

    for bad in [
        "",
        "   ",
        "<worldbody/>",
        "<mujoco><!DOCTYPE foo></mujoco>",
        "<mujoco><!ENTITY x 'y'></mujoco>",
        "<mujoco><include file='x.xml'/></mujoco>",
        "<mujoco><extension><plugin plugin='foo'/></extension></mujoco>",
        "<mujoco><asset><texture filefront='a.png'/></asset></mujoco>",
        "<mujoco><asset><texture filegrid='a.png'/></asset></mujoco>",
        "<mujoco><compiler meshdir='/etc'/></mujoco>",
        "<mujoco><compiler texturedir='/etc'/></mujoco>",
        "<mujoco><compiler assetdir='/etc'/></mujoco>",
        "<mujoco><asset><mesh content_type='text/plain'/></asset></mujoco>",
        "<mujoco>" + ("a" * (65 * 1024)) + "</mujoco>",
    ]:
        with pytest.raises(ValueError):
            mujoco_render.validate_mjcf(bad)


def test_apply_initial_velocities_guards_nan_and_1dof(monkeypatch: pytest.MonkeyPatch) -> None:
    stub_mj = _make_stub_mujoco()
    monkeypatch.setattr(mujoco_render, "mujoco", stub_mj)
    model = stub_mj.MjModel.from_xml_string("<mujoco/>")
    data = stub_mj.MjData(model)

    mujoco_render.apply_initial_velocities(
        model,
        data,
        [
            {"body": "box", "linear": [1.0, 2.0, 3.0], "angular": [0.1, 0.2, 0.3]},
            {"joint": "hinge_j", "velocity": 4.5},
        ],
    )
    assert np.allclose(data.qvel[:6], [1.0, 2.0, 3.0, 0.1, 0.2, 0.3])
    assert data.qvel[6] == pytest.approx(4.5)

    with pytest.raises(ValueError, match="Non-finite"):
        mujoco_render.apply_initial_velocities(
            model, data, [{"body": "box", "linear": [math.nan, 0.0, 0.0]}]
        )

    with pytest.raises(ValueError, match="Non-finite"):
        mujoco_render.apply_initial_velocities(
            model, data, [{"body": "box", "angular": [0.0, math.inf, 0.0]}]
        )

    with pytest.raises(ValueError, match="1-DOF"):
        mujoco_render.apply_initial_velocities(
            model, data, [{"joint": "free_j", "velocity": 1.0}]
        )


def test_render_simulation_caps_visual_limits_and_detects_nan(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    captured: dict = {}

    class _DummyWriter:
        def __init__(self, _cmd) -> None:
            self.aborted = False

        def write(self, _rgb) -> None:
            pass

        def abort(self) -> None:
            self.aborted = True

        def close(self) -> None:
            pass

    class _DummyRenderer:
        def __init__(self, model, height: int, width: int) -> None:
            captured["offwidth"] = model.vis.global_.offwidth
            captured["offheight"] = model.vis.global_.offheight
            captured["offsamples"] = model.vis.quality.offsamples
            captured["shadowsize"] = model.vis.quality.shadowsize

        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            pass

        def submit_frame(self, data, camera=None, meta=None):
            return (np.zeros((64, 64, 3), dtype=np.uint8), meta)

        def flush(self):
            return None

    fake_mgpu = types.SimpleNamespace(
        IS_OSMESA=False,
        gpu_size=lambda ow, oh, gw, gh: (gw, gh),
        ffmpeg_h264_args=lambda crf=18: ["-c:v", "libx264"],
        AsyncVideoWriter=_DummyWriter,
        SceneRenderer=_DummyRenderer,
    )
    monkeypatch.setattr(mujoco_render, "mujoco_gpu", fake_mgpu)
    monkeypatch.setattr(mujoco_render, "mujoco", _make_stub_mujoco(diverge_nan=False))

    res = mujoco_render.render_simulation(
        {
            "mjcf": "<mujoco><worldbody/></mujoco>",
            "output_mp4": str(tmp_path / "out.mp4"),
            "duration": 0.5,
            "fps": 15,
            "width": 128,
            "height": 96,
        }
    )
    assert res["ok"] is True
    assert captured["offwidth"] == 128
    assert captured["offheight"] == 96
    assert captured["offsamples"] <= 4
    assert captured["shadowsize"] <= 2048

    # Diverging NaN in qpos must fail with ValueError
    monkeypatch.setattr(mujoco_render, "mujoco", _make_stub_mujoco(diverge_nan=True))
    with pytest.raises(ValueError, match="diverged"):
        mujoco_render.render_simulation(
            {
                "mjcf": "<mujoco><worldbody/></mujoco>",
                "output_mp4": str(tmp_path / "nan.mp4"),
                "duration": 0.5,
                "fps": 15,
                "width": 128,
                "height": 96,
            }
        )


def test_main_redirects_fd1_to_fd2_before_imports_and_forbids_nan(tmp_path: Path) -> None:
    # Create a fake mujoco module in tmp_path that writes noisy stdout on import!
    fake_mj = tmp_path / "mujoco.py"
    fake_mj.write_text(
        "import os, sys\n"
        "os.write(1, b'C_STDOUT_BANNER\\n')\n"
        "print('PYTHON_STDOUT_BANNER', flush=True)\n"
        "__version__ = '0.0-noisy'\n",
        encoding="utf-8",
    )
    cmd_env = {
        "PATH": "/usr/bin:/bin:/opt/homebrew/bin",
        "PYTHONPATH": f"{tmp_path}:{SCRIPTS_DIR}",
    }
    proc = subprocess.run(
        [sys.executable, str(SCRIPTS_DIR / "mujoco_render.py")],
        input=json.dumps({"mjcf": ""}),
        capture_output=True,
        text=True,
        env=cmd_env,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 1
    lines = [ln for ln in proc.stdout.splitlines() if ln.strip()]
    assert len(lines) == 1
    parsed = json.loads(lines[0])
    assert parsed["ok"] is False
    assert "mjcf" in parsed["error"].lower()
    assert "C_STDOUT_BANNER" in proc.stderr
    assert "PYTHON_STDOUT_BANNER" in proc.stderr
