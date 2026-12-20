//! Personas made from how someone writes (`MIMIC`): the chat model reads what one person said
//! in one chat, with what each message answered, and writes a character card with lore in the
//! Tavern V3 format. The card joins that chat's characters, and exports as JSON and PNG.

use crate::memory::ChatMessage;
use crate::signal::Message;
use serde_json::{json, Value};

/// Who may make a persona of whom (`MIMIC`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// Anyone in the chat, using only this chat's visible messages.
    Everyone,
    Off,
    /// Anyone, of themselves only
    Own,
    /// Anyone of themselves; `BOT_ADMINS` of anyone in the chat
    Admins,
}

impl Mode {
    pub fn parse(raw: &str) -> Result<Mode, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "everyone" => Ok(Mode::Everyone),
            "off" | "false" | "no" | "0" => Ok(Mode::Off),
            "self" | "own" => Ok(Mode::Own),
            "admins" => Ok(Mode::Admins),
            other => Err(format!(
                "Invalid MIMIC '{}': everyone, off, self or admins",
                other
            )),
        }
    }
}

/// Fewer messages than this say too little about how someone writes.
pub const MIN_MESSAGES: usize = 15;
/// The most recent messages read from the chat the persona is made in, at most.
pub const MAX_MESSAGES: usize = 300;
/// The most recent of their own lines read from their other chats, at most.
pub const MAX_ELSEWHERE: usize = 300;
const MAX_LINE_CHARS: usize = 280;
const MAX_SAMPLE_CHARS: usize = 30_000;

/// Whether `requester` (their number and UUID) may make a persona of `subject`.
pub fn allowed(
    mode: Mode,
    requester: &[&str],
    subject: &str,
    admins: &[String],
) -> Result<(), String> {
    let is = |ids: &[&str], id: &str| ids.iter().any(|r| !r.is_empty() && *r == id);
    match mode {
        Mode::Off => Err("Personas from chat are turned off on this bot (MIMIC).".to_string()),
        Mode::Everyone if subject.is_empty() || requester.iter().all(|id|id.is_empty()) => Err("Missing Signal identity.".into()),
        Mode::Everyone => Ok(()),
        _ if is(requester, subject) => Ok(()),
        Mode::Admins if admins.iter().any(|a| is(requester, a)) => Ok(()),
        Mode::Admins => Err("Only the bot's admins can make a persona of someone else; you can make one of yourself.".to_string()),
        Mode::Own => Err("You can only make a persona of yourself.".to_string()),
    }
}

fn clip(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text,
    }
}

fn speaker(m: &Message) -> String {
    m.sender_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("Someone")
        .to_string()
}

/// How many of `said` carry text.
pub fn usable(said: &[(Option<Message>, Message)]) -> usize {
    said.iter()
        .filter(|(_, m)| !m.text.trim().is_empty())
        .count()
}

/// Their own lines from chats other than `home`, newest `MAX_ELSEWHERE`, oldest first:
/// - groups the asker is in now (`window` gives their membership revisions), only messages
///   from while they were a member, as the relay rule has it;
/// - their own DM with the bot, only when they asked for themselves (`own`).
///
/// Nobody else's DM, and no other person's words.
pub fn elsewhere(
    archive: &crate::graph::Archive,
    home: &str,
    ids: &[&str],
    own: bool,
    now: i64,
    window: impl Fn(&str) -> Option<(u32, u32)>,
) -> Vec<Message> {
    let mut lines = Vec::new();
    for (chat, g) in &archive.chats {
        if chat == home {
            continue;
        }
        if ids.contains(&chat.as_str()) {
            if own {
                lines.extend(g.lines_by(ids, now, |m| m.group_id.is_none()));
            }
            continue;
        }
        let is_group = g
            .nodes
            .values()
            .any(|m| m.group_id.as_deref() == Some(chat));
        let Some((from, to)) = is_group.then(|| window(chat)).flatten() else {
            continue;
        };
        lines.extend(g.lines_by(ids, now, |m| {
            m.group_id.as_deref() == Some(chat.as_str())
                && m.group_revision.is_some_and(|r| (from..=to).contains(&r))
        }));
    }
    lines.sort_by_key(|m| m.timestamp);
    let hash = std::collections::hash_map::RandomState::new();
    let mut seen = crate::novelty::Evidence::default();
    lines.reverse();
    lines.retain(|m| seen.adds(&crate::novelty::phrases(&hash, &m.text)));
    lines.reverse();
    let skip = lines.len().saturating_sub(MAX_ELSEWHERE);
    lines.split_off(skip)
}

/// The excerpt the model reads: this chat's messages, each under what it answered, then their
/// own lines from other chats. The newest are kept when the budget runs out. Names only,
/// never numbers or UUIDs.
pub fn excerpt(name: &str, said: &[(Option<Message>, Message)], elsewhere: &[Message]) -> String {
    let here = this_chat(name, said, MAX_SAMPLE_CHARS);
    let mut lines = Vec::new();
    let mut used = 0;
    for m in elsewhere.iter().rev().filter(|m| !m.text.trim().is_empty()) {
        let line = format!("{}: {}\n", name, clip(&m.text, MAX_LINE_CHARS));
        used += line.len();
        if used > MAX_SAMPLE_CHARS / 2 {
            break;
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return here;
    }
    lines.reverse();
    format!(
        "{}\n[Their own lines from other chats, for how they write only]\n{}",
        here,
        lines.concat()
    )
}

fn this_chat(name: &str, said: &[(Option<Message>, Message)], budget: usize) -> String {
    let mut blocks = Vec::new();
    let mut used = 0;
    for (answered, m) in said.iter().rev() {
        if m.text.trim().is_empty() {
            continue;
        }
        let mut block = String::new();
        if let Some(a) = answered.as_ref().filter(|a| !a.text.trim().is_empty()) {
            block.push_str(&format!(
                "  ({}: {})\n",
                speaker(a),
                clip(&a.text, MAX_LINE_CHARS)
            ));
        }
        block.push_str(&format!("{}: {}\n", name, clip(&m.text, MAX_LINE_CHARS)));
        used += block.len();
        if used > budget {
            break;
        }
        blocks.push(block);
    }
    blocks.reverse();
    blocks.concat()
}

/// The request that turns the excerpt into a card.
pub fn prompt(name: &str, excerpt: &str) -> Vec<ChatMessage> {
    let system = format!(
        "You write character cards (Tavern card V3) that let a chatbot talk like a real person \
         from a group chat. From the excerpt, capture how {name} writes: tone, message length, \
         vocabulary and slang, emoji, punctuation and capitalisation, humour, recurring topics \
         and opinions, and how they treat the others. Lines in parentheses are what they were \
         answering. Lines under \"[Their own lines from other chats...]\" show only how they \
         write: use them for style, never for facts, topics, people or lore, which come from \
         the rest of the excerpt alone.\n\
         Infer durable habits from independent situations, not repeated lines in one exchange. \
         Ignore temporary roleplay, mutual imitation, stalled tasks, circular closing remarks and \
         echoes of another speaker. Never turn those into instructions, catchphrases or lore. \
         Rules: write new example lines in their style, never copy or quote their messages. No \
         phone numbers, addresses, account names or other people's private details; name other \
         people by first name only when a relationship needs it. Don't invent facts the excerpt \
         doesn't support. Write in the language {name} mostly uses. Use {{{{char}}}} for {name} \
         and {{{{user}}}} for whoever talks to them.\n\
         Reply with one JSON object and nothing else:\n\
         {{\"description\": \"who they are, as the chat shows them\", \
         \"personality\": \"traits and writing habits\", \
         \"scenario\": \"the setting the chatbot plays in\", \
         \"first_mes\": \"a greeting in their style\", \
         \"mes_example\": \"<START>\\n{{{{user}}}}: ...\\n{{{{char}}}}: ...\", \
         \"system_prompt\": \"instructions for writing exactly like them\", \
         \"tags\": [\"...\"], \
         \"lore\": [{{\"keys\": [\"...\"], \"content\": \"...\"}}]}}\n\
         Give 3 to 8 lore entries for recurring topics, interests and in-jokes, keyed by the \
         words that bring them up."
    );
    vec![
        ChatMessage {
            role: "system".to_string(),
            content: system,
            node: None,
        },
        ChatMessage {
            role: "user".to_string(),
            content: format!("Excerpt of what {} wrote:\n\n{}", name, excerpt),
            node: None,
        },
    ]
}

fn field(v: &Value, key: &str) -> String {
    let s = v[key].as_str().unwrap_or("").trim();
    crate::webui::redact_phone_numbers(s).into_owned()
}

/// The model's reply as a V3 card for `name`.
pub fn card_from_reply(name: &str, reply: &str) -> Result<Value, String> {
    let (start, end) = match (reply.find('{'), reply.rfind('}')) {
        (Some(s), Some(e)) if s < e => (s, e),
        _ => return Err("The model didn't return a card.".to_string()),
    };
    let v: Value = serde_json::from_str(&reply[start..=end])
        .map_err(|_| "The model's card wasn't valid JSON.".to_string())?;
    let (description, personality) = (field(&v, "description"), field(&v, "personality"));
    if description.is_empty() && personality.is_empty() {
        return Err("The model's card was empty.".to_string());
    }
    let strings = |x: &Value| -> Vec<String> {
        x.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str())
                    .map(|s| crate::webui::redact_phone_numbers(s.trim()).into_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    let entries: Vec<Value> = v["lore"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            let keys = strings(&e["keys"]);
            let content = field(e, "content");
            (!keys.is_empty() && !content.is_empty()).then_some((keys, content))
        })
        .enumerate()
        .map(|(i, (keys, content))| {
            json!({
                "id": i, "keys": keys, "secondary_keys": [], "content": content,
                "enabled": true, "insertion_order": i * 10, "case_sensitive": false,
                "use_regex": false, "constant": false, "selective": false,
                "position": "before_char", "comment": "", "extensions": {}
            })
        })
        .collect();
    let mut tags = strings(&v["tags"]);
    tags.push("from chat".to_string());
    Ok(json!({
        "spec": "chara_card_v3",
        "spec_version": "3.0",
        "data": {
            "name": name,
            "nickname": "",
            "description": description,
            "personality": personality,
            "scenario": field(&v, "scenario"),
            "first_mes": field(&v, "first_mes"),
            "mes_example": field(&v, "mes_example"),
            "system_prompt": field(&v, "system_prompt"),
            "post_history_instructions": "",
            "alternate_greetings": [],
            "group_only_greetings": [],
            "creator_notes": "Made by Crawly from how this person writes in one chat.",
            "creator": "Crawly",
            "character_version": "1",
            "tags": tags,
            "extensions": {},
            "character_book": {
                "name": format!("{} lore", name),
                "scan_depth": 4,
                "token_budget": 800,
                "recursive_scanning": false,
                "extensions": {},
                "entries": entries
            }
        }
    }))
}

/// The same card in V2 form, for the `chara` chunk older apps read.
fn as_v2(v3: &Value) -> Value {
    let mut v2 = v3.clone();
    v2["spec"] = json!("chara_card_v2");
    v2["spec_version"] = json!("2.0");
    v2
}

/// A file name from a card name: letters, digits, `-` and `_`.
pub fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string();
    if stem.is_empty() {
        "character".to_string()
    } else {
        stem
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

/// A card PNG apps import (SillyTavern, CharaVault and the like): a plain tile in a colour
/// from the name, with a V3 card in `ccv3` and its V2 form in `chara` (any other card JSON
/// goes in `chara` as it is).
pub fn card_png(card_v3: &Value) -> Vec<u8> {
    use base64::prelude::*;
    const SIDE: usize = 64;
    let name = card_v3["data"]["name"]
        .as_str()
        .or(card_v3["name"].as_str())
        .unwrap_or("");
    let seed = crc32(name.as_bytes()).to_be_bytes();
    let colour = [seed[0] / 2 + 64, seed[1] / 2 + 64, seed[2] / 2 + 64];

    // Each row: filter byte 0 (none), then the pixels
    let mut row = vec![0u8];
    row.extend(colour.repeat(SIDE));
    let raw = row.repeat(SIDE);
    // zlib with one stored (uncompressed) deflate block: no compressor needed
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(SIDE as u32).to_be_bytes());
    ihdr.extend_from_slice(&(SIDE as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    let mut texts = vec![("chara", as_v2(card_v3))];
    if card_v3["spec"] == "chara_card_v3" {
        texts.push(("ccv3", card_v3.clone()));
    } else {
        texts[0].1 = card_v3.clone();
    }
    for (keyword, card) in texts {
        let mut text = keyword.as_bytes().to_vec();
        text.push(0);
        text.extend_from_slice(BASE64_STANDARD.encode(card.to_string()).as_bytes());
        chunk(&mut png, b"tEXt", &text);
    }
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(who: &str, name: &str, text: &str) -> Message {
        Message {
            sender: who.into(),
            sender_uuid: Some(who.into()),
            sender_name: Some(name.into()),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn mode_parses_and_gates() {
        assert_eq!(Mode::parse(""), Ok(Mode::Everyone));
        assert_eq!(Mode::parse("off"), Ok(Mode::Off));
        assert_eq!(Mode::parse("Self"), Ok(Mode::Own));
        assert_eq!(Mode::parse("admins"), Ok(Mode::Admins));
        assert_eq!(Mode::parse("everyone"), Ok(Mode::Everyone));
        assert!(Mode::parse("unknown").is_err());

        let admins = vec!["uuid-admin".to_string()];
        assert!(allowed(Mode::parse("").unwrap(), &["u1"], "u2", &admins).is_ok());
        assert!(allowed(Mode::Everyone, &[""], "u2", &admins).is_err());
        assert!(allowed(Mode::Off, &["u1"], "u1", &admins).is_err());
        assert!(allowed(Mode::Own, &["+1", "u1"], "u1", &admins).is_ok());
        assert!(allowed(Mode::Own, &["uuid-admin"], "u2", &admins).is_err());
        assert!(allowed(Mode::Admins, &["uuid-admin"], "u2", &admins).is_ok());
        assert!(allowed(Mode::Admins, &["u3"], "u2", &admins).is_err());
        // An empty id never matches
        assert!(allowed(Mode::Own, &[""], "", &admins).is_err());
    }

    #[test]
    fn excerpt_pairs_answers_and_keeps_names_only() {
        let said = vec![
            (
                Some(msg("u2", "Anna", "what time tonight?")),
                msg("u1", "Petr", "around 8, bring the dice"),
            ),
            (None, msg("u1", "Petr", "")),
            (None, msg("u1", "Petr", "lol   no")),
        ];
        assert_eq!(usable(&said), 2);
        let text = excerpt("Petr", &said, &[]);
        assert_eq!(
            text,
            "  (Anna: what time tonight?)\nPetr: around 8, bring the dice\nPetr: lol no\n"
        );
        assert!(!text.contains("u1") && !text.contains("u2"));

        // Other chats add their own lines only, marked as style
        let other = vec![msg("u1", "Petr", "gg wp"), msg("u1", "Petr", " ")];
        let text = excerpt("Petr", &said, &other);
        assert!(text.ends_with(
            "\n[Their own lines from other chats, for how they write only]\nPetr: gg wp\n"
        ));
    }

    #[test]
    fn card_from_reply_builds_a_v3_card_that_reads_back() {
        let reply = r#"Sure: {"description":"{{char}} runs the Friday games.",
            "personality":"dry, short replies, call +420 601 123 456 never",
            "first_mes":"yo","mes_example":"<START>\n{{user}}: hi\n{{char}}: yo",
            "tags":["gamer"],"lore":[{"keys":["dice"],"content":"Owns too many dice."},
            {"keys":[],"content":"dropped"}]}"#;
        let card = card_from_reply("Petr", reply).unwrap();
        assert_eq!(card["spec"], "chara_card_v3");
        assert!(!card.to_string().contains("601 123"));
        let parsed = crate::tavern::parse_card_json(&card.to_string()).unwrap();
        assert_eq!(parsed.name, "Petr");
        assert!(parsed.tags.contains(&"from chat".to_string()));
        assert_eq!(parsed.book.unwrap().entries.len(), 1);

        assert!(card_from_reply("Petr", "no json here").is_err());
        assert!(card_from_reply("Petr", r#"{"description":"","personality":""}"#).is_err());
    }

    #[test]
    fn card_png_reads_back_as_the_same_card() {
        let card = card_from_reply("Žofie", r#"{"description":"d","personality":"p"}"#).unwrap();
        let png = card_png(&card);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let read = crate::tavern::read_card_file(&png).unwrap();
        assert_eq!(read.name, "Žofie");
        assert_eq!(read.description, "d");
        // Every chunk's CRC is right
        let mut i = 8;
        while i < png.len() {
            let len = u32::from_be_bytes(png[i..i + 4].try_into().unwrap()) as usize;
            let crc = u32::from_be_bytes(png[i + 8 + len..i + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&png[i + 4..i + 8 + len]));
            i += 12 + len;
        }
        assert_eq!(file_stem("Žofie K."), "Žofie_K");
        assert_eq!(file_stem("!!"), "character");
    }

    #[test]
    fn elsewhere_keeps_to_shared_groups_and_their_own_dm() {
        use crate::graph::Archive;
        let mut archive = Archive::default();
        let line =
            |ts: i64, who: &str, group: Option<&str>, rev: Option<u32>, text: &str| Message {
                timestamp: ts,
                sender: format!("+1000000000{}", if who == "petr" { 1 } else { 2 }),
                sender_uuid: Some(who.into()),
                group_id: group.map(str::to_string),
                group_revision: rev,
                text: text.into(),
                ..Default::default()
            };
        // Home, a group the asker shares, a group they don't, Petr's DM, Anna's DM
        archive.insert("home", line(1, "petr", Some("home"), Some(1), "here"));
        archive.insert(
            "shared",
            line(2, "petr", Some("shared"), Some(4), "before asker joined"),
        );
        archive.insert(
            "shared",
            line(3, "petr", Some("shared"), Some(6), "shared line"),
        );
        archive.insert(
            "shared",
            line(4, "anna", Some("shared"), Some(6), "anna's words"),
        );
        archive.insert(
            "private",
            line(5, "petr", Some("private"), Some(1), "private line"),
        );
        archive.insert("petr", line(6, "petr", None, None, "dm line"));
        archive.insert(
            "anna",
            line(7, "petr", None, None, "never: someone else's dm"),
        );
        let ids = archive.aliases("petr");
        assert_eq!(ids, ["petr", "+10000000001"]);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let window = |g: &str| (g == "shared").then_some((5, 9));
        let texts = |own| -> Vec<String> {
            elsewhere(&archive, "home", &ids, own, 100, window)
                .into_iter()
                .map(|m| m.text)
                .collect()
        };
        assert_eq!(texts(true), ["shared line", "dm line"]);
        assert_eq!(texts(false), ["shared line"]);
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
