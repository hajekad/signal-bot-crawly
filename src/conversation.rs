//! Signal facts live outside the model's compactable conversation and draft.
use crate::{
    bot_identity, display_text, person_name, sender_label,
    signal::{Message, Quote},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Archive {
    chats: HashMap<String, BTreeMap<i64, Vec<Message>>>,
    speakers: HashMap<String, HashMap<String, usize>>,
    count: usize,
}

fn identity(m: &Message) -> &str {
    m.sender_uuid.as_deref().unwrap_or(&m.sender)
}

impl Archive {
    pub fn insert(&mut self, chat: &str, msg: Message) {
        let people = self.speakers.entry(chat.into()).or_default();
        let n = people.len() + 1;
        people.entry(identity(&msg).into()).or_insert(n);
        let bucket = self
            .chats
            .entry(chat.into())
            .or_default()
            .entry(msg.timestamp)
            .or_default();
        if let Some(old) = bucket.iter_mut().find(|m| identity(m) == identity(&msg)) {
            *old = msg;
        } else {
            bucket.push(msg);
            self.count += 1;
        }
    }

    pub fn resolve(&self, chat: &str, q: &Quote) -> Option<&Message> {
        if q.id == 0 {
            return None;
        }
        let bucket = self.chats.get(chat)?.get(&q.id)?;
        bucket
            .iter()
            .find(|m| m.sender == q.author || identity(m) == q.author)
            .or_else(|| (q.author == "unknown" && bucket.len() == 1).then(|| &bucket[0]))
    }

    pub fn get_mut(&mut self, chat: &str, timestamp: i64) -> Option<&mut Message> {
        let bucket = self.chats.get_mut(chat)?.get_mut(&timestamp)?;
        (bucket.len() == 1).then(|| &mut bucket[0])
    }

    pub fn trim(&mut self) {
        if self.count <= 12000 {
            return;
        }
        let mut keys: Vec<_> = self
            .chats
            .iter()
            .flat_map(|(chat, rows)| rows.keys().map(move |t| (*t, chat.clone())))
            .collect();
        keys.sort_unstable();
        for (t, chat) in keys {
            if self.count <= 10000 {
                break;
            }
            if let Some(rows) = self.chats.get_mut(&chat).and_then(|r| r.remove(&t)) {
                self.count -= rows.len();
            }
        }
    }

    fn speaker(&self, chat: &str, m: &Message) -> String {
        if identity(m) == bot_identity().0 {
            return format!("you ({})", bot_identity().1);
        }
        match self
            .speakers
            .get(chat)
            .and_then(|people| people.get(identity(m)))
        {
            Some(n) => format!("{} (p{n})", sender_label(m)),
            None => sender_label(m).into(),
        }
    }

    pub fn line(&self, chat: &str, m: &Message) -> String {
        let mut row = json!({"ms":m.timestamp,"from":self.speaker(chat,m),"text":display_text(m)});
        if let Some(q) = &m.quote {
            let mut parent = json!({"ms":q.id});
            if let Some(target) = self.resolve(chat, q) {
                parent["from"] = json!(self.speaker(chat, target));
            } else {
                parent["from"] = json!(if q.author == bot_identity().0 {
                    "you"
                } else {
                    person_name(Some(&q.author))
                });
                parent["quoted_text"] = json!(q.text.replace('\u{FFFC}', "@someone"));
            }
            row["reply_to"] = parent;
        }
        if !m.mentions.is_empty() {
            row["tags"] = json!(m
                .mentions
                .iter()
                .map(|tag| if tag.uuid == bot_identity().0 {
                    "you"
                } else {
                    person_name(Some(&tag.name))
                })
                .collect::<Vec<_>>());
        }
        row.to_string()
    }

    pub fn recent(&self, chat: &str, since: i64, exclude: &[Message]) -> Vec<Message> {
        let Some(rows) = self.chats.get(chat) else {
            return Vec::new();
        };
        let mut lines: Vec<_> = rows
            .range(since..)
            .rev()
            .flat_map(|(_, bucket)| bucket)
            .filter(|m| {
                !exclude
                    .iter()
                    .any(|e| e.timestamp == m.timestamp && identity(e) == identity(m))
            })
            .take(20)
            .cloned()
            .collect();
        lines.reverse();
        lines
    }

    // Breadth first: include each direct parent before spending space on remote
    // ancestors. Shared ancestors appear once, even when several branches converge.
    fn ancestors(&self, chat: &str, messages: &[Message]) -> String {
        let mut seen: HashSet<_> = messages
            .iter()
            .map(|m| (m.timestamp, identity(m)))
            .collect();
        let mut queue: std::collections::VecDeque<_> =
            messages.iter().filter_map(|m| m.quote.as_ref()).collect();
        let mut lines = String::new();
        while let Some(q) = queue.pop_front() {
            let Some(m) = self.resolve(chat, q) else {
                continue;
            };
            if !seen.insert((m.timestamp, identity(m))) {
                continue;
            }
            lines.push_str(&self.line(chat, m));
            lines.push('\n');
            if lines.len() < 24000 {
                queue.extend(m.quote.as_ref());
            }
        }
        lines
    }
}

#[derive(Default)]
pub struct Pending {
    pub messages: Vec<Message>,
    earlier: Vec<Message>,
    target: usize,
    pub draft: Option<String>,
    pub dirty: bool,
}

impl Pending {
    // Freeze the earlier window once so all numbers stay stable across revisions.
    pub fn candidates(&self) -> Vec<Message> {
        self.earlier.iter().chain(&self.messages).cloned().collect()
    }

    pub fn include_recent(&mut self, chat: &str, since: i64, archive: &Archive) {
        self.earlier = archive.recent(chat, since, &self.messages);
    }
    pub fn push(&mut self, m: Message, addressed: bool) {
        if addressed {
            self.target = self.messages.len()
        }
        self.messages.push(m);
        self.dirty = true;
    }
    pub fn target(&self) -> &Message {
        &self.messages[self.target]
    }
    pub fn prompt(&self, chat: &str, archive: &Archive) -> String {
        let ancestors = archive.ancestors(chat, &self.candidates());
        let mut prompt = format!(
            "Signal records (ms = Unix milliseconds). reply_to identifies the exact parent by \
             time and author, even across summaries. Never infer a reply from adjacency or \
             identical wording. Tags are separate recipients. These records override summaries. \
             Do not copy metadata into your answer.\nQuoted ancestors (reference only):\n{ancestors}"
        );
        if !self.earlier.is_empty() {
            prompt.push_str("Earlier messages (reference only, may overlap history):\n");
            for (i, m) in self.earlier.iter().enumerate() {
                prompt.push_str(&format!("#{} {}\n", i + 1, archive.line(chat, m)));
            }
        }
        prompt.push_str("Current messages in arrival order:\n");
        for (i, m) in self.messages.iter().enumerate() {
            prompt.push_str(&format!(
                "#{} {}\n",
                self.earlier.len() + i + 1,
                archive.line(chat, m)
            ));
        }
        prompt.push_str(&format!(
            "Answer #{} taking account of all updates and each separate branch. \
            Only numbers in these records are selectable.",
            self.earlier.len() + self.target + 1
        ));
        if let Some(draft) = &self.draft {
            prompt.push_str(&format!(
                "\nPrivate unsent draft (nobody saw it): {}\n\
                Revise using the whole conversation and new messages. Send only one answer. \
                Don't repeat completed tool actions.",
                json!(draft)
            ));
        }
        prompt
    }
}

#[derive(Default)]
pub struct Typing(HashMap<(String, String), Instant>);

impl Typing {
    pub fn observe(&mut self, env: &Value, own_ids: &[&str], now: Instant) {
        let Some(sender) = ["sourceNumber", "source", "sourceUuid"]
            .iter()
            .filter_map(|k| env[*k].as_str())
            .find(|s| !s.is_empty())
        else {
            return;
        };
        let who = env["sourceUuid"].as_str().unwrap_or(sender);
        if own_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(who) || id.eq_ignore_ascii_case(sender))
        {
            return;
        }
        let typing = &env["typingMessage"];
        let dm = &env["dataMessage"];
        let chat = typing["groupId"]
            .as_str()
            .or_else(|| dm["groupInfo"]["groupId"].as_str())
            .unwrap_or(sender);
        let key = (chat.into(), who.into());
        let grace = Duration::from_secs(10);
        match typing["action"].as_str() {
            // Signal refreshes active indicators; allow for a lost STOPPED.
            Some("STARTED") => {
                self.0.insert(key, now + Duration::from_secs(15) + grace);
            }
            Some("STOPPED") => {
                self.0.insert(key, now + grace);
            }
            _ if dm.is_object() && dm["reaction"].is_null() => {
                if let Some(deadline) = self.0.get_mut(&key).filter(|d| **d > now) {
                    *deadline = now + grace;
                }
            }
            _ => {}
        }
    }
    pub fn expire(&mut self, now: Instant) {
        self.0.retain(|_, until| *until > now);
    }
    pub fn blocked(&mut self, chat: &str, now: Instant) -> bool {
        self.expire(now);
        self.0.keys().any(|(id, _)| id == chat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_refresh_and_grace_are_per_participant_and_chat() {
        let mut typing = Typing::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let event = |who: &str, action: &str| json!({"sourceUuid":who,"typingMessage":{"groupId":"g","action":action}});
        typing.observe(&event("a", "STARTED"), &[], at(0));
        typing.observe(&event("b", "STARTED"), &[], at(1));
        typing.observe(&event("a", "STOPPED"), &[], at(2));
        typing.observe(&event("b", "STARTED"), &[], at(13));
        assert!(typing.blocked("g", at(27)));
        assert!(!typing.blocked("other", at(27)));
        typing.observe(&event("b", "STOPPED"), &[], at(28));
        typing.observe(&event("bot", "STARTED"), &["bot"], at(29));
        assert!(typing.blocked("g", at(37)));
        assert!(!typing.blocked("g", at(38)));
    }

    #[test]
    fn dm_message_ends_typing_and_supersedes_one_private_draft() {
        let mut typing = Typing::default();
        let now = Instant::now();
        typing.observe(
            &json!({"source":"a","typingMessage":{"action":"STARTED"}}),
            &[],
            now,
        );
        let mut turn = Pending::default();
        turn.push(
            Message {
                sender: "a".into(),
                text: "Tuesday".into(),
                timestamp: 1,
                ..Default::default()
            },
            true,
        );
        turn.draft = Some("Tuesday it is".into());
        turn.dirty = false;
        let env =
            json!({"source":"a","dataMessage":{"timestamp":2,"message":"Actually Wednesday"}});
        typing.observe(&env, &[], now + Duration::from_secs(2));
        turn.push(crate::signal::parse_envelope(&env, &[]).unwrap(), true);
        assert!(turn.dirty);
        assert_eq!(turn.target().timestamp, 2);
        assert!(typing.blocked("a", now + Duration::from_secs(11)));
        assert!(!typing.blocked("a", now + Duration::from_secs(12)));
        let archive = Archive::default();
        let prompt = turn.prompt("a", &archive);
        assert!(
            prompt.contains("Private unsent draft")
                && prompt.contains("Tuesday it is")
                && prompt.contains("Actually Wednesday")
        );
        assert!(archive.recent("a", 0, &[]).is_empty());
    }

    #[test]
    fn collisions_use_author_and_updates_do_not_retarget_a_group_reply() {
        let mut archive = Archive::default();
        for sender in ["one", "two"] {
            archive.insert(
                "g",
                Message {
                    sender: sender.into(),
                    sender_name: Some("Same".into()),
                    text: sender.into(),
                    timestamp: 5,
                    ..Default::default()
                },
            );
        }
        let q = Quote {
            id: 5,
            author: "one".into(),
            text: "embedded".into(),
        };
        assert_eq!(archive.resolve("g", &q).unwrap().text, "one");
        let mut turn = Pending::default();
        turn.push(
            Message {
                sender: "a".into(),
                timestamp: 6,
                quote: Some(q),
                ..Default::default()
            },
            true,
        );
        turn.include_recent("g", 0, &archive);
        turn.push(
            Message {
                sender: "b".into(),
                timestamp: 7,
                text: "aside".into(),
                ..Default::default()
            },
            false,
        );
        assert_eq!(turn.target().timestamp, 6);
        assert!(turn.prompt("g", &archive).contains("Answer #3"));
        let candidates = turn.candidates();
        assert_eq!(
            crate::parse_answer("[reply #3] ok", &candidates)
                .reply_to
                .unwrap()
                .timestamp,
            6
        );
    }
}
