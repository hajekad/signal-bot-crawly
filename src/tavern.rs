//! Character cards (Tavern Card V1/V2/V3, as used by SillyTavern and Character Tavern).
//!
//! - Reading: the JSON sits base64-encoded in a PNG `tEXt` chunk, `ccv3` (V3) taking precedence
//!   over `chara` (V2), as both the V3 spec and SillyTavern's parser do. V1 cards keep the fields
//!   at the top level instead of under `data`.
//! - Macros: the spec's curly-braced syntax (`{{char}}`, `{{user}}`, `{{random:…}}`, `{{pick:…}}`,
//!   `{{roll:N}}`, `{{reverse:…}}`, comments) plus the legacy `<USER>`/`<BOT>`/`<CHAR>`.
//! - Lorebook (`character_book`): keyword, secondary-key, constant and regex entries, scan depth,
//!   token budget, recursive scanning, V3 decorators and SillyTavern's at-depth insertion.
//! - Prompt: SillyTavern's chat-completion order: main prompt (the card's `system_prompt`, with
//!   `{{original}}` as the default), lore before, description, personality, scenario, lore after,
//!   example dialogue, chat history (with at-depth lore), then `post_history_instructions`.

use crate::memory::ChatMessage;
use base64::prelude::*;
use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;
use std::sync::OnceLock;

const DEFAULT_MAIN_PROMPT: &str = "Reply as {{char}} to {{user}} on Signal.";
// The current speaker is identified in each turn. Rotating the group member
// here would invalidate the entire cached character definition and history.
const DEFAULT_MAIN_PROMPT_GROUP: &str = "Speak as {{char}} in this Signal group.";
/// Messages scanned for lorebook keys when the book doesn't set `scan_depth`
const DEFAULT_SCAN_DEPTH: usize = 4;
const MAX_RECURSION_PASSES: usize = 3;

#[derive(Clone, Debug, Default)]
pub struct Card {
    pub name: String,
    pub nickname: String,
    pub description: String,
    pub personality: String,
    pub scenario: String,
    pub mes_example: String,
    pub system_prompt: String,
    pub post_history_instructions: String,
    pub creator: String,
    pub tags: Vec<String>,
    pub book: Option<Lorebook>,
}

#[derive(Clone, Debug, Default)]
pub struct Lorebook {
    pub scan_depth: Option<usize>,
    pub token_budget: Option<usize>,
    pub recursive_scanning: bool,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Position {
    BeforeChar,
    AfterChar,
    BeforeDesc,
    AfterDesc,
    Personality,
    Scenario,
    /// Inserted into the chat history this many messages from the end
    AtDepth(usize),
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub keys: Vec<String>,
    pub secondary_keys: Vec<String>,
    pub content: String,
    pub enabled: bool,
    pub insertion_order: f64,
    pub priority: Option<f64>,
    pub case_sensitive: bool,
    pub whole_words: bool,
    pub constant: bool,
    pub selective: bool,
    pub use_regex: bool,
    pub position: Position,
    pub role: String,
    pub decorators: Decorators,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decorators {
    pub activate: bool,
    pub dont_activate: bool,
    pub position: Option<Position>,
    pub depth: Option<usize>,
    pub role: Option<String>,
    pub scan_depth: Option<usize>,
    pub additional_keys: Vec<Vec<String>>,
    pub exclude_keys: Vec<String>,
    pub activate_only_after: Option<usize>,
    pub activate_only_every: Option<usize>,
}

// ── Reading cards ──────────────────────────────────────────────────────────

/// Read a character card from PNG bytes.
#[cfg(test)]
pub fn read_png_card(png: &[u8]) -> Result<Card, String> {
    parse_card_json(&card_json_from_png(png)?)
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Why an uploaded file couldn't be read as a card.
#[derive(Debug, PartialEq)]
pub enum CardFileError {
    /// A picture without card data: Signal re-encoded it (or it never had any). Holds the format.
    PictureOnly(&'static str),
    /// Neither a picture nor card JSON
    NotACard,
    /// Looked like a card but is broken
    Invalid(String),
}

/// Read a character card from an uploaded file: a card PNG, or the card's JSON.
pub fn read_card_file(bytes: &[u8]) -> Result<Card, CardFileError> {
    if bytes.starts_with(PNG_SIGNATURE) {
        return match card_json_from_png(bytes) {
            Ok(json) => parse_card_json(&json).map_err(CardFileError::Invalid),
            Err(e) if e.starts_with("This PNG has no character card") => {
                Err(CardFileError::PictureOnly("PNG"))
            }
            Err(e) => Err(CardFileError::Invalid(e)),
        };
    }
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if text.trim_ascii_start().starts_with(b"{") {
        let json = std::str::from_utf8(text)
            .map_err(|_| CardFileError::Invalid("Card JSON is not valid UTF-8".to_string()))?;
        return parse_card_json(json).map_err(CardFileError::Invalid);
    }
    Err(match picture_format(bytes) {
        Some(format) => CardFileError::PictureOnly(format),
        None => CardFileError::NotACard,
    })
}

/// A short description of the error, for logs and internal callers.
pub fn card_file_error_text(e: &CardFileError) -> String {
    match e {
        CardFileError::PictureOnly(format) => {
            format!("This {} has no character card data in it", format)
        }
        CardFileError::NotACard => "Not a character card (PNG or JSON)".to_string(),
        CardFileError::Invalid(msg) => msg.clone(),
    }
}

fn picture_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("JPEG")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("WebP")
    } else if bytes.starts_with(b"GIF8") {
        Some("GIF")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        Some("HEIC/AVIF")
    } else {
        None
    }
}

/// The card JSON embedded in a PNG (`ccv3` preferred over `chara`).
pub fn card_json_from_png(png: &[u8]) -> Result<String, String> {
    const SIGNATURE: &[u8] = PNG_SIGNATURE;
    if !png.starts_with(SIGNATURE) {
        return Err("Not a PNG file".to_string());
    }
    let mut texts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut pos = SIGNATURE.len();
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = &png[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start
            .checked_add(len)
            .filter(|e| e + 4 <= png.len())
            .ok_or("PNG chunk runs past the end of the file")?;
        let data = &png[start..end];
        match kind {
            b"tEXt" => {
                if let Some(nul) = data.iter().position(|b| *b == 0) {
                    texts.push((latin1(&data[..nul]), data[nul + 1..].to_vec()));
                }
            }
            // iTXt: keyword\0 flag method lang\0 translated\0 text; only uncompressed is used for cards
            b"iTXt" => {
                if let Some(nul) = data.iter().position(|b| *b == 0) {
                    let rest = &data[nul + 1..];
                    if rest.len() >= 2 && rest[0] == 0 {
                        let mut parts = rest[2..].splitn(3, |b| *b == 0);
                        let (_lang, _translated, text) = (parts.next(), parts.next(), parts.next());
                        if let Some(text) = text {
                            texts.push((latin1(&data[..nul]), text.to_vec()));
                        }
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        pos = end + 4; // skip CRC
    }

    let pick = |name: &str| {
        texts
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    };
    let raw = pick("ccv3")
        .or_else(|| pick("chara"))
        .ok_or("This PNG has no character card in it (no ccv3/chara metadata)")?;
    decode_card_text(raw)
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

fn decode_card_text(raw: &[u8]) -> Result<String, String> {
    let compact: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if let Ok(bytes) = BASE64_STANDARD.decode(&compact) {
        return String::from_utf8(bytes)
            .map_err(|_| "Card metadata is not valid UTF-8".to_string());
    }
    // A few tools store the JSON directly instead of base64
    let text = String::from_utf8(raw.to_vec())
        .map_err(|_| "Card metadata is not valid UTF-8".to_string())?;
    if text.trim_start().starts_with('{') {
        Ok(text)
    } else {
        Err("Card metadata is neither base64 nor JSON".to_string())
    }
}

/// Parse card JSON (V1, V2 or V3).
pub fn parse_card_json(json: &str) -> Result<Card, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|e| format!("Card JSON is invalid: {}", e))?;
    let data = if root["data"].is_object() {
        &root["data"]
    } else {
        &root
    };
    let name = text(data, "name")
        .or_else(|| text(&root, "name"))
        .unwrap_or_default();
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("The card has no character name".to_string());
    }
    let field = |key: &str| {
        text(data, key)
            .or_else(|| text(&root, key))
            .unwrap_or_default()
    };
    Ok(Card {
        name,
        nickname: field("nickname"),
        description: field("description"),
        personality: field("personality"),
        scenario: field("scenario"),
        mes_example: field("mes_example"),
        system_prompt: field("system_prompt"),
        post_history_instructions: field("post_history_instructions"),
        creator: field("creator"),
        tags: strings(&data["tags"]),
        book: data
            .get("character_book")
            .filter(|b| b.is_object())
            .map(parse_lorebook),
    })
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|s| s.as_str()).map(str::to_string)
}

/// A string array, or a comma-separated string (some exporters write keys that way).
fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn parse_lorebook(v: &Value) -> Lorebook {
    let entries = match &v["entries"] {
        Value::Array(items) => items.iter().filter_map(parse_entry).collect(),
        // SillyTavern world files keep entries in an object keyed by uid
        Value::Object(map) => map.values().filter_map(parse_entry).collect(),
        _ => Vec::new(),
    };
    Lorebook {
        scan_depth: number(&v["scan_depth"]).map(|n| n.max(0.0) as usize),
        token_budget: number(&v["token_budget"])
            .filter(|n| *n > 0.0)
            .map(|n| n as usize),
        recursive_scanning: v["recursive_scanning"].as_bool().unwrap_or(false),
        entries,
    }
}

fn parse_entry(v: &Value) -> Option<Entry> {
    let raw_content = v["content"].as_str()?;
    let (decorators, content) = parse_decorators(raw_content);
    let ext = &v["extensions"];
    // SillyTavern positions: 0 before char, 1 after char, 2/3 author's note, 4 at depth, 5/6 examples
    let position = match number(&ext["position"]).map(|n| n as i64) {
        Some(0) => Position::BeforeChar,
        Some(4) => Position::AtDepth(
            number(&ext["depth"])
                .map(|d| d.max(0.0) as usize)
                .unwrap_or(4),
        ),
        Some(_) => Position::AfterChar,
        None => match v["position"].as_str() {
            Some("after_char") => Position::AfterChar,
            _ => Position::BeforeChar,
        },
    };
    let role = match number(&ext["role"]).map(|n| n as i64) {
        Some(1) => "user",
        Some(2) => "assistant",
        _ => "system",
    };
    Some(Entry {
        keys: strings(&v["keys"])
            .into_iter()
            .chain(strings(&v["key"]))
            .collect(),
        secondary_keys: strings(&v["secondary_keys"])
            .into_iter()
            .chain(strings(&v["keysecondary"]))
            .collect(),
        content,
        enabled: v["enabled"]
            .as_bool()
            .unwrap_or_else(|| !v["disable"].as_bool().unwrap_or(false)),
        insertion_order: number(&v["insertion_order"])
            .or_else(|| number(&v["order"]))
            .unwrap_or(100.0),
        priority: number(&v["priority"]),
        case_sensitive: v["case_sensitive"]
            .as_bool()
            .or_else(|| ext["case_sensitive"].as_bool())
            .unwrap_or(false),
        whole_words: ext["match_whole_words"].as_bool().unwrap_or(false),
        constant: v["constant"].as_bool().unwrap_or(false),
        selective: v["selective"].as_bool().unwrap_or(false),
        use_regex: v["use_regex"].as_bool().unwrap_or(false),
        position,
        role: role.to_string(),
        decorators,
    })
}

/// Split V3 decorators (leading `@@name value` lines) from the entry content.
/// A `@@@name` line is a fallback, used only when the decorator before it was not recognized.
pub fn parse_decorators(content: &str) -> (Decorators, String) {
    let mut d = Decorators::default();
    let mut seen: Vec<String> = Vec::new();
    let mut previous_handled = true;
    let mut body_start = 0;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        if !trimmed.starts_with("@@") {
            break;
        }
        body_start += line.len();
        let is_fallback = trimmed.starts_with("@@@");
        if is_fallback && previous_handled {
            continue;
        }
        let spec = trimmed.trim_start_matches('@');
        let (name, value) = spec.split_once(char::is_whitespace).unwrap_or((spec, ""));
        let (name, value) = (name.to_lowercase(), value.trim());
        // Only the first decorator of each name counts (except the repeatable additional_keys)
        if seen.contains(&name) && name != "additional_keys" {
            previous_handled = true;
            continue;
        }
        let handled = apply_decorator(&mut d, &name, value);
        if handled {
            seen.push(name);
        }
        previous_handled = handled;
    }
    let body = content[body_start..].trim_matches('\n').to_string();
    (d, body)
}

fn apply_decorator(d: &mut Decorators, name: &str, value: &str) -> bool {
    let list = |v: &str| -> Vec<String> {
        split_escaped(v, ',')
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    match name {
        "activate" => d.activate = true,
        "dont_activate" => d.dont_activate = true,
        "position" => {
            d.position = Some(match value {
                "before_desc" => Position::BeforeDesc,
                "after_desc" => Position::AfterDesc,
                "personality" => Position::Personality,
                "scenario" => Position::Scenario,
                _ => return false,
            })
        }
        "depth" => match value.parse::<i64>() {
            Ok(n) => d.depth = Some(n.max(0) as usize),
            Err(_) => return false,
        },
        "role" => match value {
            "system" | "user" | "assistant" => d.role = Some(value.to_string()),
            _ => return false,
        },
        "scan_depth" => match value.parse::<usize>() {
            Ok(n) => d.scan_depth = Some(n),
            Err(_) => return false,
        },
        "additional_keys" => d.additional_keys.push(list(value)),
        "exclude_keys" => d.exclude_keys = list(value),
        "activate_only_after" => match value.parse::<usize>() {
            Ok(n) => d.activate_only_after = Some(n),
            Err(_) => return false,
        },
        "activate_only_every" => match value.parse::<usize>() {
            Ok(n) if n > 0 => d.activate_only_every = Some(n),
            _ => return false,
        },
        // Recognized, but nothing to do in a chat without greetings, icons or UI prompts
        "is_greeting"
        | "is_user_icon"
        | "disable_ui_prompt"
        | "ignore_on_max_context"
        | "keep_activate_after_match"
        | "dont_activate_after_match" => {}
        _ => return false,
    }
    true
}

/// Split on `sep`, honoring `\` escapes of the separator.
fn split_escaped(s: &str, sep: char) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&sep) {
            parts.last_mut().unwrap().push(sep);
            chars.next();
        } else if c == sep {
            parts.push(String::new());
        } else {
            parts.last_mut().unwrap().push(c);
        }
    }
    parts
}

// ── Macros ─────────────────────────────────────────────────────────────────

/// Values for macro substitution.
pub struct Macros<'a> {
    pub char_name: &'a str,
    pub user: &'a str,
    /// What `{{original}}` expands to (the default prompt a card's override replaces)
    pub original: &'a str,
}

fn regexes() -> &'static [Regex; 4] {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    RE.get_or_init(|| {
        [
            Regex::new(r"(?is)\{\{\s*(?://|comment\s*:|hidden_key\s*:).*?\}\}").unwrap(),
            Regex::new(r"(?is)\{\{\s*(random|pick|roll|reverse)\s*:(.*?)\}\}").unwrap(),
            Regex::new(r"(?i)\{\{\s*(char|user|original|newline|trim)\s*\}\}").unwrap(),
            Regex::new(r"(?i)<(user|bot|char)>").unwrap(),
        ]
    })
}

/// Expand macros in `text`.
pub fn apply_macros(text: &str, m: &Macros) -> String {
    let [comments, functions, simple, legacy] = regexes();
    let out = comments.replace_all(text, "");
    let out = functions.replace_all(&out, |c: &Captures| {
        let args = &c[2];
        match c[1].to_lowercase().as_str() {
            "random" => choose(&macro_options(args), random_u64()),
            "pick" => choose(
                &macro_options(args),
                stable_hash(text, c.get(0).unwrap().start()),
            ),
            "roll" => {
                let n: u64 = args
                    .trim()
                    .trim_start_matches(['d', 'D'])
                    .parse()
                    .unwrap_or(0);
                if n == 0 {
                    String::new()
                } else {
                    (random_u64() % n + 1).to_string()
                }
            }
            _ => args.chars().rev().collect(), // reverse
        }
    });
    let out = simple.replace_all(&out, |c: &Captures| match c[1].to_lowercase().as_str() {
        "char" => m.char_name.to_string(),
        "user" => m.user.to_string(),
        "original" => m.original.to_string(),
        "newline" => "\n".to_string(),
        _ => String::new(),
    });
    let out = legacy.replace_all(&out, |c: &Captures| match c[1].to_lowercase().as_str() {
        "user" => m.user.to_string(),
        _ => m.char_name.to_string(),
    });
    out.into_owned()
}

/// `{{random::a::b}}` (SillyTavern) or `{{random:a,b}}` with `\,` escapes (spec).
fn macro_options(args: &str) -> Vec<String> {
    match args.strip_prefix(':') {
        Some(rest) => rest.split("::").map(str::to_string).collect(),
        None => split_escaped(args, ','),
    }
}

fn choose(options: &[String], seed: u64) -> String {
    if options.is_empty() {
        return String::new();
    }
    options[(seed % options.len() as u64) as usize].clone()
}

fn random_u64() -> u64 {
    use std::hash::BuildHasher;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::collections::hash_map::RandomState::new().hash_one(nanos)
}

/// Same text and position give the same pick, so `{{pick}}` stays stable across prompts.
fn stable_hash(text: &str, pos: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    pos.hash(&mut h);
    h.finish()
}

// ── Lorebook activation ────────────────────────────────────────────────────

/// A lorebook entry chosen for the prompt, with its content already macro-expanded.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveLore {
    pub content: String,
    pub position: Position,
    pub role: String,
    order: f64,
    priority: f64,
}

/// Entries activated by the recent messages (`recent`, oldest first).
/// `assistant_turns` is how many replies the character has given so far.
pub fn activate_lore(
    book: &Lorebook,
    recent: &[String],
    assistant_turns: usize,
    m: &Macros,
) -> Vec<ActiveLore> {
    let default_depth = book.scan_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let mut active: Vec<usize> = Vec::new();
    let mut recursion_text = String::new();

    for pass in 0..=MAX_RECURSION_PASSES {
        let mut added = false;
        for (i, entry) in book.entries.iter().enumerate() {
            if active.contains(&i)
                || !entry_triggers(
                    entry,
                    recent,
                    default_depth,
                    &recursion_text,
                    assistant_turns,
                )
            {
                continue;
            }
            active.push(i);
            added = true;
        }
        if !book.recursive_scanning || !added || pass == MAX_RECURSION_PASSES {
            break;
        }
        recursion_text = active
            .iter()
            .map(|i| book.entries[*i].content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }

    let mut lore: Vec<ActiveLore> = active
        .into_iter()
        .map(|i| &book.entries[i])
        .filter(|e| !e.content.trim().is_empty())
        .map(|e| {
            let d = &e.decorators;
            let position = match (d.position, d.depth) {
                (Some(p), _) => p,
                (None, Some(depth)) => Position::AtDepth(depth),
                (None, None) => e.position,
            };
            ActiveLore {
                content: apply_macros(&e.content, m),
                position,
                role: d.role.clone().unwrap_or_else(|| e.role.clone()),
                order: e.insertion_order,
                priority: e.priority.unwrap_or(e.insertion_order),
            }
        })
        .collect();

    if let Some(budget) = book.token_budget {
        // Keep the highest-priority entries that fit; roughly 4 characters per token
        lore.sort_by(|a, b| b.priority.total_cmp(&a.priority));
        let mut used = 0;
        lore.retain(|l| {
            let cost = l.content.chars().count().div_ceil(4);
            if used + cost > budget {
                return false;
            }
            used += cost;
            true
        });
    }
    lore.sort_by(|a, b| a.order.total_cmp(&b.order));
    lore
}

fn entry_triggers(
    e: &Entry,
    recent: &[String],
    default_depth: usize,
    recursion_text: &str,
    assistant_turns: usize,
) -> bool {
    let d = &e.decorators;
    if !e.enabled {
        return false;
    }
    if d.activate {
        return true;
    }
    if d.dont_activate {
        return false;
    }
    if d.activate_only_after.is_some_and(|n| assistant_turns < n) {
        return false;
    }
    if d.activate_only_every
        .is_some_and(|n| !assistant_turns.is_multiple_of(n))
    {
        return false;
    }
    if e.constant && !e.use_regex {
        return true;
    }
    let depth = d.scan_depth.unwrap_or(default_depth);
    let start = recent.len().saturating_sub(depth);
    let mut scan = recent[start..].join("\n");
    if !recursion_text.is_empty() {
        scan.push('\n');
        scan.push_str(recursion_text);
    }
    let hit = |keys: &[String]| keys.iter().any(|k| key_matches(e, k, &scan));
    if !hit(&e.keys) {
        return false;
    }
    if e.selective && !e.use_regex && !e.secondary_keys.is_empty() && !hit(&e.secondary_keys) {
        return false;
    }
    if d.additional_keys
        .iter()
        .any(|group| !group.is_empty() && !hit(group))
    {
        return false;
    }
    if !e.use_regex && hit(&d.exclude_keys) {
        return false;
    }
    true
}

fn key_matches(e: &Entry, key: &str, text: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if e.use_regex {
        // "/pattern/flags" or a bare pattern; an invalid pattern never matches
        let (pattern, flags) = match key.strip_prefix('/').and_then(|k| k.rsplit_once('/')) {
            Some((p, f)) => (p, f),
            None => (key, ""),
        };
        return RegexBuilder::new(pattern)
            .case_insensitive(flags.contains('i') || !e.case_sensitive)
            .size_limit(1 << 20)
            .build()
            .is_ok_and(|re| re.is_match(text));
    }
    let (text, key) = if e.case_sensitive {
        (text.to_string(), key.to_string())
    } else {
        (text.to_lowercase(), key.to_lowercase())
    };
    if !e.whole_words {
        return text.contains(&key);
    }
    contains_whole_key(&text, &key)
}

/// For generated lore, check the literal trigger against the originals
/// with the same word boundaries used later during card activation.
pub fn contains_whole_key(text: &str, key: &str) -> bool {
    text.match_indices(key).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + key.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

// ── Prompt building ────────────────────────────────────────────────────────

/// Where the conversation happens and who is talking.
pub struct Setting<'a> {
    /// The person the character is answering (`{{user}}`)
    pub user: &'a str,
    pub group: bool,
    /// Extra instructions from the bot (chat platform, tagging, the current task)
    pub notes: &'a str,
}

impl Card {
    /// The name `{{char}}` stands for (the V3 `nickname` wins over `name`).
    pub fn display_name(&self) -> &str {
        if self.nickname.trim().is_empty() {
            &self.name
        } else {
            self.nickname.trim()
        }
    }

    fn macros<'a>(&'a self, user: &'a str, original: &'a str) -> Macros<'a> {
        Macros {
            char_name: self.display_name(),
            user,
            original,
        }
    }

    /// One line for the character list.
    pub fn summary(&self) -> String {
        let mut line = format!("*{}*", self.name);
        if !self.creator.trim().is_empty() {
            line.push_str(&format!(" by {}", self.creator.trim()));
        }
        if !self.tags.is_empty() {
            let tags: Vec<&str> = self.tags.iter().take(5).map(String::as_str).collect();
            line.push_str(&format!(" _({})_", tags.join(", ")));
        }
        line
    }

    fn lore(
        &self,
        setting: &Setting,
        recent: &[String],
        assistant_turns: usize,
    ) -> Vec<ActiveLore> {
        match &self.book {
            Some(book) => activate_lore(
                book,
                recent,
                assistant_turns,
                &self.macros(setting.user, ""),
            ),
            None => Vec::new(),
        }
    }

    fn definition_with(&self, setting: &Setting, lore: &[ActiveLore]) -> String {
        let default_main = if setting.group {
            DEFAULT_MAIN_PROMPT_GROUP
        } else {
            DEFAULT_MAIN_PROMPT
        };
        let default_main = apply_macros(default_main, &self.macros(setting.user, ""));
        let m = self.macros(setting.user, &default_main);
        let at = |p: Position| -> Vec<&str> {
            lore.iter()
                .filter(|l| l.position == p)
                .map(|l| l.content.as_str())
                .collect()
        };

        let main = if self.system_prompt.trim().is_empty() {
            default_main.clone()
        } else {
            apply_macros(&self.system_prompt, &m)
        };
        let mut personality = apply_macros(&self.personality, &m);
        for extra in at(Position::Personality) {
            personality = join_nonempty(&[&personality, extra], "\n");
        }
        let mut scenario = apply_macros(&self.scenario, &m);
        for extra in at(Position::Scenario) {
            scenario = join_nonempty(&[&scenario, extra], "\n");
        }

        let mut parts: Vec<String> = vec![
            crate::novelty::REAL.into(),
            crate::novelty::PERSONA.into(),
            main,
        ];
        parts.extend(at(Position::BeforeChar).into_iter().map(str::to_string));
        parts.extend(at(Position::BeforeDesc).into_iter().map(str::to_string));
        parts.push(apply_macros(&self.description, &m));
        parts.extend(at(Position::AfterDesc).into_iter().map(str::to_string));
        if !personality.trim().is_empty() {
            parts.push(format!(
                "{}'s personality: {}",
                self.display_name(),
                personality.trim()
            ));
        }
        if !scenario.trim().is_empty() {
            parts.push(format!("Scenario: {}", scenario.trim()));
        }
        parts.extend(at(Position::AfterChar).into_iter().map(str::to_string));
        parts.push(setting.notes.to_string());
        let examples = self.examples(&m);
        if !examples.is_empty() {
            parts.push(format!(
                "[Example Chat — how {} talks; not part of the conversation]\n{}",
                self.display_name(),
                examples.join("\n")
            ));
        }
        join_nonempty(
            &parts.iter().map(String::as_str).collect::<Vec<_>>(),
            "\n\n",
        )
    }

    /// Some group cards prefix an example twice: `{{user}}: Name: ...`.
    /// Never bind that fictional speaker to the current sender. Only convert
    /// complete two-line pairs; preserve free-form examples and macro behavior.
    fn named_example(block: &str) -> Option<(&str, &str, &str)> {
        let mut lines = block.trim().lines();
        let (name, question) = lines
            .next()?
            .trim()
            .strip_prefix("{{user}}:")?
            .trim()
            .split_once(": ")?;
        let reply = lines.next()?.trim().strip_prefix("{{char}}:")?.trim();
        (lines.next().is_none()
            && !question.is_empty()
            && !reply.is_empty()
            && name.starts_with(char::is_uppercase)
            && name.chars().count() <= 40
            && name
                .chars()
                .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'')))
        .then_some((name, question, reply))
    }

    pub fn example_speakers(&self) -> impl Iterator<Item = &str> {
        self.mes_example
            .split("<START>")
            .filter_map(Self::named_example)
            .map(|(name, _, _)| name)
    }

    /// `mes_example` split into `<START>` blocks, as SillyTavern's parseMesExamples does.
    fn examples(&self, m: &Macros) -> Vec<String> {
        let neutral = self
            .mes_example
            .split("<START>")
            .map(|block| match Self::named_example(block) {
                Some((_, question, reply)) => format!(
                    "\n{} → {}\n",
                    serde_json::json!(question),
                    serde_json::json!(reply)
                ),
                None => block.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("<START>");
        let raw = apply_macros(neutral.trim(), m);
        if raw.is_empty() || raw.eq_ignore_ascii_case("<START>") {
            return Vec::new();
        }
        let raw = if raw.to_uppercase().starts_with("<START>") {
            raw
        } else {
            format!("<START>\n{}", raw)
        };
        static START: OnceLock<Regex> = OnceLock::new();
        let start = START.get_or_init(|| Regex::new(r"(?i)<START>").unwrap());
        start
            .split(&raw)
            .skip(1)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(|b| format!("<START>\n{}", b))
            .collect()
    }

    /// The full request for the next reply: definition, `history` (oldest first, with at-depth
    /// lore inserted), then the card's post-history instructions.
    pub fn build_messages(&self, setting: &Setting, history: &[ChatMessage]) -> Vec<ChatMessage> {
        self.build_reply_messages(setting, history, None)
    }

    /// A one-message lorebook should see the current author's words, not
    /// names, historical quotes or generated instructions in the focus row.
    pub fn build_reply_messages(
        &self,
        setting: &Setting,
        history: &[ChatMessage],
        target: Option<&crate::channel::Message>,
    ) -> Vec<ChatMessage> {
        let mut recent: Vec<String> = history.iter().map(|h| h.content.clone()).collect();
        if self.book.as_ref().and_then(|b| b.scan_depth) == Some(1) {
            if let (Some(last), Some(m)) = (recent.last_mut(), target) {
                let end = m.original.as_ref().map_or(m.text.len(), |o| o.bytes);
                *last = m.text.get(..end).unwrap_or_default().to_owned();
            }
        }
        let assistant_turns = history.iter().filter(|h| h.role == "assistant").count();
        let lore = self.lore(setting, &recent, assistant_turns);

        let mut chat: Vec<ChatMessage> = history.to_vec();
        // Deepest first, so each insertion's index refers to the original history
        let mut at_depth: Vec<&ActiveLore> = lore
            .iter()
            .filter(|l| matches!(l.position, Position::AtDepth(_)))
            .collect();
        at_depth.sort_by_key(|l| match l.position {
            Position::AtDepth(d) => std::cmp::Reverse(d),
            _ => std::cmp::Reverse(0),
        });
        for l in at_depth {
            let Position::AtDepth(depth) = l.position else {
                continue;
            };
            let index = history.len().saturating_sub(depth);
            let offset = chat.len() - history.len();
            chat.insert(index + offset, ChatMessage::new(&l.role, &l.content));
        }

        let mut messages = vec![ChatMessage::new(
            "system",
            &self.definition_with(setting, &lore),
        )];
        messages.extend(chat);
        let phi = apply_macros(
            &self.post_history_instructions,
            &self.macros(setting.user, ""),
        );
        if !phi.trim().is_empty() {
            messages.push(ChatMessage::new("system", phi.trim()));
        }
        messages
    }

    /// Strip a leading "Name:" the model sometimes adds to its own reply.
    pub fn clean_reply(&self, reply: &str) -> String {
        let reply = reply.trim();
        for name in [self.display_name(), self.name.as_str()] {
            for prefix in [
                format!("{}:", name),
                format!("**{}:**", name),
                format!("**{}**:", name),
            ] {
                if let Some(rest) = reply.strip_prefix(&prefix) {
                    return rest.trim().to_string();
                }
            }
        }
        reply.to_string()
    }
}

fn join_nonempty(parts: &[&str], sep: &str) -> String {
    parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(sep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_with(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in chunks {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(*kind);
            png.extend(data);
            png.extend([0u8; 4]); // CRC is not checked
        }
        png
    }

    fn text_chunk(key: &str, json: &str) -> Vec<u8> {
        let mut data = key.as_bytes().to_vec();
        data.push(0);
        data.extend(BASE64_STANDARD.encode(json).bytes());
        data
    }

    fn card(json: &str) -> Card {
        parse_card_json(json).unwrap()
    }

    fn setting(user: &str) -> Setting<'_> {
        Setting {
            user,
            group: false,
            notes: "",
        }
    }

    #[test]
    fn test_ccv3_wins_over_chara() {
        let png = png_with(&[
            (b"IHDR", vec![0; 13]),
            (
                b"tEXt",
                text_chunk("chara", r#"{"spec":"chara_card_v2","data":{"name":"Old"}}"#),
            ),
            (
                b"tEXt",
                text_chunk("ccv3", r#"{"spec":"chara_card_v3","data":{"name":"New"}}"#),
            ),
            (b"IEND", vec![]),
        ]);
        let c = read_png_card(&png).unwrap();
        assert_eq!(c.name, "New");
    }

    #[test]
    fn test_png_errors() {
        assert!(read_png_card(b"not a png").is_err());
        let no_card = png_with(&[(b"IHDR", vec![0; 13]), (b"IEND", vec![])]);
        assert!(read_png_card(&no_card)
            .unwrap_err()
            .contains("no character card"));
        let mut truncated = png_with(&[(b"tEXt", text_chunk("chara", "{}"))]);
        truncated[11] = 0xFF; // chunk length past the end
        assert!(read_png_card(&truncated).is_err());
    }

    #[test]
    fn test_read_card_file_formats() {
        let json = r#"{"spec":"chara_card_v2","data":{"name":"Iris","description":"d"}}"#;
        assert_eq!(read_card_file(json.as_bytes()).unwrap().name, "Iris");
        let bom = [b"\xEF\xBB\xBF\n ".as_slice(), json.as_bytes()].concat();
        assert_eq!(read_card_file(&bom).unwrap().name, "Iris");
        assert_eq!(
            read_card_file(b"\xFF\xD8\xFF\xE0rest").unwrap_err(),
            CardFileError::PictureOnly("JPEG")
        );
        assert_eq!(
            read_card_file(b"RIFF\0\0\0\0WEBPVP8 ").unwrap_err(),
            CardFileError::PictureOnly("WebP")
        );
        let mut plain_png = PNG_SIGNATURE.to_vec();
        plain_png.extend([0, 0, 0, 0]);
        plain_png.extend(b"IEND");
        plain_png.extend([0; 4]);
        assert_eq!(
            read_card_file(&plain_png).unwrap_err(),
            CardFileError::PictureOnly("PNG")
        );
        assert_eq!(
            read_card_file(b"hello").unwrap_err(),
            CardFileError::NotACard
        );
        assert!(matches!(
            read_card_file(b"{ nope"),
            Err(CardFileError::Invalid(_))
        ));
    }

    #[test]
    fn test_v1_card_fields_at_top_level() {
        let c = card(r#"{"name":"Bob","description":"A {{char}}","personality":"calm"}"#);
        assert_eq!(c.name, "Bob");
        assert_eq!(c.personality, "calm");
        assert!(parse_card_json(r#"{"data":{"name":"  "}}"#).is_err());
    }

    #[test]
    fn test_macros() {
        let m = Macros {
            char_name: "Iris",
            user: "Adam",
            original: "ORIG",
        };
        assert_eq!(
            apply_macros("{{char}} & {{USER}} <BOT> <user>", &m),
            "Iris & Adam Iris Adam"
        );
        assert_eq!(apply_macros("a{{// hidden}}b{{comment: x}}c", &m), "abc");
        assert_eq!(apply_macros("{{reverse:abc}}", &m), "cba");
        assert_eq!(apply_macros("[{{original}}]", &m), "[ORIG]");
        let r = apply_macros("{{random:x,y}}", &m);
        assert!(r == "x" || r == "y");
        assert_eq!(apply_macros("{{random:a\\,b}}", &m), "a,b");
        let r = apply_macros("{{random::p::q}}", &m);
        assert!(r == "p" || r == "q");
        let roll: u64 = apply_macros("{{roll:d6}}", &m).parse().unwrap();
        assert!((1..=6).contains(&roll));
        assert_eq!(
            apply_macros("{{pick:a,b,c}}", &m),
            apply_macros("{{pick:a,b,c}}", &m)
        );
    }

    #[test]
    fn test_decorators_with_fallbacks() {
        let (d, body) = parse_decorators(
            "@@depth 3\n@@@position after_desc\n@@risu_thing 4\n@@@scan_depth 2\n\nLore text",
        );
        assert_eq!(d.depth, Some(3));
        assert_eq!(d.position, None); // fallback skipped: @@depth was understood
        assert_eq!(d.scan_depth, Some(2)); // fallback used: @@risu_thing was not
        assert_eq!(body, "Lore text");
        let (d, body) = parse_decorators("no decorators");
        assert_eq!(d, Decorators::default());
        assert_eq!(body, "no decorators");
    }

    fn book(entries: &str) -> Lorebook {
        parse_lorebook(&serde_json::from_str(&format!(r#"{{"entries":{}}}"#, entries)).unwrap())
    }

    fn contents(lore: &[ActiveLore]) -> Vec<&str> {
        lore.iter().map(|l| l.content.as_str()).collect()
    }

    const M: Macros = Macros {
        char_name: "Iris",
        user: "Adam",
        original: "",
    };

    #[test]
    fn test_lore_keys_constant_selective_order() {
        let b = book(
            r#"[
            {"keys":["Maya"],"content":"Maya is 20.","enabled":true,"insertion_order":20},
            {"keys":["x"],"content":"Always.","enabled":true,"insertion_order":10,"constant":true},
            {"keys":["college"],"secondary_keys":["exam"],"selective":true,"content":"Finals week.","enabled":true,"insertion_order":5},
            {"keys":["maya"],"content":"Disabled.","enabled":false,"insertion_order":1}
        ]"#,
        );
        let lore = activate_lore(&b, &["I saw MAYA at college".into()], 0, &M);
        assert_eq!(contents(&lore), vec!["Always.", "Maya is 20."]);
        let lore = activate_lore(&b, &["college exam".into()], 0, &M);
        assert_eq!(contents(&lore), vec!["Finals week.", "Always."]);
    }

    #[test]
    fn test_lore_scan_depth_regex_and_budget() {
        let b = book(
            r#"[
            {"keys":["/dra(g|k)on/i"],"use_regex":true,"content":"Dragons exist.","enabled":true,"insertion_order":1},
            {"keys":["old"],"content":"Old news.","enabled":true,"insertion_order":2},
            {"keys":["/[/"],"use_regex":true,"content":"Bad regex.","enabled":true,"insertion_order":3}
        ]"#,
        );
        let recent: Vec<String> = vec![
            "old".into(),
            "a".into(),
            "b".into(),
            "c".into(),
            "a DRAKON [".into(),
        ];
        assert_eq!(
            contents(&activate_lore(&b, &recent, 0, &M)),
            vec!["Dragons exist."]
        );

        let mut tight = b.clone();
        tight.scan_depth = Some(10);
        // "Dragons exist." costs 4 tokens, "Old news." 3. Without `priority`, the lower
        // insertion_order is dropped first, so "Old news." (order 2) stays.
        tight.token_budget = Some(4);
        assert_eq!(
            contents(&activate_lore(&tight, &recent, 0, &M)),
            vec!["Old news."]
        );
    }

    #[test]
    fn test_lore_recursion() {
        let mut b = book(
            r#"[
            {"keys":["castle"],"content":"The castle has a dragon.","enabled":true,"insertion_order":1},
            {"keys":["dragon"],"content":"The dragon is red.","enabled":true,"insertion_order":2}
        ]"#,
        );
        assert_eq!(activate_lore(&b, &["the castle".into()], 0, &M).len(), 1);
        b.recursive_scanning = true;
        assert_eq!(activate_lore(&b, &["the castle".into()], 0, &M).len(), 2);
    }

    #[test]
    fn named_examples_never_bind_fictional_people_to_the_live_sender() {
        let c = card(
            r#"{"name":"Mabel","system_prompt":"Be concise.","mes_example":"<START>\n{{user}}: Tom: hello\n{{char}}: Good day.\n<START>\n{{user}}: Ana: who?\n{{char}}: Me."}"#,
        );
        assert_eq!(c.example_speakers().collect::<Vec<_>>(), ["Tom", "Ana"]);
        let a = c.build_messages(&setting("Mira"), &[]);
        let b = c.build_messages(&setting("Lee"), &[]);
        assert_eq!(a, b);
        let text = &a[0].content;
        assert!(!text.contains("Tom") && !text.contains("Ana") && !text.contains("Mira"));
        assert!(text.contains("hello") && text.contains("Good day.") && text.contains("Me."));
        assert!(Card::named_example("{{user}}: https://example.org\n{{char}}: OK").is_none());
    }

    #[test]
    fn single_message_lore_ignores_quoted_topics_and_routing_notes() {
        let c = card(
            r#"{"name":"Mabel","character_book":{"scan_depth":1,"entries":[{"keys":["chess"],"content":"Board game lore","enabled":true}]}}"#,
        );
        let history = [ChatMessage::new("user", "Earlier quote about chess")];
        for (text, active) in [("What time is it?", false), ("Play chess?", true)] {
            let target = crate::channel::Message {
                text: text.into(),
                ..Default::default()
            };
            let rows = c.build_reply_messages(&setting("Pat"), &history, Some(&target));
            assert_eq!(rows[0].content.contains("Board game lore"), active);
            assert_eq!(rows[1], history[0]);
        }
    }

    #[test]
    fn test_definition_order_and_phi() {
        let c = card(
            r#"{"spec":"chara_card_v2","data":{"name":"Iris","description":"{{char}} studies.",
            "personality":"shy","scenario":"Dorm.","system_prompt":"{{original}} Stay in character.",
            "post_history_instructions":"Keep {{user}} guessing.","mes_example":"<START>\n{{user}}: hi\n{{char}}: h-hi",
            "character_book":{"entries":[{"keys":["maya"],"content":"Maya likes {{user}}.","enabled":true,"insertion_order":1,"position":"after_char"}]}}}"#,
        );
        let history = vec![ChatMessage::new("user", "Adam: is maya here?")];
        let s = Setting {
            user: "Adam",
            group: false,
            notes: "NOTES",
        };
        let msgs = c.build_messages(&s, &history);
        let def = &msgs[0].content;
        let order = [
            "Reply as Iris to Adam on Signal. Stay in character.",
            "Iris studies.",
            "Iris's personality: shy",
            "Scenario: Dorm.",
            "Maya likes Adam.",
            "NOTES",
            "Adam: hi\nIris: h-hi",
        ];
        let positions: Vec<usize> = order
            .iter()
            .map(|p| def.find(p).unwrap_or_else(|| panic!("missing {}", p)))
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{}", def);
        assert_eq!(msgs[1], history[0]);
        assert_eq!(msgs[2], ChatMessage::new("system", "Keep Adam guessing."));
    }

    #[test]
    fn test_at_depth_lore_goes_into_history() {
        let c = card(
            r#"{"data":{"name":"Iris","character_book":{"entries":[
            {"keys":["x"],"constant":true,"content":"DEPTH NOTE","enabled":true,"insertion_order":1,"extensions":{"position":4,"depth":1,"role":0}}]}}}"#,
        );
        let history = vec![
            ChatMessage::new("user", "a"),
            ChatMessage::new("assistant", "b"),
            ChatMessage::new("user", "c"),
        ];
        let msgs = c.build_messages(&setting("Adam"), &history);
        let contents: Vec<&str> = msgs.iter().skip(1).map(|m| m.content.as_str()).collect();
        assert_eq!(contents, vec!["a", "b", "DEPTH NOTE", "c"]);
    }

    #[test]
    fn test_nickname_and_clean_reply() {
        let c = card(
            r#"{"spec":"chara_card_v3","data":{"name":"Iris Moreau","nickname":"Iris","description":"{{char}}"}}"#,
        );
        assert_eq!(c.display_name(), "Iris");
        assert_eq!(c.clean_reply("Iris: hello"), "hello");
        assert_eq!(c.clean_reply("**Iris Moreau:** hey"), "hey");
        assert_eq!(c.clean_reply("plain"), "plain");
    }
}
