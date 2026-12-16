//! A bot reply that may span several Discord messages and changes over time, like a chat
//! answer streaming in.
//!
//! [`LiveReply::show`] takes the full list of parts each time (from
//! [`split_message`](super::split::split_message)) and makes Discord match it: it edits the
//! parts whose text changed, sends the new ones, and deletes the ones that are no longer
//! needed. Parts that didn't change cost no API call.

use twilight_model::channel::message::component::Component;

use super::discord::{
    ChannelId, Draft, Http, Message, MessageId, buttons, error_code, link_button, ping_replied,
};

/// Base URL prefix matched when attaching `Open Page` link buttons to finished answers.
const PAGES_URL_PREFIX: &str = "https://pages.kirei.moe/p/";
/// Discord fits at most 5 buttons in one action row.
const MAX_PAGE_LINK_BUTTONS: usize = 5;

/// What has to happen to Discord message `n` to show the new parts.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    Edit(usize),
    Send(usize),
    Delete(usize),
}

/// The changes that turn the `shown` parts into the `wanted` ones, in the order to apply them.
fn changes(shown: &[String], wanted: &[String]) -> Vec<Change> {
    let mut changes = Vec::new();
    for (n, text) in wanted.iter().enumerate() {
        match shown.get(n) {
            Some(old) if old == text => {}
            Some(_) => changes.push(Change::Edit(n)),
            None => changes.push(Change::Send(n)),
        }
    }
    // Delete from the end, so the message numbers that are left stay valid.
    for n in (wanted.len()..shown.len()).rev() {
        changes.push(Change::Delete(n));
    }
    changes
}

pub struct LiveReply {
    channel: ChannelId,
    /// The message the first part replies to.
    reply_to: Option<MessageId>,
    /// The messages sent so far and the text each one shows.
    sent: Vec<(MessageId, String)>,
    /// Set by [`LiveReply::resume`]: the next edits also remove the old messages' files.
    clear_files: bool,
}

impl LiveReply {
    pub fn new(channel: ChannelId, reply_to: Option<MessageId>) -> LiveReply {
        LiveReply {
            channel,
            reply_to,
            sent: Vec::new(),
            clear_files: false,
        }
    }

    /// Takes over messages that were already sent, for example to show a regenerated answer
    /// in place of the old one. The next [`LiveReply::show`] edits every message and removes
    /// their files.
    pub fn resume(
        channel: ChannelId,
        reply_to: Option<MessageId>,
        messages: &[MessageId],
    ) -> LiveReply {
        LiveReply {
            channel,
            reply_to,
            // An impossible text, so every message counts as changed.
            sent: messages.iter().map(|id| (*id, "\0".to_string())).collect(),
            clear_files: true,
        }
    }

    /// Clears tracked Discord message IDs so a subsequent [`LiveReply::show`] sends fresh
    /// messages instead of trying to edit a deleted (`10008`) message.
    pub fn reset(&mut self) {
        self.sent.clear();
        self.clear_files = false;
    }

    /// Updates Discord to show `parts`, one message each. Each part must fit in a message.
    pub async fn show(&mut self, http: &Http, parts: &[String]) -> anyhow::Result<()> {
        let shown: Vec<String> = self.sent.iter().map(|(_, text)| text.clone()).collect();
        for change in changes(&shown, parts) {
            match change {
                Change::Edit(n) => {
                    let mut edit = Draft::new()
                        .content(&parts[n])
                        .allowed_mentions(ping_replied());
                    if self.clear_files {
                        edit = edit.remove_all_files().components(Vec::new());
                    }
                    edit.edit(http, self.channel, self.sent[n].0).await?;
                    self.sent[n].1 = parts[n].clone();
                }
                Change::Send(n) => {
                    let mut message = Draft::new()
                        .content(&parts[n])
                        .allowed_mentions(ping_replied())
                        // Links in answers would otherwise each get a big preview.
                        .suppress_embeds();
                    if let (0, Some(reply_to)) = (n, self.reply_to) {
                        message = message.reply_to(reply_to);
                    }
                    let sent = message.send(http, self.channel).await?;
                    self.sent.push((sent.id, parts[n].clone()));
                }
                Change::Delete(n) => {
                    if let Err(err) = http.delete_message(self.channel, self.sent[n].0).await {
                        let err: anyhow::Error = err.into();
                        if !is_already_deleted(&err) {
                            return Err(err);
                        }
                    }
                    self.sent.pop();
                }
            }
        }
        self.clear_files = false;
        Ok(())
    }

    /// Adds files to the last message. Returns the message, whose attachments now have
    /// Discord links.
    pub async fn attach(
        &mut self,
        http: &Http,
        files: Vec<(String, Vec<u8>)>,
    ) -> anyhow::Result<Message> {
        let (id, _) = self
            .sent
            .last()
            .ok_or_else(|| anyhow::anyhow!("nothing was sent yet"))?;
        let mut edit = Draft::new();
        for (name, data) in files {
            edit = edit.file(name, data);
        }
        edit.edit(http, self.channel, *id).await
    }

    /// Sets optional message components (such as `Open Page` link buttons) on the last
    /// message of the reply. Pass an empty `Vec` to clear existing components.
    pub async fn set_components(
        &mut self,
        http: &Http,
        components: Vec<Component>,
    ) -> anyhow::Result<()> {
        let (id, _) = self
            .sent
            .last()
            .ok_or_else(|| anyhow::anyhow!("nothing was sent yet"))?;
        Draft::new()
            .components(components)
            .edit(http, self.channel, *id)
            .await?;
        Ok(())
    }

    /// The Discord messages that make up the reply, in order.
    pub fn message_ids(&self) -> Vec<MessageId> {
        self.sent.iter().map(|(id, _)| *id).collect()
    }
}

/// Extracts unique `https://pages.kirei.moe/p/<id>/` page URLs from `text` in order of
/// appearance (up to [`MAX_PAGE_LINK_BUTTONS`]).
pub fn extract_page_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(PAGES_URL_PREFIX) {
        let after = &rest[pos + PAGES_URL_PREFIX.len()..];
        let id_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        let id = &after[..id_len];
        if !id.is_empty() {
            let canonical = format!("{PAGES_URL_PREFIX}{id}/");
            if !urls.contains(&canonical) {
                urls.push(canonical);
                if urls.len() >= MAX_PAGE_LINK_BUTTONS {
                    break;
                }
            }
        }
        rest = &after[id_len..];
    }
    urls
}

/// Builds an action row of `Open Page` link buttons for any `https://pages.kirei.moe/p/<id>/`
/// URLs present in a finished answer, or an empty `Vec` when none are found.
pub fn page_link_buttons(text: &str) -> Vec<Component> {
    let urls = extract_page_urls(text);
    if urls.is_empty() {
        return Vec::new();
    }
    let single = urls.len() == 1;
    let row = urls.into_iter().enumerate().map(|(i, url)| {
        let label = if single {
            "Open Page".to_string()
        } else {
            format!("Open Page {}", i + 1)
        };
        link_button(url, label)
    });
    vec![buttons(row)]
}

/// Discord `10008 Unknown Message`: the message was already deleted by someone else.
pub fn is_already_deleted(err: &anyhow::Error) -> bool {
    error_code(err) == Some(10008)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_changed_parts_are_touched() {
        let shown = texts(&["a", "b"]);
        assert_eq!(changes(&shown, &texts(&["a", "b"])), []);
        assert_eq!(
            changes(&shown, &texts(&["a", "b2", "c"])),
            [Change::Edit(1), Change::Send(2)]
        );
        assert_eq!(changes(&[], &texts(&["a"])), [Change::Send(0)]);
    }

    #[test]
    fn extra_parts_are_deleted_from_the_end() {
        let shown = texts(&["a", "b", "c"]);
        assert_eq!(
            changes(&shown, &texts(&["a2"])),
            [Change::Edit(0), Change::Delete(2), Change::Delete(1)]
        );
    }

    #[test]
    fn unknown_message_code_is_treated_as_already_deleted() {
        assert!(!is_already_deleted(&anyhow::anyhow!("network timeout")));
    }

    #[test]
    fn reset_clears_sent_messages_so_next_show_sends_fresh() {
        let mut reply = LiveReply::resume(
            ChannelId::new(1),
            Some(MessageId::new(2)),
            &[MessageId::new(10), MessageId::new(11)],
        );
        assert_eq!(
            reply.message_ids(),
            vec![MessageId::new(10), MessageId::new(11)]
        );
        assert!(reply.clear_files);

        reply.reset();
        assert!(reply.message_ids().is_empty());
        assert!(!reply.clear_files);

        let shown: Vec<String> = reply.sent.iter().map(|(_, text)| text.clone()).collect();
        assert_eq!(
            changes(&shown, &texts(&["part 1", "part 2"])),
            [Change::Send(0), Change::Send(1)]
        );
    }

    #[test]
    fn extracts_deduplicated_page_urls_and_builds_link_buttons() {
        assert!(page_link_buttons("Just a normal answer with https://example.com").is_empty());

        let single = "Built your chart: [Open](https://pages.kirei.moe/p/sales-a1b2c3d4/).";
        let rows = page_link_buttons(single);
        assert_eq!(rows.len(), 1);
        let Component::ActionRow(row) = &rows[0] else {
            panic!("expected action row");
        };
        assert_eq!(row.components.len(), 1);
        let Component::Button(btn) = &row.components[0] else {
            panic!("expected button");
        };
        assert_eq!(btn.label.as_deref(), Some("Open Page"));
        assert_eq!(
            btn.url.as_deref(),
            Some("https://pages.kirei.moe/p/sales-a1b2c3d4/")
        );

        // Deduplicates duplicate/subpath links and caps at 5 buttons.
        let many = "\
            https://pages.kirei.moe/p/one-1/ \
            <https://pages.kirei.moe/p/one-1/index.html> \
            https://pages.kirei.moe/p/two-2 \
            https://pages.kirei.moe/p/three-3/ \
            https://pages.kirei.moe/p/four-4/ \
            https://pages.kirei.moe/p/five-5/ \
            https://pages.kirei.moe/p/six-6/";
        let urls = extract_page_urls(many);
        assert_eq!(
            urls,
            vec![
                "https://pages.kirei.moe/p/one-1/",
                "https://pages.kirei.moe/p/two-2/",
                "https://pages.kirei.moe/p/three-3/",
                "https://pages.kirei.moe/p/four-4/",
                "https://pages.kirei.moe/p/five-5/",
            ]
        );
        let rows = page_link_buttons(many);
        let Component::ActionRow(row) = &rows[0] else {
            panic!("expected action row");
        };
        assert_eq!(row.components.len(), 5);
        let Component::Button(first) = &row.components[0] else {
            panic!("expected button");
        };
        let Component::Button(second) = &row.components[1] else {
            panic!("expected button");
        };
        assert_eq!(first.label.as_deref(), Some("Open Page 1"));
        assert_eq!(second.label.as_deref(), Some("Open Page 2"));
    }
}
