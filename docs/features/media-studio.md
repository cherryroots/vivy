# Media Studio

Right-click any message → **`Apps → Media Studio`** to open a tailored, ephemeral Components V2 studio for quick media edits, audio visualizers, auto-subtitles, audio DSP presets, audio extraction, speech synthesis, transcription, and saving files into `/workspace` — all without mentioning `@Vivy` or spending chat tokens on media transforms.

(Custom scripted edits, charts, and multi-step pipelines in chat use `sandbox_run` directly inside the hardened gVisor sandbox; legacy `edit_media` and `render_chart` chat tools were retired when `sandbox_run` shipped.)

## Using it

- **Video**: `🎞️ Make GIF`, `💬 GIF + Caption…` (modal), `✂️ Trim / Speed…` (modal), `🔇 Mute` (uses a fast H.264 MP4 stream-copy `-c:v copy -an -movflags +faststart` when eligible under 60 s and `max_output_bytes`, falling back transparently to re-encoding), `🎵 Extract Audio` (MP3), `📝 Transcribe`, `💬 Auto-Subtitles` (downloads the source video **once** into shared bytes, extracts audio and runs the cheap `"transcribe"` AI job with a timestamped JSON cue prompt, and burns sanitized ASS subtitles offline in gVisor via `burn_subtitles` with `clean` / `box` / `bold_yellow` styles), and `💾 Save to /workspace`.
- **GIF**: Classified cleanly into a single row (`💬 Add Caption…`, `✂️ Trim / Speed…`, `💾 Save to /workspace`), avoiding duplicate video-only rows.
- **Audio / Voice note**: `📝 Transcribe`, `⏩ 1.5× Speed`, `⚡ 2× Speed`, `🎚️ Edit Audio…` (modal), `🌊 Visualizer` (`audio_visualizer` pure-ffmpeg/Pillow MP4 with `waveform` / `spectrum` / `bars` / `scope` styles, `teal` / `blurple` / `sunset` / `mono` themes, optional title/subtitle overlay, and `Tweak / Re-edit`), **`🎛️ Audio DSP Presets…`** select menu (`normalize`, `voice_clean`, `bass_boost`, `reverb`, `nightcore`, `slowed_reverb`), and `💾 Save to /workspace`.
- **Images**: `💬 Meme Caption…` (modal), `🔄 Rotate 90°`, `🪞 Flip`, `🖤 Grayscale`, `🧩 Collage` (downloads 2–6 attachments concurrently via `buffer_unordered(4)`), and `💾 Save to /workspace`.
- **Plain text messages**: `🗣️ Read Aloud (Kokoro TTS)` (offline neural TTS inside a warm `--network=none` Kokoro container via `DaemonRequest::RunTts`, stripping Discord user/role/channel mentions, custom emojis, and `http(s)://` URLs cleanly before synthesis and mounting `workspace_id: None` for least privilege) with `📢 Share to Channel` and `💾 Save to /workspace`.
- **Post-edit actions**: Every result caches `CachedEdit.data` as `Arc<Vec<u8>>` (so clicking actions clones only the pointer) and shows `📢 Share to Channel` (which posts the attachment once and updates the ephemeral confirmation card without `preview_media_component` and with `.remove_all_files()`, avoiding a duplicate upload of the edited media), `🎛️ Tweak / Re-edit` (preserving the prior parameters when reopening the studio/modal), and `💾 Save Edit to /workspace` (when `[features.sandbox]` is enabled).
- **Transcription**: `📝 Transcribe` uses the cheap `"transcribe"` AI job (`Part::Audio`, extracting a compact MP3 track for videos first) and replies ephemerally with `📢 Share to Channel`.

## Execution & Security

- All media transforms (`scripts/media_studio.py`) and Kokoro TTS (`sandbox/vivy_tts.py`) run offline inside the hardened gVisor Linux sandbox (`vivy-sandboxd`, non-root, read-only rootfs, zero network access, precompiled `/opt/venv` `.pyc` bytecode and single system `/usr/bin/ffmpeg` via `IMAGEIO_FFMPEG_EXE`), with optional `media_studio.py` offload on the Tailscale GPU worker (`vivy-worker` `0.3.2` via streamed binary `VVW1` `POST /run-bin` or legacy `/run`).
- `vivy-sandboxd` streams attachment bytes directly via `InputSource::Bytes` (zero temporary host disk round-trip), caches per-workspace `used_bytes` across `WorkspaceAction` calls (invalidating on container `Run`), and keeps a `--network=none` Kokoro worker (`warm_kokoro = true`) plus an ephemeral Python pool (`warm_pool_size = 1`) warm until `warm_idle_secs` (`900` s / 15 min) configured in `[sandbox]`.
- `scripts/media_studio.py` validates inputs via `_probe_media` (filtering out embedded `attached_pic` album art, honoring rotation side-data and audio `sample_rate`, and failing fast when required audio/video streams are missing), encodes GIFs in a single-pass `split` + `palettegen` + `paletteuse` filter graph with analytic overlay sizing and preserved alpha transparency, composites alpha-bearing videos onto a dark matte, prepends `setpts=PTS-STARTPTS` and caps VFR frame rates, scales proportionally without upscaling (`setsar=1`), thumbnails collage inputs inside the load loop to prevent RAM spikes, skips redundant post-encode `_probe_media` when `skip_output_probe` is set (as in Discord Apps edits), strips `{`/`}`/`\` in ASS subtitle cues (`cwd=tmp` + `ass=subs.ass`), and bounds retry ladders with a monotonic wall-clock deadline (`timeout_secs`).
- Input attachments are strictly validated against Discord CDN HTTPS hosts (`cdn.discordapp.com`, `media.discordapp.net`) and capped at `max_input_bytes` (default 200 MB).
- Outputs are capped under Discord's server upload limit.

## Settings

Settings live under `[features.media_studio]` (and `[sandbox]` for daemon warm-container preferences) in `config.toml`:

- `enabled`: turn the feature on or off (plus `guilds`, `deny_guilds`, `channels`, `deny_channels` gates).
- `use_sandbox`: run `media_studio.py` inside the offline gVisor sandbox when `vivy-sandboxd` is running (default `true`).
- `timeout_secs`: maximum wall-clock seconds a media job may run before being killed (default `90`).
- `max_input_bytes`: maximum size in bytes per downloaded Discord attachment (default `209715200` / 200 MB).
- `[sandbox]` (`warm_kokoro = true`, `warm_pool_size = 1`, `warm_idle_secs = 900`): controls `vivy-sandboxd` warm `--network=none` Kokoro and ephemeral Python containers (can also be overridden via `VIVY_SANDBOX_WARM_KOKORO`, `VIVY_SANDBOX_WARM_POOL_SIZE`, and `VIVY_SANDBOX_WARM_IDLE_SECS`).

## Feature hooks it uses

- `name`: `"media_studio"`
- `commands`: `Apps → Media Studio` (message context-menu command)
- `on_component`, `on_modal`: handles `media_studio:*` quick-action buttons, modals, tweak/re-edit, transcript sharing, and workspace saves
