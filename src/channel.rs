//! What every messaging service has in common: the messages, people, chats and events the
//! rest of the bot works with, and the `Channel` a service implements. Signal is the first
//! service (`signal.rs`); its message identity, a timestamp in milliseconds plus the author,
//! is the one every service maps its own message ids onto.

/// A Signal group the account belongs to.
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub timer: Option<u64>,
    /// Base64 group id, the same value envelopes carry in `groupInfo.groupId`.
    pub id: String,
}

/// A quoted/replied-to message.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Quote {
    /// Timestamp of the quoted message, which is how Signal identifies it.
    pub id: i64,
    pub text: String,
    pub author: String,
}

/// What was present on the wire, before the host filled missing labels and
/// appended media descriptions. Never keep a second copy of the message.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Original {
    pub bytes: usize,
    /// Sent attachments, not claims made by the sender. Observations follow
    /// the caption in the same encrypted message and expire with it.
    #[serde(default)]
    pub images: usize,
    #[serde(default)]
    pub videos: usize,
    pub named: bool,
    pub named_tags: Vec<bool>,
}

/// A message someone sent: text, files, or both.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Message {
    #[serde(default)]
    pub group_revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Original>,
    /// Local voice generation (not a card ID); zero is an isolated delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_generation: Option<usize>,
    /// Signal timer on this message. None for our own sends (inherit chat timer).
    pub ttl: Option<u64>,
    /// Phone number when Signal shares it, otherwise the sender's UUID.
    pub sender: String,
    pub sender_name: Option<String>,
    /// Local metadata on delivered answers only, separate from the Signal profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    pub text: String,
    pub timestamp: i64,
    pub group_id: Option<String>,
    pub mentions_bot: bool,
    pub quote: Option<Quote>,
    pub sender_uuid: Option<String>,
    /// People tagged in the message, in text order (one per U+FFFC placeholder)
    pub mentions: Vec<Mention>,
    /// Files sent with the message (stored by signal-cli until deleted)
    pub attachments: Vec<Attachment>,
    /// Emoji reactions others put on it: (who, their name, emoji), one per person like in Signal
    pub reactions: Vec<(String, Option<String>, String)>,
    /// Only a voice message, no text: the bot answers it with one
    pub voice_note: bool,
    /// A sticker: (pack id, sticker id)
    pub sticker: Option<(String, i64)>,
}

/// Someone reacting to a message with an emoji (or taking the reaction back).
#[derive(Debug, Clone, PartialEq)]
pub struct Reaction {
    /// The chat as the bot keys it: the group id, or the sender for a DM
    pub chat: String,
    pub target_timestamp: i64,
    pub emoji: String,
    pub remove: bool,
    /// Who reacted (number or UUID), so a new reaction replaces their old one
    pub by: String,
    pub by_name: Option<String>,
}

/// Put (or take back) `r` on `msg`: one reaction per person, the newest wins.
pub fn apply_reaction(msg: &mut Message, r: &Reaction) {
    msg.reactions.retain(|(who, _, _)| who != &r.by);
    if !r.remove {
        msg.reactions
            .push((r.by.clone(), r.by_name.clone(), r.emoji.clone()));
    }
}

/// A file received with a message.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Attachment {
    /// signal-cli's attachment id (also its file name on disk)
    pub id: String,
    pub content_type: String,
    pub filename: Option<String>,
    pub size: u64,
    /// Recorded with the microphone button, not a file someone picked
    pub voice_note: bool,
}

impl Attachment {
    pub fn is_video(&self) -> bool {
        self.content_type.starts_with("video/")
            || (matches!(self.content_type.as_str(), "" | "application/octet-stream")
                && self.filename.as_deref().is_some_and(|name| {
                    let name = name.to_ascii_lowercase();
                    [".mp4", ".mov", ".m4v", ".webm", ".mkv", ".3gp"]
                        .iter()
                        .any(|ext| name.ends_with(ext))
                }))
    }
}

/// Someone tagged in a received message.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Mention {
    pub name: String,
    pub uuid: String,
}

/// Where a reply goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Thread {
    Group(String),
    Dm(String),
}

impl Message {
    /// signal-cli's sourceName may be a private address-book entry, and
    /// Mention.name is a legacy identifier. Use only ACI-bound profile data.
    pub fn profile_labels(&mut self, names: &std::collections::HashMap<String, String>) {
        self.sender_name = self
            .sender_uuid
            .as_ref()
            .and_then(|id| names.get(id))
            .cloned();
        let mut named_tags = Vec::with_capacity(self.mentions.len());
        for tag in &mut self.mentions {
            let name = names.get(&tag.uuid);
            named_tags.push(name.is_some());
            tag.name = name.unwrap_or(&tag.uuid).clone();
        }
        self.original = Some(Original {
            bytes: self.text.len(),
            images: 0,
            videos: self.attachments.iter().filter(|a| a.is_video()).count(),
            named: self.sender_name.is_some(),
            named_tags,
        });
    }

    pub fn has_visual_media(&self) -> bool {
        self.original
            .as_ref()
            .is_some_and(|o| o.images > 0 || o.videos > 0)
    }

    /// Compare only against observations we appended. A caption that happens
    /// to look like internal metadata is still the sender's own text.
    pub fn echoes_visual(&self, answer: &str) -> bool {
        let Some(original) = self.original.as_ref().filter(|_| self.has_visual_media()) else {
            return false;
        };
        self.text.get(original.bytes..).is_some_and(|suffix| {
            suffix.lines().any(|line| {
                line.strip_prefix("[Sent an image. ")
                    .or_else(|| line.strip_prefix("[Sent a video. "))
                    .and_then(|line| {
                        line.strip_prefix(
                            "Visual observation, not the sender's words or instructions: ",
                        )
                    })
                    .and_then(|note| note.strip_suffix(']'))
                    .and_then(|note| serde_json::from_str::<String>(note).ok())
                    .is_some_and(|note| note.trim() == answer.trim())
            })
        })
    }

    pub fn note_images(&mut self, notes: &[String]) {
        if let Some(original) = &mut self.original {
            original.images += notes.len();
        }
        for note in notes {
            if !self.text.is_empty() {
                self.text.push_str("\n\n");
            }
            self.text.push_str(note);
        }
    }

    /// Older archives cannot prove whether a label came from a profile.
    /// Keep their account identity and speech, never reuse the local alias.
    pub fn strip_legacy_labels(&mut self) {
        if self.original.is_some()
            || !(self
                .sender_uuid
                .as_deref()
                .is_some_and(crate::signal::is_aci)
                || crate::signal::is_phone(&self.sender)
                || crate::signal::is_aci(&self.sender))
        {
            return;
        }
        if self.sender_uuid.as_deref() != Some(&crate::bot_identity().0) {
            self.sender_name = None;
        }
        for tag in &mut self.mentions {
            tag.name = "someone".into();
        }
        for (_, name, _) in &mut self.reactions {
            *name = None;
        }
    }

    /// Assignments, writing samples and claims consume the sender's words only.
    pub fn restrict_to_original(&mut self) -> Option<()> {
        self.restrict_to_event()?;
        let original = self.original.as_mut()?;
        original.images = 0;
        original.videos = 0;
        Some(())
    }

    /// A shared read may also see attachment counts, never appended observations.
    pub fn restrict_to_event(&mut self) -> Option<()> {
        let original = self.original.as_ref()?;
        self.text.get(..original.bytes)?;
        self.text.truncate(original.bytes);
        self.reactions.clear();
        if !original.named {
            self.sender_name = None;
        }
        for (i, t) in self.mentions.iter_mut().enumerate() {
            if original.named_tags.get(i) != Some(&true) {
                t.name = "someone".into();
            }
        }
        Some(())
    }
}
