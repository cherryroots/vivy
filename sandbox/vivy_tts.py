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
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Any

import numpy as np
import soundfile as sf
from kokoro_onnx import Kokoro

MODEL_PATH = os.environ.get("KOKORO_MODEL_PATH", "/opt/kokoro/kokoro-v1.0.onnx")
VOICES_PATH = os.environ.get("KOKORO_VOICES_PATH", "/opt/kokoro/voices-v1.0.bin")
DEFAULT_VOICE = "af_heart"

_ENGINE: Kokoro | None = None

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
        _ENGINE = Kokoro(MODEL_PATH, VOICES_PATH)
    return _ENGINE


def voices() -> list[str]:
    """Returns a sorted list of all available voice IDs in the bundled voice pack."""
    return sorted(get_engine().get_voices())


def infer_lang(voice: str) -> str:
    """Infers the espeak-ng language code from a Kokoro voice prefix (e.g. `bf_emma` -> `en-gb`)."""
    prefix = voice.strip().lower()[:1]
    return _PREFIX_LANG.get(prefix, "en-us")


def _resolve_voice(
    engine: Kokoro,
    voice: str,
    blend: tuple[str, float] | None,
) -> Any:
    if blend is None:
        return voice
    other_voice, weight = blend
    w = max(0.0, min(1.0, float(weight)))
    primary = engine.get_voice_style(voice)
    secondary = engine.get_voice_style(other_voice)
    return primary * (1.0 - w) + secondary * w


def _write_audio(samples: np.ndarray, sample_rate: int, out_path: str | os.PathLike[str]) -> Path:
    dest = Path(out_path)
    dest.parent.mkdir(parents=True, exist_ok=True)
    ext = dest.suffix.lower()

    if ext in ("", ".wav", ".flac"):
        target = dest if ext else dest.with_suffix(".wav")
        sf.write(str(target), samples, sample_rate)
        return target

    # Encode compressed formats (.mp3, .ogg, .opus, .m4a) via ffmpeg from a temp WAV in /tmp.
    with tempfile.NamedTemporaryFile(suffix=".wav", dir="/tmp", delete=False) as tmp:
        tmp_wav = Path(tmp.name)
    try:
        sf.write(str(tmp_wav), samples, sample_rate)
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(tmp_wav)]
        if ext == ".mp3":
            cmd += ["-c:a", "libmp3lame", "-q:a", "2"]
        elif ext in (".ogg", ".opus"):
            cmd += ["-c:a", "libopus", "-b:a", "96k"]
        elif ext == ".m4a":
            cmd += ["-c:a", "aac", "-b:a", "128k"]
        cmd.append(str(dest))
        subprocess.run(cmd, check=True)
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
    """Synthesizes `text` to `out_path` (`.mp3`, `.wav`, `.ogg`, `.flac`, `.m4a`).

    Returns metadata: `{"path", "duration_secs", "sample_rate", "voice", "lang"}`.
    Optional `blend=("af_bella", 0.35)` blends a second voice into `voice`.
    """
    cleaned = text.strip()
    if not cleaned:
        raise ValueError("text cannot be empty")
    engine = get_engine()
    resolved_lang = lang or infer_lang(voice)
    voice_arg = _resolve_voice(engine, voice, blend)
    samples, sample_rate = engine.create(
        cleaned,
        voice=voice_arg,
        speed=float(speed),
        lang=resolved_lang,
    )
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
    and `"pause_after"` (seconds).
    """
    if not lines:
        raise ValueError("lines cannot be empty")
    engine = get_engine()
    chunks: list[np.ndarray] = []
    sample_rate: int | None = None

    for idx, line in enumerate(lines):
        text = str(line.get("text", "")).strip()
        if not text:
            continue
        voice = str(line.get("voice") or DEFAULT_VOICE)
        speed = float(line.get("speed", 1.0))
        lang = line.get("lang") or infer_lang(voice)
        samples, sr = engine.create(text, voice=voice, speed=speed, lang=lang)
        sample_rate = int(sr)
        chunks.append(samples)
        if idx + 1 < len(lines):
            gap = float(line.get("pause_after", pause_secs))
            if gap > 0:
                chunks.append(np.zeros(int(sample_rate * gap), dtype=samples.dtype))

    if not chunks or sample_rate is None:
        raise ValueError("no non-empty lines to synthesize")

    combined = np.concatenate(chunks)
    written = _write_audio(combined, sample_rate, out_path)
    return {
        "path": str(written),
        "duration_secs": round(len(combined) / float(sample_rate), 3),
        "sample_rate": sample_rate,
        "lines": len(lines),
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
