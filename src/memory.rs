//! Ephemeral conversation sessions, held only in the bot's memory.
//!
//! - `stay` mode: one session per group
//! - DMs: one session per sender
//! - Sessions end on `shut`, idle timeout or bot restart; nothing is written anywhere, and no
//!   chat is created in Open WebUI (the full history is sent with every request instead)

use serde::Serialize;
use std::collections::HashMap;

/// A message in the conversation history (OpenAI format).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: &str, content: &str) -> Self {
        ChatMessage {
            role: role.to_string(),
            content: content.to_string(),
        }
    }
}

const STAY_IDLE_TIMEOUT_SECS: u64 = 360; // 6 minutes
/// Older turns are dropped beyond this, so a long session can't grow without bound
const MAX_SESSION_MESSAGES: usize = 60;

/// An active conversation session.
pub struct Session {
    /// Message history (sent to the API on each request)
    pub messages: Vec<ChatMessage>,
    /// Model to use for this session
    pub model: String,
    /// Last time new messages were seen (UNIX seconds)
    pub last_activity: u64,
}

impl Session {
    fn new(model: &str) -> Self {
        Session {
            messages: Vec::new(),
            model: model.to_string(),
            last_activity: now_secs(),
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Manages ephemeral conversation sessions.
pub struct SessionManager {
    /// Group stay sessions: group_internal_id -> Session
    pub stay_sessions: HashMap<String, Session>,
    /// DM sessions: sender_id -> Session
    pub dm_sessions: HashMap<String, Session>,
}

impl SessionManager {
    pub fn new() -> Self {
        SessionManager {
            stay_sessions: HashMap::new(),
            dm_sessions: HashMap::new(),
        }
    }

    /// Get or create a DM session.
    pub fn get_or_create_dm(&mut self, sender: &str, model: &str) -> &mut Session {
        let session = self
            .dm_sessions
            .entry(sender.to_string())
            .or_insert_with(|| Session::new(model));
        session.model = model.to_string();
        session
    }

    /// Forget a DM conversation (e.g. after a persona switch).
    pub fn end_dm(&mut self, sender: &str) {
        self.dm_sessions.remove(sender);
    }

    /// Create a stay session for a group.
    pub fn start_stay(&mut self, group_id: &str, model: &str) {
        self.stay_sessions
            .insert(group_id.to_string(), Session::new(model));
    }

    /// End a stay session and forget its history.
    pub fn end_stay(&mut self, group_id: &str) {
        self.stay_sessions.remove(group_id);
    }

    /// Check if stay is active for a group.
    pub fn is_stay_active(&self, group_id: &str) -> bool {
        self.stay_sessions.contains_key(group_id)
    }

    /// Forget the stay conversation but keep listening (e.g. after a persona switch).
    pub fn reset_stay_history(&mut self, group_id: &str) {
        if let Some(session) = self.stay_sessions.get_mut(group_id) {
            session.messages.clear();
        }
    }

    /// Update last_activity for a stay session (call when new messages arrive).
    pub fn touch_stay(&mut self, group_id: &str) {
        if let Some(session) = self.stay_sessions.get_mut(group_id) {
            session.last_activity = now_secs();
        }
    }

    /// End any stay sessions idle for more than 6 minutes. Returns list of expired group IDs.
    pub fn expire_idle_stays(&mut self) -> Vec<String> {
        let now = now_secs();
        let expired: Vec<String> = self
            .stay_sessions
            .iter()
            .filter(|(_, s)| now.saturating_sub(s.last_activity) > STAY_IDLE_TIMEOUT_SECS)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            self.end_stay(id);
        }
        expired
    }
}

/// History this long (about 12k tokens) gets its older part summarized.
const COMPACT_AT_CHARS: usize = 48_000;
/// The newest turns, kept word for word when compacting.
const KEEP_RECENT: usize = 10;

const COMPACT_PROMPT: &str = "Summarize this chat conversation so it can continue without the \
     full transcript. Keep distinct Signal reply branches separate, with ms IDs, senders, \
     recipients and unresolved questions. Keep who said what, facts, decisions, promises, running \
     jokes and the tone; drop filler. Write in the conversation's language, as compact notes. \
     Output only the summary.";

/// When the history balloons, replace its older part with a summary written by `model`
/// (through the same ZDR path as every request), keeping the newest turns verbatim. On failure
/// it is left as is and `trim_history` still caps it.
pub fn compact(messages: &mut Vec<ChatMessage>, model: &str) {
    let Some(split) = compact_split(messages) else {
        return;
    };
    let transcript: String = messages[..split]
        .iter()
        .map(|m| format!("{}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n\n");
    let prompt = [
        ChatMessage::new("system", COMPACT_PROMPT),
        ChatMessage::new("user", &transcript),
    ];
    match crate::agent::complete_plain(model, &prompt, Some(0.2)) {
        Ok(summary) if !summary.trim().is_empty() => apply_summary(messages, split, &summary),
        Ok(_) => eprintln!("Compaction returned nothing"),
        Err(e) => eprintln!("Compaction failed: {}", e),
    }
}

/// Where to cut for compaction, if it's due: the kept part starts on a user turn, so turns
/// still alternate once the summary is folded into it.
fn compact_split(messages: &[ChatMessage]) -> Option<usize> {
    let size: usize = messages.iter().map(|m| m.content.len()).sum();
    if (size <= COMPACT_AT_CHARS && messages.len() < MAX_SESSION_MESSAGES - 2)
        || messages.len() <= KEEP_RECENT
    {
        return None;
    }
    let mut split = messages.len() - KEEP_RECENT;
    while split > 0 && messages[split].role != "user" {
        split -= 1;
    }
    (split > 0).then_some(split)
}

fn apply_summary(messages: &mut Vec<ChatMessage>, split: usize, summary: &str) {
    messages.drain(..split);
    let first = &mut messages[0];
    first.content = format!(
        "[Summary of the conversation so far]\n{}\n\n[Latest messages]\n{}",
        summary.trim(),
        first.content
    );
}

/// Drop the oldest turns beyond `MAX_SESSION_MESSAGES`.
pub fn trim_history(messages: &mut Vec<ChatMessage>) {
    if messages.len() > MAX_SESSION_MESSAGES {
        let excess = messages.len() - MAX_SESSION_MESSAGES;
        messages.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_manager_new() {
        let mgr = SessionManager::new();
        assert!(mgr.stay_sessions.is_empty());
        assert!(mgr.dm_sessions.is_empty());
    }

    #[test]
    fn test_stay_lifecycle() {
        let mut mgr = SessionManager::new();
        assert!(!mgr.is_stay_active("group1"));
        mgr.start_stay("group1", "m");
        assert!(mgr.is_stay_active("group1"));
        mgr.end_stay("group1");
        assert!(!mgr.is_stay_active("group1"));
    }

    #[test]
    fn test_expire_idle_stays() {
        let mut mgr = SessionManager::new();
        mgr.start_stay("old", "m");
        mgr.start_stay("fresh", "m");
        mgr.stay_sessions.get_mut("old").unwrap().last_activity = 0;
        assert_eq!(mgr.expire_idle_stays(), vec!["old".to_string()]);
        assert!(mgr.is_stay_active("fresh"));
    }

    #[test]
    fn test_dm_session_follows_model_change() {
        let mut mgr = SessionManager::new();
        mgr.get_or_create_dm("alice", "a")
            .messages
            .push(ChatMessage::new("user", "hi"));
        let session = mgr.get_or_create_dm("alice", "b");
        assert_eq!(session.model, "b");
        assert_eq!(session.messages.len(), 1);
        mgr.end_dm("alice");
        assert!(mgr.dm_sessions.is_empty());
    }

    #[test]
    fn test_trim_history_keeps_newest() {
        let mut msgs: Vec<ChatMessage> = (0..70)
            .map(|i| ChatMessage::new("user", &i.to_string()))
            .collect();
        trim_history(&mut msgs);
        assert_eq!(msgs.len(), MAX_SESSION_MESSAGES);
        assert_eq!(msgs[0].content, "10");
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    #[test]
    fn interleaved_signal_branches_survive_repeated_lossy_summaries() {
        use crate::conversation::{Archive, Pending};
        use crate::signal::{Message, Quote};
        let mut archive = Archive::default();
        let mut log = Vec::new();
        for (ms, text) in [(1, "ghost town"), (2, "private machine")] {
            let m = Message {
                sender: crate::bot_identity().0.clone(),
                timestamp: ms,
                text: text.into(),
                ..Default::default()
            };
            archive.insert("g", m.clone());
            log.push(ChatMessage::new("assistant", &archive.line("g", &m)));
        }
        for _ in 0..2 {
            for _ in 0..30 {
                log.push(ChatMessage::new("user", "other conversation"));
                log.push(ChatMessage::new("assistant", "unrelated challenge"));
            }
            let split = compact_split(&log).unwrap();
            apply_summary(&mut log, split, "They discussed something.");
        }
        assert!(!log.iter().any(|m| m.content.contains("ghost town")));
        let mut turn = Pending::default();
        for id in [2, 1] {
            let m = Message {
                sender: "chaishire".into(),
                sender_name: Some("Chaishire".into()),
                timestamp: 10 - id,
                text: "same answer".into(),
                quote: Some(Quote {
                    id,
                    author: crate::bot_identity().0.clone(),
                    text: "partial".into(),
                }),
                ..Default::default()
            };
            archive.insert("g", m.clone());
            turn.push(m, true);
        }
        let prompt = turn.prompt("g", &archive);
        for text in ["ghost town", "private machine"] {
            assert_eq!(prompt.matches(text).count(), 1);
        }
        for (i, id) in [(1, 2), (2, 1)] {
            let prefix = format!("#{i} ");
            let row = prompt
                .lines()
                .find_map(|s| s.strip_prefix(&prefix))
                .unwrap();
            let row: serde_json::Value = serde_json::from_str(row).unwrap();
            assert_eq!(row["reply_to"]["ms"], id);
            assert_eq!(row["ms"], 10 - id);
            assert!(row["from"].as_str().unwrap().starts_with("Chaishire"));
            assert!(row["reply_to"]["from"].as_str().unwrap().starts_with("you"));
        }
    }

    #[test]
    fn test_compaction_keeps_recent_turns_alternating() {
        let mut msgs: Vec<ChatMessage> = (0..30)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                ChatMessage::new(role, &format!("{} {}", i, "x".repeat(2000)))
            })
            .collect();
        let split = compact_split(&msgs).expect("over the limit");
        assert_eq!(msgs[split].role, "user");
        apply_summary(&mut msgs, split, "they talked about x");
        assert!(msgs.len() <= KEEP_RECENT + 1);
        assert_eq!(msgs[0].role, "user");
        assert!(msgs[0]
            .content
            .starts_with("[Summary of the conversation so far]\nthey talked"));
        assert!(msgs.last().unwrap().content.starts_with("29 "));
        let small = vec![ChatMessage::new("user", "hi"); 30];
        assert!(compact_split(&small).is_none(), "small histories stay");
    }
}
