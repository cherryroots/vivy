from __future__ import annotations

import ctypes
import importlib
import sys
import types
from pathlib import Path
from typing import Any

import numpy as np
import pytest
from conftest import has_ffmpeg


def _install_tts_stubs() -> Any:
    if "soundfile" not in sys.modules:
        try:
            import soundfile  # noqa: F401
        except ImportError:
            sf_mod = types.ModuleType("soundfile")

            def _fake_write(path: str, samples: Any, sr: int) -> None:
                import wave

                pcm = (np.clip(np.asarray(samples, dtype=np.float32), -1.0, 1.0) * 32767.0).astype(np.int16)
                with wave.open(str(path), "wb") as wf:
                    wf.setnchannels(1)
                    wf.setsampwidth(2)
                    wf.setframerate(int(sr))
                    wf.writeframes(pcm.tobytes())

            sf_mod.write = _fake_write  # type: ignore[attr-defined]
            sys.modules["soundfile"] = sf_mod

    if "kokoro_onnx" not in sys.modules:
        ko = types.ModuleType("kokoro_onnx")

        class _DummyKokoro:
            def __init__(self, model_path: str, voices_path: str) -> None:
                self.model_path = model_path
                self.voices_path = voices_path

        ko.Kokoro = _DummyKokoro  # type: ignore[attr-defined]
        sys.modules["kokoro_onnx"] = ko

    if "phonemizer.backend.espeak.api" not in sys.modules:
        ph = types.ModuleType("phonemizer")
        ph_b = types.ModuleType("phonemizer.backend")
        ph_e = types.ModuleType("phonemizer.backend.espeak")
        ph_api = types.ModuleType("phonemizer.backend.espeak.api")

        class _EspeakAPI:
            def __init__(self, library: Any, data_path: Any) -> None:
                pass

            def _version(self) -> str:
                return "1.51"

            def _data_path_argument(self, data_path: Any, version: str, tempdir: str) -> str:
                return str(data_path)

        ph_api.EspeakAPI = _EspeakAPI  # type: ignore[attr-defined]
        sys.modules["phonemizer"] = ph
        sys.modules["phonemizer.backend"] = ph_b
        sys.modules["phonemizer.backend.espeak"] = ph_e
        sys.modules["phonemizer.backend.espeak.api"] = ph_api

    import vivy_tts

    return importlib.reload(vivy_tts)


class _FakeEngine:
    def __init__(self, empty_on_text: set[str] | None = None) -> None:
        self._voices = ["af_heart", "af_bella", "bf_emma"]
        self._empty_on = empty_on_text or set()
        self.calls: list[dict[str, Any]] = []

    def get_voices(self) -> list[str]:
        return list(self._voices)

    def get_voice_style(self, voice: str) -> np.ndarray:
        idx = float(self._voices.index(voice) + 1)
        return np.array([idx, idx * 2.0], dtype=np.float32)

    def create(
        self,
        text: str,
        *,
        voice: Any,
        speed: float,
        lang: str,
    ) -> tuple[np.ndarray, int]:
        self.calls.append({"text": text, "voice": voice, "speed": speed, "lang": lang})
        if text in self._empty_on:
            return np.zeros(0, dtype=np.float32), 24000
        sr = 24000
        t = np.linspace(0.0, 0.2, int(sr * 0.2), endpoint=False, dtype=np.float32)
        samples = 0.2 * np.sin(2.0 * np.pi * 440.0 * t).astype(np.float32)
        return samples, sr


def test_speak_validation_and_empty_samples(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    vivy_tts = _install_tts_stubs()
    engine = _FakeEngine(empty_on_text={"???"})
    monkeypatch.setattr(vivy_tts, "_ENGINE", engine)

    assert vivy_tts.voices() == ["af_bella", "af_heart", "bf_emma"]

    out_wav = tmp_path / "hello.wav"
    res = vivy_tts.speak("Hello!", out_wav, voice="af_heart", speed=1.25, blend=("af_bella", 0.4))
    assert res["path"] == str(out_wav)
    assert res["sample_rate"] == 24000
    assert res["duration_secs"] == pytest.approx(0.2, abs=0.01)
    assert out_wav.is_file()

    # Empty / unpronounceable / 0-sample guards
    with pytest.raises(ValueError, match="empty"):
        vivy_tts.speak("   ", out_wav)
    with pytest.raises(ValueError, match="no audio samples"):
        vivy_tts.speak("???", out_wav)

    # Speed bounds & finiteness
    for bad_speed in (0.1, 2.5, float("nan"), float("inf"), True):
        with pytest.raises(ValueError, match="speed"):
            vivy_tts.speak("Hi", out_wav, speed=bad_speed)  # type: ignore[arg-type]

    # Voice & blend validation
    with pytest.raises(ValueError, match="unknown voice"):
        vivy_tts.speak("Hi", out_wav, voice="nonexistent")
    with pytest.raises(ValueError, match="unknown voice"):
        vivy_tts.speak("Hi", out_wav, blend=("missing", 0.5))
    with pytest.raises(ValueError, match="blend weight"):
        vivy_tts.speak("Hi", out_wav, blend=("af_bella", float("nan")))

    # Disallowed output extension
    with pytest.raises(ValueError, match="unsupported audio output extension"):
        vivy_tts.speak("Hi", tmp_path / "bad.m4a")


def test_speak_dialogue_no_trailing_silence_skips_and_blend(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    vivy_tts = _install_tts_stubs()
    engine = _FakeEngine()
    monkeypatch.setattr(vivy_tts, "_ENGINE", engine)

    out_wav = tmp_path / "dialogue.wav"
    res = vivy_tts.speak_dialogue(
        [
            {"text": "Line one", "voice": "af_heart", "pause_after": 0.5},
            {"text": "   "},
            {"text": "Line two", "voice": "bf_emma", "blend": ("af_bella", 0.25), "pause_after": 2.0},
            {"text": ""},
        ],
        out_wav,
        pause_secs=0.3,
    )
    assert res["lines"] == 2
    assert res["skipped_lines"] == 2
    # Two 0.2s lines + one 0.5s gap between them = 0.9s (NO 2.0s trailing silence after Line two!)
    assert res["duration_secs"] == pytest.approx(0.9, abs=0.02)

    with pytest.raises(ValueError, match="pause_after"):
        vivy_tts.speak_dialogue([{"text": "Hi", "pause_after": 9.0}], out_wav)


@pytest.mark.skipif(not has_ffmpeg(), reason="ffmpeg not installed")
def test_write_audio_mp3_and_ogg_honors_tmpdir(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    vivy_tts = _install_tts_stubs()
    engine = _FakeEngine()
    monkeypatch.setattr(vivy_tts, "_ENGINE", engine)
    tmp_stage = tmp_path / "stage"
    tmp_stage.mkdir()
    monkeypatch.setenv("TMPDIR", str(tmp_stage))

    for ext in ("mp3", "ogg", "flac"):
        out = tmp_path / f"out.{ext}"
        res = vivy_tts.speak("Testing audio write", out)
        assert Path(res["path"]).is_file()
        assert Path(res["path"]).stat().st_size > 0
    # Temp WAVs cleaned up
    assert list(tmp_stage.iterdir()) == []


def test_patch_espeak_sets_ctypes_argtypes_and_cleans_on_fail(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    vivy_tts = _install_tts_stubs()
    vivy_tts._ESPEAK_PATCHED = False

    from phonemizer.backend.espeak import api as espeak_api

    def failing_orig(self: Any, library: Any, data_path: Any) -> None:
        raise OSError("noexec")

    monkeypatch.setattr(espeak_api.EspeakAPI, "__init__", failing_orig)

    class _FakeFunc:
        def __init__(self, rc: int) -> None:
            self.argtypes: Any = None
            self.restype: Any = None
            self._rc = rc

        def __call__(self, *args: Any) -> int:
            return self._rc

    class _FakeLib:
        def __init__(self, rc: int) -> None:
            self.espeak_Initialize = _FakeFunc(rc)

    fake_lib = _FakeLib(0)
    monkeypatch.setattr(ctypes.cdll, "LoadLibrary", lambda _p: fake_lib)
    monkeypatch.setenv("TMPDIR", str(tmp_path))

    vivy_tts._patch_espeak_for_noexec_tmp()
    with pytest.raises(RuntimeError, match="failed to initialize espeak"):
        espeak_api.EspeakAPI("libespeak-ng.so", "/usr/share/espeak-ng-data")

    assert fake_lib.espeak_Initialize.argtypes == [
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_int,
    ]
    assert fake_lib.espeak_Initialize.restype is ctypes.c_int
    # Tempdir cleaned up on failure
    assert list(tmp_path.iterdir()) == []
