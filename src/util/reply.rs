//! A bot reply that may span several Discord messages and changes over time, like a chat
//! answer streaming in.
//!
//! [`LiveReply::show`] takes the full list of parts each time (from
//! [`split_message`](super::split::split_message)) and makes Discord match it: it edits the
//! parts whose text changed, sends the new ones, and deletes the ones that are no longer
//! needed. Parts that didn't change cost no API call.

use super::discord::{ChannelId, Draft, Http, Message, MessageId, error_code, ping_replied};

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
                        edit = edit.remove_all_files();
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

    /// The Discord messages that make up the reply, in order.
    pub fn message_ids(&self) -> Vec<MessageId> {
        self.sent.iter().map(|(id, _)| *id).collect()
    }
}

/// Discord `10008 Unknown Message`: the message was already deleted by someone else.
fn is_already_deleted(err: &anyhow::Error) -> bool {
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
}
