# Music (Lyria 4)

Vivy can compose and iteratively edit full-length 48 kHz stereo songs (~45 s to 5 min) using Google's **Lyria 4** (`lyria-4`) through the Gemini Interactions API (`v1beta`). Each generated track goes out attached to her Discord answer via `ToolReply::files` as an MP3 (default, 48 kHz 192 kbps) or WAV, along with its short `#id`, `track_id`, and labeled Song Plan / lyrics.

## Using it

There are no slash commands. In chat, ask Vivy to compose a song, write lyrics and set them to music, or iteratively refine a track she made:

- **New song:** `@Vivy write a 90-second synthwave track at 112 BPM in A minor with female alto vocals about driving through neon rain`
  - Prompting follows Google DeepMind's [Lyria prompt guide](https://deepmind.google/models/lyria/prompt-guide/) and the AI Studio [Lyria 4 prompt guide](https://aistudio.google.com/docs/lyria-prompt-guide): genre/era/hybrid, tempo (50–200 BPM), key, duration (~45 s–5 min), instruments + playing style + studio cues, section progression or timestamps, vocal register/delivery (or `"instrumental only, no vocals"` since Lyria defaults to vocals), and optional custom `lyrics` with `[Section]` tags and `(backing/echo)` parentheses.
- **Multi-turn editing & branching:** reply directly to any Vivy track (or ask in the same channel) to inpaint a named section or 10+ second `M:SS–M:SS` window, extend the ending, prepend an intro before `0:00`, insert a bridge/breakdown, isolate/add/remove/swap a single stem per turn, rewrite/translate lyrics, or flip genres.
  - `previous_track_id` accepts `"replied"` (matches the Vivy song being replied to by attachment filename), `"latest"` (prefers the replied-to Vivy song if any, otherwise the channel's most recent track), `#id` (e.g. `"#3"` for branching back to an earlier turn), or a raw `track_id` recorded in the current channel (unrecorded or cross-channel interaction IDs are rejected).
  - If `reference_audio` is accidentally pointed at one of Vivy's own generated tracks, Vivy automatically chains via `previous_interaction_id` instead of re-uploading audio (avoiding `prohibited_content` vocal blocks and preserving Song Plan state), matching cross-channel message links against the linked message's own channel.
- **Song Plan inspection (`list_music_tracks`):** zero-cost read-only lookup for recent tracks in the current channel (also available to background routines), showing `#id`, `track_id`, parent branch lineage, edit mode, and the complete saved Song Plan / timestamps / lyrics so Vivy can craft surgical edits.
- **`/workspace` integration & `/dashboard` tab:** `generate_music` rejects `attach: false` without `save_to_workspace` upfront, accepts `save_to_workspace` (saving the `.mp3`/`.wav` straight into the sandbox `/workspace` alongside Discord delivery, pre-validated against the sandbox gate, path rules, and an upfront `SandboxClient` health check *before* reserving quota or calling Lyria), and `reference_audio` accepts `"workspace:<path>"` references. Browse recent tracks and inspect Song Plans in **`/dashboard` → `🎵 Music`**.
- **Instrumental audio references:** attach a purely instrumental MP3 or WAV clip (3 s to 5 min) and choose `reference_mode: "style"` (new song inspired by groove/palette, ~30 s window) or `"arrange"` (timeline-locked band/vocals/instrument swap). Raw uploaded audio must be purely instrumental (uploads containing singing, speech, or humming are blocked by Lyria 4 with `prohibited_content`).

Both `generate_music` and `list_music_tracks` are offered (deferred) whenever `GEMINI_API_KEY` is set in `.env`, regardless of which chat provider is active, and only in normal chat answers (not chime-ins or unattended routines).

## Settings

Under `[features.music]` in `config.toml`:

- `model` — Lyria model ID (default `"lyria-4"`, paid tier only).
- `format` — default audio format: `"mp3"` (recommended for Discord upload limits) or `"wav"` (uncompressed 48 kHz 16-bit PCM).
- `monthly_songs` — global monthly cap across all servers (default `100`, `$10.00/mo`; `0` disables the limit).
- `per_user_monthly_songs` — per-user monthly cap (default `20`; `0` disables the limit).

## Files

- `src/ai/gemini/music.rs` — `Music` client (`POST /v1beta/interactions` with `Api-Revision: 2026-05-20` and a 300 s read timeout), inline base64 up to 10 MiB (55-day chain retention) or Gemini Files API upload above 10 MiB (48-hour chain window), interleaved `model_output` step parsing, Lyria block-code and expired-chain error mapping, and Gemini spend tracking under job `"music"` ($0.10 for `lyria-4`, $0.08 for `lyria-3.5`).
- `src/features/music/mod.rs` — `Music` feature, `generate_music` and `list_music_tracks` tools, prompt composer (`lyrics`, `edit_mode: "prepend"`, `reference_mode`), reply-to-track & `#id` resolution, anti-reupload auto-chaining, in-flight quota reservations, upload-limit check, and control-panel `stats`.
- `src/features/music/store.rs` — `music_tracks` SQLite table (migrations 1–4; migration 3 adds `music_tracks_guild_at`, `music_tracks_user_at`, and `music_tracks_channel_lower_fn`, and migration 4 adds `music_tracks_interaction` while dropping the redundant `music_tracks_channel_filename` index) for monthly/per-user usage counts (via `ctx.db.read`), Song Plan storage, case-insensitive attachment filename matching (`find_by_filename` via `LOWER(filename) IN (LOWER(?2), LOWER(?3))`), and channel-scoped lineage queries.

## Pricing and provenance

Lyria 4 bills a flat **$0.10 per successful request** (including each edit or branch turn; blocked requests returning no audio are not billed or recorded). Every output embeds an imperceptible SynthID watermark and C2PA provenance metadata; Vivy delivers the bytes unmodified so provenance stays intact.
