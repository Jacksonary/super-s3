//! Account credential storage.
//!
//! [`default_backend`] selects the platform storage:
//!
//! * **macOS** uses an AES-256-GCM encrypted file under the application config
//!   directory.  Builds are distributed unsigned, so macOS does not identify
//!   them as the same application across launches and updates; a Keychain item
//!   would re-prompt for the login password on every access.  The encrypted
//!   file avoids touching Keychain entirely.
//! * **Windows / Linux** use the OS credential store (Windows Credential
//!   Manager / Linux Secret Service).  When the OS credential store is
//!   unavailable, `s3client` keeps the existing plaintext YAML fallback.
//!
//! The macOS file layout is:
//!
//! ```text
//! <config dir>/super-s3/secrets/secrets.key   32 random bytes (0600 on unix)
//! <config dir>/super-s3/secrets/secrets.enc   magic || nonce(12) || AES-256-GCM ciphertext
//! ```
//!
//! The plaintext is a JSON object mapping account id -> `{ ak, sk }`.  Files
//! are written atomically (temporary file + rename) and never overwrite an
//! existing store that cannot be read or decrypted.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

/// Keyring service name used on Windows and Linux.
#[cfg(not(target_os = "macos"))]
const KEYRING_SERVICE: &str = "super-s3";

/// Platform credential backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// AES-256-GCM encrypted file under the application config directory.
    EncryptedFile,
    /// OS credential store (Windows Credential Manager / Linux Secret Service).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    OsKeyring,
}

/// Credentials for one account, keyed by the account UUID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCredentials {
    pub account_id: String,
    pub ak: String,
    pub sk: String,
}

/// Backend selected for this build.
pub fn default_backend() -> Backend {
    #[cfg(target_os = "macos")]
    {
        Backend::EncryptedFile
    }
    #[cfg(not(target_os = "macos"))]
    {
        Backend::OsKeyring
    }
}

/// Whether credentials are stored in the encrypted local file.
pub fn uses_file_backend() -> bool {
    default_backend() == Backend::EncryptedFile
}

/// Store credentials for one account.
pub fn store_credentials(account_id: &str, ak: &str, sk: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        default_file_store().set_credentials(account_id, ak, sk)
    }
    #[cfg(not(target_os = "macos"))]
    {
        keyring_entry(&format!("{account_id}:ak"))?
            .set_password(ak)
            .map_err(|e| format!("keyring store: {e}"))?;
        keyring_entry(&format!("{account_id}:sk"))?
            .set_password(sk)
            .map_err(|e| format!("keyring store: {e}"))?;
        Ok(())
    }
}

/// Load credentials for one account.
///
/// `Ok(None)` means no credentials are stored for the account.  On macOS a
/// corrupt key/data file is reported as an error rather than treated as a
/// missing entry.
pub fn load_credentials(account_id: &str) -> Result<Option<(String, String)>, String> {
    #[cfg(target_os = "macos")]
    {
        default_file_store().get_credentials(account_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let ak = keyring_entry(&format!("{account_id}:ak"))?
            .get_password()
            .map_err(|e| format!("keyring load: {e}"))?;
        let sk = keyring_entry(&format!("{account_id}:sk"))?
            .get_password()
            .map_err(|e| format!("keyring load: {e}"))?;
        Ok(Some((ak, sk)))
    }
}

/// Delete credentials for one account.  Missing entries are not an error.
///
/// Windows/Linux keep the historical best-effort behavior and always return
/// `Ok(())`; macOS reports file errors so a corrupt store is not hidden.
pub fn delete_credentials(account_id: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        default_file_store().delete_credentials(account_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(entry) = keyring_entry(&format!("{account_id}:ak")) {
            let _ = entry.delete_credential();
        }
        if let Ok(entry) = keyring_entry(&format!("{account_id}:sk")) {
            let _ = entry.delete_credential();
        }
        Ok(())
    }
}

/// Store credentials for several accounts without removing other entries.
///
/// macOS writes the encrypted file once atomically; Windows/Linux store each
/// entry in the OS credential store.
pub fn upsert_credentials(entries: &[AccountCredentials]) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        default_file_store().upsert_credentials(entries)
    }
    #[cfg(not(target_os = "macos"))]
    {
        for entry in entries {
            store_credentials(&entry.account_id, &entry.ak, &entry.sk)?;
        }
        Ok(())
    }
}

/// Persist credentials for the complete account list.
///
/// Returns one flag per account: `true` means the credentials are stored
/// outside YAML and must be stripped from `config.yaml`, `false` means they
/// remain in YAML as the Windows/Linux fallback when the OS credential store
/// is unavailable.
///
/// On macOS the encrypted file is reconciled atomically (removed accounts are
/// pruned) and any failure is returned instead of falling back to plaintext.
pub fn save_credentials(accounts: &[AccountCredentials]) -> Result<Vec<bool>, String> {
    #[cfg(target_os = "macos")]
    {
        default_file_store().sync_credentials(accounts)?;
        Ok(vec![true; accounts.len()])
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut stored = vec![false; accounts.len()];
        for (i, account) in accounts.iter().enumerate() {
            if !account.ak.is_empty() && !account.sk.is_empty() {
                stored[i] =
                    store_credentials(&account.account_id, &account.ak, &account.sk).is_ok();
            }
        }
        Ok(stored)
    }
}

#[cfg(not(target_os = "macos"))]
fn keyring_entry(key: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, key).map_err(|e| format!("keyring: {e}"))
}

// ─── Encrypted file backend (macOS default, used by tests everywhere) ────────

const MAGIC: &[u8] = b"SUPER-S3-SECRETS-1\n";
const KEY_FILE: &str = "secrets.key";
const DATA_FILE: &str = "secrets.enc";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCredential {
    ak: String,
    sk: String,
}

type CredentialMap = BTreeMap<String, StoredCredential>;

static FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn file_lock() -> &'static Mutex<()> {
    FILE_LOCK.get_or_init(|| Mutex::new(()))
}

fn lock_files() -> std::sync::MutexGuard<'static, ()> {
    file_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(target_os = "macos")]
fn default_file_store() -> FileSecretStore {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    FileSecretStore::new(base.join("super-s3").join("secrets"))
}

/// AES-256-GCM encrypted credential file store.
///
/// All operations are serialized by a process-wide mutex so concurrent
/// `load_config` / `save_config` calls cannot interleave read-modify-write.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    dir: PathBuf,
}

impl FileSecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn key_path(&self) -> PathBuf {
        self.dir.join(KEY_FILE)
    }

    fn data_path(&self) -> PathBuf {
        self.dir.join(DATA_FILE)
    }

    /// Read the credentials for one account.  `Ok(None)` means the account has
    /// no stored credentials.
    pub fn get_credentials(&self, account_id: &str) -> Result<Option<(String, String)>, String> {
        let _guard = lock_files();
        let map = self.read_map()?;
        Ok(map
            .get(account_id)
            .map(|credential| (credential.ak.clone(), credential.sk.clone())))
    }

    /// Create or replace the credentials for one account.
    pub fn set_credentials(&self, account_id: &str, ak: &str, sk: &str) -> Result<(), String> {
        let _guard = lock_files();
        let mut map = self.read_map()?;
        map.insert(
            account_id.to_string(),
            StoredCredential {
                ak: ak.to_string(),
                sk: sk.to_string(),
            },
        );
        self.write_map(&map)
    }

    /// Delete the credentials for one account.  Missing entries are not an error.
    pub fn delete_credentials(&self, account_id: &str) -> Result<(), String> {
        let _guard = lock_files();
        let mut map = self.read_map()?;
        if map.remove(account_id).is_some() {
            self.write_map(&map)?;
        }
        Ok(())
    }

    /// Insert or replace the supplied accounts, preserving every other entry.
    pub fn upsert_credentials(&self, entries: &[AccountCredentials]) -> Result<(), String> {
        let _guard = lock_files();
        let mut map = self.read_map()?;
        for entry in entries {
            map.insert(
                entry.account_id.clone(),
                StoredCredential {
                    ak: entry.ak.clone(),
                    sk: entry.sk.clone(),
                },
            );
        }
        self.write_map(&map)
    }

    /// Reconcile the store with the complete account list.
    ///
    /// Accounts missing from `accounts` are removed.  Accounts with empty
    /// credentials keep their previously stored value, matching the OS keyring
    /// behavior where an empty form value does not overwrite an existing item.
    pub fn sync_credentials(&self, accounts: &[AccountCredentials]) -> Result<(), String> {
        let _guard = lock_files();
        let existing = self.read_map()?;
        let mut map = CredentialMap::new();
        for account in accounts {
            if !account.ak.is_empty() || !account.sk.is_empty() {
                map.insert(
                    account.account_id.clone(),
                    StoredCredential {
                        ak: account.ak.clone(),
                        sk: account.sk.clone(),
                    },
                );
            } else if let Some(credential) = existing.get(&account.account_id) {
                map.insert(account.account_id.clone(), credential.clone());
            }
        }

        // Avoid creating empty secret files on a fresh profile with no accounts.
        if map.is_empty() && !self.data_path().exists() {
            return Ok(());
        }
        self.write_map(&map)
    }

    fn read_map(&self) -> Result<CredentialMap, String> {
        let path = self.data_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CredentialMap::new());
            }
            Err(error) => {
                return Err(format!(
                    "Failed to read credentials file {}: {error}",
                    path.display()
                ));
            }
        };
        if bytes.is_empty() {
            return Ok(CredentialMap::new());
        }
        let plaintext = self.decrypt(&bytes)?;
        serde_json::from_slice(&plaintext).map_err(|error| {
            format!(
                "Credentials file {} is not valid JSON: {error}",
                path.display()
            )
        })
    }

    fn write_map(&self, map: &CredentialMap) -> Result<(), String> {
        ensure_dir(&self.dir)?;
        let plaintext = serde_json::to_vec(map)
            .map_err(|error| format!("Failed to serialize credentials: {error}"))?;
        let encrypted = self.encrypt(&plaintext)?;
        write_private(&self.data_path(), &encrypted)
    }

    fn load_or_create_key(&self) -> Result<[u8; 32], String> {
        let path = self.key_path();
        match fs::read(&path) {
            Ok(bytes) => parse_key(&path, &bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut key = [0u8; 32];
                OsRng.fill_bytes(&mut key);
                write_private(&path, &key)?;
                Ok(key)
            }
            Err(error) => Err(format!(
                "Failed to read credentials key file {}: {error}",
                path.display()
            )),
        }
    }

    fn load_existing_key(&self) -> Result<[u8; 32], String> {
        let path = self.key_path();
        match fs::read(&path) {
            Ok(bytes) => parse_key(&path, &bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(format!(
                "Credentials key file {} is missing; cannot decrypt {}",
                path.display(),
                self.data_path().display()
            )),
            Err(error) => Err(format!(
                "Failed to read credentials key file {}: {error}",
                path.display()
            )),
        }
    }

    fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let key = self.load_or_create_key()?;
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|error| format!("Invalid AES key: {error}"))?;
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
            .map_err(|_| "Failed to encrypt credentials".to_string())?;

        let mut out = Vec::with_capacity(MAGIC.len() + nonce_bytes.len() + ciphertext.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn decrypt(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let path = self.data_path();
        if !bytes.starts_with(MAGIC) {
            return Err(format!(
                "Credentials file {} has an unknown format (magic mismatch)",
                path.display()
            ));
        }
        let rest = &bytes[MAGIC.len()..];
        if rest.len() < 12 + 16 {
            return Err(format!("Credentials file {} is truncated", path.display()));
        }
        let (nonce_bytes, ciphertext) = rest.split_at(12);
        let key = self.load_existing_key()?;
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|error| format!("Invalid AES key: {error}"))?;
        cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
            .map_err(|_| {
                format!(
                    "Credentials file {} could not be decrypted (key file changed or file corrupted)",
                    path.display()
                )
            })
    }
}

fn parse_key(path: &Path, bytes: &[u8]) -> Result<[u8; 32], String> {
    if bytes.len() != 32 {
        return Err(format!(
            "Credentials key file {} is corrupt (expected 32 bytes, found {})",
            path.display(),
            bytes.len()
        ));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(bytes);
    Ok(key)
}

fn ensure_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir).map_err(|error| {
            format!(
                "Failed to create credentials dir {}: {error}",
                dir.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|error| {
            format!(
                "Failed to create credentials dir {}: {error}",
                dir.display()
            )
        })
    }
}

/// Write a file with owner-only permissions (0600 on unix) atomically.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }

    let tmp = temp_path(path);
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;

        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
    };
    #[cfg(not(unix))]
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp);

    let mut file = file.map_err(|error| {
        format!(
            "Failed to write credentials file {}: {error}",
            tmp.display()
        )
    })?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            let _ = fs::remove_file(&tmp);
            format!(
                "Failed to write credentials file {}: {error}",
                tmp.display()
            )
        })?;
    drop(file);
    fs::rename(&tmp, path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Failed to replace credentials file {}: {error}",
            path.display()
        )
    })
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "secrets.tmp".to_string());
    path.with_file_name(format!(".{name}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "super-s3-secrets-test-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store_at(dir: &TempDir) -> FileSecretStore {
        FileSecretStore::new(dir.path().join("secrets"))
    }

    fn entry(account_id: &str, ak: &str, sk: &str) -> AccountCredentials {
        AccountCredentials {
            account_id: account_id.to_string(),
            ak: ak.to_string(),
            sk: sk.to_string(),
        }
    }

    #[test]
    fn platform_default_backend() {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(default_backend(), Backend::EncryptedFile);
            assert!(uses_file_backend());
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(default_backend(), Backend::OsKeyring);
            assert!(!uses_file_backend());
        }
    }

    #[test]
    fn file_backend_round_trip() {
        let dir = TempDir::new("round-trip");
        let store = store_at(&dir);

        assert_eq!(store.get_credentials("account-a").expect("get"), None);

        store
            .set_credentials("account-a", "ak-one", "sk-one")
            .expect("set");
        assert_eq!(
            store.get_credentials("account-a").expect("get"),
            Some(("ak-one".to_string(), "sk-one".to_string()))
        );
        assert_eq!(
            fs::read(store.dir().join(KEY_FILE))
                .expect("read key file")
                .len(),
            32
        );

        // A fresh instance must see the persisted value.
        let reopened = store_at(&dir);
        assert_eq!(
            reopened.get_credentials("account-a").expect("get"),
            Some(("ak-one".to_string(), "sk-one".to_string()))
        );

        reopened
            .set_credentials("account-b", "ak-two", "sk-two")
            .expect("set");
        reopened.delete_credentials("account-a").expect("delete");
        assert_eq!(reopened.get_credentials("account-a").expect("get"), None);
        assert_eq!(
            reopened.get_credentials("account-b").expect("get"),
            Some(("ak-two".to_string(), "sk-two".to_string()))
        );
    }

    #[test]
    fn ciphertext_file_does_not_contain_plaintext() {
        let dir = TempDir::new("ciphertext");
        let store = store_at(&dir);
        store
            .set_credentials("account-a", "plain-access-key", "plain-secret-key")
            .expect("set");

        let raw = fs::read(store.dir().join(DATA_FILE)).expect("read data file");
        assert!(raw.starts_with(MAGIC));
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("plain-access-key"));
        assert!(!text.contains("plain-secret-key"));
        assert!(!text.contains("account-a"));
    }

    #[cfg(unix)]
    #[test]
    fn secret_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("permissions");
        let store = store_at(&dir);
        store.set_credentials("account-a", "ak", "sk").expect("set");

        for name in [KEY_FILE, DATA_FILE] {
            let mode = fs::metadata(store.dir().join(name))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name} must be 0600, was {mode:o}");
        }
        let dir_mode = fs::metadata(store.dir())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "secrets dir must be 0700, was {dir_mode:o}"
        );

        let mut names: Vec<String> = fs::read_dir(store.dir())
            .expect("read secrets dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, vec![DATA_FILE.to_string(), KEY_FILE.to_string()]);
    }

    #[test]
    fn upsert_preserves_other_accounts() {
        let dir = TempDir::new("upsert");
        let store = store_at(&dir);
        store
            .set_credentials("account-a", "ak-a", "sk-a")
            .expect("set");

        store
            .upsert_credentials(&[
                entry("account-a", "ak-a2", "sk-a2"),
                entry("account-b", "ak-b", "sk-b"),
            ])
            .expect("upsert");

        assert_eq!(
            store.get_credentials("account-a").expect("get"),
            Some(("ak-a2".to_string(), "sk-a2".to_string()))
        );
        assert_eq!(
            store.get_credentials("account-b").expect("get"),
            Some(("ak-b".to_string(), "sk-b".to_string()))
        );
    }

    #[test]
    fn sync_reconciles_accounts() {
        let dir = TempDir::new("sync");
        let store = store_at(&dir);

        store
            .sync_credentials(&[
                entry("account-a", "ak-a", "sk-a"),
                entry("account-b", "ak-b", "sk-b"),
            ])
            .expect("initial sync");

        // Remove account-b, update account-a, and add account-c without creds.
        store
            .sync_credentials(&[
                entry("account-a", "ak-a2", "sk-a2"),
                entry("account-c", "", ""),
            ])
            .expect("second sync");
        assert_eq!(
            store.get_credentials("account-a").expect("get"),
            Some(("ak-a2".to_string(), "sk-a2".to_string()))
        );
        assert_eq!(store.get_credentials("account-b").expect("get"), None);
        assert_eq!(store.get_credentials("account-c").expect("get"), None);

        // Empty credentials for an existing account keep the stored value.
        store
            .sync_credentials(&[entry("account-a", "", "")])
            .expect("third sync");
        assert_eq!(
            store.get_credentials("account-a").expect("get"),
            Some(("ak-a2".to_string(), "sk-a2".to_string()))
        );
    }

    #[test]
    fn corrupt_key_file_is_reported() {
        let dir = TempDir::new("corrupt-key");
        let store = store_at(&dir);
        store.set_credentials("account-a", "ak", "sk").expect("set");
        let before = fs::read(store.dir().join(DATA_FILE)).expect("read data");

        fs::write(store.dir().join(KEY_FILE), b"short").expect("corrupt key");

        let error = store
            .get_credentials("account-a")
            .expect_err("get must fail");
        assert!(error.contains("corrupt"), "unexpected error: {error}");
        let error = store
            .set_credentials("account-a", "new-ak", "new-sk")
            .expect_err("set must fail");
        assert!(error.contains("corrupt"), "unexpected error: {error}");
        assert_eq!(
            fs::read(store.dir().join(DATA_FILE)).expect("read data"),
            before,
            "a corrupt key must not overwrite the data file"
        );
    }

    #[test]
    fn missing_key_file_is_reported_without_overwriting_data() {
        let dir = TempDir::new("missing-key");
        let store = store_at(&dir);
        store.set_credentials("account-a", "ak", "sk").expect("set");
        let before = fs::read(store.dir().join(DATA_FILE)).expect("read data");

        fs::remove_file(store.dir().join(KEY_FILE)).expect("remove key");

        let error = store
            .get_credentials("account-a")
            .expect_err("get must fail");
        assert!(error.contains("missing"), "unexpected error: {error}");
        let error = store
            .set_credentials("account-a", "new-ak", "new-sk")
            .expect_err("set must fail");
        assert!(error.contains("missing"), "unexpected error: {error}");
        assert_eq!(
            fs::read(store.dir().join(DATA_FILE)).expect("read data"),
            before,
            "a missing key must not overwrite the data file"
        );
        assert!(
            !store.dir().join(KEY_FILE).exists(),
            "a new key must not be generated over existing data"
        );
    }

    #[test]
    fn corrupt_data_file_is_reported() {
        let dir = TempDir::new("corrupt-data");
        let store = store_at(&dir);
        store.set_credentials("account-a", "ak", "sk").expect("set");
        let mut raw = fs::read(store.dir().join(DATA_FILE)).expect("read data");
        *raw.last_mut().expect("ciphertext is non-empty") ^= 0xff;
        fs::write(store.dir().join(DATA_FILE), &raw).expect("corrupt data");

        let error = store
            .get_credentials("account-a")
            .expect_err("get must fail");
        assert!(error.contains("decrypt"), "unexpected error: {error}");
        let error = store
            .delete_credentials("account-a")
            .expect_err("delete must fail");
        assert!(error.contains("decrypt"), "unexpected error: {error}");
        assert_eq!(
            fs::read(store.dir().join(DATA_FILE)).expect("read data"),
            raw,
            "a corrupt data file must not be overwritten"
        );
    }
}
