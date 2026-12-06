use crate::http;
use crate::json;

/// A Signal group with its display name and API group ID.
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub id: String,
    pub internal_id: String,
}

/// A quoted/replied-to message.
#[derive(Debug, Clone)]
pub struct Quote {
    pub id: i64,
    pub text: String,
    pub author: String,
}

/// A received message from Signal.
#[derive(Debug, Clone)]
pub struct Message {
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
}

/// A file received with a message.
#[derive(Debug, Clone, PartialEq)]
pub struct Attachment {
    /// signal-cli's attachment id (also its file name on disk)
    pub id: String,
    pub content_type: String,
    pub filename: Option<String>,
    pub size: u64,
}

/// Someone tagged in a received message.
#[derive(Debug, Clone)]
pub struct Mention {
    pub name: String,
    pub uuid: String,
}

/// Fetch all groups for the registered phone number.
pub fn list_groups(host: &str, port: u16, phone: &str) -> Result<Vec<Group>, String> {
    let path = format!("/v1/groups/{}", phone);
    let (status, body) = http::http_get(host, port, &path)?;

    if status != 200 {
        return Err(format!("List groups failed (HTTP {}): {}", status, body));
    }

    Ok(parse_groups(&body))
}

/// Receive (consume) all pending messages for the phone number.
/// `bot_id` is the identifier (UUID or phone) used to detect bot mentions.
pub fn receive_messages(
    host: &str,
    port: u16,
    phone: &str,
    bot_id: &str,
) -> Result<Vec<Message>, String> {
    let path = format!("/v1/receive/{}", phone);
    let (status, body) = http::http_get(host, port, &path)?;

    if status != 200 {
        return Err(format!(
            "Receive messages failed (HTTP {}): {}",
            status, body
        ));
    }

    Ok(parse_messages(&body, bot_id))
}

/// Parse groups from JSON response body.
pub fn parse_groups(body: &str) -> Vec<Group> {
    let objects = json::extract_array_objects(body);
    let mut groups = Vec::new();
    for obj in &objects {
        if let (Some(name), Some(id)) = (
            json::extract_string(obj, "name"),
            json::extract_string(obj, "id"),
        ) {
            let internal_id = json::extract_string(obj, "internal_id").unwrap_or_default();
            groups.push(Group {
                name,
                id,
                internal_id,
            });
        }
    }
    groups
}

/// Parse messages from JSON response body.
/// `bot_identifiers` are strings (phone, UUID, username) to match in mentions.
pub fn parse_messages(body: &str, bot_id: &str) -> Vec<Message> {
    let envelopes = json::extract_array_objects(body);
    let mut messages = Vec::new();
    for envelope_obj in &envelopes {
        let attachments = extract_attachments(envelope_obj);
        let text = json::extract_string(envelope_obj, "message").unwrap_or_default();
        if text.is_empty() && attachments.is_empty() {
            continue;
        }
        let sender = json::extract_string(envelope_obj, "source")
            .or_else(|| json::extract_string(envelope_obj, "sourceNumber"))
            .unwrap_or_else(|| "unknown".to_string());
        let sender_name = json::extract_string(envelope_obj, "sourceName");
        let timestamp = json::extract_number(envelope_obj, "timestamp").unwrap_or(0);
        let group_id = json::extract_string(envelope_obj, "groupId");
        let mentions_bot = has_bot_mention(envelope_obj, bot_id);
        let quote = extract_quote(envelope_obj);
        let sender_uuid = json::extract_string(envelope_obj, "sourceUuid");
        let mentions = extract_mentions(envelope_obj);
        messages.push(Message {
            sender,
            sender_name,
            text,
            timestamp,
            group_id,
            mentions_bot,
            quote,
            sender_uuid,
            mentions,
            attachments,
        });
    }
    messages
}

/// Look up the bot's UUID from the identities endpoint.
pub fn get_bot_uuid(host: &str, port: u16, phone: &str) -> Result<String, String> {
    let path = format!("/v1/identities/{}", phone);
    let (status, body) = http::http_get(host, port, &path)?;

    if status != 200 {
        return Err(format!("Get identities failed (HTTP {}): {}", status, body));
    }

    // Find the identity entry whose "number" matches the bot's phone
    let objects = json::extract_array_objects(&body);
    for obj in &objects {
        if let Some(number) = json::extract_string(obj, "number") {
            if number == phone {
                if let Some(uuid) = json::extract_string(obj, "uuid") {
                    return Ok(uuid);
                }
            }
        }
    }

    Err("Bot UUID not found in identities".to_string())
}

/// Extract a quoted/replied-to message from the envelope, if present.
fn extract_quote(envelope_json: &str) -> Option<Quote> {
    // Find the "quote" object in the envelope
    let quote_idx = envelope_json.find("\"quote\"")?;
    let after_quote = &envelope_json[quote_idx..];

    // Find the opening brace of the quote object
    let brace_idx = after_quote.find('{')?;
    let quote_body = &after_quote[brace_idx..];

    // Find matching closing brace (string-aware to handle braces inside JSON values)
    let bytes = quote_body.as_bytes();
    let mut depth = 0;
    let mut end = 0;
    let mut in_string = false;
    let mut escape_next = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escape_next {
            escape_next = false;
            continue;
        }
        match b {
            b'\\' if in_string => escape_next = true,
            b'"' => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    if end == 0 {
        return None;
    }

    let quote_obj = &quote_body[..=end];

    let text = json::extract_string(quote_obj, "text")?;
    if text.is_empty() {
        return None;
    }

    let id = json::extract_number(quote_obj, "id").unwrap_or(0);

    let author = json::extract_string(quote_obj, "authorNumber")
        .or_else(|| json::extract_string(quote_obj, "authorUuid"))
        .or_else(|| json::extract_string(quote_obj, "author"))
        .unwrap_or_else(|| "unknown".to_string());

    Some(Quote { id, text, author })
}

/// Get the bot's display name from signal-cli by looking at its own identity in received messages.
/// Falls back to the phone number if name can't be determined.
pub fn get_bot_name(host: &str, port: u16, phone: &str) -> Option<String> {
    // Do a receive — the bot's own sync messages contain sourceName
    let path = format!("/v1/receive/{}", phone);
    let (status, body) = http::http_get(host, port, &path).ok()?;
    if status != 200 {
        return None;
    }

    // Look for sourceName in envelopes where source matches the bot's phone or UUID
    let envelopes = json::extract_array_objects(&body);
    for obj in &envelopes {
        if let Some(name) = json::extract_string(obj, "sourceName") {
            // Check if this is from the bot itself
            if let Some(source) = json::extract_string(obj, "sourceNumber") {
                if source == phone && !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Check if the envelope's mentions array references the bot.
/// Checks for any of the bot's identifiers (UUID, phone, username) in the mentions section.
fn has_bot_mention(envelope_json: &str, bot_id: &str) -> bool {
    let Some(mentions_idx) = envelope_json.find("\"mentions\"") else {
        return false;
    };
    let after_mentions = &envelope_json[mentions_idx..];
    let Some(end_idx) = after_mentions.find(']') else {
        return false;
    };
    let mentions_section = &after_mentions[..end_idx + 1];
    mentions_section.contains(bot_id)
}

/// Files attached to the message itself (not those inside a quoted message).
fn extract_attachments(envelope_json: &str) -> Vec<Attachment> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(envelope_json) else {
        return Vec::new();
    };
    let envelope = value.get("envelope").unwrap_or(&value);
    let list = envelope
        .pointer("/dataMessage/attachments")
        .or_else(|| envelope.pointer("/syncMessage/sentMessage/attachments"))
        .and_then(|a| a.as_array());
    list.map(|items| {
        items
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
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Attachment ids go into URL paths; allow only signal-cli's file-name characters.
fn is_safe_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Download a received attachment's bytes.
pub fn download_attachment(host: &str, port: u16, id: &str) -> Result<Vec<u8>, String> {
    if !is_safe_attachment_id(id) {
        return Err("Invalid attachment id".to_string());
    }
    let path = format!("/v1/attachments/{}", id);
    let (status, body) = http::request("GET", host, port, &path, None, None, 120)?;
    if status != 200 {
        return Err(format!("Attachment download failed (HTTP {})", status));
    }
    Ok(body)
}

/// Delete a received attachment from signal-cli's storage, where it otherwise stays unencrypted.
pub fn delete_attachment(host: &str, port: u16, id: &str) {
    if !is_safe_attachment_id(id) {
        return;
    }
    let path = format!("/v1/attachments/{}", id);
    match http::request("DELETE", host, port, &path, None, None, 30) {
        Ok((200..=204, _)) | Ok((404, _)) => {}
        Ok((status, _)) => eprintln!("Deleting an attachment failed (HTTP {})", status),
        Err(e) => eprintln!("Deleting an attachment failed: {}", e),
    }
}

/// Send several images in one message (shown as an album, in order), each as (file name, bytes).
pub fn send_images(
    host: &str,
    port: u16,
    phone: &str,
    recipient: &str,
    caption: &str,
    images: &[(String, Vec<u8>)],
) -> Result<(), String> {
    use base64::prelude::*;
    let attachments: Vec<String> = images
        .iter()
        .map(|(name, data)| {
            let safe: String = name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            format!(
                "data:image/png;filename={};base64,{}",
                safe,
                BASE64_STANDARD.encode(data)
            )
        })
        .collect();
    let body = serde_json::json!({
        "message": caption,
        "number": phone,
        "recipients": [recipient],
        "base64_attachments": attachments,
        "text_mode": "styled",
    });
    post_send(host, port, &body.to_string())
}

/// The message's own mentions (the first "mentions" array), sorted by position.
fn extract_mentions(envelope_json: &str) -> Vec<Mention> {
    let Some(idx) = envelope_json.find("\"mentions\"") else {
        return Vec::new();
    };
    let after = &envelope_json[idx..];
    let Some(end) = after.find(']') else {
        return Vec::new();
    };
    let mut found: Vec<(i64, Mention)> = json::extract_array_objects(&after[..=end])
        .iter()
        .filter_map(|obj| {
            let uuid = json::extract_string(obj, "uuid")?;
            let name = json::extract_string(obj, "name").unwrap_or_else(|| uuid.clone());
            let start = json::extract_number(obj, "start").unwrap_or(0);
            Some((start, Mention { name, uuid }))
        })
        .collect();
    found.sort_by_key(|(start, _)| *start);
    found.into_iter().map(|(_, m)| m).collect()
}

/// The text signal-cli-rest-api is left with after its styled-mode parser removes the markdown
/// markers. Mention offsets must point into this text, not the raw message.
fn styled_plain(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut prev = '\0';
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let escaped = prev == '\\';
        match c {
            '*' => {
                let mut run = 1;
                while run < 3 && chars.get(i + run) == Some(&'*') {
                    run += 1;
                }
                if escaped {
                    out.extend(std::iter::repeat_n('*', run));
                }
                i += run;
            }
            '|' if next == Some('|') => {
                if escaped {
                    out.push_str("||");
                }
                i += 2;
            }
            '~' | '`' => {
                if escaped {
                    out.push(c);
                }
                i += 1;
            }
            '\\' if matches!(next, Some('*' | '`' | '|' | '~')) => {
                prev = c;
                i += 1;
                continue;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
        prev = c;
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Finds "@Name" tags for known people in an outgoing message.
/// `people` is (display name, uuid). A tag matches the full name or its first word,
/// case-insensitively. Returns (start, length, uuid) in UTF-16 units of the styled text.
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
            let start = utf16_len(&styled_plain(&text[..at]));
            let length = utf16_len(&styled_plain(&text[at..end]));
            result.push((start, length, uuid.to_string()));
            pos = end;
        } else {
            pos = at + 1;
        }
    }
    result
}

/// Send a message with a base64 image attachment to a group.
pub fn send_image(
    host: &str,
    port: u16,
    phone: &str,
    group_id: &str,
    caption: &str,
    image_data: &[u8],
) -> Result<(), String> {
    use base64::prelude::*;
    let b64 = BASE64_STANDARD.encode(image_data);
    let json_body = format!(
        r#"{{"message":"{}","number":"{}","recipients":["{}"],"base64_attachments":["data:image/png;base64,{}"]}}"#,
        json::escape(caption),
        json::escape(phone),
        json::escape(group_id),
        b64,
    );

    let (status, body) = http::http_post(host, port, "/v2/send", &json_body)?;

    if status != 201 && status != 200 {
        if status == 400 && body.contains("Unregistered user") {
            eprintln!("Warning: image sent but some recipients are unregistered");
            return Ok(());
        }
        return Err(format!("Send image failed (HTTP {}): {}", status, body));
    }

    Ok(())
}

/// Build the JSON body for a send request.
pub fn build_send_body(phone: &str, group_id: &str, message: &str) -> String {
    build_send_body_with_mentions(phone, group_id, message, &[])
}

/// Like `build_send_body`, with `mentions` as (start, length, uuid) from `find_mentions`.
pub fn build_send_body_with_mentions(
    phone: &str,
    group_id: &str,
    message: &str,
    mentions: &[(usize, usize, String)],
) -> String {
    let mentions_json = if mentions.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = mentions
            .iter()
            .map(|(start, length, uuid)| {
                format!(
                    r#"{{"start":{},"length":{},"author":"{}"}}"#,
                    start,
                    length,
                    json::escape(uuid)
                )
            })
            .collect();
        format!(r#","mentions":[{}]"#, items.join(","))
    };
    format!(
        r#"{{"message":"{}","number":"{}","recipients":["{}"],"text_mode":"styled"{}}}"#,
        json::escape(message),
        json::escape(phone),
        json::escape(group_id),
        mentions_json,
    )
}

/// Send a group message, turning "@Name" for anyone in `people` (name, uuid) into a real tag.
pub fn send_message_tagging(
    host: &str,
    port: u16,
    phone: &str,
    group_id: &str,
    message: &str,
    people: &[(String, String)],
) -> Result<(), String> {
    let mentions = find_mentions(message, people);
    let json_body = build_send_body_with_mentions(phone, group_id, message, &mentions);
    post_send(host, port, &json_body)
}

/// Send a message to a specific group.
pub fn send_message(
    host: &str,
    port: u16,
    phone: &str,
    group_id: &str,
    message: &str,
) -> Result<(), String> {
    let json_body = build_send_body(phone, group_id, message);
    post_send(host, port, &json_body)
}

fn post_send(host: &str, port: u16, json_body: &str) -> Result<(), String> {
    let (status, body) = http::http_post(host, port, "/v2/send", json_body)?;

    // 200/201 = full success, 400 with "Unregistered user" = partial success (some members left Signal)
    if status != 201 && status != 200 {
        if status == 400 && body.contains("Unregistered user") {
            eprintln!("Warning: message sent but some recipients are unregistered");
            return Ok(());
        }
        return Err(format!("Send message failed (HTTP {}): {}", status, body));
    }

    Ok(())
}

/// Send a typing indicator to a group or DM recipient.
pub fn send_typing_indicator(
    host: &str,
    port: u16,
    phone: &str,
    recipient: &str,
) -> Result<(), String> {
    let path = format!("/v1/typing-indicator/{}", phone);
    let json_body = format!(r#"{{"recipient":"{}"}}"#, json::escape(recipient));
    let (status, body) = http::http_put(host, port, &path, &json_body)?;

    if status != 200 && status != 201 && status != 204 {
        return Err(format!(
            "Typing indicator failed (HTTP {}): {}",
            status, body
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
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
    fn test_find_mentions_offsets_skip_markdown_and_utf16() {
        // "**Ahoj** 😀 " becomes "Ahoj 😀 " (emoji is 2 UTF-16 units) -> start 8
        let m = find_mentions("**Ahoj** 😀 @Bob Smith", &people());
        assert_eq!(m, vec![(8, 10, "uuid-j".to_string())]);
    }

    #[test]
    fn test_styled_plain_matches_parser() {
        assert_eq!(styled_plain("**b** *i* ~s~ `m` ||x||"), "b i s m x");
        assert_eq!(styled_plain("\\*not\\*"), "*not*");
    }

    #[test]
    fn test_send_body_with_mentions() {
        let body =
            build_send_body_with_mentions("+1", "group.a", "@Bob", &[(0, 6, "u".to_string())]);
        assert!(body.ends_with(
            r#""text_mode":"styled","mentions":[{"start":0,"length":6,"author":"u"}]}"#
        ));
    }

    #[test]
    fn test_parse_attachment_only_message() {
        let body = r#"[{"envelope":{"source":"+1","sourceUuid":"su","timestamp":5,
            "dataMessage":{"message":null,"attachments":[{"contentType":"image/png","filename":"iris.png","id":"Ab12_x.png","size":2048}]}}}]"#;
        let msgs = parse_messages(body, "bot");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text, "");
        assert_eq!(
            msgs[0].attachments,
            vec![Attachment {
                id: "Ab12_x.png".into(),
                content_type: "image/png".into(),
                filename: Some("iris.png".into()),
                size: 2048
            }]
        );
    }

    #[test]
    fn test_attachment_ids_cannot_escape_the_path() {
        assert!(is_safe_attachment_id("Ab12_x.png"));
        assert!(!is_safe_attachment_id("../state.enc"));
        assert!(!is_safe_attachment_id("a/b"));
        assert!(!is_safe_attachment_id(""));
    }

    #[test]
    fn test_parse_mentions_in_order() {
        let body = r#"[{"envelope":{"source":"+1","sourceUuid":"su","sourceName":"Al","timestamp":1,
            "dataMessage":{"message":"\uFFFC hi \uFFFC","groupInfo":{"groupId":"g"},
            "mentions":[{"name":"Bo","uuid":"ub","start":5,"length":1},{"name":"Cy","uuid":"uc","start":0,"length":1}]}}}]"#;
        let msgs = parse_messages(body, "bot");
        assert_eq!(msgs[0].sender_uuid.as_deref(), Some("su"));
        let names: Vec<&str> = msgs[0].mentions.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["Cy", "Bo"]);
    }

    use super::*;

    #[test]
    fn test_parse_groups_realistic() {
        let body = r#"[
            {
                "name": "Family Chat",
                "id": "group.MkRpY0VRNWxPblNjNTE2VHRl",
                "internal_id": "2DicEQ5lOnSc516Tte0nVAd4",
                "members": ["+1234567890", "+0987654321"],
                "blocked": false,
                "admins": ["+1234567890"]
            },
            {
                "name": "Work Team",
                "id": "group.ckRzaEd4VmRzNnJaASAEsasa",
                "internal_id": "rGhGeVds6rZAIAQasa",
                "members": ["+1234567890"],
                "blocked": false,
                "admins": []
            }
        ]"#;

        let groups = parse_groups(body);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "Family Chat");
        assert_eq!(groups[0].id, "group.MkRpY0VRNWxPblNjNTE2VHRl");
        assert_eq!(groups[1].name, "Work Team");
        assert_eq!(groups[1].id, "group.ckRzaEd4VmRzNnJaASAEsasa");
    }

    #[test]
    fn test_parse_groups_empty() {
        let groups = parse_groups("[]");
        assert_eq!(groups.len(), 0);
    }

    #[test]
    fn test_parse_messages_realistic() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "sourceNumber": "+1987654321",
                    "sourceDevice": 1,
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "Hello there!",
                        "expiresInSeconds": 0,
                        "viewOnce": false,
                        "groupInfo": {
                            "groupId": "group.abc123",
                            "type": "DELIVER"
                        }
                    }
                }
            },
            {
                "envelope": {
                    "source": "+1555000111",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "Hi everyone!",
                        "groupInfo": {
                            "groupId": "group.abc123",
                            "type": "DELIVER"
                        }
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].sender, "+1987654321");
        assert_eq!(messages[0].text, "Hello there!");
        assert_eq!(messages[0].timestamp, 1612041718367);
        assert_eq!(messages[0].group_id.as_deref(), Some("group.abc123"));
        assert_eq!(messages[1].sender, "+1555000111");
        assert_eq!(messages[1].text, "Hi everyone!");
    }

    #[test]
    fn test_parse_messages_no_group() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "Direct message"
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "Direct message");
        assert_eq!(messages[0].group_id, None);
    }

    #[test]
    fn test_parse_messages_empty_text_skipped() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": ""
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn test_parse_messages_no_message_field_skipped() {
        // Envelopes without dataMessage.message (e.g., receipt messages) should be skipped
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "receiptMessage": {
                        "when": 1612041718367,
                        "isDelivery": true
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn test_parse_messages_empty_array() {
        let messages = parse_messages("[]", "+0000000000");
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn test_parse_messages_uses_source_number_fallback() {
        let body = r#"[
            {
                "envelope": {
                    "sourceNumber": "+1999888777",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "Fallback sender"
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].sender, "+1999888777");
    }

    #[test]
    fn test_parse_messages_with_source_name() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "sourceName": "Alice",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "Hello!",
                        "groupInfo": {
                            "groupId": "group.abc123",
                            "type": "DELIVER"
                        }
                    }
                }
            },
            {
                "envelope": {
                    "source": "+1555000111",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "Hi!",
                        "groupInfo": {
                            "groupId": "group.abc123",
                            "type": "DELIVER"
                        }
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].sender_name.as_deref(), Some("Alice"));
        assert_eq!(messages[1].sender_name, None);
    }

    #[test]
    fn test_parse_messages_detects_bot_mention_by_uuid() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "sourceName": "Alice",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "\uFFFC summarize please",
                        "mentions": [{"start": 0, "length": 1, "uuid": "00000000-0000-0000-0000-000000000099"}],
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "00000000-0000-0000-0000-000000000099");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].mentions_bot);
    }

    #[test]
    fn test_parse_messages_detects_bot_mention_by_phone() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "\uFFFC hi",
                        "mentions": [{"start": 0, "length": 1, "uuid": "some-uuid", "number": "+1111111111"}],
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+1111111111");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].mentions_bot);
    }

    #[test]
    fn test_parse_messages_no_mention_no_trigger() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "summarize please",
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "00000000-0000-0000-0000-000000000099");
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].mentions_bot);
    }

    #[test]
    fn test_parse_messages_mention_other_user_no_trigger() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041718367,
                    "dataMessage": {
                        "timestamp": 1612041718367,
                        "message": "\uFFFC what do you think?",
                        "mentions": [{"start": 0, "length": 1, "uuid": "other-uuid-here", "number": "+2222222222"}],
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "00000000-0000-0000-0000-000000000099");
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].mentions_bot);
    }

    #[test]
    fn test_parse_messages_with_quote() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "sourceName": "Bob",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "That's not right",
                        "quote": {
                            "id": 1612041718367,
                            "authorNumber": "+1555000111",
                            "authorUuid": "aaaa-bbbb",
                            "text": "The earth is flat"
                        },
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "That's not right");
        let quote = messages[0].quote.as_ref().unwrap();
        assert_eq!(quote.id, 1612041718367);
        assert_eq!(quote.text, "The earth is flat");
        assert_eq!(quote.author, "+1555000111");
    }

    #[test]
    fn test_parse_messages_with_quote_uuid_author() {
        let body = r#"[
            {
                "envelope": {
                    "source": "uuid-sender",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "Really?",
                        "quote": {
                            "id": 1612041718367,
                            "authorUuid": "uuid-original-author",
                            "text": "Some claim"
                        }
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        let quote = messages[0].quote.as_ref().unwrap();
        assert_eq!(quote.author, "uuid-original-author");
    }

    #[test]
    fn test_parse_messages_no_quote() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "Just a normal message"
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert!(messages[0].quote.is_none());
    }

    #[test]
    fn test_parse_messages_quote_empty_text_ignored() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "reply",
                        "quote": {
                            "id": 1612041718367,
                            "authorNumber": "+1555000111",
                            "text": ""
                        }
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert!(messages[0].quote.is_none());
    }

    #[test]
    fn test_parse_messages_quote_with_mention_and_reply() {
        // Real-world scenario: user replies to a message and @mentions the bot
        let body = r#"[
            {
                "envelope": {
                    "source": "user-uuid",
                    "sourceName": "Alice",
                    "timestamp": 1612041900000,
                    "dataMessage": {
                        "timestamp": 1612041900000,
                        "message": "\uFFFC is this true?",
                        "mentions": [{"start": 0, "length": 1, "uuid": "bot-uuid-123"}],
                        "quote": {
                            "id": 1612041800000,
                            "authorNumber": "+1555000111",
                            "text": "Vaccines cause autism"
                        },
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "bot-uuid-123");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].mentions_bot);
        let quote = messages[0].quote.as_ref().unwrap();
        assert_eq!(quote.text, "Vaccines cause autism");
        assert_eq!(quote.id, 1612041800000);
    }

    #[test]
    fn test_parse_messages_with_quote_containing_braces() {
        let body = r#"[
            {
                "envelope": {
                    "source": "+1987654321",
                    "sourceName": "Bob",
                    "timestamp": 1612041800000,
                    "dataMessage": {
                        "timestamp": 1612041800000,
                        "message": "What does that mean?",
                        "quote": {
                            "id": 1612041718367,
                            "authorNumber": "+1555000111",
                            "text": "use {key} syntax for templates like {name}"
                        },
                        "groupInfo": {"groupId": "group.abc123", "type": "DELIVER"}
                    }
                }
            }
        ]"#;

        let messages = parse_messages(body, "+0000000000");
        assert_eq!(messages.len(), 1);
        let quote = messages[0].quote.as_ref().unwrap();
        assert_eq!(quote.text, "use {key} syntax for templates like {name}");
        assert_eq!(quote.author, "+1555000111");
    }

    #[test]
    fn test_build_send_body_basic() {
        let body = build_send_body("+1234567890", "group.abc123", "Hello world");
        assert!(body.contains(r#""message":"Hello world""#));
        assert!(body.contains(r#""number":"+1234567890""#));
        assert!(body.contains(r#""recipients":["group.abc123"]"#));
        assert!(body.contains(r#""text_mode":"styled""#));
    }

    #[test]
    fn test_build_send_body_escapes_special_chars() {
        let body = build_send_body("+1234567890", "group.abc", "Line1\nLine2 \"quoted\"");
        assert!(body.contains(r#"Line1\nLine2 \"quoted\""#));
    }

    #[test]
    fn test_build_send_body_with_markdown() {
        let body = build_send_body("+1234567890", "group.abc", "**Bold** and *italic*");
        assert!(body.contains(r#"**Bold** and *italic*"#));
    }
}
