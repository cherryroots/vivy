# Media Studio

Vivy can safely transform Discord video, audio, and image attachments — making GIFs, trimming or speeding up clips, editing audio, adding meme captions, building multi-image collages — and render crisp dark-Discord-themed charts directly in chat.

## Using it

- **Right-click `Apps → Media Studio`** — Instant ephemeral Components V2 menu on any message containing a video, GIF, audio/voice message, or image(s), without mentioning `@Vivy` or spending chat tokens on media edits:
  - **Video / GIF**: `🎞️ Make GIF`, `💬 GIF + Caption…` (modal), `✂️ Trim / Speed…` (modal), `🔇 Mute`, and `📝 Transcribe`.
  - **Audio / Voice note**: `📝 Transcribe`, `⏩ 1.5× Speed`, `⚡ 2× Speed`, and `🎚️ Edit Audio…` (modal).
  - **Images**: `💬 Meme Caption…` (modal), `🔄 Rotate 90°`, `🪞 Flip`, `🖤 Grayscale`, plus `🧩 Collage` when 2+ images are attached.
  - Edits run via `scripts/media_studio.py` (GPU worker with VPS fallback) at **\$0 AI cost** and post cleanly to the channel replying to the original message. `📝 Transcribe` uses the cheap `"transcribe"` AI job (`Part::Audio`, extracting a compact MP3 track for videos first) and replies ephemerally with a one-click **📢 Share to Channel** button.
- **`edit_media`** — Chat tool that transforms attachments from the current channel (the asker's message, the replied-to message, a specific `message_id` in the same channel, recent channel attachments, or explicit Discord CDN `source_urls`) and attaches the result to Vivy's reply along with a visual preview so she can verify her work. Supported operations (`op`):
  - `video_to_gif`: trims (`start`, `duration` 0.2–15s), scales (`width` 200–640 px), sets `fps` (8–24), adds optional `top_text` / `bottom_text` meme captions via Pillow overlay, renders two-pass `palettegen`/`paletteuse` GIFs, and automatically downscales width/FPS to stay under 9.5 MB for Discord.
  - `edit_video`: trims (`start`, `duration` ≤ 60s), adjusts `speed` (0.25–4.0× with synced `setpts` + chained `atempo`), optional `mute`, even `width` (128–1280 px), and optional Pillow caption overlays. Encodes H.264 via `mujoco_gpu.ffmpeg_h264_args` (using hardware `h264_amf` automatically on the Windows GPU worker) and auto-fits under 9.8 MB.
  - `edit_audio`: trims (`start`, `duration` ≤ 180s), adjusts `speed` (0.5–3.0× chained `atempo`), `volume_db` (−24 to +18 dB), `fade_in` / `fade_out`, and outputs `.mp3` or `.ogg`.
  - `edit_image`: single-image edits (`crop_box`, `rotate_deg` 0/90/180/270, `flip` `h`/`v`, `resize` 64–2048 px, `grayscale`, `top_text`/`bottom_text` meme captions) and 2–6 image collages (`layout`: `horizontal`, `vertical`, or `grid` with configurable `padding`), saved as `.png` or `.jpg`.
- **`render_chart`** — Chat tool that renders 2× supersampled, Lanczos-downsampled dark-Discord-themed charts (`bar`, `hbar`, `line`, or donut `pie`) using Pillow alone (zero `matplotlib` dependency), supporting `title`, `subtitle`, `labels` (1–30), `series` (1–5 named numeric series), and `y_label`.

## Requirements

- Python 3 with `pillow` installed (shares the same virtualenv as `physics` / `VIVY_MUJOCO_PYTHON` when configured).
- `ffmpeg` and `ffprobe` on `PATH` for video, GIF, and audio operations (`edit_image` and `render_chart` only need Pillow).
- Optional Tailscale GPU worker (`vivy-worker.exe` or `scripts/mujoco_remote_worker.py`): `media_studio.py` is embedded in `worker/src/scripts.rs` and preloaded in `scripts/mujoco_hot_worker.py`, so video encodes automatically offload to hardware H.264 (`h264_amf`) over Tailscale and fall back seamlessly to the local VPS if the PC is offline or paused.

## Settings

Settings live under `[features.media_studio]` in `config.toml`:

- `enabled`: turn the feature on or off (plus the standard `guilds`, `deny_guilds`, `channels`, `deny_channels` gates).
- `python`: optional path to the Python binary. If omitted, uses `VIVY_MUJOCO_PYTHON` from the environment or `"python3"`.
- `timeout_secs`: maximum wall-clock seconds a media job may run before being killed (default `90`).
- `max_input_bytes`: maximum size in bytes per downloaded Discord attachment (default `209715200` / 200 MB, up to 500 MB cumulative).

## Security & safety caps

- **Strict SSRF protection**: `source_urls` only accepts HTTPS links on `cdn.discordapp.com` or `media.discordapp.net` (rejecting HTTP, non-Discord hosts, credentials, non-443 ports, and private/LAN/Tailscale IPs), and downloads always pass through `util::media::download` (`PublicOnly` DNS resolver, redirect checks, streaming byte cap). `message_id` lookups are strictly scoped to the asker's channel.
- **Zero shell or filtergraph injection**: `scripts/media_studio.py` never uses `shell=True`, `eval`, `exec`, user-supplied ffmpeg filter strings, or ffmpeg `drawtext` interpolation. Captions are always rendered onto transparent RGBA overlays with Pillow and composited with fixed numeric filter templates.
- **Resource & upload caps**: input image pixels are capped at 40 MP against decompression bombs, output dimensions are capped at 2048 px (images) / 1280 px (video) / 640 px (GIF), and outputs are enforced below Discord's 10 MB upload cap.

## Files

| File | What it holds |
|---|---|
| `scripts/media_studio.py` | Safe headless Python engine implementing `video_to_gif`, `edit_video`, `edit_audio`, `edit_image`, and `render_chart` with the `run_request(req)` JSON contract. |
| `src/features/media_studio/mod.rs` | `MediaStudio` feature: `[features.media_studio]` settings, strict Discord CDN URL allowlist, same-channel attachment discovery, parameter validation, shared execution helper, and `edit_media` / `render_chart` tools. |
| `src/features/media_studio/apps.rs` | Right-click `Apps → Media Studio` context-menu command, tailored Components V2 quick-action buttons/modals, and audio/video transcription with `Share to Channel`. |
| `src/util/mujoco.rs` | Shared local + remote Tailscale worker runner extended to pack generic `input_files` arrays (preserving extensions) and unpack `output_file` / `preview_png`. |
| `worker/src/scripts.rs`, `worker/src/server.rs` | Embeds `media_studio.py` in `vivy-worker.exe`, resolves `input_files` `@input:` placeholders, and preserves output file extensions. |

## Feature hooks it uses

- `name`: `"media_studio"`
- `commands`: `Apps → Media Studio` (message context-menu command)
- `on_component`, `on_modal`: handles `media_studio:*` quick-action buttons, modals, and transcript sharing
- `tools`: `edit_media`, `render_chart`
- `tool_status`: operation-specific status lines (`🎞️ Making GIF…`, `🎬 Editing video…`, `🎵 Editing audio…`, `🖼️ Editing image…`, `📊 Rendering chart…`)
- `run_tool_with_pictures`: runs `scripts/media_studio.py` via `util::mujoco::run_script` and returns the generated file in `ToolReply::files` plus a PNG preview in `ToolReply::images`.
