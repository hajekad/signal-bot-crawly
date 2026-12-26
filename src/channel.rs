//! What every messaging service has in common: the messages, people, chats and events the
//! rest of the bot works with, and the `Channel` a service implements. Signal is the first
//! service (`signal.rs`); its message identity, a timestamp in milliseconds plus the author,
//! is the one every service maps its own message ids onto.

pub mod format;

/// A group the account belongs to.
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
    /// Local delivery provenance; older records and incoming posts are ordinary conversation.
    #[serde(default)]
    pub transcript: Transcript,
    #[serde(default)]
    pub group_revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Original>,
    /// Local voice generation (not a card ID); zero is an isolated delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_generation: Option<usize>,
    /// Signal timer on this message. None for our own sends (inherit chat timer).
    pub ttl: Option<u64>,
    /// Channel sender ID (phone number or UUID on Signal, prefixed ID on Telegram).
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
    /// Verified wire mentions, in text order (one per U+FFFC placeholder).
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

impl Message {
    pub fn is_notice(&self) -> bool {
        self.transcript == Transcript::Notice
    }

    /// Only the first *wire* tag at the start is an address cue. A mention
    /// in the sentence can just be who the speaker is talking about.
    pub fn opening_tag(&self) -> Option<&Mention> {
        command_trim(&self.text).strip_prefix('\u{fffc}')?;
        self.mentions.first()
    }

    /// A tag anywhere or a swipe can invite a conversational response. It
    /// cannot redirect someone else's command to this account.
    pub fn command_for_us(&self) -> bool {
        self.group_id.is_none()
            || self.mentions_bot
                && (!command_trim(&self.text).starts_with('\u{fffc}')
                    || self
                        .opening_tag()
                        .is_some_and(|t| t.uuid == crate::bot_identity().0))
    }

    pub fn resets_chat(&self) -> bool {
        self.command_for_us()
            && matches!(
                crate::extract_command(&self.text, &self.quote),
                crate::Command::Reset
            )
    }
}

/// Ignore presentation marks around a command, never inside a word. Tag
/// offsets are always verified first, against the untouched wire text.
pub(crate) fn command_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
            )
    })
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

impl Thread {
    pub fn of(id: &str) -> Self {
        if crate::signal::is_phone(id)
            || crate::signal::is_aci(id)
            || crate::telegram::chat_id(id).is_some_and(|n| n > 0)
        {
            Self::Dm(id.to_owned())
        } else {
            Self::Group(id.to_owned())
        }
    }
}

impl Message {
    /// Fixture for an inbound text with a verified caption boundary.
    #[cfg(test)]
    pub fn authored(mut self) -> Self {
        self.original = Some(Original {
            bytes: self.text.len(),
            images: 0,
            videos: 0,
            named: self.sender_name.is_some(),
            named_tags: vec![true; self.mentions.len()],
        });
        self
    }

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
                    .is_some_and(|note| {
                        note.trim() == answer.trim()
                            || crate::novelty::shares_passage(answer, &note)
                    })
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

/// A group someone was proven to be in, and the membership revisions that proof covers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SharedGroup {
    pub id: String,
    pub name: String,
    pub window: (u32, u32),
}

impl SharedGroup {
    pub fn covers(&self, current: Option<(u32, u32)>) -> bool {
        current.is_some_and(|(start, end)| start == self.window.0 && end >= self.window.1)
    }
}

/// What someone's typing indicator did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TypingAction {
    Started,
    Stopped,
    /// They sent a message, which ends typing
    Sent,
}

/// Someone else's typing indicator in a chat.
#[derive(Debug, Clone, PartialEq)]
pub struct TypingEvent {
    pub chat: String,
    pub who: String,
    pub action: TypingAction,
}

/// One thing a service received, in the order it arrived.
pub enum Inbound {
    Typing(TypingEvent),
    /// A file the service stored, deleted once the round is handled
    File(String),
    Message(Box<Message>),
    Reaction(Reaction),
    /// An edit, a deletion or a timer change, for the chat it happened in
    Change(String, crate::retention::Change),
}

/// What a service can do. Features that need a missing ability stay off for its chats.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Capabilities {
    /// Resolve other members' tags and render native mentions in outgoing messages.
    pub member_tags: bool,
    /// Emoji reactions, sent and received
    pub reactions: bool,
    /// Typing indicators and read receipts
    pub presence: bool,
    /// Native images and file delivery
    pub media: bool,
    /// Voice messages, sent and received
    pub voice_notes: bool,
    pub stickers: bool,
    /// Disappearing-message timers that saved history must follow
    pub timers: bool,
    /// Proof of when someone was in a group: the relay and cross-chat mimic need it
    pub membership_history: bool,
    /// Voice and video calls
    pub calls: bool,
}

/// Notices are graph evidence, not examples of conversational speech.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Transcript {
    #[default]
    Conversation,
    Notice,
}

/// One messaging service. Chat ids are the service's own; message identity is a millisecond
/// timestamp plus the author, which each service maps its message ids onto.
pub trait Channel: Send + Sync {
    /// Short name for logs and prefixed ids ("signal", "tg", ...)
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;

    // ── Receiving ──
    /// What arrived next, or None once nothing did. With `wait`, waits up to one loop tick.
    /// `own_ids` are the bot's own ids, whose messages are not events.
    fn receive(&self, own_ids: &[&str], wait: bool) -> Result<Option<Vec<Inbound>>, String>;

    // ── Chats and people ──
    /// The bot's own id on this service, when the service can tell it
    fn own_id(&self, account: &str) -> Option<String>;
    /// Who a DM chat goes to (the chat id itself on most services)
    fn recipient<'a>(&self, chat: &'a str) -> &'a str {
        chat
    }
    /// The chat id a DM from this sender is kept under
    fn dm_chat(&self, sender: &str, account: Option<&str>) -> String {
        account.unwrap_or(sender).to_string()
    }
    /// Whether `author` is the other person of DM `chat`
    fn dm_owns(&self, chat: &str, author: &str) -> bool {
        chat == author
    }
    fn list_groups(&self) -> Result<Vec<Group>, String>;
    /// Membership revisions `(joined, now)` of `who` in `group`, when the service proves them
    fn membership(&self, _group: &str, _who: &str) -> Option<(u32, u32)> {
        None
    }
    /// Profile names by person id, from the service's profiles only (no address books)
    fn contact_names(&self) -> std::collections::HashMap<String, String> {
        Default::default()
    }
    fn profile_details(&self, _person: &str) -> Vec<(&'static str, String)> {
        Vec::new()
    }
    /// The handle used to address commands may differ from the display name.
    fn command_name<'a>(&'a self, display: &'a str) -> &'a str {
        display
    }
    fn own_profile_name(&self, _me: &str, _id: &str) -> Option<String> {
        None
    }
    fn group_details(&self, _group: &str) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    // ── Sending ──
    /// All text sends accept the same lightweight Markdown. Each transport
    /// encodes format::FormattedText in native styles, never a provider parse mode.
    fn send_text_when(
        &self,
        to: &str,
        markdown: &str,
        transcript: Transcript,
        live: &dyn Fn() -> bool,
    ) -> Result<(), String>;

    fn send_message(&self, to: &str, markdown: &str) -> Result<(), String> {
        self.send_message_when(to, markdown, &|| true)
    }
    fn send_message_when(
        &self,
        to: &str,
        markdown: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        self.send_text_when(to, markdown, Transcript::Conversation, live)
    }
    /// Retain the delivery address but label this output as operational evidence.
    fn send_notice(&self, to: &str, markdown: &str) -> Result<(), String> {
        self.send_notice_when(to, markdown, &|| true)
    }
    fn send_notice_when(
        &self,
        to: &str,
        markdown: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let result = self.send_text_when(to, markdown, Transcript::Notice, live);
        crate::trace::event!("notice.result", "ok":result.is_ok(), "bytes":markdown.len());
        result
    }
    /// A review must not change who gets tagged. Channels with native member
    /// tags must compare the resolved mentions before accepting a revision.
    fn preserves_mentions(
        &self,
        _original: &str,
        _revision: &str,
        _people: &[(String, String)],
    ) -> bool {
        !self.capabilities().member_tags
    }
    /// Resolve `people` (name, id) to native mentions where supported.
    fn send_message_tagging(
        &self,
        to: &str,
        markdown: &str,
        people: &[(String, String)],
        until: i64,
    ) -> Result<(), String>;
    fn send_draft(
        &self,
        to: &str,
        markdown: &str,
        people: &[(String, String)],
        reply_to: Option<&Message>,
        until: i64,
    ) -> Result<(), String>;
    #[allow(clippy::too_many_arguments)]
    fn send_report(
        &self,
        _group: &str,
        _text: &str,
        _source: &Message,
        _character: Option<&str>,
        _recipient: &str,
        _live: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn send_image(
        &self,
        _job: &crate::agent::Job,
        _caption: &str,
        _png: &[u8],
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn send_images(
        &self,
        _job: &crate::agent::Job,
        _caption: &str,
        _images: &[(String, Vec<u8>)],
        _transcript: Transcript,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn send_files(
        &self,
        _job: &crate::agent::Job,
        _caption: &str,
        _files: &[(String, &str, Vec<u8>)],
        _transcript: Transcript,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn send_voice_note(
        &self,
        _to: &str,
        _aac: &[u8],
        _spoken: &str,
        _reply_to: Option<&Message>,
        _until: i64,
        _draft: bool,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn send_reaction(
        &self,
        _to: &str,
        _emoji: &str,
        _target: &Message,
        _until: i64,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }
    fn typing(&self, _to: &str, _stop: bool) {}
    fn read_receipt(&self, _sender: &str, _timestamp: i64) {}
    fn set_avatar(
        &self,
        _job: &crate::agent::Job,
        _source: &crate::agent::Job,
        _data: &str,
    ) -> Result<(), String> {
        Err("Unsupported by this channel".into())
    }

    // ── Media ──
    fn download_attachment(&self, _id: &str, _from: &str) -> Result<Vec<u8>, String> {
        Err("Attachments unsupported".into())
    }
    /// Forget a received file wherever the service keeps it
    fn delete_attachment(&self, _dir: &str, _id: &str) {}
    /// Delete received files older than `max_age`; how many were removed
    fn purge_attachments(&self, _dir: &str, _max_age: std::time::Duration) -> usize {
        0
    }
    fn sticker(&self, _pack: &str, _id: i64) -> Result<Vec<u8>, String> {
        Err("stickers aren't supported here".to_string())
    }
    fn avatar(&self, _person: Option<&str>, _group: Option<&str>) -> Result<Vec<u8>, String> {
        Err("profile pictures aren't supported here".to_string())
    }

    // ── Delivery state ──
    /// A deletion for one of `chats` arrived but isn't applied yet: hold sends until it is
    fn pending_withdrawal(&self, _chats: &[&str]) -> bool {
        false
    }
    fn applied_withdrawals(&self) {}
    /// Drain delivered messages and notices for the archive, with display text, not markup.
    fn take_sent(&self) -> Vec<(String, Message)> {
        Vec::new()
    }
    /// A deletion arrived anywhere and isn't applied yet
    fn any_pending_withdrawal(&self) -> bool {
        false
    }
    /// Whether `id` is a verified account id, which person-addressed features require.
    /// Unknown formats are not, so those features stay off.
    fn is_account_id(&self, _id: &str) -> bool {
        false
    }
    /// A scheduled summary to a group, only while `until` hasn't passed
    fn send_digest(&self, group: &str, text: &str, _until: i64) -> Result<(), String> {
        self.send_message(group, text)
    }
    /// A draft visible to `who` in DM `chat`, covering what they share in `groups`
    fn send_shared_draft(
        &self,
        _chat: &str,
        _who: &str,
        _body: &str,
        _groups: &[SharedGroup],
        _until: i64,
    ) -> Result<(), String> {
        Err("shared drafts aren't supported here".to_string())
    }
    /// A DM to `to` kept apart from their ordinary DM history; its timestamp when sent
    fn isolated_dm(
        &self,
        _to: &str,
        _body: &str,
        _group: Option<&str>,
        _until: i64,
    ) -> Option<i64> {
        None
    }
    /// `text` with the service's ids replaced, safe for logs
    fn redact_ids(&self, text: &str) -> String {
        text.to_string()
    }
}

static ACTIVE: std::sync::OnceLock<Box<dyn Channel>> = std::sync::OnceLock::new();

/// Pick the service this process runs on, once, at startup.
pub fn install(channel: Box<dyn Channel>) {
    if ACTIVE.set(channel).is_err() {
        eprintln!("A channel is already installed");
    }
}

/// The service this process runs on: Signal unless another was installed.
pub fn active() -> &'static dyn Channel {
    ACTIVE
        .get()
        .map(|c| c.as_ref())
        .unwrap_or(&crate::signal::SIGNAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The least a service must implement: everything optional keeps its default.
    struct Minimal;
    impl Channel for Minimal {
        fn name(&self) -> &'static str {
            "minimal"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        fn own_id(&self, _: &str) -> Option<String> {
            None
        }
        fn receive(&self, _: &[&str], _: bool) -> Result<Option<Vec<Inbound>>, String> {
            Ok(None)
        }
        fn list_groups(&self) -> Result<Vec<Group>, String> {
            Ok(Vec::new())
        }
        fn send_text_when(
            &self,
            _: &str,
            _: &str,
            _: Transcript,
            live: &dyn Fn() -> bool,
        ) -> Result<(), String> {
            live().then_some(()).ok_or_else(|| "stale".to_string())
        }
        fn send_message_tagging(
            &self,
            _: &str,
            _: &str,
            _: &[(String, String)],
            _: i64,
        ) -> Result<(), String> {
            Ok(())
        }
        fn send_draft(
            &self,
            _: &str,
            _: &str,
            _: &[(String, String)],
            _: Option<&Message>,
            _: i64,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn defaults_keep_privacy_features_off() {
        let c = Minimal;
        // No proof of membership: the relay and cross-chat mimic stay off for its chats
        assert_eq!(c.membership("group", "someone"), None);
        assert!(c.contact_names().is_empty());
        assert!(c.profile_details("someone").is_empty());
        assert!(!c.pending_withdrawal(&["chat"]));
        assert!(c.take_sent().is_empty());
        assert_eq!(c.recipient("chat-1"), "chat-1");
        assert_eq!(c.dm_chat("sender", None), "sender");
        assert!(c.dm_owns("sender", "sender") && !c.dm_owns("sender", "other"));
        assert!(c.sticker("pack", 1).is_err() && c.avatar(Some("p"), None).is_err());
        assert_eq!(c.capabilities(), Capabilities::default());
        assert!(c.send_message_when("chat", "hi", &|| false).is_err());
    }

    #[test]
    fn signal_is_the_default_service_with_every_capability() {
        assert_eq!(active().name(), "signal");
        let caps = active().capabilities();
        assert!(
            caps.media && caps.calls && caps.membership_history && caps.timers && caps.reactions
        );
    }
}
