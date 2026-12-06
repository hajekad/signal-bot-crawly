//! Signal over a signal-cli daemon: envelope parsing and the calls the bot makes.

use crate::json::{self, Value};
use crate::rpc::Rpc;

/// A Signal group the account belongs to.
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    /// Base64 group id, the same value envelopes carry in `groupInfo.groupId`.
    pub id: String,
}

/// A quoted/replied-to message.
#[derive(Debug, Clone)]
pub struct Quote {
    /// Timestamp of the quoted message, which is how Signal identifies it.
    pub id: i64,
    pub text: String,
    pub author: String,
}

/// A text message someone sent.
#[derive(Debug, Clone)]
pub struct Message {
    /// Phone number when Signal shares it, otherwise the sender's UUID.
    pub sender: String,
    pub sender_name: Option<String>,
    pub text: String,
    pub timestamp: i64,
    pub group_id: Option<String>,
    pub mentions_bot: bool,
    pub quote: Option<Quote>,
}

/// Where a reply goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Thread {
    Group(String),
    Dm(String),
}

impl Message {
    pub fn thread(&self) -> Thread {
        match &self.group_id {
            Some(id) => Thread::Group(id.clone()),
            None => Thread::Dm(self.sender.clone()),
        }
    }
}

/// The envelope inside a `receive` notification. Manual receive mode
/// (`subscribeReceive`) wraps it one level deeper than on-start mode.
pub fn envelope(notification: &Value) -> Option<&Value> {
    if notification.get("method").as_str() != Some("receive") {
        return None;
    }
    let params = notification.get("params");
    let env = params.get("envelope");
    let env = if env.is_null() {
        params.get("result").get("envelope")
    } else {
        env
    };
    (!env.is_null()).then_some(env)
}

/// A text message somebody else sent, or None for receipts, typing, reactions,
/// sync transcripts of our own sends, and empty bodies.
///
/// `own_ids` are the account's number and UUID: messages from them are ignored,
/// and a mention of either addresses the bot.
pub fn parse_envelope(env: &Value, own_ids: &[&str]) -> Option<Message> {
    let dm = env.get("dataMessage");
    let text = dm.get("message").as_str()?.trim().to_string();
    if text.is_empty() {
        return None;
    }
    // With phone number privacy, sourceNumber is null and the UUID is all there is.
    let sender = env.first_str(&["sourceNumber", "source", "sourceUuid"])?;
    let is_own = |id: &str| {
        own_ids
            .iter()
            .any(|o| !o.is_empty() && o.eq_ignore_ascii_case(id))
    };
    if is_own(&sender) || env.first_str(&["sourceUuid"]).is_some_and(|u| is_own(&u)) {
        return None;
    }
    // Only the message's own mentions: a quoted message carries its own array,
    // and quoting someone who mentioned the bot is not addressing it.
    let mentions_bot = dm.get("mentions").as_array().iter().any(|m| {
        ["number", "uuid"]
            .iter()
            .filter_map(|k| m.get(k).as_str())
            .any(is_own)
    });
    Some(Message {
        sender,
        sender_name: env.first_str(&["sourceName"]),
        text,
        timestamp: dm
            .get("timestamp")
            .as_i64()
            .or_else(|| env.get("timestamp").as_i64())
            .unwrap_or(0),
        group_id: dm.get("groupInfo").first_str(&["groupId"]),
        mentions_bot,
        quote: parse_quote(dm.get("quote")),
    })
}

fn parse_quote(q: &Value) -> Option<Quote> {
    let text = q.get("text").as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(Quote {
        id: q.get("id").as_i64().unwrap_or(0),
        text: text.to_string(),
        author: q
            .first_str(&["authorNumber", "author", "authorUuid"])
            .unwrap_or_else(|| "unknown".to_string()),
    })
}

/// Groups from a `listGroups` result, skipping groups the account is not
/// (yet) a member of.
pub fn parse_groups(result: &Value) -> Vec<Group> {
    result
        .as_array()
        .iter()
        .filter(|g| g.get("isMember").as_bool() != Some(false))
        .filter_map(|g| {
            let id = g.first_str(&["id"])?;
            Some(Group {
                name: g
                    .first_str(&["name"])
                    .unwrap_or_else(|| "(unnamed)".to_string()),
                id,
            })
        })
        .collect()
}

/// `"groupId":"…"` or `"recipient":["…"]`, the addressing every send-like call takes.
fn target(thread: &Thread) -> String {
    match thread {
        Thread::Group(id) => format!(r#""groupId":"{}""#, json::escape(id)),
        Thread::Dm(who) => format!(r#""recipient":["{}"]"#, json::escape(who)),
    }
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

/// Send text, with markdown rendered as Signal text styles. Returns the sent timestamp.
pub fn send(rpc: &mut Rpc, thread: &Thread, markdown: &str) -> Result<i64, String> {
    let (text, styles) = markdown_to_styles(markdown);
    let styles = if styles.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = styles
            .iter()
            .map(|s| format!("\"{}\"", json::escape(s)))
            .collect();
        format!(r#","textStyle":[{}]"#, quoted.join(","))
    };
    let params = format!(
        r#"{{{},"message":"{}"{}}}"#,
        target(thread),
        json::escape(&text),
        styles
    );
    let res = rpc.call("send", &params)?;
    Ok(res.get("timestamp").as_i64().unwrap_or(0))
}

/// Send a PNG as an attachment, with a caption.
pub fn send_image(rpc: &mut Rpc, thread: &Thread, caption: &str, png: &[u8]) -> Result<(), String> {
    let params = format!(
        r#"{{{},"message":"{}","attachments":["data:image/png;filename=image.png;base64,{}"]}}"#,
        target(thread),
        json::escape(caption),
        crate::base64::encode(png)
    );
    rpc.call("send", &params).map(|_| ())
}

/// Best effort: Signal clears the indicator after about 15 seconds on its own.
pub fn typing(rpc: &mut Rpc, thread: &Thread, stop: bool) {
    let params = format!(r#"{{{},"stop":{}}}"#, target(thread), stop);
    if let Err(e) = rpc.call("sendTyping", &params) {
        eprintln!("Typing indicator failed: {}", e);
    }
}

/// Best effort: tells the sender the bot picked their message up.
pub fn read_receipt(rpc: &mut Rpc, sender: &str, timestamp: i64) {
    let params = format!(
        r#"{{"recipient":"{}","targetTimestamp":{},"type":"read"}}"#,
        json::escape(sender),
        timestamp
    );
    if let Err(e) = rpc.call("sendReceipt", &params) {
        eprintln!("Read receipt failed: {}", e);
    }
}

pub fn list_groups(rpc: &mut Rpc) -> Result<Vec<Group>, String> {
    rpc.call("listGroups", "").map(|r| parse_groups(&r))
}

/// Starts delivery when the daemon runs with `--receive-mode=manual`. Messages
/// stay queued on Signal's servers until a client subscribes, so a bot restart
/// loses nothing. On an on-start daemon the call fails harmlessly.
pub fn subscribe(rpc: &mut Rpc) -> Result<(), String> {
    rpc.call("subscribeReceive", "").map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "+15550001111";
    const MY_UUID: &str = "00000000-0000-0000-0000-000000000099";
    const OWN: [&str; 2] = [ME, MY_UUID];

    fn env(s: &str) -> Value {
        json::parse(s).unwrap()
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
        assert_eq!(m.thread(), Thread::Group("Z3JvdXA=".into()));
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
        assert_eq!(m.thread(), Thread::Dm("f33b-uuid".into()));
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
        assert_eq!(
            envelope(&on_start).unwrap().get("source").as_str(),
            Some("+1")
        );
        assert_eq!(
            envelope(&manual).unwrap().get("source").as_str(),
            Some("+2")
        );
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
    fn test_target_addressing() {
        assert_eq!(
            target(&Thread::Group("a+b/=".into())),
            r#""groupId":"a+b/=""#
        );
        assert_eq!(target(&Thread::Dm("+1".into())), r#""recipient":["+1"]"#);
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
