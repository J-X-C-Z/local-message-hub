//! Bounded, pinned-TLS multi-account Email synchronization into the native archive.
//!
//! Transport and parsing reuse `imap_readonly` and `eml_import`. Configuration is
//! operator-owned; a JSON file may keep only DPAPI references, or the whole file
//! may be a current-user DPAPI blob (or an ACL-restricted local JSON file).
//! Secrets are never included in Debug output, errors, status rows or logs.

use crate::{
    eml_import,
    events::{EventError, EventStore, IngestRequest},
    imap_readonly::{self, Error as ImapError, MailboxSession, Settings},
    plugins::AccountScope,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_ACCOUNTS: usize = 64;
const MAX_BATCH: usize = 50;
const DEFAULT_RETRY_SECONDS: i64 = 60;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS native_email_sync_progress_v1(
  source_key TEXT NOT NULL PRIMARY KEY CHECK(length(source_key)=64),
  account_id TEXT NOT NULL,
  uidvalidity INTEGER NOT NULL CHECK(uidvalidity BETWEEN 1 AND 4294967295),
  last_committed_uid INTEGER NOT NULL CHECK(last_committed_uid BETWEEN 0 AND 4294967295),
  updated_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_email_sync_errors_v1(
  source_key TEXT NOT NULL CHECK(length(source_key)=64),
  account_id TEXT NOT NULL,
  uidvalidity INTEGER NOT NULL CHECK(uidvalidity BETWEEN 1 AND 4294967295),
  uid INTEGER NOT NULL CHECK(uid BETWEEN 1 AND 4294967295),
  error_code TEXT NOT NULL CHECK(length(error_code) BETWEEN 1 AND 64),
  attempts INTEGER NOT NULL CHECK(attempts >= 1),
  first_failed_at INTEGER NOT NULL,
  last_failed_at INTEGER NOT NULL,
  retry_at INTEGER NOT NULL,
  resolved INTEGER NOT NULL DEFAULT 0 CHECK(resolved IN (0,1)),
  PRIMARY KEY(source_key, uidvalidity, uid)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_email_sync_status_v1(
  source_key TEXT NOT NULL PRIMARY KEY CHECK(length(source_key)=64),
  account_id TEXT NOT NULL,
  host TEXT NOT NULL,
  mailbox TEXT NOT NULL,
  uidvalidity INTEGER NOT NULL DEFAULT 0,
  last_committed_uid INTEGER NOT NULL DEFAULT 0,
  last_sync_at INTEGER,
  last_result TEXT NOT NULL,
  last_error_code TEXT,
  pending_error_count INTEGER NOT NULL DEFAULT 0,
  next_retry_at INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS native_email_sync_warnings_v1(
  source_key TEXT NOT NULL CHECK(length(source_key)=64),
  account_id TEXT NOT NULL,
  uidvalidity INTEGER NOT NULL CHECK(uidvalidity BETWEEN 1 AND 4294967295),
  uid INTEGER NOT NULL CHECK(uid BETWEEN 1 AND 4294967295),
  error_code TEXT NOT NULL CHECK(length(error_code) BETWEEN 1 AND 64),
  recorded_at INTEGER NOT NULL,
  PRIMARY KEY(source_key, uidvalidity, uid)
) WITHOUT ROWID;
";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid protected Email sync configuration")]
    Config,
    #[error("Email credentials are unavailable")]
    Credentials,
    #[error("Email sync archive is unavailable")]
    Archive,
    #[error("Email sync state is inconsistent")]
    State,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchError {
    TooLarge,
    Truncated,
    Timeout,
    Transport,
    Protocol,
    Authentication,
    Config,
    Missing,
}

impl FetchError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::TooLarge => "email_body_too_large",
            Self::Truncated => "email_body_truncated",
            Self::Timeout => "email_body_timeout",
            Self::Transport => "email_transport_failed",
            Self::Protocol => "email_protocol_failed",
            Self::Authentication => "email_authentication_failed",
            Self::Config => "email_transport_config_invalid",
            Self::Missing => "email_message_missing",
        }
    }

    fn from_imap(error: ImapError) -> Self {
        match error {
            ImapError::TooLarge => Self::TooLarge,
            ImapError::Truncated => Self::Truncated,
            ImapError::Timeout => Self::Timeout,
            ImapError::Authentication => Self::Authentication,
            ImapError::Config | ImapError::Credentials | ImapError::AccountScope => Self::Config,
            ImapError::Transport | ImapError::Epoch | ImapError::Protocol => Self::Protocol,
            ImapError::Missing => Self::Missing,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    version: Option<u32>,
    accounts: Vec<RawAccount>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccount {
    email: String,
    host: String,
    endpoint: String,
    ca_der: PathBuf,
    leaf_sha256: String,
    #[serde(default = "default_mailbox")]
    mailbox: String,
    password: Option<String>,
    password_dpapi_file: Option<PathBuf>,
    #[serde(default)]
    password_dpapi_entropy: Option<String>,
}

fn default_mailbox() -> String {
    "INBOX".into()
}

#[derive(Deserialize)]
struct DpapiCredentialPayload {
    #[serde(default)]
    auth: Option<String>,
    password: Option<String>,
    access_token: Option<String>,
}

/// Runtime account with a redacted Debug implementation.
#[derive(Clone)]
pub(crate) struct Account {
    pub(crate) email: String,
    pub(crate) host: String,
    pub(crate) endpoint: Endpoint,
    pub(crate) ca_der: PathBuf,
    pub(crate) ca_sha256: String,
    pub(crate) leaf_sha256: String,
    pub(crate) mailbox: String,
    password: Zeroizing<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Static(SocketAddr),
    Dynamic { host: String, port: u16 },
}

impl Endpoint {
    fn parse(value: &str, configured_host: &str) -> Result<Self> {
        if value.eq_ignore_ascii_case("auto") {
            return Ok(Self::Dynamic { host: configured_host.to_owned(), port: 993 });
        }
        if let Ok(address) = value.parse::<SocketAddr>() {
            if address.port() == 0
                || address.ip().is_unspecified()
                || address.ip().is_multicast()
            {
                return Err(Error::Config);
            }
            return Ok(Self::Static(address));
        }
        let (host, port) = value.rsplit_once(':').ok_or(Error::Config)?;
        if !host.eq_ignore_ascii_case(configured_host)
            || host.len() > 253
            || !host.contains('.')
        {
            return Err(Error::Config);
        }
        let port = port.parse::<u16>().map_err(|_| Error::Config)?;
        if port == 0 {
            return Err(Error::Config);
        }
        Ok(Self::Dynamic { host: host.to_owned(), port })
    }

    fn bind_label(&self) -> String {
        match self {
            Self::Static(address) => address.to_string(),
            Self::Dynamic { host, port } => format!("{host}:{port}"),
        }
    }

    fn is_clash_fake_ip(address: &SocketAddr) -> bool {
        matches!(address.ip(), IpAddr::V4(ip) if ip.octets()[0] == 198 && ip.octets()[1] == 18)
    }

    fn resolve(&self, configured_host: &str) -> Result<Vec<SocketAddr>> {
        match self {
            Self::Static(address) if !Self::is_clash_fake_ip(address) => Ok(vec![*address]),
            Self::Static(address) => Self::resolve_host(configured_host, address.port()),
            Self::Dynamic { host, port } => Self::resolve_host(host, *port),
        }
    }

    fn resolve_host(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let mut addresses = Vec::new();
        for address in (host, port).to_socket_addrs().map_err(|_| Error::Config)? {
            if address.port() == 0
                || address.ip().is_unspecified()
                || address.ip().is_multicast()
            {
                continue;
            }
            if !addresses.contains(&address) {
                addresses.push(address);
            }
            if addresses.len() >= 16 {
                break;
            }
        }
        if addresses.is_empty() {
            return Err(Error::Config);
        }
        Ok(addresses)
    }
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("email", &self.email)
            .field("host", &self.host)
            .field("endpoint", &self.endpoint.bind_label())
            .field("leaf_sha256", &self.leaf_sha256)
            .field("mailbox", &self.mailbox)
            .field("password", &"[redacted]")
            .finish()
    }
}

fn check_leaf(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_credentials_payload(bytes: &[u8]) -> Result<Zeroizing<String>> {
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(Error::Credentials);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('{') && trimmed.len() <= 512
            && trimmed.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return Ok(Zeroizing::new(trimmed.to_owned()));
        }
    }
    let payload: DpapiCredentialPayload =
        serde_json::from_slice(bytes).map_err(|_| Error::Credentials)?;
    if payload.auth.as_deref().is_some_and(|v| v != "password")
        || payload.password.is_none()
        || payload.access_token.is_some() && payload.password.is_none()
    {
        return Err(Error::Credentials);
    }
    let password = payload.password.ok_or(Error::Credentials)?;
    if !(1..=512).contains(&password.len())
        || !password.bytes().all(|b| (b' '..=b'~').contains(&b))
    {
        return Err(Error::Credentials);
    }
    Ok(Zeroizing::new(password))
}

fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).map_err(|_| Error::Config)?;
    if !meta.file_type().is_file() || meta.len() as usize > max {
        return Err(Error::Config);
    }
    fs::read(path).map_err(|_| Error::Config)
}

fn parse_config_bytes(bytes: &[u8]) -> Result<Vec<Account>> {
    let raw: RawConfig = serde_json::from_slice(bytes).map_err(|_| Error::Config)?;
    if raw.version.is_some_and(|v| v != 1)
        || raw.accounts.is_empty()
        || raw.accounts.len() > MAX_ACCOUNTS
    {
        return Err(Error::Config);
    }
    let mut accounts = Vec::with_capacity(raw.accounts.len());
    let mut seen = std::collections::BTreeSet::new();
    for item in raw.accounts {
        let email = item.email.trim().to_ascii_lowercase();
        if !eml_import::canonical_account(&email)
            || !seen.insert(email.clone())
            || !(3..=253).contains(&item.host.len())
            || !item.host.contains('.')
            || !check_leaf(&item.leaf_sha256)
            || item.mailbox != "INBOX"
        {
            return Err(Error::Config);
        }
        let endpoint = Endpoint::parse(&item.endpoint, &item.host)?;
        let ca = read_bounded(&item.ca_der, 16 * 1024)?;
        let password = match (item.password, item.password_dpapi_file) {
            (Some(password), None) => {
                if !(1..=512).contains(&password.len())
                    || !password.bytes().all(|b| (b' '..=b'~').contains(&b))
                {
                    return Err(Error::Credentials);
                }
                Zeroizing::new(password)
            }
            (None, Some(path)) => {
                let ciphertext = read_bounded(&path, MAX_CONFIG_BYTES).map_err(|_| Error::Credentials)?;
                let entropy = item.password_dpapi_entropy.unwrap_or_default();
                let plain = Zeroizing::new(
                    crate::local_crypto::dpapi_unprotect(&ciphertext, entropy.as_bytes())
                        .map_err(|_| Error::Credentials)?,
                );
                parse_credentials_payload(&plain)?
            }
            _ => return Err(Error::Config),
        };
        let ca_sha256 = hex::encode(Sha256::digest(&ca));
        accounts.push(Account {
            email,
            host: item.host,
            endpoint,
            ca_der: item.ca_der,
            ca_sha256,
            leaf_sha256: item.leaf_sha256,
            mailbox: item.mailbox,
            password,
        });
    }
    Ok(accounts)
}

pub(crate) fn load_accounts(config_path: &Path) -> Result<Vec<Account>> {
    let bytes = read_bounded(config_path, MAX_CONFIG_BYTES)?;
    let trimmed = bytes.iter().position(|b| !b.is_ascii_whitespace())
        .map(|index| &bytes[index..])
        .unwrap_or(&[]);
    if trimmed.starts_with(b"{") {
        parse_config_bytes(trimmed)
    } else {
        let plain = Zeroizing::new(
            crate::local_crypto::dpapi_unprotect(&bytes, &[]).map_err(|_| Error::Config)?,
        );
        parse_config_bytes(&plain)
    }
}

pub(crate) struct EmailAdvance {
    source_key: String,
    account_id: String,
    uidvalidity: u32,
    previous_uid: u32,
    uid: u32,
    warning_code: Option<&'static str>,
}

impl EmailAdvance {
    pub(crate) fn matches_account(&self, account: &str) -> bool {
        self.account_id == account && self.uid > self.previous_uid
    }

    fn cursor(db: &Connection, source_key: &str, create: bool) -> std::result::Result<Option<(u32, u32)>, EventError> {
        let object: Option<(String, String)> = db.query_row(
            "SELECT name,type FROM sqlite_schema WHERE name=? COLLATE NOCASE",
            ["native_email_sync_progress_v1"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        Ok(match object {
            Some((name, kind)) if name == "native_email_sync_progress_v1" && kind == "table" => {
                db.query_row(
                    "SELECT uidvalidity,last_committed_uid FROM native_email_sync_progress_v1 WHERE source_key=?",
                    [source_key],
                    |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)),
                ).optional()?
            }
            None => {
                if create { db.execute_batch(SCHEMA)?; }
                None
            }
            _ => return Err(EventError::Storage),
        })
    }

    pub(crate) fn check(&self, db: &Connection, create: bool) -> std::result::Result<(), EventError> {
        match Self::cursor(db, &self.source_key, create)? {
            Some((epoch, uid)) if epoch == self.uidvalidity && uid == self.previous_uid => Ok(()),
            Some((epoch, _)) if epoch != self.uidvalidity && self.previous_uid == 0 => Ok(()),
            None if self.previous_uid == 0 => {
                if create {
                    let count: i64 = db.query_row(
                        "SELECT count(*) FROM native_email_sync_progress_v1",
                        [], |r| r.get(0),
                    )?;
                    if count >= MAX_ACCOUNTS as i64 { return Err(EventError::Storage); }
                }
                Ok(())
            }
            _ => Err(EventError::SourceCheckpointConflict),
        }
    }

    pub(crate) fn verify_receipt(&self, db: &Connection) -> std::result::Result<(), EventError> {
        match Self::cursor(db, &self.source_key, false)? {
            Some((epoch, uid)) if epoch == self.uidvalidity && uid >= self.uid => Ok(()),
            _ => Err(EventError::Storage),
        }
    }

    pub(crate) fn record(&self, db: &Connection) -> std::result::Result<(), EventError> {
        db.execute(
            "INSERT INTO native_email_sync_progress_v1
             (source_key,account_id,uidvalidity,last_committed_uid,updated_at)
             VALUES(?,?,?,?,CAST(strftime('%s','now') AS INTEGER))
             ON CONFLICT(source_key) DO UPDATE SET
               account_id=excluded.account_id, uidvalidity=excluded.uidvalidity,
               last_committed_uid=excluded.last_committed_uid, updated_at=excluded.updated_at",
            (&self.source_key, &self.account_id, self.uidvalidity, self.uid),
        )?;
        db.execute(
            "UPDATE native_email_sync_errors_v1 SET resolved=1
             WHERE source_key=? AND uidvalidity=? AND uid=?",
            (&self.source_key, self.uidvalidity, self.uid),
        )?;
        if let Some(code) = self.warning_code {
            if table_exists(db, "native_email_sync_warnings_v1") {
                db.execute(
                    "INSERT INTO native_email_sync_warnings_v1
                     (source_key,account_id,uidvalidity,uid,error_code,recorded_at)
                     VALUES(?,?,?,?,?,CAST(strftime('%s','now') AS INTEGER))
                     ON CONFLICT(source_key,uidvalidity,uid) DO UPDATE SET
                       account_id=excluded.account_id, error_code=excluded.error_code",
                    (&self.source_key, &self.account_id, self.uidvalidity, self.uid, code),
                )?;
            }
        }
        db.execute(
            "UPDATE native_email_sync_status_v1
             SET uidvalidity=?, last_committed_uid=?, last_result='ok', last_error_code=NULL, next_retry_at=NULL
             WHERE source_key=?",
            (self.uidvalidity, self.uid, &self.source_key),
        )?;
        Ok(())
    }
}

pub(crate) fn source_key(account: &Account) -> String {
    let binding = serde_json::to_vec(&(
        "hub-email-live-source-v1",
        &account.host,
        account.endpoint.bind_label(),
        &account.ca_sha256,
        &account.leaf_sha256,
        &account.mailbox,
        &account.email,
    )).unwrap_or_default();
    hex::encode(Sha256::digest(binding))
}

fn digest<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

pub(crate) trait MailboxSessionT {
    fn uidvalidity(&self) -> u32;
    fn search_after(&mut self, after: u32, limit: usize) -> std::result::Result<Vec<u32>, FetchError>;
    fn fetch_uid(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError>;
    fn fetch_summary(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError> {
        let _ = uid;
        Err(FetchError::Protocol)
    }
    fn reset(&mut self) {}
    fn logout(&mut self);
}

pub(crate) trait MailboxTransport {
    fn open(&self, account: &Account) -> std::result::Result<Box<dyn MailboxSessionT>, FetchError>;
}

pub(crate) struct ImapTransport;

fn open_imap_session(account: &Account) -> std::result::Result<MailboxSession, FetchError> {
    let addresses = account.endpoint.resolve(&account.host).map_err(|_| FetchError::Config)?;
    let mut last = FetchError::Transport;
    for endpoint in addresses {
        let settings = Settings {
            hostname: &account.host,
            endpoint,
            ca_der: &account.ca_der,
            leaf_sha256: &account.leaf_sha256,
            mailbox: &account.mailbox,
            uidvalidity: 0,
            uid: 0,
        };
        match MailboxSession::open(&settings, &account.email, &account.password) {
            Ok(session) => return Ok(session),
            Err(error @ (ImapError::Authentication | ImapError::AccountScope
                | ImapError::Credentials | ImapError::Config)) =>
            {
                return Err(FetchError::from_imap(error));
            }
            Err(error) => last = FetchError::from_imap(error),
        }
    }
    Err(last)
}

struct ImapMailbox {
    session: Option<MailboxSession>,
    account: Account,
    uidvalidity: u32,
}

impl ImapMailbox {
    fn session(&mut self) -> std::result::Result<&mut MailboxSession, FetchError> {
        if self.session.is_none() {
            self.session = Some(open_imap_session(&self.account)?);
        }
        Ok(self.session.as_mut().expect("session was just initialized"))
    }
}

impl MailboxSessionT for ImapMailbox {
    fn uidvalidity(&self) -> u32 { self.uidvalidity }
    fn search_after(&mut self, after: u32, limit: usize) -> std::result::Result<Vec<u32>, FetchError> {
        self.session()?.search_after(after, limit).map_err(FetchError::from_imap)
    }
    fn fetch_uid(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError> {
        self.session()?.fetch_uid(uid, imap_readonly::MAX_FETCH_FILE).map_err(FetchError::from_imap)
    }
    fn fetch_summary(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError> {
        // Close the main connection first so providers with a per-account
        // concurrent-connection limit do not throttle the prefix fetch.
        if let Some(existing) = self.session.take() {
            let _ = existing.logout();
        }
        let account = self.account.clone();
        let mut summary = open_imap_session(&account)?;
        let result = summary.fetch_prefix(uid, 128 * 1024).map_err(FetchError::from_imap);
        let _ = summary.raw_logout();
        result
    }
    fn reset(&mut self) {
        if let Some(existing) = self.session.take() {
            let _ = existing.logout();
        }
    }
    fn logout(&mut self) {
        // Logout is best-effort and never changes durability or reports content.
        if let Some(existing) = self.session.take() {
            let _ = existing.logout();
        }
    }
}

impl MailboxTransport for ImapTransport {
    fn open(&self, account: &Account) -> std::result::Result<Box<dyn MailboxSessionT>, FetchError> {
        let session = open_imap_session(account)?;
        let uidvalidity = session.uidvalidity();
        Ok(Box::new(ImapMailbox { session: Some(session), account: account.clone(), uidvalidity }))
    }
}

fn now_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name=? AND sql IS NOT NULL",
        [table], |_| Ok(()),
    ).optional().ok().flatten().is_some()
}

pub(crate) fn ensure_schema(store: &EventStore) -> Result<()> {
    store.verify().map_err(|_| Error::Archive)?;
    let db = store.write_connection().map_err(|_| Error::Archive)?;
    store.verify_connection(&db).map_err(|_| Error::Archive)?;
    let tx = db.unchecked_transaction().map_err(|_| Error::Archive)?;
    tx.execute_batch(SCHEMA).map_err(|_| Error::Archive)?;
    tx.commit().map_err(|_| Error::Archive)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountSyncStats {
    pub account_id: String,
    pub searched: usize,
    pub created: usize,
    pub revised: usize,
    pub unchanged: usize,
    pub last_committed_uid: u32,
    pub uidvalidity: u32,
    pub pending_errors: i64,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub accounts: Vec<AccountSyncStats>,
}

fn safe_import_error(error: eml_import::ImportError) -> &'static str {
    match error {
        eml_import::ImportError::Format => "email_message_format_invalid",
        eml_import::ImportError::Truncated => "email_body_truncated",
        eml_import::ImportError::Account => "email_message_account_mismatch",
        eml_import::ImportError::Identity => "email_message_identity_invalid",
        eml_import::ImportError::Date => "email_message_date_invalid",
        eml_import::ImportError::Source => "email_message_unavailable",
        eml_import::ImportError::Archive => "email_archive_unavailable",
        eml_import::ImportError::Confirmation => "email_message_confirmation_invalid",
        eml_import::ImportError::Apply => "email_message_apply_failed",
    }
}

fn error_code_from_event(error: EventError) -> &'static str {
    match error {
        EventError::Conflict => "email_message_conflict",
        EventError::SourceCheckpointConflict => "email_sync_cursor_conflict",
        EventError::BadRequest(_) => "email_message_invalid",
        _ => "email_archive_storage_error",
    }
}

fn set_status(
    store: &EventStore,
    account: &Account,
    key: &str,
    uidvalidity: u32,
    last_uid: u32,
    now: i64,
    result: &str,
    error_code: Option<&str>,
    next_retry_at: Option<i64>,
) -> Result<()> {
    let db = store.write_connection().map_err(|_| Error::Archive)?;
    let tx = db.unchecked_transaction().map_err(|_| Error::Archive)?;
    let pending: i64 = tx.query_row(
        "SELECT count(*) FROM native_email_sync_errors_v1
         WHERE source_key=? AND uidvalidity=? AND resolved=0",
        (key, uidvalidity),
        |r| r.get(0),
    ).map_err(|_| Error::Archive)?;
    tx.execute(
        "INSERT INTO native_email_sync_status_v1
         (source_key,account_id,host,mailbox,uidvalidity,last_committed_uid,last_sync_at,
          last_result,last_error_code,pending_error_count,next_retry_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(source_key) DO UPDATE SET
           account_id=excluded.account_id, host=excluded.host, mailbox=excluded.mailbox,
           uidvalidity=excluded.uidvalidity, last_committed_uid=excluded.last_committed_uid,
           last_sync_at=excluded.last_sync_at, last_result=excluded.last_result,
           last_error_code=excluded.last_error_code, pending_error_count=excluded.pending_error_count,
           next_retry_at=excluded.next_retry_at",
        (key, &account.email, &account.host, &account.mailbox, uidvalidity, last_uid, now,
         result, error_code, pending, next_retry_at),
    ).map_err(|_| Error::Archive)?;
    tx.commit().map_err(|_| Error::Archive)?;
    Ok(())
}

struct ErrorRow {
    uid: u32,
    retry_at: i64,
    code: String,
    attempts: i64,
}

fn pending_error(store: &EventStore, key: &str, uidvalidity: u32) -> Result<Option<ErrorRow>> {
    let db = store.read_connection().map_err(|_| Error::Archive)?;
    if !table_exists(&db, "native_email_sync_errors_v1") {
        return Ok(None);
    }
    db.query_row(
        "SELECT uid,retry_at,error_code,attempts FROM native_email_sync_errors_v1
         WHERE source_key=? AND uidvalidity=? AND resolved=0 ORDER BY uid LIMIT 1",
        (key, uidvalidity),
        |r| Ok(ErrorRow { uid: r.get(0)?, retry_at: r.get(1)?, code: r.get(2)?, attempts: r.get(3)? }),
    ).optional().map_err(|_| Error::Archive)
}

fn record_error(
    store: &EventStore,
    key: &str,
    account_id: &str,
    uidvalidity: u32,
    uid: u32,
    code: &str,
    now: i64,
    base_retry: i64,
) -> Result<i64> {
    let db = store.write_connection().map_err(|_| Error::Archive)?;
    let tx = db.unchecked_transaction().map_err(|_| Error::Archive)?;
    let previous: Option<i64> = tx.query_row(
        "SELECT attempts FROM native_email_sync_errors_v1
         WHERE source_key=? AND uidvalidity=? AND uid=?",
        (key, uidvalidity, uid),
        |r| r.get(0),
    ).optional().map_err(|_| Error::Archive)?;
    let attempts = previous.unwrap_or(0).saturating_add(1);
    let factor = attempts.clamp(1, 8);
    let retry_at = now.saturating_add(base_retry.max(1).saturating_mul(factor));
    tx.execute(
        "INSERT INTO native_email_sync_errors_v1
         (source_key,account_id,uidvalidity,uid,error_code,attempts,first_failed_at,last_failed_at,
          retry_at,resolved)
         VALUES(?,?,?,?,?,?,?,?,?,0)
         ON CONFLICT(source_key,uidvalidity,uid) DO UPDATE SET
           account_id=excluded.account_id, error_code=excluded.error_code,
           attempts=excluded.attempts, last_failed_at=excluded.last_failed_at,
           retry_at=excluded.retry_at, resolved=0",
        (key, account_id, uidvalidity, uid, code, attempts, now, now, retry_at),
    ).map_err(|_| Error::Archive)?;
    tx.commit().map_err(|_| Error::Archive)?;
    Ok(retry_at)
}

fn stored_cursor(store: &EventStore, key: &str) -> Result<Option<(u32, u32)>> {
    let db = store.read_connection().map_err(|_| Error::Archive)?;
    if !table_exists(&db, "native_email_sync_progress_v1") {
        return Ok(None);
    }
    db.query_row(
        "SELECT uidvalidity,last_committed_uid FROM native_email_sync_progress_v1 WHERE source_key=?",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(|_| Error::Archive)
}

fn adopt_previous_cursor(store: &EventStore, account: &Account, key: &str)
    -> Result<Option<(u32, u32)>>
{
    let db = store.write_connection().map_err(|_| Error::Archive)?;
    let tx = db.unchecked_transaction().map_err(|_| Error::Archive)?;
    let existing: Option<(String, u32, u32)> = tx.query_row(
        "SELECT p.source_key,p.uidvalidity,p.last_committed_uid
         FROM native_email_sync_progress_v1 p
         JOIN native_email_sync_status_v1 s ON s.source_key=p.source_key
         WHERE p.account_id=? AND s.host=? AND s.mailbox=?
         ORDER BY COALESCE(s.last_sync_at,0) DESC, p.updated_at DESC LIMIT 1",
        (&account.email, &account.host, &account.mailbox),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(|_| Error::Archive)?;
    let Some((_old_key, epoch, uid)) = existing else { return Ok(None); };
    tx.execute(
        "INSERT INTO native_email_sync_progress_v1
         (source_key,account_id,uidvalidity,last_committed_uid,updated_at)
         VALUES(?,?,?,?,CAST(strftime('%s','now') AS INTEGER))
         ON CONFLICT(source_key) DO NOTHING",
        (key, &account.email, epoch, uid),
    ).map_err(|_| Error::Archive)?;
    tx.commit().map_err(|_| Error::Archive)?;
    Ok(Some((epoch, uid)))
}

pub(crate) fn sync_once_with(
    store: &EventStore,
    accounts: &[Account],
    transport: &dyn MailboxTransport,
    now: i64,
    base_retry: i64,
    max_batch: usize,
) -> Result<SyncReport> {
    ensure_schema(store)?;
    let max_batch = max_batch.clamp(1, MAX_BATCH);
    let mut all = Vec::with_capacity(accounts.len());
    for account in accounts {
        let key = source_key(account);
        let stored = match stored_cursor(store, &key)? {
            Some(value) => Some(value),
            None => adopt_previous_cursor(store, account, &key)?,
        };
        let stored_epoch = stored.map(|(epoch, _)| epoch).unwrap_or(0);
        let stored_uid = stored.map(|(_, uid)| uid).unwrap_or(0);
        let mut session = match transport.open(account) {
            Ok(session) => session,
            Err(error) => {
                let code = error.code();
                set_status(store, account, &key, stored_epoch, stored_uid, now, "error",
                    Some(code), None)?;
                all.push(AccountSyncStats {
                    account_id: account.email.clone(), searched: 0, created: 0, revised: 0,
                    unchanged: 0, last_committed_uid: stored_uid, uidvalidity: stored_epoch,
                    pending_errors: count_pending(store, &key, stored_epoch)?,
                    error_code: Some(code.to_owned()),
                });
                continue;
            }
        };
        let epoch = session.uidvalidity();
        let mut cursor = if stored_epoch == epoch { stored_uid } else { 0 };
        let pending = pending_error(store, &key, epoch)?;
        if let Some(error) = pending.as_ref().filter(|row| row.retry_at > now) {
            set_status(store, account, &key, epoch, cursor, now, "retry_wait",
                Some(&error.code), Some(error.retry_at))?;
            session.logout();
            all.push(AccountSyncStats {
                account_id: account.email.clone(), searched: 0, created: 0, revised: 0,
                unchanged: 0, last_committed_uid: cursor, uidvalidity: epoch,
                pending_errors: count_pending(store, &key, epoch)?,
                error_code: Some(error.code.clone()),
            });
            continue;
        }
        let uids = match session.search_after(cursor, max_batch) {
            Ok(uids) => uids,
            Err(error) => {
                let code = error.code();
                session.reset();
                set_status(store, account, &key, epoch, cursor, now, "error", Some(code), None)?;
                session.logout();
                all.push(AccountSyncStats {
                    account_id: account.email.clone(), searched: 0, created: 0, revised: 0,
                    unchanged: 0, last_committed_uid: cursor, uidvalidity: epoch,
                    pending_errors: count_pending(store, &key, epoch)?,
                    error_code: Some(code.to_owned()),
                });
                continue;
            }
        };
        if let Some(error) = pending.as_ref() {
            // Never advance the cursor past an unresolved UID. If the server no
            // longer lists it, keep the account blocked rather than skipping it.
            if uids.first().is_some_and(|uid| *uid > error.uid) {
                set_status(store, account, &key, epoch, cursor, now, "retry_blocked",
                    Some(&error.code), Some(error.retry_at))?;
                session.logout();
                all.push(AccountSyncStats {
                    account_id: account.email.clone(), searched: 0, created: 0, revised: 0,
                    unchanged: 0, last_committed_uid: cursor, uidvalidity: epoch,
                    pending_errors: count_pending(store, &key, epoch)?,
                    error_code: Some(error.code.clone()),
                });
                continue;
            }
        }
        let mut searched = 0usize;
        let mut created = 0usize;
        let mut revised = 0usize;
        let mut unchanged = 0usize;
        let mut last_error_code: Option<String> = None;
        let mut next_retry: Option<i64> = None;
        let scope = AccountScope { platform: "email".into(), account_id: account.email.clone() };

        for uid in uids {
            if uid <= cursor { continue; }
            searched += 1;
            let raw: Option<Zeroizing<Vec<u8>>>;
            let (message, warning_code) = match session.fetch_uid(uid) {
                Ok(bytes) => {
                    let decoded = eml_import::decode_live(bytes.as_slice(), &account.email);
                    match decoded {
                        Ok(message) => {
                            raw = Some(bytes);
                            (message, None)
                        }
                        Err(error @ (eml_import::ImportError::Truncated
                            | eml_import::ImportError::Format
                            | eml_import::ImportError::Account)) => {
                            let code = if matches!(error, eml_import::ImportError::Account) {
                                "email_message_account_mismatch"
                            } else {
                                "email_body_truncated"
                            };
                            match eml_import::decode_live_summary(
                                bytes.as_slice(), &account.email, code, true)
                            {
                                Some(message) => {
                                    raw = Some(bytes);
                                    (message, Some(code))
                                }
                                None => {
                                    let code = safe_import_error(error);
                                    next_retry = Some(record_error(
                                        store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                                    last_error_code = Some(code.to_owned());
                                    break;
                                }
                            }
                        }
                        Err(error) => {
                            let code = safe_import_error(error);
                            next_retry = Some(record_error(
                                store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                            last_error_code = Some(code.to_owned());
                            break;
                        }
                    }
                }
                Err(error @ (FetchError::TooLarge | FetchError::Truncated)) => {
                    let code = error.code();
                    match session.fetch_summary(uid) {
                        Ok(prefix) => match eml_import::decode_live_summary(
                            prefix.as_slice(), &account.email, code, true)
                        {
                            Some(message) => {
                                raw = Some(prefix);
                                (message, Some(code))
                            }
                            None => {
                                let fallback = if error == FetchError::TooLarge {
                                    "email_body_too_large"
                                } else {
                                    "email_body_truncated"
                                };
                                next_retry = Some(record_error(
                                    store, &key, &account.email, epoch, uid, fallback, now, base_retry)?);
                                last_error_code = Some(fallback.to_owned());
                                break;
                            }
                        },
                        Err(_) => {
                            let code = error.code();
                            next_retry = Some(record_error(
                                store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                            last_error_code = Some(code.to_owned());
                            break;
                        }
                    }
                }
                Err(FetchError::Missing) => {
                    let advance = EmailAdvance {
                        source_key: key.clone(),
                        account_id: account.email.clone(),
                        uidvalidity: epoch,
                        previous_uid: cursor,
                        uid,
                        warning_code: Some("email_message_missing"),
                    };
                    match store.advance_email_live(&scope, &advance) {
                        Ok(()) => {
                            cursor = uid;
                            continue;
                        }
                        Err(error) => {
                            let code = error_code_from_event(error);
                            next_retry = Some(record_error(
                                store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                            last_error_code = Some(code.to_owned());
                            break;
                        }
                    }
                }
                Err(error) => {
                    if error == FetchError::Protocol {
                        match session.fetch_summary(uid) {
                            Ok(prefix) => match eml_import::decode_live_summary(
                                prefix.as_slice(), &account.email, "email_body_truncated", true)
                            {
                                Some(message) => {
                                    raw = Some(prefix);
                                    (message, Some("email_body_truncated"))
                                }
                                None => {
                                    let advance = EmailAdvance {
                                        source_key: key.clone(),
                                        account_id: account.email.clone(),
                                        uidvalidity: epoch,
                                        previous_uid: cursor,
                                        uid,
                                        warning_code: Some("email_body_truncated"),
                                    };
                                    match store.advance_email_live(&scope, &advance) {
                                        Ok(()) => {
                                            cursor = uid;
                                            continue;
                                        }
                                        Err(event_error) => {
                                            let code = error_code_from_event(event_error);
                                            next_retry = Some(record_error(
                                                store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                                            last_error_code = Some(code.to_owned());
                                            break;
                                        }
                                    }
                                }
                            },
                            Err(FetchError::Missing) => {
                                let advance = EmailAdvance {
                                    source_key: key.clone(),
                                    account_id: account.email.clone(),
                                    uidvalidity: epoch,
                                    previous_uid: cursor,
                                    uid,
                                    warning_code: Some("email_message_missing"),
                                };
                                match store.advance_email_live(&scope, &advance) {
                                    Ok(()) => {
                                        cursor = uid;
                                        continue;
                                    }
                                    Err(event_error) => {
                                        let code = error_code_from_event(event_error);
                                        next_retry = Some(record_error(
                                            store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                                        last_error_code = Some(code.to_owned());
                                        break;
                                    }
                                }
                            }
                            Err(_) => {
                                let code = error.code();
                                next_retry = Some(record_error(
                                    store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                                last_error_code = Some(code.to_owned());
                                break;
                            }
                        }
                    } else {
                    let code = error.code();
                    if error != FetchError::TooLarge && error != FetchError::Truncated {
                        session.reset();
                    }
                    next_retry = Some(record_error(store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                    last_error_code = Some(code.to_owned());
                    break;
                    }
                }
            };
            let raw = raw.expect("directly decoded messages always retain raw bytes");
            let raw_hash = hex::encode(Sha256::digest(raw.as_slice()));
            let idempotency_key = digest(&(
                "hub-email-live-message-v1",
                store.archive_id(),
                &key,
                epoch,
                uid,
                raw_hash,
            ));
            let request = IngestRequest { idempotency_key, messages: vec![message] };
            if !request.matches_account(&scope) {
                let code = "email_message_account_mismatch";
                next_retry = Some(record_error(store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                last_error_code = Some(code.to_owned());
                break;
            }
            if request.validate(eml_import::PRODUCER).is_err() {
                let code = "email_message_invalid";
                next_retry = Some(record_error(store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                last_error_code = Some(code.to_owned());
                break;
            }
            let advance = EmailAdvance {
                source_key: key.clone(),
                account_id: account.email.clone(),
                uidvalidity: epoch,
                previous_uid: cursor,
                uid,
                warning_code,
            };
            match store.import_email_live(request, &scope, &advance) {
                Ok(receipt) => {
                    created += receipt.created;
                    revised += receipt.revised;
                    unchanged += receipt.unchanged;
                    cursor = uid;
                }
                Err(error) => {
                    let code = error_code_from_event(error);
                    next_retry = Some(record_error(store, &key, &account.email, epoch, uid, code, now, base_retry)?);
                    last_error_code = Some(code.to_owned());
                    break;
                }
            }
        }
        let result = if last_error_code.is_some() { "partial" } else { "ok" };
        set_status(store, account, &key, epoch, cursor, now, result,
            last_error_code.as_deref(), next_retry)?;
        session.logout();
        all.push(AccountSyncStats {
            account_id: account.email.clone(),
            searched,
            created,
            revised,
            unchanged,
            last_committed_uid: cursor,
            uidvalidity: epoch,
            pending_errors: count_pending(store, &key, epoch)?,
            error_code: last_error_code,
        });
    }
    Ok(SyncReport { accounts: all })
}

fn count_pending(store: &EventStore, key: &str, uidvalidity: u32) -> Result<i64> {
    let db = store.read_connection().map_err(|_| Error::Archive)?;
    if !table_exists(&db, "native_email_sync_errors_v1") {
        return Ok(0);
    }
    db.query_row(
        "SELECT count(*) FROM native_email_sync_errors_v1
         WHERE source_key=? AND uidvalidity=? AND resolved=0",
        (key, uidvalidity), |r| r.get(0),
    ).map_err(|_| Error::Archive)
}

pub fn sync_once(store: &EventStore, config_path: &Path) -> Result<SyncReport> {
    let accounts = load_accounts(config_path)?;
    sync_once_with(store, &accounts, &ImapTransport, now_seconds(), DEFAULT_RETRY_SECONDS, MAX_BATCH)
}

pub fn run_background_sync(
    config_path: PathBuf,
    live_dir: PathBuf,
    store: EventStore,
    interval: Duration,
) {
    let base = live_dir.parent().unwrap_or(&live_dir).to_path_buf();
    loop {
        if let Ok(_guard) = crate::mcp_sync::acquire_platform_lock(&base, "email") {
            match sync_once(&store, &config_path) {
                Ok(report) => {
                    let works = report.accounts.iter().try_fold(0usize, |sum, a| {
                        sum.checked_add(a.created + a.revised + a.unchanged)
                    });
                    if works.unwrap_or(0) > 0 || report.accounts.iter().any(|a| a.error_code.is_some()) {
                        eprintln!("email-local-sync: accounts={} changed={} errors={}",
                            report.accounts.len(), works.unwrap_or(0),
                            report.accounts.iter().filter(|a| a.error_code.is_some()).count());
                    }
                }
                Err(error) => eprintln!("email-local-sync warning: {}", error),
            }
        }
        std::thread::sleep(interval);
    }
}

/// Safe status row for MCP clients. No host names beyond the configured label,
/// no credentials and no message content.
pub(crate) fn status_for_account(db: &Connection, account_id: &str) -> Option<serde_json::Value> {
    if !table_exists(db, "native_email_sync_status_v1") {
        return None;
    }
    db.query_row(
        "SELECT account_id,host,mailbox,uidvalidity,last_committed_uid,last_sync_at,
                last_result,last_error_code,pending_error_count,next_retry_at
         FROM native_email_sync_status_v1 WHERE account_id=? ORDER BY last_sync_at DESC LIMIT 1",
        [account_id],
        |r| Ok(serde_json::json!({
            "configured": true,
            "account_id": r.get::<_, String>(0)?,
            "host": r.get::<_, String>(1)?,
            "mailbox": r.get::<_, String>(2)?,
            "uidvalidity": r.get::<_, u32>(3)?,
            "last_committed_uid": r.get::<_, u32>(4)?,
            "last_sync_at": r.get::<_, Option<i64>>(5)?,
            "state": r.get::<_, String>(6)?,
            "error_code": r.get::<_, Option<String>>(7)?,
            "pending_errors": r.get::<_, i64>(8)?,
            "next_retry_at": r.get::<_, Option<i64>>(9)?,
        })),
    ).optional().ok().flatten()
}

/// Sync errors are safe codes only; this is exposed for diagnostics and tests.
pub(crate) fn pending_errors_for_account(db: &Connection, account_id: &str) -> Vec<(u32, String, i64)> {
    if !table_exists(db, "native_email_sync_errors_v1") {
        return Vec::new();
    }
    let Ok(mut stmt) = db.prepare(
        "SELECT uid,error_code,retry_at FROM native_email_sync_errors_v1
         WHERE account_id=? AND resolved=0 ORDER BY uid LIMIT 100",
    ) else { return Vec::new(); };
    stmt.query_map([account_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|rows| rows.flatten().collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct MockState {
        epoch: u32,
        uids: Vec<u32>,
        bodies: std::collections::HashMap<u32, std::result::Result<Vec<u8>, FetchError>>,
        summaries: std::collections::HashMap<u32, std::result::Result<Vec<u8>, FetchError>>,
        open_error: Option<FetchError>,
        fetched: Arc<Mutex<Vec<u32>>>,
    }

    struct MockTransport(Arc<Mutex<MockState>>);
    struct MockSession {
        epoch: u32,
        uids: Vec<u32>,
        bodies: std::collections::HashMap<u32, std::result::Result<Vec<u8>, FetchError>>,
        summaries: std::collections::HashMap<u32, std::result::Result<Vec<u8>, FetchError>>,
        fetched: Arc<Mutex<Vec<u32>>>,
    }

    impl MailboxTransport for MockTransport {
        fn open(&self, _account: &Account) -> std::result::Result<Box<dyn MailboxSessionT>, FetchError> {
            let state = self.0.lock().unwrap().clone();
            if let Some(error) = state.open_error { return Err(error); }
            Ok(Box::new(MockSession {
                epoch: state.epoch,
                uids: state.uids,
                bodies: state.bodies,
                summaries: state.summaries,
                fetched: state.fetched,
            }))
        }
    }

    impl MailboxSessionT for MockSession {
        fn uidvalidity(&self) -> u32 { self.epoch }
        fn search_after(&mut self, after: u32, limit: usize) -> std::result::Result<Vec<u32>, FetchError> {
            Ok(self.uids.iter().copied().filter(|uid| *uid > after).take(limit).collect())
        }
        fn fetch_uid(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError> {
            self.fetched.lock().unwrap().push(uid);
            match self.bodies.get(&uid).cloned().unwrap_or(Err(FetchError::Protocol)) {
                Ok(bytes) => Ok(Zeroizing::new(bytes)),
                Err(error) => Err(error),
            }
        }
        fn fetch_summary(&mut self, uid: u32) -> std::result::Result<Zeroizing<Vec<u8>>, FetchError> {
            match self.summaries.get(&uid).cloned().unwrap_or(Err(FetchError::Protocol)) {
                Ok(bytes) => Ok(Zeroizing::new(bytes)),
                Err(error) => Err(error),
            }
        }
        fn logout(&mut self) {}
    }

    fn account() -> Account {
        Account {
            email: "owner@example.test".into(),
            host: "imap.example.test".into(),
            endpoint: Endpoint::Static("127.0.0.1:993".parse().unwrap()),
            ca_der: PathBuf::from("ca.der"),
            ca_sha256: "11".repeat(32),
            leaf_sha256: "22".repeat(32),
            mailbox: "INBOX".into(),
            password: Zeroizing::new("synthetic-secret".into()),
        }
    }

    fn message(account: &str, id: &str, body: &str) -> Vec<u8> {
        format!(
            "From: peer@example.test\r\nTo: {account}\r\nDate: Mon, 16 Dec 2024 12:00:00 +0000\r\n\
             Message-ID: <{id}@example.test>\r\nSubject: subject {id}\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{body}\r\n"
        ).into_bytes()
    }

    fn transport(shared: &Arc<Mutex<MockState>>) -> MockTransport {
        MockTransport(shared.clone())
    }

    fn fixture(epoch: u32, uids: &[u32]) -> (Arc<Mutex<MockState>>, tempfile::TempDir, EventStore) {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        fs::create_dir(&live).unwrap();
        let store = EventStore::init(&live).unwrap();
        let mut bodies = std::collections::HashMap::new();
        for uid in uids {
            bodies.insert(*uid, Ok(message("owner@example.test", &format!("m{uid}"), &format!("body {uid}"))));
        }
        let state = Arc::new(Mutex::new(MockState {
            epoch, uids: uids.to_vec(), bodies, summaries: std::collections::HashMap::new(), open_error: None,
            fetched: Arc::new(Mutex::new(Vec::new())),
        }));
        (state, dir, store)
    }

    fn progress(store: &EventStore, email: &str) -> Option<(u32, u32)> {
        let db = store.read_connection().unwrap();
        db.query_row(
            "SELECT uidvalidity,last_committed_uid FROM native_email_sync_progress_v1 WHERE account_id=?",
            [email], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().unwrap()
    }

    fn errors(store: &EventStore, email: &str) -> Vec<(u32, String, i64, i64)> {
        let db = store.read_connection().unwrap();
        let mut stmt = db.prepare(
            "SELECT uid,error_code,retry_at,resolved FROM native_email_sync_errors_v1
             WHERE account_id=? ORDER BY uid",
        ).unwrap();
        stmt.query_map([email], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap().map(|r| r.unwrap()).collect()
    }

    fn warnings(store: &EventStore, email: &str) -> Vec<(u32, String)> {
        let db = store.read_connection().unwrap();
        let mut stmt = db.prepare(
            "SELECT uid,error_code FROM native_email_sync_warnings_v1
             WHERE account_id=? ORDER BY uid",
        ).unwrap();
        stmt.query_map([email], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap().map(|r| r.unwrap()).collect()
    }

    #[test]
    fn multi_uid_sync_commits_each_message_with_cursor_and_is_idempotent() {
        let (shared, _dir, store) = fixture(77, &[5, 6, 7]);
        let accounts = [account()];
        let report = sync_once_with(&store, &accounts, &transport(&shared), 1000, 60, 10).unwrap();
        let a = &report.accounts[0];
        assert_eq!((a.created, a.revised, a.unchanged), (3, 0, 0));
        assert_eq!(a.last_committed_uid, 7);
        assert_eq!(a.uidvalidity, 77);
        assert_eq!(progress(&store, &accounts[0].email), Some((77, 7)));
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 3);
        let second = sync_once_with(&store, &accounts, &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(second.accounts[0].created, 0);
        assert_eq!(second.accounts[0].last_committed_uid, 7);
        assert_eq!(shared.lock().unwrap().fetched.lock().unwrap().len(), 3);
    }

    #[test]
    fn failed_body_records_safe_error_keeps_prior_success_and_retries_without_skipping() {
        let (shared, _dir, store) = fixture(77, &[5, 6, 7]);
        {
            let mut state = shared.lock().unwrap();
            state.bodies.insert(6, Err(FetchError::Truncated));
        }
        let accounts = [account()];
        let first = sync_once_with(&store, &accounts, &transport(&shared), 1000, 60, 10).unwrap();
        assert_eq!(first.accounts[0].created, 1);
        assert_eq!(first.accounts[0].last_committed_uid, 5);
        assert_eq!(first.accounts[0].pending_errors, 1);
        assert_eq!(first.accounts[0].error_code.as_deref(), Some("email_body_truncated"));
        assert_eq!(errors(&store, &accounts[0].email), vec![(6, "email_body_truncated".into(), 1060, 0)]);
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1, "successful UID 5 must remain committed");

        let early = sync_once_with(&store, &accounts, &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(early.accounts[0].created, 0);
        assert_eq!(early.accounts[0].last_committed_uid, 5);
        assert_eq!(early.accounts[0].error_code.as_deref(), Some("email_body_truncated"));
        assert_eq!(shared.lock().unwrap().fetched.lock().unwrap().len(), 2,
            "UID 7 must not be fetched before UID 6 is resolved");

        shared.lock().unwrap().bodies.insert(6, Ok(message("owner@example.test", "m6", "body 6")));
        let retried = sync_once_with(&store, &accounts, &transport(&shared), 1060, 60, 10).unwrap();
        assert_eq!(retried.accounts[0].created, 2);
        assert_eq!(retried.accounts[0].last_committed_uid, 7);
        assert_eq!(retried.accounts[0].pending_errors, 0);
        assert_eq!(errors(&store, &accounts[0].email), vec![(6, "email_body_truncated".into(), 1060, 1)]);
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn timeout_and_invalid_eml_create_retryable_error_rows_and_do_not_commit_cursor() {
        let (shared, _dir, store) = fixture(10, &[1]);
        shared.lock().unwrap().bodies.insert(1, Err(FetchError::Timeout));
        let accounts = [account()];
        let report = sync_once_with(&store, &accounts, &transport(&shared), 500, 30, 10).unwrap();
        assert_eq!(report.accounts[0].created, 0);
        assert_eq!(report.accounts[0].error_code.as_deref(), Some("email_body_timeout"));
        assert_eq!(progress(&store, &accounts[0].email), None);
        assert_eq!(errors(&store, &accounts[0].email), vec![(1, "email_body_timeout".into(), 530, 0)]);

        let (shared2, _dir2, store2) = fixture(10, &[1]);
        shared2.lock().unwrap().bodies.insert(1, Ok(b"not an email".to_vec()));
        let report2 = sync_once_with(&store2, &accounts, &transport(&shared2), 500, 30, 10).unwrap();
        assert_eq!(report2.accounts[0].error_code.as_deref(), Some("email_message_format_invalid"));
        assert_eq!(errors(&store2, &accounts[0].email), vec![(1, "email_message_format_invalid".into(), 530, 0)]);
        assert_eq!(progress(&store2, &accounts[0].email), None);
    }

    #[test]
    fn uidvalidity_change_starts_new_epoch_without_losing_old_messages() {
        let (shared, _dir, store) = fixture(100, &[1]);
        let accounts = [account()];
        sync_once_with(&store, &accounts, &transport(&shared), 1000, 60, 10).unwrap();
        assert_eq!(progress(&store, &accounts[0].email), Some((100, 1)));

        {
            let mut state = shared.lock().unwrap();
            state.epoch = 101;
            state.bodies.insert(1, Ok(message("owner@example.test", "new-epoch", "fresh body")));
        }
        let report = sync_once_with(&store, &accounts, &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(report.accounts[0].created, 1);
        assert_eq!(progress(&store, &accounts[0].email), Some((101, 1)));
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn open_failure_reports_safe_status_without_secret_leak() {
        let (shared, _dir, store) = fixture(20, &[1]);
        shared.lock().unwrap().open_error = Some(FetchError::Authentication);
        let accounts = [account()];
        let report = sync_once_with(&store, &accounts, &transport(&shared), 100, 60, 10).unwrap();
        assert_eq!(report.accounts[0].error_code.as_deref(), Some("email_authentication_failed"));
        let text = serde_json::to_string(&report).unwrap();
        assert!(!text.contains("synthetic-secret"));
        let db = store.read_connection().unwrap();
        let status = status_for_account(&db, &accounts[0].email).unwrap();
        let text = status.to_string();
        assert!(text.contains("email_authentication_failed"));
        assert!(!text.contains("synthetic-secret"));
    }

    #[test]
    fn config_redacts_passwords_and_rejects_invalid_or_oauth2_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.der");
        fs::write(&ca, b"ca").unwrap();
        let config = serde_json::json!({
            "version": 1,
            "accounts": [{
                "email": "owner@example.test",
                "host": "imap.example.test",
                "endpoint": "127.0.0.1:993",
                "ca_der": ca.to_string_lossy(),
                "leaf_sha256": "ab".repeat(32),
                "mailbox": "INBOX",
                "password": "synthetic-secret-value"
            }]
        });
        let path = dir.path().join("email.json");
        fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let accounts = load_accounts(&path).unwrap();
        assert_eq!(accounts.len(), 1);
        let debug = format!("{:?}", accounts[0]);
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("synthetic-secret-value"));
        assert!(!Error::Credentials.to_string().contains("synthetic-secret-value"));

        let mut bad = config.clone();
        bad["accounts"][0]["unknown"] = serde_json::json!(true);
        let bad_path = dir.path().join("bad.json");
        fs::write(&bad_path, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(matches!(load_accounts(&bad_path), Err(Error::Config)));

        let secret = "synthetic-secret-value";
        assert!(parse_credentials_payload(br#"{"auth":"oauth2","access_token":"synthetic-secret-value"}"#).is_err());
        assert!(parse_credentials_payload(b"{\"auth\":\"password\",\"password\":\"synthetic-secret-value\"}").is_ok());
        let error = format!("{:?}", Error::Credentials);
        assert!(!error.contains(secret));
    }

    #[test]
    fn oversized_and_truncated_messages_commit_bounded_summaries_and_advance_cursor() {
        let (shared, _dir, store) = fixture(77, &[10, 11, 12, 13]);
        {
            let mut state = shared.lock().unwrap();
            state.bodies.insert(11, Err(FetchError::TooLarge));
            state.summaries.insert(11, Ok(message(
                "owner@example.test", "big", "bounded body preview")));
            state.bodies.insert(12, Ok(message(
                "owner@example.test", "long", &"x".repeat(eml_import::MAX_LIVE_BODY + 1))));
        }
        let accounts = [account()];
        let first = sync_once_with(&store, &accounts, &transport(&shared), 1000, 60, 10).unwrap();
        assert_eq!(first.accounts[0].created, 4);
        assert_eq!(first.accounts[0].last_committed_uid, 13);
        assert_eq!(first.accounts[0].pending_errors, 0);
        assert_eq!(first.accounts[0].error_code, None);
        assert_eq!(progress(&store, &accounts[0].email), Some((77, 13)));
        assert_eq!(warnings(&store, &accounts[0].email), vec![
            (11, "email_body_too_large".into()),
            (12, "email_body_truncated".into()),
        ]);
        assert!(errors(&store, &accounts[0].email).is_empty());
        let db = store.read_connection().unwrap();
        let (text, title): (String, String) = db.query_row(
            "SELECT m.text,o.title FROM messages m JOIN native_owners o
             ON o.platform=m.platform AND o.account_id=m.account_id AND o.message_id=m.id
             WHERE m.platform='email' AND o.title='subject big'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert!(title.contains("subject big"));
        for field in ["From: ", "To: ", "Subject: ", "Date: ", "Message-ID: "] {
            assert!(text.contains(field), "missing header {field}");
        }
        assert!(text.contains("bounded body preview"));
        assert!(text.len() <= 16 * 1024);
        let truncated: String = db.query_row(
            "SELECT m.text FROM messages m JOIN native_owners o
             ON o.platform=m.platform AND o.account_id=m.account_id AND o.message_id=m.id
             WHERE m.platform='email' AND o.title='subject long'",
            [], |r| r.get(0),
        ).unwrap();
        assert!(truncated.contains("email_body_truncated"));
        assert!(truncated.len() <= 16 * 1024);
        drop(db);

        let rerun = sync_once_with(&store, &accounts, &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(rerun.accounts[0].created, 0);
        assert_eq!(rerun.accounts[0].last_committed_uid, 13);
        assert_eq!(shared.lock().unwrap().fetched.lock().unwrap().len(), 4);
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 4);
    }

    #[test]
    fn live_summary_bounds_an_over_8mib_raw_message() {
        let raw = {
            let mut value = b"From: peer@example.test\r\nTo: owner@example.test\r\n\
Date: Mon, 16 Dec 2024 12:00:00 +0000\r\nMessage-ID: <huge@example.test>\r\n\
X-TXN_ID: provider-underscore\r\nSubject: huge message\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n".to_vec();
            value.extend(vec![b'a'; eml_import::MAX_LIVE_FILE + 1]);
            value
        };
        assert!(matches!(
            eml_import::decode_live(&raw, "owner@example.test"),
            Err(eml_import::ImportError::Truncated)
        ));
        let summary = eml_import::decode_live_summary(
            &raw, "owner@example.test", "email_body_too_large", true).unwrap();
        assert_eq!(summary.account_id, "owner@example.test");
        let text = summary.text.unwrap();
        assert!(text.contains("Message-ID: <huge@example.test>"));
        assert!(text.len() <= 16 * 1024);
        assert!(eml_import::decode_live_summary(
            &raw, "other@example.test", "email_body_too_large", false).is_none());
        assert!(eml_import::decode_live_summary(
            &raw, "other@example.test", "email_body_too_large", true).is_some());
    }

    #[test]
    fn missing_uid_is_recorded_as_warning_and_does_not_block_later_messages() {
        let (shared, _dir, store) = fixture(77, &[1, 2, 3]);
        shared.lock().unwrap().bodies.insert(2, Err(FetchError::Missing));
        let accounts = [account()];
        let report = sync_once_with(&store, &accounts, &transport(&shared), 1000, 60, 10).unwrap();
        assert_eq!(report.accounts[0].created, 2);
        assert_eq!(report.accounts[0].last_committed_uid, 3);
        assert_eq!(report.accounts[0].pending_errors, 0);
        assert_eq!(report.accounts[0].error_code, None);
        assert_eq!(warnings(&store, &accounts[0].email),
            vec![(2, "email_message_missing".into())]);
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
        let rerun = sync_once_with(&store, &accounts, &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(rerun.accounts[0].created, 0);
        assert_eq!(shared.lock().unwrap().fetched.lock().unwrap().len(), 3);
    }

    #[test]
    fn endpoint_supports_auto_host_and_clash_fake_ip_resolution_only() {
        assert_eq!(
            Endpoint::parse("auto", "imap.example.test").unwrap(),
            Endpoint::Dynamic { host: "imap.example.test".into(), port: 993 },
        );
        assert_eq!(
            Endpoint::parse("imap.example.test:993", "imap.example.test").unwrap(),
            Endpoint::Dynamic { host: "imap.example.test".into(), port: 993 },
        );
        assert!(Endpoint::parse("evil.example.test:993", "imap.example.test").is_err());
        assert!(Endpoint::parse("auto:0", "imap.example.test").is_err());
        let fake: SocketAddr = "198.18.2.223:993".parse().unwrap();
        assert!(Endpoint::is_clash_fake_ip(&fake));
        assert!(!Endpoint::is_clash_fake_ip(&"127.0.0.1:993".parse().unwrap()));
        assert!(!Endpoint::is_clash_fake_ip(&"198.19.2.223:993".parse().unwrap()));
    }

    #[test]
    fn dynamic_endpoint_adopts_existing_cursor_without_refetching() {
        let (shared, _dir, store) = fixture(77, &[5, 6]);
        let old_account = account();
        sync_once_with(&store, &[old_account.clone()], &transport(&shared), 1000, 60, 10).unwrap();
        let new_account = Account {
            endpoint: Endpoint::Dynamic { host: "imap.example.test".into(), port: 993 },
            ..account()
        };
        assert_ne!(source_key(&old_account), source_key(&new_account));
        let report = sync_once_with(&store, &[new_account.clone()], &transport(&shared), 1001, 60, 10).unwrap();
        assert_eq!(report.accounts[0].searched, 0);
        assert_eq!(report.accounts[0].created, 0);
        assert_eq!(report.accounts[0].last_committed_uid, 6);
        assert_eq!(stored_cursor(&store, &source_key(&new_account)).unwrap(), Some((77, 6)));
        assert_eq!(shared.lock().unwrap().fetched.lock().unwrap().len(), 2);
        let count: i64 = store.read_connection().unwrap()
            .query_row("SELECT count(*) FROM messages WHERE platform='email'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
    }
}
