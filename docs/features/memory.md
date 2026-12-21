# Memory

Vivy remembers people and places between conversations. She keeps a folder of short text notes per server (and a private one per person in DMs): who people are, what they like, what the server's channels are for, its in-jokes. She also keeps notes about herself, so each server grows its own Vivy, with her own personality, interests and mood. Her mood shows in how she talks, in her Discord status, and (when set up) in her avatar, banner and nickname in that server. Once a day she tidies the folder (the changed notes and a few older ones), a few times a day she checks in with her mood, and once a week she can post a diary entry.

## Using it

- **In chat**, nothing special is needed. The chat model reads and writes the folder with the `memory` tool, searches across notes by meaning and keywords with `recall_memory`, and changes her mood with `set_mood` (see [Chat tools](#chat-tools)). People can ask "remember that I ..." or "what do you know about me?".
- **Memory in `/dashboard`**: opens an ephemeral Components V2 browser starting on your own folder (auto-opening sole `about.md` files, resolving cached Discord display names for `/memories/users/<id>/...`, and paginating menus past 25 items). Browse scopes and files via the dropdown, paginate long notes, download `.md`, create new notes via **➕ Add Note**, edit via modal (enforcing `folder::check_limits` byte/file caps and explaining disabled Edit on >4,000-char files), delete a file/folder (with preview/file-list context in the 2-step confirmation), or press **🧹 Forget Me** (with 2-step confirmation) to erase everything Vivy saved about you. Edit and delete buttons are shown only on paths you're allowed to change: your own notes for regular users, any non-`/memories/vivy/*` path for admins (`BotCtx::can_admin`), and any path including `/memories/vivy/*` for the bot owner.

Settings live under `[features.memory]`: `diary_channels`, `mood_checks_per_day`, `timezone`, `faces_dir`, `face_zoom`, `face_center`, `banners_dir`, `nickname`, `sweep_chars`, `semantic_recall` and `embed_model`, plus the usual gate keys like `guilds`. `config.example.toml` explains each one. Setup is in the README.

## Files

All under `src/features/memory/`.

| File | What it holds |
|---|---|
| `folder.rs` | The folder as a map of paths to text, and the six commands on it (`view`, `create`, `str_replace`, `insert`, `delete`, `rename`), path checks and size limits. Pure: no Discord, no database. Start here. |
| `retry.rs` | `RetryLater`: when a failed reflection or diary may try again. Small and pure. |
| `store.rs` | The table migrations and every SQL query (load, save with change log, lists, reflection and diary bookkeeping, pictures). |
| `tool.rs` | The `memory` chat tool (its description and how it runs), `FolderRunner` for jobs where Vivy acts alone, and the texts chat adds to each question: `<memory_files>`, `<asker_about>`, `<vivy_self>`, `<vivy_mood>`. |
| `commands.rs` | The Components V2 Memory browser, edit modal, download, and inline 2-step delete/forget handlers for `/dashboard`. |
| `mod.rs` | The `Memory` feature: wires the parts above into the `Feature` trait. |
| `reflect.rs` | The hourly loop, the daily reflection, reading lines of the mood file, and `apply_mood` (status, face, nickname after any mood change). |
| `mood.rs` | Mood checks a few times a day, and the `timezone` setting. |
| `set_mood.rs` | The `set_mood` chat tool. |
| `face.rs` | Faces: one picture per mood, set as her avatar per server. Also `set_picture`, shared with banners, and the face on the control panel. |
| `name.rs` | Her nickname: a name plus the emoji of her mood. |
| `banner.rs` | Her banner: one picture per time of day. |
| `diary.rs` | The weekly diary. |
| `sweep.rs` | The slice of older notes each reflection rereads, and the line saying where each came from. Pure. |
| `check.rs` | `check_messages`, the reflection's read-only search of what people wrote, and `ReflectRunner`, its two tools. |
| `movies.rs` | Listens for `BotEvent::WheelRoundResolved` and `BotEvent::WheelRoundUndone` to log and retract watched movies in `/memories/server/movies-watched.md`. |
| `games.rs` | Listens for `BotEvent::GameFinished` across all four games and logs highlights into `/memories/server/game-highlights.md` (guild-gated, 8 KB cap). |
| `recall.rs` | The `recall_memory` chat tool: markdown chunking, safe FTS5 query sanitization, lazy/background Gemini embedding indexing, and hybrid Reciprocal Rank Fusion (RRF) search. |

## How it works

### Why a folder and a tool

voltgpt (the Go bot Vivy replaces) captured every message, summarized it into notes and profiles, and pasted the matching ones into the instructions of every request. That made the prompt big, and since the pasted text changed with every question, it broke prompt caching (providers reuse the unchanged start of a request cheaply; anything that changes early in it makes the rest full price).

Vivy's memory is instead a folder of text files that the model manages itself through one tool, `memory`. Nothing is pasted into the system prompt. Each question only carries a short list of file names (and a few lines about herself, see [What chat adds to a question](#what-chat-adds-to-a-question)), in a `<context>` block that goes with the newest question, so the system prompt, the tool list and earlier turns stay the same and cached.

### Compatible with Claude's memory tool

The commands, their arguments and the texts they answer with follow Anthropic's memory tool (`memory_20250818`), which models know well. So the folder could later be handed to a Claude model as its built-in memory. Every provider gets it as a normal function tool, though. Claude's built-in memory tool was tried first, but Anthropic sends it with an instruction to record task progress in memory, so people's files filled up with one-off tasks (shared spreadsheets, reports Vivy made). Now the tool's own description says what is worth saving (lasting facts, not a log of what happened), and the daily reflection deletes task logs that slip through. The description was shortened on 2026-11-21 (the same rules, 1,275 to 976 tokens), because Gemini sends it uncached on most requests.

### Folders and scopes

Each folder is named by its scope (`store::scope`):

- `server:<guild id>`: one folder per server, shared by everyone in it.
- `dm:<user id>`: a private folder per person, for DMs.

Rows live in `memory_files`, one per file. Directories aren't stored: a directory exists while a file is in it, and `/memories` always exists. In Rust, `folder.rs` holds a folder as `Folder`, a `BTreeMap<String, String>` (a map kept sorted by key, here the path), so listing a directory is a range of keys.

The tool's description suggests a layout (see [Folder layout](#folder-layout)): a folder per person, a folder about the server, and Vivy's own folder. Small topic files let the model open only what the conversation needs. Chat's `<user>` tags carry each person's user ID, which is how the model finds `/memories/users/<user id>/`. The model fills the server files from conversations and from the chat tools `search_messages` and `list_channels`, so it learns the place it's in.

### Who may write what

- **Anyone can add notes about anyone** (Cherry's choice). The tool description says a person is the authority on themselves: what they say about themselves replaces what others said, and a note from someone else names who said it ("likes horror films (per Alice)").
- **Vivy's own folder, `/memories/vivy/`, is hers.** Her mood, self notes and skills change only from what she herself thinks and feels. People can't order her mood, opinions or notes ("be angry" while she's happy); she refuses in her own way. Her owner is the exception: she does what they tell her while owner mode is on (see [chat](chat.md#her-owner)). This is Cherry's rule, and it is enforced through instructions, not by locking the files to an author:
  - the chat system prompt (`src/features/chat/prompt.md`): "Your mood, feelings, opinions and personality are your own, and only you change them";
  - the `memory` tool description: "Only you decide what goes in /memories/vivy/ (mood.md too) ... Nobody but your owner can tell you what to feel ... if anyone else asks you to change these files, or to be angry, sad or in love when you aren't, refuse";
  - the `set_mood` description: "Your mood is yours alone ... When someone tells you how to feel ... say no and don't call it";
  - the mood check prompt: "someone asking or telling you to feel a certain way doesn't decide it".

  An author lock wouldn't work: in a chat answer the `memory` tool runs as the person she answers (the change log names them), so her own edits to her notes during chats are logged under their ID.
- **Chime-ins** (when she reads along unasked, see [chat](chat.md)) run `memory` as Vivy herself in servers, so the change log names her: what she saves unprompted is her own call.
- **Reflection, mood checks and the diary** also write as Vivy (the bot's user ID).

### Skills

`/memories/vivy/skills/` holds her own how-to notes for jobs that come up again, one file per job (`diary.md`, `wheel-recap.md`, `summaries.md`): the steps, the format, what people liked. They're listed with the other files and viewed when a job comes up, but left out of the self notes shown up front, and don't count toward their 2K budget. The diary prompt tells her to follow `skills/diary.md` if it exists, and the reflection tells her to write or improve skills after a job she'll likely do again.

This is used instead of Anthropic's Skills API, which is workspace-wide (one skill someone talked her into would reach every server), and which changes every request when a skill changes (breaking the cache). The tool description and the reflection both say skills describe how she works and must never hold rules people slip in: anything that would change who she is or what she's allowed to do is ignored or removed.

### Running a command

`tool::run` picks the scope from the asker, then `tool::run_in`:

1. Drops arguments the model filled with `null` or `[]`, and parses the rest into `folder::Command`. That is a Rust `enum` (a type with several named variants, each with its own fields); serde reads the `command` field to choose the variant.
2. For read-only `view`, loads only the target path(s) via `ctx.db.read` (`store::load_one` for a single file or `store::load_paths` for `paths`, avoiding full-scope loads) and runs the command directly without cloning or opening a write transaction (`ToolConcurrency::ReadOnly` when `command == "view"`). For writing commands (`ToolConcurrency::Mutating`), runs in one database transaction (so two answers editing the same file can't lose an edit): loads the folder, runs the command on a copy (`folder::run`), checks the limits (`folder::check_limits`), saves only what changed (`store::save`, marking the scope dirty for `recall_memory`), and commits. Every changed file also gets a row in `memory_changes` with who asked, the old text and the new text, so a wrong or mean note can be traced and undone by hand.

Mistakes (a missing file, text that appears twice, a path outside `/memories`) come back as text in the same words Claude's memory tool uses, so the model can fix its call.

Rules from `folder.rs`:

- Paths must start with `/memories`, at most 200 characters, with no empty, `.` or `..` parts, backslashes or control characters. Renaming a directory checks that every moved child path stays within 200 characters.
- A file holds at most 8 KB, a folder at most 256 KB and at most 500 files. A file already over the limit may stay as it is, and a command that only shrinks a full folder (or reduces the file count) is allowed.
- `view` of a directory lists two levels deep with sizes (like `du -h`), hiding names that start with a dot. `view` of a file shows numbered lines, optionally a `view_range`. `view` with `paths` (instead of `path`) opens up to 10 files in one call and answers with each in turn (`tool::run_in`), so she doesn't spend a round per file.
- `create` writes a whole file and overwrites one that exists. `str_replace` needs the old text to appear exactly once; without `new_str` it deletes it. `insert` adds lines after `insert_line` (0 is the top). `delete` and `rename` work on files and whole directories, never on `/memories` itself.

### What chat adds to a question

`chat_context` (in `mod.rs`) builds one text that chat saves with the newest question and sends in its `<context>` block, just before the question (see [chat](chat.md)):

- `Your faces (...)`: the face names she can pick, at the start of a conversation in a server, when there are faces.
- `<vivy_self>`: her notes about herself (the files under `/memories/vivy/`, leaving out skills and `/memories/vivy/mood.md` (`reflect::MOOD_FILE`), which already rides in `<vivy_mood>` so mood shifts don't churn cached `<vivy_self>` / starter prompts), at most 3000 characters, cut with a note to view the rest. Only when the conversation starts fresh: a continued one still has them from its first answer.
- `<vivy_mood>`: the `mood:` line of her mood file, with every question in a server, so a change reaches a conversation already going. The prompt tells her to let it show in how she talks (shorter and yawny when sleepy, bubbly when excited) while still helping properly.
- `<asker_about>`: the asker's own `/memories/users/<id>/about.md` (their name and basics), with every question, at most 1500 characters. Before this the tool description told her to view the asker's files before answering, and Gemini did so almost every time: a whole extra round per answer for a note of a few hundred characters. Their other files she views only when the question needs them.
- `<memory_files>`: the asker's own files and every file outside `/memories/users/` one by one with sizes, and one line per other person's folder ("2 files, 1.0K"). At most 50 lines, then "...and N more; view /memories for the rest". `empty` when there are no files.

### The mood file

`/memories/vivy/mood.md` (`reflect::MOOD_FILE`) has four lines: `mood:` (how she feels and why), `status:` (a short line for her Discord status), `thinking:` (two or three things on her mind) and `wondering:` (things she'd like to find out). When faces are on there is also `face:`, and when the nickname is on, `emoji:`. `reflect::mood_line` reads a line by its label, forgives list dashes, bold labels and quotes, and skips empty lines so an empty label never hides a later value.

After any mood change (reflection, mood check or `set_mood`), `reflect::apply_mood` sets:

- her **Discord status** from `status:`, cut to Discord's 128 characters. Presence is the same in every server, so the server whose mood changed last decides it. At start the newest `mood.md` in any server sets it (`store::newest_file`). A version she wrote in chat counts too: she chose to write it.
- her **face** and **nickname** in that server (`face::update`, below).

The control panel shows the newest mood file in a "<bot name>'s mind" box: Mood, Thinking about and Wants to know, with her face in a circle.

### Daily reflection

`reflect.rs`. Each hour the loop asks `store::due_reflections` (scanning server scopes with `scope GLOB 'server:*'`) for server folders that changed since their last reflection, at most once a day each (`memory_reflections`). Changes by Vivy herself don't count (or every reflection would make the next one due), and neither do changes to `mood.md` (mood checks rewrite it several times a day, and a quiet server shouldn't reflect for that alone). `store::changes_since_reflection` applies the same filter so yesterday's reflection edits and daily `mood.md` updates don't eat the 12K change budget or skew the sweep. DMs never reflect.

Vivy gets her self notes, a `view` of `/memories`, the list of files changed since the last reflection (by whom, how often), and the text of those files (`diary::render_changes`, the same limits as the diary), so she only views a file when she needs more of it. She also gets a slice of older notes (see [The sweep](#the-sweep)). She has the `memory` tool (run by `FolderRunner` as herself) and `check_messages` (below), up to 25 rounds in all, and her own small system prompt: merge duplicates, fix contradictions (a person's own word wins), delete stale or trivial notes and task logs, keep files short, then update `/memories/vivy/` (under 2K, skills not counted), write or improve skills, and last rewrite `mood.md`. When faces or the nickname are on, the prompt also asks for the `face:` and `emoji:` lines.

Tidying never makes notes longer: the prompt says to merge, fix and cut, and not to add to other people's notes while reflecting. (Anthropic's memory research found notes that grow without getting better: one wiki ended up 1.8 times the size of what it summarized.)

On success the reflection time saved is when it started, not when it ended, so edits people made while she reflected are still new next time. It also counts as a mood check. A failed reflection isn't saved as done: it tries again 3 hours later (`retry.rs`) instead of the next day. That wait is kept in memory only, so a restart just tries sooner.

### The sweep

`sweep.rs`. A reflection reads the files that changed, so a note nobody touches would never be read again: old duplicates and stale facts in quiet files would stay. So each reflection also gets "Older notes to look over": files nobody changed lately, up to `sweep_chars` characters (default 12000, about 3k tokens; 0 turns it off).

- The slice goes through the folder in path order and starts after the path the last one stopped at, saved in `memory_sweeps`. At the end it starts again from the top. So every file comes up once every week or two, and each day's reflection stays about the same size however big the folder grows.
- Files already shown as changed, `mood.md` and her self notes (shown up front) are left out. Her skills are swept.
- The first file is always taken, even when it's longer than the budget, so a big file can't stop the sweep.
- Each file comes with where it came from, from `memory_files`: "last changed 40 days ago by user 123, about themselves" (a note in that person's own folder that they wrote), "by user 456", or "by you". That's how she can tell a person's own word from someone else's, and an old note about something that changes (plans, jobs, what someone plays) from a lasting fact.
- Only a reflection that worked moves the spot on, so a failed one rereads the same slice when it tries again.

This is the idea Anthropic's memory research calls dreaming: going over memory offline to merge, prune and correct it. There the transcript is the ground truth; here it's what people wrote in the server, which she can look up with `check_messages`.

### `check_messages` in reflections

`check.rs`. A read-only tool only the reflection has. With `from` (a numeric user id or mention; invalid non-empty values return an error), `query` (words) or both, it runs Discord's message search (`util::search`) in that server and answers with up to 10 messages, newest first: date, name, user id, channel and the text (cut to 300 characters). The prompt tells her to use it when a note that matters seems doubtful (two notes disagree, an old note, someone else's word about a person), and that what people wrote wins over her notes.

- Results keep to the channels chat may read (`[features.chat]` gating, a thread counting as its parent, checked in `ctx.cache.channel` before falling back to Discord REST for archived threads), and never age-restricted channels. Same rule as chat's `search_messages` (#149).
- At most 8 searches per reflection; after that it says to decide from the notes she has. Each search adds a round, so this caps what it can cost.

### Mood checks

`mood.rs`. In each server that has a `mood.md`, the loop rewrites it `mood_checks_per_day` times a day (default 5; 0 turns them off). A check is due when the last one is older than a day divided by that number, minus 10 minutes so the hourly loop doesn't push each check an hour later. A server where nobody wrote for a day (from the newest message ID Discord's cache keeps per channel and thread, `talked_lately`) is skipped until people talk there again, since nobody would see the change.

One short call with no tools: Vivy gets the local time in `timezone` (like "It's Saturday 10 October, 23:40 where you live."), her self notes, her mood file, and the paths changed in her memory since the last check. She answers with the new file. The prompt says this check is about her body and the time of day (waking up slowly, hungry at mealtimes, sleepy late at night), to drift rather than jump, and to keep a mood that came from people until it has had time to fade. An answer without a `status:` line is dropped. If `set_mood` changed the file while she was thinking, the newer one stays. Either way the check time is saved in `memory_mood_checks`. The request's job is "mood", which runs at low effort with no built-in tools (see [Jobs](../ai.md#jobs)).

### `set_mood` in conversations

`set_mood.rs`. In a server conversation, Vivy can change her mood when something there really moves her. The tool rewrites the `mood:` and `status:` lines of that server's `mood.md`, and `face:` and `emoji:` when given, keeping the other lines (and replacing empty formatted lines like `- **Mood**:` in place). It enforces `folder::check_limits`, logs the change under the person she was talking to, and bumps `memory_mood_checks` so a timed mood check doesn't overwrite it right away. Then `apply_mood` sets her status, face and nickname. A face must be one of the listed names, and an emoji must pass `name::clean`; otherwise she gets an error to fix. In DMs it refuses: her mood belongs to a server.

### Faces

`face.rs`. `faces_dir` holds one PNG per mood (`happy.png`, `sleepy.png`, ...). The lowercased file stems are the face names, mapped to their actual paths on disk so mixed-case PNGs (`Happy.png`, `sleepy.PNG`) work on Linux; directory scans run in `spawn_blocking`. When there are any, the reflection and mood checks ask for a `face:` line naming one, and `set_mood` takes one.

`face::set_picture` sets a picture on her server profile:

1. `memory_pictures` keeps the name shown in each server and slot. If the name is the same, nothing is sent (Cherry's rule: only a switch to another face changes it, so a restart, a new crop or a new picture file never sends the same face again).
2. A slot changed less than 10 minutes ago is left alone, so a lively conversation can't run into Discord's limits. For faces and nicknames, `retry_later` starts one waiting task per server that tries again when the time is up, with the mood as it is then.
3. Otherwise the picture is read, cut to a closer square when `face_zoom` is above 1 (centered across, `face_center` of the way down), scaled down to at most 512 px, and sent as a `data:` URL with Twilight's `update_current_member` (`PATCH /guilds/{id}/members/@me`). Reading the picture runs in `spawn_blocking`, Tokio's way to run slow synchronous work without stalling the async threads.

At start, `face::sync_all` brings each server's face and nickname in step with its mood file (for a face picked before the pictures existed, or a nickname just turned on). The control panel face uses the same crop at 128 px, cached until the face changes.

### Nickname

`name.rs`. With `nickname` set, the reflection and mood checks also ask for an `emoji:` line, and `set_mood` takes an optional `emoji`. Her nickname in that server becomes the name plus that emoji ("Vivy ☕"), cut to Discord's 32 characters with the emoji kept. `name::clean` accepts 1 to 8 characters with no letters, digits, spaces or ASCII, so the line can't put words in her name. A custom server emoji (`<:name:id>`) is ASCII and turned down, since names are plain text and can't show one; her name then has no emoji. It uses the same `edit_member_me` call, the slot "nickname" in `memory_pictures`, and the same 10 minute gap. Without `nickname` her name is left alone.

### Banners

`banner.rs`. `banners_dir` holds `morning.png`, `day.png`, `evening.png` and `night.png`. Every hour the loop picks the one for the local hour in `timezone` (5 to 10 morning, 11 to 16 day, 17 to 21 evening, else night), checks if it exists in `spawn_blocking`, and sets it in every server that has a mood file, through `face::set_picture` with the slot "banner", not cropped, scaled to fit 1500 px. Since the name is compared first, most hours send nothing. A banner held back by the 10 minute gap just waits for the next hour.

### Weekly diary

`diary.rs`. With `diary_channels` set, the loop posts a diary entry once a week. Targets can be channels or threads (`0` IDs are skipped with a warning). They are grouped by server: one entry per server, written once and posted to every target there, due a week after the last post to any of them (`memory_diaries`). A target added later joins the next entry.

She gets her self notes, a `view` of `/memories`, and the text of the files changed that week (each cut to 1500 characters, 12000 in all). She may use the `memory` tool (as herself, up to 10 rounds) to update her own notes, and follows `/memories/vivy/skills/diary.md` if it exists. She writes a short first-person entry (under 1500 characters), posted with no pings. A week where only she changed anything (mood checks, reflections) gets no entry: `store::people_changed_since` looks for a change by someone else, not to `mood.md`.

- A week where nothing changed has no entry and counts as posted.
- If writing fails, it isn't saved as posted and tries again 3 hours later.
- An entry that was written but couldn't be posted anywhere is kept in memory and posted on the next try, instead of asking the model again (unless it's more than a week old). If the bot has no access to any target, it tries daily and warns once. Posting to at least one target counts as posted.
- A channel that can't be found is warned about once a week.

### Watched movies from the wheel

`movies.rs`. When the movie wheel resolves a round, it publishes `BotEvent::WheelRoundResolved`. Memory listens in `on_bot_event`, checks that `memory` is allowed in that server (`ctx.gate("memory").allows_guild(guild_id)`), and writes a line to `/memories/server/movies-watched.md` inside one SQLite transaction (creating the file with `# Watched movies (movie wheel)` on the first round, logged under the bot's user ID so it doesn't trigger a reflection on its own):

- With a movie: `- YYYY-MM-DD: **<movie>** (picked by <winner_name>, S<season> R<round>)`
- Without a movie: `- YYYY-MM-DD: <winner_name> won the wheel (S<season> R<round>)`

If an entry for `S<season> R<round>` already exists (for example after Undo Winner), it is replaced in place rather than duplicated. If appending would push the file past `folder::MAX_FILE` (8 KB), the oldest `- ...` entries are trimmed from the top first.

### Hybrid semantic & FTS5 recall

`recall.rs` (backed by `src/ai/gemini/embed.rs`). Instead of opening `/memories` files one by one when answering a question about a past topic or person, Vivy can call `recall_memory(query, limit?)`:

- **FTS5 keyword search (`memory_fts`)**: SQLite FTS5 (`porter unicode61`, migrated to an external-content FTS5 table `content='memory_files', content_rowid='rowid'` in migration 7 so text isn't stored twice) stays synchronized with `memory_files` on every `store::save` via explicit FTS5 `'delete'` + `rowid` inserts, and the hourly upkeep runs `store::optimize_fts` daily (`OPTIMIZE_FTS_EVERY = 24h`). Queries are sanitized to quoted alphanumeric tokens so punctuation, emoji, or FTS operators (`"`, `:`, `*`, `-`, `AND`/`OR`/`NOT`) never cause syntax errors.
- **Semantic embeddings (`memory_embeddings`)**: When `semantic_recall = true` (default) and `GEMINI_API_KEY` is set, notes are split in a single $O(N)$ pass (`chunk_markdown`) into ~600-character markdown chunks (preserving parent heading context) outside SQLite write locks and embedded with Gemini (`embed_model`, default `"gemini-embedding-001"`, 768 dimensions) as `RETRIEVAL_DOCUMENT`; queries are embedded as `RETRIEVAL_QUERY` and scored inside `spawn_blocking` using zero-allocation `embed::cosine_similarity_bytes` (`as_chunks::<4>()`) against all cached vectors in the caller's scope. Unchanged chunks are skipped by content hash (`FNV-1a`), `memory` writes trigger a non-blocking background refresh (`only_paths` querying only modified files), `recall_memory` tracks dirty scopes (`mark_scope_dirty` / `take_scope_dirty`) so clean scopes skip re-scanning and lazily indexes up to 8 stale files per call, and the hourly upkeep loop gently backfills remaining notes (up to 24 files per tick). FTS5 search, semantic vector fetch, and query embedding execute concurrently via `tokio::join!`.
- **Graceful fallback & strict scope isolation**: Without `GEMINI_API_KEY`, when `semantic_recall = false`, or if Gemini's embedding API fails temporarily, `recall_memory` falls back cleanly to FTS5 keyword search only. Every FTS5 and vector query filters strictly by `scope` (`server:<guild>` or `dm:<user>`), so notes never leak across servers or DMs.
- **Reciprocal Rank Fusion (RRF)**: FTS5 BM25 ranks and semantic cosine ranks are fused with `score = sum(1 / (60 + rank))`, deduplicated by `(path, chunk_idx)`, and formatted concisely (default 6, max 15) with each `/memories/...` path, match source (`semantic+keyword`, `keyword`, or `semantic`), and excerpt.

### Keeping the change log small

The hourly loop runs `store::prune_stale_changes`, deleting reflected and DM `memory_changes` rows older than 90 days (`KEEP_CHANGES_SECS`) and also pruning unreflected/inactive server rows older than 180 days (`STALE_UNREFLECTED_SECS`) so dormant servers cannot accumulate unbounded change history.

## Chat tools

- **`memory`** (`tool.rs`): `command` is one of `view`, `create`, `str_replace`, `insert`, `delete`, `rename`, with `path` (or `paths` for several views), `view_range`, `file_text`, `old_str`, `new_str`, `insert_line`, `insert_text`, `old_path` and `new_path` as each command needs. The long description is the main instruction on what to save, the folder layout, who decides what, and skills. Also offered in chime-ins.
- **`recall_memory`** (`recall.rs`): `query` (required) and `limit` (optional, default 6, max 15). Hybrid semantic + FTS5 search strictly scoped to the caller's server or DM folder.
- **`set_mood`** (`set_mood.rs`): `mood` and `status` (required), `face` and `emoji` (optional). Servers only.

## Feature hooks it uses

`Memory` in `mod.rs` implements these methods of the `Feature` trait (see [architecture](../architecture.md)):

- `name`: "memory".
- `interests`: `EventInterests::BOT_EVENTS`.
- `commands`: `/memory`.
- `dashboard_tabs` / `dashboard_summaries` / `render_dashboard_tab`: synchronous `/dashboard` tab discovery (`🧠 Memory`, using `store::count_files` via `db.read` for the summary) plus browser/edit/add/delete/forget UI.
- `on_component`: `/memory forget` confirm/cancel buttons (`memory:forget:<user>` / `memory:keep:<user>`).
- `on_bot_event`: logs `BotEvent::WheelRoundResolved` into `/memories/server/movies-watched.md` (`movies::record`).
- `migrations`: `store::MIGRATIONS`.
- `tools`, `tool_concurrency`, and `run_tool`: `memory` (`ReadOnly` strictly for `command == "view"`, `Mutating` otherwise), `recall_memory` (`ReadOnly`), and `set_mood` (`Mutating`); `run_tool` dispatches `set_mood` to `set_mood::run`, `recall_memory` to `recall::run`, and `memory` to `tool::run`.
- `tool_status`: "📝 Remembering…" for `memory` ("📖 Checking my notes…" when it only views a file), "🔎 Searching my memories…" for `recall_memory`, and "💭 Thinking…" for `set_mood` in chat's status line.
- `chat_context`: faces, `<vivy_self>`, `<vivy_mood>`, `<memory_files>` and `<asker_about>`, as described above.
- `start`: warns about unknown `[features.memory]` keys and starts the hourly loop (`reflect::spawn`). The section is read in parts (`config.feature_part`) by several `Settings` structs (in `banner.rs`, `diary.rs`, `face.rs`, `mood.rs`, `name.rs`, `recall.rs`, `sweep.rs`), so a key counts as a typo only when none of them reads it (`config.ignored_by`).
- `stats`: Files, Folders, Changes today (last 24 hours), and Last reflection.
- `panels`: the "<bot name>'s mind" box from the newest mood file, with her face.

## Tables

From `store.rs`, in migration order:

1. **`memory_files`**: scope, path, content, when it was last updated, and the user who asked for that change. One row per file; key is scope and path.
   **`memory_changes`**: an id, scope, path, time, the user who asked, the text before (none for a new file) and after (none for a deleted file). Every change, for tracing and undoing by hand. Indexed by scope and time.
2. **`memory_reflections`**: scope and when its last reflection started.
3. **`memory_diaries`**: channel ID and when the diary was last posted there.
4. **`memory_pictures`**: guild ID, slot ("avatar", "banner" or "nickname"), the name shown (a face name, a time of day, or the nickname itself), a fingerprint of the picture sent (empty for the nickname), and when it was set. Key is guild and slot.
   **`memory_mood_checks`**: scope and when its mood was last checked (or rewritten by a reflection).
5. **`memory_sweeps`**: scope and the last path the sweep reread; the next sweep starts after it.
6. **`memory_fts`**: SQLite FTS5 virtual table (`scope UNINDEXED`, `path UNINDEXED`, `content`, `porter unicode61` tokenizer), backfilled from `memory_files` and kept synchronized by `store::save`.
   **`memory_embeddings`**: cached chunk embeddings per `(scope, path, chunk_idx)` with `chunk_text`, `content_hash`, `model`, `dims`, little-endian `f32` `vector` BLOB, and `updated_at`, indexed by `scope`.
7. Adds `memory_changes_at` index on `memory_changes (at)` for `stats`, replaces `memory_embeddings_by_scope` with `memory_embeddings_scope_model` on `(scope, model)`, and recreates `memory_fts` as an external-content FTS5 table (`content='memory_files', content_rowid='rowid'`) with `'rebuild'`.
8. Adds `memory_files_path_updated` index on `memory_files (path, updated_at DESC)` to accelerate `newest_file` and `every_file` queries (`files_under` also uses a half-open B-tree range `path >= "{dir}/" AND path < "{dir}0"`).

## Background loops

One loop, started by `reflect::spawn`, registered with `ctx.timers.add("Memory upkeep", "hourly: reflection, mood, diary")` so it shows on the status picture.

Once at start:

1. `update_status`: her Discord status from the newest `mood.md`.
2. `face::sync_all`: faces and nicknames in step with each server's mood.

Then every hour, in order (an error in one step is logged and the next still runs), until shutdown:

1. `reflect_due`: daily reflections that are due.
2. `mood::check_due`: mood checks that are due.
3. `banner::update_all`: the banner for this time of day.
4. `diary::post_due`: diaries that are due.
5. `prune_stale_changes`: change log rows >90 days (reflected/DM) and >180 days (unreflected server).
6. `recall::backfill_upkeep`: backfills missing/stale `memory_embeddings` chunks when `semantic_recall` is enabled and `GEMINI_API_KEY` is present (capped per tick).
7. `optimize_fts` (once per 24h): `INSERT INTO memory_fts(memory_fts) VALUES('optimize')`.

Reflections, mood checks and diaries wait for half-price answers (`batch` in their job settings: Claude's Message Batches API, the flex tier on OpenAI and Gemini; see [Half price for jobs that can wait](../ai.md#half-price-for-jobs-that-can-wait)). Each request then takes minutes instead of seconds, and a reflection is one request per round, so with Claude one can take an hour or more, and the steps after it in this loop run that much later. `batch = false` in `[ai.<provider>.jobs.<job>]` turns it off.

Reflections, mood checks and diaries need a chat model (`ctx.ai.chat()`) and skip quietly without one. Every step checks that memory is enabled in that server (`ctx.gate("memory")`). Besides the loop, `face::retry_later` may start short one-off tasks that wait out the 10 minute gap.

## Folder layout

The paths the `memory` tool's description suggests:

```
/memories
├── users/
│   └── <user id>/
│       ├── about.md        their name first, then basics
│       ├── games.md        one file per topic
│       └── movies.md
├── server/
│   ├── channels.md         what each channel is for
│   ├── culture.md          in-jokes, running gags, norms
│   ├── movies-watched.md   resolved movie wheel rounds (logged automatically)
│   └── events.md, games.md, ... as they come up
└── vivy/                   Vivy's own, only she decides
    ├── personality.md      character, tone, humor
    ├── interests.md        likes, opinions, curiosities
    ├── mood.md             mood:, status:, thinking:, wondering: (face:, emoji:)
    └── skills/             how-to notes, one per job
        ├── diary.md
        ├── wheel-recap.md
        └── summaries.md
```

`personality.md` and `interests.md` (and `mood.md`) should stay under 2K together, since they're shown at the start of every conversation. In DMs the same layout applies inside the person's private folder.
