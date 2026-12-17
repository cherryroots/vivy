"""Local offline Kokoro-82M TTS helper preinstalled in Vivy's gVisor sandbox.

Runs 100% offline on CPU with zero API keys or network access, using the baked-in
`kokoro-v1.0.onnx` model and `voices-v1.0.bin` bundle under `/opt/kokoro/`.

Quick start:
    import vivy_tts
    vivy_tts.speak("Hello from the sandbox!", "/work/out/hello.mp3", voice="af_heart")
    vivy_tts.voices()  # list all built-in voices
"""

from __future__ import annotations

import argparse
import ctypes
import math
import os
import shutil
import subprocess
import tempfile
import weakref
from pathlib import Path
from typing import Any

import numpy as np
import soundfile as sf  # type: ignore[import-not-found]
from kokoro_onnx import Kokoro  # type: ignore[import-not-found]
from phonemizer.backend.espeak import api as _espeak_api  # type: ignore[import-not-found]

MODEL_PATH = os.environ.get("KOKORO_MODEL_PATH", "/opt/kokoro/kokoro-v1.0.onnx")
VOICES_PATH = os.environ.get("KOKORO_VOICES_PATH", "/opt/kokoro/voices-v1.0.bin")
DEFAULT_VOICE = "af_heart"
ALLOWED_AUDIO_EXTENSIONS = frozenset({".wav", ".mp3", ".ogg", ".flac"})

_ENGINE: Kokoro | None = None
_ESPEAK_PATCHED: bool = False


def _patch_espeak_for_noexec_tmp() -> None:
    """Falls back to loading libespeak-ng.so directly when /tmp is mounted noexec (gVisor)."""
    global _ESPEAK_PATCHED
    if _ESPEAK_PATCHED:
        return
    _ESPEAK_PATCHED = True
    orig_init = _espeak_api.EspeakAPI.__init__

    def _noexec_safe_init(self: Any, library: Any, data_path: Any) -> None:
        try:
            orig_init(self, library, data_path)
        except OSError:
            lib = ctypes.cdll.LoadLibrary(str(library))
            lib.espeak_Initialize.argtypes = [
                ctypes.c_int,
                ctypes.c_int,
                ctypes.c_char_p,
                ctypes.c_int,
            ]
            lib.espeak_Initialize.restype = ctypes.c_int
            self._library = lib
            self._library_path = Path(library)
            self._tempdir = tempfile.mkdtemp(dir=os.environ.get("TMPDIR") or tempfile.gettempdir())
            try:
                version = self._version()
                dp = (
                    self._data_path_argument(data_path, version, self._tempdir)
                    if data_path is not None
                    else None
                )
                dp_bytes = dp.encode("utf-8") if isinstance(dp, str) else dp
                if lib.espeak_Initialize(0x02, 0, dp_bytes, 0) <= 0:
                    raise RuntimeError("failed to initialize espeak shared library")
            except Exception:
                shutil.rmtree(self._tempdir, ignore_errors=True)
                raise
            # Clean up the tempdir on GC while keeping the shared library handle loaded.
            weakref.finalize(self, shutil.rmtree, self._tempdir, True)

    _espeak_api.EspeakAPI.__init__ = _noexec_safe_init  # type: ignore[method-assign]


_PREFIX_LANG = {
    "a": "en-us",  # American English (af_*, am_*)
    "b": "en-gb",  # British English (bf_*, bm_*)
    "e": "es",     # Spanish (ef_*, em_*)
    "f": "fr-fr",  # French (ff_*)
    "h": "hi",     # Hindi (hf_*, hm_*)
    "i": "it",     # Italian (if_*, im_*)
    "j": "ja",     # Japanese (jf_*, jm_*)
    "p": "pt-br",  # Brazilian Portuguese (pf_*, pm_*)
    "z": "cmn",    # Mandarin Chinese (zf_*, zm_*)
}


def get_engine() -> Kokoro:
    """Returns a cached Kokoro ONNX engine instance (loads model once per process)."""
    global _ENGINE
    if _ENGINE is None:
        _patch_espeak_for_noexec_tmp()
        _ENGINE = Kokoro(MODEL_PATH, VOICES_PATH)
    return _ENGINE


def voices() -> list[str]:
    """Returns a sorted list of all available voice IDs in the bundled voice pack."""
    return sorted(get_engine().get_voices())


def infer_lang(voice: str) -> str:
    """Infers the espeak-ng language code from a Kokoro voice prefix (e.g. `bf_emma` -> `en-gb`)."""
    prefix = voice.strip().lower()[:1]
    return _PREFIX_LANG.get(prefix, "en-us")


def _validate_finite_float(value: Any, name: str, lo: float, hi: float) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{name} must be a finite number between {lo} and {hi}")
    f = float(value)
    if not math.isfinite(f) or not (lo <= f <= hi):
        raise ValueError(f"{name} must be a finite number between {lo} and {hi}")
    return f


def _validate_voice_id(engine: Kokoro, voice: str) -> str:
    cleaned = str(voice).strip()
    available = set(engine.get_voices())
    if available and cleaned not in available:
        raise ValueError(f"unknown voice {cleaned!r}")
    return cleaned


def _resolve_voice(
    engine: Kokoro,
    voice: str,
    blend: tuple[str, float] | list[Any] | None,
) -> Any:
    primary_id = _validate_voice_id(engine, voice)
    if blend is None:
        return primary_id
    if not isinstance(blend, (tuple, list)) or len(blend) != 2:
        raise ValueError("blend must be a (voice, weight) pair")
    other_voice, raw_weight = blend
    secondary_id = _validate_voice_id(engine, str(other_voice))
    if isinstance(raw_weight, bool) or not isinstance(raw_weight, (int, float)):
        raise ValueError("blend weight must be a finite number")
    weight_f = float(raw_weight)
    if not math.isfinite(weight_f):
        raise ValueError("blend weight must be finite")
    w = max(0.0, min(1.0, weight_f))
    primary = engine.get_voice_style(primary_id)
    secondary = engine.get_voice_style(secondary_id)
    return primary * (1.0 - w) + secondary * w


def _write_audio(samples: np.ndarray, sample_rate: int, out_path: str | os.PathLike[str]) -> Path:
    if samples is None or len(samples) == 0 or int(sample_rate) <= 0:
        raise ValueError("TTS produced empty audio samples")
    dest = Path(out_path)
    ext = dest.suffix.lower()
    if ext == "":
        dest = dest.with_suffix(".wav")
        ext = ".wav"
    if ext not in ALLOWED_AUDIO_EXTENSIONS:
        allowed = ", ".join(sorted(ALLOWED_AUDIO_EXTENSIONS))
        raise ValueError(f"unsupported audio output extension {ext!r} (expected one of: {allowed})")

    dest.parent.mkdir(parents=True, exist_ok=True)
    if ext in (".wav", ".flac"):
        sf.write(str(dest), samples, sample_rate)
        return dest

    # Encode compressed formats (.mp3, .ogg) via ffmpeg from a temp WAV honoring TMPDIR.
    stage_dir = os.environ.get("TMPDIR") or tempfile.gettempdir()
    with tempfile.NamedTemporaryFile(suffix=".wav", dir=stage_dir, delete=False) as tmp:
        tmp_wav = Path(tmp.name)
    try:
        sf.write(str(tmp_wav), samples, sample_rate)
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(tmp_wav)]
        if ext == ".mp3":
            cmd += ["-c:a", "libmp3lame", "-q:a", "2"]
        elif ext == ".ogg":
            cmd += ["-c:a", "libopus", "-b:a", "96k"]
        cmd.append(str(dest))
        res = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=60,
            shell=False,
            check=False,
        )
        if res.returncode != 0:
            err = res.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"ffmpeg failed (exit {res.returncode}): {err or 'unknown error'}")
        return dest
    finally:
        tmp_wav.unlink(missing_ok=True)


def speak(
    text: str,
    out_path: str | os.PathLike[str],
    *,
    voice: str = DEFAULT_VOICE,
    speed: float = 1.0,
    lang: str | None = None,
    blend: tuple[str, float] | None = None,
) -> dict[str, Any]:
    """Synthesizes `text` to `out_path` (`.mp3`, `.wav`, `.ogg`, `.flac`).

    Returns metadata: `{"path", "duration_secs", "sample_rate", "voice", "lang"}`.
    Optional `blend=("af_bella", 0.35)` blends a second voice into `voice`.
    """
    cleaned = text.strip()
    if not cleaned:
        raise ValueError("text cannot be empty")
    valid_speed = _validate_finite_float(speed, "speed", 0.25, 2.0)

    engine = get_engine()
    resolved_lang = lang or infer_lang(voice)
    voice_arg = _resolve_voice(engine, voice, blend)
    samples, sample_rate = engine.create(
        cleaned,
        voice=voice_arg,
        speed=valid_speed,
        lang=resolved_lang,
    )
    if samples is None or len(samples) == 0 or int(sample_rate) <= 0:
        raise ValueError("TTS produced no audio samples (empty or unpronounceable text)")
    written = _write_audio(samples, sample_rate, out_path)
    duration = round(len(samples) / float(sample_rate), 3)
    return {
        "path": str(written),
        "duration_secs": duration,
        "sample_rate": int(sample_rate),
        "voice": voice,
        "lang": resolved_lang,
    }


def speak_dialogue(
    lines: list[dict[str, Any]],
    out_path: str | os.PathLike[str],
    *,
    pause_secs: float = 0.35,
) -> dict[str, Any]:
    """Synthesizes multiple speaker turns into one audio file with silence gaps.

    Each entry in `lines` is a dict with `"text"` and optional `"voice"`, `"speed"`, `"lang"`,
    `"blend"`, and `"pause_after"` (seconds).
    """
    if not lines:
        raise ValueError("lines cannot be empty")
    default_pause = _validate_finite_float(pause_secs, "pause_secs", 0.0, 5.0)
    engine = get_engine()

    rendered_turns: list[tuple[np.ndarray, int, float]] = []
    skipped_lines = 0

    for line in lines:
        if not isinstance(line, dict):
            raise ValueError("each dialogue entry must be a dict")
        text = str(line.get("text", "")).strip()
        if not text:
            skipped_lines += 1
            continue
        voice = str(line.get("voice") or DEFAULT_VOICE)
        speed = _validate_finite_float(line.get("speed", 1.0), "speed", 0.25, 2.0)
        gap = _validate_finite_float(line.get("pause_after", default_pause), "pause_after", 0.0, 5.0)
        lang = line.get("lang") or infer_lang(voice)
        voice_arg = _resolve_voice(engine, voice, line.get("blend"))
        samples, sr = engine.create(text, voice=voice_arg, speed=speed, lang=lang)
        if samples is None or len(samples) == 0 or int(sr) <= 0:
            skipped_lines += 1
            continue
        rendered_turns.append((samples, int(sr), gap))

    if not rendered_turns:
        raise ValueError("no non-empty lines to synthesize")

    chunks: list[np.ndarray] = []
    sample_rate = rendered_turns[-1][1]
    for idx, (samples, sr, gap) in enumerate(rendered_turns):
        chunks.append(samples)
        if idx + 1 < len(rendered_turns) and gap > 0.0:
            chunks.append(np.zeros(int(sr * gap), dtype=samples.dtype))

    combined = np.concatenate(chunks)
    written = _write_audio(combined, sample_rate, out_path)
    return {
        "path": str(written),
        "duration_secs": round(len(combined) / float(sample_rate), 3),
        "sample_rate": sample_rate,
        "lines": len(rendered_turns),
        "skipped_lines": skipped_lines,
    }


def _main() -> None:
    parser = argparse.ArgumentParser(description="Local offline Kokoro-82M TTS")
    parser.add_argument("text", nargs="?", help="Text to speak")
    parser.add_argument("out_path", nargs="?", help="Output audio path (.mp3, .wav, .ogg)")
    parser.add_argument("--voice", default=DEFAULT_VOICE, help=f"Voice ID (default: {DEFAULT_VOICE})")
    parser.add_argument("--speed", type=float, default=1.0, help="Speech speed (default: 1.0)")
    parser.add_argument("--lang", default=None, help="Override espeak-ng language code")
    parser.add_argument("--list-voices", action="store_true", help="List available voices and exit")
    args = parser.parse_args()

    if args.list_voices:
        for v in voices():
            print(v)
        return
    if not args.text or not args.out_path:
        parser.error("text and out_path are required unless --list-voices is passed")
    info = speak(args.text, args.out_path, voice=args.voice, speed=args.speed, lang=args.lang)
    print(f"Wrote {info['path']} ({info['duration_secs']}s, voice={info['voice']}, lang={info['lang']})")


if __name__ == "__main__":
    _main()
