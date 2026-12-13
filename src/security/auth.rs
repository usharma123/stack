//! Per-spawn material. Only a digest goes in the supervisor's instance
//! record. It pins all of the private record, including mode, port, socket
//! identity and SCRAM keys, to that particular live process.
use super::socket::{denied, protected, uid, Directory};
use super::{Kind, Managed};
use crate::hash::sha256_hex;
use crate::manifest::LocalEndpoints;
use crate::process::Redactor;
use crate::supervisor::Proc;
use base64::{engine::general_purpose::STANDARD, Engine};
use indexmap::IndexMap;
use aws_lc_rs::{
    digest, hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const PREFIX: &str = "stack_m1_";
const ACCESS: &str = "access.conf";
const SOCKET: &str = "socket.json";
const MAX_RECORD: u64 = 16 * 1024;
pub(crate) const ITERATIONS: u32 = 4096;

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).map_err(|_| io::Error::other("cannot get secure random bytes"))?;
    Ok(bytes)
}

fn digest_name(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Covers inherited copies in aliases and URLs as well as the primary keys.
/// External credentials in a legacy project keep their existing meaning.
pub(crate) fn contains_password(value: &str) -> bool {
    value.match_indices(PREFIX).any(|(at, _)| {
        let start = at + PREFIX.len();
        value.get(start..start + 64).is_some_and(digest_name)
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scram {
    pub salt: [u8; 16],
    salted: [u8; 32],
}

impl Scram {
    /// Derive once at creation. Verification does no work proportional to a
    /// remote iteration count and must match this salt and count exactly.
    pub(crate) fn new(password: &str) -> io::Result<Self> {
        let salt = random()?;
        let mut salted = [0; 32];
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(ITERATIONS).unwrap(), &salt, password.as_bytes(), &mut salted);
        Ok(Self { salt, salted })
    }

    fn key(&self, label: &[u8]) -> hmac::Tag {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &self.salted), label)
    }

    pub(crate) fn client(&self) -> hmac::Tag {
        self.key(b"Client Key")
    }

    pub(crate) fn server(&self) -> hmac::Tag {
        self.key(b"Server Key")
    }

    pub(crate) fn verifier(&self) -> String {
        let stored = digest::digest(&digest::SHA256, self.client().as_ref());
        format!("SCRAM-SHA-256${ITERATIONS}:{}${}:{}", STANDARD.encode(self.salt), STANDARD.encode(stored), STANDARD.encode(self.server()))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credentials {
    pub name: String,
    pub endpoint: Managed,
    pub port: u16,
    pub socket: Option<Directory>,
    pub scram: Option<Scram>,
    #[serde(skip)]
    pub password: String,
    #[serde(skip)]
    pub file: PathBuf,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("name", &self.name).field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

impl Kind {
    pub(crate) fn password_var(self) -> &'static str {
        match self {
            Self::Postgres => "PGPASSWORD",
            Self::Redis => "REDISCLI_AUTH",
        }
    }

    pub(crate) fn url_var(self) -> &'static str {
        match self {
            Self::Postgres => "DATABASE_URL",
            Self::Redis => "REDIS_URL",
        }
    }
}

impl Credentials {
    pub(crate) fn generation(&self) -> &str {
        self.file.file_name().and_then(|n| n.to_str()).expect("generated ASCII credential name")
    }

    pub(crate) fn access_path(&self) -> PathBuf {
        self.file.with_file_name(ACCESS)
    }

    fn access(&self) -> String {
        match self.endpoint.kind {
            Kind::Postgres => {
                let rule =
                    if self.socket.is_some() { "local all postgres scram-sha-256" } else { "host all postgres 127.0.0.1/32 scram-sha-256" };
                format!("{rule}\nlocal all all reject\nhost all all all reject\n")
            }
            Kind::Redis => format!("user default on #{} ~* &* +@all\n", sha256_hex(self.password.as_bytes())),
        }
    }

    pub(crate) fn redact(&self, redactor: &mut Redactor) {
        redactor.add(self.endpoint.kind.password_var(), self.password.as_bytes());
    }

    /// Build public and private variables from the same endpoint. Never
    /// sanitize a credential-bearing URL by reparsing user-controlled input.
    pub(crate) fn bindings(&self, private: bool) -> IndexMap<String, String> {
        let mut vars = IndexMap::new();
        let kind = self.endpoint.kind;
        let port = self.port;
        let pwd = if private { format!(":{}", self.password) } else { String::new() };
        let url = match kind {
            Kind::Postgres => {
                let (host, tail) = match &self.socket {
                    Some(dir) => {
                        let path = dir.path.to_str().expect("checked ASCII socket path");
                        let encoded = percent_encoding::utf8_percent_encode(path, percent_encoding::NON_ALPHANUMERIC);
                        (path.to_owned(), format!("/postgres?host={encoded}&port={port}"))
                    }
                    None => ("127.0.0.1".to_owned(), format!("127.0.0.1:{port}/postgres")),
                };
                vars.insert("PGHOST".into(), host);
                vars.insert("PGPORT".into(), port.to_string());
                vars.insert("PGDATABASE".into(), "postgres".into());
                vars.insert("PGUSER".into(), "postgres".into());
                format!("postgresql://postgres{pwd}@{tail}")
            }
            Kind::Redis => {
                let auth = if private { format!("{pwd}@") } else { String::new() };
                match &self.socket {
                    Some(dir) => {
                        let path = dir.socket().to_str().expect("checked ASCII socket path").to_owned();
                        vars.insert("REDIS_SOCKET".into(), path.clone());
                        format!("unix://{auth}{path}")
                    }
                    None => format!("redis://{auth}127.0.0.1:{port}"),
                }
            }
        };
        vars.insert(kind.url_var().into(), url);
        if private {
            vars.insert(kind.password_var().into(), self.password.clone());
        }
        vars
    }

    pub(crate) fn matches(&self, name: &str, endpoint: Managed, port: u16) -> bool {
        self.name == name
            && self.endpoint == endpoint
            && self.port == port
            && endpoint.mode != LocalEndpoints::Legacy
            && (endpoint.mode == LocalEndpoints::Uds) == self.socket.is_some()
            && self.scram.is_some() == (endpoint.kind == Kind::Postgres)
    }
}

fn state(dir: &Path) -> io::Result<&Path> {
    dir.parent().and_then(Path::parent).ok_or_else(|| denied("missing Stack state directory"))
}

fn private_dir(path: &Path, create: bool) -> io::Result<()> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o777 != 0o700 {
        return Err(denied("local credential directory is not private"));
    }
    Ok(())
}

fn root(dir: &Path, create: bool) -> io::Result<PathBuf> {
    let dir = dir.canonicalize()?;
    protected(&dir)?;
    let root = dir.join("auth");
    private_dir(&root, create)?;
    Ok(root)
}

fn slot(dir: &Path, name: &str, create: bool) -> io::Result<PathBuf> {
    let slot = root(dir, create)?.join(sha256_hex(name.as_bytes()));
    private_dir(&slot, create)?;
    Ok(slot)
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(data)?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.uid() != uid() || m.mode() & 0o777 != 0o600 || m.len() > MAX_RECORD {
        return Err(denied("invalid local credential file type, size, ownership or permissions"));
    }
    let mut data = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut data)?;
    if data.len() > MAX_RECORD as usize {
        return Err(denied("oversized local credential file"));
    }
    Ok(data)
}

/// Invoked by the supervisor only for an actual spawn. An unchanged running
/// process never enters this function, including during partial recovery.
pub(crate) fn create(dir: &Path, name: &str, endpoint: Managed, port: u16) -> io::Result<Credentials> {
    if endpoint.mode == LocalEndpoints::Legacy {
        return Err(denied("invalid local authentication mode"));
    }
    let slot = slot(dir, name, true)?;
    let state = state(dir)?;
    let password = format!("{PREFIX}{}", sha256_hex(&random::<32>()?));
    let scram = (endpoint.kind == Kind::Postgres).then(|| Scram::new(&password)).transpose()?;
    let socket = if endpoint.mode == LocalEndpoints::Uds {
        let (socket, tmp) = Directory::create(state, endpoint.kind, port)?;
        write(&slot.join(SOCKET), &serde_json::to_vec(&socket)?)?;
        let _ = tmp.keep();
        Some(socket)
    } else {
        None
    };
    let mut creds = Credentials { name: name.into(), endpoint, port, socket, scram, password, file: PathBuf::new() };
    // A shell can read line one with its builtin read. The command text
    // printed by Stack contains only this generation-specific file name.
    let mut record = format!("{}\n", creds.password).into_bytes();
    serde_json::to_writer(&mut record, &creds)?;
    creds.file = slot.join(sha256_hex(&record));
    write(&creds.access_path(), creds.access().as_bytes())?;
    write(&creds.file, &record)?;
    Ok(creds)
}

pub(crate) fn load(file: &Path) -> io::Result<Credentials> {
    let invalid = || denied("missing or mismatched credentials for this service generation");
    let slot = file.parent().ok_or_else(invalid)?;
    private_dir(slot, false)?;
    protected(slot)?;
    let record = read(file)?;
    if file.file_name().and_then(|n| n.to_str()) != Some(sha256_hex(&record).as_str()) {
        return Err(invalid());
    }
    let newline = record.iter().position(|b| *b == b'\n').ok_or_else(invalid)?;
    let password = std::str::from_utf8(&record[..newline]).map_err(|_| invalid())?;
    if !password.strip_prefix(PREFIX).is_some_and(digest_name) {
        return Err(invalid());
    }
    let mut creds: Credentials = serde_json::from_slice(&record[newline + 1..]).map_err(|_| invalid())?;
    creds.password = password.into();
    creds.file = file.into();
    if let Some(socket) = &creds.socket {
        socket.check()?;
        if read(&slot.join(SOCKET))? != serde_json::to_vec(socket)? {
            return Err(invalid());
        }
    }
    if !creds.matches(&creds.name, creds.endpoint, creds.port) || read(&creds.access_path())? != creds.access().as_bytes() {
        return Err(invalid());
    }
    Ok(creds)
}

pub(crate) fn for_process(dir: &Path, name: &str, generation: &str, process: &Proc) -> io::Result<Credentials> {
    if !digest_name(generation) || !process.alive() {
        return Err(denied("the supervised process generation is unavailable"));
    }
    let creds = load(&slot(dir, name, false)?.join(generation))?;
    if creds.name != name {
        return Err(denied("service name mismatch"));
    }
    Ok(creds)
}

/// Called only after the owner has stopped. Do not depend on reading the
/// password, and do not remove unexpected files or follow links.
fn clear_slot(slot: &Path, state: &Path, owner: Option<&Directory>) -> io::Result<()> {
    private_dir(slot, false)?;
    // Retire passwords even when a replaced socket or an unknown entry
    // prevents removal of the directory. Keep the ownership record for
    // a retry. Never follow a link while cleaning up.
    let mut unexpected = false;
    for entry in slot.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        if name == SOCKET {
            continue;
        }
        let m = entry.path().symlink_metadata()?;
        if name.to_str().is_some_and(|n| n == ACCESS || digest_name(n)) && m.is_file() && m.uid() == uid() {
            fs::remove_file(entry.path())?;
        } else {
            unexpected = true;
        }
    }
    let file = slot.join(SOCKET);
    match read(&file) {
        Ok(data) => {
            let socket: Directory = serde_json::from_slice(&data).map_err(|_| denied("unreadable socket ownership record"))?;
            if owner.is_some_and(|expected| expected != &socket) {
                return Err(denied("socket ownership record changed during this launch"));
            }
            socket.remove(state)?;
            fs::remove_file(file)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(socket) = owner {
                socket.remove(state)?;
            }
        }
        Err(e) => return Err(e),
    }
    if unexpected {
        return Err(denied("unexpected file in the local credential directory"));
    }
    fs::remove_dir(slot)
}

pub(crate) fn clear(dir: &Path, name: &str) -> io::Result<()> {
    retire(dir, name, None)
}

/// The live supervisor can still remove its own directory if the private
/// records disappear before the child exits. Use the same identity checks.
pub(crate) fn retire(dir: &Path, name: &str, owner: Option<&Directory>) -> io::Result<()> {
    match slot(dir, name, false) {
        Ok(slot) => clear_slot(&slot, state(dir)?, owner),
        Err(e) if e.kind() == io::ErrorKind::NotFound => owner.map_or(Ok(()), |socket| socket.remove(state(dir)?)),
        Err(e) => Err(e),
    }
}

pub(crate) fn clear_all(dir: &Path) -> io::Result<()> {
    if let Err(e) = dir.join("auth").symlink_metadata() {
        return if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) };
    }
    let root = root(dir, false)?;
    let mut result = Ok(());
    for entry in root.read_dir()? {
        // A damaged slot must not keep a sibling's password on disk.
        result = result.and(entry.and_then(|entry| {
            if !entry.file_name().to_str().is_some_and(digest_name) {
                return Err(denied("unexpected local credential directory"));
            }
            clear_slot(&entry.path(), state(dir)?, None)
        }));
    }
    result?;
    fs::remove_dir(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = tmp.path().join("supervisors/example");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
        (tmp, dir)
    }

    #[test]
    fn the_record_binds_name_kind_mode_port_private_access_and_process() {
        let (_tmp, dir) = fixture();
        let pg = Managed { kind: Kind::Postgres, mode: LocalEndpoints::Auth };
        let c = create(&dir, "db", pg, 21876).unwrap();
        let me = Proc::observe(std::process::id()).unwrap();
        let read = || for_process(&dir, "db", c.generation(), &me);
        let loaded = read().unwrap();
        assert!(loaded.matches("db", pg, 21876));
        assert!(!loaded.matches("other", pg, 21876));
        assert!(!loaded.matches("db", Managed { kind: Kind::Redis, ..pg }, 21876));
        assert!(!loaded.matches("db", Managed { mode: LocalEndpoints::Uds, ..pg }, 21876));
        assert!(!loaded.matches("db", pg, 21877));
        assert!(!format!("{loaded:?}").contains(PREFIX));
        assert!(contains_password(&loaded.bindings(true)["DATABASE_URL"]));
        assert!(!contains_password(&loaded.bindings(false)["DATABASE_URL"]));
        assert!(for_process(&dir, "db", c.generation(), &Proc { started: me.started + 1, ..me.clone() }).is_err());
        assert!(for_process(&dir, "db", "../access.conf", &me).is_err());
        fs::write(c.access_path(), b"local all all trust\n").unwrap();
        assert!(read().is_err());
        fs::write(c.access_path(), c.access()).unwrap();
        let elsewhere = dir.join("another-file");
        fs::hard_link(&c.file, &elsewhere).unwrap();
        assert!(read().is_err());
        fs::remove_file(&c.file).unwrap();
        symlink(&elsewhere, &c.file).unwrap();
        assert!(read().is_err());
        assert!(clear_all(&dir).is_err());
        assert!(elsewhere.is_file());
    }

    #[test]
    fn a_non_private_parent_or_redirected_slot_cannot_hold_authentication_material() {
        let (tmp, dir) = fixture();
        let endpoint = Managed { kind: Kind::Redis, mode: LocalEndpoints::Uds };
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(create(&dir, "cache", endpoint, 21111).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let outside = tmp.path().join("other");
        fs::DirBuilder::new().mode(0o700).create(&outside).unwrap();
        symlink(&outside, dir.join("auth")).unwrap();
        assert!(create(&dir, "cache", endpoint, 21111).is_err());
        assert!(clear_all(&dir).is_err());
        assert!(outside.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn ownership_survives_a_lost_credential_and_unknown_entries_block_cleanup() {
        let (_tmp, dir) = fixture();
        let c = create(&dir, "cache", Managed { kind: Kind::Redis, mode: LocalEndpoints::Uds }, 21111).unwrap();
        let socket = c.socket.as_ref().unwrap();
        let extra = socket.path.join("keep");
        fs::write(&extra, "fixture").unwrap();
        let sibling = create(&dir, "db", Managed { kind: Kind::Postgres, mode: LocalEndpoints::Auth }, 21112).unwrap();
        assert!(clear_all(&dir).is_err());
        assert!(!c.file.exists() && !c.access_path().exists());
        assert!(!sibling.file.exists());
        assert!(extra.is_file());
        assert!(c.file.with_file_name(SOCKET).is_file());
        fs::remove_file(extra).unwrap();
        clear_all(&dir).unwrap();
        assert!(!socket.path.exists());
        assert!(!dir.join("auth").exists());
        clear_all(&dir).unwrap();
    }
}
