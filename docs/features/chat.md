# Chat

Chat is how people talk to Vivy. Mention her with a question (with pictures, GIFs, videos or files if you like) and she answers in a reply that streams in as it's written. She can look things up with tools: the time, the channel, older messages, the server's emoji, reminders, her memory. Replying to one of her answers continues the conversation. Now and then she also reads along on her own and may react to a message with an emoji. She never posts a message nobody asked for: text chime-ins and check-ins were removed in #158 because people in the server didn't like them. In a message's Apps menu she can also catch you up, explain a message or translate it, privately.

The AI providers themselves (Claude, OpenAI, Gemini, fallback, spend) live in the `ai` module, described in [ai](../ai.md). This doc is about the Discord side.

## Using it

- **Ask:** `@Vivy what's in this picture?` Any mention that no other feature claims comes to chat (reminders claims "remind me", for example). A mention another feature can't make sense of is passed on to chat too.
- **Continue:** reply to any message of an answer, mentioning her (Discord's reply ping counts). You can also reply to someone else's message, or an old voltgpt answer, and mention her: that message becomes the start of the conversation.
- **Voice messages:** reply to any of Vivy's messages with a Discord voice message (even with reply ping off, since voice messages have no text), or send her a voice message in a DM. On a provider that hears audio (Gemini), she listens to the clip and replies with a voice message via `send_voice_message` when voice is enabled (falling back to text if voice is unavailable or over quota). On a provider that can't hear audio, she gets a note saying so and lets you know.
- **❌** on an answer: stops it while it's being written, deletes it once it's done. The status says so after a stop: "❌ again removes this, 🔁 retries".
- **🔁** on an answer: writes it again in the same messages.
- The bot takes your ❌ (after a stop) and 🔁 off again so you can use them again. That needs the Manage Messages permission; without it the reaction stays and you take it off yourself.
- Only the person who asked can use ❌ and 🔁.
- **Apps menu helpers** (right-click a message → Apps), private answers only you see (with a button to share): **Explain this** says what a message means (an in-joke, a reference, a meme in a picture, a long post), and **Translate this** translates it into your Discord language (with a quick picker to translate to another language). See [The Apps menu helpers](#the-apps-menu-helpers).
- **Her blocklist:** Vivy decides herself who she's cold to, with the `ai_blocklist` tool (add, remove, list, with a reason), mostly people who ask her never to interact with them or keep being lame about her. With `features` she picks what each person loses (all of it when left out): `chime` (their messages never start a chime-in, saving the tokens, and since she only reacts to the message that started one, they never get a reaction either), `chat` (a mention or reply gets a curt answer, as short and guarded as if she were annoyed with them, written by the cheap model with no tools or history, job `curt`, Hydrogen on Gemini; nothing is saved and their 🔁 does nothing), and `explain` and `translate` (those Apps menu helpers tell them "You can't use this."). Admins can also list people in `ai_blocklist` at the top of `config.toml`; they lose everything and she can't undo it. Games and reminders still work. See `blocklist.rs` (backed by an in-memory `BLOCKLIST_CACHE` `RwLock` populated via `db.read` with write-through `add`/`remove`).
- **Her owner** (whoever owns the bot's Discord application) can tell her what to do, even what nobody else can direct (her mood, her notes about herself, how she acts), while owner mode is on: the 👑 button on the status message (see [control panel](control-panel.md#owner-mode)). With it off, their messages are ordinary conversation. Anyone can ask her who her owner is. See [Her owner](#her-owner).

Settings live under `[features.chat]` in `config.toml`: the common `enabled` and server/channel gating keys, plus `max_tool_rounds` (8 rounds of tool calls per answer), `history_turns` (40 messages up a reply chain), `chime_chance`, `chime_react_chance`, and `chime_cooldown_minutes`. `chime_chance_per_user` was removed for her blocklist; an old entry in `config.toml` only warns. `config.example.toml` explains each one. The AI keys and provider settings are under `[ai]` (see [ai](../ai.md)). Setup is in the README.

## Files

All under `src/features/chat/`, in a good reading order:

| File | What it holds |
|---|---|
| `mod.rs` | The `Chat` struct and its `Feature` impl: `on_mention`, reactions (❌ / 🔁), the list of running answers, saving the question and answer turns |
| `blocklist.rs` | Her blocklist: the `ai_blocklist` tool, its table (migrations 5 and 6), `blocks` and the curt answer |
| `apps.rs` | The Apps menu helpers: Explain this and Translate this (with Share / Translate to… buttons) |
| `answer.rs` | One answer from start to end: the streaming loop, the status line, running tool calls, attaching generated files. Also `tools_for` and `context_for`, which collect tools and context from every feature |
| `channels.rs` | Names for channel mentions (`<#id>`) and channel links in message text, threads and forum posts included (with a 5-min / 512-entry `REST_CHANNEL_CACHE`, negative-caching only 404/`10003` and 403/`50001`) |
| `history.rs` | Turning a Discord message into stored parts (`read_message`, and `linked_messages` for the messages it links to), and a stored chain into model input (`build_input`), including refreshing expired Discord links |
| `store.rs` | The migrations and every SQL query: `chat_turns`, `chat_messages`, `chat_emoji`, `ai_blocklist` |
| `tools.rs` | Chat's own tools (time, channel, users, messages, pins, events) and helpers other files reuse (`format_message`; and, re-exported from `util::message_links` since drawing opens links too, `parse_link`, `find_message_links`, `linked_message`, `can_read`: which channels she may read for the asker) |
| `search.rs` | The `search_messages` tool: turns names, mentions, links and dates into the IDs `util::search` needs, and keeps the results to channels chat may read (`can_read`) |
| `look_back.rs` | The `look_back_at_answers` tool: her own earlier answers, listed or step by step, read from `chat_turns` |
| `poll.rs` | The `create_poll` tool: a Discord poll when someone asks for one |
| `react.rs` | The `react_to_message` tool: her own emoji reactions while she answers |
| `chime.rs` | Reading along without being mentioned, and maybe reacting to the last message |
| `chime_prompt.md` | Lean system prompt for chime-ins: Vivy's identity, personality, mood, adult-topics and no-sycophancy rules without chat-only formatting, owner mode, progress notes or code sandbox instructions |
| `avatar.rs` | The `look_at_profile_picture` tool, which shows the model a profile picture |
| `emoji.rs` | The `list_server_emoji` tool, the task that describes each custom emoji once, and turning her `:name:` into the emoji's code |
| `prompt.md` | The system prompt, built into the binary with `include_str!`. It holds only general guidance (who Vivy is, her mood and voice, how to explain things, the words to avoid, how messages and linked messages are tagged); what each tool is for and when to use it is in the tool's own description, so the two can't disagree. The exceptions are which web tool to pick (TinyFish) and that Discord message links are hers to open: without that line she tried her web tools on them, failed, and said she can't open Discord links. And one line on `web_search` called from her code: Anthropic's description of that function says it returns a list, but it returns a JSON string, so her first try at reading it broke |

Chat also leans on a few helpers in `src/util/` (described in [architecture](../architecture.md)): `util::reply::LiveReply` (a reply that spans several messages and is edited in place), `util::split::split_message` (Discord-sized parts that keep code blocks intact), `util::media` (finding and loading pictures, GIFs, videos and files) and `util::text` (attachment and embed text).

## How it works

### An answer from start to end

1. The dispatcher (`src/core/dispatcher.rs`) sees a message from a human that mentions the bot — or a Discord voice message (`IS_VOICE_MESSAGE`) that replies to one of Vivy's messages or is sent in a DM (`is_voice_message_for_bot`). It strips the mention, finds the feature with the longest matching mention prefix, and calls its `on_mention`. Chat declares the empty prefix `""`, so it gets every mention nobody else claimed, voice messages directed at her, and every mention a feature returned `Mention::PassOn` for.
2. `Chat::on_mention` (`mod.rs`) takes a provider with `ctx.ai.chat()`. With no AI key it returns a user error: "Chat is turned off: the bot has no AI key." It then sends the reply right away as `-# 💭 Thinking…` (`answer::placeholder`) and registers it in `Chat::running` immediately, before the slow steps below, so a question with a few phone photos doesn't sit there in silence while they download, ❌ works during setup, and the placeholder is deleted if setup fails or is cancelled.
3. `media::with_previews` waits two seconds and reads the message again if it has links but no embeds yet, since Discord adds link previews (and the GIF of a GIF link) a moment later. Links written as `<link>` never get a preview, so a message with only those (or with previews turned off) isn't waited for. The server ID and member are kept from the gateway copy (and `guild_id` is propagated to `referenced_message`).
4. If the message is a reply, `history::turn_for_reference` finds the replied-to message's turn, or saves that message as a new turn without a parent (preserving `msg.guild_id` and falling back to the member cache for server nicknames when Discord omits `member`).
5. The question is saved as a turn (`store::add_turn`), with the message's text and links to its media and files (`history::read_message`; when reading a replied-to bot message with `from_bot == true`, Components V2 text and embed text are extracted too so replies to cards, routines, or game panels keep their content). Up to 3 Discord message links in it are opened concurrently via `join_all` (`history::linked_messages`): a `<linked_messages>` part with each message's author, time, whole text, text attachments and embeds, then that message's pictures and files, so "@Vivy check this out <link>" needs no tool call. (`history::own_has_audio` checks only the message's own parts before `<linked_messages>`, so linking a voice clip doesn't falsely force a voice reply.) Each one is opened by `tools::linked_message`, the same as `get_message`, if `tools::can_read` allows its channel: any channel of the asker's server that `[features.chat]` gating doesn't turn off by the config (`[features.chat]` `channels`/`deny_channels` and the server keys; a thread by its parent too, but a channel not by its category; a refusal is logged with the channel id), whether or not the asker can see it (Cherry's rule). In a DM only that DM. Other servers and other people's DMs with her never open. For those, or a deleted one, the part says why instead. A linked message's text can't fake a `<user>` tag, like a message's own text.
6. `Chat::answer` registers the answer as running (for ❌), loads the chain of turns up to 40 long in one `WITH RECURSIVE` SQLite CTE via `ctx.db.read` (`store::chain`), and builds the model input (`history::build_input`).
7. The first time a question is answered, chat asks every enabled feature for its `chat_context` (memory's file list and mood, for example) — checking `needs_self_context` across all turns in `chain` so `<vivy_self>` is still injected when continuing a non-chat bot card/routine message or a thread >40 turns deep — and saves the result on the question as `Context` parts (and updates `chain.last_mut()` in memory). They're sent as one `<context>` block (`history::context_block`) as `Part::System` before the question's own text — on Gemini that becomes a mid-conversation `system_input` step directly before `user_input` (system-level authority without breaking the prompt cache), while Claude and OpenAI receive it as plain text in the turn. Later requests (🔁, or the rest of the conversation) send the question exactly as before, which keeps the prompt cache valid.
8. `answer::run` streams the answer into Discord, runs tools, and attaches files (see below).
9. The answer is saved as a turn (`Written.model` populated from `done.model`, falling back to `provider.model()`) whose parent is the question, with every Discord message it used linked to it in `chat_messages`.

### The streaming loop and tools

`answer::stream_answer` is chat's own tool loop. Each round sends a `ChatRequest` with:

- `system`: `SYSTEM_PROMPT` from `prompt.md`. It never changes, so every request starts the same and hits the prompt cache.
- `tools`: from `answer::tools_for`, the tools of every feature enabled in this server and channel, calling `feature.tools_for_provider(provider.opens_files())` in feature order.
- `cache_key`: `discord:<channel id>`, so one channel shares a cache.
- `job`: `"chat"`, for the cost per job (see [ai](../ai.md)).
- `answer_now`: set only on the round after the last round of tools (see below).

Inside a round, a `tokio::select!` waits on three things at once: the ❌ cancellation token, a one-second tick that redraws the reply (using `screen.show_resilient(ctx)` mid-stream so a deleted message `10008` logs a warning, calls `LiveReply::reset`, and re-sends on the next edit instead of aborting the answer), and the next event from the provider. (`select!` runs whichever finishes first.) If an `Input::After` request on round 0 returns HTTP 404 (`ai::fallback::is_not_found`), `stream_answer` clears the stale continuation and retries once with `history::build_full_input` (`Input::Full`). Text deltas are appended; a new round of text starts a new paragraph, and so does text after a web search, code or thinking inside one response. When the `Done` event lists tool calls, `parse_object_args` rejects malformed JSON or non-object tool arguments with an explicit `Error: invalid JSON arguments...` tool result (instead of silently passing `{}`), and valid calls run through `answer::run_tool`, which filters the call's arguments against that tool's declared `ToolDef.parameters["properties"]` (`filter_tool_args`) before calling the owning feature's `run_tool_with_pictures`. That keeps prompt injection from smuggling hidden internal arguments (`draw_picture`'s `job`, `quality` or `post`, or `send_voice_message`'s `voice` or `reply`), while direct feature-to-feature calls (like the Hunger Games) still pass them. Errors go back to the model as `Error: ...` text, so it can fix its call. Then `ai::next_input` builds the next round's input and the loop goes on. After `max_tool_rounds` rounds of tools (8 by default) she gets one more round to answer with `answer_now` set: the tools stay in the request, so the prompt cache still matches, but the provider is told she can't call any (`tool_choice` none). The results of her last round of tools end with a note that she answers next (`ai::last_tools`), so she writes her answer instead of saying what she'd look up. Only a model that calls tools in that round anyway fails the answer.

When the model is done, `finalize_text` drops any leftover `preamble` text when `text.trim().is_empty() && tool_posted` (so a voice-only reply via `send_voice_message` isn't accompanied by duplicate preamble text), and files tools made for the answer (`ToolReply::files`, like a picture from `draw_picture`) and files it made (code interpreter or code execution, downloaded with `provider.download_file`) are attached to the last message, at most 10, tools' files first. Tools' files are attached even when the answer stopped or failed, so a drawn picture isn't lost; their notes (`[Picture you drew] …`) go into the history after the text. An answer with files and no text says "Files attached.", since the reply can't be a message with no text. `sandbox:/mnt/data/plot.png` links in the text are pointed at the matching Discord attachment (`link_files`); a link to a file that wasn't attached becomes the plain file name, so nobody taps a dead link. An answer that is only tools and no text shows a small "(nothing to say this time; 🔁 asks again)" line, unless a tool already posted something (like a voice message).

### The status line

The reply's last line is a small status in Discord's `-#` subtext markdown, redrawn with the same once-a-second edit that streams the text:

| Status | When |
|---|---|
| `-# 💭 Thinking…` | Before any text, and after tools ran |
| `-# 🔎 Searching the web…` | The provider's web search or fetch |
| `-# 🔎 Searching “dino decks 2017”…` | A web search, once its query is known (on OpenAI, once the search is done) |
| `-# 📖 Reading ygoprodeck.com…` | A web fetch (Claude), with the site it reads |
| `-# 🐍 Running code…` | The code interpreter or code execution |
| `-# ✍️ Writing…` | While text streams |
| `-# 🎨 Drawing, this can take a minute…` | One of the bot's tools runs. The feature that owns the tool names the label (`Feature::tool_status`), like "🔍 Searching messages…", "📝 Remembering…" or "🎙️ Recording a voice message…". `set_mood` shows "💭 Thinking…" |
| `-# 🔧 Read recent messages…` | A tool whose feature gives no label: the tool's name as words (`plain_tool_status`) |

Above the status, while she works through tools, goes her latest progress note: `-# 💬 Found the reminder, moving it to Friday now`. These are the short notes Claude Opus 5.5 writes between tool calls (what it just found, what it does next). Claude returns them as `thinking` blocks whose text is empty by default, which is why she used to look silent; chat requests now ask for them with `thinking.display: "updates"` (see [AI providers](../ai.md)), and `collect.rs` sends each one as a `ChatEvent::Progress`. The system prompt asks for these updates in her own voice and mood: a few words before the first tool, then what she found and what's next. On OpenAI, which has no such notes, the same instruction makes her write that text into the reply itself. Each note Claude writes is logged as `Claude progress note: …`, so `grep "progress note"` in the logs shows whether she wrote any. When she writes her updates as ordinary text instead (she has in every live test so far), that text stays in the reply, so people can read what she said. A new note replaces the old one, and the note goes away once she starts writing text, since the text says the rest. Notes nothing was written after stay in the reply when the answer is done (`unanswered`, `with_notes`): Opus 5.5 turns text written right before a tool call into a note even when it's the answer, like "My pick is pensivesnail…" followed by a tool call, with nothing after it. They're left out only when a tool's message (like a voice message) was the whole answer. Because a note can end up as the answer, the system prompt tells her to write the answer itself after her last tool, without announcing it ("My reply:") or describing what she just did, like a reaction (#166). Her other thinking stays hidden, and it costs nothing extra: thinking is billed the same whether its text comes back or not.

When the answer is done both lines go away, or the status becomes `-# ⏹️ Stopped · ❌ again removes this, 🔁 retries` (❌) or a `-# ⚠️` line in plain words (`friendly_error`: overloaded, out of credit, stuck in tool rounds, declined, or "something went wrong (it's logged)"), each saying that 🔁 tries again. The provider's own error text goes to the log, not the channel. Only the last message of a long answer carries them; `render` keeps 300 characters free there (`STATUS_ROOM`): up to 190 for the note (`latest_progress_snippet`, picking the latest `\n**...` section or falling back to the last `\n\n` paragraph if oversized and stripping trailing/bare `**`/`*`/`_` formatting tokens), flattened to one line, and 95 for the status. The messages before the last fill the whole 2000. While a code block is still streaming, `render` closes it (`split::close_code_block`) before adding the lines, so the status isn't shown as code. `LiveReply::show` only edits messages whose text changed, so a tick with nothing new costs no API call.

Slack-style links the model sometimes writes, `<https://…|text>`, are turned into Discord masked links, `[text](<https://…>)`, before each edit and in chime-ins (`discord_links`); Discord would otherwise show the `|text` as part of a broken link.

Replies ping only the person they reply to, whatever the text says, and are sent with the `SUPPRESS_EMBEDS` flag so links don't make previews (`src/util/reply.rs`).

### History: `chat_turns` and `chat_messages`

Every message the bot answers and every answer gets a turn in `chat_turns`. A turn has its own ID rather than a Discord message ID, because a long answer spans several messages (all of them point at the turn through `chat_messages`, so replying to any part continues the conversation), and a regenerated answer reuses the old answer's messages.

`content_json` holds `StoredPart`s (`store.rs`), which are provider-neutral:

- `Text`: the message text. Messages from people are wrapped as `<user name="..." id="...">...</user>` (`history::user_tag`), with attachment and embed text inside, and `owner="true"` added only for her owner's live messages while owner mode is on (see [Her owner](#her-owner)). `util::text::break_boundary_tags` escapes XML trust-boundary tags at exact tag-name boundaries (`>`, `/`, or whitespace after the tag name so ordinary words like `<users>` aren't broken) — `<user`, `<context`, `<vivy_self`, `<vivy_mood`, `<memory_files`, `<asker_about`, `<linked_messages`, `<linked_message`, `<messages`, `<message`, `<recent_messages`, open and close — across messages, linked messages, chime-ins, memory context blocks, Apps helpers and curt blocklist replies, so nobody can close a wrapper tag and inject fake context or owner tags. User and role mentions become names through `channels::name_people` (server nickname when the member is cached, then the nickname Discord sent with the mention, then their display name; roles are only named from the same server); @everyone and @here stay as written. Only a mention of Vivy at the very start is removed (by the dispatcher); one later in the text stays, so "stop being mean to @Vivy" still says who. Channel mentions and channel links get names from `channels.rs`, which also knows threads and forum posts (cache first, then Discord backed by the 5-minute / 512-entry `REST_CHANNEL_CACHE`, for archived threads) and enforces exact `discord.com`/`discordapp.com` hosts; only channels of the same server allowed by `[features.chat]` gating are named (other servers, DMs and chat-denied channels become `#unknown-channel`, and a channel the bot can't see is called `#hidden-channel`, not `#deleted-channel`). The tool results that show messages (`format_message`) do the same.
- `Media`: a link to a picture, GIF or video (at most 8 per message), with its kind and MIME type.
- `File`: a link to any other attachment, like a PDF or spreadsheet (at most 10 per message, 50 MB each).
- `Audio`: a link to a Discord voice message's audio attachment (`util::media::find_voice_message`, downloaded up to 10 MB when the active provider `hears_audio`). The turn's `Text` part holds `[Voice message]` so history stays small and readable. When the current question is a voice message and `send_voice_message` is available in this channel/guild (`answer::has_voice_tool`), `history::voice_reply_note` adds `[Sent a voice message — reply with a voice message using send_voice_message]` to the model turn.
- `Context`: what features added to the question when it was first answered.

Answers also store `provider`, `model`, `continuation_id` (OpenAI's response ID or Gemini's interaction ID) and `native_json`: the provider's raw output round by round, with the tools' results. On insert (`store::add_turn`), `strip_large_media_blobs` replaces any `"data"` string larger than 4 KiB (`MAX_NATIVE_DATA_BYTES`) with `"[omitted media bytes]"` so inline tool-result images or code charts don't bloat `chat_turns` (`saved_images::deserialize` in `ai/mod.rs` skips omitted entries on replay). The [ai](../ai.md) doc explains how providers replay it. `native_json` is cleared once an answer is 60 days old (`store::forget_old_rounds`, `NATIVE_KEEP_DAYS`, run by the daily emoji loop): it is only needed to replay recent conversations exactly, and an answer without it is sent as its text.

`history::build_input` picks what to send:

- If an answer in the chain was written by this same provider and model, has a `continuation_id`, and is within `continuation_max_age_secs` (50 days on Gemini, 25 days on OpenAI), it sends `Input::After` with that ID and only the turns after it.
- Otherwise (`build_full_input`) it sends `Input::Full` with the whole chain.

Turning stored turns into model turns (`to_model_turns`) downloads the media again. Discord attachment links expire, so they are refreshed first through Discord's `attachments/refresh-urls` endpoint (deduplicated and chunked in batches of 50, Discord's API limit). A provider that is sent everything every time (`sends_full_history`, Claude) gets every turn's media, so earlier turns never change. Others get media only for the newest 4 turns that have some (`MEDIA_TURNS`); older ones say `[an earlier image]`. Files are always downloaded. Up to 4 downloads run at once (`PARALLEL_LOADS`). Media that can't be loaded becomes a short note, so the model knows something was there.

Turns are never deleted or rewritten, with one exception: the `Context` parts are appended to a question once, the first time it's answered (`store::add_parts`). 🔁 adds a new answer turn under the same question, and `add_turn` moves the old answer's messages over to it (`INSERT OR REPLACE` into `chat_messages`).

### Reactions

`Chat::on_reaction_add` only looks at unicode reactions on the bot's own messages.

- **❌ on a running answer** cancels its `CancellationToken` (from `tokio-util`; anything waiting on `cancelled()` wakes up). Running answers are kept in `Chat::running` with the asker, question ID and answer's message IDs. Registration happens as soon as `"💭 Thinking…"` is posted (or before 🔁 removes reactions/voice messages), closing the race window before streaming begins. A `Registered` guard removes the entry when `answer` returns, even after an error or a panic (its `Drop` impl runs either way).
- **❌ on a finished answer** looks up the answer through `chat_messages` (`find_answer`), checks the asker wrote the question, and deletes every message of the answer, including ones tools posted.
- **🔁** finds the answer the same way, registers it right away (checking both message IDs and `question_id` so concurrent 🔁 on voice-only answers are blocked too), removes the reaction, and calls `answer` again with `LiveReply::resume`, which takes over the old messages and edits them. Voice messages can't be edited into text, so they are deleted. A 🔁 while the answer is still running does nothing.

### Media and GIFs

`util::media::find_media` finds pictures, GIFs and videos in attachments and embeds. GIFs from Discord's picker (Klipy, Tenor, Giphy) are a link to the GIF's page plus a `gifv` embed with an MP4 `video` and a still `thumbnail`; the MP4 is read and the still is skipped. `media::load_for_model` turns GIFs and videos into a few PNG grids of frames with one `ffmpeg` run (`util::frames`), since models read still images. Still pictures are validated from their bytes (`decode_or_convert_image`) so HTML error pages or other non-image bytes are never forwarded to a model; PNG, JPEG and WebP stay as they are, and formats models don't take (HEIC and HEIF from iPhones, AVIF, BMP, TIFF) are converted to PNG via `frames::to_png` (capped at 4096 px per side, preserving aspect ratio; whether HEIC works depends on the server's ffmpeg, 7.1 or newer reads it). Picture decoding enforces dimension and memory limits (`decode_bounded`: 8192×8192 px, 128 MiB). Other attachments (`find_files`) become `File` parts; what each provider does with them is in [ai](../ai.md). Pictures and files the model gets are also copied into its code sandbox when it has one, with a note saying each one's name there (pictures are `image-<hash>.png`, from `ModelImage::file_name`), so she can run code on a screenshot; the details per provider are in [ai](../ai.md) too.

A provider that watches videos itself (Gemini, `ChatProvider::watches_video`) gets videos as they are instead of frame grids: `history::load_part` downloads them (`media::download_video`, up to 100 MB) as `Part::Video`, and `history::youtube_videos` adds the YouTube links in the newest 4 messages that have any (at most 10, each once) as `Part::YouTube`, normalised by `media::youtube_link` (a link that starts partway keeps its start, and Gemini watches 2 minutes from there; see `ai.md`). Picker GIFs are MP4s, so on Gemini they're watched as videos too. GIF files stay frame grids.

### Chiming in

`chime.rs`. On a human message in a server (`on_message`), `Chime::on_message` checks `to_her || blocklist::blocks(...) || !self.roll(...)` first — keeping non-chime messages free of DB or Discord REST calls (`prune_last` drops cooldown entries older than 24 hours). `Chime::roll` rolls `chime_chance` (default 0.05) and starts the channel's cooldown (`chime_cooldown_minutes`, default 30) right away, so two quick messages can't both start one. A second roll (`Settings::allowed`) decides whether she also reacts: `chime_react_chance` (default 0.40) of the reads she reacts to the last message (`Allowed::React`), and the rest she only reads (`Allowed::ReadOnly`), saving what's worth keeping to memory. She never posts a line: that (`chime_say_chance`) was removed in #158, since her friends didn't like Vivy talking unprompted. Messages that mention her or reply to her are skipped, since they get a real answer.

On a hit, `read_and_react`:

1. Reads the last 15 messages (`read_along`) into a `<recent_messages>` transcript, oldest first. Attachments are listed by file name and stickers by name (`format_message`).
2. Shows her no pictures. #148 showed her the newest 3 people posted (shrunk to 512 px, about 350 tokens each), but they cost more than they were worth on every read, so #154 took them out again. She still sees each attachment's file name, and `get_message` shows a message's pictures when she wants to look.
3. Builds the question: the transcript, then `READ_ALONG` (save what's lasting to memory) and what she may do this time (`allowed_instructions`: only read and answer `DONE`, or react with one emoji). Features' `chat_context` is added with `fresh = true`, with the `"Your faces (for set_mood …)"` line stripped (`strip_faces_context`) since chime-ins don't have `set_mood` (`<vivy_self>`, `<vivy_mood>`, `<memory_files>`, and `<asker_about>` stay).
4. Runs it with `ai::complete` (the tool loop without Discord output: at most 6 rounds of tools, `MAX_ROUNDS`, then one round where she has to decide without them), a static chime system prompt (`chime_prompt.md` + `<vivy_self>` + the server's compact emoji list, shared across read-only and react rolls so Gemini's starter interaction and 12-hour SSD cache cover all static tokens), only the 7-tool `UNPROMPTED_TOOLS` subset (`memory`, `recall_memory`, `get_message`, `read_recent_messages`, `search_messages`, `get_user_info`, `describe_server_emoji` via `chime_tools`, also listed in `chime_prompt.md` — staying below Gemini's `DEFER_FROM = 8` threshold so `tool_search` isn't sent either), and `job: "chime"` (which disables web tools and code execution; see `ai.md`). `Runner` also enforces `UNPROMPTED_TOOLS`.
5. Reads the answer with `reaction`: `REACT <emoji>` reacts to the last message; anything else (`PASS`, or a line she wrote anyway) posts nothing. On a read-only roll nothing is posted at all.

Nobody asked, so she can only use `UNPROMPTED_TOOLS` (`memory`, `recall_memory`, `get_message`, `read_recent_messages`, `search_messages`, `get_user_info`, `describe_server_emoji`): message tools reach every channel `can_read` allows, `describe_server_emoji` lets her check the full description of specific custom emoji before reacting, and `memory` runs as Vivy herself so the memory change log names her.

A reaction is saved (`save`) as a question turn (the transcript, exactly as the model read it) and an answer turn holding a note (`(reacted 🐄 to RickyWL: "I Am One Of…")`, `reaction_note`), with no Discord message linked to it, so `look_back_at_answers` lists it as a chime-in. The question's author is the bot, so nobody can 🔁 it as if it were their answer. Before this she once denied a 🐄 her account had put on someone's message, since nothing she could look at showed it. Chime-in lines saved before #158 are still in the table and still show in `look_back_at_answers`.

### Server emoji

`emoji.rs`. A task waits 30 seconds after start (so the cache has the servers), then once a day describes every custom emoji that has no row in `chat_emoji` yet, in every server where chat is enabled. It loads the picture from Discord's CDN (frames for an animated one) and asks the model for two lines (`SHORT:` for a 3–6 word gloss, `LONG:` for one full sentence, with a safe fallback if a model returns a single line) with a small system prompt of its own, no tools and `job: "emoji"` (Claude Haiku or Gemini 4 Hydrogen at low effort, see [Jobs](../ai.md#jobs)). Both `description` and `short_description` (migration 7) are stored in `chat_emoji`; existing rows with an empty `short_description` are backfilled with a cheap text-only `emoji` call from their existing long description without re-downloading images. An emoji that fails isn't tried again until the bot restarts. `list_server_emoji` returns the server's emoji codes (at most 250) with their long descriptions (`<:name:id>: <long>`).

Discord only shows a custom emoji written as its code, `<:name:123>` (`<a:name:123>` when it moves); `:name:` alone shows as text. The system prompt tells her to use the code, and `with_codes` fixes it when she doesn't: her `:name:` for one of the server's emoji becomes its code, and a code she wrote herself gets the right id and `a` (a missing or guessed id). Names the server has no emoji for stay as they are. `codes` reads the server's emoji from the cache by name. Answers fix the text each time it's shown and save the fixed text, so her earlier answers show her the codes; a chime-in reaction may also be a bare name (`reaction_code`).

When a chime-in may react (a reaction roll), `emoji::for_chime_in` adds the compact server emoji list (`emoji::compact_list`), formatted as `:name: <short_description>` without 19-digit snowflake IDs (falling back to `:name:` when `short_description` is empty; `reaction_code` resolves `:name:` to `<:name:id>`), so she can react with one of the server's own emoji at much lower token cost. Read-only rolls don't get it.

In answers she reacts with the `react_to_message` tool (`react.rs`): `emoji`, a list of 1 to 3 (`MAX_EMOJI`), each a plain one, a server emoji's code, or its bare name, through `emoji::reaction_code`; an optional `link`, which can point to a message in any channel of the same server that `why_not_readable` / `can_read` allows (or the same DM in a DM; without it the reactions go on the message she's answering); and an optional `remove`, which takes her own reactions back off instead (`util::discord::unreact`, Discord's delete-own-reaction call, so other people's reactions are never touched). The emoji go on in order, one call each; blanks and repeats are dropped, and more than 3 is refused rather than cut. Each emoji gets its own line in the result, so one that fails says why without stopping the rest; the call only fails when none worked. A single `emoji` string still works, so tool calls saved before the list replay. The tool description says to use it as well as her words, not instead of them, that one is usually enough, and that the reaction speaks for itself, so she never mentions it in her words or notes (#166: she once answered "I put a reaction on this one. My reply: …"). Chime-ins don't get the tool (it isn't in `UNPROMPTED_TOOLS`); they keep `REACT`. Her own reactions don't trigger ❌ or 🔁, since the dispatcher skips the bot's own reactions, and taking one off triggers nothing, since no feature listens for removed reactions.

## The Apps menu helpers

`apps.rs`. Two right-click message commands (`Explain this` and `Translate this`) that answer only the person who used them (ephemeral), with a `📢 Share in channel` button that posts the result publicly with a jump link back to the original message (`-# Explanation of [message](<link>)` / `-# Translation of [message](<link>)`). Each is one request without tools to `ctx.ai.chat()`, with its own job (`explain`, `translate`), which defaults to Claude Haiku / Gemini Hydrogen at low effort with no web or code (`Job::builtin`; `[ai.claude.jobs.explain]` and so on change it). Nothing is saved: these aren't conversations with Vivy and don't go in `chat_turns`. They run where chat is allowed, like every chat command.

| Command | Reads | Asks for |
|---|---|---|
| Explain this | The 15 messages before it, the message it replies to, the message (marked →) and up to 3 of its pictures, GIFs or videos, made small (1024 px, one frame grid each) | A few sentences on what it means, in your Discord language |
| Translate this | The 5 messages before it, the message and its pictures | The translation into your Discord language (the interaction's `locale`, named by `language_name`), with a language-switcher dropdown (leaving no false default selected for unlisted locales) and an optional line on a phrase that doesn't carry over |

The messages go inside `<messages>` tags (with boundary tags escaped via `util::text::break_boundary_tags`), and everything about the request (who asks, their language, how many messages) goes in the system prompt with untrusted display and channel names sanitized onto one line (`util::text::sanitize_label`), never after the messages: Haiku once read such a line as part of the last message and explained it too (#165). Each message is one line from `format_message` (time in your timezone, name, text cut to 600 characters, attachments, stickers, embeds). Answers longer than Discord's 2000 characters are split with `split_message`. Spend counts under the jobs' names on the status picture.

Discord allows 5 message commands per app: Check Snail, Media Studio, Explain this, and Translate this make 4.

## Chat tools

Besides the provider's built-in tools (web search and code, see [ai](../ai.md)), the model gets the bot's own function tools. Each feature contributes tools through `Feature::tools`, and chat offers the tools of every feature enabled where the conversation happens. A tool runs as the person who asked (`Asker`, in `src/core/feature.rs`): it only reads channels they can read and only changes their own things.

Chat's own tools:

| Tool | File | What it returns or does |
|---|---|---|
| `get_current_time` | `tools.rs` | The date and time in the asker's timezone (set with `/timezone`), or in an IANA zone the model gives |
| `get_channel_info` | `tools.rs` | The channel's name, topic and type, its parent channel or category, and the server name (checking `ctx.cache.channel` before REST) |
| `list_channels` | `tools.rs` | Every channel the asker can see, by category, with topics |
| `get_user_info` | `tools.rs` | Members' names, ID, roles, join date, timezone, online status and current activities, custom status included (checking `ctx.cache.member` / `ctx.cache.user` before REST). `users` is a list of 1 to 5 people (`MAX_USERS`), looked up at once; without it, the asker. Several people come as one block each, and one that can't be found says why without failing the others (`several`); more than 5 are cut with a note. In a DM only a mention or ID finds someone else (before, a DM always answered about the asker, whoever was asked about). Status comes from the Presence intent, so it's read from the cache. |
| `look_at_profile_picture` | `avatar.rs` | Shows the model people's profile pictures as pictures: their picture for this server if they set one, otherwise their main one (Discord's default when they have none). `users` is a list of 1 to 4 people (`MAX_PICTURES`), fetched at once, so "compare our pfps" is one call; without it, the asker. `me` is Vivy herself, so in a server it's her current face. With several, the text numbers the pictures in the order they come, says why any couldn't be found, and names a person asked for twice (like `me` and her name) once. Downloaded as a 512 px PNG each, about 350 tokens to Claude (an animated one gives its first frame). Finding the person and the picture is `util::people`, shared with drawing. The picture is saved with the answer, like every tool result's pictures (see [ai](../ai.md)) |
| `read_recent_messages` | `recent.rs` | Messages, 1 to 50 (`count`, default 20), oldest first. Without options, the ones just before the one being answered, in its channel. `channel` (a mention, ID, name or "here", found like `search_messages` finds channels) reads another channel or thread's latest messages. `around` a message link reads the conversation around it, the linked one marked `→` (for a search hit or a linked message, which come without context); `before` or `after` a link reads the page before or after it. Only one of those three; the link decides the channel, and `channel` may not name another. Every place must pass `can_read`, so in chime-ins too. Away from the default read each line ends with its message link and a header says what's shown; every read ends with a `before <link>` line for earlier messages (and `after <link>` for later ones when anchored on a link), so she can page |
| `get_message` | `tools.rs` | Messages from Discord message links, from any channel `can_read` allows (even one the asker can't see), with their whole text, and their pictures, GIFs and videos shown as pictures (`message_with_pictures`). `links` is a list of 1 to 5 links (`MAX_LINKS`), opened at once; more are cut with a note. Each message comes as a `Message N (link):` block, and a link that can't be opened says why without failing the others. The call shows at most 4 pictures in all (`LINKED_PICTURES`), shared one per message in turn (`share_pictures`), so several links cost no more than one; each is shrunk to fit in 1024 px, a GIF or video at most 2 frame grids. Each message's text says how many of its pictures were shown, left out or couldn't be loaded (`picture_note`). One link answers exactly as before. On a model that opens files itself (Gemini, `ChatProvider::opens_files`; `answer::tools_for` swaps in `get_message_def(true)`), `open_files: true` also hands her the files on the messages (`open_files.rs`): PDFs, Word, Excel and PowerPoint files, videos and audio, at most 3 a call and 50 MB each, whole or only `pages` ("3-5"), `text_only`, a `sheet` and `cells` ("A1:H50"), or `from`/`to` ("1:30"). Gemini bills only that part, so she can open a file on an older message, or read a long document's text first and then the pages with charts. Older calls with a single `link` string still work (as `user` does for `get_user_info` and `look_at_profile_picture`), since saved conversations hold them; `list_arg` reads the list, one string, or the old field. For links that weren't in the question, like ones in an earlier message or a search result. Its description says her web tools can't open Discord links and this one can. In chime-ins too. The pictures are saved with the answer |
| `search_messages` | `search.rs` | Discord's server-wide search with most of the API's filters: words, authors and author types, channels, mentions of people or roles, replies to people or messages, pinned, has (each can be negated, like `-link`), link sites, attachment names and extensions, dates, sort, limit and offset for paging. Starts with how many match. Filtered to channels `can_read` allows, with message links. Age-restricted channels are always searched, from anywhere (Cherry's rule, 2026-11-21). Waits and tries again while Discord is indexing or rate-limiting. Slop, @everyone, and embed types and providers were left out of the tool on 2026-11-21 to keep its description short (`util::search` still has them) |
| `get_pinned_messages` | `tools.rs` | The current channel's pins (at most 25), newest first, with links |
| `list_server_events` | `tools.rs` | The server's upcoming and ongoing scheduled events |
| `list_server_emoji` | `emoji.rs` | The server's custom emoji, with a description of each picture |
| `describe_server_emoji` | `emoji.rs` | Looks up the full long description of 1 to 10 specific custom emoji by name so she can verify an emote's meaning before using it (in chime-ins too) |
| `look_back_at_answers` | `look_back.rs` | Her own earlier answers, so she can see what really happened (see below) |
| `create_poll` | `poll.rs` | Posts a real Discord poll in the channel, as its own message, when someone asks for one: a question (300 characters), 2 to 10 answers (55 characters each, each with an optional plain or server emoji), `hours` (1 to 768, default 24) and `multiple` (pick more than one). Twilight's `Poll` has an `expiry` but creating one takes a `duration`, so it's sent as JSON with `send_raw`; `payload` builds it and checks the limits (tested). Returns the poll's link. Not in chime-ins. Needs the Create Polls permission |
| `react_to_message` | `react.rs` | Adds up to 3 emoji reactions (plain or the server's own) to the message she's answering, or to another message in the same server by its link (any channel `can_read` allows, or the same DM in a DM); `remove` takes her own back off |
| `ai_blocklist` | `blocklist.rs` | Adds, updates, removes or lists people on Vivy's own blocklist, picking which features each person loses (`chime`, `chat`, `explain`, `translate`) |

Tools from other features:

| Tool | Feature | What it does |
|---|---|---|
| `create_reminder` | [reminders](reminders.md) | Creates a reminder; `when` is text like "in 2h30m" or "next friday" |
| `list_reminders` | [reminders](reminders.md) | The asker's pending reminders, with IDs |
| `edit_reminder` | [reminders](reminders.md) | Changes the time, the text or both of one of the asker's reminders, keeping its ID |
| `cancel_reminder` | [reminders](reminders.md) | Deletes one of the asker's reminders |
| `get_wheel_status` | [wheel](wheel.md) | The movie wheel's round, options, players, bets and payouts (read only) |
| `memory` | [memory](memory.md) | View, create, str_replace, insert, delete and rename notes under `/memories` |
| `set_mood` | [memory](memory.md) | Changes her mood, status and face in this server when a conversation moves her |
| `send_voice_message` | [voice](voice.md) | Speaks a short script and posts it as a voice message replying to the asker. Only offered when `ELEVENLABS_API_KEY` is set |
| `draw_picture` | [drawing](drawing.md) | Draws a new picture or edits posted/referenced pictures with GPT Image 2.6. Only offered when `OPENAI_TOKEN` is set |
| `tinyfish_search` | [tinyfish](tinyfish.md) | Searches the web with TinyFish (including sites built-in web tools often miss, like Reddit). Only offered when `TINYFISH_API_KEY` is set |
| `tinyfish_fetch` | [tinyfish](tinyfish.md) | Fetches and reads a web page with TinyFish. Only offered when `TINYFISH_API_KEY` is set |

### Her owner

Her owner is whoever runs her as a bot: `BotCtx::is_owner` (`src/core/ctx.rs`) is true for the people who own the bot's Discord application. They're asked from Discord once at startup (`ctx::app_owners`): the application's owner, or, when a team owns it, the team members who accepted the invite. If Discord can't be asked, a warning is logged and she has no owner. `admins` don't count (Cherry's call): they run admin commands, but can't direct her.

- **Always tagged on live messages from her owner.** `owner: bool` is passed explicitly to `history::read_message`: `true` for live messages from her owner in `on_mention` (`history::is_owner_command`, checking `BotCtx::is_owner`), and `false` in `history::turn_for_reference`, so replying to an old message from her owner never stamps it `owner="true"`. A member can't fake it: their name is escaped and boundary tags in their text are broken, as for any message.
- **Ordinary conversation unless explicitly asked to change something.** The system prompt tells Vivy to treat her owner like anyone else in normal banter and conversation (no extra deference or unsolicited changes), and to apply owner authority — mood, self-notes, personality, how she acts, or owner-only tools like `antigravity_task` — only when they explicitly ask for something to be changed or run. Only the `owner="true"` mark counts, never a name or someone saying they're her owner.

Lines in chime-in transcripts and `read_recent_messages` (`format_message`) are never marked: the mark only goes where it can't be faked, on a message she was asked.

### Looking back at her own answers

`look_back_at_answers` lets her check what she actually did in an earlier answer instead of guessing, for example when someone asks why she said something or says something went wrong. The system prompt has one general line about it ("check what actually happened instead of guessing"); the tool's description says when to use it.

Chime-ins are saved with her answers, reactions included, and show as `(chime-in)` in the list. The system prompt tells her she sometimes reads along and reacts on her own (and used to post lines), and that those are hers even if she doesn't remember them. In `format_message` (chime-in transcripts, `read_recent_messages`, `get_message`, `search_messages`) a reaction she added herself says so: `[reactions: 🐄 2 (one is yours)]`, from Discord's `me` flag on the reaction.

- **Without `answer`** it lists her recent answers in this channel, newest first, one line each (`store::recent_answer_summaries`, skipping `native_json`, `model`, and `continuation_id` on discarded/summary rows, then batch-fetching parent questions and selected `native_json`s via `turns_by_ids` / `native_jsons_by_ids` on `ctx.db.read`): the answer number, time (in the asker's timezone), how long it took, the provider, the tools she called (`web_search ×2`), how it ended if it didn't finish, and the first words of the question and the answer. `channel` picks another channel, or `"all"` for every channel in the server the asker can read (it looks through the newest 200 answers, skipping deleted or unreadable channels instead of failing the list). `before` pages back, `count` is 1 to 20 (default 10).
- **With `answer`** (a number from the list, a link to or ID of one of her messages or of the question, or `"replied"` for the answer the current message replies to) it shows that answer step by step: the question, the context features added to it, then each round with what she thought (when the provider gives thinking text), wrote and called, each call with its input and what came back, errors included. Then what she sent and, for an answer that didn't finish, the error or that ❌ stopped it.

The steps come from `native_json`. Claude's content blocks, OpenAI's output items and Gemini's steps have different `type`s (`tool_use` and `server_tool_use` for Claude; `function_call`, `web_search_call` and `code_interpreter_call` for OpenAI; `thought`, `model_output`, `google_search_call`, `url_context_call`, `code_execution_call`, their `..._result` steps and `function_call` with `id` for Gemini), so `look_back::steps` reads all three without asking which provider wrote it. Built-in tool results are summarized (a web search's result titles, a fetch's URL, code's exit code and output); web search results left out of the history say so. Every step is cut to 500 characters and the whole view to 9000, so one long answer can't fill her context. Once `native_json` is cleared (60 days) only the question and what she sent are left.

It only shows answers in channels `tools::can_read` allows (the same rule as `get_message` and `search_messages`): any channel of the asker's server that chat isn't turned off in by the config (`[features.chat]` `channels`/`deny_channels` and the server keys; a thread by its parent too, but a channel not by its category; a refusal is logged with the channel id), whether or not the asker can see it (Cherry's rule). In a DM only that DM. Other servers and other people's DMs with her never open.

Failed and stopped answers keep their reason in the `error` column, and every answer since migration 3 keeps `started_at`, so "how long it took" is the time from when work began to when it was saved. Older answers show no time. A failed answer keeps no rounds (only finished answers save `native_json`, since a half-finished round can't be replayed), so for those she sees the error, not the tool calls before it.

A tool that posts its own message (like the voice tool) records it in `Asker::posted`. Chat then treats it as part of the answer: it's linked to the answer turn, ❌ deletes it, and its text goes into the history.

## Feature hooks it uses

| Hook | What chat does with it |
|---|---|
| `name` | `"chat"` |
| `interests` | `EventInterests::MESSAGES \| EventInterests::REACTIONS` |
| `commands` | The Apps menu helpers: Explain this and Translate this (`apps.rs`) |
| `migrations` | `store::MIGRATIONS` (eight migrations, see below) |
| `mention_prefixes` | `[""]`: every mention no other feature claimed |
| `stats` | "Answers" (answer turns so far) for the status message |
| `tools` | Chat's tools (`tools::defs`, plus `avatar::def`, `emoji::def`, `emoji::describe_def`, `look_back::def`, `react::def`, `poll::def` and `blocklist::def`) |
| `run_tool` | Runs them: `list_server_emoji`, `describe_server_emoji`, `look_back_at_answers`, `react_to_message`, `create_poll` and `ai_blocklist` directly, the rest through `tools::run` |
| `run_tool_with_pictures` | `look_at_profile_picture` and `get_message`, which answer with pictures; every other tool goes to `run_tool`. Chat always calls this one, answers and chime-ins alike |
| `tool_status` / `dynamic_tool_status` | A status line for each of them, like "🔍 Searching messages…" (`get_user_info` reads `"users"` array with `"user"` fallback) |
| `start` | Reads the chime settings (so typos are warned about at startup), starts the emoji task |
| `on_mention` | Answers a question |
| `on_message` | Maybe reads along and reacts |
| `on_reaction_add` | ❌ and 🔁 |

## Tables

From `store::MIGRATIONS` in `store.rs`:

| Migration | Table | Columns | What for |
|---|---|---|---|
| 1 | `chat_turns` | ID, parent turn ID, role (`user`/`assistant`), author, channel, `content_json` (stored parts), `native_json` (the provider's raw output), provider, model, `continuation_id`, created time | One row per question or answer; a conversation is the chain from a turn up through `parent_id` |
| 1 | `chat_messages` | Discord message ID, turn ID | Which turn each Discord message belongs to |
| 2 | `chat_follow_ups` | ID, server (NULL in DMs), channel, user, the message it was planned from, note, due time, created time | Planned check-ins; dropped by migration 4 |
| 2 | `chat_emoji` | Emoji ID, server, name, description | One line describing each custom emoji |
| 3 | `chat_turns` | Adds `error` (why an answer failed or stopped) and `started_at` (when work on an answer began), and an index on channel, role and ID | `look_back_at_answers` |
| 4 | `chat_follow_ups` | Dropped | Check-ins were removed (#158) |
| 5 | `ai_blocklist` | `user_id`, `reason`, `added_by`, `added_at` | People Vivy keeps on her own blocklist (#173) |
| 6 | `ai_blocklist` | Adds `features` (comma-separated, `NULL` for everything) | Per-feature blocklist scopes (#175) |
| 7 | `chat_emoji` | Adds `short_description` | Compact emoji descriptions for chime-ins (#198) |
| 8 | `chat_turns` / `chat_emoji` | Indexes `chat_turns_role_id` (`role, id`), `chat_turns_native_age` (`created_at WHERE native_json IS NOT NULL`), and `chat_emoji_guild` (`guild_id`) | Fast `stats()`, `forget_old_rounds()`, and per-guild emoji lookups |

## Background loops

| Timer (`ctx.timers.add`) | Schedule | File |
|---|---|---|
| `"Emoji descriptions"` | `"daily"` (first run 30 seconds after start) | `emoji.rs` |

Chime-ins have no loop: they run from `on_message`.

## Compared to voltgpt

- voltgpt kept one OpenAI response ID per Discord message (`response_ids`) and continued from it, which only works with OpenAI. Vivy keeps its own provider-neutral history in `chat_turns`, so switching providers in the middle of a conversation works, and OpenAI's response ID is an optional shortcut stored next to it.
- voltgpt added ⏳ and ✅ reactions while working. Vivy shows the state in the status line instead, which also saves two reaction API calls per answer.
- voltgpt appended the time, channel name and memory context to the system prompt, so the prompt cache broke right there. Vivy's system prompt is static: the model looks up the time and channel with tools, and per-question context goes with the question, in a `<context>` block before it.
