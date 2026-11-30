//! Passwords and OAuth tokens live in mMail's own encrypted credential file (`FileSecrets`), never in the mail database,
//! never in an env file. The macOS Keychain (`Keychain`) is kept only to migrate old items and for tests of that path.
//! In memory a password is a `Secret`: it never prints and is wiped when dropped.
use std::{collections::HashMap, sync::{Arc, Mutex}};
use zeroize::Zeroizing;

/// A password. `Debug` is redacted so it cannot leak through logs or panics.
#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self { Secret(Zeroizing::new(s.into())) }
    pub fn expose(&self) -> &str { &self.0 }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Secret(<redacted>)") }
}

#[derive(Debug)]
pub enum SecretError {
    /// Keychain locked, access denied by the user, or similar. Carries the OS status code.
    Keychain(i32, String),
    NotUtf8,
    /// The credential file or its key: unreadable, damaged, wrong permissions, or the key does not match.
    File(String),
}
impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretError::Keychain(c, m) => write!(f, "Keychain error {c}: {m}"),
            SecretError::NotUtf8 => write!(f, "stored secret is not valid UTF-8"),
            SecretError::File(m) => write!(f, "credential store: {m}"),
        }
    }
}
impl std::error::Error for SecretError {}

/// Saves a secret from any thread (the OAuth token source writes a rotated refresh token while a sync is running).
/// A failed save is not silent for the user: the next sign-in will ask again.
pub type Persist = Arc<dyn Fn(&str, &Secret) + Send + Sync>;

/// Keychain key of an account's OAuth refresh token (the password slot of an OAuth account stays empty).
pub fn oauth_key(account: &str) -> String { format!("oauth:{account}") }
/// Keychain key of an OAuth client secret (Google's installed-app flow has one; Microsoft public clients do not).
pub fn oauth_client_secret_key(account: &str) -> String { format!("oauth-client-secret:{account}") }

pub trait SecretStore {
    /// A closure that writes to this same store from another thread.
    fn persister(&self) -> Persist;
    fn get(&self, account: &str) -> Result<Option<Secret>, SecretError>;
    fn set(&self, account: &str, secret: &Secret) -> Result<(), SecretError>;
    /// Deleting something that is not there is not an error.
    fn delete(&self, account: &str) -> Result<(), SecretError>;
}

/// errSecItemNotFound
const NOT_FOUND: i32 = -25300;

pub struct Keychain {
    service: String,
}

impl Keychain {
    pub const DEFAULT_SERVICE: &'static str = "mMail";
    pub fn new() -> Self { Self { service: Self::DEFAULT_SERVICE.into() } }
    pub fn with_service(service: impl Into<String>) -> Self { Self { service: service.into() } }
}
impl Default for Keychain { fn default() -> Self { Self::new() } }

fn err(e: security_framework::base::Error) -> SecretError {
    SecretError::Keychain(e.code(), e.message().unwrap_or_default())
}

impl SecretStore for Keychain {
    fn persister(&self) -> Persist {
        let service = self.service.clone();
        Arc::new(move |k, s| { let _ = Keychain::with_service(service.clone()).set(k, s); })
    }
    fn get(&self, account: &str) -> Result<Option<Secret>, SecretError> {
        use security_framework::passwords::get_generic_password;
        match get_generic_password(&self.service, account) {
            Ok(v) => Ok(Some(Secret::new(String::from_utf8(v).map_err(|_| SecretError::NotUtf8)?))),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(err(e)),
        }
    }
    fn set(&self, account: &str, secret: &Secret) -> Result<(), SecretError> {
        security_framework::passwords::set_generic_password(&self.service, account, secret.expose().as_bytes()).map_err(err)
    }
    fn delete(&self, account: &str) -> Result<(), SecretError> {
        match security_framework::passwords::delete_generic_password(&self.service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == NOT_FOUND => Ok(()),
            Err(e) => Err(err(e)),
        }
    }
}

/// mMail's own credential store: ONE file, encrypted with ChaCha20-Poly1305 (AEAD: tampering is detected), plus a random 256-bit key file.
/// Both are mode 600 in a mode 700 folder OUTSIDE the mail store (`~/Library/Application Support/mMail Credentials`), so a copy or backup
/// of the mail store never carries passwords. A fresh random nonce is used for every write, and writes are atomic (temp file + rename).
/// All changes hold an exclusive lock, so the app (rotating an OAuth token) and a command-line tool cannot lose each other's writes.
///
/// What this protects against, and what not: the file is useless without the key and the key is useless without the file, but both sit
/// on the same disk, readable by any program running as you. It is the same level as a mode-600 file in your home folder: disk encryption
/// (FileVault) is what protects it if the Mac is lost. The Keychain was stronger against other programs; this is the price of no prompts
/// and of surviving every rebuild.
pub struct FileSecrets {
    dir: std::path::PathBuf,
}

const MAGIC: &[u8] = b"MMCS1";
const NONCE: usize = 12;
const TAG: usize = 16;

impl FileSecrets {
    pub fn open(dir: impl Into<std::path::PathBuf>) -> Self { Self { dir: dir.into() } }

    /// `$MMAIL_CREDENTIALS_DIR` if set (tests, scratch runs), else `~/Library/Application Support/mMail Credentials`.
    pub fn standard() -> Self {
        if let Some(d) = std::env::var_os("MMAIL_CREDENTIALS_DIR") { return Self::open(d); }
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
        Self::open(home.join("Library/Application Support/mMail Credentials"))
    }

    pub fn dir(&self) -> &std::path::Path { &self.dir }
    fn key_path(&self) -> std::path::PathBuf { self.dir.join("key") }
    fn data_path(&self) -> std::path::PathBuf { self.dir.join("secrets.enc") }
    fn io(what: &str, e: std::io::Error) -> SecretError { SecretError::File(format!("{what}: {e}")) }

    fn ensure_dir(&self) -> Result<(), SecretError> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&self.dir).map_err(|e| Self::io("cannot create the folder", e))?;
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| Self::io("cannot protect the folder", e))
    }

    /// Refuse a file that other users could read: someone loosened it, and we do not silently keep using it.
    fn check_private(path: &std::path::Path) -> Result<(), SecretError> {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).map_err(|e| Self::io("cannot stat", e))?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(SecretError::File(format!("{} is readable by other users (mode {:o}); run: chmod 600 \"{}\"", path.display(), mode & 0o777, path.display())));
        }
        Ok(())
    }

    /// The key. With `create`, a missing key is generated, but only if there is no data file it would orphan.
    fn key(&self, create: bool) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, SecretError> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let path = self.key_path();
        if path.exists() {
            Self::check_private(&path)?;
            let k = zeroize::Zeroizing::new(std::fs::read(&path).map_err(|e| Self::io("cannot read the key", e))?);
            if k.len() != 32 { return Err(SecretError::File("the key file is not 32 bytes".into())); }
            return Ok(Some(k));
        }
        if self.data_path().exists() {
            return Err(SecretError::File(format!("{} exists but its key is missing: the passwords cannot be read. Restore the key file or delete secrets.enc and add the passwords again", self.data_path().display())));
        }
        if !create { return Ok(None); }
        let mut k = zeroize::Zeroizing::new(vec![0u8; 32]);
        openssl::rand::rand_bytes(&mut k).map_err(|e| SecretError::File(e.to_string()))?;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(|e| Self::io("cannot create the key", e))?;
        f.write_all(&k).and_then(|_| f.sync_all()).map_err(|e| Self::io("cannot write the key", e))?;
        Ok(Some(k))
    }

    fn read_map(&self, key: &[u8]) -> Result<std::collections::BTreeMap<String, String>, SecretError> {
        let path = self.data_path();
        if !path.exists() { return Ok(Default::default()); }
        Self::check_private(&path)?;
        let raw = std::fs::read(&path).map_err(|e| Self::io("cannot read", e))?;
        let bad = || SecretError::File("the credential file is damaged, or it does not belong to this key".into());
        if raw.len() < MAGIC.len() + NONCE + TAG || &raw[..MAGIC.len()] != MAGIC { return Err(bad()); }
        let (nonce, rest) = raw[MAGIC.len()..].split_at(NONCE);
        let (ct, tag) = rest.split_at(rest.len() - TAG);
        let plain = zeroize::Zeroizing::new(openssl::symm::decrypt_aead(openssl::symm::Cipher::chacha20_poly1305(), key, Some(nonce), MAGIC, ct, tag).map_err(|_| bad())?);
        serde_json::from_slice(&plain).map_err(|_| bad())
    }

    fn write_map(&self, key: &[u8], map: &std::collections::BTreeMap<String, String>) -> Result<(), SecretError> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let plain = zeroize::Zeroizing::new(serde_json::to_vec(map).map_err(|e| SecretError::File(e.to_string()))?);
        let mut nonce = [0u8; NONCE];
        openssl::rand::rand_bytes(&mut nonce).map_err(|e| SecretError::File(e.to_string()))?;
        let mut tag = [0u8; TAG];
        let ct = openssl::symm::encrypt_aead(openssl::symm::Cipher::chacha20_poly1305(), key, Some(&nonce), MAGIC, &plain, &mut tag).map_err(|e| SecretError::File(e.to_string()))?;
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE + ct.len() + TAG);
        out.extend_from_slice(MAGIC); out.extend_from_slice(&nonce); out.extend_from_slice(&ct); out.extend_from_slice(&tag);
        let tmp = self.dir.join("secrets.enc.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| Self::io("cannot write", e))?;
        f.write_all(&out).and_then(|_| f.sync_all()).map_err(|e| Self::io("cannot write", e))?;
        std::fs::rename(&tmp, self.data_path()).map_err(|e| Self::io("cannot replace the credential file", e))
    }

    /// Read-modify-write under an exclusive lock.
    fn change<T>(&self, f: impl FnOnce(&mut std::collections::BTreeMap<String, String>) -> T) -> Result<T, SecretError> {
        use std::os::unix::fs::OpenOptionsExt;
        self.ensure_dir()?;
        let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(self.dir.join("lock")).map_err(|e| Self::io("cannot open the lock", e))?;
        lock.lock().map_err(|e| Self::io("cannot lock", e))?;
        let key = self.key(true)?.expect("created");
        let mut map = self.read_map(&key)?;
        let r = f(&mut map);
        self.write_map(&key, &map)?;
        Ok(r) // the lock is released when `lock` is dropped
    }
}

impl SecretStore for FileSecrets {
    fn persister(&self) -> Persist {
        let dir = self.dir.clone();
        Arc::new(move |k, s| { let _ = FileSecrets::open(dir.clone()).set(k, s); })
    }
    fn get(&self, account: &str) -> Result<Option<Secret>, SecretError> {
        let Some(key) = self.key(false)? else { return Ok(None) };
        Ok(self.read_map(&key)?.get(account).map(|v| Secret::new(v.clone())))
    }
    fn set(&self, account: &str, secret: &Secret) -> Result<(), SecretError> {
        self.change(|m| { m.insert(account.to_string(), secret.expose().to_string()); })
    }
    fn delete(&self, account: &str) -> Result<(), SecretError> {
        if !self.data_path().exists() { return Ok(()); }
        self.change(|m| { m.remove(account); })
    }
}

/// For tests and for running without a Keychain.
#[derive(Default)]
pub struct MemorySecrets(Arc<Mutex<HashMap<String, Secret>>>);

impl SecretStore for MemorySecrets {
    fn persister(&self) -> Persist {
        let m = self.0.clone();
        Arc::new(move |k, s| { m.lock().unwrap().insert(k.into(), s.clone()); })
    }
    fn get(&self, account: &str) -> Result<Option<Secret>, SecretError> { Ok(self.0.lock().unwrap().get(account).cloned()) }
    fn set(&self, account: &str, secret: &Secret) -> Result<(), SecretError> { self.0.lock().unwrap().insert(account.into(), secret.clone()); Ok(()) }
    fn delete(&self, account: &str) -> Result<(), SecretError> { self.0.lock().unwrap().remove(account); Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_prints() {
        let s = Secret::new("hunter2-very-secret");
        assert!(!format!("{s:?}").contains("hunter2"));
        assert!(!format!("{:#?}", Some(&s)).contains("hunter2"));
        assert_eq!(s.expose(), "hunter2-very-secret");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("mmail-cred-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn file_store_roundtrips_unicode_and_never_writes_plaintext() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("rt");
        let fs = FileSecrets::open(&dir);
        assert!(fs.get("a").unwrap().is_none(), "nothing yet, and reading creates nothing");
        assert!(!dir.exists());
        let pw = "p@ss wörd/สวัสดี🎉:=\"'\\";
        fs.set("me@x.example", &Secret::new(pw)).unwrap();
        fs.set("oauth:me@x.example", &Secret::new("refresh-token-123")).unwrap();
        assert_eq!(fs.get("me@x.example").unwrap().unwrap().expose(), pw);
        fs.set("me@x.example", &Secret::new("changed")).unwrap();
        assert_eq!(FileSecrets::open(&dir).get("me@x.example").unwrap().unwrap().expose(), "changed", "a new handle (a new process) sees it");
        assert_eq!(fs.get("oauth:me@x.example").unwrap().unwrap().expose(), "refresh-token-123");
        let raw = std::fs::read(dir.join("secrets.enc")).unwrap();
        let has = |needle: &str| raw.windows(needle.len()).any(|w| w == needle.as_bytes());
        assert!(!has("changed") && !has("refresh-token-123") && !has("me@x.example") && !has("oauth:"), "nothing readable in the file, not even account names");
        let mode = |p: &str| std::fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("secrets.enc"), mode("key")), (0o600, 0o600));
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        fs.delete("me@x.example").unwrap();
        fs.delete("me@x.example").unwrap();
        assert!(fs.get("me@x.example").unwrap().is_none() && fs.get("oauth:me@x.example").unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_store_detects_tampering_a_wrong_key_a_lost_key_and_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("bad");
        let fs = FileSecrets::open(&dir);
        fs.set("a", &Secret::new("one")).unwrap();
        let data = dir.join("secrets.enc");
        let good = std::fs::read(&data).unwrap();

        let mut t = good.clone(); let n = t.len() / 2; t[n] ^= 1;
        std::fs::write(&data, &t).unwrap();
        assert!(fs.get("a").unwrap_err().to_string().contains("damaged"), "a flipped bit must be an error, never wrong data");
        std::fs::write(&data, &good).unwrap();
        assert_eq!(fs.get("a").unwrap().unwrap().expose(), "one");

        let key = std::fs::read(dir.join("key")).unwrap();
        std::fs::write(dir.join("key"), vec![7u8; 32]).unwrap();
        assert!(fs.get("a").is_err(), "another key must not decrypt");
        assert!(fs.set("b", &Secret::new("x")).is_err(), "and must not overwrite the file");
        std::fs::remove_file(dir.join("key")).unwrap();
        assert!(fs.get("a").unwrap_err().to_string().contains("key is missing"));
        assert!(fs.set("b", &Secret::new("x")).is_err(), "a lost key never makes a new key that orphans the data");
        std::fs::write(dir.join("key"), &key).unwrap();
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();

        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(fs.get("a").unwrap_err().to_string().contains("readable by other users"));
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(fs.get("a").unwrap_err().to_string().contains("readable by other users"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_writers_do_not_lose_each_other() {
        let dir = scratch("race");
        let hs: Vec<_> = (0..8).map(|t| { let d = dir.clone(); std::thread::spawn(move || {
            let fs = FileSecrets::open(&d); // each thread is like its own process
            for i in 0..10 { fs.set(&format!("k{t}-{i}"), &Secret::new(format!("v{t}-{i}"))).unwrap(); }
        }) }).collect();
        for h in hs { h.join().unwrap(); }
        let fs = FileSecrets::open(&dir);
        for t in 0..8 { for i in 0..10 { assert_eq!(fs.get(&format!("k{t}-{i}")).unwrap().unwrap().expose(), format!("v{t}-{i}")); } }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memory_store_roundtrip() {
        let m = MemorySecrets::default();
        assert!(m.get("a").unwrap().is_none());
        m.set("a", &Secret::new("p1")).unwrap();
        m.set("a", &Secret::new("p2")).unwrap(); // overwrite
        assert_eq!(m.get("a").unwrap().unwrap().expose(), "p2");
        m.delete("a").unwrap();
        m.delete("a").unwrap(); // deleting twice is fine
        assert!(m.get("a").unwrap().is_none());
    }

    /// Talks to the real login Keychain. Run explicitly: `cargo test -p mail-sync keychain -- --ignored`.
    /// Uses a throwaway service name and removes everything it creates.
    #[test]
    #[ignore]
    fn keychain_roundtrip_with_unicode_and_cleanup() {
        let k = Keychain::with_service(format!("mMail-test-{}", std::process::id()));
        let acct = "tester@example.invalid";
        k.delete(acct).unwrap();
        assert!(k.get(acct).unwrap().is_none());
        let pw = "p@ss wörd/สวัสดี🎉:=\"'\\";
        k.set(acct, &Secret::new(pw)).unwrap();
        assert_eq!(k.get(acct).unwrap().unwrap().expose(), pw);
        k.set(acct, &Secret::new("changed")).unwrap(); // update in place
        assert_eq!(k.get(acct).unwrap().unwrap().expose(), "changed");
        k.delete(acct).unwrap();
        assert!(k.get(acct).unwrap().is_none());
    }
}
