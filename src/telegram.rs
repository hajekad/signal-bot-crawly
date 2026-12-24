//! Opt-in Telegram Bot API text transport. The token is part of the URL: never
//! log requests, transport errors or response bodies, or follow redirects.
use crate::channel::{Capabilities, Channel, Group, Inbound, Mention, Message, Quote};
use crate::{crypto::Private, retention};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, OnceLock},
    time::Duration,
};

pub fn chat_id(s: &str) -> Option<i64> {
    let raw = s.strip_prefix("tg:")?;
    let n = raw.parse::<i64>().ok()?;
    (n != 0 && n.to_string() == raw).then_some(n)
}

fn account(user: &Value) -> Option<String> {
    Some(format!("tg:{}", user["id"].as_i64().filter(|n| *n > 0)?))
}

trait Api: Send + Sync {
    fn call(&self, method: &str, body: Value) -> Result<Value, String>;
}

struct BotApi {
    token: String,
    http: ureq::Agent,
}
impl Api for BotApi {
    fn call(&self, method: &str, body: Value) -> Result<Value, String> {
        let error = || format!("Telegram {method} failed");
        let mut response = self
            .http
            .post(format!(
                "https://api.telegram.org/bot{}/{method}",
                self.token
            ))
            .send_json(body)
            .map_err(|_| error())?;
        let mut data: Value = response.body_mut().read_json().map_err(|_| error())?;
        if data["ok"] != true || data["result"].is_null() {
            return Err(error());
        }
        Ok(data["result"].take())
    }
}

// Only retain addresses, not another copy of chat history. A Telegram message
// number has meaning in exactly one chat. Never guess a target on cache miss.
struct Address {
    chat: String,
    author: String,
    timestamp: i64,
    number: i64,
}
#[derive(Default)]
struct State {
    offset: i64,
    addresses: VecDeque<Address>,
    names: HashMap<String, String>,
    sent: Vec<Private>,
}
impl State {
    fn remember(&mut self, chat: &str, author: &str, wire: &Value) -> Option<i64> {
        let number = wire["message_id"].as_i64().filter(|n| *n > 0)?;
        let date = wire["date"]
            .as_i64()
            .filter(|t| *t > 0)?
            .checked_mul(1000)?;
        let mut timestamp = date.checked_add(number % 1000)?;
        for a in self.addresses.iter().rev().filter(|a| a.chat == chat) {
            if a.number == number {
                return None;
            }
        }
        // A group may skip IDs. Resolve same-second collisions locally.
        while self
            .addresses
            .iter()
            .any(|a| a.chat == chat && a.timestamp == timestamp)
        {
            timestamp = timestamp.checked_add(1)?;
        }
        if self.addresses.len() >= 4096 {
            self.addresses.pop_front();
        }
        self.addresses.push_back(Address {
            chat: chat.into(),
            author: author.into(),
            timestamp,
            number,
        });
        Some(timestamp)
    }
    fn quote(&self, chat: &str, parent: &Value) -> Option<Quote> {
        let number = parent["message_id"].as_i64()?;
        let author = account(&parent["from"])?;
        if parent["chat"]["id"].as_i64()? != chat_id(chat)? {
            return None;
        }
        let a = self
            .addresses
            .iter()
            .rev()
            .find(|a| a.chat == chat && a.number == number && a.author == author)?;
        Some(Quote {
            id: a.timestamp,
            author,
            text: String::new(),
        })
    }
}

pub struct Telegram {
    api: Box<dyn Api>,
    pub id: String,
    username: String,
    name: String,
    groups: Vec<String>,
    dms: Vec<String>,
    state: Mutex<State>,
}

impl Telegram {
    pub fn connect(dms: &[String]) -> Result<Self, String> {
        let token = std::env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default();
        if !token.split_once(':').is_some_and(|(id, key)| {
            id.parse::<u64>().is_ok()
                && !key.is_empty()
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        }) {
            return Err("Set TELEGRAM_BOT_TOKEN to your BotFather token".into());
        }
        let groups: Vec<_> = std::env::var("TELEGRAM_GROUPS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if groups.iter().any(|g| !chat_id(g).is_some_and(|n| n < 0))
            || dms
                .iter()
                .any(|d| d != "*" && !chat_id(d).is_some_and(|n| n > 0))
            || (groups.is_empty() && dms.is_empty())
        {
            return Err(
                "Allow Telegram chats with TELEGRAM_GROUPS=tg:-123 or DM_ALLOW=tg:123".into(),
            );
        }
        let api = BotApi {
            token,
            http: ureq::Agent::config_builder()
                .max_redirects(0)
                .timeout_global(Some(Duration::from_secs(15)))
                .build()
                .new_agent(),
        };
        let me = api.call("getMe", json!({}))?;
        Ok(Self {
            api: Box::new(api),
            id: account(&me).ok_or("Missing Telegram id")?,
            username: me["username"]
                .as_str()
                .ok_or("Missing bot username")?
                .into(),
            name: me["first_name"].as_str().ok_or("Missing bot name")?.into(),
            groups,
            dms: dms.to_vec(),
            state: Mutex::default(),
        })
    }
    fn allowed(&self, chat: &str) -> bool {
        match chat_id(chat) {
            Some(n) if n > 0 => self.dms.iter().any(|d| d == "*" || d == chat),
            Some(_) => self.groups.iter().any(|g| g == chat),
            None => false,
        }
    }
    fn parse(&self, state: &mut State, update: &Value) -> Option<Inbound> {
        let edited = update["edited_message"].is_object();
        let wire = &update[if edited { "edited_message" } else { "message" }];
        let from = &wire["from"];
        if from["is_bot"] != false
            || !wire["sender_chat"].is_null()
            || wire["chat"]["is_forum"] == true
            || wire["is_topic_message"] == true
        {
            return None;
        }
        let sender = account(from)?;
        let chat = format!("tg:{}", wire["chat"]["id"].as_i64()?);
        if !self.allowed(&chat) {
            return None;
        }
        let group_id = match wire["chat"]["type"].as_str()? {
            "private" if chat == sender => None,
            "group" | "supergroup" if chat_id(&chat)? < 0 => Some(chat.clone()),
            _ => return None,
        };
        if edited {
            let q = state.quote(&chat, wire)?;
            return Some(Inbound::Change(
                chat,
                retention::Change::Edit(q, wire["text"].as_str()?.replace('\u{fffc}', "�")),
            ));
        }
        let (text, mentions) = addressed_text(wire, &self.username, &self.id)?;
        let parent = &wire["reply_to_message"];
        let quote = state.quote(&chat, parent);
        let mentions_bot = !mentions.is_empty()
            || (account(&parent["from"]).as_ref() == Some(&self.id)
                && parent["chat"]["id"] == wire["chat"]["id"]);
        let timestamp = state.remember(&chat, &sender, wire)?;
        if let Some(name) = from["first_name"].as_str() {
            state.names.insert(sender.clone(), name.into());
        }
        Some(Inbound::Message(Box::new(Message {
            sender: sender.clone(),
            sender_uuid: Some(sender),
            text,
            mentions,
            mentions_bot,
            quote,
            group_id,
            timestamp,
            ..Default::default()
        })))
    }
    fn send(
        &self,
        to: &str,
        text: &str,
        reply: Option<&Message>,
        live: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if !self.allowed(to) {
            return Err("Telegram chat not allowed".into());
        }
        let mut params = json!({"chat_id":chat_id(to),"link_preview_options":{"is_disabled":true}});
        let mut quote = None;
        if let Some(m) = reply.filter(|m| {
            m.group_id.as_deref().unwrap_or(&m.sender) == to
                || (m.group_id.is_none()
                    && m.sender == self.id
                    && chat_id(to).is_some_and(|id| id > 0))
        }) {
            let state = self.state.lock().unwrap();
            if let Some(a) = state
                .addresses
                .iter()
                .find(|a| a.chat == to && a.timestamp == m.timestamp && a.author == m.sender)
            {
                params["reply_parameters"] = json!({"message_id":a.number});
                quote = Some(Quote {
                    id: a.timestamp,
                    author: a.author.clone(),
                    text: String::new(),
                });
            }
        }
        let mut rest = text;
        while !rest.is_empty() {
            let end = rest.char_indices().nth(4096).map_or(rest.len(), |(i, _)| i);
            let (part, tail) = rest.split_at(end);
            params["text"] = json!(part);
            if !live() {
                return Err("Expired Telegram message".into());
            }
            let sent = self.api.call("sendMessage", params.clone())?;
            let mut state = self.state.lock().unwrap();
            let timestamp = state
                .remember(to, &self.id, &sent)
                .ok_or("Missing Telegram delivery id")?;
            let msg = Message {
                sender: self.id.clone(),
                sender_uuid: Some(self.id.clone()),
                sender_name: Some(self.name.clone()),
                timestamp,
                text: part.into(),
                group_id: chat_id(to).filter(|n| *n < 0).map(|_| to.to_owned()),
                quote: quote.take(),
                ..Default::default()
            };
            state.sent.push(Private::new(&(to, msg)));
            params.as_object_mut().unwrap().remove("reply_parameters");
            rest = tail;
        }
        Ok(())
    }
}

// Telegram entity offsets count UTF-16 code units, not bytes or Rust chars.
fn addressed_text(wire: &Value, username: &str, id: &str) -> Option<(String, Vec<Mention>)> {
    let text = wire["text"].as_str()?;
    let mut units: Vec<_> = text
        .encode_utf16()
        .map(|u| if u == 0xfffc { 0xfffd } else { u })
        .collect();
    let mut spans = Vec::new();
    for e in wire["entities"].as_array().into_iter().flatten() {
        if !matches!(e["type"].as_str(), Some("mention" | "text_mention")) {
            continue;
        }
        let start = usize::try_from(e["offset"].as_u64()?).ok()?;
        let end = start.checked_add(usize::try_from(e["length"].as_u64()?).ok()?)?;
        let snippet = String::from_utf16(units.get(start..end)?).ok()?;
        if (e["type"] == "mention" && snippet.eq_ignore_ascii_case(&format!("@{username}")))
            || (e["type"] == "text_mention" && account(&e["user"])?.as_str() == id)
        {
            spans.push((start, end));
        }
    }
    spans.sort_unstable();
    let mut mentions = Vec::new();
    let mut boundary = units.len();
    for (start, end) in spans.into_iter().rev() {
        if end > boundary || start >= end {
            return None;
        }
        units.splice(start..end, [0xfffc]);
        mentions.push(Mention {
            name: username.into(),
            uuid: id.into(),
        });
        boundary = start;
    }
    Some((String::from_utf16(&units).ok()?, mentions))
}

impl Channel for Telegram {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn own_id(&self, _: &str) -> Option<String> {
        Some(self.id.clone())
    }
    fn command_name<'a>(&'a self, _: &'a str) -> &'a str {
        &self.username
    }
    fn own_profile_name(&self, _: &str, _: &str) -> Option<String> {
        Some(self.name.clone())
    }
    fn dm_owns(&self, chat: &str, author: &str) -> bool {
        chat_id(chat).is_some_and(|id| id > 0) && (author == chat || author == self.id)
    }
    fn contact_names(&self) -> HashMap<String, String> {
        let mut names = std::mem::take(&mut self.state.lock().unwrap().names);
        names.insert(self.id.clone(), self.name.clone());
        names
    }
    fn list_groups(&self) -> Result<Vec<Group>, String> {
        Ok(self
            .groups
            .iter()
            .map(|id| Group {
                id: id.clone(),
                name: "Telegram group".into(),
                timer: None,
            })
            .collect())
    }
    fn receive(&self, _: &[&str], wait: bool) -> Result<Option<Vec<Inbound>>, String> {
        let offset = self.state.lock().unwrap().offset;
        let updates = self.api.call(
            "getUpdates",
            json!({
                "offset": offset,
                "timeout": if wait { crate::TICK.as_secs() } else { 0 },
                "limit": crate::MAX_BATCH,
                "allowed_updates": ["message", "edited_message"],
            }),
        )?;
        let mut batch = Vec::new();
        let mut state = self.state.lock().unwrap();
        for update in updates.as_array().ok_or("Invalid Telegram updates")? {
            let next = update["update_id"]
                .as_i64()
                .and_then(|i| i.checked_add(1))
                .ok_or("Invalid update id")?;
            if next <= state.offset {
                continue;
            }
            state.offset = next;
            if let Some(event) = self.parse(&mut state, update) {
                batch.push(event);
            }
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
    fn send_message(&self, to: &str, text: &str) -> Result<(), String> {
        self.send(to, text, None, &|| true)
    }
    fn send_message_when(
        &self,
        to: &str,
        text: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        self.send(to, text, None, live)
    }
    fn send_message_tagging(
        &self,
        to: &str,
        text: &str,
        _: &[(String, String)],
        until: i64,
    ) -> Result<(), String> {
        self.send_draft(to, text, &[], None, until)
    }
    fn send_draft(
        &self,
        to: &str,
        text: &str,
        _: &[(String, String)],
        reply: Option<&Message>,
        until: i64,
    ) -> Result<(), String> {
        self.send(to, text, reply, &|| retention::now() < until)
    }
    fn send_digest(&self, to: &str, text: &str, until: i64) -> Result<(), String> {
        self.send_draft(to, text, &[], None, until)
    }
    fn take_sent(&self) -> Vec<(String, Message)> {
        std::mem::take(&mut self.state.lock().unwrap().sent)
            .into_iter()
            .map(|p| p.read())
            .collect()
    }
    fn redact_ids(&self, text: &str) -> String {
        static IDS: OnceLock<regex::Regex> = OnceLock::new();
        IDS.get_or_init(|| regex::Regex::new(r"tg:-?[0-9]+").unwrap())
            .replace_all(text, "[id]")
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Thread;
    use std::sync::Arc;

    #[derive(Default)]
    struct FakeApi {
        calls: Mutex<Vec<(String, Value)>>,
        updates: Mutex<Vec<Value>>,
    }
    impl Api for Arc<FakeApi> {
        fn call(&self, method: &str, body: Value) -> Result<Value, String> {
            let mut calls = self.calls.lock().unwrap();
            calls.push((method.into(), body));
            match method {
                "getUpdates" => Ok(Value::Array(std::mem::take(
                    &mut *self.updates.lock().unwrap(),
                ))),
                "sendMessage" => Ok(json!({"message_id":100+calls.len(),"date":1700000001})),
                _ => panic!("unexpected method"),
            }
        }
    }
    fn bot() -> (Telegram, Arc<FakeApi>) {
        let api = Arc::new(FakeApi::default());
        (
            Telegram {
                api: Box::new(api.clone()),
                id: "tg:7".into(),
                name: "Crawly".into(),
                username: "CrawlyBot".into(),
                groups: vec!["tg:-90".into()],
                dms: vec!["tg:42".into()],
                state: Mutex::default(),
            },
            api,
        )
    }
    fn message() -> Value {
        json!({"message_id":15,"date":1700000000,"chat":{"type":"supergroup","id":-90},
               "from":{"id":42,"is_bot":false,"first_name":"Sam"},"text":"🦆 @CRAWLYbot hi",
               "entities":[{"type":"mention","offset":3,"length":10}]})
    }
    #[test]
    fn entities_use_utf16_and_only_wire_tags_address_the_bot() {
        let mut m = message();
        let (text, tags) = addressed_text(&m, "CrawlyBot", "tg:7").unwrap();
        assert_eq!(text, "🦆 \u{fffc} hi");
        assert_eq!(tags[0].uuid, "tg:7");
        m["entities"][0]["offset"] = json!(1);
        assert!(addressed_text(&m, "CrawlyBot", "tg:7").is_none());
        let m = json!({"text":"\u{fffc}@CrawlyBot"});
        let (text, tags) = addressed_text(&m, "CrawlyBot", "tg:7").unwrap();
        assert!(!text.contains('\u{fffc}') && tags.is_empty());
    }
    #[test]
    fn admission_is_chat_scoped_and_fails_closed() {
        let (bot, api) = bot();
        let mut s = State::default();
        let mut m = message();
        for chat in [
            json!({"id":-91,"type":"group"}),
            json!({"id":55,"type":"private"}),
            json!({"id":-90,"type":"supergroup","is_forum":true}),
        ] {
            m["chat"] = chat;
            assert!(bot.parse(&mut s, &json!({"message":m})).is_none());
        }
        m["chat"] = json!({"id":42,"type":"private"});
        m["from"]["is_bot"] = json!(true);
        assert!(bot.parse(&mut s, &json!({"message":m})).is_none());
        m["from"]["is_bot"] = json!(false);
        let Some(Inbound::Message(dm)) = bot.parse(&mut s, &json!({"message":m})) else {
            panic!()
        };
        assert!(dm.group_id.is_none());
        assert!(bot.dm_owns("tg:42", "tg:42"));
        assert!(bot.dm_owns("tg:42", &bot.id));
        assert!(!bot.dm_owns("tg:42", "tg:99"));
        assert!(!bot.dm_owns("tg:-90", &bot.id));
        assert_eq!(Thread::of(&dm.sender), Thread::Dm("tg:42".into()));
        assert!(matches!(Thread::of("tg:-90"), Thread::Group(_)));
        for id in ["+1234", "tg:042", "tg:99", "tg:-91"] {
            assert!(bot.send_message(id, "hi").is_err());
        }
        assert!(bot.send_message_when("tg:42", "hi", &|| false).is_err());
        assert!(bot.send_digest("tg:-90", "hi", 0).is_err());
        assert!(api.calls.lock().unwrap().is_empty());
        assert_eq!(bot.capabilities(), Capabilities::default());
        assert_eq!(bot.membership("tg:-90", "tg:42"), None);
    }
    #[test]
    fn polling_skips_duplicates_and_maps_both_directions_of_a_reply() {
        let (bot, api) = bot();
        let m = message();
        *api.updates.lock().unwrap() = vec![
            json!({"update_id":1,"message":m}),
            json!({"update_id":1,"message":m}),
            json!({"update_id":2,"unsupported":{}}),
        ];
        let batch = bot.receive(&[], true).unwrap().unwrap();
        assert_eq!(batch.len(), 1);
        let Inbound::Message(first) = &batch[0] else {
            panic!()
        };
        assert!(first.mentions_bot);
        assert_eq!(bot.contact_names()["tg:42"], "Sam");
        bot.send_draft("tg:-90", "hello", &[], Some(first), i64::MAX)
            .unwrap();
        let sent = bot.take_sent();
        assert_eq!(sent[0].1.quote.as_ref().unwrap().id, first.timestamp);
        let mut reply = message();
        reply["text"] = json!("again");
        reply["entities"] = json!([]);
        reply["message_id"] = json!(103);
        reply["reply_to_message"] = json!({"chat":m["chat"],"message_id":102,"from":{"id":7}});
        *api.updates.lock().unwrap() = vec![json!({"update_id":3,"message":reply})];
        let batch = bot.receive(&[], false).unwrap().unwrap();
        let Inbound::Message(next) = &batch[0] else {
            panic!()
        };
        assert!(next.mentions_bot);
        assert_eq!(next.quote.as_ref().unwrap().id, sent[0].1.timestamp);
        let calls = api.calls.lock().unwrap();
        assert_eq!(calls[1].1["reply_parameters"]["message_id"], 15);
        assert_eq!(calls[1].1["chat_id"], -90);
        assert_eq!(calls[2].1["offset"], 3);
        assert_eq!(calls[2].1["timeout"], 0);
    }
    #[test]
    fn edits_require_the_same_chat_and_author_and_never_run_commands() {
        let (bot, _) = bot();
        let mut s = State::default();
        let mut m = message();
        let Some(Inbound::Message(first)) = bot.parse(&mut s, &json!({"message":m})) else {
            panic!()
        };
        m["text"] = json!("forget");
        let Some(Inbound::Change(_, retention::Change::Edit(q, _))) =
            bot.parse(&mut s, &json!({"edited_message":m}))
        else {
            panic!()
        };
        assert_eq!(q.id, first.timestamp);
        m["from"]["id"] = json!(99);
        assert!(bot.parse(&mut s, &json!({"edited_message":m})).is_none());
        assert!(s.quote("tg:42", &m).is_none());
        m["message_id"] = json!(1015);
        assert_ne!(s.remember("tg:-90", "tg:99", &m).unwrap(), first.timestamp);
    }
    #[test]
    fn long_unicode_sends_check_liveness_per_part() {
        let (bot, api) = bot();
        let text = "🚀".repeat(4100);
        bot.send_message("tg:42", &text).unwrap();
        assert_eq!(
            bot.take_sent()
                .into_iter()
                .map(|(_, m)| m.text)
                .collect::<String>(),
            text
        );
        assert_eq!(api.calls.lock().unwrap().len(), 2);
        let live = std::cell::Cell::new(true);
        assert!(bot
            .send_message_when("tg:42", &text, &|| live.replace(false))
            .is_err());
        assert_eq!(api.calls.lock().unwrap().len(), 3);
    }
}
