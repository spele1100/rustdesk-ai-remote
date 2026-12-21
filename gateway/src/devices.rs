//! Device store: remote devices by name, their passwords encrypted at rest.
//!
//! One SQLite file (`devices.db`) and one master key file (`devices.key`, 32 random bytes, mode
//! 0600). Each password is sealed with XChaCha20-Poly1305 under a fresh nonce; the device name is
//! the associated data, so a ciphertext cannot be moved to another row. Nothing here prints,
//! logs or returns a password in an error.
//!
//! The store is opened only when a request names a device (and read-only by `--doctor`); a
//! gateway that never uses devices never creates the files.

use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::{RngCore, rngs::OsRng};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::config::{normalize_server, validate_server, validate_target_id};
use crate::timeutil;

/// Length of the master key and of the XChaCha20 nonce.
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS devices (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    target_id TEXT NOT NULL,
    server TEXT NOT NULL,
    key TEXT NOT NULL,
    password_enc BLOB NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
)";

/// What an error says. Never contains a password, a key or ciphertext.
#[derive(Debug)]
pub enum DeviceError {
    /// No device of that name.
    NotFound,
    /// The store cannot be used (missing or wrong master key, unreadable or corrupt file, ...).
    Store(String),
    /// A value given for a device is not acceptable.
    Invalid(String),
}

impl DeviceError {
    pub fn message(&self) -> &str {
        match self {
            DeviceError::NotFound => "no such device",
            DeviceError::Store(m) | DeviceError::Invalid(m) => m,
        }
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// One device, as shown by the API. No password here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Device {
    pub name: String,
    pub target_id: String,
    /// `host:port`, or empty: the client then uses RustDesk's public server.
    pub server: String,
    /// The rendezvous server key. Empty = none. A device-level setting, not a secret.
    pub key: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A device as given to [`Store::insert`] / [`Store::update`].
#[derive(Clone, Debug, Default)]
pub struct DeviceInput {
    pub target_id: String,
    /// The rendezvous server: `host` (stored as `host:21116`), `host:port`, or empty.
    pub server: String,
    pub key: String,
}

impl DeviceInput {
    fn validate(&self) -> Result<(), DeviceError> {
        validate_target_id(&self.target_id).map_err(|e| DeviceError::Invalid(format!("target_id: {e}")))?;
        self.server_value()?;
        if self.key.contains('\0') {
            return Err(DeviceError::Invalid("key contains a NUL byte".into()));
        }
        Ok(())
    }

    /// The server as it is stored: empty means the client is started without a server argument
    /// and uses RustDesk's public server; `host` becomes `host:21116`; `host:port` as given.
    pub fn server_value(&self) -> Result<String, DeviceError> {
        if self.server.is_empty() {
            return Ok(String::new());
        }
        let server = normalize_server(&self.server);
        validate_server(&server).map_err(|e| DeviceError::Invalid(format!("server: {e}")))?;
        Ok(server)
    }
}

/// A decrypted password. Zeroed when dropped; no `Debug`, so it cannot be printed by accident.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validate a password before it is stored (the same limits `POST /sessions` applies).
fn validate_password(password: &str) -> Result<(), DeviceError> {
    if password.contains('\0') {
        return Err(DeviceError::Invalid("password contains a NUL byte".into()));
    }
    Ok(())
}

/// The opened store.
pub struct Store {
    conn: Connection,
    /// Holds the master key (the `aead` types zeroize their key material on drop).
    cipher: XChaCha20Poly1305,
    db_path: PathBuf,
}

impl Store {
    /// Open (creating when absent) the database and load or create the master key.
    pub fn open(db_path: &Path, key_path: &Path) -> Result<Self, DeviceError> {
        // Both files are created here when absent; that is why nothing calls this before a
        // request names a device.
        if let Some(dir) = db_path.parent().filter(|d| !d.as_os_str().is_empty()) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder
                    .create(dir)
                    .map_err(|e| DeviceError::Store(format!("cannot create the device store directory {}: {e}", dir.display())))?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(dir).map_err(|e| DeviceError::Store(format!("cannot create the device store directory {}: {e}", dir.display())))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(db_path);
        }
        let conn = Connection::open(db_path)
            .map_err(|e| DeviceError::Store(format!("cannot open the device store {}: {e}", db_path.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600));
        }
        conn.execute_batch(CREATE_TABLE)
            .map_err(|e| DeviceError::Store(format!("cannot initialise the device store {}: {e}", db_path.display())))?;
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM devices", [], |r| r.get(0))
            .map_err(|e| DeviceError::Store(format!("cannot read the device store {}: {e}", db_path.display())))?;
        let key = load_or_create_key(key_path, rows > 0)?;
        let cipher = XChaCha20Poly1305::new_from_slice(&*key).map_err(|_| DeviceError::Store("invalid master key length".into()))?;
        Ok(Store { conn, cipher, db_path: db_path.to_path_buf() })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Number of devices.
    pub fn count(&self) -> rusqlite::Result<i64> {
        self.conn.query_row("SELECT COUNT(*) FROM devices", [], |r| r.get(0))
    }

    /// Every device, by name.
    pub fn list(&self) -> Result<Vec<Device>, DeviceError> {
        let mut stmt = self.conn.prepare("SELECT name, target_id, server, key, created_at, updated_at FROM devices ORDER BY name").map_err(sql)?;
        let rows = stmt.query_map([], row_to_device).map_err(sql)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(sql)?);
        }
        Ok(out)
    }

    /// The device called `name`.
    pub fn get(&self, name: &str) -> Result<Device, DeviceError> {
        self.conn
            .query_row("SELECT name, target_id, server, key, created_at, updated_at FROM devices WHERE name = ?1", params![name], row_to_device)
            .optional()
            .map_err(sql)?
            .ok_or(DeviceError::NotFound)
    }

    /// The stored password of a device that exists (use [`Store::get`] first for the 404).
    pub fn password(&self, device: &Device) -> Result<Secret, DeviceError> {
        let blob: Zeroizing<Vec<u8>> = Zeroizing::new(
            self.conn
                .query_row("SELECT password_enc FROM devices WHERE name = ?1", params![device.name], |r| r.get(0))
                .map_err(sql)?,
        );
        self.open_secret(&device.name, &blob)
    }

    fn open_secret(&self, name: &str, blob: &[u8]) -> Result<Secret, DeviceError> {
        if blob.len() <= NONCE_LEN {
            return Err(DeviceError::Store(format!("device '{name}': stored password is corrupt")));
        }
        let (nonce, ct) = blob.split_at(NONCE_LEN);
        let nonce = XNonce::from_slice(nonce);
        let plain = Zeroizing::new(
            self.cipher
                .decrypt(nonce, Payload { msg: ct, aad: name.as_bytes() })
                .map_err(|_| DeviceError::Store(format!("device '{name}': cannot decrypt the stored password (wrong master key or the row was altered)")))?,
        );
        match std::str::from_utf8(&plain) {
            Ok(s) => Ok(Secret(Zeroizing::new(s.to_string()))),
            Err(_) => Err(DeviceError::Store(format!("device '{name}': stored password is corrupt"))),
        }
    }

    fn seal(&self, name: &str, password: &str) -> Result<Vec<u8>, DeviceError> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let mut ct = self.cipher.encrypt(&nonce, Payload { msg: password.as_bytes(), aad: name.as_bytes() }).map_err(|_| DeviceError::Store("cannot encrypt the password".into()))?;
        let mut out = nonce.to_vec();
        out.append(&mut ct);
        Ok(out)
    }

    /// Add a device. The name must be new.
    pub fn insert(&self, name: &str, input: &DeviceInput, password: &str) -> Result<Device, DeviceError> {
        check_name(name)?;
        input.validate()?;
        let server = input.server_value()?;
        validate_password(password)?;
        let enc = Zeroizing::new(self.seal(name, password)?);
        let now = timeutil::rfc3339_ms(timeutil::now_ms());
        self.conn
            .execute(
                "INSERT INTO devices (name, target_id, server, key, password_enc, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![name, input.target_id, server, input.key, &*enc, now],
            )
            .map_err(|e| unique_or_sql(e, name))?;
        self.get(name)
    }

    /// Change a device. `None` leaves a field as it is; `password` is re-encrypted with a fresh
    /// nonce when given. As before, an empty `target_id`, `server` or `key` in `input` keeps the
    /// stored value (to make the server empty, use [`Store::update`] and then [`Store::set_server`]). The name cannot change (it is the associated data of the ciphertext).
    pub fn update(&self, name: &str, input: Option<&DeviceInput>, password: Option<&str>) -> Result<Device, DeviceError> {
        let current = self.get(name)?;
        let merged = match input {
            Some(i) => DeviceInput {
                target_id: if i.target_id.is_empty() { current.target_id.clone() } else { i.target_id.clone() },
                server: if i.server.is_empty() { current.server.clone() } else { i.server.clone() },
                key: if i.key.is_empty() { current.key.clone() } else { i.key.clone() },
            },
            None => DeviceInput { target_id: current.target_id.clone(), server: current.server.clone(), key: current.key.clone() },
        };
        let server = merged.server_value()?;
        let enc = match password {
            Some(p) => {
                validate_password(p)?;
                Some(Zeroizing::new(self.seal(name, p)?))
            }
            None => None,
        };
        let now = timeutil::rfc3339_ms(timeutil::now_ms());
        let n = self
            .conn
            .execute(
                "UPDATE devices SET target_id = ?2, server = ?3, key = ?4, password_enc = COALESCE(?5, password_enc), updated_at = ?6 WHERE name = ?1",
                params![name, merged.target_id, server, merged.key, enc.as_deref(), now],
            )
            .map_err(sql)?;
        if n == 0 {
            return Err(DeviceError::NotFound);
        }
        self.get(name)
    }

    /// Set only the server of a device: `""` = RustDesk's public server, `host` is stored as
    /// `host:21116`. Everything else, the password included, stays as it is.
    pub fn set_server(&self, name: &str, server: &str) -> Result<Device, DeviceError> {
        let server = DeviceInput { server: server.to_string(), ..Default::default() }.server_value()?;
        let n = self
            .conn
            .execute("UPDATE devices SET server = ?2, updated_at = ?3 WHERE name = ?1", params![name, server, timeutil::rfc3339_ms(timeutil::now_ms())])
            .map_err(sql)?;
        if n == 0 {
            return Err(DeviceError::NotFound);
        }
        self.get(name)
    }

    /// Remove a device.
    pub fn delete(&self, name: &str) -> Result<(), DeviceError> {
        let n = self.conn.execute("DELETE FROM devices WHERE name = ?1", params![name]).map_err(sql)?;
        if n == 0 {
            return Err(DeviceError::NotFound);
        }
        Ok(())
    }
}

/// Number of rows in an existing database, without a key and without creating anything (`--doctor`).
pub fn row_count(db_path: &Path) -> Result<i64, DeviceError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| DeviceError::Store(format!("cannot open the device store {}: {e}", db_path.display())))?;
    conn.query_row("SELECT COUNT(*) FROM devices", [], |r| r.get(0)).map_err(sql)
}

/// Read the master key, or create it (mode 0600) when there is nothing encrypted yet. With rows
/// present and no key file: an error, never a fresh key over existing ciphertext.
fn load_or_create_key(key_path: &Path, have_rows: bool) -> Result<Zeroizing<[u8; KEY_LEN]>, DeviceError> {
    if let Some(k) = read_key(key_path)? {
        return Ok(k);
    }
    if have_rows {
        return Err(DeviceError::Store(format!(
            "the device store has devices but the master key file {} is missing: restore it from backup (a new key could not decrypt the stored passwords)",
            key_path.display()
        )));
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    OsRng.fill_bytes(key.as_mut());
    if let Some(dir) = key_path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| DeviceError::Store(format!("cannot create the master key directory {}: {e}", dir.display())))?;
    }
    // Written under a private name first, then linked into place: never through a file another
    // process could have opened, and never over an existing key.
    let tmp = key_path.with_extension(format!("key.tmp-{}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&*key)?;
        f.sync_all()?;
        drop(f);
        std::fs::hard_link(&tmp, key_path).or_else(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => Ok(()),
            other => Err(std::io::Error::new(other, e.to_string())),
        })
    })();
    let _ = std::fs::remove_file(&tmp);
    res.map_err(|e| DeviceError::Store(format!("cannot write the master key file {}: {e}", key_path.display())))?;
    match read_key(key_path)? {
        Some(k) => Ok(k),
        None => Err(DeviceError::Store("cannot read back the master key file".into())),
    }
}

/// `Ok(None)`: there is no key file yet.
fn read_key(key_path: &Path) -> Result<Option<Zeroizing<[u8; KEY_LEN]>>, DeviceError> {
    let md = match std::fs::metadata(key_path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(DeviceError::Store(format!("cannot read the master key file {}: {e}", key_path.display()))),
    };
    if !md.is_file() {
        return Err(DeviceError::Store(format!("the master key file {} is not a regular file", key_path.display())));
    }
    if !is_private(key_path).unwrap_or(false) {
        tracing::warn!(path = %key_path.display(), "the device store master key is readable by group or others; it should be mode 0600");
    }
    let bytes = std::fs::read(key_path).map_err(|e| DeviceError::Store(format!("cannot read the master key file {}: {e}", key_path.display())))?;
    if bytes.len() != KEY_LEN {
        return Err(DeviceError::Store(format!("the master key file {} must be exactly {KEY_LEN} bytes, not a text password or a PEM key", key_path.display())));
    }
    let mut k = Zeroizing::new([0u8; KEY_LEN]);
    k.copy_from_slice(&bytes);
    Ok(Some(k))
}

fn check_name(name: &str) -> Result<(), DeviceError> {
    let ok = !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(DeviceError::Invalid("device name must be 1..=64 characters without control characters".into()))
    }
}

fn row_to_device(r: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        name: r.get(0)?,
        target_id: r.get(1)?,
        server: r.get(2)?,
        key: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

fn sql(e: rusqlite::Error) -> DeviceError {
    DeviceError::Store(format!("device store: {e}"))
}

fn unique_or_sql(e: rusqlite::Error, name: &str) -> DeviceError {
    if matches!(&e, rusqlite::Error::SqliteFailure(err, _) if err.code == rusqlite::ErrorCode::ConstraintViolation) {
        DeviceError::Invalid(format!("there is already a device named '{name}'"))
    } else {
        sql(e)
    }
}

/// Whether a file's mode is exactly 0600 or narrower (owner read/write only, nothing for group/others).
pub fn is_private(path: &Path) -> Result<bool, String> {
    let md = std::fs::metadata(path).map_err(|e| e.to_string())?;
    Ok(md.permissions().mode() & 0o177 == 0 && md.permissions().mode() & 0o600 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;

    fn input() -> DeviceInput {
        DeviceInput { target_id: "123456789".into(), server: "hbbs.example.com:21116".into(), key: String::new() }
    }

    fn open(dir: &Path) -> (Store, PathBuf, PathBuf) {
        let db = dir.join("nested/devices.db");
        let key = dir.join("keys/devices.key");
        (Store::open(&db, &key).unwrap(), db, key)
    }

    #[test]
    fn round_trip_and_listing() {
        let dir = tempfile::tempdir().unwrap();
        let (s, db, key) = open(dir.path());
        assert!(!db.exists() || s.count().unwrap() == 0, "nothing to list at first");
        let d = s.insert("office-pc", &input(), &format!("dummy-{}", "pw-one")).unwrap();
        assert_eq!(d.name, "office-pc");
        s.insert("home-server", &DeviceInput { key: "k1".into(), ..input() }, "dummy-pw-two").unwrap();
        let names: Vec<String> = s.list().unwrap().into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["home-server", "office-pc"]);
        let dev = s.get("office-pc").unwrap();
        assert_eq!(dev.target_id, "123456789");
        assert!(dev.key.is_empty());
        assert_eq!(s.get("home-server").unwrap().key, "k1");
        assert_eq!(s.password(&dev).unwrap().as_str(), "dummy-pw-one");
        assert_eq!(s.count().unwrap(), 2);
        // Nothing of the password is in the database file in the clear.
        let raw = std::fs::read(&db).unwrap();
        assert!(!raw.windows(10).any(|w| w == b"dummy-pw-o"), "plaintext in the db file");
        let _ = key;
    }

    #[test]
    fn update_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _, _) = open(dir.path());
        s.insert("pc", &input(), "dummy-old").unwrap();
        let d = s.update("pc", Some(&DeviceInput { server: "other.example.com:21116".into(), ..Default::default() }), Some("dummy-new")).unwrap();
        assert_eq!(d.server, "other.example.com:21116");
        assert_eq!(d.target_id, "123456789", "an empty field keeps its value");
        assert_eq!(s.password(&d).unwrap().as_str(), "dummy-new");
        let d = s.update("pc", None, None).unwrap();
        assert_eq!(s.password(&d).unwrap().as_str(), "dummy-new");
        assert!(matches!(s.update("nope", None, None), Err(DeviceError::NotFound)));
        s.delete("pc").unwrap();
        assert!(matches!(s.get("pc"), Err(DeviceError::NotFound)));
        assert!(matches!(s.delete("pc"), Err(DeviceError::NotFound)));
    }

    #[test]
    fn wrong_key_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (s, db, key) = open(dir.path());
        let dev = s.insert("pc", &input(), "dummy-pw").unwrap();
        assert!(s.password(&dev).is_ok());
        drop(s);
        std::fs::write(&key, [7u8; 32]).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let s = Store::open(&db, &key).unwrap();
        let dev = s.get("pc").unwrap();
        let e = s.password(&dev).err().unwrap();
        assert!(matches!(e, DeviceError::Store(_)) && !e.message().contains("dummy"), "{e}");
    }

    #[test]
    fn a_ciphertext_does_not_survive_a_name_swap() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _, _) = open(dir.path());
        let a = s.insert("a", &input(), "dummy-a").unwrap();
        s.insert("b", &input(), "dummy-b").unwrap();
        // Copy a's ciphertext onto b's row (what a tampered backup would look like).
        s.conn.execute("UPDATE devices SET password_enc = (SELECT password_enc FROM devices WHERE name = 'a') WHERE name = 'b'", []).unwrap();
        let b = s.get("b").unwrap();
        assert!(s.password(&b).is_err(), "sealed for 'a', read as 'b'");
        assert_eq!(s.password(&a).unwrap().as_str(), "dummy-a");
    }

    #[test]
    fn fresh_nonce_per_write() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _, _) = open(dir.path());
        s.insert("a", &input(), "dummy-same").unwrap();
        s.insert("b", &input(), "dummy-same").unwrap();
        let blob = |n: &str| -> Vec<u8> { s.conn.query_row("SELECT password_enc FROM devices WHERE name = ?1", params![n], |r| r.get(0)).unwrap() };
        assert_ne!(blob("a"), blob("b"), "the same password under two names has two ciphertexts");
        let before = blob("a");
        s.update("a", None, Some("dummy-same")).unwrap();
        assert_ne!(blob("a")[..NONCE_LEN], before[..NONCE_LEN], "a rewrite gets a new nonce");
    }

    #[test]
    fn key_file_is_created_private_and_the_db_is_lazy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("d/devices.db");
        let key = dir.path().join("k/devices.key");
        assert!(!db.exists() && !key.exists());
        let (s, db, key) = open(dir.path());
        assert!(db.exists() && key.exists());
        let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(is_private(&key).unwrap());
        assert_eq!(std::fs::read(&key).unwrap().len(), 32);
        assert_eq!(s.count().unwrap(), 0);
        // A wider key file is only warned about.
        std::fs::set_permissions(&key, Permissions::from_mode(0o644)).unwrap();
        assert!(Store::open(&db, &key).is_ok());
        assert!(!is_private(&key).unwrap());
    }

    #[test]
    fn missing_key_with_existing_rows_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (s, db, key) = open(dir.path());
        s.insert("pc", &input(), "dummy-pw").unwrap();
        drop(s);
        std::fs::remove_file(&key).unwrap();
        let e = Store::open(&db, &key).err().unwrap();
        assert!(matches!(e, DeviceError::Store(_)) && e.message().contains("master key file") && e.message().contains("missing"), "{e}");
        assert!(!key.exists(), "no new key was written over the ciphertext");
        // An existing but empty database without a key: a key is created, nothing is lost.
        let db2 = dir.path().join("empty.db");
        Connection::open(&db2).unwrap().execute_batch(CREATE_TABLE).unwrap();
        assert!(Store::open(&db2, &dir.path().join("k2/x.key")).is_ok());
        // A key file of the wrong size is refused.
        let bad = dir.path().join("bad.key");
        std::fs::write(&bad, b"not a key").unwrap();
        assert!(Store::open(&dir.path().join("d2/x.db"), &bad).is_err());
    }

    #[test]
    fn unique_name_and_validated_values() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _, _) = open(dir.path());
        s.insert("pc", &input(), "dummy-pw").unwrap();
        let e = s.insert("pc", &input(), "dummy-other").unwrap_err();
        assert!(matches!(e, DeviceError::Invalid(_)) && e.message().contains("already"), "{e}");
        assert_eq!(s.password(&s.get("pc").unwrap()).unwrap().as_str(), "dummy-pw", "the first password stays");
        assert!(matches!(s.insert("pc", &DeviceInput { target_id: "1;rm".into(), ..input() }, "x"), Err(DeviceError::Invalid(_))));
        assert!(matches!(s.insert("pc", &DeviceInput { server: "host:".into(), ..input() }, "x"), Err(DeviceError::Invalid(_))));
        assert!(matches!(s.insert("pc", &DeviceInput { server: "host:port".into(), ..input() }, "x"), Err(DeviceError::Invalid(_))));
        assert!(matches!(s.insert("", &input(), "x"), Err(DeviceError::Invalid(_))));
        assert!(matches!(s.insert("pc", &input(), "a\0b"), Err(DeviceError::Invalid(_))));
    }

    #[test]
    fn a_server_without_a_port_is_stored_with_the_default_one_and_may_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _, _) = open(dir.path());
        let d = s.insert("pc", &DeviceInput { server: "host".into(), ..input() }, "dummy-pw").unwrap();
        assert_eq!(d.server, "host:21116");
        assert_eq!(s.insert("v6", &DeviceInput { server: "[::1]".into(), ..input() }, "dummy-pw").unwrap().server, "[::1]:21116");
        assert_eq!(s.insert("p", &DeviceInput { server: "host:21115".into(), ..input() }, "dummy-pw").unwrap().server, "host:21115");
        // Empty: the stock RustDesk public server.
        let d = s.insert("public-pc", &DeviceInput { server: String::new(), ..input() }, "dummy-pw").unwrap();
        assert_eq!(d.server, "");
        assert_eq!(s.get("public-pc").unwrap().server, "");
        assert_eq!(s.password(&d).unwrap().as_str(), "dummy-pw");
        // An empty server in an update keeps the stored one; `set_server` makes it empty.
        assert_eq!(s.update("pc", Some(&DeviceInput::default()), None).unwrap().server, "host:21116");
        let d = s.update("pc", Some(&DeviceInput { server: "other".into(), ..Default::default() }), None).unwrap();
        assert_eq!(d.server, "other:21116");
        let d = s.set_server("pc", "").unwrap();
        assert_eq!(d.server, "");
        assert_eq!((d.target_id.as_str(), s.password(&d).unwrap().as_str()), ("123456789", "dummy-pw"));
        assert!(s.set_server("pc", "host:").is_err());
        assert!(matches!(s.set_server("nope", ""), Err(DeviceError::NotFound)));
        assert_eq!(s.set_server("pc", "again").unwrap().server, "again:21116");
    }

    #[test]
    fn reopened_store_reads_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let (s, db, key) = open(dir.path());
        s.insert("pc", &input(), "dummy-pw").unwrap();
        drop(s);
        let s = Store::open(&db, &key).unwrap();
        assert_eq!(s.password(&s.get("pc").unwrap()).unwrap().as_str(), "dummy-pw");
        assert_eq!(row_count(&db).unwrap(), 1);
    }
}
