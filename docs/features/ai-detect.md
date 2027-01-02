# AI Image Detection (`ai_detect`)

Right-click any message → **`Apps → Detect AI`** to inspect its images for AI provenance and generation signals privately, with an optional requester-only **`📢 Share to Channel`** button.

Works in both servers and DMs (and uses Discord's 5th and final global Message context-menu command slot alongside **Explain this**, **Translate this**, **Check Snail**, and **Media Studio**).

## How it works

When run on a message, Vivy extracts up to `max_images` unique images (attachments first, then embed images and `kind == "image"` thumbnails) using **raw URLs** (`attachment.url`, never `proxy_url`) so Discord preserves original C2PA, EXIF, XMP, and PNG metadata chunks. Non-image messages (videos, audio, documents) return a short note explaining only images are supported.

Each image is downloaded through Vivy's SSRF-safe downloader (`crate::util::media::download`, capped at `max_bytes`), then inspected across up to three layers concurrently:

1. **Local metadata & C2PA provenance (`metadata.rs`)** — runs offline in `tokio::task::spawn_blocking` with zero API cost. Safely parses PNG (`caBX`, `tEXt`, `iTXt`, `zTXt`), JPEG (`APP11` JUMBF/C2PA, `APP1` XMP/EXIF), and WebP (`C2PA`/`JUMB`, `XMP `, `EXIF`) chunks for C2PA manifests, IPTC `DigitalSourceType` tags (`trainedAlgorithmicMedia`, `compositeWithTrainedAlgorithmicMedia`, `digitalCapture`), and generator signatures (Stable Diffusion / A1111 / Forge, ComfyUI, NovelAI, InvokeAI, Midjourney, OpenAI / DALL-E / GPT Image, Google Imagen / Gemini, Adobe Firefly, Flux, Ideogram, Recraft).
2. **Pixel classifier (`providers.rs` — Sightengine `genai`)** — optional; active when `SIGHTENGINE_API_USER` and `SIGHTENGINE_API_SECRET` are set in `.env`. Uploads raw image bytes to `/1.0/check.json` and reports overall AI probability plus top generator estimates (e.g. `Midjourney 89%, Flux 6%`).
3. **Verify AI / SynthID (`providers.rs` — Vertex AI `ai-content-detection:detectContent`)** — optional and allowlist-gated; active when `VERTEX_VERIFY_AI_PROJECT` (or an explicit `VERTEX_VERIFY_AI_URL` override) and `VERTEX_VERIFY_AI_TOKEN` are set in `.env`. Calls `:detectContent` with base64 `inlineData` (JPEG/PNG/WebP `<= 20 MiB`) and parses `aiGeneratedLikelihood` + `c2pa`. When unconfigured, this layer is completely hidden from Discord messages so reports stay compact.

## Sharing & privacy

- Results are sent **ephemerally** (plain text, strictly capped at `1,900` characters so Discord's `2,000`-character limit is never exceeded, with link embeds suppressed).
- Clicking **`📢 Share to Channel`** (requester-only, single-use, backed by a bounded FIFO cache with atomic claim and rollback on error) replies publicly to the checked message with `no_pings()`, falling back to a plain channel post if the original message was deleted (`400`/`404`), and disables the button to **`✅ Shared in Channel`**.

## Settings

Settings live under `[features.ai_detect]` in `config.toml`:

- `enabled`: turn the feature on or off (plus `guilds`, `deny_guilds`, `channels`, `deny_channels` gates).
- `max_images`: maximum images inspected per message (default `4`).
- `max_bytes`: maximum bytes downloaded per image (default `20971520` / 20 MiB).

Optional secrets in `.env`:

- `SIGHTENGINE_API_USER`, `SIGHTENGINE_API_SECRET` (and optional `SIGHTENGINE_BASE`): enable Sightengine pixel classification.
- `VERTEX_VERIFY_AI_PROJECT` (or optional `VERTEX_VERIFY_AI_URL` override), `VERTEX_VERIFY_AI_TOKEN`: enable allowlist-gated Google Cloud Vertex AI Verify AI (`ai-content-detection:detectContent`, hidden from messages unless configured).

## Feature hooks it uses

- `name`: `"ai_detect"`
- `commands`: `Apps → Detect AI` (message context-menu command, guilds + DMs)
- `on_component`: handles `ai_detect:share:<token>` for the `📢 Share to Channel` button
