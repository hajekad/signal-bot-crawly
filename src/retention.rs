//! Signal retention. One authenticated file per message; no plaintext transcript,
//! token database, filenames containing chat IDs, or secondary copy of quote text.
use crate::{
    channel::{Message, Quote},
    crypto, store,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Default, Serialize, Deserialize)]
pub struct Policy {
    pub boundary: usize,
    /// Local arrival watermark. Scheduled digests use calendar time instead.
    #[serde(default)]
    pub summarized: usize,
    /// Old deliveries remain evidence, never examples of the current character.
    #[serde(default)]
    pub voice_boundary: usize,
    /// Independent, disposable key for non-textual source annotations only.
    /// Kept in the encrypted policy, never in the message it annotates.
    #[serde(default)]
    pub annotation_key: Option<String>,
    pub timer: Option<u64>,
    pub updated: i64,
}

pub struct Vault {
    root: PathBuf,
    key: String,
}
impl Vault {
    pub fn new(path: &Path, key: &str, account: &str) -> Self {
        let key = crypto::derive(key, account.as_bytes());
        let root = path
            .with_extension("history")
            .join(crypto::derive(&key, b"account"));
        Self { root, key }
    }
    pub fn chat(&self, chat: &str) -> Files {
        let key = crypto::derive(&self.key, chat.as_bytes());
        Files {
            dir: self.root.join(crypto::derive(&key, b"directory")),
            key,
        }
    }
    pub fn restore(
        &self,
        mut visit: impl FnMut(String, Policy, Files, Vec<usize>),
    ) -> Result<(), String> {
        fs::create_dir_all(&self.root).map_err(|_| "Cannot open history")?;
        for entry in fs::read_dir(&self.root).map_err(|_| "Cannot list history")? {
            let dir = entry.map_err(|_| "Unreadable history entry")?.path();
            let meta = dir.join("policy.enc");
            if !meta.exists() {
                continue;
            }
            let (chat, policy): (String, Policy) =
                serde_json::from_slice(&store::read_sealed(&meta, &self.key)?)
                    .map_err(|_| "Invalid history policy")?;
            let files = self.chat(&chat);
            if files.dir != dir {
                return Err("Invalid history directory".into());
            }
            let mut ids = Vec::new();
            for f in fs::read_dir(&dir).map_err(|_| "Cannot list messages")? {
                let path = f.map_err(|_| "Unreadable message entry")?.path();
                if path.extension().is_some_and(|s| s == "tmp") {
                    fs::remove_file(path).map_err(|_| "Cannot clear interrupted write")?;
                    continue;
                }
                if path == meta {
                    continue;
                }
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str()?.parse().ok())
                    .ok_or("Invalid message file")?;
                if path != files.path(id) {
                    return Err("Invalid record name".into());
                }
                ids.push(id);
            }
            ids.sort_unstable();
            visit(chat, policy, files, ids);
        }
        Ok(())
    }
    pub fn policy(&self, chat: &str, p: &Policy) {
        store::write_sealed(
            &self.chat(chat).dir.join("policy.enc"),
            &self.key,
            &serde_json::to_vec(&(chat, p)).unwrap(),
        )
        .expect("Cannot save retention policy");
    }
}

pub struct Files {
    dir: PathBuf,
    key: String,
}
impl Files {
    fn path(&self, id: usize) -> PathBuf {
        self.dir.join(format!("{id}.enc"))
    }
    fn key(&self, id: usize) -> String {
        crypto::derive(&self.key, &(id as u64).to_le_bytes())
    }
    pub fn write(&self, id: usize, m: &Message) {
        store::write_sealed(
            &self.path(id),
            &self.key(id),
            &Zeroizing::new(serde_json::to_vec(m).unwrap()),
        )
        .expect("Cannot save sealed message");
    }
    /// Same authenticated record and lifetime as the source, with an optional
    /// independently revocable payload. Older readers ignore the extra field.
    pub fn annotate(&self, id: usize, m: &Message, secret: &str, data: &[u8]) {
        use base64::Engine;
        #[derive(Serialize)]
        struct Annotated<'a> {
            #[serde(flatten)]
            message: &'a Message,
            hints: String,
        }
        let sealed = crypto::seal(&crypto::derive(secret, &id.to_le_bytes()), data);
        let row = Annotated {
            message: m,
            hints: base64::engine::general_purpose::STANDARD.encode(sealed),
        };
        store::write_sealed(
            &self.path(id),
            &self.key(id),
            &Zeroizing::new(serde_json::to_vec(&row).unwrap()),
        )
        .expect("Cannot save sealed annotations");
    }

    pub fn restore(
        &self,
        id: usize,
        secret: Option<&str>,
    ) -> (Message, Option<Zeroizing<Vec<u8>>>) {
        use base64::Engine;
        #[derive(Deserialize)]
        struct Annotated {
            #[serde(flatten)]
            message: Message,
            hints: Option<String>,
        }
        let bytes = Zeroizing::new(
            store::read_sealed(&self.path(id), &self.key(id)).expect("Cannot authenticate message"),
        );
        let mut row: Annotated = serde_json::from_slice(&bytes).expect("Invalid message record");
        row.message.strip_legacy_labels();
        let hints = row.hints.zip(secret).and_then(|(text, secret)| {
            let sealed = base64::engine::general_purpose::STANDARD
                .decode(text)
                .ok()?;
            crypto::open(&crypto::derive(secret, &id.to_le_bytes()), &sealed)
                .ok()
                .map(Zeroizing::new)
        });
        (row.message, hints)
    }
    pub fn read(&self, id: usize) -> Message {
        let bytes = Zeroizing::new(
            store::read_sealed(&self.path(id), &self.key(id)).expect("Cannot authenticate message"),
        );
        let mut m: Message = serde_json::from_slice(&bytes).expect("Invalid message record");
        m.strip_legacy_labels();
        m
    }
    pub fn remove(&self, id: usize) {
        fs::remove_file(self.path(id)).expect("Cannot expire message");
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn deadline(m: &Message) -> i64 {
    match m.ttl {
        Some(t) if t > 0 => m
            .timestamp
            .saturating_add(i64::try_from(t.saturating_mul(1000)).unwrap_or(i64::MAX)),
        _ => i64::MAX,
    }
}

pub enum Change {
    Timer(i64, u64),
    Delete(Quote),
    Edit(Quote, String),
}
pub fn change(env: &serde_json::Value) -> Option<(String, Change)> {
    let edit = &env["editMessage"];
    let sync = &env["syncMessage"]["sentMessage"];
    let dm = if edit.is_object() {
        &edit["dataMessage"]
    } else if sync.is_object() {
        sync
    } else {
        &env["dataMessage"]
    };
    let sender = if sync.is_object() {
        crate::bot_identity().0.as_str()
    } else {
        env["sourceUuid"]
            .as_str()
            .or_else(|| env["sourceNumber"].as_str())
            .or_else(|| env["source"].as_str())?
    };
    let chat = dm["groupInfo"]["groupId"].as_str().or_else(|| {
        if sync.is_object() {
            sync["destinationNumber"]
                .as_str()
                .or_else(|| sync["destinationUuid"].as_str())
        } else {
            env["sourceNumber"]
                .as_str()
                .or_else(|| env["source"].as_str())
                .or(Some(sender))
        }
    })?;
    let target = |id, author: &str| Quote {
        id,
        author: crate::signal::account_key(author),
        text: String::new(),
    };
    let admin = &dm["adminDelete"];
    let change = if let Some(ts) = dm["remoteDelete"]["targetTimestamp"].as_i64() {
        Change::Delete(target(ts, sender))
    } else if let Some(ts) = admin["targetTimestamp"].as_i64() {
        Change::Delete(target(
            ts,
            admin["targetAuthorUuid"]
                .as_str()
                .or_else(|| admin["targetAuthorNumber"].as_str())?,
        ))
    } else if let Some(ts) = edit["targetSentTimestamp"].as_i64() {
        Change::Edit(
            target(ts, sender),
            dm["message"].as_str().unwrap_or_default().to_owned(),
        )
    } else if dm["isExpirationUpdate"] == true {
        Change::Timer(dm["timestamp"].as_i64()?, dm["expiresInSeconds"].as_u64()?)
    } else {
        return None;
    };
    let chat = if dm["groupInfo"]["groupId"].is_string() {
        if !matches!(
            crate::channel::Thread::of(chat),
            crate::channel::Thread::Group(_)
        ) {
            return None;
        }
        chat.to_owned()
    } else {
        let aci = if sync.is_object() {
            sync["destinationUuid"].as_str()
        } else {
            env["sourceUuid"].as_str()
        };
        if !dm["groupInfo"].is_null() || !crate::signal::is_aci(aci.unwrap_or(chat)) {
            return None;
        }
        crate::channel::active().dm_chat(chat, aci)
    };
    Some((chat, change))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{graph::Archive, signal};
    use serde_json::json;

    fn message(t: i64, text: &str, parent: i64) -> Message {
        Message {
            timestamp: t,
            text: text.into(),
            ttl: Some(0),
            sender: "dinah".into(),
            group_id: Some("g".into()),
            quote: (parent > 0).then(|| Quote {
                author: "dinah".into(),
                id: parent,
                text: "private excerpt".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn forgotten_fork_is_sealed_and_only_quoted_ancestry_returns_across_restarts() {
        let root =
            std::env::temp_dir().join(format!("crawly-fork-{}-{}", std::process::id(), now()));
        let vault = || Vault::new(&root.join("state"), "synthetic key", "account");
        let mut a = Archive::open(vault());
        for (t, text, parent) in [
            (1, "private root", 0),
            (2, "private cat", 1),
            (3, "private sibling", 1),
        ] {
            a.insert("g", message(t, text, parent));
        }
        a.forget("g");
        drop(a);
        let mut a = Archive::open(vault());
        a.insert("g", message(4, "private cat again", 0));
        let g = a.graph("g");
        assert!(g.nearest(&[4].into()).is_empty());
        assert!(!g.lookup(None, 0).unwrap().contains("root"));
        a.insert("g", message(5, "remember?", 2));
        drop(a);
        let mut a = Archive::open(vault());
        let g = a.graph("g");
        let lines = g.lookup(None, 0).unwrap();
        assert!(lines.contains("private root") && lines.contains("private cat"));
        assert!(!lines.contains("sibling") && !lines.contains("excerpt"));
        assert_eq!(g.children(1).collect::<Vec<_>>(), [2]);
        assert!(g
            .nodes
            .values()
            .all(|m| m.text.is_empty() && m.quote.as_ref().is_none_or(|q| q.text.is_empty())));
        for f in fs::read_dir(vault().chat("g").dir).unwrap() {
            let bytes = fs::read(f.unwrap().path()).unwrap();
            assert!(crypto::is_sealed(&bytes));
            assert!(!bytes.windows(7).any(|s| s == b"private"));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timer_change_does_not_extend_original_or_own_reply_and_offline_expiry_unlinks_files() {
        let root =
            std::env::temp_dir().join(format!("crawly-timer-{}-{}", std::process::id(), now()));
        let vault = || Vault::new(&root.join("state"), "synthetic key", "account");
        let mut a = Archive::open(vault());
        let t = now();
        let env = json!({"sourceUuid":"dinah","dataMessage":{"groupInfo":{"groupId":"g"},"expiresInSeconds":30,"message":"timed","timestamp":t}});
        a.insert("g", signal::parse_envelope(&env, &[]).unwrap());
        a.insert(
            "g",
            Message {
                ttl: None,
                sender: "bot".into(),
                ..message(t + 1, "also timed", t)
            },
        );
        let (chat,update)=change(&json!({"sourceUuid":"dinah","dataMessage":{"groupInfo":{"groupId":"g"},"isExpirationUpdate":true,"expiresInSeconds":0,"timestamp":t+2}})).unwrap();
        a.change(&chat, update);
        a.insert("g", message(t + 3, "keep", t));
        assert!(a.expire(t + 29999).is_empty());
        assert_eq!(a.expire(t + 30000), ["g"]);
        assert_eq!(a.graph("g").deadline(), t + 30001);
        assert!(!vault().chat("g").path(1).exists());
        a.expire(t + 30001);
        a.insert(
            "g",
            Message {
                ttl: Some(1),
                ..message(t - 10000, "expired offline", 0)
            },
        );
        drop(a);
        let a = Archive::open(vault());
        assert!(!vault().chat("g").path(4).exists());
        let g = &a.chats["g"];
        assert_eq!(g.nodes.len(), 1);
        assert_eq!(g.message(3).text, "keep");
        assert!(g.message(3).quote.unwrap().text.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unquoted_recurring_topics_and_scoped_deletes() {
        let mut a = Archive::default();
        for i in 1..=10 {
            a.insert("g", message(i * 2, "I am an open weight cat", 0));
            a.insert(
                "g",
                Message {
                    sender: "other".into(),
                    ..message(i * 2 + 1, "other topic", 0)
                },
            );
        }
        let g = a.graph("g");
        assert_eq!(g.parent(19), None);
        assert!(g.nearest(&[19].into()).iter().any(|(id, _)| *id == 1));
        assert_eq!(
            g.lookup(Some("open weight"), 0).unwrap().lines().count(),
            10
        );
        a.insert(
            "g",
            Message {
                sender: "other".into(),
                ..message(2, "same clock", 0)
            },
        );
        let (chat,delete)=change(&json!({"sourceUuid":"dinah","dataMessage":{"groupInfo":{"groupId":"g"},"remoteDelete":{"targetTimestamp":2}}})).unwrap();
        assert!(a.change(&chat, delete));
        let g = a.graph("g");
        assert!(!g.nodes.contains_key(&1));
        assert_eq!(g.message(21).text, "same clock");
        assert!(!g.nearest(&[19].into()).iter().any(|(id, _)| *id == 1));
        assert!(signal::parse_envelope(&json!({"sourceUuid":"dinah","dataMessage":{"message":"never archive","viewOnce":true}}),&[]).is_none());
    }
}
