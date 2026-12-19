//! Character cards uploaded to each chat (a group, or a DM by sender), stored encrypted.
//!
//! - Each card's PNG is one sealed file in `dir`, named by a keyed hash, so file names reveal
//!   nothing about the card or the chat without the secret.
//! - The ordered card list and the picked persona of every chat live in a sealed index.
//! - Index 0 means "no persona" (plain bot); cards are numbered from 1 in upload order.

use crate::store::{read_sealed, write_sealed, EncryptedStore};
use crate::tavern::{self, Card};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const MAX_CARDS_PER_CHAT: usize = 30;
pub const MAX_CARD_BYTES: usize = 20 * 1024 * 1024;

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
        if png.len() > MAX_CARD_BYTES {
            return Err(format!(
                "The file is too big (max {} MB).",
                MAX_CARD_BYTES / 1024 / 1024
            ));
        }
        let card = tavern::read_card_file(png).map_err(|e| tavern::card_file_error_text(&e))?;
        let id = self.file_id(chat, png);
        let mut ids = self.ids(chat);
        if let Some(pos) = ids.iter().position(|i| *i == id) {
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
        write_sealed(&self.file(&id), &self.secret, png)?;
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
        let ids = self.ids(chat);
        if number == 0 || number > ids.len() {
            return Err(match ids.len() {
                0 => "There are no characters in this chat yet.".to_string(),
                n => format!("There is no character {}. Pick 1 to {}.", number, n),
            });
        }
        Ok(ids[number - 1].clone())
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
        let persona = self.persona(chat);
        let mut ids = self.ids(chat);
        let id = ids.remove(number - 1);
        self.set_ids(chat, &ids);
        self.cache.remove(&id);
        remove_file(&self.file(&id));

        if persona == number {
            self.set_persona_unchecked(chat, 0);
        } else if persona > number {
            self.set_persona_unchecked(chat, persona - 1);
        }
        Ok(card)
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
