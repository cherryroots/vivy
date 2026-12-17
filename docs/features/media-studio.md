# Media Studio

Right-click any message → **`Apps → Media Studio`** to open a tailored, ephemeral Components V2 studio for quick media edits, audio visualizers, auto-subtitles, audio DSP presets, audio extraction, speech synthesis, transcription, and saving files into `/workspace` — all without mentioning `@Vivy` or spending chat tokens on media transforms.

(Custom scripted edits, charts, and multi-step pipelines in chat use `sandbox_run` directly inside the hardened gVisor sandbox; legacy `edit_media` and `render_chart` chat tools were retired when `sandbox_run` shipped.)

## Using it

- **Video**: `🎞️ Make GIF`, `💬 GIF + Caption…` (modal), `✂️ Trim / Speed…` (modal), `🔇 Mute`, `🎵 Extract Audio` (MP3), `📝 Transcribe`, `💬 Auto-Subtitles` (runs the cheap `"transcribe"` AI job with a timestamped JSON cue prompt and burns sanitized ASS subtitles offline in gVisor via `burn_subtitles` with `clean` / `box` / `bold_yellow` styles), and `💾 Save to /workspace`.
- **GIF**: Classified cleanly into a single row (`💬 Add Caption…`, `✂️ Trim / Speed…`, `💾 Save to /workspace`), avoiding duplicate video-only rows.
- **Audio / Voice note**: `📝 Transcribe`, `⏩ 1.5× Speed`, `⚡ 2× Speed`, `🎚️ Edit Audio…` (modal), `🌊 Visualizer` (`audio_visualizer` pure-ffmpeg/Pillow MP4 with `waveform` / `spectrum` / `bars` / `scope` styles, `teal` / `blurple` / `sunset` / `mono` themes, optional title/subtitle overlay, and `Tweak / Re-edit`), **`🎛️ Audio DSP Presets…`** select menu (`normalize`, `voice_clean`, `bass_boost`, `reverb`, `nightcore`, `slowed_reverb`), and `💾 Save to /workspace`.
- **Images**: `💬 Meme Caption…` (modal), `🔄 Rotate 90°`, `🪞 Flip`, `🖤 Grayscale`, `🧩 Collage` (when 2+ images are attached), and `💾 Save to /workspace`.
- **Plain text messages**: `🗣️ Read Aloud (Kokoro TTS)` (offline neural TTS inside the gVisor sandbox at \$0 API cost, stripping Discord user/role/channel mentions, custom emojis, and `http(s)://` URLs cleanly before synthesis and mounting `workspace_id: None` for least privilege) with `📢 Share to Channel` and `💾 Save to /workspace`.
- **Post-edit actions**: Every result caches `CachedEdit.data` as `Arc<Vec<u8>>` (so clicking actions clones only the pointer) and shows `📢 Share to Channel` (which posts the attachment once and updates the ephemeral confirmation card without `preview_media_component` and with `.remove_all_files()`, avoiding a duplicate upload of the edited media), `🎛️ Tweak / Re-edit` (preserving the prior parameters when reopening the studio/modal), and `💾 Save Edit to /workspace` (when `[features.sandbox]` is enabled).
- **Transcription**: `📝 Transcribe` uses the cheap `"transcribe"` AI job (`Part::Audio`, extracting a compact MP3 track for videos first) and replies ephemerally with `📢 Share to Channel`.

## Execution & Security

- All media transforms (`scripts/media_studio.py`) and Kokoro TTS (`sandbox/vivy_tts.py`) run offline inside the hardened gVisor Linux sandbox (`vivy-sandboxd`, non-root, read-only rootfs, zero network access), with optional `media_studio.py` offload on the Tailscale GPU worker (`scripts/mujoco_remote_worker.py` / `vivy-worker`).
- `scripts/media_studio.py` validates inputs via `_probe_media` (filtering out embedded `attached_pic` album art, honoring rotation side-data and audio `sample_rate`, and failing fast when required audio/video streams are missing), preserves alpha transparency on captioned GIFs while compositing alpha-bearing videos onto a dark matte, prepends `setpts=PTS-STARTPTS` and caps VFR frame rates, scales proportionally without upscaling (`setsar=1`), thumbnails collage inputs inside the load loop to prevent RAM spikes, strips `{`/`}`/`\` in ASS subtitle cues (`cwd=tmp` + `ass=subs.ass`), and bounds retry ladders with a monotonic wall-clock deadline (`timeout_secs`).
- Input attachments are strictly validated against Discord CDN HTTPS hosts (`cdn.discordapp.com`, `media.discordapp.net`) and capped at `max_input_bytes` (default 200 MB).
- Outputs are capped under Discord's server upload limit.

## Settings

Settings live under `[features.media_studio]` in `config.toml`:

- `enabled`: turn the feature on or off (plus `guilds`, `deny_guilds`, `channels`, `deny_channels` gates).
- `timeout_secs`: maximum wall-clock seconds a media job may run before being killed (default `90`).
- `max_input_bytes`: maximum size in bytes per downloaded Discord attachment (default `209715200` / 200 MB).

## Feature hooks it uses

- `name`: `"media_studio"`
- `commands`: `Apps → Media Studio` (message context-menu command)
- `on_component`, `on_modal`: handles `media_studio:*` quick-action buttons, modals, tweak/re-edit, transcript sharing, and workspace saves
