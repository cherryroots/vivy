# Music (Lyria 4)

Vivy can compose and iteratively edit full-length 48 kHz stereo songs (~45 s to 5 min) using Google's **Lyria 4** (`lyria-4`) through the Gemini Interactions API (`v1beta`). Each generated track goes out attached to her Discord answer via `ToolReply::files` as an MP3 (default, 48 kHz 192 kbps) or WAV, along with any generated lyrics or timestamped song structure.

## Using it

There are no slash commands. In chat, ask Vivy to compose a song, write lyrics and set them to music, or iteratively refine a track she made:

- **New song:** `@Vivy write a 90-second synthwave track at 112 BPM with vocals about driving through neon rain`
- **Multi-turn editing (inpainting, outpainting, stems, lyrics, genre swaps):** reply to her track (or ask in the same channel) — e.g. `between 0:40 and 0:55 swap the synth lead for an electric guitar solo` or `extend the ending by 30 seconds with a stripped-back bridge and final chorus`. Vivy passes the returned `track_id` (or `"latest"` for the channel's most recent track) in `previous_track_id`.
- **Instrumental audio references:** attach a purely instrumental MP3 or WAV clip (3 s to 5 min) and ask her to compose a song inspired by its groove/palette or arrange a full band/vocals around it. Raw uploaded audio must be purely instrumental (uploads containing singing, speech, or humming are blocked by Lyria 4 with `prohibited_content`).

The `generate_music` tool is offered whenever `GEMINI_API_KEY` is set in `.env`, regardless of which chat provider is active, and only in normal chat answers (not chime-ins or unattended routines).

## Settings

Under `[features.music]` in `config.toml`:

- `model` — Lyria model ID (default `"lyria-4"`, paid tier only).
- `format` — default audio format: `"mp3"` (recommended for Discord upload limits) or `"wav"` (uncompressed 48 kHz 16-bit PCM).
- `monthly_songs` — global monthly cap across all servers (default `100`, `$10.00/mo`; `0` disables the limit).
- `per_user_monthly_songs` — per-user monthly cap (default `20`; `0` disables the limit).

## Files

- `src/ai/gemini/music.rs` — `Music` client (`POST /v1beta/interactions` with `Api-Revision: 2026-05-20` and a 300 s read timeout), inline base64 or Gemini Files API upload for large instrumental references, interleaved `model_output` step parsing, Lyria block-code mapping (`prohibited_content`, `recitation`, `safety`, `blocklist`, `content_blocked`), and Gemini spend tracking under job `"music"`.
- `src/features/music/mod.rs` — `Music` feature, `generate_music` tool definition, in-flight quota reservations, reference audio attachment loading, upload-limit check, and control-panel `stats`.
- `src/features/music/store.rs` — `music_tracks` SQLite table for monthly/per-user usage counts and channel-latest `interaction_id` lookup.

## Pricing and provenance

Lyria 4 bills a flat **$0.10 per successful request** (including each edit turn; blocked requests returning no audio are not billed or recorded). Every output embeds an imperceptible SynthID watermark and C2PA provenance metadata; Vivy delivers the bytes unmodified so provenance stays intact.
