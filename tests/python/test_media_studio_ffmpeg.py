from __future__ import annotations

from pathlib import Path

import media_studio
import pytest
from conftest import ffmpeg_has_filter, has_ffmpeg
from PIL import Image

pytestmark = pytest.mark.skipif(not has_ffmpeg(), reason="ffmpeg not installed")


def test_video_to_gif_standard_and_preview(synthetic_mp4: Path, tmp_path: Path) -> None:
    out_gif = tmp_path / "clip.gif"
    prev_png = tmp_path / "preview.png"
    res = media_studio.run_request({
        "op": "video_to_gif",
        "input_files": [str(synthetic_mp4)],
        "output_file": str(out_gif),
        "preview_png": str(prev_png),
        "start": 0.0,
        "duration": 1.2,
        "fps": 12,
        "width": 320,
        "top_text": "HELLO",
        "bottom_text": "WORLD",
    })
    assert res["ok"] is True
    assert out_gif.is_file()
    assert prev_png.is_file()
    assert res["width"] <= 320
    assert res["width"] % 2 == 0 and res["height"] % 2 == 0


def test_video_to_gif_preserves_alpha_on_captioned_gif(transparent_gif: Path, tmp_path: Path) -> None:
    out_gif = tmp_path / "captioned.gif"
    res = media_studio.run_request({
        "op": "video_to_gif",
        "input_files": [str(transparent_gif)],
        "output_file": str(out_gif),
        "duration": 1.0,
        "fps": 10,
        "width": 200,
        "top_text": "ALPHA",
    })
    assert res["ok"] is True
    with Image.open(out_gif) as im:
        im.seek(0)
        rgba = im.convert("RGBA")
        # Top-left corner (0, 0) was transparent in input and outside caption text; alpha must remain 0.
        alpha_val = rgba.getpixel((0, 0))[3]
        assert alpha_val == 0


def test_video_to_gif_supports_animated_webp(animated_webp: Path, tmp_path: Path) -> None:
    info = media_studio._probe_media(str(animated_webp))
    assert info["is_animated_webp"] is True
    assert info["has_video"] is True

    out_gif = tmp_path / "from_webp.gif"
    res = media_studio.run_request({
        "op": "video_to_gif",
        "input_files": [str(animated_webp)],
        "output_file": str(out_gif),
        "duration": 1.0,
        "fps": 10,
        "width": 200,
    })
    assert res["ok"] is True
    with Image.open(out_gif) as im:
        assert getattr(im, "n_frames", 1) >= 2


def test_edit_video_odd_dim_silent_and_vfr_cap(
    odd_silent_mp4: Path,
    vfr_webm: Path,
    transparent_gif: Path,
    tmp_path: Path,
) -> None:
    # Odd-dimension silent clip encodes cleanly with even dimensions.
    out_odd = tmp_path / "odd_out.mp4"
    res_odd = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(odd_silent_mp4)],
        "output_file": str(out_odd),
        "duration": 1.0,
        "top_text": "ODD",
    })
    assert res_odd["ok"] is True
    assert res_odd["width"] % 2 == 0 and res_odd["height"] % 2 == 0
    assert res_odd["width"] <= 322

    # 120 fps VFR WebM is capped to <= 60 fps.
    out_vfr = tmp_path / "vfr_out.mp4"
    res_vfr = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(vfr_webm)],
        "output_file": str(out_vfr),
        "duration": 0.6,
    })
    assert res_vfr["ok"] is True
    probe = media_studio._probe_media(str(out_vfr))
    assert probe["has_video"] is True
    assert probe["source_fps"] is not None and probe["source_fps"] <= 60.5

    # Alpha GIF -> MP4 composites onto dark #0F172A matte cleanly.
    out_alpha = tmp_path / "matte.mp4"
    res_alpha = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(transparent_gif)],
        "output_file": str(out_alpha),
        "duration": 0.6,
    })
    assert res_alpha["ok"] is True
    assert out_alpha.is_file()


def test_edit_audio_dsp_presets(synthetic_mp3: Path, synthetic_ogg: Path, tmp_path: Path) -> None:
    for preset in (
        "normalize",
        "voice_clean",
        "bass_boost",
        "reverb",
        "nightcore",
        "slowed_reverb",
    ):
        out_mp3 = tmp_path / f"dsp_{preset}.mp3"
        res = media_studio.run_request({
            "op": "edit_audio",
            "input_files": [str(synthetic_mp3)],
            "output_file": str(out_mp3),
            "format": "mp3",
            "preset": preset,
        })
        assert res["ok"] is True
        assert res["preset"] == preset
        assert out_mp3.is_file() and res["bytes"] > 0
        if preset == "nightcore":
            assert res["duration"] < 2.2
        elif preset == "slowed_reverb":
            assert res["duration"] > 2.7

    # OGG output works as well.
    out_ogg = tmp_path / "out.ogg"
    res_ogg = media_studio.run_request({
        "op": "edit_audio",
        "input_files": [str(synthetic_ogg)],
        "output_file": str(out_ogg),
        "format": "ogg",
        "speed": 1.25,
    })
    assert res_ogg["ok"] is True
    assert out_ogg.is_file()


@pytest.mark.parametrize("style", ["waveform", "spectrum", "bars", "scope"])
def test_audio_visualizer_styles(synthetic_mp3: Path, tmp_path: Path, style: str) -> None:
    out_mp4 = tmp_path / f"vis_{style}.mp4"
    res = media_studio.run_request({
        "op": "audio_visualizer",
        "input_files": [str(synthetic_mp3)],
        "output_file": str(out_mp4),
        "style": style,
        "theme": "teal" if style != "bars" else "blurple",
        "title": "Test Track",
        "subtitle": "Synthetic 440 Hz",
        "duration": 0.8,
        "resolution": "854x480",
    })
    assert res["ok"] is True
    assert res["style"] == style
    assert (res["width"], res["height"]) == (854, 480)
    probe = media_studio._probe_media(str(out_mp4))
    assert probe["has_video"] is True
    assert probe["has_audio"] is True


@pytest.mark.skipif(not ffmpeg_has_filter("ass"), reason="ffmpeg built without libass")
def test_burn_subtitles_real_ffmpeg(synthetic_mp4: Path, tmp_path: Path) -> None:
    out_mp4 = tmp_path / "subbed_real.mp4"
    res = media_studio.run_request({
        "op": "burn_subtitles",
        "input_files": [str(synthetic_mp4)],
        "output_file": str(out_mp4),
        "style": "box",
        "cues": [
            {"start": 0.0, "end": 1.0, "text": "Hello {\\pos(0,0)}World"},
            {"start": 1.0, "end": 2.2, "text": "Second line"},
        ],
    })
    assert res["ok"] is True
    assert res["cues"] == 2
    probe = media_studio._probe_media(str(out_mp4))
    assert probe["has_video"] is True
    assert probe["has_audio"] is True


def test_edit_video_pure_mute_stream_copy_real_ffmpeg(synthetic_mp4: Path, tmp_path: Path) -> None:
    out_mp4 = tmp_path / "muted_copy.mp4"
    res = media_studio.run_request({
        "op": "edit_video",
        "input_files": [str(synthetic_mp4)],
        "output_file": str(out_mp4),
        "mute": True,
        "skip_output_probe": True,
    })
    assert res["ok"] is True
    assert out_mp4.is_file() and res["bytes"] > 0
    probe = media_studio._probe_media(str(out_mp4))
    assert probe["has_video"] is True
    assert probe["has_audio"] is False
    assert probe["video_codec"] == "h264"
