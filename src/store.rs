//! Encrypted server store + login lockout state.
//!
//! Servers are serialized to JSON and encrypted with `age` (scrypt passphrase).
//! The master password is never stored; we only keep it in memory after unlock.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;

use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Server {
    pub name: String,
    pub host: String,
    pub user: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub password: String,
    /// Path to a private key file for `ssh -i`. Empty = no key file.
    #[serde(default)]
    pub keyfile: String,
    /// SSH port. 0 = default (22).
    #[serde(default)]
    pub port: u16,
    /// Color tag for this server; empty = use its group's color.
    #[serde(default)]
    pub color: String,
}

/// Per-group settings, keyed by normalized group path ("a/b").
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct GroupMeta {
    /// Color tag name (see `COLORS` in main.rs). Empty = none.
    #[serde(default)]
    pub color: String,
    /// Position among sibling groups (lower = higher up). Ties sort by name.
    #[serde(default)]
    pub order: i64,
}

pub type Groups = BTreeMap<String, GroupMeta>;

/// Everything stored in the encrypted file.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Data {
    pub servers: Vec<Server>,
    #[serde(default)]
    pub groups: Groups,
}

#[derive(Serialize)]
struct DataRef<'a> {
    servers: &'a [Server],
    groups: &'a Groups,
}

/// Parse the decrypted JSON. Older stores were a bare server array.
fn parse_data(json: &[u8]) -> Result<Data, serde_json::Error> {
    serde_json::from_slice::<Data>(json).or_else(|_| {
        serde_json::from_slice::<Vec<Server>>(json).map(|servers| Data { servers, ..Default::default() })
    })
}

fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ssh-manager")
}

pub fn store_path() -> PathBuf {
    config_dir().join("servers.age")
}

fn lockout_path() -> PathBuf {
    config_dir().join("lockout.json")
}

pub fn store_exists() -> bool {
    store_path().exists()
}

/// Encrypt `servers` + `groups` to disk under `password` (blocking).
pub fn save(servers: &[Server], groups: &Groups, password: &SecretString) -> std::io::Result<()> {
    let json = serde_json::to_vec(&DataRef { servers, groups })?;
    write_encrypted(&json, password)
}

/// Encrypt + write atomically (temp file, then rename) so a crash or quit
/// mid-write never leaves a truncated store.
fn write_encrypted(json: &[u8], password: &SecretString) -> std::io::Result<()> {
    let enc = encrypt(json, password)?;
    let path = store_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("age.tmp");
    std::fs::write(&tmp, enc)?;
    std::fs::rename(tmp, path)
}

// ---- Background saving. age's scrypt is deliberately slow (~1s), so saving
// on the GTK thread freezes the UI. Saves go to one worker thread; queued
// saves are coalesced (only the newest matters). `flush_saves` blocks until
// everything is written — call it before the process exits. ----

struct SaveJob {
    json: Vec<u8>,
    password: SecretString,
}

struct Saver {
    tx: std::sync::mpsc::Sender<SaveJob>,
    pending: std::sync::Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
}

static SAVER: std::sync::OnceLock<Saver> = std::sync::OnceLock::new();

fn saver() -> &'static Saver {
    SAVER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SaveJob>();
        let pending = std::sync::Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
        let p = pending.clone();
        std::thread::spawn(move || {
            while let Ok(mut job) = rx.recv() {
                let mut done = 1;
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                    done += 1;
                }
                if let Err(e) = write_encrypted(&job.json, &job.password) {
                    eprintln!("save failed: {e}");
                }
                let (lock, cv) = &*p;
                *lock.lock().unwrap() -= done;
                cv.notify_all();
            }
        });
        Saver { tx, pending }
    })
}

/// Queue an encrypted save on the background thread; returns immediately.
pub fn save_async(servers: &[Server], groups: &Groups, password: &SecretString) {
    let json = match serde_json::to_vec(&DataRef { servers, groups }) {
        Ok(j) => j,
        Err(e) => return eprintln!("save failed: {e}"),
    };
    let s = saver();
    *s.pending.0.lock().unwrap() += 1;
    if s.tx.send(SaveJob { json, password: password.clone() }).is_err() {
        *s.pending.0.lock().unwrap() -= 1;
    }
}

/// Block until every queued save has been written.
pub fn flush_saves() {
    if let Some(s) = SAVER.get() {
        let (lock, cv) = &*s.pending;
        let mut n = lock.lock().unwrap();
        while *n > 0 {
            n = cv.wait(n).unwrap();
        }
    }
}

/// Decrypt and load servers. Returns the typed decrypt error so callers can
/// distinguish "wrong password" from "file missing".
pub fn load(password: &SecretString) -> Result<Data, LoadError> {
    let path = store_path();
    if !path.exists() {
        return Ok(Data::default());
    }
    let enc = std::fs::read(path).map_err(LoadError::Io)?;
    let json = decrypt(&enc, password).map_err(|_| LoadError::WrongPassword)?;
    parse_data(&json).map_err(|_| LoadError::Corrupt)
}

/// Write an encrypted backup of `servers` + `groups` to `path` (blocking).
pub fn export_backup(
    path: &std::path::Path,
    servers: &[Server],
    groups: &Groups,
    password: &SecretString,
) -> std::io::Result<()> {
    let json = serde_json::to_vec(&DataRef { servers, groups })?;
    std::fs::write(path, encrypt(&json, password)?)
}

/// Decrypt a backup file (or a copied `servers.age`) with its password.
pub fn read_backup(path: &std::path::Path, password: &SecretString) -> Result<Data, LoadError> {
    let enc = std::fs::read(path).map_err(LoadError::Io)?;
    let json = decrypt(&enc, password).map_err(|_| LoadError::WrongPassword)?;
    parse_data(&json).map_err(|_| LoadError::Corrupt)
}

/// Same connection = same name, host, user and port.
pub fn same_server(a: &Server, b: &Server) -> bool {
    a.name == b.name && a.host == b.host && a.user == b.user && a.port == b.port
}

/// Add `incoming` servers that aren't already present; keep existing group
/// settings and only adopt incoming ones for new groups. Returns (added, dupes).
pub fn merge(servers: &mut Vec<Server>, groups: &mut Groups, incoming: Data) -> (usize, usize) {
    let (mut added, mut dupes) = (0, 0);
    for s in incoming.servers {
        if servers.iter().any(|o| same_server(o, &s)) {
            dupes += 1;
        } else {
            servers.push(s);
            added += 1;
        }
    }
    for (k, v) in incoming.groups {
        groups.entry(k).or_insert(v);
    }
    (added, dupes)
}

#[derive(Debug)]
pub enum LoadError {
    Io(std::io::Error),
    WrongPassword,
    Corrupt,
}

fn encrypt(plaintext: &[u8], password: &SecretString) -> std::io::Result<Vec<u8>> {
    let encryptor = age::Encryptor::with_user_passphrase(password.clone());
    let mut out = Vec::new();
    let mut writer = encryptor
        .wrap_output(&mut out)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    writer.write_all(plaintext)?;
    writer.finish()?;
    Ok(out)
}

fn decrypt(ciphertext: &[u8], password: &SecretString) -> std::io::Result<Vec<u8>> {
    let decryptor = age::Decryptor::new(ciphertext)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    let identity = age::scrypt::Identity::new(password.clone());
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok(out)
}

// ---- Lockout: 3 tries, then lock 1m, 2m, 4m, ... (doubling). Persisted so a
// relaunch can't reset the counter. ----

#[derive(Serialize, Deserialize, Default)]
struct Lockout {
    fails: u32,
    /// Unix seconds when the current lock ends. 0 = not locked.
    locked_until: u64,
    /// How many full lockout cycles have elapsed (drives the doubling).
    cycle: u32,
}

const TRIES_PER_CYCLE: u32 = 3;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_lockout() -> Lockout {
    std::fs::read(lockout_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_lockout(l: &Lockout) {
    if let Ok(b) = serde_json::to_vec(l) {
        if let Some(parent) = lockout_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(lockout_path(), b);
    }
}

/// Seconds remaining on an active lock, or 0 if entry is allowed.
pub fn lock_remaining() -> u64 {
    let l = read_lockout();
    l.locked_until.saturating_sub(now_secs())
}

/// Record one wrong-password attempt; engages a lock after TRIES_PER_CYCLE fails.
/// Returns seconds locked (0 if not yet locked).
pub fn record_failure() -> u64 {
    let mut l = read_lockout();
    l.fails += 1;
    if l.fails >= TRIES_PER_CYCLE {
        // 1m << cycle: 60, 120, 240, ...
        let mins = 1u64 << l.cycle;
        l.locked_until = now_secs() + mins * 60;
        l.fails = 0;
        l.cycle += 1;
        write_lockout(&l);
        return mins * 60;
    }
    write_lockout(&l);
    0
}

/// Clear lockout state after a successful unlock.
pub fn record_success() {
    write_lockout(&Lockout::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encrypt_decrypt() {
        let pw = SecretString::from("hunter2".to_string());
        let servers = vec![Server {
            name: "box".into(),
            host: "1.2.3.4".into(),
            user: "root".into(),
            group: "prod".into(),
            password: "secret".into(),
            keyfile: "/home/me/.ssh/id_ed25519".into(),
            port: 2222,
            color: "red".into(),
        }];
        let enc = encrypt(&serde_json::to_vec(&servers).unwrap(), &pw).unwrap();
        let dec: Vec<Server> = serde_json::from_slice(&decrypt(&enc, &pw).unwrap()).unwrap();
        assert_eq!(servers, dec);
    }

    #[test]
    fn loads_legacy_array_and_new_format() {
        let legacy = br#"[{"name":"a","host":"h","user":"u"}]"#;
        let d = parse_data(legacy).unwrap();
        assert_eq!(d.servers.len(), 1);
        assert!(d.groups.is_empty());

        let mut groups = Groups::new();
        groups.insert("prod".into(), GroupMeta { color: "red".into(), order: 2 });
        let json = serde_json::to_vec(&DataRef { servers: &d.servers, groups: &groups }).unwrap();
        let d2 = parse_data(&json).unwrap();
        assert_eq!(d2.groups, groups);
        assert_eq!(d2.servers, d.servers);
    }

    #[test]
    fn merge_skips_duplicates_keeps_existing_group_settings() {
        let a = Server { name: "a".into(), host: "h".into(), ..Default::default() };
        let b = Server { name: "b".into(), host: "h".into(), ..Default::default() };
        let mut servers = vec![a.clone()];
        let mut groups = Groups::new();
        groups.insert("g".into(), GroupMeta { color: "red".into(), order: 0 });
        let mut inc_groups = Groups::new();
        inc_groups.insert("g".into(), GroupMeta { color: "blue".into(), order: 0 });
        inc_groups.insert("n".into(), GroupMeta { color: "green".into(), order: 0 });
        let (added, dupes) = merge(&mut servers, &mut groups, Data { servers: vec![a, b], groups: inc_groups, ..Default::default() });
        assert_eq!((added, dupes), (1, 1));
        assert_eq!(groups["g"].color, "red");
        assert_eq!(groups["n"].color, "green");
    }

    #[test]
    fn backup_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ssm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b.age");
        let pw = SecretString::from("pw".to_string());
        let servers = vec![Server { name: "x".into(), host: "h".into(), ..Default::default() }];
        export_backup(&path, &servers, &Groups::new(), &pw).unwrap();
        assert_eq!(read_backup(&path, &pw).unwrap().servers, servers);
        assert!(matches!(read_backup(&path, &SecretString::from("no".to_string())), Err(LoadError::WrongPassword)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_password_fails() {
        let pw = SecretString::from("right".to_string());
        let enc = encrypt(b"[]", &pw).unwrap();
        assert!(decrypt(&enc, &SecretString::from("wrong".to_string())).is_err());
    }

    #[test]
    fn lockout_doubles() {
        // pure arithmetic check of the doubling schedule
        for cycle in 0..5u32 {
            let mins = 1u64 << cycle;
            assert_eq!(mins, [1, 2, 4, 8, 16][cycle as usize]);
        }
    }
}
