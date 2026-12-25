/// Encrypted persistent key-value store.
///
/// Stores minimal bot settings (model and persona selections, character card lists) encrypted
/// at rest with `crypto::seal` (XChaCha20-Poly1305).
///
/// File format: sealed UTF-8 lines of "key<TAB>value". Rewritten atomically on every save.
/// Files in the old unauthenticated format are read once and rewritten sealed.
use crate::crypto;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub struct EncryptedStore {
    path: PathBuf,
    secret: String,
    data: HashMap<String, String>,
}

impl EncryptedStore {
    /// Create or load a store. If the file exists, decrypt and load it.
    /// If it doesn't exist or can't be decrypted, start empty.
    #[cfg(test)]
    pub fn open(path: &str, secret: &str) -> Self {
        Self::open_migrating(path, secret, secret)
    }

    /// Like `open`, but also accepts a file encrypted with `fallback_secret` (an older key, or
    /// the old unauthenticated format) and rewrites it sealed with `secret`.
    pub fn open_migrating(path: &str, secret: &str, fallback_secret: &str) -> Self {
        Self::open_rekeying(path, secret, fallback_secret).0
    }

    /// `open_migrating`, also telling whether the file was rewritten from the fallback key.
    pub fn open_rekeying(path: &str, secret: &str, fallback_secret: &str) -> (Self, bool) {
        let path = PathBuf::from(path);
        let mut store = EncryptedStore {
            path,
            secret: secret.to_string(),
            data: HashMap::new(),
        };
        let migrated = store.load(fallback_secret);
        if migrated {
            println!("Re-encrypted {} with the current key", store.path.display());
            if let Err(e) = store.save() {
                eprintln!("Failed to rewrite migrated store: {}", e);
            }
        }
        (store, migrated)
    }

    /// Get a value by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.data.get(key).map(|s| s.as_str())
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.data.keys().map(String::as_str)
    }

    /// Publish related changes in one sealed write. A revocation must still
    /// take effect in memory if persistence fails.
    pub fn update(
        &mut self,
        edit: impl FnOnce(&mut HashMap<String, String>),
    ) -> Result<(), String> {
        edit(&mut self.data);
        self.save()
    }

    /// Unlike revocations, a preference change should only take effect if saved.
    pub fn try_preference(&mut self, key: String, value: Option<String>) -> Result<(), String> {
        let old = self.data.remove(&key);
        if let Some(value) = value {
            self.data.insert(key.clone(), value);
        }
        if let Err(e) = self.save() {
            self.data.remove(&key);
            if let Some(old) = old {
                self.data.insert(key, old);
            }
            return Err(e);
        }
        Ok(())
    }

    /// Set a key-value pair and persist to disk.
    pub fn set(&mut self, key: &str, value: &str) {
        self.data.insert(key.to_string(), value.to_string());
        if let Err(e) = self.save() {
            eprintln!("Failed to persist store: {}", e);
        }
    }

    /// Remove a key and persist.
    pub fn remove(&mut self, key: &str) {
        self.data.remove(key);
        if let Err(e) = self.save() {
            eprintln!("Failed to persist store: {}", e);
        }
    }

    /// Load and decrypt the store from disk. Returns true if it needs rewriting with the
    /// current secret (old format, or sealed with `fallback_secret`).
    fn load(&mut self, fallback_secret: &str) -> bool {
        let raw = match fs::read(&self.path) {
            Ok(data) => data,
            Err(_) => return false, // File doesn't exist yet — start empty
        };

        let (plaintext, legacy) = if !crypto::is_sealed(&raw) {
            (crypto::decrypt_legacy(fallback_secret, &raw), true)
        } else {
            match crypto::open(&self.secret, &raw) {
                Ok(pt) => (Ok(pt), false),
                Err(e) if fallback_secret != self.secret => {
                    match crypto::open(fallback_secret, &raw) {
                        Ok(pt) => (Ok(pt), true),
                        Err(_) => (Err(e), false),
                    }
                }
                Err(e) => (Err(e), false),
            }
        };
        let plaintext = match plaintext {
            Ok(pt) => pt,
            Err(e) => {
                eprintln!("Warning: could not decrypt store ({}), starting fresh", e);
                return false;
            }
        };

        let text = match String::from_utf8(plaintext) {
            Ok(t) => t,
            Err(_) => {
                eprintln!("Warning: store contains invalid UTF-8 after decryption, starting fresh");
                return false;
            }
        };

        for line in text.lines() {
            // Use tab as delimiter — can't appear in base64 group IDs or model names
            if let Some((key, value)) = line.split_once('\t') {
                let key = key.trim();
                let value = value.trim();
                if !key.is_empty() {
                    self.data.insert(key.to_string(), value.to_string());
                }
            }
        }
        legacy
    }

    /// Encrypt and write the store to disk atomically.
    fn save(&self) -> Result<(), String> {
        // Serialize
        let mut content = String::new();
        for (key, value) in &self.data {
            content.push_str(key);
            content.push('\t');
            content.push_str(value);
            content.push('\n');
        }

        write_sealed(&self.path, &self.secret, content.as_bytes())
    }
}

/// Encrypt `data` and write it to `path` atomically, readable by the owner only.
pub fn write_sealed(path: &Path, secret: &str, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create directory: {}", e))?;
    }
    let tmp_path = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp_path)
        .map_err(|e| format!("Failed to write temp file: {}", e))?;
    file.write_all(&crypto::seal(secret, data))
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Failed to write temp file: {}", e))?;
    fs::rename(&tmp_path, path).map_err(|e| format!("Failed to rename file: {}", e))
}

/// Read and decrypt a file written by `write_sealed`.
pub fn read_sealed(path: &Path, secret: &str) -> Result<Vec<u8>, String> {
    let raw = fs::read(path).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    crypto::open(secret, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path(name: &str) -> String {
        format!("/tmp/signal-bot-test-{}-{}", name, std::process::id())
    }

    #[test]
    fn test_store_set_and_get() {
        let path = temp_path("set-get");
        let mut store = EncryptedStore::open(&path, "test-secret");
        store.set("group.abc", "dolphin-mistral");
        assert_eq!(store.get("group.abc"), Some("dolphin-mistral"));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_persistence() {
        let path = temp_path("persist");
        {
            let mut store = EncryptedStore::open(&path, "test-secret");
            store.set("group.abc", "llama3:8b");
            store.set("group.xyz", "qwen3:14b");
        }
        // Reopen — should load persisted data
        {
            let store = EncryptedStore::open(&path, "test-secret");
            assert_eq!(store.get("group.abc"), Some("llama3:8b"));
            assert_eq!(store.get("group.xyz"), Some("qwen3:14b"));
        }
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_wrong_secret_starts_fresh() {
        let path = temp_path("wrong-secret");
        {
            let mut store = EncryptedStore::open(&path, "correct-secret");
            store.set("key", "value");
        }
        {
            let store = EncryptedStore::open(&path, "wrong-secret");
            // Should not be able to read the data
            assert!(store.get("key").is_none() || store.get("key") != Some("value"));
        }
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_remove() {
        let path = temp_path("remove");
        let mut store = EncryptedStore::open(&path, "secret");
        store.set("a", "1");
        store.set("b", "2");
        store.remove("a");
        assert!(store.get("a").is_none());
        assert_eq!(store.get("b"), Some("2"));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_overwrite() {
        let path = temp_path("overwrite");
        let mut store = EncryptedStore::open(&path, "secret");
        store.set("key", "old");
        store.set("key", "new");
        assert_eq!(store.get("key"), Some("new"));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_migrates_legacy_file() {
        let path = temp_path("legacy");
        // A legacy file: 12-byte nonce + plaintext XOR keystream; build it via decrypt_legacy symmetry
        let nonce = [3u8; 12];
        let mut legacy = nonce.to_vec();
        legacy.extend_from_slice(b"group.a\tqwen");
        let keystream_applied = crypto::decrypt_legacy("old", &legacy).unwrap();
        let mut file = nonce.to_vec();
        file.extend(keystream_applied);
        fs::write(&path, &file).unwrap();

        let store = EncryptedStore::open_migrating(&path, "new", "old");
        assert_eq!(store.get("group.a"), Some("qwen"));
        assert!(crypto::is_sealed(&fs::read(&path).unwrap()));
        let reopened = EncryptedStore::open(&path, "new");
        assert_eq!(reopened.get("group.a"), Some("qwen"));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_rekeys_from_fallback_secret() {
        let path = temp_path("rekey");
        EncryptedStore::open(&path, "api-key").set("persona:g", "2");
        let (store, rekeyed) = EncryptedStore::open_rekeying(&path, "state-key", "api-key");
        assert!(rekeyed);
        assert_eq!(store.get("persona:g"), Some("2"));
        assert_eq!(
            EncryptedStore::open(&path, "state-key").get("persona:g"),
            Some("2")
        );
        let (_, again) = EncryptedStore::open_rekeying(&path, "state-key", "api-key");
        assert!(!again);
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_sealed_file_roundtrip() {
        let path = PathBuf::from(temp_path("sealed"));
        write_sealed(&path, "k", b"\x89PNG bytes").unwrap();
        assert_eq!(read_sealed(&path, "k").unwrap(), b"\x89PNG bytes");
        assert!(read_sealed(&path, "other").is_err());
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_store_nonexistent_file_starts_empty() {
        let store = EncryptedStore::open("/tmp/signal-bot-nonexistent-file", "secret");
        assert!(store.get("anything").is_none());
    }

    #[test]
    fn test_store_file_permissions() {
        let path = temp_path("perms");
        let mut store = EncryptedStore::open(&path, "secret");
        store.set("k", "v");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(&path).unwrap();
            let mode = metadata.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_file(&path).ok();
    }
}
