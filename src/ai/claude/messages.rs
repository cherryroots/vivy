//! What a request sends: the conversation as Claude's messages, and the tools.
//!
//! Claude keeps nothing between requests, so every request carries the whole conversation.
//! Answers Claude wrote before go back exactly as it wrote them ([`Part::Native`]), thinking
//! included. The conversation then only ever grows at the end, which keeps Claude's earlier
//! thinking valid and lets the prompt cache cover everything before the new message.
//!
//! Claude's thinking is also bound to the system prompt and tools it was written with. When
//! those change (a new version of the bot), the thinking of answers written before can't
//! be used anymore, so it is left out: see [`to_messages`].

use std::collections::HashMap;

use base64::Engine as _;
use serde_json::{Value, json};

use super::{ContentKey, image_name};
use crate::ai::{ModelFile, NativeRound, Part, Role, ToolDef, Turn};
use crate::util::media::ModelImage;

/// Turns become messages. `uploaded` holds the Files API IDs of pictures and files (by
/// [`ContentKey`]); anything missing from it is sent inline, or as a note when it can't be.
/// `model` picks which earlier answers can go back as they were written. `setup` is this
/// request's [`setup`]: answers written with another one lose their thinking, and so do
/// all answers before them.
#[cfg(test)]
pub fn to_messages(
    turns: &[Turn],
    model: &str,
    setup: &str,
    uploaded: &HashMap<ContentKey, String>,
    code_execution: bool,
) -> Vec<Value> {
    to_messages_with_base64(
        turns,
        model,
        setup,
        uploaded,
        code_execution,
        &HashMap::new(),
    )
}

/// Same as [`to_messages`], reusing pre-encoded base64 strings (for payloads > 64 KiB
/// encoded off-thread in [`Claude::prepare`](super::Claude::prepare)).
pub fn to_messages_with_base64(
    turns: &[Turn],
    model: &str,
    setup: &str,
    uploaded: &HashMap<ContentKey, String>,
    code_execution: bool,
    pre_encoded: &HashMap<ContentKey, String>,
) -> Vec<Value> {
    // Claude would leave out that thinking itself, and all thinking after it too, on every
    // request. Taking it out here keeps the thinking of newer answers: thinking can be
    // removed from the start of a conversation, just not from the middle.
    let outdated = turns.iter().rposition(|turn| {
        own_rounds(turn, model).is_some_and(|rounds| {
            rounds
                .iter()
                .any(|r| r.setup.as_deref().is_some_and(|s| s != setup))
        })
    });
    let mut messages = Vec::new();
    // Files and pictures to copy into the code execution container, oldest first.
    let mut container_files: Vec<&String> = Vec::new();
    for (i, turn) in turns.iter().enumerate() {
        if turn.role == Role::Assistant
            && let Some(rounds) = own_rounds(turn, model)
        {
            let keep_thinking = outdated.is_none_or(|last| i > last);
            for round in rounds {
                add_round(&mut messages, round, keep_thinking);
            }
            continue;
        }
        let mut content = Vec::new();
        for part in &turn.parts {
            match part {
                Part::Text(text) | Part::System(text) if text.trim().is_empty() => {}
                Part::Text(text) | Part::System(text) => {
                    content.push(json!({"type": "text", "text": text}));
                }
                Part::Image(image) => {
                    content.extend(image_blocks(image, uploaded, code_execution, pre_encoded));
                    remember(
                        &mut container_files,
                        uploaded.get(&ContentKey::of(&image.data)),
                    );
                }
                Part::File(file) => {
                    content.extend(file_blocks(file, uploaded, code_execution, pre_encoded));
                    remember(
                        &mut container_files,
                        uploaded.get(&ContentKey::of(&file.data)),
                    );
                }
                Part::CachedUpload {
                    key, mime, name, ..
                } => {
                    let key = ContentKey::from_bytes(key);
                    content.extend(cached_upload_blocks(
                        key,
                        mime,
                        name,
                        uploaded,
                        code_execution,
                    ));
                    remember(&mut container_files, uploaded.get(&key));
                }
                // Files only go to a provider that opens them (Gemini).
                Part::ToolResult {
                    call_id,
                    output,
                    images,
                    ..
                } => content.push(tool_result(call_id, output, images, pre_encoded)),
                // Another provider's answer: its text parts stand in for it.
                Part::Native { .. } => {}
                // Claude reads videos as frame grids and can't hear audio; these are only made for Gemini.
                Part::Video(_) | Part::YouTube(_) | Part::Audio(_) => {}
            }
        }
        if content.is_empty() {
            continue;
        }
        let tool_results = turn
            .parts
            .iter()
            .any(|p| matches!(p, Part::ToolResult { .. }));
        if code_execution && turn.role == Role::User && !tool_results {
            content.extend(container_uploads(&container_files));
        }
        let role = match turn.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        messages.push(json!({"role": role, "content": content}));
    }
    // A conversation has to start with a message from the user, but a chain can start
    // with one of the bot's messages (a reply to something it said on its own).
    if messages.first().is_some_and(|m| m["role"] == "assistant") {
        messages.insert(
            0,
            json!({"role": "user", "content": [
                {"type": "text", "text": "[The conversation starts with your message below.]"}
            ]}),
        );
    }
    messages
}

/// The rounds of an answer Claude wrote with this model.
fn own_rounds<'a>(turn: &'a Turn, model: &str) -> Option<&'a [NativeRound]> {
    turn.parts.iter().find_map(|part| match part {
        Part::Native {
            provider,
            model: written_by,
            rounds,
        } if provider == "claude" && written_by == model && !rounds.is_empty() => {
            Some(rounds.as_slice())
        }
        _ => None,
    })
}

/// One round of an earlier answer: what Claude wrote, then what the bot's tools answered.
fn add_round(messages: &mut Vec<Value>, round: &NativeRound, keep_thinking: bool) {
    let mut content = round.output.as_array().cloned().unwrap_or_default();
    if !keep_thinking {
        content.retain(|block| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
    }
    if !content.is_empty() {
        messages.push(json!({"role": "assistant", "content": content}));
    }
    if !round.results.is_empty() {
        let results: Vec<Value> = round
            .results
            .iter()
            .map(|r| tool_result(&r.call_id, &r.output, &r.images, &HashMap::new()))
            .collect();
        messages.push(json!({"role": "user", "content": results}));
    }
}

/// Anthropic rejects inline base64 images exceeding 5 MB.
const CLAUDE_MAX_BASE64_BYTES: usize = 5 * 1024 * 1024;

fn encode_or_cached(data: &[u8], pre_encoded: &HashMap<ContentKey, String>) -> String {
    if let Some(encoded) = pre_encoded.get(&ContentKey::of(data)) {
        return encoded.clone();
    }
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn tool_result(
    call_id: &str,
    output: &str,
    images: &[ModelImage],
    pre_encoded: &HashMap<ContentKey, String>,
) -> Value {
    // Claude doesn't take empty results.
    let output = if output.trim().is_empty() {
        "(no output)"
    } else {
        output
    };
    if images.is_empty() {
        return json!({"type": "tool_result", "tool_use_id": call_id, "content": output});
    }
    // With pictures, the content is a list of blocks: the text, then each picture.
    let mut content = vec![json!({"type": "text", "text": output})];
    for image in images {
        let base64_len = image.data.len().div_ceil(3) * 4;
        if base64_len > CLAUDE_MAX_BASE64_BYTES {
            content.push(json!({
                "type": "text",
                "text": "[Image omitted: exceeds Claude's 5 MiB per-image base64 limit]"
            }));
            continue;
        }
        content.push(json!({"type": "image", "source": {
            "type": "base64",
            "media_type": image.mime,
            "data": encode_or_cached(&image.data, pre_encoded),
        }}));
    }
    json!({"type": "tool_result", "tool_use_id": call_id, "content": content})
}

/// A picture, and when it's uploaded, a copy in the code execution container so code can
/// open it, with a note saying what it's called there.
fn image_blocks(
    image: &ModelImage,
    uploaded: &HashMap<ContentKey, String>,
    code_execution: bool,
    pre_encoded: &HashMap<ContentKey, String>,
) -> Vec<Value> {
    let id = uploaded.get(&ContentKey::of(&image.data));
    let source = match id {
        Some(id) => json!({"type": "file", "file_id": id}),
        None => json!({
            "type": "base64",
            "media_type": image.mime,
            "data": encode_or_cached(&image.data, pre_encoded),
        }),
    };
    let mut blocks = vec![json!({"type": "image", "source": source})];
    if code_execution && id.is_some() {
        let note = format!(
            "[The picture above is copied into your code execution environment as {}]",
            image_name(image)
        );
        blocks.push(json!({"type": "text", "text": note}));
    }
    blocks
}

/// An attached file: a note naming it, the PDF itself so Claude can read it, and a copy in
/// the code execution container so code can open it.
fn file_blocks(
    file: &ModelFile,
    uploaded: &HashMap<ContentKey, String>,
    code_execution: bool,
    pre_encoded: &HashMap<ContentKey, String>,
) -> Vec<Value> {
    let id = uploaded.get(&ContentKey::of(&file.data));
    let pdf = file.mime == "application/pdf";
    let in_container = code_execution && id.is_some();
    let note = match (in_container, pdf) {
        (true, _) => format!(
            "[{} is attached, and copied into your code execution environment]",
            file.name
        ),
        (false, true) => format!("[{} is attached]", file.name),
        (false, false) => format!(
            "[{} is attached, but you can't open this kind of file here]",
            file.name
        ),
    };
    let mut blocks = vec![json!({"type": "text", "text": note})];
    if pdf {
        let source = match id {
            Some(id) => json!({"type": "file", "file_id": id}),
            None => json!({
                "type": "base64",
                "media_type": "application/pdf",
                "data": encode_or_cached(&file.data, pre_encoded),
            }),
        };
        blocks.push(json!({"type": "document", "source": source, "title": file.name}));
    }
    blocks
}

/// Blocks for a cached Files API upload resolved via [`Part::CachedUpload`].
fn cached_upload_blocks(
    key: ContentKey,
    mime: &str,
    name: &str,
    uploaded: &HashMap<ContentKey, String>,
    code_execution: bool,
) -> Vec<Value> {
    let id = uploaded.get(&key);
    if mime.starts_with("image/") {
        let Some(id) = id else {
            return vec![json!({
                "type": "text",
                "text": format!("[the picture {name}, which couldn't be loaded]")
            })];
        };
        let mut blocks = vec![json!({"type": "image", "source": {"type": "file", "file_id": id}})];
        if code_execution {
            let note = format!(
                "[The picture above is copied into your code execution environment as {name}]"
            );
            blocks.push(json!({"type": "text", "text": note}));
        }
        return blocks;
    }

    let pdf = mime == "application/pdf";
    let Some(id) = id else {
        let note = if pdf {
            format!("[the document {name}, which couldn't be loaded]")
        } else {
            format!("[{name} is attached, but you can't open this kind of file here]")
        };
        return vec![json!({"type": "text", "text": note})];
    };
    let note = match (code_execution, pdf) {
        (true, _) => {
            format!("[{name} is attached, and copied into your code execution environment]")
        }
        (false, true) => format!("[{name} is attached]"),
        (false, false) => {
            format!("[{name} is attached, but you can't open this kind of file here]")
        }
    };
    let mut blocks = vec![json!({"type": "text", "text": note})];
    if pdf {
        blocks.push(json!({
            "type": "document",
            "source": {"type": "file", "file_id": id},
            "title": name,
        }));
    }
    blocks
}

/// Claude copies a file into the code execution container only when the newest message
/// lists it in a `container_upload` block, and takes at most this many in one message.
const MAX_CONTAINER_UPLOADS: usize = 16;

/// Adds an uploaded file or picture to the ones for the container. One that's there
/// already moves to the end, as the newest.
fn remember<'a>(files: &mut Vec<&'a String>, id: Option<&'a String>) {
    let Some(id) = id else {
        return;
    };
    files.retain(|f| *f != id);
    files.push(id);
}

/// The `container_upload` blocks for a person's message: the newest
/// [`MAX_CONTAINER_UPLOADS`] files and pictures up to and including it, not only its own.
/// Claude only copies what the newest message lists, so a picture on an earlier message
/// (like the one being replied to) would otherwise never reach the container. Every
/// message lists them, not only the newest, so a message doesn't change when a newer one
/// comes after it, which keeps the prompt cache.
fn container_uploads(files: &[&String]) -> Vec<Value> {
    let mut blocks = Vec::new();
    let skip = files.len().saturating_sub(MAX_CONTAINER_UPLOADS);
    if skip > 0 {
        blocks.push(json!({"type": "text", "text": format!(
            "[Only the newest {MAX_CONTAINER_UPLOADS} files and pictures are copied into your code execution environment; {skip} older ones may be missing]"
        )}));
    }
    for id in &files[skip..] {
        blocks.push(json!({"type": "container_upload", "file_id": id}));
    }
    blocks
}

/// A request with at least this many of the bot's tools defers them (`defer_tools`):
/// most stay out of the prompt until Claude searches for them with `tool_search_tool_bm25`.
pub const DEFER_FROM: usize = 8;

/// Tools sent in full even when deferred loading is on (used often enough that
/// skipping the search round is worth the tokens).
const ALWAYS_LOADED: &[&str] = &["memory"];

/// Claude's built-in tools, then the bot's, always in the same order (they're part of the
/// cached prefix). The bot's `memory` tool is sent as a normal tool, not as Claude's own
/// memory tool: that one comes with Anthropic's instruction to log task progress in memory.
/// `max_searches` caps web searches per request (0 means no cap). When `defer_tools` is on
/// and there are at least [`DEFER_FROM`] custom tools, adds Anthropic's BM25 tool search
/// tool and marks every tool outside [`ALWAYS_LOADED`] with `defer_loading: true`.
pub fn tools(
    defs: &[ToolDef],
    web: bool,
    max_searches: u32,
    code_execution: bool,
    defer_tools: bool,
) -> Vec<Value> {
    let mut tools = Vec::new();
    if web {
        // Results her code already filtered stay out of the answer, so they aren't kept in
        // the history and sent again with every later message.
        let mut search = json!({
            "type": "web_search_20260318",
            "name": "web_search",
            "response_inclusion": "excluded",
        });
        if max_searches > 0 {
            // Past the cap, a search comes back as a `max_uses_exceeded` error and she
            // answers with what she found.
            search["max_uses"] = json!(max_searches);
        }
        tools.push(search);
        tools.push(json!({
            "type": "web_fetch_20260318",
            "name": "web_fetch",
            "response_inclusion": "excluded",
        }));
    }
    if code_execution {
        tools.push(json!({"type": "code_execution_20260521", "name": "code_execution"}));
    }
    let defer = defer_tools && defs.len() >= DEFER_FROM;
    if defer {
        tools.push(json!({
            "type": "tool_search_tool_bm25_20251119",
            "name": "tool_search_tool_bm25",
        }));
    }
    for def in defs {
        let mut tool = json!({
            "name": def.name,
            "description": def.description,
            "input_schema": def.parameters,
            // Arguments stream as they're written; [`super::collect`] checks they're JSON.
            "eager_input_streaming": true,
        });
        if defer && !ALWAYS_LOADED.contains(&def.name) {
            tool["defer_loading"] = json!(true);
        }
        tools.push(tool);
    }
    tools
}

/// A short fingerprint of the system prompt and tools as sent, to tell whether an earlier
/// answer was written with the same ones. FNV-1a, which gives the same result in every
/// version of the bot (Rust's own hasher doesn't promise that).
pub fn setup(system: &Value, tools: &Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in json!([system, tools]).to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The system prompt as one block, marked as the end of the part every request shares, for
/// the prompt cache. `ttl` is how long it stays cached: "5m" or "1h".
pub fn system(prompt: &str, ttl: &str) -> Vec<Value> {
    if prompt.trim().is_empty() {
        return Vec::new();
    }
    let cache = if ttl == "5m" {
        json!({"type": "ephemeral"})
    } else {
        json!({"type": "ephemeral", "ttl": ttl})
    };
    vec![json!({"type": "text", "text": prompt, "cache_control": cache})]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::ToolOutput;
    use crate::util::media::ModelImage;
    use std::sync::Arc;

    fn text(role: Role, text: &str) -> Turn {
        Turn {
            role,
            parts: vec![Part::Text(text.into())],
        }
    }

    #[test]
    fn earlier_answers_go_back_as_written() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig"});
        let answer = Turn {
            role: Role::Assistant,
            parts: vec![
                Part::Text("It's noon.".into()),
                Part::Native {
                    provider: "claude".into(),
                    model: "claude-opus-5-5".into(),
                    rounds: vec![
                        NativeRound {
                            output: json!([thinking, {"type": "tool_use", "id": "t1", "name": "get_current_time", "input": {}}]),
                            results: vec![ToolOutput {
                                call_id: "t1".into(),
                                output: "12:00".into(),
                                images: Vec::new(),
                                files: Vec::new(),
                            }],
                            ..NativeRound::default()
                        },
                        NativeRound {
                            output: json!([{"type": "text", "text": "It's noon."}]),
                            ..NativeRound::default()
                        },
                    ],
                },
            ],
        };
        let turns = vec![
            text(Role::User, "time?"),
            answer,
            text(Role::User, "thanks"),
        ];
        let messages = to_messages(&turns, "claude-opus-5-5", "s", &HashMap::new(), true);
        assert_eq!(
            messages,
            [
                json!({"role": "user", "content": [{"type": "text", "text": "time?"}]}),
                json!({"role": "assistant", "content": [thinking, {"type": "tool_use", "id": "t1", "name": "get_current_time", "input": {}}]}),
                json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "12:00"}]}),
                json!({"role": "assistant", "content": [{"type": "text", "text": "It's noon."}]}),
                json!({"role": "user", "content": [{"type": "text", "text": "thanks"}]}),
            ]
        );

        // Another model gets the text only.
        let messages = to_messages(&turns, "claude-sonnet-5-5", "s", &HashMap::new(), true);
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1],
            json!({"role": "assistant", "content": [{"type": "text", "text": "It's noon."}]})
        );
    }

    #[test]
    fn thinking_from_another_setup_is_left_out() {
        let answer = |thought: &str, setup: Option<&str>| Turn {
            role: Role::Assistant,
            parts: vec![Part::Native {
                provider: "claude".into(),
                model: "m".into(),
                rounds: vec![NativeRound {
                    output: json!([
                        {"type": "thinking", "thinking": "", "signature": thought},
                        {"type": "text", "text": "hi"}
                    ]),
                    setup: setup.map(str::to_string),
                    ..NativeRound::default()
                }],
            }],
        };
        let turns = vec![
            text(Role::User, "a"),
            answer("old", None),
            text(Role::User, "b"),
            answer("before the update", Some("v1")),
            text(Role::User, "c"),
            answer("after the update", Some("v2")),
            text(Role::User, "d"),
        ];
        let thoughts = |messages: Vec<Value>| -> Vec<String> {
            messages
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap().clone())
                .filter(|block| block["type"] == "thinking")
                .map(|block| block["signature"].as_str().unwrap().to_string())
                .collect()
        };
        // Everything up to the last answer written with another setup loses its thinking;
        // the text stays.
        let messages = to_messages(&turns, "m", "v2", &HashMap::new(), true);
        assert_eq!(messages.len(), 7);
        assert_eq!(
            messages[3]["content"],
            json!([{"type": "text", "text": "hi"}])
        );
        assert_eq!(thoughts(messages), ["after the update"]);
        // Answers saved before setups were recorded keep theirs.
        let messages = to_messages(&turns[..3], "m", "v2", &HashMap::new(), true);
        assert_eq!(thoughts(messages), ["old"]);
    }

    #[test]
    fn setup_changes_with_the_prompt_or_the_tools() {
        let tools = json!([{"name": "draw_picture"}]);
        let base = setup(&json!("prompt"), &tools);
        assert_eq!(base, setup(&json!("prompt"), &tools));
        assert_ne!(base, setup(&json!("prompt."), &tools));
        assert_ne!(base, setup(&json!("prompt"), &json!([])));
    }

    #[test]
    fn pictures_and_files_use_uploads_when_there_are_some() {
        let picture = ModelImage::new("image/png", vec![1]);
        let sheet = ModelFile {
            name: "sales.xlsx".into(),
            mime: "application/vnd.ms-excel".into(),
            data: Arc::new(vec![2]),
        };
        let pdf = ModelFile {
            name: "menu.pdf".into(),
            mime: "application/pdf".into(),
            data: Arc::new(vec![3]),
        };
        let turns = vec![Turn {
            role: Role::User,
            parts: vec![
                Part::Image(picture),
                Part::File(sheet),
                Part::File(pdf),
                Part::Text(String::new()),
            ],
        }];
        let uploaded = HashMap::from([
            (ContentKey::of(&[1]), "file_pic".to_string()),
            (ContentKey::of(&[2]), "file_sheet".to_string()),
        ]);
        let content = &to_messages(&turns, "m", "s", &uploaded, true)[0]["content"];
        assert_eq!(
            content,
            &json!([
                {"type": "image", "source": {"type": "file", "file_id": "file_pic"}},
                {"type": "text", "text": "[The picture above is copied into your code execution environment as image-040c5b8c.png]"},
                {"type": "text", "text": "[sales.xlsx is attached, and copied into your code execution environment]"},
                {"type": "text", "text": "[menu.pdf is attached]"},
                {"type": "document", "title": "menu.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": "Aw=="}},
                {"type": "container_upload", "file_id": "file_pic"},
                {"type": "container_upload", "file_id": "file_sheet"},
            ])
        );

        // Without code execution the spreadsheet can't be opened, and the picture is only
        // looked at.
        let content = &to_messages(&turns, "m", "s", &uploaded, false)[0]["content"];
        assert_eq!(
            content[1]["text"],
            "[sales.xlsx is attached, but you can't open this kind of file here]"
        );
        assert_eq!(content.as_array().unwrap().len(), 4);
    }

    #[test]
    fn every_message_lists_the_newest_files_for_the_container() {
        let picture = |byte: u8| Part::Image(ModelImage::new("image/png", vec![byte]));
        let uploads_in = |message: &Value| -> Vec<String> {
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "container_upload")
                .map(|b| b["file_id"].as_str().unwrap().to_string())
                .collect()
        };
        // Someone posts a picture, someone else replies about it, she answers, uses a
        // tool, and the picture is posted again.
        let turns = vec![
            Turn {
                role: Role::User,
                parts: vec![Part::Text("a board".into()), picture(1)],
            },
            text(Role::User, "parse that"),
            text(Role::Assistant, "Looking."),
            Turn {
                role: Role::User,
                parts: vec![Part::ToolResult {
                    call_id: "call_1".into(),
                    output: "done".into(),
                    images: Vec::new(),
                    files: Vec::new(),
                }],
            },
            Turn {
                role: Role::User,
                parts: vec![picture(2), picture(1)],
            },
        ];
        let uploaded: HashMap<ContentKey, String> = (1..=2)
            .map(|b| (ContentKey::of(&[b]), format!("file_{b}")))
            .collect();
        let messages = to_messages(&turns, "m", "s", &uploaded, true);
        assert_eq!(uploads_in(&messages[0]), ["file_1"]);
        // The reply lists the picture it's about, so it reaches the container.
        assert_eq!(uploads_in(&messages[1]), ["file_1"]);
        // Tool results list nothing; the same picture again counts as the newest.
        assert!(uploads_in(&messages[3]).is_empty());
        assert_eq!(uploads_in(&messages[4]), ["file_2", "file_1"]);
        // Without code execution, nothing is copied.
        let messages = to_messages(&turns, "m", "s", &uploaded, false);
        assert!(messages.iter().all(|m| uploads_in(m).is_empty()));

        // At most 16 in a message (Claude refuses more): the newest, and a note.
        let many: Vec<Part> = (1..=20).map(picture).collect();
        let uploaded: HashMap<ContentKey, String> = (1..=20)
            .map(|b| (ContentKey::of(&[b]), format!("file_{b}")))
            .collect();
        let turns = vec![Turn {
            role: Role::User,
            parts: many,
        }];
        let message = &to_messages(&turns, "m", "s", &uploaded, true)[0];
        let ids = uploads_in(message);
        assert_eq!(ids.len(), 16);
        assert_eq!((ids[0].as_str(), ids[15].as_str()), ("file_5", "file_20"));
        assert!(message["content"].as_array().unwrap().iter().any(|b| {
            b["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("[Only the newest 16"))
        }));
    }

    #[test]
    fn starts_with_the_user() {
        let turns = vec![
            text(Role::Assistant, "I said this on my own."),
            text(Role::User, "why?"),
        ];
        let messages = to_messages(&turns, "m", "s", &HashMap::new(), true);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
    }

    #[test]
    fn tool_results_can_carry_pictures() {
        let picture = ModelImage::new("image/png", vec![1]);
        assert_eq!(
            tool_result("t1", "Cherry's picture.", &[picture], &HashMap::new()),
            json!({"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "Cherry's picture."},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AQ=="}},
            ]})
        );
        assert_eq!(
            tool_result("t1", "", &[], &HashMap::new()),
            json!({"type": "tool_result", "tool_use_id": "t1", "content": "(no output)"})
        );

        // Oversized (> 5 MiB base64) tool-result images are safely omitted with a note.
        let oversized = ModelImage::new("image/png", vec![0u8; 4_000_000]);
        let guarded = tool_result("t2", "big", &[oversized], &HashMap::new());
        let blocks = guarded["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1]["type"], "text");
        assert!(blocks[1]["text"].as_str().unwrap().contains("omitted"));
    }

    fn def(name: &'static str) -> ToolDef {
        ToolDef {
            name,
            description: "Does things.",
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    #[test]
    fn built_in_tools_come_first() {
        let defs = [def("get_current_time"), def("memory")];
        let tools = tools(&defs, true, 5, true, true);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "web_search",
                "web_fetch",
                "code_execution",
                "get_current_time",
                "memory"
            ]
        );
        assert_eq!(tools[4]["eager_input_streaming"], true);
        assert_eq!(tools[3].get("defer_loading"), None);
        assert_eq!(tools[4].get("defer_loading"), None);
        assert_eq!(tools[0]["type"], "web_search_20260318");
        assert_eq!(tools[0]["max_uses"], 5);
        assert_eq!(tools[1]["response_inclusion"], "excluded");
        assert_eq!(tools[1].get("max_uses"), None);
        assert_eq!(
            super::tools(&defs, true, 0, true, true)[0].get("max_uses"),
            None
        );
        assert_eq!(super::tools(&defs, true, 5, false, true).len(), 4);
        // A job without the web or code gets only the bot's tools.
        assert_eq!(super::tools(&defs, false, 5, false, true).len(), 2);

        let blocks = system("Be nice.", "5m");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["cache_control"], json!({"type": "ephemeral"}));
        let blocks = system("Be nice.", "1h");
        assert_eq!(
            blocks[0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn large_tool_sets_use_bm25_search_and_defer_loading() {
        let defs = [
            def("memory"),
            def("reminders"),
            def("routines"),
            def("sandbox_run"),
            def("publish_page"),
            def("draw_picture"),
            def("simulate_physics"),
            def("get_current_time"),
        ];
        assert!(defs.len() >= DEFER_FROM);

        // With defer_tools = true, tool_search_tool_bm25 is added and everything except
        // `memory` is deferred.
        let deferred = tools(&defs, true, 5, true, true);
        assert_eq!(deferred[3]["type"], "tool_search_tool_bm25_20251119");
        assert_eq!(deferred[3]["name"], "tool_search_tool_bm25");
        let memory = deferred.iter().find(|t| t["name"] == "memory").unwrap();
        assert_eq!(memory.get("defer_loading"), None);
        for name in [
            "reminders",
            "routines",
            "sandbox_run",
            "publish_page",
            "draw_picture",
            "simulate_physics",
            "get_current_time",
        ] {
            let entry = deferred.iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(
                entry["defer_loading"], true,
                "{name} should have defer_loading: true"
            );
        }

        // With defer_tools = false, no search tool and no defer_loading flags.
        let eager = tools(&defs, true, 5, true, false);
        assert!(
            eager.iter().all(|t| t["name"] != "tool_search_tool_bm25"),
            "search tool must be absent when defer_tools is false"
        );
        assert!(
            eager.iter().all(|t| t.get("defer_loading").is_none()),
            "no tool should be deferred when defer_tools is false"
        );
    }

    #[test]
    fn audio_parts_are_skipped_safely() {
        let turns = vec![Turn {
            role: Role::User,
            parts: vec![
                Part::Text("[Voice message]".into()),
                Part::Audio(ModelFile {
                    name: "voice-message.ogg".into(),
                    mime: "audio/ogg".into(),
                    data: Arc::new(b"OggS".to_vec()),
                }),
            ],
        }];
        let messages = to_messages(&turns, "m", "s", &HashMap::new(), true);
        assert_eq!(
            messages,
            vec![json!({"role": "user", "content": [{"type": "text", "text": "[Voice message]"}]})]
        );
    }

    #[test]
    fn cached_upload_pdf_missing_id_emits_document_failure_note() {
        let missing_pdf = Turn {
            role: Role::User,
            parts: vec![Part::CachedUpload {
                key: [1u8; 32],
                url: "https://cdn.discordapp.com/attachments/1/2/spec.pdf".into(),
                mime: "application/pdf".into(),
                name: "spec.pdf".into(),
            }],
        };
        let messages = to_messages(&[missing_pdf], "m", "s", &HashMap::new(), false);
        assert_eq!(
            messages[0]["content"],
            json!([{"type": "text", "text": "[the document spec.pdf, which couldn't be loaded]"}])
        );
    }
}
