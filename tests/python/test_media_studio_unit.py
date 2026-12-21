from __future__ import annotations

import io
import json
import os
import subprocess
import time
from pathlib import Path
from typing import Any

import media_studio
import pytest
from PIL import Image


def test_run_request_and_atempo_validation() -> None:
    with pytest.raises(ValueError, match="JSON object"):
        media_studio.run_request(["not", "a", "dict"])  # type: ignore[arg-type]

    with pytest.raises(ValueError, match="unsupported op"):
        media_studio.run_request({"op": "unknown_op"})

    assert media_studio.build_atempo_chain(4.0) == ["atempo=2.0", "atempo=2.000000"]
    assert media_studio.build_atempo_chain(0.25) == ["atempo=0.5", "atempo=0.500000"]
    with pytest.raises(ValueError):
        media_studio.build_atempo_chain(float("nan"))
    with pytest.raises(ValueError):
        media_studio.build_atempo_chain(0.0)


def test_bounded_scale_filter_template() -> None:
    flt = media_studio._bounded_scale_filter(640, 480)
    assert "scale=w='min(iw,640)':h='min(ih,480)'" in flt
    assert "force_original_aspect_ratio=decrease" in flt
    assert "force_divisible_by=2" in flt
    assert "setsar=1" in flt


def test_hostile_playlist_and_ffconcat_rejected(
    hostile_m3u8: Path,
    hostile_ffconcat: Path,
    tmp_path: Path,
) -> None:
    for bad in (hostile_m3u8, hostile_ffconcat):
        info = media_studio._probe_media(str(bad))
        with pytest.raises(ValueError, match="playlist/concat"):
            media_studio._validate_input_media(str(bad), info)

        with pytest.raises(ValueError):
            media_studio.run_request({
                "op": "edit_video",
                "input_files": [str(bad)],
                "output_file": str(tmp_path / "out.mp4"),
            })


def test_probe_media_skips_attached_pic_swaps_rotation_and_falls_back(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    dummy = tmp_path / "audio.mp3"
    dummy.write_bytes(b"ID3")

    fake_json = json.dumps({
        "format": {"format_name": "mp3", "duration": "12.34"},
        "streams": [
            {
                "codec_type": "video",
                "width": 500,
                "height": 500,
                "disposition": {"attached_pic": 1},
            },
            {
                "codec_type": "audio",
                "sample_rate": "48000",
            },
        ],
    }).encode("utf-8")

    def fake_run(cmd: list[str], **kwargs: Any) -> subprocess.CompletedProcess[bytes]:
        return subprocess.CompletedProcess(cmd, 0, stdout=fake_json, stderr=b"")

    monkeypatch.setattr(subprocess, "run", fake_run)
    info = media_studio._probe_media(str(dummy))
    assert info["has_video"] is False
    assert info["has_audio"] is True
    assert info["sample_rate"] == 48000

    # Rotated video (90 deg) swaps width and height.
    rot_json = json.dumps({
        "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "5.0"},
        "streams": [
            {
                "codec_type": "video",
                "width": 1920,
                "height": 1080,
                "pix_fmt": "yuv420p",
                "disposition": {"attached_pic": 0},
                "side_data_list": [{"rotation": -90}],
            }
        ],
    }).encode("utf-8")
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, stdout=rot_json, stderr=b""),
    )
    r_info = media_studio._probe_media(str(dummy))
    assert r_info["has_video"] is True
    assert (r_info["width"], r_info["height"]) == (1080, 1920)

    # Non-zero ffprobe exit falls back to ffmpeg stderr parsing.
    calls: list[list[str]] = []

    def fallback_run(cmd: list[str], **kwargs: Any) -> subprocess.CompletedProcess[bytes]:
        calls.append(cmd)
        if cmd[0] == "ffprobe":
            return subprocess.CompletedProcess(cmd, 1, stdout=b"", stderr=b"ffprobe err")
        stderr = (
            b"Input #0, mp3, from 'a.mp3':\n"
            b"  Duration: 00:00:04.50, start: 0.000000, bitrate: 128 kb/s\n"
            b"  Stream #0:0: Audio: mp3, 44100 Hz, stereo, fltp, 128 kb/s\n"
            b"  Stream #0:1: Video: mjpeg, 300x300 (attached pic)\n"
        )
        return subprocess.CompletedProcess(cmd, 1, stdout=b"", stderr=stderr)

    monkeypatch.setattr(subprocess, "run", fallback_run)
    fb = media_studio._probe_media(str(dummy))
    assert len(calls) == 2
    assert fb["format_name"] == "mp3"
    assert fb["has_audio"] is True
    assert fb["has_video"] is False
    assert fb["sample_rate"] == 44100


def test_edit_image_crop_edge_collage_and_size_cap(rgba_png: Path, tmp_path: Path) -> None:
    out_png = tmp_path / "cropped.png"
    res = media_studio.run_request({
        "op": "edit_image",
        "input_files": [str(rgba_png)],
        "output_file": str(out_png),
        "crop_box": [0.95, 0.95, 1.0, 1.0],
        "rotate_deg": 90,
        "flip": "h",
        "grayscale": True,
        "top_text": "TOP",
        "bottom_text": "BOTTOM",
    })
    assert res["ok"] is True
    assert out_png.is_file()
    with Image.open(out_png) as im:
        assert im.width > 0 and im.height > 0

    # Collage across 3 inputs
    collage_out = tmp_path / "collage.jpg"
    res_col = media_studio.run_request({
        "op": "edit_image",
        "input_files": [str(rgba_png), str(rgba_png), str(rgba_png)],
        "output_file": str(collage_out),
        "layout": "grid",
        "format": "jpg",
    })
    assert res_col["ok"] is True
    assert res_col["inputs"] == 3
    assert collage_out.is_file()

    # Overwriting input file directly, via symlink, or via preview_png is rejected
    with pytest.raises(ValueError, match="overwrite"):
        media_studio.run_request({
            "op": "edit_image",
            "input_files": [str(rgba_png)],
            "output_file": str(rgba_png),
        })

    symlink_out = tmp_path / "alias_out.png"
    symlink_out.symlink_to(rgba_png)
    with pytest.raises(ValueError, match="overwrite"):
        media_studio.run_request({
            "op": "edit_image",
            "input_files": [str(rgba_png)],
            "output_file": str(symlink_out),
        })

    with pytest.raises(ValueError, match="preview_png"):
        media_studio.run_request({
            "op": "edit_image",
            "input_files": [str(rgba_png)],
            "output_file": str(tmp_path / "distinct.png"),
            "preview_png": str(rgba_png),
        })


def test_probe_animated_webp_populates_missing_format_name(animated_webp: Path) -> None:
    info: dict[str, Any] = {
        "has_video": False,
        "has_audio": False,
        "duration": None,
        "width": None,
        "height": None,
        "format_name": None,
    }
    media_studio._probe_animated_webp(str(animated_webp), info)
    assert info["is_animated_webp"] is True
    assert info["has_video"] is True
    assert info["format_name"] == "webp_anim"
    media_studio._validate_input_media(str(animated_webp), info)


def test_render_chart_all_types_and_line_x_labels(tmp_path: Path) -> None:
    labels = [f"Label-{i:02d}-Long" for i in range(12)]
    values = [float(i * 10 + 5) for i in range(12)]
    for ctype in ("bar", "hbar", "line", "pie"):
        out = tmp_path / f"chart_{ctype}.png"
        res = media_studio.run_request({
            "op": "render_chart",
            "chart_type": ctype,
            "title": f"Test {ctype}",
            "labels": labels,
            "series": [{"name": "S1", "values": values}],
            "output_file": str(out),
        })
        assert res["ok"] is True
        assert out.is_file()
        assert res["bytes"] > 0


def test_burn_subtitles_sanitizes_ass_and_uses_tmp_cwd(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    # Verify direct ASS sanitization strips `{`, `}`, and `\` BEFORE converting `\n` -> `\N`.
    sanitized = media_studio._sanitize_ass_text(r"{\pos(0,0)}Hello\NWorld" + "\nLine2")
    assert "{" not in sanitized
    assert "}" not in sanitized
    assert sanitized == r"pos(0,0)HelloNWorld\NLine2"

    fake_in = tmp_path / "vid.mp4"
    fake_in.write_bytes(b"fake")
    fake_out = tmp_path / "subbed.mp4"

    monkeypatch.setattr(
        media_studio,
        "_probe_media",
        lambda _p: {
            "has_video": True,
            "has_audio": True,
            "duration": 5.0,
            "width": 640,
            "height": 360,
            "format_name": "mp4",
            "sample_rate": 44100,
            "has_alpha": False,
        },
    )

    recorded: dict[str, Any] = {}

    def fake_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        recorded["args"] = args
        recorded["cwd"] = cwd
        recorded["ass_text"] = (Path(cwd) / "subs.ass").read_text(encoding="utf-8") if cwd else ""
        fake_out.write_bytes(b"mp4data")

    monkeypatch.setattr(media_studio, "_run_ffmpeg", fake_ffmpeg)

    res = media_studio.run_request({
        "op": "burn_subtitles",
        "input_files": [str(fake_in)],
        "output_file": str(fake_out),
        "style": "bold_yellow",
        "cues": [{"start": 0.0, "end": 2.0, "text": "{\\an8}Hi\\there\nFriend"}],
    })
    assert res["ok"] is True
    assert res["cues"] == 1
    assert recorded["cwd"] is not None
    assert "ass=subs.ass" in " ".join(recorded["args"])
    assert r"Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,an8Hithere\NFriend" in recorded["ass_text"]

    # Reject invalid cues (including ASS timestamp range > 99:59:59.99 / huge floats)
    for bad_cues in (
        [],
        [{"start": 2.0, "end": 1.0, "text": "backwards"}],
        [{"start": 0.0, "end": 1.0, "text": "{}\\"}],
        [{"start": float("nan"), "end": 1.0, "text": "nan"}],
        [{"start": 0.0, "end": 1e307, "text": "overflow"}],
        [{"start": 0.0, "end": 360000.0, "text": "over 100h"}],
    ):
        with pytest.raises(ValueError):
            media_studio.run_request({
                "op": "burn_subtitles",
                "input_files": [str(fake_in)],
                "output_file": str(fake_out),
                "cues": bad_cues,
            })

    with pytest.raises(ValueError, match="ASS range"):
        media_studio._format_ass_timestamp(1e307)


def test_audio_visualizer_and_dsp_validation(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    fake_vid = tmp_path / "silent.mp4"
    fake_vid.write_bytes(b"fake")
    fake_out = tmp_path / "out.mp4"

    monkeypatch.setattr(
        media_studio,
        "_probe_media",
        lambda _p: {
            "has_video": True,
            "has_audio": False,
            "duration": 3.0,
            "width": 320,
            "height": 240,
            "format_name": "mp4",
            "sample_rate": None,
        },
    )
    with pytest.raises(ValueError, match="no audio stream"):
        media_studio.run_request({
            "op": "audio_visualizer",
            "input_files": [str(fake_vid)],
            "output_file": str(fake_out),
        })

    monkeypatch.setattr(
        media_studio,
        "_probe_media",
        lambda _p: {
            "has_video": False,
            "has_audio": True,
            "duration": 3.0,
            "width": None,
            "height": None,
            "format_name": "mp3",
            "sample_rate": 48000,
        },
    )
    with pytest.raises(ValueError, match="style"):
        media_studio.run_request({
            "op": "audio_visualizer",
            "input_files": [str(fake_vid)],
            "output_file": str(fake_out),
            "style": "kaleidoscope",
        })
    with pytest.raises(ValueError, match="duration"):
        media_studio.run_request({
            "op": "audio_visualizer",
            "input_files": [str(fake_vid)],
            "output_file": str(fake_out),
            "duration": 0.1,
        })
    with pytest.raises(ValueError, match="preset"):
        media_studio.run_request({
            "op": "edit_audio",
            "input_files": [str(fake_vid)],
            "output_file": str(tmp_path / "out.mp3"),
            "preset": "invalid_dsp",
        })

    # OGG fallback only triggers on encoder-unavailable errors
    assert media_studio._is_encoder_unavailable(RuntimeError("Unknown encoder 'libopus'")) is True
    assert media_studio._is_encoder_unavailable(RuntimeError("Invalid data found when processing input")) is False


def test_deadline_unlinks_partial_output(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    fake_in = tmp_path / "in.mp4"
    fake_in.write_bytes(b"fake")
    fake_out = tmp_path / "partial.mp4"

    monkeypatch.setattr(
        media_studio,
        "_probe_media",
        lambda _p: {
            "has_video": True,
            "has_audio": False,
            "duration": 3.0,
            "width": 320,
            "height": 240,
            "format_name": "mp4",
            "has_alpha": False,
        },
    )

    def oversized_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        # Write partial/oversized output larger than 1MB cap so retry loop wants to continue,
        # while advancing monotonic clock past deadline.
        fake_out.write_bytes(b"x" * (2 * 1024 * 1024))

    monkeypatch.setattr(media_studio, "_run_ffmpeg", oversized_ffmpeg)
    t0 = time.monotonic()
    clock = iter([t0, t0 + 1.0, t0 + 200.0, t0 + 201.0])
    monkeypatch.setattr(time, "monotonic", lambda: next(clock, t0 + 201.0))

    with pytest.raises(RuntimeError, match="too large"):
        media_studio.run_request({
            "op": "edit_video",
            "input_files": [str(fake_in)],
            "output_file": str(fake_out),
            "max_output_bytes": 1024 * 1024,
            "timeout_secs": 5,
        })
    assert not fake_out.exists()


def test_main_stdin_stdout_contract(monkeypatch: pytest.MonkeyPatch) -> None:
    class _FakeStdin:
        def __init__(self, data: bytes) -> None:
            self.buffer = io.BytesIO(data)

    out_buf = io.StringIO()
    monkeypatch.setattr(media_studio.sys, "stdin", _FakeStdin(b"{}"))
    monkeypatch.setattr(media_studio.sys, "stdout", out_buf)
    rc = media_studio.main()
    assert rc == 1
    payload = json.loads(out_buf.getvalue())
    assert payload["ok"] is False
    assert "unsupported op" in payload["error"]


def test_cleanup_preserves_env_clean() -> None:
    assert os.environ.get("PYTHONUTF8") == "1"


def test_video_to_gif_uses_single_pass_split_and_analytical_caption_dims(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    fake_in = tmp_path / "in.mp4"
    fake_in.write_bytes(b"mp4")
    out_gif = tmp_path / "out.gif"

    monkeypatch.setattr(
        media_studio,
        "_probe_media",
        lambda _p: {
            "has_video": True,
            "has_audio": False,
            "duration": 4.0,
            "width": 640,
            "height": 360,
            "format_name": "mp4",
            "has_alpha": False,
            "is_animated_webp": False,
        },
    )

    calls: list[list[str]] = []

    def fake_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        calls.append(args)
        Image.new("RGBA", (480, 270), (10, 20, 30, 255)).save(out_gif, format="GIF")

    monkeypatch.setattr(media_studio, "_run_ffmpeg", fake_ffmpeg)

    res = media_studio.run_request({
        "op": "video_to_gif",
        "input_files": [str(fake_in)],
        "output_file": str(out_gif),
        "width": 480,
        "fps": 12,
        "duration": 2.0,
        "top_text": "TOP",
        "bottom_text": "BOT",
    })
    assert res["ok"] is True
    # Single pass only: no _extract_probe_frame call and no 2nd paletteuse pass.
    assert len(calls) == 1
    joined = " ".join(calls[0])
    assert "format=rgba" in joined
    assert "overlay=0:0" in joined
    assert "split[s0][s1]" in joined
    assert "palettegen=stats_mode=diff" in joined
    assert "paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle" in joined


def test_edit_video_pure_mute_stream_copy_and_fallback(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    fake_in = tmp_path / "h264.mp4"
    fake_in.write_bytes(b"0" * 1024)
    out_mp4 = tmp_path / "muted.mp4"

    in_probe = {
        "has_video": True,
        "has_audio": True,
        "duration": 10.0,
        "width": 1280,
        "height": 720,
        "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
        "video_codec": "h264",
        "has_alpha": False,
        "is_animated_webp": False,
    }
    monkeypatch.setattr(media_studio, "_probe_media", lambda _p: dict(in_probe))

    # Case 1: pure mute uses `-c:v copy -an -movflags +faststart` in a single pass.
    calls: list[list[str]] = []

    def copy_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        calls.append(args)
        out_mp4.write_bytes(b"copied-mp4")

    monkeypatch.setattr(media_studio, "_run_ffmpeg", copy_ffmpeg)
    res = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(fake_in)],
        "output_file": str(out_mp4),
        "mute": True,
        "skip_output_probe": True,
    })
    assert res["ok"] is True
    assert len(calls) == 1
    assert "-c:v" in calls[0] and calls[0][calls[0].index("-c:v") + 1] == "copy"
    assert "-an" in calls[0]
    assert "+faststart" in calls[0]

    # Case 2: if stream-copy fails, falls back transparently to libx264 re-encode.
    fallback_calls: list[list[str]] = []

    def fail_copy_then_encode(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        fallback_calls.append(args)
        if "-c:v" in args and args[args.index("-c:v") + 1] == "copy":
            out_mp4.write_bytes(b"partial")
            raise RuntimeError("copy failed")
        out_mp4.write_bytes(b"reencoded-mp4")

    monkeypatch.setattr(media_studio, "_run_ffmpeg", fail_copy_then_encode)
    res_fb = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(fake_in)],
        "output_file": str(out_mp4),
        "mute": True,
        "skip_output_probe": True,
    })
    assert res_fb["ok"] is True
    assert len(fallback_calls) == 2
    expected_h264 = media_studio._h264_args(crf=20, preset="fast")
    expected_codec = expected_h264[expected_h264.index("-c:v") + 1]
    assert expected_codec != "copy"
    assert fallback_calls[1][fallback_calls[1].index("-c:v") + 1] == expected_codec


def test_skip_output_probe_skips_trailing_ffprobe(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    fake_in = tmp_path / "in.mp4"
    fake_in.write_bytes(b"mp4")

    probe_calls: list[str] = []

    def fake_probe(path: str) -> dict[str, Any]:
        probe_calls.append(path)
        return {
            "has_video": True,
            "has_audio": True,
            "duration": 4.0,
            "width": 640,
            "height": 360,
            "format_name": "mp4",
            "video_codec": "h264",
            "sample_rate": 44100,
            "has_alpha": False,
            "is_animated_webp": False,
        }

    def fake_ffmpeg(args: list[str], timeout: int = 120, cwd: str | None = None) -> None:
        Path(args[-1]).write_bytes(b"ok")

    monkeypatch.setattr(media_studio, "_probe_media", fake_probe)
    monkeypatch.setattr(media_studio, "_run_ffmpeg", fake_ffmpeg)

    for op, extra in (
        ("edit_video", {"mute": True}),
        ("edit_audio", {"format": "mp3"}),
        ("audio_visualizer", {"duration": 2.0}),
        ("burn_subtitles", {"cues": [{"start": 0.0, "end": 1.0, "text": "Hi"}]}),
    ):
        probe_calls.clear()
        out_path = tmp_path / f"{op}_no_skip.out"
        media_studio.run_request({
            "op": op,
            "input_files": [str(fake_in)],
            "output_file": str(out_path),
            **extra,
        })
        assert len(probe_calls) == 2, f"{op} default should probe input + output"

        probe_calls.clear()
        out_skip = tmp_path / f"{op}_skip.out"
        media_studio.run_request({
            "op": op,
            "input_files": [str(fake_in)],
            "output_file": str(out_skip),
            "skip_output_probe": True,
            **extra,
        })
        assert len(probe_calls) == 1, f"{op} with skip_output_probe=True should probe input only"
