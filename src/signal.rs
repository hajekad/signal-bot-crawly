//! Signal over a signal-cli daemon: envelope parsing and the calls the bot makes.

use crate::rpc::{Endpoint, Event, Rpc};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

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

impl Message {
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

/// A reaction somebody else made, or None for anything else.
pub fn parse_reaction(env: &Value, own_ids: &[&str]) -> Option<Reaction> {
    let dm = &env["dataMessage"];
    let r = &dm["reaction"];
    if !r.is_object() {
        return None;
    }
    let by = account_key(&first_str(env, &["sourceUuid", "sourceNumber", "source"])?);
    let own = |id: &str| {
        own_ids
            .iter()
            .any(|o| !o.is_empty() && o.eq_ignore_ascii_case(id))
    };
    if ["sourceUuid", "sourceNumber", "source"]
        .iter()
        .filter_map(|k| env[*k].as_str())
        .any(own)
    {
        return None;
    }
    let emoji = first_str(r, &["emoji"])?;
    let (sender, aci, group) = source(env, dm)?;
    Some(Reaction {
        chat: group.unwrap_or_else(|| dm_chat(&sender, aci.as_deref())),
        target_timestamp: r["targetSentTimestamp"].as_i64()?,
        emoji,
        remove: r["isRemove"].as_bool().unwrap_or(false),
        by,
        by_name: first_str(env, &["sourceName"]),
    })
}

/// Put (or take back) `r` on `msg`: one reaction per person, the newest wins.
pub fn apply_reaction(msg: &mut Message, r: &Reaction) {
    msg.reactions.retain(|(who, _, _)| who != &r.by);
    if !r.remove {
        msg.reactions
            .push((r.by.clone(), r.by_name.clone(), r.emoji.clone()));
    }
}

/// React to `target` in chat `to` with `emoji`.
pub fn send_reaction(to: &str, emoji: &str, target: &Message, until: i64) -> Result<(), String> {
    let author = target
        .sender_uuid
        .clone()
        .unwrap_or_else(|| target.sender.clone());
    let params = self::target(
        to,
        json!({
            "emoji": emoji,
            "targetAuthor": author,
            "targetTimestamp": target.timestamp,
        }),
    );
    disclose_when("sendReaction", params, &[to], Some(to), || {
        crate::retention::now() < until
    })
    .map(|_| ())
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
            || !(self.sender_uuid.as_deref().is_some_and(is_aci)
                || is_phone(&self.sender)
                || is_aci(&self.sender))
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

/// New DMs are keyed by Signal account. Reuse an old phone-keyed store
/// only for the single ACI that authored its retained inbound messages.
/// A different account acquiring that number cannot inherit the chat.
#[derive(Default)]
struct DmBindings {
    chats: std::collections::HashMap<String, String>,
    recipients: std::collections::HashMap<String, String>,
}

impl DmBindings {
    fn from_history(archive: &crate::graph::Archive, bot: &str) -> Self {
        let mut keys = Self::default();
        for (chat, g) in &archive.chats {
            if !is_phone(chat) {
                continue;
            }
            // After a number change or hiding a number, the sender field can
            // differ from the storage key. Check every non-bot record.
            let mut authors = g
                .nodes
                .values()
                .filter(|m| {
                    bot.is_empty() || m.sender != bot || m.sender_uuid.as_deref() != Some(bot)
                })
                .map(|m| m.sender_uuid.as_deref().unwrap_or_default());
            let Some(aci) = authors.next() else { continue };
            if !is_aci(aci)
                || aci == bot
                || archive.chats.contains_key(aci)
                || g.nodes.values().any(|m| m.group_id.is_some())
                || !authors.all(|a| a == aci)
            {
                continue;
            }
            // Never choose between multiple historical stores for one ACI.
            keys.chats
                .entry(aci.to_owned())
                .and_modify(String::clear)
                .or_insert_with(|| chat.clone());
        }
        keys.chats.retain(|_, chat| !chat.is_empty());
        keys.recipients = keys
            .chats
            .iter()
            .map(|(id, chat)| (chat.clone(), id.clone()))
            .collect();
        keys
    }

    fn chat(&self, sender: &str, aci: Option<&str>) -> String {
        let id = aci.filter(|id| is_aci(id)).unwrap_or(sender);
        self.chats.get(id).cloned().unwrap_or_else(|| id.into())
    }

    fn recipient<'a>(&'a self, chat: &'a str) -> &'a str {
        self.recipients.get(chat).map_or(chat, String::as_str)
    }
}

static LEGACY_DMS: OnceLock<DmBindings> = OnceLock::new();

pub fn bind_dm_history(archive: &crate::graph::Archive) {
    let _ = LEGACY_DMS.set(DmBindings::from_history(archive, &crate::bot_identity().0));
}

pub fn dm_chat(sender: &str, aci: Option<&str>) -> String {
    let id = aci
        .or_else(|| is_aci(sender).then_some(sender))
        .map(account_key);
    match LEGACY_DMS.get() {
        Some(keys) => keys.chat(sender, id.as_deref()),
        None => id.filter(|id| is_aci(id)).unwrap_or_else(|| sender.into()),
    }
}

pub fn recipient(chat: &str) -> &str {
    LEGACY_DMS.get().map_or(chat, |keys| keys.recipient(chat))
}

pub fn dm_owns(chat: &str, author: &str) -> bool {
    // At startup a legacy store must first be read in order to assess
    // whether *all* its retained inbound senders agree. Once bound, a
    // phone key alone can never accept a new message.
    if is_phone(chat) && LEGACY_DMS.get().is_none() {
        return true;
    }
    let owner = recipient(chat);
    is_aci(owner) && (author == owner || author == crate::bot_identity().0)
}

fn is_phone(id: &str) -> bool {
    id.len() > 1 && id.starts_with('+') && id[1..].bytes().all(|b| b.is_ascii_digit())
}

impl Thread {
    /// A chat id as the bot keys its state: a phone number or UUID is a DM, anything else
    /// a base64 group id.
    pub fn of(id: &str) -> Thread {
        if is_phone(id) || is_aci(id) {
            Thread::Dm(id.to_string())
        } else {
            Thread::Group(id.to_string())
        }
    }
}

/// The one connection to the daemon, shared by the event loop and worker threads. Calls
/// queue any notifications that arrive meanwhile, so nothing is lost whoever makes them.
static CLIENT: OnceLock<Mutex<Rpc>> = OnceLock::new();

/// Connect to the daemon. `tick` is how long `next_event` waits before returning `Idle`.
pub fn connect(endpoint: &Endpoint, tick: Duration) -> Result<(), String> {
    let rpc = Rpc::connect(endpoint, tick)?;
    CLIENT
        .set(Mutex::new(rpc))
        .map_err(|_| "already connected to signal-cli".to_string())
}

fn call(method: &str, params: Value) -> Result<Value, String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    rpc.call(method, params).map_err(|e| redact_ids(&e))
}

/// `live` may only inspect local state: the RPC mutex is already held.
fn disclose(
    method: &str,
    params: Value,
    chats: &[&str],
    live: impl FnOnce() -> bool,
) -> Result<Value, String> {
    disclose_when(method, params, chats, None, live)
}

fn disclose_when(
    method: &str,
    params: Value,
    chats: &[&str],
    draft_to: Option<&str>,
    live: impl FnOnce() -> bool,
) -> Result<Value, String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    rpc.call_when(method, params, |rpc| {
        !pending_locked(rpc, Some(chats), draft_to) && live()
    })
    .map_err(|e| redact_ids(&e))
}

/// signal-cli's errors can name recipients; they end up in logs, so numbers and UUIDs go.
pub fn redact_ids(text: &str) -> String {
    static IDS: OnceLock<regex::Regex> = OnceLock::new();
    let re = IDS.get_or_init(|| {
        regex::Regex::new(
            r"\+\d{6,15}|(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
        )
        .expect("valid regex")
    });
    re.replace_all(text, "[id]").into_owned()
}

/// The next pushed notification, or `Idle` after one tick without any.
pub fn next_event() -> Result<Event, String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    // The speech worker fences each new chunk against incoming withdrawals.
    // Don't hold its shared RPC lock for an entire idle tick during a call.
    let event = if crate::call::active() {
        rpc.next_event_for(Duration::from_millis(30))?
    } else {
        rpc.next_event()?
    };
    Ok(track_withdrawal(event))
}

/// The next already-arrived notification, without waiting a full polling tick.
pub fn next_event_now() -> Result<Event, String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    Ok(track_withdrawal(rpc.next_event_now()?))
}

/// The first of `keys` holding a non-empty string.
fn first_str(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| v[*k].as_str())
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// The envelope inside a `receive` notification. Manual receive mode
/// (`subscribeReceive`) wraps it one level deeper than on-start mode.
pub fn envelope(notification: &Value) -> Option<&Value> {
    if notification["method"].as_str() != Some("receive") {
        return None;
    }
    let params = &notification["params"];
    let env = &params["envelope"];
    let env = if env.is_null() {
        &params["result"]["envelope"]
    } else {
        env
    };
    (!env.is_null()).then_some(env)
}

fn source(env: &Value, dm: &Value) -> Option<(String, Option<String>, Option<String>)> {
    let sender = first_str(env, &["sourceNumber", "source", "sourceUuid"])?;
    let aci = first_str(env, &["sourceUuid"])
        .or_else(|| is_aci(&sender).then(|| sender.clone()))
        .map(|s| account_key(&s));
    let group = first_str(&dm["groupInfo"], &["groupId"]);
    // A number alone cannot establish ownership, even if its old store
    // was too ambiguous to bind. Apply the same rule to reactions.
    if let Some(id) = &group {
        if matches!(Thread::of(id), Thread::Dm(_)) {
            return None;
        }
    } else if !dm["groupInfo"].is_null() || !aci.as_deref().is_some_and(is_aci) {
        return None;
    }
    Some((sender, aci, group))
}

/// Rendering pairs tags and placeholders by index. Reject the entire set
/// if even one range is ambiguous, before trimming the original wire text.
fn wire_mentions(dm: &Value, own_ids: &[&str]) -> Option<Vec<Mention>> {
    let own_aci = own_ids.iter().copied().find(|id| is_aci(id));
    let mut tags = dm["mentions"].as_array()?.iter().collect::<Vec<_>>();
    tags.sort_unstable_by_key(|tag| tag["start"].as_u64());
    let mut positions = dm["message"]
        .as_str()?
        .encode_utf16()
        .enumerate()
        .filter_map(|(i, c)| (c == 0xfffc).then_some(i as u64));
    let mut mentions = Vec::with_capacity(tags.len());
    for tag in tags {
        if tag["length"].as_u64()? != 1 || tag["start"].as_u64()? != positions.next()? {
            return None;
        }
        let mut uuid = match &tag["uuid"] {
            Value::String(id) if is_aci(id) => id.to_ascii_lowercase(),
            // Legacy number-only tags may address the bot, but can never
            // supply an ACI to a relay via the number or name field.
            Value::Null => tag["number"].as_str().filter(|n| is_phone(n))?.to_owned(),
            _ => return None,
        };
        // Normalize only our own tag, while its matching wire number is
        // still available. A known ACI outranks a stale number. If the
        // daemon could only give us our number, keep the same fallback
        // for the opening address, inline mentions and command dispatch.
        if let Some(aci) = own_aci {
            if is_phone(&uuid) && own_ids.contains(&uuid.as_str()) {
                uuid = aci.to_ascii_lowercase();
            }
        } else if let Some(number) = tag["number"]
            .as_str()
            .filter(|n| is_phone(n) && own_ids.contains(n))
        {
            uuid = number.to_owned();
        }
        let name = first_str(tag, &["name", "number"]).unwrap_or_else(|| uuid.clone());
        mentions.push(Mention { name, uuid });
    }
    positions.next().is_none().then_some(mentions)
}

/// A message somebody else sent, or None for receipts, typing, reactions,
/// sync transcripts of our own sends, and messages with neither text nor files.
///
/// `own_ids` are the account's number and UUID: messages from them are ignored,
/// and a mention of either addresses the bot.
pub fn parse_envelope(env: &Value, own_ids: &[&str]) -> Option<Message> {
    let dm = &env["dataMessage"];
    if !dm.is_object() || dm["viewOnce"] == true {
        return None;
    }
    let text = dm["message"].as_str().unwrap_or("").trim().to_string();
    let attachments = parse_attachments(&dm["attachments"]);
    let sticker = dm["sticker"]["packId"]
        .as_str()
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_hexdigit()))
        .zip(dm["sticker"]["stickerId"].as_i64())
        .map(|(p, i)| (p.to_string(), i));
    if text.is_empty() && attachments.is_empty() && sticker.is_none() {
        return None;
    }
    // With phone number privacy, sourceNumber is null and the UUID is all there is.
    let (sender, sender_uuid, group_id) = source(env, dm)?;
    let is_own = |id: &str| {
        own_ids
            .iter()
            .any(|o| !o.is_empty() && o.eq_ignore_ascii_case(id))
    };
    if is_own(&sender) || sender_uuid.as_deref().is_some_and(is_own) {
        return None;
    }
    // Only the message's own mentions: a quoted message carries its own array,
    // and quoting someone who mentioned the bot is not addressing it.
    let mentions = wire_mentions(dm, own_ids).unwrap_or_default();
    // A swipe-reply to one of the bot's messages speaks to it just like a tag does
    let quote = parse_quote(&dm["quote"]);
    // When Signal supplies an ACI it takes precedence over a stale number.
    let replies_to_bot = quote.as_ref().is_some_and(|q| is_own(&q.author));
    let mentions_bot = replies_to_bot || mentions.iter().any(|m| is_own(&m.uuid));
    let voice_note = text.is_empty() && attachments.iter().any(|a| a.voice_note);
    Some(Message {
        // Provenance is assigned only after verifying profile labels.
        original: None,
        voice_generation: None,
        ttl: dm["expiresInSeconds"].as_u64(),
        voice_note,
        sender,
        sender_name: first_str(env, &["sourceName"]),
        character: None,
        text,
        timestamp: dm["timestamp"]
            .as_i64()
            .or_else(|| env["timestamp"].as_i64())
            .unwrap_or(0),
        group_id,
        group_revision: dm["groupInfo"]["revision"]
            .as_u64()
            .and_then(|n| n.try_into().ok()),
        mentions_bot,
        // Match the same account key used by send_and_record_as.
        quote: quote.map(|mut q| {
            if replies_to_bot {
                q.author = crate::bot_identity().0.clone();
            }
            q
        }),
        sender_uuid,
        mentions,
        attachments,
        reactions: Vec::new(),
        sticker,
    })
}

fn parse_quote(q: &Value) -> Option<Quote> {
    // Discard embedded bodies before the event enters even the sealed
    // pending turn. Only a live, resolved original can supply quote text.
    Some(Quote {
        id: q["id"].as_i64().filter(|id| *id > 0)?,
        text: String::new(),
        author: account_key(&first_str(q, &["authorUuid", "authorNumber", "author"])?),
    })
}

/// Files attached to the message itself (not those inside a quoted message).
fn parse_attachments(list: &Value) -> Vec<Attachment> {
    list.as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| {
            let content_type = a["contentType"].as_str().unwrap_or("").to_ascii_lowercase();
            let id = match &a["id"] {
                Value::String(id) if is_safe_attachment_id(id) => id.as_str(),
                // Streamed media may have no downloadable file. Preserve its
                // kind, but never turn an invalid path into a file request.
                Value::Null
                    if content_type.starts_with("video/") || content_type.starts_with("image/") =>
                {
                    ""
                }
                _ => return None,
            };
            Some(Attachment {
                id: id.to_string(),
                content_type,
                filename: a["filename"].as_str().map(str::to_string),
                size: a["size"].as_u64().unwrap_or(0),
                voice_note: a["isVoiceNote"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Attachment ids are file names in signal-cli's storage; allow only its file-name characters.
fn is_safe_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Every attachment id in an envelope, including ones the bot otherwise ignores (edits,
/// sync copies), so each received file can be deleted.
pub fn attachment_ids(env: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for list in [
        &env["dataMessage"]["attachments"],
        &env["editMessage"]["dataMessage"]["attachments"],
        &env["syncMessage"]["sentMessage"]["attachments"],
    ] {
        ids.extend(
            parse_attachments(list)
                .into_iter()
                .map(|a| a.id)
                .filter(|id| !id.is_empty()),
        );
    }
    ids
}

/// Groups from a `listGroups` result, skipping groups the account is not
/// (yet) a member of.
pub fn parse_groups(result: &Value) -> Vec<Group> {
    result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|g| g["isMember"].as_bool() != Some(false))
        .filter_map(|g| {
            let id = first_str(g, &["id"])?;
            Some(Group {
                timer: g["messageExpirationTime"].as_u64(),
                name: first_str(g, &["name"]).unwrap_or_else(|| "(unnamed)".to_string()),
                id,
            })
        })
        .collect()
}

/// The `groupId` or `recipient` field every send-like call takes, merged into `params`.
fn target(to: &str, mut params: Value) -> Value {
    match Thread::of(to) {
        Thread::Group(id) => params["groupId"] = json!(id),
        Thread::Dm(who) => params["recipient"] = json!([recipient(&who)]),
    }
    params
}

/// Signal's text styles for a message, with the markdown markers removed.
/// The REST gateway's `text_mode: styled` used to do this; signal-cli takes
/// explicit `start:length:STYLE` ranges in UTF-16 units instead.
fn styled_text(input: &str, people: &[(String, String)]) -> (String, Vec<String>, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut pos16 = 0usize;
    let mut styles = Vec::new();
    render(input, &mut out, &mut pos16, &mut styles);
    // signal-cli transmits the supplied text verbatim. Signal clients
    // address people with a single object replacement character, not the
    // visible @name. Both styles and mention offsets count UTF-16 units.
    let tags = find_mentions(&out, people);
    let mut mentions = Vec::new();
    if !tags.is_empty() {
        let body: Vec<u16> = out.encode_utf16().collect();
        let mut wire = Vec::with_capacity(body.len());
        let mut cursor = 0;
        for (start, len, uuid) in &tags {
            wire.extend_from_slice(&body[cursor..*start]);
            mentions.push(format!("{}:1:{uuid}", wire.len()));
            wire.push(0xfffc);
            cursor = start + len;
        }
        wire.extend_from_slice(&body[cursor..]);
        out = String::from_utf16(&wire).expect("tag boundaries are whole characters");
        let offset = |pos: usize| {
            pos - tags
                .iter()
                .map(|(start, len, _)| pos.saturating_sub(start + 1).min(len - 1))
                .sum::<usize>()
        };
        for (start, len, _) in &mut styles {
            let end = offset(*start + *len);
            *start = offset(*start);
            *len = end - *start;
        }
        styles.retain(|(_, len, _)| *len > 0);
    }
    let styles = styles
        .into_iter()
        .map(|(start, len, style)| format!("{}:{}:{}", start, len, style))
        .collect();
    (out, styles, mentions)
}

#[cfg(test)]
fn markdown_to_styles(input: &str) -> (String, Vec<String>) {
    let (text, styles, _) = styled_text(input, &[]);
    (text, styles)
}

/// Longest delimiters first, so `**` wins over `*`.
const DELIMS: [(&str, &str); 6] = [
    ("**", "BOLD"),
    ("||", "SPOILER"),
    ("`", "MONOSPACE"),
    ("*", "ITALIC"),
    ("_", "ITALIC"),
    ("~", "STRIKETHROUGH"),
];

type Style = (usize, usize, &'static str);

fn render(s: &str, out: &mut String, pos16: &mut usize, styles: &mut Vec<Style>) {
    let mut i = 0;
    while i < s.len() {
        let found = DELIMS.iter().find_map(|&(d, style)| {
            s[i..]
                .starts_with(d)
                .then(|| find_close(s, i, d))
                .flatten()
                .map(|close| (d, style, close))
        });
        if let Some((d, style, close)) = found {
            let inner = &s[i + d.len()..close];
            let start = *pos16;
            if style == "MONOSPACE" {
                out.push_str(inner);
                *pos16 += inner.encode_utf16().count();
            } else {
                render(inner, out, pos16, styles);
            }
            styles.push((start, *pos16 - start, style));
            i = close + d.len();
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        *pos16 += ch.len_utf16();
        i += ch.len_utf8();
    }
}

/// Byte index of the delimiter closing the one at `open`, on the same line.
/// Content must not start or end with whitespace, and the single-character
/// markers must sit at word boundaries, so `2*3*4`, `snake_case_name` and a
/// `* bullet` are left alone.
fn find_close(s: &str, open: usize, d: &str) -> Option<usize> {
    let word_marker = matches!(d, "*" | "_" | "~");
    let after = open + d.len();
    let first = s[after..].chars().next()?;
    if first.is_whitespace() || s[after..].starts_with(d) {
        return None;
    }
    if word_marker
        && s[..open]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
    {
        return None;
    }
    let line_end = s[after..].find('\n').map_or(s.len(), |n| after + n);
    let mut from = after + first.len_utf8();
    while from <= line_end {
        let close = from + s[from..line_end].find(d)?;
        let before_ws = s[..close]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        let after_alnum = word_marker
            && s[close + d.len()..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if !before_ws && !after_alnum {
            return Some(close);
        }
        from = close + 1; // delimiters are ASCII, so +1 stays on a char boundary
    }
    None
}

/// Finds "@Name" tags for known people in an outgoing message's plain text.
/// `people` is (display name, uuid). A tag matches the full name or its first word,
/// case-insensitively. Returns (start, length, uuid) in UTF-16 units.
pub fn find_mentions(text: &str, people: &[(String, String)]) -> Vec<(usize, usize, String)> {
    // Longest names first, so "@Bob Smith" wins over "@Bob"
    let mut names: Vec<(String, &str)> = Vec::new();
    for (name, uuid) in people {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        names.push((name.to_lowercase(), uuid.as_str()));
        if let Some(first) = name.split_whitespace().next() {
            if first.len() < name.len() {
                names.push((first.to_lowercase(), uuid.as_str()));
            }
        }
    }
    names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));

    let lower = text.to_lowercase();
    // to_lowercase can change byte lengths; only match when it didn't
    if lower.len() != text.len() {
        return Vec::new();
    }
    let utf16_len = |s: &str| s.encode_utf16().count();
    let mut result = Vec::new();
    let mut pos = 0;
    while let Some(off) = text[pos..].find('@') {
        let at = pos + off;
        let Some(rest) = lower.get(at + 1..) else {
            break;
        };
        let hit = names.iter().find(|(n, _)| {
            rest.starts_with(n.as_str())
                && !rest[n.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric())
        });
        if let Some((n, uuid)) = hit {
            let end = at + 1 + n.len();
            if names.iter().any(|(name, who)| name == n && who != uuid)
                || !text.is_char_boundary(end)
            {
                // A display name, including a first-name shortcut, isn't a
                // unique address. Leave ambiguous @text as plain text.
                pos = at + 1;
                continue;
            }
            result.push((
                utf16_len(&text[..at]),
                utf16_len(&text[at..end]),
                uuid.to_string(),
            ));
            pos = end;
        } else {
            pos = at + 1;
        }
    }
    result
}

/// The `send` parameters for a markdown message: text styles, and real tags for anyone in
/// `people` (name, uuid) written as "@Name".
pub fn send_params(to: &str, markdown: &str, people: &[(String, String)]) -> Value {
    let (text, styles, mentions) = styled_text(markdown, people);
    let mut params = target(to, json!({ "message": text }));
    if !styles.is_empty() {
        params["textStyle"] = json!(styles);
    }
    if !mentions.is_empty() {
        params["mention"] = json!(mentions);
    }
    params
}

/// Send text, with markdown rendered as Signal text styles.
pub fn send_message(to: &str, markdown: &str) -> Result<(), String> {
    send_message_when(to, markdown, || true)
}

/// A digest is derived from many revocable records. Never archive its
/// generated text as an independent Signal source.
pub fn send_digest(group: &str, text: &str, until: i64) -> Result<(), String> {
    if !matches!(Thread::of(group), Thread::Group(_)) {
        return Err("Invalid summary destination".into());
    }
    disclose("send", send_params(group, text, &[]), &[group], || {
        crate::retention::now() < until
    })
    .map(|_| ())
}

/// Recheck a worker's lease after waiting for the Signal connection.
pub fn send_message_when(
    to: &str,
    markdown: &str,
    live: impl FnOnce() -> bool,
) -> Result<(), String> {
    let params = send_params(to, markdown, &[]);
    let text = params["message"].as_str().unwrap_or_default().to_owned();
    send_and_record_as(to, params, None, text, vec![], None, live)
}

/// Send a message, turning "@Name" for anyone in `people` (name, uuid) into a real tag.
pub fn send_message_tagging(
    to: &str,
    markdown: &str,
    people: &[(String, String)],
    until: i64,
) -> Result<(), String> {
    send_and_record(
        to,
        send_params(to, markdown, people),
        None,
        people,
        until,
        None,
    )
}

/// A prepared answer must yield to newer messages and typing, including
/// those received while it was waiting for the Signal connection.
pub fn send_draft(
    to: &str,
    markdown: &str,
    people: &[(String, String)],
    reply_to: Option<&Message>,
    until: i64,
) -> Result<(), String> {
    let mut params = send_params(to, markdown, people);
    let quote = reply_to.map(|m| quote_params(&mut params, m));
    send_and_record(to, params, quote, people, until, Some(to))
}

fn quote_params(params: &mut Value, reply_to: &Message) -> Quote {
    let author = reply_to
        .sender_uuid
        .clone()
        .unwrap_or_else(|| reply_to.sender.clone());
    // Never present a private vision or audio note as the author's quote.
    let legacy = if reply_to.voice_generation.is_some() {
        reply_to.text.as_str()
    } else {
        ""
    };
    let caption = reply_to
        .original
        .as_ref()
        .map_or(legacy, |o| reply_to.text.get(..o.bytes).unwrap_or_default());
    let quoted: String = caption.chars().take(200).collect();
    params["quoteTimestamp"] = json!(reply_to.timestamp);
    params["quoteAuthor"] = json!(author);
    params["quoteMessage"] = json!(quoted);
    Quote {
        id: reply_to.timestamp,
        text: String::new(),
        author,
    }
}

/// A report is an isolated delivery, even if the group has since picked
/// another character. Never attribute it to a concurrent ordinary turn.
pub fn send_report(
    group: &str,
    text: &str,
    source: &Message,
    character: Option<&str>,
    recipient: &str,
    live: impl FnOnce() -> bool,
) -> Result<(), String> {
    if source.group_id.as_deref() != Some(group) || !matches!(Thread::of(group), Thread::Group(_)) {
        return Err("Invalid report destination".into());
    }
    let mut params = send_params(group, text, &[]);
    let quote = quote_params(&mut params, source);
    let body = params["message"].as_str().unwrap_or_default().to_owned();
    let res = disclose(
        "send",
        params,
        &[
            group,
            recipient,
            source.sender_uuid.as_deref().unwrap_or_default(),
        ],
        live,
    )?;
    record_delivery(
        group,
        &res,
        Some(quote),
        body,
        vec![],
        Some(character),
        Default::default(),
    );
    Ok(())
}

/// Messages the bot sent since the last `take_sent`, with their chat, for the reply-chain
/// archive (memory only).
static SENT: Mutex<Vec<(Arc<AtomicBool>, crate::crypto::Private)>> = Mutex::new(Vec::new());

fn send_and_record(
    to: &str,
    params: Value,
    quote: Option<Quote>,
    people: &[(String, String)],
    until: i64,
    draft_to: Option<&str>,
) -> Result<(), String> {
    let text = params["message"].as_str().unwrap_or("").to_string();
    let mentions = params["mention"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let uuid = v.as_str()?.rsplit(':').next()?;
            let (name, uuid) = people.iter().find(|(_, id)| id == uuid)?;
            Some(Mention {
                name: name.clone(),
                uuid: uuid.clone(),
            })
        })
        .collect();
    send_and_record_as(to, params, quote, text, mentions, draft_to, || {
        crate::retention::now() < until
    })
}

/// Like `send_and_record`, archiving `text` as what the message says.
fn send_and_record_as(
    to: &str,
    params: Value,
    quote: Option<Quote>,
    text: String,
    mentions: Vec<Mention>,
    draft_to: Option<&str>,
    live: impl FnOnce() -> bool,
) -> Result<(), String> {
    // A worker can finish after the recipient has switched persona or
    // revoked the delegated session. Keep the same dependency until the
    // event loop takes the delivery; don't insert it into a fresh session.
    let revoked = Arc::default();
    if matches!(Thread::of(to), Thread::Dm(_)) {
        crate::call::bind_transcript(to, &revoked);
    }
    let res = disclose_when("send", params, &[to, recipient(to)], draft_to, || {
        !revoked.load(Ordering::Acquire) && live()
    })?;
    record_delivery(to, &res, quote, text, mentions, None, revoked);
    Ok(())
}

fn record_delivery(
    to: &str,
    res: &Value,
    quote: Option<Quote>,
    text: String,
    mentions: Vec<Mention>,
    report: Option<Option<&str>>,
    revoked: Arc<AtomicBool>,
) {
    if let Some(timestamp) = res["timestamp"].as_i64().filter(|_| !text.is_empty()) {
        let (uuid, name) = crate::bot_identity();
        SENT.lock().unwrap_or_else(|e| e.into_inner()).push((
            revoked,
            crate::crypto::Private::new(&(
                to.to_string(),
                Message {
                    group_revision: None,
                    original: None,
                    voice_generation: report.map(|_| 0),
                    ttl: None,
                    sender: uuid.clone(),
                    sender_name: Some(name.clone()),
                    character: report.flatten().map(str::to_owned),
                    text,
                    timestamp,
                    group_id: match Thread::of(to) {
                        Thread::Group(g) => Some(g),
                        Thread::Dm(_) => None,
                    },
                    mentions_bot: false,
                    quote,
                    sender_uuid: Some(uuid.clone()),
                    mentions,
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    voice_note: false,
                    sticker: None,
                },
            )),
        ));
    }
}

/// The bot's own messages sent since the last call, as (chat, message).
pub fn take_sent() -> impl Iterator<Item = (String, Message)> {
    std::mem::take(&mut *SENT.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .filter(|(revoked, _)| !revoked.load(Ordering::Acquire))
        .map(|(_, m)| m.read())
}

/// Send an image as an attachment, with a caption.
pub fn send_image(job: &crate::agent::Job, caption: &str, png: &[u8]) -> Result<(), String> {
    send_images(job, caption, &[("image.png".to_string(), png.to_vec())])
}

/// Send several images in one message (shown as an album, in order), each as (file name, bytes).
pub fn send_images(
    job: &crate::agent::Job,
    caption: &str,
    images: &[(String, Vec<u8>)],
) -> Result<(), String> {
    let files: Vec<(String, &str, Vec<u8>)> = images
        .iter()
        .map(|(name, data)| {
            // Label each file as what it is: some image models return JPEG
            let (mime, ext) = crate::agent::image_kind(data).unwrap_or(("image/png", "png"));
            let stem = name
                .rsplit_once('.')
                .map_or(name.as_str(), |(stem, _)| stem);
            (format!("{}.{}", stem, ext), mime, data.clone())
        })
        .collect();
    send_files(job, caption, &files)
}

/// Send files in one message, each as (file name, MIME type, bytes).
pub fn send_files(
    job: &crate::agent::Job,
    caption: &str,
    files: &[(String, &str, Vec<u8>)],
) -> Result<(), String> {
    use base64::prelude::*;
    let to = job.chat();
    let attachments: Vec<String> = files
        .iter()
        .map(|(name, mime, data)| {
            let safe: String = name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            format!(
                "data:{};filename={};base64,{}",
                mime,
                safe,
                BASE64_STANDARD.encode(data)
            )
        })
        .collect();
    let mut params = send_params(to, caption, &[]);
    params["attachments"] = json!(attachments);
    let text = if caption.is_empty() {
        "[attachment]"
    } else {
        caption
    };
    send_and_record_as(to, params, None, text.to_owned(), Vec::new(), None, || {
        job.live()
    })
}

/// A voice message (AAC), as a swipe-reply to `reply_to` when given. `spoken` is what it
/// says, kept for the reply-chain archive.
pub fn send_voice_note(
    to: &str,
    aac: &[u8],
    spoken: &str,
    reply_to: Option<&Message>,
    until: i64,
    draft: bool,
) -> Result<(), String> {
    use base64::prelude::*;
    let mut params = target(to, json!({}));
    params["attachments"] = json!([format!(
        "data:audio/aac;filename=voice.aac;base64,{}",
        BASE64_STANDARD.encode(aac)
    )]);
    params["voiceNote"] = json!(true);
    let quote = reply_to.map(|r| quote_params(&mut params, r));
    send_and_record_as(
        to,
        params,
        quote,
        format!("[voice message] {}", spoken),
        Vec::new(),
        draft.then_some(to),
        || crate::retention::now() < until,
    )
}

/// End a Signal call.
pub fn hangup_call(call_id: i64) -> Result<(), String> {
    call("hangupCall", json!({ "callId": call_id })).map(|_| ())
}

/// Best effort: Signal clears the indicator after about 15 seconds on its own.
pub fn typing(to: &str, stop: bool) {
    if let Err(e) = call("sendTyping", target(to, json!({ "stop": stop }))) {
        eprintln!("Typing indicator failed: {}", e);
    }
}

/// Best effort: tells the sender the bot picked their message up.
pub fn read_receipt(sender: &str, timestamp: i64) {
    let params = json!({"recipient": sender, "targetTimestamp": timestamp, "type": "read"});
    if let Err(e) = call("sendReceipt", params) {
        eprintln!("Read receipt failed: {}", e);
    }
}

/// A received attachment's bytes. `from` is the group or sender it came with.
pub fn download_attachment(id: &str, from: &str) -> Result<Vec<u8>, String> {
    use base64::prelude::*;
    if !is_safe_attachment_id(id) {
        return Err("Invalid attachment id".to_string());
    }
    let mut params = json!({ "id": id });
    match Thread::of(from) {
        Thread::Group(g) => params["groupId"] = json!(g),
        Thread::Dm(who) => params["recipient"] = json!(recipient(&who)),
    }
    let res = call("getAttachment", params)?;
    let data = res["data"]
        .as_str()
        .or(res.as_str())
        .ok_or("no attachment data")?;
    BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("attachment data: {}", e))
}

/// Delete a received file from signal-cli's storage, where it otherwise stays unencrypted.
pub fn delete_attachment(dir: &str, id: &str) {
    if !is_safe_attachment_id(id) {
        return;
    }
    match std::fs::remove_file(std::path::Path::new(dir).join(id)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("Deleting an attachment failed: {}", e.kind()),
    }
}

/// Delete every file in signal-cli's attachment directory older than `max_age`: files from
/// messages the bot never saw (it was down, or they were edits or stories) are not kept either.
pub fn purge_attachments(dir: &str, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if old && entry.path().is_file() && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// A received sticker's image. signal-cli fetches a new pack in the background, so this
/// waits a moment for it.
pub fn sticker(pack_id: &str, sticker_id: i64) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        match call(
            "getSticker",
            json!({ "packId": pack_id, "stickerId": sticker_id }),
        )
        .and_then(|r| base64_data(&r))
        {
            Ok(b) => return Ok(b),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A person's profile picture (by number or UUID) or a group's picture (by group id).
pub fn avatar(person: Option<&str>, group: Option<&str>) -> Result<Vec<u8>, String> {
    let params = match (person, group) {
        (Some(p), _) => json!({ "profile": p }),
        (None, Some(g)) => json!({ "groupId": g }),
        (None, None) => return Err("nobody given".to_string()),
    };
    call("getAvatar", params).and_then(|r| base64_data(&r))
}

/// A daemon can return more than one row. Never use list order, an address
/// book label, or a stale phone number in preference to a known ACI.
fn account_row<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    let mut matched = rows.iter().filter(|row| {
        if is_aci(id) {
            first_str(row, &["uuid", "aci"]).is_some_and(|s| s.eq_ignore_ascii_case(id))
        } else {
            is_phone(id) && row["number"].as_str() == Some(id)
        }
    });
    let row = matched.next()?;
    matched.next().is_none().then_some(row)
}

fn matching_profile<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    account_row(rows, id)?.get("profile")
}

/// What someone filled in on their Signal profile: (field, value) pairs, empty ones left out.
/// Never their number, UUID or username: those reach them, so they stay private.
pub fn profile_details(person: &str) -> Vec<(&'static str, String)> {
    let Ok(Value::Array(found)) = call(
        "listContacts",
        json!({ "recipient": [person], "allRecipients": true }),
    ) else {
        return Vec::new();
    };
    let Some(p) = matching_profile(&found, person) else {
        return Vec::new();
    };
    let name = [p["givenName"].as_str(), p["familyName"].as_str()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    [
        ("Profile name", Some(name)),
        ("About", p["about"].as_str().map(str::to_string)),
        ("About emoji", p["aboutEmoji"].as_str().map(str::to_string)),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k, v.trim().to_string())))
    .filter(|(_, v)| !v.is_empty())
    .collect()
}

/// The self-hoster's Signal profile, if available.
pub fn own_profile_name(me: &str, id: &str) -> Option<String> {
    let found = call(
        "listContacts",
        json!({ "recipient": [me], "allRecipients": true }),
    )
    .ok()?;
    let p = matching_profile(found.as_array()?, id)?;
    let name = [p["givenName"].as_str(), p["familyName"].as_str()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!name.is_empty() && !crate::is_identifier(&name)).then_some(name)
}

/// A group's name and description.
pub fn group_details(group: &str) -> Vec<(&'static str, String)> {
    let Ok(Value::Array(found)) = call("listGroups", json!({ "groupId": [group] })) else {
        return Vec::new();
    };
    let Some(g) = found.iter().find(|g| g["id"].as_str() == Some(group)) else {
        return Vec::new();
    };
    [
        ("Group name", &g["name"]),
        ("Description", &g["description"]),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.as_str().map(|v| (k, v.trim().to_string())))
    .filter(|(_, v)| !v.is_empty())
    .collect()
}

fn base64_data(res: &Value) -> Result<Vec<u8>, String> {
    use base64::prelude::*;
    let data = res["data"].as_str().or(res.as_str()).ok_or("no data")?;
    BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("data: {}", e))
}

/// Publish only while both the request and its source image are live.
pub fn set_avatar(
    job: &crate::agent::Job,
    source: &crate::agent::Job,
    data: &str,
) -> Result<(), String> {
    disclose(
        "updateProfile",
        json!({ "avatar": data }),
        &[job.chat()],
        || job.chat() == source.chat() && job.live() && source.live(),
    )
    .map(|_| ())
}

/// Only Signal profile names, never local address-book aliases.
pub fn contact_names() -> std::collections::HashMap<String, String> {
    let mut names = std::collections::HashMap::new();
    let Ok(Value::Array(all)) = call("listContacts", json!({ "allRecipients": true })) else {
        return names;
    };
    for c in all {
        let profile = [
            c["profile"]["givenName"].as_str().unwrap_or(""),
            c["profile"]["familyName"].as_str().unwrap_or(""),
        ]
        .join(" ");
        let name = profile.trim();
        if name.is_empty() || crate::is_identifier(name) {
            continue;
        }
        if let Some(id) = first_str(&c, &["uuid", "aci"]).filter(|id| is_aci(id)) {
            names.insert(id.to_ascii_lowercase(), name.to_owned());
        }
    }
    names
}

pub fn list_groups() -> Result<Vec<Group>, String> {
    call("listGroups", Value::Null).map(|r| parse_groups(&r))
}

/// One-off deliveries don't become ordinary assistant history in either chat.
pub fn isolated_dm(uuid: &str, body: &str, group: Option<&str>, until: i64) -> Option<i64> {
    if !is_aci(uuid) {
        return None;
    }
    disclose(
        "send",
        json!({"recipient":[uuid],"message":body}),
        &[uuid, group.unwrap_or(uuid)],
        || crate::retention::now() < until,
    )
    .ok()?["timestamp"]
        .as_i64()
}

/// Keep quote, reaction, DM and withdrawal keys in the same form as tags.
/// Other identifiers (in particular base64 group IDs) are case-sensitive.
pub fn account_key(id: &str) -> String {
    if is_aci(id) {
        id.to_ascii_lowercase()
    } else {
        id.into()
    }
}

pub fn is_aci(s: &str) -> bool {
    s.len() == 36
        && s != "00000000-0000-0000-0000-000000000000"
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn membership(group: &str, requester: &str) -> Option<(u32, u32)> {
    if !is_aci(requester) {
        return None;
    }
    let r = call(
        "listGroups",
        json!({"groupId":[group],"memberUuid":requester}),
    )
    .ok()?;
    let window = membership_window(&r)?;
    (!pending_withdrawal(&[group, requester])).then_some(window)
}

fn membership_window(r: &Value) -> Option<(u32, u32)> {
    let rev = |k: &str| u32::try_from(r[k].as_u64()?).ok();
    let start = rev("memberJoined")?.max(rev("botJoined")?);
    let end = rev("revision")?;
    (start <= end).then_some((start, end))
}

#[derive(serde::Serialize, serde::Deserialize)]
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

/// Recheck the membership proof while holding the same connection used for
/// the send. This one-off DM must bypass SENT, assistant history and media.
pub fn send_shared_draft(
    chat: &str,
    who: &str,
    body: &str,
    groups: &[SharedGroup],
    until: i64,
) -> Result<(), String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    send_shared_on(&mut rpc, chat, who, body, groups, until)
}

fn send_shared_on(
    rpc: &mut Rpc,
    chat: &str,
    who: &str,
    body: &str,
    groups: &[SharedGroup],
    until: i64,
) -> Result<(), String> {
    if !is_aci(who) || recipient(chat) != who {
        return Err("Invalid shared read destination".into());
    }
    let mut scope = vec![chat, who];
    for group in groups {
        scope.push(&group.id);
        let current = rpc
            .call("listGroups", json!({"groupId":[group.id],"memberUuid":who}))
            .ok()
            .and_then(|r| membership_window(&r));
        if !group.covers(current) {
            return Err(crate::rpc::DEFERRED.into());
        }
    }
    rpc.call_when("send", json!({"recipient":[who],"message":body}), |rpc| {
        !pending_locked(rpc, Some(&scope), Some(chat)) && crate::retention::now() < until
    })
    .map(|_| ())
    .map_err(|e| redact_ids(&e))
}

// The main loop may already have drained an event into a deferred batch.
// Its revocation must still be visible to the call thread and other chats
// until that batch has been applied. Store routing keys only.
struct Withdrawal {
    chat: String,
    reset: bool,
}
static WITHDRAWALS: Mutex<Vec<Withdrawal>> = Mutex::new(Vec::new());

fn withdrawal(n: &Value) -> Option<Withdrawal> {
    let env = envelope(n)?;
    if let Some((chat, crate::retention::Change::Delete(_) | crate::retention::Change::Edit(..))) =
        crate::retention::change(env)
    {
        return Some(Withdrawal { chat, reset: false });
    }
    let m = parse_envelope(env, &crate::account_ids())?;
    m.resets_chat().then(|| Withdrawal {
        chat: crate::chat_of(&m),
        reset: true,
    })
}

fn track_withdrawal(event: Event) -> Event {
    if let Event::Notification(n) = &event {
        if let Some(change) = withdrawal(n) {
            crate::graph::space::invalidate();
            WITHDRAWALS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(change);
        }
    }
    event
}

/// A new post can follow a reset in the same batch. Release exactly one
/// fence after the boundary, calls and old jobs have been invalidated.
/// A later reset (or any other withdrawal) must still block new inference.
pub fn applied_reset(chat: &str) {
    let mut pending = WITHDRAWALS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = pending.iter().position(|w| w.reset && w.chat == chat) {
        pending.remove(i);
    }
}

pub fn applied_withdrawals() {
    WITHDRAWALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// A deletion, edit or reset during inference wins over the result awaiting disclosure.
pub fn pending_withdrawal(chats: &[&str]) -> bool {
    pending(Some(chats))
}

pub fn any_pending_withdrawal() -> bool {
    pending(None)
}

fn pending(scope: Option<&[&str]>) -> bool {
    let Some(client) = CLIENT.get() else {
        return !cfg!(test);
    };
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    pending_locked(&mut rpc, scope, None)
}

fn interrupts_draft(n: &Value, chat: &str) -> bool {
    let Some(env) = envelope(n) else {
        return false;
    };
    let own = crate::account_ids();
    let mut typing = crate::conversation::Typing::default();
    let now = std::time::Instant::now();
    typing.observe(env, &own, now);
    typing.blocked(chat, now)
        || parse_envelope(env, &own).is_some_and(|m| crate::chat_of(&m) == chat)
}

fn pending_locked(rpc: &mut Rpc, scope: Option<&[&str]>, draft_to: Option<&str>) -> bool {
    let affected = |chat: &str| {
        scope.is_none_or(|chats| {
            chats.contains(&chat)
                || chats.contains(&recipient(chat))
                || crate::call::transcript_blocked(chats, Some(chat))
        })
    };
    scope.is_some_and(|chats| crate::call::transcript_blocked(chats, None))
        || WITHDRAWALS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|w| affected(&w.chat))
        || rpc.queued(|n| {
            withdrawal(n).is_some_and(|w| affected(&w.chat))
                || draft_to.is_some_and(|chat| interrupts_draft(n, chat))
        })
}

/// Starts delivery when the daemon runs with `--receive-mode=manual`. Messages
/// stay queued on Signal's servers until a client subscribes, so a bot restart
/// loses nothing. On an on-start daemon the call fails harmlessly.
pub fn subscribe() -> Result<(), String> {
    call("subscribeReceive", Value::Null).map(|_| ())
}

/// The account's UUID: from `listAccounts` where the daemon offers it, else `getUserStatus`.
pub fn account_uuid(phone: &str) -> Option<String> {
    if let Ok(accounts) = call("listAccounts", Value::Null) {
        let found = accounts.as_array().and_then(|list| {
            first_str(account_row(list, phone)?, &["uuid", "aci"]).filter(|id| is_aci(id))
        });
        if found.is_some() {
            return found;
        }
    }
    let status = call("getUserStatus", json!({ "recipient": [phone] })).ok()?;
    let rows = status.as_array()?;
    // Unlike listAccounts, getUserStatus was queried for exactly one number.
    let row = match rows.as_slice() {
        [only] if only["number"].is_null() => only,
        _ => account_row(rows, phone)?,
    };
    first_str(row, &["uuid", "aci"]).filter(|id| is_aci(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "+15550001111";
    const MY_UUID: &str = "00000000-0000-0000-0000-000000000099";
    const ALICE: &str = "00000000-0000-0000-0000-00000000000a";
    const BOB: &str = "00000000-0000-0000-0000-00000000000b";
    const OWN: [&str; 2] = [ME, MY_UUID];

    #[test]
    fn account_profile_requires_an_unambiguous_match() {
        let other = json!({"uuid":ALICE,"number":ME,"profile":{"givenName":"Someone else"}});
        let own = json!({"uuid":MY_UUID,"name":"Address book","profile":{"givenName":"Robin"}});
        let rows = [other, own.clone()];
        assert_eq!(
            matching_profile(&rows, MY_UUID).unwrap()["givenName"],
            "Robin"
        );
        assert!(matching_profile(&rows[..1], MY_UUID).is_none());
        assert!(matching_profile(&[own.clone(), own], MY_UUID).is_none());
    }

    #[test]
    fn account_case_cannot_split_ancestry_or_bypass_a_withdrawal() {
        let env = json!({"sourceUuid":ALICE.to_ascii_uppercase(), "dataMessage":{
            "message":"update", "quote":{"id":12,"authorUuid":ALICE.to_ascii_uppercase()}
        }});
        let m = parse_envelope(&env, &OWN).unwrap();
        assert_eq!(crate::chat_of(&m), ALICE);
        assert_eq!(m.sender_uuid.as_deref(), Some(ALICE));
        assert_eq!(m.quote.unwrap().author, ALICE);
        let delete = json!({"sourceUuid":ALICE.to_ascii_uppercase(),"dataMessage":{
            "remoteDelete":{"targetTimestamp":12}
        }});
        let (chat, crate::retention::Change::Delete(q)) =
            crate::retention::change(&delete).unwrap()
        else {
            panic!()
        };
        assert_eq!(chat, ALICE);
        assert_eq!(q.author, ALICE);
    }

    #[test]
    fn shared_dm_rechecks_each_membership_and_interleaved_withdrawals_before_writing() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };
        for case in [
            "success", "rejoin", "missing", "deletion", "typing", "expired",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = Endpoint::Tcp(listener.local_addr().unwrap().to_string());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                for id in ["first", "second"] {
                    let request: Value =
                        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                    assert_eq!(request["method"], "listGroups");
                    assert_eq!(
                        request["params"],
                        json!({"groupId":[id],"memberUuid":ALICE})
                    );
                    let mut proof = json!({"botJoined":2,"memberJoined":1,"revision":7});
                    if id == "second" {
                        match case {
                            "rejoin" => proof["memberJoined"] = json!(6),
                            "missing" => proof = json!({}),
                            "deletion" | "typing" => {
                                let env = if case == "typing" {
                                    json!({"sourceUuid":ALICE,"typingMessage":{"action":"STARTED"}})
                                } else {
                                    json!({"sourceUuid":BOB,"dataMessage":{"groupInfo":{"groupId":"first"},"remoteDelete":{"targetTimestamp":123}}})
                                };
                                writeln!(
                                    socket,
                                    "{}",
                                    json!({"method":"receive","params":{"envelope":env}})
                                )
                                .unwrap();
                            }
                            _ => {}
                        }
                    }
                    writeln!(socket, "{}", json!({"id":request["id"],"result":proof})).unwrap();
                }
                if let Some(line) = lines.next() {
                    let send: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    assert_eq!(case, "success");
                    assert_eq!(send["method"], "send");
                    assert_eq!(
                        send["params"],
                        json!({"recipient":[ALICE],"message":"answer"})
                    );
                    writeln!(
                        socket,
                        "{}",
                        json!({"id":send["id"],"result":{"timestamp":123}})
                    )
                    .unwrap();
                } else {
                    assert_ne!(case, "success");
                }
            });
            let mut rpc = Rpc::connect(&endpoint, Duration::from_secs(1)).unwrap();
            let groups = ["first", "second"].map(|id| SharedGroup {
                id: id.into(),
                name: id.into(),
                window: (2, 5),
            });
            assert!(send_shared_on(&mut rpc, BOB, ALICE, "wrong", &groups, i64::MAX).is_err());
            let deadline = if case == "expired" { 0 } else { i64::MAX };
            let result = send_shared_on(&mut rpc, ALICE, ALICE, "answer", &groups, deadline);
            drop(rpc);
            server.join().unwrap();
            if case == "success" {
                result.unwrap()
            } else {
                assert_eq!(result.unwrap_err(), crate::rpc::DEFERRED)
            }
        }
    }

    fn env(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    fn history_row(
        archive: &mut crate::graph::Archive,
        chat: &str,
        sender: &str,
        aci: Option<&str>,
        ts: i64,
    ) {
        archive.insert(
            chat,
            Message {
                sender: sender.into(),
                sender_uuid: aci.map(str::to_owned),
                timestamp: ts,
                ..Default::default()
            },
        );
    }

    #[test]
    fn late_typing_or_correction_only_defers_its_own_draft() {
        let event = |env: Value| json!({"method":"receive","params":{"result":{"envelope":env}}});
        for action in ["STARTED", "STOPPED"] {
            let n = event(
                json!({"sourceUuid":ALICE,"typingMessage":{"groupId":"room","action":action}}),
            );
            assert!(interrupts_draft(&n, "room"));
            assert!(!interrupts_draft(&n, ALICE));
        }
        let n = event(
            json!({"sourceUuid":ALICE,"dataMessage":{"timestamp":123,"message":"Actually, Sunday."}}),
        );
        assert!(interrupts_draft(&n, ALICE));
        assert!(!interrupts_draft(&n, BOB));
        assert!(!interrupts_draft(&n, "room"));
        assert!(!interrupts_draft(
            &event(json!({"sourceUuid":ALICE,"receiptMessage":{}})),
            ALICE
        ));
    }

    #[test]
    fn queued_dm_delivery_does_not_transfer_to_a_new_session() {
        let chat = "00000000-0000-0000-0000-000000000936";
        let mut session = crate::call::TranscriptScope::default();
        session.remember(chat, "origin-936");
        let revoked = Arc::default();
        crate::call::bind_transcript(chat, &revoked);
        record_delivery(
            chat,
            &json!({"timestamp":1}),
            None,
            "old transcript".into(),
            vec![],
            None,
            revoked,
        );
        drop(session);
        record_delivery(
            chat,
            &json!({"timestamp":2}),
            None,
            "new answer".into(),
            vec![],
            None,
            Arc::default(),
        );
        let times: Vec<_> = take_sent()
            .filter(|(to, _)| to == chat)
            .map(|(_, m)| m.timestamp)
            .collect();
        assert_eq!(times, [2]);
    }

    #[test]
    fn local_names_and_number_matches_do_not_become_profile_evidence() {
        let e = json!({"sourceUuid":ALICE,"sourceName":"private alias",
            "dataMessage":{"groupInfo":{"groupId":"room"},"message":"\u{fffc} hi",
                "mentions":[{"uuid":BOB,"start":0,"length":1,"name":"local label"}]}});
        let mut m = parse_envelope(&e, &OWN).unwrap();
        assert!(m.original.is_none());
        m.profile_labels(&[(ALICE.into(), "Profile".into())].into());
        assert_eq!(m.sender_name.as_deref(), Some("Profile"));
        m.mentions[0].name = "earlier alias".into();
        m.restrict_to_original().unwrap();
        assert_eq!(crate::display_text(&m), "@someone hi");
    }

    #[test]
    fn recycled_number_never_inherits_a_dm_or_redirects_a_reply() {
        let mut archive = crate::graph::Archive::default();
        history_row(&mut archive, "+123", "+123", Some(ALICE), 1);
        history_row(&mut archive, "+123", MY_UUID, Some(MY_UUID), 2);
        history_row(&mut archive, "+123", "+456", Some(ALICE), 3);
        let keys = DmBindings::from_history(&archive, MY_UUID);
        let old = keys.chat("+456", Some(ALICE));
        assert_eq!(old, "+123");
        assert_eq!(keys.chat(ALICE, None), old);
        assert_eq!(keys.recipient(&old), ALICE);
        let new = keys.chat("+123", Some(BOB));
        assert_eq!(new, BOB);
        assert_eq!(keys.recipient(&new), BOB);
        for id in [Value::Null, json!("invalid"), json!(BOB)] {
            let e = json!({"sourceNumber":"+123","sourceUuid":id,"dataMessage":{
                "message":"hi","reaction":{"emoji":"x","targetSentTimestamp":1}}});
            let expected = (id == BOB).then(|| BOB.to_owned());
            assert_eq!(
                parse_envelope(&e, &OWN).as_ref().map(crate::chat_of),
                expected
            );
            assert_eq!(parse_reaction(&e, &OWN).map(|r| r.chat), expected);
        }
    }

    #[test]
    fn ambiguous_legacy_stores_are_not_bound() {
        for (chat, sender, id) in [
            ("+123", "+123", None),
            ("+123", "+123", Some(BOB)),
            ("+123", "+456", Some(BOB)),
            ("+456", "+456", Some(ALICE)),
            (ALICE, ALICE, Some(ALICE)),
        ] {
            let mut archive = crate::graph::Archive::default();
            history_row(&mut archive, "+123", "+123", Some(ALICE), 1);
            history_row(&mut archive, chat, sender, id, 2);
            let keys = DmBindings::from_history(&archive, MY_UUID);
            assert!(keys.chats.is_empty() && keys.recipients.is_empty());
        }
    }

    #[test]
    fn relay_requires_exact_wire_tags_in_utf16_before_trimming() {
        let parse = |text: &str, tags: Value| {
            parse_envelope(
                &json!({"sourceUuid":BOB,"dataMessage":{
                    "message":text,"groupInfo":{"groupId":"g"},"mentions":tags
                }}),
                &OWN,
            )
            .unwrap()
        };
        let text = " 😀\u{fffc} \u{fffc}";
        let bot = json!({"uuid":MY_UUID,"start":3,"length":1});
        let tag = json!({"uuid":ALICE,"name":"Alice","start":5,"length":1});
        let m = parse(text, json!([tag, bot]));
        assert!(m.mentions_bot);
        assert_eq!(crate::relay::tagged(&m, MY_UUID).unwrap().uuid, ALICE);
        for bad in [
            json!([bot]),
            json!([tag]),
            json!([bot, bot]),
            json!([bot, tag, tag]),
            json!([bot,{"uuid":ALICE,"length":1}]),
            json!([bot,{"uuid":ALICE,"start":5}]),
            json!([bot,{"uuid":ALICE,"start":5,"length":2}]),
            json!([bot,{"number":ALICE,"start":5,"length":1}]),
            json!([bot,{"name":"Alice","start":5,"length":1}]),
            json!([bot,{"uuid":ALICE,"start":-1,"length":1}]),
            json!([bot,{"uuid":ALICE,"start":4,"length":1}]),
            json!([bot,{"uuid":ALICE,"start":6,"length":1}]),
        ] {
            let m = parse(text, bad);
            assert!(m.mentions.is_empty() && !m.mentions_bot);
            assert!(crate::relay::tagged(&m, MY_UUID).is_none());
        }
        let shortcut = parse(" 😀\u{fffc} @Alice", json!([bot, tag]));
        assert!(crate::relay::tagged(&shortcut, MY_UUID).is_none());
    }

    #[test]
    fn test_group_message() {
        let m = parse_envelope(
            &env(
                r#"{"source":"+1987","sourceNumber":"+1987","sourceName":"Alice","timestamp":5,
                "dataMessage":{"timestamp":7,"message":"Hello group!",
                "groupInfo":{"groupId":"Z3JvdXA=","type":"DELIVER"}}}"#,
            ),
            &OWN,
        )
        .unwrap();
        assert_eq!(m.sender, "+1987");
        assert_eq!(m.sender_name.as_deref(), Some("Alice"));
        assert_eq!(m.text, "Hello group!");
        assert_eq!(
            m.timestamp, 7,
            "dataMessage timestamp is the one quotes refer to"
        );
        assert_eq!(m.group_id.as_deref(), Some("Z3JvdXA="));
        assert!(!m.mentions_bot);
    }

    /// The shape Signal sends once phone number privacy is on.
    #[test]
    fn test_null_source_number_falls_back_to_uuid() {
        let m = parse_envelope(
            &json!({"source":ALICE,"sourceNumber":null,"sourceUuid":ALICE,
                "sourceName":"Jerry","timestamp":10,"dataMessage":{"timestamp":10,"message":"Boom"}}),
            &OWN,
        )
        .expect("a null sourceNumber must not drop the message");
        assert_eq!(m.sender, ALICE);
        assert!(m.group_id.is_none());
    }

    #[test]
    fn test_nothing_to_answer() {
        for e in [
            r#"{"source":"+1","receiptMessage":{"when":1,"isRead":true}}"#,
            r#"{"source":"+1","typingMessage":{"action":"STARTED"}}"#,
            r#"{"source":"+1","dataMessage":{"reaction":{"emoji":"x"}}}"#,
            r#"{"source":"+1","dataMessage":{"message":"   "}}"#,
            r#"{"source":"+1","dataMessage":{"message":null}}"#,
            r#"{"source":"+1","syncMessage":{"sentMessage":{"message":"from my phone"}}}"#,
            r#"{"dataMessage":{"message":"no sender at all"}}"#,
        ] {
            assert!(
                parse_envelope(&env(e), &OWN).is_none(),
                "should ignore {}",
                e
            );
        }
    }

    #[test]
    fn test_own_messages_ignored_by_number_or_uuid() {
        let by_number = r#"{"sourceNumber":"+15550001111","dataMessage":{"message":"echo"}}"#;
        let by_uuid = r#"{"sourceNumber":null,"sourceUuid":"00000000-0000-0000-0000-000000000099",
            "dataMessage":{"message":"echo"}}"#;
        assert!(parse_envelope(&env(by_number), &OWN).is_none());
        assert!(parse_envelope(&env(by_uuid), &OWN).is_none());
    }

    #[test]
    fn test_mention_by_uuid_or_number() {
        for mention in [
            r#"{"uuid":"00000000-0000-0000-0000-000000000099","start":0,"length":1}"#,
            r#"{"number":"+15550001111","uuid":null,"start":0,"length":1}"#,
        ] {
            let e = format!(
                r#"{{"sourceNumber":"+1987","dataMessage":{{"message":"￼ summarize",
                "mentions":[{}],"groupInfo":{{"groupId":"g"}}}}}}"#,
                mention
            );
            let m = parse_envelope(&env(&e), &OWN).unwrap();
            assert!(m.mentions_bot, "{mention}");
            assert_eq!(m.opening_tag().unwrap().uuid, MY_UUID);
        }
    }

    #[test]
    fn a_number_fallback_belongs_to_its_own_wire_range_only() {
        let event = json!({"sourceUuid":ALICE,"dataMessage":{
            "groupInfo":{"groupId":"room"},"message":"\u{fffc} \u{fffc} stay",
            "mentions":[{"uuid":BOB,"number":ME,"start":2,"length":1},
                        {"uuid":ALICE,"start":0,"length":1}]
        }});
        let fallback = parse_envelope(&event, &[ME]).unwrap();
        assert!(fallback.mentions_bot);
        assert_eq!(fallback.opening_tag().unwrap().uuid, ALICE);
        assert_eq!(fallback.mentions[1].uuid, ME);
        let known = parse_envelope(&event, &OWN).unwrap();
        assert!(!known.mentions_bot);
        assert_eq!(known.mentions[1].uuid, BOB);
    }

    #[test]
    fn test_mention_of_someone_else_or_prefix_does_not_count() {
        let e = r#"{"sourceNumber":"+1987","dataMessage":{"message":"￼ hi",
            "mentions":[{"number":"+155500011112","uuid":"other"}],"groupInfo":{"groupId":"g"}}}"#;
        assert!(!parse_envelope(&env(e), &OWN).unwrap().mentions_bot);
    }

    #[test]
    fn test_mention_inside_quote_is_not_a_mention() {
        let e = r#"{"sourceNumber":"+1987","dataMessage":{"timestamp":12,"message":"what he said",
            "groupInfo":{"groupId":"g"},
            "quote":{"id":1,"author":"+1666","text":"￼ ping",
                     "mentions":[{"number":"+15550001111"}]}}}"#;
        let m = parse_envelope(&env(e), &OWN).unwrap();
        assert!(!m.mentions_bot);
        let q = m.quote.unwrap();
        assert_eq!((q.id, q.author.as_str()), (1, "+1666"));

        let e = r#"{"sourceNumber":"+1987","dataMessage":{"timestamp":13,"message":"￼ is this true?",
            "groupInfo":{"groupId":"g"},
            "quote":{"id":1,"authorNumber":null,"authorUuid":"u-9","text":"the moon is cheese","mentions":[]},
            "mentions":[{"number":"+15550001111","start":0,"length":1}]}}"#;
        let m = parse_envelope(&env(e), &OWN).unwrap();
        assert!(m.mentions_bot);
        let q = m.quote.unwrap();
        assert!(q.text.is_empty());
        assert_eq!(
            q.author, "u-9",
            "a null authorNumber falls through to the uuid"
        );
    }

    #[test]
    fn test_reactions_parsed_and_applied() {
        let e = r#"{"sourceNumber":"+1987","sourceUuid":"u-1","sourceName":"Eva","dataMessage":{
            "groupInfo":{"groupId":"g"},
            "reaction":{"emoji":"😂","targetAuthorNumber":"+1666","targetSentTimestamp":42,"isRemove":false}}}"#;
        let r = parse_reaction(&env(e), &OWN).unwrap();
        assert_eq!(
            (r.chat.as_str(), r.target_timestamp, r.emoji.as_str()),
            ("g", 42, "😂")
        );
        let mut m = Message::default();
        apply_reaction(&mut m, &r);
        apply_reaction(
            &mut m,
            &Reaction {
                emoji: "👍".into(),
                ..r.clone()
            },
        );
        assert_eq!(m.reactions.len(), 1, "one reaction per person");
        assert_eq!(m.reactions[0].2, "👍");
        apply_reaction(
            &mut m,
            &Reaction {
                remove: true,
                ..r.clone()
            },
        );
        assert!(m.reactions.is_empty());
        let own = r#"{"sourceNumber":"+15550001111","dataMessage":{"reaction":{"emoji":"x","targetSentTimestamp":1}}}"#;
        assert!(parse_reaction(&env(own), &OWN).is_none());
    }

    #[test]
    fn test_reply_to_the_bot_addresses_it() {
        let e = r#"{"sourceNumber":"+1987","dataMessage":{"timestamp":20,"message":"Cool, great, no notes.",
            "groupInfo":{"groupId":"g"},
            "quote":{"id":19,"authorNumber":"+15550001111","authorUuid":"00000000-0000-0000-0000-000000000099",
                     "text":"Oh good, the man who..."}}}"#;
        let m = parse_envelope(&env(e), &OWN).unwrap();
        assert!(m.mentions_bot, "a reply to the bot needs no tag");
        let mut conflicting = env(e);
        conflicting["dataMessage"]["quote"]["authorUuid"] = json!(ALICE);
        let m = parse_envelope(&conflicting, &OWN).unwrap();
        assert!(!m.mentions_bot);
        assert_eq!(m.quote.unwrap().author, ALICE);
        let e = r#"{"sourceNumber":"+1987","dataMessage":{"message":"lol","groupInfo":{"groupId":"g"},
            "quote":{"id":3,"authorNumber":"+1666","text":"someone else"}}}"#;
        assert!(!parse_envelope(&env(e), &OWN).unwrap().mentions_bot);
    }

    #[test]
    fn test_empty_quote_ignored() {
        let e = r#"{"sourceUuid":"00000000-0000-0000-0000-00000000000a","dataMessage":{"message":"re","quote":{"id":1,"text":""}}}"#;
        assert!(parse_envelope(&env(e), &OWN).unwrap().quote.is_none());
    }

    #[test]
    fn test_envelope_both_receive_modes() {
        let on_start =
            env(r#"{"jsonrpc":"2.0","method":"receive","params":{"envelope":{"source":"+1"}}}"#);
        let manual = env(
            r#"{"jsonrpc":"2.0","method":"receive","params":{"subscription":0,"result":{"envelope":{"source":"+2"}}}}"#,
        );
        let other = env(r#"{"jsonrpc":"2.0","method":"receiveError","params":{}}"#);
        assert_eq!(envelope(&on_start).unwrap()["source"].as_str(), Some("+1"));
        assert_eq!(envelope(&manual).unwrap()["source"].as_str(), Some("+2"));
        assert!(envelope(&other).is_none());
    }

    #[test]
    fn test_parse_groups_skips_pending_invites() {
        let r = env(
            r#"[{"id":"A=","name":"Family","isMember":true,"members":["+1","+2"]},
                {"id":"B=","name":"Work","isMember":true,
                 "members":[{"number":"+3","uuid":"u-3"},{"number":null,"uuid":"u-4"}]},
                {"id":"C=","name":"Invite","isMember":false,"members":[]}]"#,
        );
        let groups = parse_groups(&r);
        assert_eq!(groups.len(), 2, "pending invites are not groups we are in");
        assert_eq!(groups[0].id, "A=");
        assert_eq!(groups[1].name, "Work");
    }

    #[test]
    fn test_errors_never_name_anyone() {
        assert_eq!(
            redact_ids("Unregistered user +15550001111 / 00000000-0000-0000-0000-00000000ABCD"),
            "Unregistered user [id] / [id]"
        );
    }

    #[test]
    fn test_target_addressing() {
        let uuid = "00000000-0000-0000-0000-000000000099";
        assert_eq!(target("+a/b=", json!({})), json!({"groupId": "+a/b="}));
        assert_eq!(target("+1555", json!({})), json!({"recipient": ["+1555"]}));
        assert_eq!(target(uuid, json!({})), json!({"recipient": [uuid]}));
    }

    #[test]
    fn test_attachment_only_message() {
        let m = parse_envelope(
            &env(r#"{"source":"+1","sourceUuid":"00000000-0000-0000-0000-00000000000a","timestamp":5,"dataMessage":{"message":null,
                "attachments":[{"contentType":"image/png","filename":"iris.png","id":"Ab12_x.png","size":2048},
                               {"contentType":"image/png","id":"../state.enc","size":1}]}}"#),
            &OWN,
        )
        .unwrap();
        assert_eq!(m.text, "");
        assert_eq!(
            m.attachments,
            vec![Attachment {
                id: "Ab12_x.png".into(),
                content_type: "image/png".into(),
                filename: Some("iris.png".into()),
                size: 2048,
                voice_note: false,
            }],
            "ids that could leave the attachment directory are dropped"
        );
    }

    #[test]
    fn video_provenance_survives_without_bytes_but_never_view_once_or_quote_thumbnails() {
        let mut e = json!({"sourceUuid":"00000000-0000-4000-8000-000000000022",
            "dataMessage":{"timestamp":123,"groupInfo":{"groupId":"room","revision":5},
                "quote":{"id":12,"authorUuid":"other","attachments":[{"contentType":"video/mp4"}]},
                "attachments":[{"contentType":"video/mp4","id":null},
                    {"contentType":"application/octet-stream","filename":"film.MOV","id":"safe-id"},
                    {"contentType":"video/mp4","id":"../unsafe"}]}});
        let mut m = parse_envelope(&e, &OWN).unwrap();
        m.profile_labels(&Default::default());
        assert_eq!(attachment_ids(&e), ["safe-id"]);
        let source = m.original.as_ref().unwrap();
        assert_eq!((source.bytes, source.videos, source.images), (0, 2, 0));
        e["dataMessage"]["viewOnce"] = json!(true);
        assert!(parse_envelope(&e, &OWN).is_none());
    }

    #[test]
    fn test_sticker_message() {
        let m = parse_envelope(
            &env(r#"{"sourceUuid":"00000000-0000-0000-0000-00000000000a","timestamp":5,"dataMessage":{"sticker":{"packId":"0a1B","stickerId":3}}}"#),
            &OWN,
        )
        .unwrap();
        assert_eq!(m.sticker, Some(("0a1B".to_string(), 3)));
        let odd = r#"{"sourceUuid":"00000000-0000-0000-0000-00000000000a","dataMessage":{"sticker":{"packId":"../x","stickerId":3}}}"#;
        assert!(parse_envelope(&env(odd), &OWN).is_none());
    }

    #[test]
    fn test_attachment_ids_of_ignored_envelopes() {
        let e = env(
            r#"{"source":"+1","syncMessage":{"sentMessage":{"attachments":[{"id":"a1"}]}},
            "editMessage":{"dataMessage":{"attachments":[{"id":"a2"}]}}}"#,
        );
        assert_eq!(attachment_ids(&e), vec!["a2", "a1"]);
    }

    #[test]
    fn test_mentions_in_text_order() {
        let m = parse_envelope(
            &env(
                r#"{"source":"+1","sourceUuid":"su","sourceName":"Al","dataMessage":{
                "message":"\uFFFC hi \uFFFC","groupInfo":{"groupId":"g"},
                "mentions":[{"name":"Bo","uuid":"00000000-0000-0000-0000-00000000000b","start":5,"length":1},
                            {"name":"+1555","number":"+1555","uuid":"00000000-0000-0000-0000-00000000000a","start":0,"length":1}]}}"#,
            ),
            &OWN,
        )
        .unwrap();
        assert_eq!(m.sender_uuid.as_deref(), Some("su"));
        let names: Vec<&str> = m.mentions.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["+1555", "Bo"]);
    }

    fn people() -> Vec<(String, String)> {
        vec![
            ("Carol".to_string(), "uuid-c".to_string()),
            ("Bob Smith".to_string(), "uuid-j".to_string()),
        ]
    }

    #[test]
    fn test_find_mentions_plain() {
        let m = find_mentions("hi @Carol and @bob!", &people());
        assert_eq!(
            m,
            vec![(3, 6, "uuid-c".to_string()), (14, 4, "uuid-j".to_string())]
        );
    }

    #[test]
    fn a_shared_profile_name_or_first_name_is_not_an_address() {
        let members = [
            ("Alex".into(), "a".into()),
            ("Alex".into(), "b".into()),
            ("Alex Taylor".into(), "c".into()),
        ];
        assert!(find_mentions("@Alex are you there?", &members).is_empty());
        assert_eq!(
            find_mentions("@Alex Taylor!", &members),
            vec![(0, 12, "c".to_owned())]
        );
    }

    #[test]
    fn test_find_mentions_ignores_unknown_and_partial() {
        assert!(find_mentions("@everyone @Carols mail@x", &people()).is_empty());
    }

    #[test]
    fn test_send_params_style_and_tag_the_rendered_text() {
        // "**Ahoj** 😀 " renders as "Ahoj 😀 " (the emoji is 2 UTF-16 units), so the tag starts at 8
        let p = send_params("Z3JvdXA=", "**Ahoj** 😀 @Bob Smith", &people());
        assert_eq!(
            p,
            json!({
                "groupId": "Z3JvdXA=",
                "message": "Ahoj 😀 \u{fffc}",
                "textStyle": ["0:4:BOLD"],
                "mention": ["8:1:uuid-j"],
            })
        );
        let plain = send_params("+1555", "hi", &[]);
        assert_eq!(plain, json!({"recipient": ["+1555"], "message": "hi"}));
        let p = send_params("Z3JvdXA=", "@Bob Smith /introduce", &people());
        assert_eq!(p["message"], "\u{fffc} /introduce");
        assert_eq!(p["mention"], json!(["0:1:uuid-j"]));
        let p = send_params("Z3JvdXA=", "😀 **@Carol and @Bob** _here_", &people());
        assert_eq!(p["message"], "😀 \u{fffc} and \u{fffc} here");
        assert_eq!(p["mention"], json!(["3:1:uuid-c", "9:1:uuid-j"]));
        assert_eq!(p["textStyle"], json!(["3:7:BOLD", "11:4:ITALIC"]));
    }

    // ── markdown → text styles ──

    #[test]
    fn test_styles_basic() {
        let (t, s) = markdown_to_styles("**Chat Summary**\n\nSome _italic_ and `code`.");
        assert_eq!(t, "Chat Summary\n\nSome italic and code.");
        assert_eq!(s, vec!["0:12:BOLD", "19:6:ITALIC", "30:4:MONOSPACE"]);
    }

    #[test]
    fn test_styles_nested_and_others() {
        let (t, s) = markdown_to_styles("**a _b_ c** ~gone~ ||secret||");
        assert_eq!(t, "a b c gone secret");
        assert_eq!(
            s,
            vec![
                "2:1:ITALIC",
                "0:5:BOLD",
                "6:4:STRIKETHROUGH",
                "11:6:SPOILER"
            ]
        );
    }

    #[test]
    fn test_styles_leave_non_markup_alone() {
        for plain in [
            "2*3*4 = 24",
            "snake_case_name",
            "* bullet one\n* bullet two",
            "a * b * c",
            "unclosed **bold",
            "split *across\nlines*",
            "price ~5 to ~7 dollars",
        ] {
            let (t, s) = markdown_to_styles(plain);
            assert_eq!(t, plain, "text changed for {:?}", plain);
            assert!(s.is_empty(), "styled {:?}: {:?}", plain, s);
        }
    }

    #[test]
    fn test_styles_count_utf16_units() {
        // 😀 is two UTF-16 units, é is one.
        let (t, s) = markdown_to_styles("😀 é **bold**");
        assert_eq!(t, "😀 é bold");
        assert_eq!(s, vec!["5:4:BOLD"]);
    }

    #[test]
    fn test_styles_monospace_content_is_literal() {
        let (t, s) = markdown_to_styles("`**not bold**`");
        assert_eq!(t, "**not bold**");
        assert_eq!(s, vec!["0:12:MONOSPACE"]);
    }
}
