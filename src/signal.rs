//! Signal over a signal-cli daemon: envelope parsing and the calls the bot makes.

use crate::rpc::{Endpoint, Event, Rpc};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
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

/// A message someone sent: text, files, or both.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Message {
    #[serde(default)]
    pub group_revision: Option<u32>,
    /// Signal timer on this message. None for our own sends (inherit chat timer).
    pub ttl: Option<u64>,
    /// Phone number when Signal shares it, otherwise the sender's UUID.
    pub sender: String,
    pub sender_name: Option<String>,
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

/// A reaction somebody else made, or None for anything else.
pub fn parse_reaction(env: &Value, own_ids: &[&str]) -> Option<Reaction> {
    let dm = &env["dataMessage"];
    let r = &dm["reaction"];
    if !r.is_object() {
        return None;
    }
    let by = first_str(env, &["sourceUuid", "sourceNumber", "source"])?;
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
    let sender = first_str(env, &["sourceNumber", "source", "sourceUuid"])?;
    Some(Reaction {
        chat: first_str(&dm["groupInfo"], &["groupId"]).unwrap_or(sender),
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
pub fn send_reaction(to: &str, emoji: &str, target: &Message) -> Result<(), String> {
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
    call("sendReaction", params).map(|_| ())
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
    /// A chat id as the bot keys its state: a phone number or UUID is a DM, anything else
    /// a base64 group id.
    pub fn of(id: &str) -> Thread {
        let phone =
            id.len() > 1 && id.starts_with('+') && id[1..].chars().all(|c| c.is_ascii_digit());
        let uuid = id.len() == 36
            && id.matches('-').count() == 4
            && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        if phone || uuid {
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
    rpc.next_event()
}

/// The next already-arrived notification, without waiting a full polling tick.
pub fn next_event_now() -> Result<Event, String> {
    let client = CLIENT.get().ok_or("not connected to signal-cli")?;
    let mut rpc = client.lock().unwrap_or_else(|e| e.into_inner());
    rpc.next_event_now()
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
    let sender = first_str(env, &["sourceNumber", "source", "sourceUuid"])?;
    let is_own = |id: &str| {
        own_ids
            .iter()
            .any(|o| !o.is_empty() && o.eq_ignore_ascii_case(id))
    };
    let sender_uuid = first_str(env, &["sourceUuid"]);
    if is_own(&sender) || sender_uuid.as_deref().is_some_and(is_own) {
        return None;
    }
    // Only the message's own mentions: a quoted message carries its own array,
    // and quoting someone who mentioned the bot is not addressing it.
    let tagged = dm["mentions"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    // A swipe-reply to one of the bot's messages speaks to it just like a tag does
    let replies_to_bot = ["authorNumber", "authorUuid", "author"]
        .iter()
        .filter_map(|k| dm["quote"][*k].as_str())
        .any(is_own);
    let mentions_bot = replies_to_bot
        || tagged.iter().any(|m| {
            ["number", "uuid"]
                .iter()
                .filter_map(|k| m[*k].as_str())
                .any(is_own)
        });
    let mut mentions: Vec<(i64, Mention)> = tagged
        .iter()
        .filter_map(|m| {
            let uuid = first_str(m, &["uuid", "number"])?;
            let name = first_str(m, &["name", "number"]).unwrap_or_else(|| uuid.clone());
            Some((m["start"].as_i64().unwrap_or(0), Mention { name, uuid }))
        })
        .collect();
    mentions.sort_by_key(|(start, _)| *start);
    let voice_note = text.is_empty() && attachments.iter().any(|a| a.voice_note);
    Some(Message {
        ttl: dm["expiresInSeconds"].as_u64(),
        voice_note,
        sender,
        sender_name: first_str(env, &["sourceName"]),
        text,
        timestamp: dm["timestamp"]
            .as_i64()
            .or_else(|| env["timestamp"].as_i64())
            .unwrap_or(0),
        group_id: first_str(&dm["groupInfo"], &["groupId"]),
        group_revision: dm["groupInfo"]["revision"]
            .as_u64()
            .and_then(|n| n.try_into().ok()),
        mentions_bot,
        // Match the same account key used by send_and_record_as.
        quote: parse_quote(&dm["quote"]).map(|mut q| {
            if replies_to_bot {
                q.author = crate::bot_identity().0.clone();
            }
            q
        }),
        sender_uuid,
        mentions: mentions.into_iter().map(|(_, m)| m).collect(),
        attachments,
        reactions: Vec::new(),
        sticker,
    })
}

fn parse_quote(q: &Value) -> Option<Quote> {
    let text = q["text"].as_str().unwrap_or_default().trim();
    if text.is_empty()
        && (q["id"].as_i64().is_none()
            || first_str(q, &["authorUuid", "authorNumber", "author"]).is_none())
    {
        return None;
    }
    Some(Quote {
        id: q["id"].as_i64().unwrap_or(0),
        text: text.to_string(),
        author: first_str(q, &["authorUuid", "authorNumber", "author"])
            .unwrap_or_else(|| "unknown".to_string()),
    })
}

/// Files attached to the message itself (not those inside a quoted message).
fn parse_attachments(list: &Value) -> Vec<Attachment> {
    list.as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| {
            let id = a["id"].as_str()?;
            if !is_safe_attachment_id(id) {
                return None;
            }
            Some(Attachment {
                id: id.to_string(),
                content_type: a["contentType"].as_str().unwrap_or("").to_string(),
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
        ids.extend(parse_attachments(list).into_iter().map(|a| a.id));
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
        Thread::Dm(who) => params["recipient"] = json!([who]),
    }
    params
}

/// Signal's text styles for a message, with the markdown markers removed.
/// The REST gateway's `text_mode: styled` used to do this; signal-cli takes
/// explicit `start:length:STYLE` ranges in UTF-16 units instead.
pub fn markdown_to_styles(input: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut pos16 = 0usize;
    let mut styles = Vec::new();
    render(input, &mut out, &mut pos16, &mut styles);
    let styles = styles
        .into_iter()
        .map(|(start, len, style)| format!("{}:{}:{}", start, len, style))
        .collect();
    (out, styles)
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
        let rest = &lower[at + 1..];
        let hit = names.iter().find(|(n, _)| {
            rest.starts_with(n.as_str())
                && !rest[n.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric())
        });
        if let Some((n, uuid)) = hit {
            let end = at + 1 + n.len();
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
    let (text, styles) = markdown_to_styles(markdown);
    let mut params = target(to, json!({ "message": text }));
    if !styles.is_empty() {
        params["textStyle"] = json!(styles);
    }
    let mentions: Vec<String> = find_mentions(&text, people)
        .into_iter()
        .map(|(start, len, uuid)| format!("{}:{}:{}", start, len, uuid))
        .collect();
    if !mentions.is_empty() {
        params["mention"] = json!(mentions);
    }
    params
}

/// Send text, with markdown rendered as Signal text styles.
pub fn send_message(to: &str, markdown: &str) -> Result<(), String> {
    send_message_tagging(to, markdown, &[])
}

/// Send a message, turning "@Name" for anyone in `people` (name, uuid) into a real tag.
pub fn send_message_tagging(
    to: &str,
    markdown: &str,
    people: &[(String, String)],
) -> Result<(), String> {
    send_and_record(to, send_params(to, markdown, people), None, people)
}

/// Like `send_message_tagging`, as a swipe-reply to `reply_to`, so the chain shows in Signal
/// and the bot can follow it later.
pub fn send_reply_tagging(
    to: &str,
    markdown: &str,
    people: &[(String, String)],
    reply_to: &Message,
) -> Result<(), String> {
    let mut params = send_params(to, markdown, people);
    let author = reply_to
        .sender_uuid
        .clone()
        .unwrap_or_else(|| reply_to.sender.clone());
    let quoted: String = reply_to.text.chars().take(200).collect();
    params["quoteTimestamp"] = json!(reply_to.timestamp);
    params["quoteAuthor"] = json!(author);
    params["quoteMessage"] = json!(quoted);
    let quote = Quote {
        id: reply_to.timestamp,
        text: reply_to.text.clone(),
        author,
    };
    send_and_record(to, params, Some(quote), people)
}

/// Messages the bot sent since the last `take_sent`, with their chat, for the reply-chain
/// archive (memory only).
static SENT: Mutex<Vec<crate::crypto::Private>> = Mutex::new(Vec::new());

fn send_and_record(
    to: &str,
    params: Value,
    quote: Option<Quote>,
    people: &[(String, String)],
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
    send_and_record_as(to, params, quote, text, mentions)
}

/// Like `send_and_record`, archiving `text` as what the message says.
fn send_and_record_as(
    to: &str,
    params: Value,
    quote: Option<Quote>,
    text: String,
    mentions: Vec<Mention>,
) -> Result<(), String> {
    let res = call("send", params)?;
    if let Some(timestamp) = res["timestamp"].as_i64().filter(|_| !text.is_empty()) {
        let (uuid, name) = crate::bot_identity();
        SENT.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(crate::crypto::Private::new(&(
                to.to_string(),
                Message {
                    group_revision: None,
                    ttl: None,
                    sender: uuid.clone(),
                    sender_name: Some(name.clone()),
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
            )));
    }
    Ok(())
}

/// The bot's own messages sent since the last call, as (chat, message).
pub fn take_sent() -> impl Iterator<Item = (String, Message)> {
    std::mem::take(&mut *SENT.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .map(|m| m.read())
}

/// Send an image as an attachment, with a caption.
pub fn send_image(to: &str, caption: &str, png: &[u8]) -> Result<(), String> {
    send_images(to, caption, &[("image.png".to_string(), png.to_vec())])
}

/// Send several images in one message (shown as an album, in order), each as (file name, bytes).
pub fn send_images(to: &str, caption: &str, images: &[(String, Vec<u8>)]) -> Result<(), String> {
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
    send_files(to, caption, &files)
}

/// Send files in one message, each as (file name, MIME type, bytes).
pub fn send_files(
    to: &str,
    caption: &str,
    files: &[(String, &str, Vec<u8>)],
) -> Result<(), String> {
    use base64::prelude::*;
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
    send_and_record_as(to, params, None, text.to_owned(), Vec::new())
}

/// A voice message (AAC), as a swipe-reply to `reply_to` when given. `spoken` is what it
/// says, kept for the reply-chain archive.
pub fn send_voice_note(
    to: &str,
    aac: &[u8],
    spoken: &str,
    reply_to: Option<&Message>,
) -> Result<(), String> {
    use base64::prelude::*;
    let mut params = target(to, json!({}));
    params["attachments"] = json!([format!(
        "data:audio/aac;filename=voice.aac;base64,{}",
        BASE64_STANDARD.encode(aac)
    )]);
    params["voiceNote"] = json!(true);
    let quote = reply_to.map(|r| {
        let author = r.sender_uuid.clone().unwrap_or_else(|| r.sender.clone());
        params["quoteTimestamp"] = json!(r.timestamp);
        params["quoteAuthor"] = json!(author);
        params["quoteMessage"] = json!(r.text.chars().take(200).collect::<String>());
        Quote {
            id: r.timestamp,
            text: r.text.clone(),
            author,
        }
    });
    send_and_record_as(
        to,
        params,
        quote,
        format!("[voice message] {}", spoken),
        Vec::new(),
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
        Thread::Dm(who) => params["recipient"] = json!(who),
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

/// What someone filled in on their Signal profile: (field, value) pairs, empty ones left out.
/// Never their number, UUID or username: those reach them, so they stay private.
pub fn profile_details(person: &str) -> Vec<(&'static str, String)> {
    let Ok(Value::Array(found)) = call(
        "listContacts",
        json!({ "recipient": [person], "allRecipients": true }),
    ) else {
        return Vec::new();
    };
    let Some(c) = found.first() else {
        return Vec::new();
    };
    let p = &c["profile"];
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

/// The name on an account's own Signal profile (`me` is its number), if it has one.
pub fn own_profile_name(me: &str) -> Option<String> {
    let found = call(
        "listContacts",
        json!({ "recipient": [me], "allRecipients": true }),
    )
    .ok()?;
    let p = &found.as_array()?.first()?["profile"];
    let name = [p["givenName"].as_str(), p["familyName"].as_str()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!name.is_empty()).then_some(name)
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

/// Set the account's profile picture from an image file signal-cli can read.
pub fn set_avatar(path: &str) -> Result<(), String> {
    call("updateProfile", json!({ "avatar": path })).map(|_| ())
}

/// Everyone signal-cli knows, by UUID and number: their profile or contact name.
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
        let name = [c["name"].as_str().unwrap_or(""), profile.trim()]
            .into_iter()
            .map(str::trim)
            .find(|n| !n.is_empty())
            .map(str::to_string);
        let Some(name) = name else { continue };
        for id in [c["uuid"].as_str(), c["number"].as_str()]
            .into_iter()
            .flatten()
        {
            names.insert(id.to_string(), name.clone());
        }
    }
    names
}

pub fn list_groups() -> Result<Vec<Group>, String> {
    call("listGroups", Value::Null).map(|r| parse_groups(&r))
}

/// One-off deliveries don't become ordinary assistant history in either chat.
pub fn isolated_dm(uuid: &str, body: &str) -> Option<i64> {
    if !is_aci(uuid) {
        return None;
    }
    call("send", json!({"recipient":[uuid],"message":body})).ok()?["timestamp"].as_i64()
}

pub fn is_aci(s: &str) -> bool {
    s.len() == 36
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
    let rev = |k: &str| u32::try_from(r[k].as_u64()?).ok();
    let start = rev("memberJoined")?.max(rev("botJoined")?);
    let end = rev("revision")?;
    (start <= end).then_some((start, end))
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
            list.iter()
                .find(|a| a["number"].as_str() == Some(phone))
                .and_then(|a| first_str(a, &["uuid", "aci"]))
        });
        if found.is_some() {
            return found;
        }
    }
    let status = call("getUserStatus", json!({ "recipient": [phone] })).ok()?;
    status
        .as_array()?
        .iter()
        .find_map(|s| first_str(s, &["uuid"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "+15550001111";
    const MY_UUID: &str = "00000000-0000-0000-0000-000000000099";
    const OWN: [&str; 2] = [ME, MY_UUID];

    fn env(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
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
            &env(r#"{"source":"f33b-uuid","sourceNumber":null,"sourceUuid":"f33b-uuid",
                "sourceName":"Jerry","timestamp":10,"dataMessage":{"timestamp":10,"message":"Boom"}}"#),
            &OWN,
        )
        .expect("a null sourceNumber must not drop the message");
        assert_eq!(m.sender, "f33b-uuid");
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
            assert!(
                parse_envelope(&env(&e), &OWN).unwrap().mentions_bot,
                "{}",
                mention
            );
        }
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
            "mentions":[{"number":"+15550001111"}]}}"#;
        let m = parse_envelope(&env(e), &OWN).unwrap();
        assert!(m.mentions_bot);
        let q = m.quote.unwrap();
        assert_eq!(q.text, "the moon is cheese");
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
        let e = r#"{"sourceNumber":"+1987","dataMessage":{"message":"lol","groupInfo":{"groupId":"g"},
            "quote":{"id":3,"authorNumber":"+1666","text":"someone else"}}}"#;
        assert!(!parse_envelope(&env(e), &OWN).unwrap().mentions_bot);
    }

    #[test]
    fn test_empty_quote_ignored() {
        let e =
            r#"{"sourceNumber":"+1987","dataMessage":{"message":"re","quote":{"id":1,"text":""}}}"#;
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
            &env(r#"{"source":"+1","sourceUuid":"su","timestamp":5,"dataMessage":{"message":null,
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
    fn test_sticker_message() {
        let m = parse_envelope(
            &env(r#"{"source":"+1","timestamp":5,"dataMessage":{"sticker":{"packId":"0a1B","stickerId":3}}}"#),
            &OWN,
        )
        .unwrap();
        assert_eq!(m.sticker, Some(("0a1B".to_string(), 3)));
        let odd = r#"{"source":"+1","dataMessage":{"sticker":{"packId":"../x","stickerId":3}}}"#;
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
                "mentions":[{"name":"Bo","uuid":"ub","start":5,"length":1},
                            {"name":"+1555","number":"+1555","uuid":"uc","start":0,"length":1}]}}"#,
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
                "message": "Ahoj 😀 @Bob Smith",
                "textStyle": ["0:4:BOLD"],
                "mention": ["8:10:uuid-j"],
            })
        );
        let plain = send_params("+1555", "hi", &[]);
        assert_eq!(plain, json!({"recipient": ["+1555"], "message": "hi"}));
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
