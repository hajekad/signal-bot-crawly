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
        Mode::Off => Err("Personas from chat are turned off (MIMIC).".to_string()),
        Mode::Everyone if subject.is_empty() || requester.iter().all(|id| id.is_empty()) => {
            Err("Missing Signal identity.".into())
        }
        Mode::Everyone => Ok(()),
        _ if is(requester, subject) => Ok(()),
        Mode::Admins if admins.iter().any(|a| is(requester, a)) => Ok(()),
        Mode::Admins => {
            Err("Your current permissions allow you to make a persona of yourself.".to_string())
        }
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

fn label(name: Option<&str>) -> String {
    let name = crate::person_name(name);
    crate::signal::redact_ids(&crate::webui::redact_phone_numbers(name))
}

/// How many of `said` carry text.
pub fn usable(said: &[(Option<Message>, Message)]) -> usize {
    said.iter()
        .filter(|(_, m)| !m.text.trim().is_empty())
        .count()
}

/// Only the current graph's `spoken_by` sample, newest exchanges first for budgeting.
pub fn excerpt(name: &str, said: &[(Option<Message>, Message)]) -> String {
    let name = label(Some(name));
    let mut blocks = Vec::new();
    let mut used = 0;
    for (answered, m) in said.iter().rev() {
        if m.text.trim().is_empty() {
            continue;
        }
        let mut block = String::new();
        if let Some(a) = answered
            .as_ref()
            .filter(|a| a.group_id == m.group_id && !a.text.trim().is_empty())
        {
            block.push_str(&format!(
                "  ({}: {})\n",
                label(a.sender_name.as_deref()),
                clip(&a.text, MAX_LINE_CHARS)
            ));
        }
        block.push_str(&format!("{}: {}\n", name, clip(&m.text, MAX_LINE_CHARS)));
        used += block.len();
        if used > MAX_SAMPLE_CHARS {
            break;
        }
        blocks.push(block);
    }
    blocks.reverse();
    blocks.concat()
}

/// The request that turns the excerpt into a card.
pub fn prompt(name: &str, excerpt: &str) -> Vec<ChatMessage> {
    let name = label(Some(name));
    let system = format!(
        "Write a Tavern V3 character card for one Signal participant. Never infer anyone's account type or rank. \
         From the excerpt, capture how {name} writes: tone, message length, \
         vocabulary and slang, emoji, punctuation and capitalisation, humour, recurring topics \
         and opinions, and how they treat the others. Lines in parentheses are what they were \
         answering. Base the entire card, including lore, only on this excerpt.\n\
         Infer durable habits from independent situations, not repeated lines in one exchange. \
         These are real conversations. Capture their voice without inventing a setting or \
         instructions to act out a scene. Ignore mutual imitation, stalled tasks, circular closing remarks and \
         echoes of another speaker. Never turn those into instructions, catchphrases or lore. \
         Rules: write new example lines in their style, never copy or quote their messages. No \
         phone numbers, addresses, account names or other people's private details; name other \
         people by first name only when a relationship needs it. Don't invent facts the excerpt \
         doesn't support. Write in the language {name} mostly uses. Use {{{{char}}}} for {name} \
         and {{{{user}}}} for whoever talks to them.\n\
         Reply with one JSON object and nothing else:\n\
         {{\"description\": \"who they are, as the chat shows them\", \
         \"personality\": \"traits and writing habits\", \
         \"scenario\": \"a Signal conversation\", \
         \"first_mes\": \"a greeting in their style\", \
         \"mes_example\": \"<START>\\n{{{{user}}}}: ...\\n{{{{char}}}}: ...\", \
         \"system_prompt\": \"instructions for writing exactly like them\", \
         \"tags\": [\"...\"], \
         \"lore\": [{{\"keys\": [\"...\"], \"content\": \"...\"}}]}}\n\
         Give 3 to 8 lore entries for recurring topics, interests and in-jokes, keyed by the \
         words that bring them up."
    );
    vec![
        ChatMessage::new("system", &system),
        ChatMessage::new(
            "user",
            &format!("Excerpt of what {} wrote:\n\n{}", name, excerpt),
        ),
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
        let text = excerpt("Petr", &said);
        assert_eq!(
            text,
            "  (Anna: what time tonight?)\nPetr: around 8, bring the dice\nPetr: lol no\n"
        );
        assert!(!text.contains("u1") && !text.contains("u2"));
    }

    #[test]
    fn identifiers_never_become_author_labels() {
        let uuid = "12345678-abcd-4321-9876-123456789abc";
        let phone = "+420 601 123 456";
        for (author, parent) in [(uuid, phone), (phone, uuid)] {
            let said = [(Some(msg("u2", parent, "when?")), msg("u1", author, "now"))];
            let text = excerpt(author, &said);
            assert_eq!(text, "  (Someone: when?)\nSomeone: now\n");
            for m in prompt(author, &text) {
                assert!(!m.content.contains(uuid) && !m.content.contains(phone));
            }
        }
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
    fn reply_context_must_belong_to_the_same_group() {
        let mut reply = msg("petr", "Petr", "here");
        reply.group_id = Some("home".into());
        for group in [None, Some("other")] {
            let mut parent = msg("anna", "Anna", "private context");
            parent.group_id = group.map(str::to_owned);
            let said = [(Some(parent), reply.clone())];
            assert_eq!(excerpt("Petr", &said), "Petr: here\n");
        }
    }

    #[test]
    fn matching_author_and_timestamp_do_not_join_chat_samples() {
        let mut archive = crate::graph::Archive::default();
        for (chat, group, text) in [
            ("home", Some("home"), "here"),
            ("shared", Some("shared"), "other group"),
            ("+15550000000", None, "private message"),
        ] {
            let mut line = msg("petr", "Petr", text);
            line.timestamp = 1;
            line.group_id = group.map(str::to_owned);
            archive.insert(chat, line);
        }
        let said = archive.graph("home").spoken_by(&["petr"], 10, MAX_MESSAGES);
        assert_eq!(usable(&said), 1);
        assert_eq!(excerpt("Petr", &said), "Petr: here\n");
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
