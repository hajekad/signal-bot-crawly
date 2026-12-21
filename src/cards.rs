//! Character cards uploaded to each chat (a group, or a DM by sender), stored encrypted.
//!
//! - Each card's PNG is one sealed file in `dir`, named by a keyed hash, so file names reveal
//!   nothing about the card or the chat without the secret.
//! - The ordered card list and the picked persona of every chat live in a sealed index.
//! - Index 0 means "no persona" (plain bot); cards are numbered from 1 in upload order.

use crate::store::{read_sealed, write_sealed, EncryptedStore};
use crate::tavern::{self, Card};
use crate::{
    graph::{Archive, Graph},
    retention,
    signal::Message,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const MAX_CARDS_PER_CHAT: usize = 30;
pub const MAX_CARD_BYTES: usize = 20 * 1024 * 1024;
/// Generated lore and examples are derived from private chat evidence.
/// Only an independently supplied definition can travel with an assignment.
pub fn generated(id: &str) -> bool {
    id.starts_with("m-")
}

pub struct CardStore {
    dir: PathBuf,
    secret: String,
    index: EncryptedStore,
    /// Parsed cards by file id
    cache: HashMap<String, Card>,
}

pub struct Added {
    pub number: usize,
    pub card: Card,
    pub duplicate: bool,
}

/// Kept only in the sealed index, never in the exported card. Include the
/// quoted context too: a parent can change without the reply being edited.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct Support {
    ids: Vec<usize>,
    stamp: [u8; 32],
    until: i64,
}

impl Support {
    // Graph IDs alone survive edits. Bind the sample to the actual lines and
    // labels given to mimic, including the scope and target of each quote.
    fn line(m: &Message) -> Option<[u8; 32]> {
        let data = zeroize::Zeroizing::new(
            serde_json::to_vec(&(
                m.timestamp,
                &m.sender_uuid,
                &m.sender,
                &m.sender_name,
                &m.text,
                &m.group_id,
                &m.quote,
                m.ttl,
            ))
            .ok()?,
        );
        Some(Sha256::digest(&data).into())
    }

    fn read(graph: &Graph, ids: Vec<usize>) -> Option<Self> {
        let mut stamp = Sha256::new();
        let mut until = i64::MAX;
        if ids.is_empty() {
            return None;
        }
        for &id in &ids {
            if !graph.live(id) {
                return None;
            }
            let m = graph.message(id);
            until = until.min(retention::deadline(&m));
            stamp.update((id as u64).to_le_bytes());
            // A previously unique quote target can become ambiguous.
            stamp.update((graph.parent(id).unwrap_or_default() as u64).to_le_bytes());
            stamp.update(Self::line(&m)?);
        }
        Some(Self {
            ids,
            stamp: stamp.finalize().into(),
            until,
        })
    }
}

impl CardStore {
    #[cfg(test)]
    pub fn open(dir: &str, secret: &str) -> Self {
        Self::open_migrating(dir, secret, secret)
    }

    /// Like `open`; cards encrypted with `fallback_secret` (an earlier key) are re-encrypted.
    pub fn open_migrating(dir: &str, secret: &str, fallback_secret: &str) -> Self {
        let dir = PathBuf::from(dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("Failed to create card directory: {}", e);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let index_path = dir.join("index.enc");
        let (index, rekeyed) =
            EncryptedStore::open_rekeying(&index_path.to_string_lossy(), secret, fallback_secret);
        let store = CardStore {
            dir,
            secret: secret.to_string(),
            index,
            cache: HashMap::new(),
        };
        if rekeyed {
            store.rekey_cards(fallback_secret);
        }
        store
    }

    /// Re-encrypt every card file from `old_secret` to the current secret.
    fn rekey_cards(&self, old_secret: &str) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("card") {
                continue;
            }
            if read_sealed(&path, &self.secret).is_ok() {
                continue;
            }
            match read_sealed(&path, old_secret)
                .and_then(|png| write_sealed(&path, &self.secret, &png))
            {
                Ok(()) => {}
                Err(e) => eprintln!("Failed to re-encrypt a card file: {}", e),
            }
        }
    }

    fn ids(&self, chat: &str) -> Vec<String> {
        self.index
            .get(&cards_key(chat))
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn set_ids(&mut self, chat: &str, ids: &[String]) {
        if ids.is_empty() {
            self.index.remove(&cards_key(chat));
        } else {
            self.index.set(&cards_key(chat), &ids.join(","));
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.card", id))
    }

    /// A file id that is stable for the same card in the same chat, and opaque without the secret.
    fn file_id(&self, chat: &str, png: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(b"signal-bot-crawly card id\0");
        h.update(self.secret.as_bytes());
        h.update([0]);
        h.update(chat.as_bytes());
        h.update([0]);
        h.update(png);
        h.finalize()
            .iter()
            .take(16)
            .map(|b| format!("{:02x}", b))
            .collect()
    }

    pub fn count(&self, chat: &str) -> usize {
        self.ids(chat).len()
    }

    /// Validate and store a card PNG. Uploading the same file again returns its existing number.
    pub fn add(&mut self, chat: &str, png: &[u8]) -> Result<Added, String> {
        self.store(chat, png, None)
    }

    pub fn add_mimic(
        &mut self,
        chat: &str,
        bytes: &[u8],
        graph: &Graph,
        said: &[(Option<Message>, Message)],
    ) -> Result<Added, String> {
        let mut ids = Vec::new();
        for (parent, m) in said {
            let source_id = |source: &Message| {
                let id = graph.id(source)?;
                (graph.live(id) && Support::line(source)? == Support::line(&graph.message(id))?)
                    .then_some(id)
            };
            let id = source_id(m).ok_or("Missing or changed source.")?;
            ids.push(id);
            if let Some(parent) = parent {
                let p = source_id(parent).ok_or("Missing or changed quote.")?;
                if graph.parent(id) != Some(p) {
                    return Err("The quoted message changed.".into());
                }
                ids.push(p);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let support = Support::read(graph, ids).ok_or("Source no longer available.")?;
        if retention::now() >= graph.deadline() || crate::signal::pending_withdrawal(&[chat]) {
            return Err("The conversation changed while I was making the card.".into());
        }
        self.store(chat, bytes, Some(support))
    }

    fn store(&mut self, chat: &str, png: &[u8], support: Option<Support>) -> Result<Added, String> {
        if png.len() > MAX_CARD_BYTES {
            return Err(format!(
                "The file is too big (max {} MB).",
                MAX_CARD_BYTES / 1024 / 1024
            ));
        }
        let card = tavern::read_card_file(png).map_err(|e| tavern::card_file_error_text(&e))?;
        let mut fingerprint = self.file_id(chat, png);
        if support.is_some() {
            fingerprint.insert_str(0, "m-");
        }
        let mut ids = self.ids(chat);
        // Old ids are bare fingerprints. A new upload after removal must not
        // restore permission for a pending request, even for identical bytes.
        if let Some(pos) = ids
            .iter()
            .position(|i| i.split('.').next() == Some(fingerprint.as_str()))
        {
            return Ok(Added {
                number: pos + 1,
                card,
                duplicate: true,
            });
        }
        if ids.len() >= MAX_CARDS_PER_CHAT {
            return Err(format!(
                "This chat already has {} characters, the maximum. Remove one first.",
                MAX_CARDS_PER_CHAT
            ));
        }
        let id = format!(
            "{fingerprint}.{}",
            crate::crypto::random_secret().replace('/', "_")
        );
        write_sealed(&self.file(&id), &self.secret, png)?;
        if let Some(s) = support {
            self.index.set(
                &format!("support:{id}"),
                &serde_json::to_string(&s).unwrap(),
            );
        }
        ids.push(id.clone());
        self.set_ids(chat, &ids);
        self.cache.insert(id, card.clone());
        Ok(Added {
            number: ids.len(),
            card,
            duplicate: false,
        })
    }

    fn id_at(&self, chat: &str, number: usize) -> Result<String, String> {
        self.id_and_deadline(chat, number).map(|(id, _)| id)
    }

    fn id_and_deadline(&self, chat: &str, number: usize) -> Result<(String, i64), String> {
        let ids = self.ids(chat);
        if number == 0 || number > ids.len() {
            return Err(match ids.len() {
                0 => "There are no characters in this chat yet.".to_string(),
                n => format!("There is no character {}. Pick 1 to {}.", number, n),
            });
        }
        let id = &ids[number - 1];
        let until = if generated(id) {
            self.support(id)
                .filter(|s| !s.ids.is_empty() && s.until > retention::now())
                .ok_or("This character's sources are no longer available.")?
                .until
        } else {
            i64::MAX
        };
        Ok((id.clone(), until))
    }

    fn support(&self, id: &str) -> Option<Support> {
        serde_json::from_str(self.index.get(&format!("support:{id}"))?).ok()
    }

    // Before support records, generated JSON shared the upload namespace.
    // Don't infer provenance from PNG metadata or from a new explicit upload.
    fn legacy_mimic(&self, id: &str) -> bool {
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(bytes) = read_sealed(&self.file(id), &self.secret) else {
            return false;
        };
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return false;
        };
        let data = &json["data"];
        data["creator"] == "Crawly"
            && data["creator_notes"] == "Made by Crawly from how this person writes in one chat."
            && data["tags"]
                .as_array()
                .is_some_and(|tags| tags.iter().any(|tag| tag == "from chat"))
    }

    /// Validate before call handling starts too, including chats whose
    /// entire history expired offline or did not survive the restart.
    pub fn restore_sources(&mut self, archive: &mut Archive) {
        let chats: Vec<_> = self
            .index
            .keys()
            .filter_map(|k| k.strip_prefix("cards:").map(str::to_owned))
            .collect();
        for chat in chats {
            let mut retired = false;
            for (i, id) in self.ids(&chat).into_iter().enumerate().rev() {
                if self.legacy_mimic(&id) {
                    // An independently uploaded copy could be byte-identical.
                    // Quarantine by unlinking from the index, keeping it sealed.
                    retired |= self.persona(&chat) == i + 1;
                    self.detach(&chat, i + 1);
                }
            }
            if self.revalidate(&chat, archive.chats.get(&chat)) || retired {
                archive.switch_voice(&chat);
            }
        }
    }

    /// None is a forget boundary: no old generated persona may survive it.
    /// Return whether the active voice was retired.
    pub fn revalidate(&mut self, chat: &str, graph: Option<&Graph>) -> bool {
        let mut retired = false;
        for (i, id) in self.ids(chat).into_iter().enumerate().rev() {
            if !generated(&id) {
                continue;
            }
            let valid = graph.zip(self.support(&id)).is_some_and(|(g, old)| {
                old.until > retention::now()
                    && Support::read(g, old.ids.clone()).as_ref() == Some(&old)
            });
            if !valid {
                retired |= self.persona(chat) == i + 1;
                self.discard(chat, i + 1);
            }
        }
        retired
    }

    /// The card with this number (1-based).
    pub fn card(&mut self, chat: &str, number: usize) -> Result<Card, String> {
        let id = self.id_at(chat, number)?;
        if let Some(card) = self.cache.get(&id) {
            return Ok(card.clone());
        }
        let png = read_sealed(&self.file(&id), &self.secret)?;
        let card = tavern::read_card_file(&png).map_err(|e| tavern::card_file_error_text(&e))?;
        self.cache.insert(id, card.clone());
        Ok(card)
    }

    pub fn selected_id(&self, chat: &str) -> Option<String> {
        self.id_at(chat, self.persona(chat)).ok()
    }

    /// Millisecond cutoff for a conversation using the current voice.
    pub fn selected_deadline(&self, chat: &str) -> i64 {
        let n = self.persona(chat);
        if n == 0 {
            return i64::MAX;
        }
        self.id_and_deadline(chat, n).map_or(0, |(_, until)| until)
    }

    // Resolve through this chat's index before consulting the shared cache or disk.
    fn selected_number(&self, chat: &str, id: &str) -> Option<usize> {
        self.ids(chat).iter().position(|i| i == id).map(|i| i + 1)
    }

    pub fn selected_card(&mut self, chat: &str, id: &str) -> Option<Card> {
        self.card(chat, self.selected_number(chat, id)?).ok()
    }

    pub fn selected_png(&self, chat: &str, id: &str) -> Option<Vec<u8>> {
        self.png(chat, self.selected_number(chat, id)?)
            .ok()
            .flatten()
    }

    /// The stored file of the card with this number (1-based): its PNG, or its JSON.
    pub fn bytes(&self, chat: &str, number: usize) -> Result<Vec<u8>, String> {
        let id = self.id_at(chat, number)?;
        read_sealed(&self.file(&id), &self.secret)
    }

    /// The original PNG of the card with this number (1-based); None for a card uploaded as JSON.
    pub fn png(&self, chat: &str, number: usize) -> Result<Option<Vec<u8>>, String> {
        let id = self.id_at(chat, number)?;
        let bytes = read_sealed(&self.file(&id), &self.secret)?;
        Ok(bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(bytes))
    }

    /// Delete a card. Later cards move up one number; the persona follows its card.
    pub fn remove(&mut self, chat: &str, number: usize) -> Result<Card, String> {
        let card = self.card(chat, number)?;
        self.discard(chat, number);
        Ok(card)
    }

    fn discard(&mut self, chat: &str, number: usize) {
        let id = self.detach(chat, number);
        remove_file(&self.file(&id));
        if generated(&id) {
            self.index.remove(&format!("support:{id}"));
        }
    }

    fn detach(&mut self, chat: &str, number: usize) -> String {
        let persona = self.persona(chat);
        let mut ids = self.ids(chat);
        let id = ids.remove(number - 1);
        // A crash mid-removal must never select the next card in the list.
        if persona >= number {
            self.set_persona_unchecked(chat, 0);
        }
        self.set_ids(chat, &ids);
        self.cache.remove(&id);
        if persona > number {
            self.set_persona_unchecked(chat, persona - 1);
        }
        id
    }

    /// The picked persona number (0 = none).
    pub fn persona(&self, chat: &str) -> usize {
        let n = self
            .index
            .get(&persona_key(chat))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if n > self.count(chat) {
            0
        } else {
            n
        }
    }

    pub fn set_persona(&mut self, chat: &str, number: usize) -> Result<(), String> {
        if number != 0 {
            self.card(chat, number)?;
        }
        self.set_persona_unchecked(chat, number);
        Ok(())
    }

    fn set_persona_unchecked(&mut self, chat: &str, number: usize) {
        if number == 0 {
            self.index.remove(&persona_key(chat));
        } else {
            self.index.set(&persona_key(chat), &number.to_string());
        }
    }

    /// The active persona's card, if one is picked and readable.
    pub fn active(&mut self, chat: &str) -> Option<Card> {
        let n = self.persona(chat);
        if n == 0 {
            return None;
        }
        match self.card(chat, n) {
            Ok(card) => Some(card),
            Err(e) => {
                eprintln!("Active persona can't be loaded: {}", e);
                None
            }
        }
    }
}

fn cards_key(chat: &str) -> String {
    format!("cards:{}", chat)
}

fn persona_key(chat: &str) -> String {
    format!("persona:{}", chat)
}

fn remove_file(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("Failed to delete a card file: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::*;

    fn card_png(name: &str) -> Vec<u8> {
        let json = format!(r#"{{"spec":"chara_card_v2","data":{{"name":"{}"}}}}"#, name);
        let mut text = b"chara\0".to_vec();
        text.extend(BASE64_STANDARD.encode(json).bytes());
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in [(&b"tEXt"[..], text), (&b"IEND"[..], Vec::new())] {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(&data);
            png.extend([0u8; 4]);
        }
        png
    }

    fn temp_dir(name: &str) -> String {
        let dir = format!("/tmp/signal-bot-cards-{}-{}", name, std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn card_commands_require_a_whole_selector_in_the_addressed_chat() {
        use crate::{chat_command, Command};
        let dir = temp_dir("prose");
        let mut cards = CardStore::open(&dir, "secret");
        cards.add("a", &card_png("Silver Bell")).unwrap();
        let parse = |text, room, store: &mut CardStore| {
            chat_command(text, &None, store, room, || vec!["Silver Fox".into()])
        };
        assert!(
            matches!(parse("use silver fox", "a", &mut cards), Command::Use(name) if name == "Silver Fox")
        );
        for text in [
            "Persona off? What an odd phrase.",
            "Persona 0 was the last command.",
            "Persona Silver Bell sings.",
            "Remove character Silver Bell from the story.",
            "Export characteristically small files.",
            "Help me understand this.",
            "Models of the solar system",
            "Useful work",
            "Use the other one",
            "Imagine \u{fffc}",
            "Search \u{fffc}",
            "Connection issues?",
            "Summary of my day:",
        ] {
            assert!(matches!(parse(text, "a", &mut cards), Command::Unknown));
        }
        assert!(matches!(
            parse("persona Silver Bell", "b", &mut cards),
            Command::Unknown
        ));
        assert!(matches!(
            parse("persona silver bell", "a", &mut cards),
            Command::Persona(Some(_))
        ));
        assert!(matches!(
            parse("export character silver bell", "a", &mut cards),
            Command::ExportCharacter(Some(_))
        ));
        assert!(matches!(
            parse("remove character silver bell", "a", &mut cards),
            Command::RemoveCharacter(Some(_))
        ));
        assert!(
            matches!(parse("persona 0", "b", &mut cards), Command::Persona(Some(s)) if s == "0")
        );
        assert!(matches!(
            parse("\u{fffc} search bike \u{fffc} parts", "a", &mut cards),
            Command::Search(query) if query.split_whitespace().eq(["bike", "parts"])
        ));
        assert!(matches!(
            parse("\u{fffc} imagine \u{fffc} a red kite", "a", &mut cards),
            Command::Imagine(prompt) if prompt == "a red kite"
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_add_list_persona_and_persistence() {
        let dir = temp_dir("persist");
        {
            let mut store = CardStore::open(&dir, "secret");
            assert_eq!(store.add("g1", &card_png("Iris")).unwrap().number, 1);
            assert_eq!(store.add("g1", &card_png("Maya")).unwrap().number, 2);
            assert!(store.add("g1", &card_png("Iris")).unwrap().duplicate);
            assert_eq!(store.count("g1"), 2);
            assert_eq!(store.count("dm-other"), 0);
            store.set_persona("g1", 2).unwrap();
            assert!(store.set_persona("g1", 3).is_err());
        }
        // Survives a restart, and nothing on disk is readable without the secret
        let mut store = CardStore::open(&dir, "secret");
        assert_eq!(store.persona("g1"), 2);
        assert_eq!(store.active("g1").unwrap().name, "Maya");
        assert_eq!(store.png("g1", 1).unwrap(), Some(card_png("Iris")));
        for entry in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("Iris"));
        }
        assert_eq!(CardStore::open(&dir, "wrong").count("g1"), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn selection_is_scoped_and_survives_renumbering_but_not_removal() {
        let dir = temp_dir("selection");
        let mut store = CardStore::open(&dir, "s");
        let png = card_png("B");
        store.add("group", &card_png("A")).unwrap();
        store.add("group", &png).unwrap();
        store.add("dm", &png).unwrap();
        store.set_persona("group", 2).unwrap();
        let id = store.selected_id("group").unwrap();
        store.set_persona("group", 1).unwrap();
        store.remove("group", 1).unwrap();
        assert!(store.selected_id("group").is_none());
        assert!(store.selected_card("dm", &id).is_none());
        assert!(store.selected_png("dm", &id).is_none());
        assert_eq!(store.selected_card("group", &id).unwrap().name, "B");
        assert_eq!(store.selected_png("group", &id), Some(png.clone()));
        store.remove("group", 1).unwrap();
        store.add("group", &png).unwrap();
        assert!(store.selected_card("group", &id).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_quarantines_only_legacy_generated_json_without_replacing_the_voice() {
        let dir = temp_dir("legacy");
        let mut cards = CardStore::open(&dir, "s");
        let json = serde_json::json!({
            "spec":"chara_card_v3", "spec_version":"3.0",
            "data":{"name":"Old", "creator":"Crawly",
                "creator_notes":"Made by Crawly from how this person writes in one chat.",
                "tags":["other", "from chat"]}
        });
        let old = serde_json::to_vec_pretty(&json).unwrap();
        let mut upload = json.clone();
        upload["data"]["tags"] = serde_json::json!(["other"]);
        upload["data"]["name"] = "Upload".into();
        let upload = serde_json::to_vec(&upload).unwrap();
        for (chat, selection) in [("g", 1), ("h", 2)] {
            let ids = [&old, &upload, &card_png("Genuine")].map(|bytes| {
                let id = cards.file_id(chat, bytes);
                write_sealed(&cards.file(&id), "s", bytes).unwrap();
                id
            });
            cards.set_ids(chat, &ids);
            cards.set_persona(chat, selection).unwrap();
        }
        let legacy = cards.selected_id("g").unwrap();
        let supplied = cards.selected_id("h").unwrap();
        drop(cards);
        for _ in 0..2 {
            let mut cards = CardStore::open(&dir, "s");
            cards.restore_sources(&mut Archive::default());
            assert!(cards.active("g").is_none());
            assert!(cards.selected_card("g", &legacy).is_none());
            assert_eq!(read_sealed(&cards.file(&legacy), "s").unwrap(), old);
            assert_eq!(cards.selected_id("h").as_ref(), Some(&supplied));
            assert_eq!(cards.active("h").unwrap().name, "Upload");
            assert_eq!(cards.selected_deadline("h"), i64::MAX);
            assert_eq!(cards.card("g", 2).unwrap().name, "Genuine");
            assert_eq!(cards.add("g", &old).unwrap().number, 3);
            assert!(cards.selected_card("g", &legacy).is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_late_quote_parent_retires_the_sampled_voice_and_its_draft() {
        let dir = temp_dir("late_parent");
        let mut cards = CardStore::open(&dir, "s");
        let mut a = Archive::default();
        let reply = Message {
            group_id: Some("g".into()),
            timestamp: 2,
            sender: "writer".into(),
            text: "reply".into(),
            quote: Some(crate::signal::Quote {
                id: 1,
                author: "parent".into(),
                text: String::new(),
            }),
            ..Default::default()
        };
        a.insert("g", reply.clone());
        let g = a.graph("g");
        let said = g.spoken_by(&["writer"], retention::now(), 10);
        cards.add_mimic("g", &card_png("Early"), g, &said).unwrap();
        cards.set_persona("g", 1).unwrap();
        let mut turn = crate::Pending::default();
        turn.push(reply, true);
        turn.draft = Some("old answer".into());
        let mut pending = HashMap::from([("g".into(), crate::crypto::Private::new(&turn))]);
        a.insert(
            "g",
            Message {
                group_id: Some("g".into()),
                timestamp: 1,
                sender: "parent".into(),
                text: "question".into(),
                ..Default::default()
            },
        );
        crate::refresh_relinked(&mut a, &mut cards, &mut pending);
        assert!(cards.active("g").is_none());
        assert_eq!(cards.count("g"), 0);
        assert!(pending["g"].read::<crate::Pending>().draft.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timed_parent_limits_voice_and_stale_samples_are_rejected() {
        let dir = temp_dir("timed");
        let mut cards = CardStore::open(&dir, "s");
        let mut a = Archive::default();
        let now = retention::now();
        a.insert(
            "g",
            Message {
                group_id: Some("g".into()),
                timestamp: now,
                sender: "parent".into(),
                text: "question".into(),
                ttl: Some(60),
                ..Default::default()
            },
        );
        a.insert(
            "g",
            Message {
                group_id: Some("g".into()),
                timestamp: now + 1,
                sender: "writer".into(),
                text: "reply".into(),
                ttl: Some(120),
                quote: Some(crate::signal::Quote {
                    id: now,
                    author: "parent".into(),
                    text: String::new(),
                }),
                ..Default::default()
            },
        );
        let g = &a.chats["g"];
        let said = g.spoken_by(&["writer"], now, 10);
        let png = card_png("Timed");
        let mut stale = said.clone();
        stale[0].0.as_mut().unwrap().sender_name = Some("Changed".into());
        assert!(cards.add_mimic("g", &png, g, &stale).is_err());
        let mut stale = said.clone();
        stale[0].1.quote.as_mut().unwrap().author = "changed".into();
        assert!(cards.add_mimic("g", &png, g, &stale).is_err());
        cards.add_mimic("g", &png, g, &said).unwrap();
        assert_eq!(cards.selected_deadline("g"), i64::MAX);
        cards.set_persona("g", 1).unwrap();
        assert_eq!(cards.selected_deadline("g"), now + 60_000);
        let id = cards.selected_id("g").unwrap();
        // Simulate crossing the deadline between sweeps.
        let mut support = cards.support(&id).unwrap();
        support.until = now;
        cards.index.set(
            &format!("support:{id}"),
            &serde_json::to_string(&support).unwrap(),
        );
        assert_eq!(cards.selected_deadline("g"), 0);
        assert!(cards.selected_card("g", &id).is_none());
        assert!(cards.bytes("g", 1).is_err());
        assert!(cards.revalidate("g", Some(g)));
        assert_eq!(cards.count("g"), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_volatile_source_retires_voice_on_restart() {
        let dir = temp_dir("volatile");
        let open = || {
            Archive::open(retention::Vault::new(
                &Path::new(&dir).join("state"),
                "s",
                "test",
            ))
        };
        let mut a = open();
        a.insert(
            "g",
            Message {
                group_id: Some("g".into()),
                timestamp: 1,
                sender: "writer".into(),
                text: "volatile".into(),
                ..Default::default()
            },
        );
        let g = &a.chats["g"];
        let mut cards = CardStore::open(&dir, "s");
        cards
            .add_mimic(
                "g",
                &card_png("Lost"),
                g,
                &g.spoken_by(&["writer"], retention::now(), 10),
            )
            .unwrap();
        cards.add("g", &card_png("Next")).unwrap();
        cards.set_persona("g", 1).unwrap();
        let id = cards.selected_id("g").unwrap();
        drop(cards);
        drop(a);
        let mut cards = CardStore::open(&dir, "s");
        cards.restore_sources(&mut open());
        assert_eq!(cards.persona("g"), 0);
        assert!(!cards.file(&id).exists());
        assert!(cards.support(&id).is_none());
        assert_eq!(cards.card("g", 1).unwrap().name, "Next");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn generated_card_requires_unchanged_sources_including_quoted_context() {
        use crate::retention::{Change, Vault};
        use crate::signal::Quote;
        let dir = temp_dir("supported");
        let open = || Archive::open(Vault::new(&Path::new(&dir).join("state"), "secret", "test"));
        let mut a = open();
        let mut cards = CardStore::open(&dir, "secret");
        let q = Quote {
            id: 1,
            author: "other".into(),
            text: String::new(),
        };
        for (i, sender) in ["other", "writer", "third"].into_iter().enumerate() {
            a.insert(
                "g",
                Message {
                    group_id: Some("g".into()),
                    timestamp: i as i64 + 1,
                    sender: sender.into(),
                    text: format!("sample {i}"),
                    quote: (i == 1).then(|| q.clone()),
                    ttl: Some(0),
                    ..Default::default()
                },
            );
        }
        let make = |cards: &mut CardStore, a: &Archive| {
            let g = &a.chats["g"];
            cards
                .add_mimic(
                    "g",
                    &card_png("One"),
                    g,
                    &g.spoken_by(&["writer"], retention::now(), 10),
                )
                .unwrap();
        };
        make(&mut cards, &a);
        cards.set_persona("g", 1).unwrap();
        let id = cards.selected_id("g").unwrap();
        assert!(generated(&id));
        assert_eq!(cards.add("g", &card_png("One")).unwrap().number, 2);
        drop(cards);
        let mut cards = CardStore::open(&dir, "secret");
        let mut a = open();
        cards.restore_sources(&mut a);
        assert_eq!(cards.selected_id("g"), Some(id.clone()));
        a.change("g", Change::Edit(q.clone(), "revised".into()));
        assert!(cards.revalidate("g", a.chats.get("g")));
        assert!(cards.selected_card("g", &id).is_none());
        assert_eq!(cards.persona("g"), 0);
        assert!(!cards.file(&id).exists());
        make(&mut cards, &a);
        a.change("g", Change::Delete(q));
        let mut cards = CardStore::open(&dir, "secret");
        cards.restore_sources(&mut open());
        assert_eq!(cards.count("g"), 1);
        make(&mut cards, &a);
        a.forget("g");
        cards.revalidate("g", None);
        assert_eq!(cards.count("g"), 1);
        assert_eq!(cards.card("g", 1).unwrap().name, "One");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_remove_shifts_numbers_and_persona() {
        let dir = temp_dir("remove");
        let mut store = CardStore::open(&dir, "s");
        for name in ["A", "B", "C"] {
            store.add("g", &card_png(name)).unwrap();
        }
        store.set_persona("g", 3).unwrap();
        assert_eq!(store.remove("g", 1).unwrap().name, "A");
        assert_eq!(store.persona("g"), 2);
        assert_eq!(store.card("g", 2).unwrap().name, "C");
        store.remove("g", 2).unwrap();
        assert_eq!(store.persona("g"), 0);
        assert!(store.active("g").is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2); // index + card B
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_cards_follow_a_key_change() {
        let dir = temp_dir("rekey");
        {
            let mut store = CardStore::open(&dir, "api-key");
            store.add("g", &card_png("Iris")).unwrap();
            store.set_persona("g", 1).unwrap();
        }
        let mut store = CardStore::open_migrating(&dir, "state-key", "api-key");
        assert_eq!(store.active("g").unwrap().name, "Iris");
        let mut reopened = CardStore::open(&dir, "state-key");
        assert_eq!(reopened.card("g", 1).unwrap().name, "Iris");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_rejects_non_cards() {
        let dir = temp_dir("reject");
        let mut store = CardStore::open(&dir, "s");
        assert!(store.add("g", b"\x89PNG\r\n\x1a\n").is_err());
        assert!(store.add("g", b"plain text").is_err());
        assert_eq!(store.count("g"), 0);
        std::fs::remove_dir_all(&dir).ok();
    }
}
