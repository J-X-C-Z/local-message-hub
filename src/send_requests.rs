//! Durable human-approved send requests. MCP can only prepare and inspect
//! status; approval happens through an exact-scope local desktop route.
use crate::{
    events::{EventError, EventStore},
    plugins::AccountScope,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const REQUEST_TTL: i64 = 86_400;
const CHALLENGE_TTL: i64 = 300;
const MAX_ROWS: i64 = 4096;
const MAX_PENDING_PER_ACCOUNT: i64 = 8;
const MAX_REQUEST_ID: usize = 80;
const MAX_BODY_CHARS: usize = 4000;
const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_AUDIT_ITEMS: i64 = 64;

const SCHEMA: &str = "
CREATE TABLE native_send_requests (
 request_id TEXT PRIMARY KEY NOT NULL,
 grant_id TEXT NOT NULL,
 platform TEXT NOT NULL CHECK(platform IN ('wechat','qq','wecom')),
 account_id TEXT NOT NULL,
 conversation_type TEXT NOT NULL CHECK(conversation_type IN ('private','group')),
 conversation_id TEXT NOT NULL,
 channel TEXT NOT NULL,
 body_digest BLOB NOT NULL CHECK(length(body_digest)=32),
 payload_digest BLOB NOT NULL CHECK(length(payload_digest)=32),
 body TEXT NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('pending','approved','rejected','delivered')),
 created_at INTEGER NOT NULL,
 expires_at INTEGER NOT NULL CHECK(expires_at>created_at),
 updated_at INTEGER NOT NULL,
 challenge_digest BLOB CHECK(challenge_digest IS NULL OR length(challenge_digest)=32),
 challenge_until INTEGER,
 decided_at INTEGER,
 delivered_at INTEGER,
 CHECK((challenge_digest IS NULL)=(challenge_until IS NULL)),
 CHECK(status='pending' OR challenge_digest IS NULL),
 CHECK(status='approved' OR decided_at IS NULL OR status IN ('approved','rejected','delivered')),
 CHECK(status='delivered' OR delivered_at IS NULL)
) WITHOUT ROWID;
CREATE INDEX native_send_request_review
 ON native_send_requests(platform,account_id,status,created_at DESC);
CREATE TABLE native_send_audit (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 request_id TEXT NOT NULL,
 action TEXT NOT NULL CHECK(action IN ('prepared','challenge_issued','approved','rejected','delivered')),
 status TEXT NOT NULL,
 actor TEXT NOT NULL,
 timestamp INTEGER NOT NULL
);
CREATE INDEX native_send_audit_request ON native_send_audit(request_id,id);
CREATE TRIGGER native_send_audit_no_update BEFORE UPDATE ON native_send_audit
 BEGIN SELECT RAISE(ABORT,'send audit is append-only'); END;
CREATE TRIGGER native_send_audit_no_delete BEFORE DELETE ON native_send_audit
 BEGIN SELECT RAISE(ABORT,'send audit is append-only'); END;
CREATE TRIGGER native_send_request_immutable BEFORE UPDATE OF
 grant_id,platform,account_id,conversation_type,conversation_id,channel,
 body_digest,payload_digest,body,created_at,expires_at ON native_send_requests
 WHEN old.grant_id IS NOT NEW.grant_id OR old.platform IS NOT NEW.platform
   OR old.account_id IS NOT NEW.account_id OR old.conversation_type IS NOT NEW.conversation_type
   OR old.conversation_id IS NOT NEW.conversation_id OR old.channel IS NOT NEW.channel
   OR old.body_digest IS NOT NEW.body_digest OR old.payload_digest IS NOT NEW.payload_digest
   OR old.body IS NOT NEW.body OR old.created_at IS NOT NEW.created_at
   OR old.expires_at IS NOT NEW.expires_at
 BEGIN SELECT RAISE(ABORT,'send request payload is immutable'); END;
";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("invalid send request input")]
    Input,
    #[error("send request id already used for a different payload")]
    Conflict,
    #[error("send request not found")]
    Missing,
    #[error("send request is stale, expired, or already decided")]
    Stale,
    #[error("local send request quota reached")]
    Quota,
    #[error("send request store is not initialized")]
    Disabled,
    #[error("send request store unavailable")]
    Storage,
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

impl From<EventError> for Error {
    fn from(value: EventError) -> Self {
        if matches!(value, EventError::ProfileLocked) {
            Self::Disabled
        } else {
            Self::Storage
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepare {
    pub platform: String,
    pub account_id: String,
    pub conversation_type: ConversationType,
    pub conversation_id: String,
    pub text: String,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConversationType {
    Private,
    Group,
}

impl ConversationType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Group => "group",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Approve,
    Reject,
}

impl Decision {
    fn state(self) -> &'static str {
        match self {
            Self::Approve => "approved",
            Self::Reject => "rejected",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct AuditEntry {
    action: String,
    status: String,
    actor: String,
    timestamp: i64,
}

#[derive(Serialize)]
pub(crate) struct Status {
    request_id: String,
    platform: String,
    account_id: String,
    conversation_type: String,
    conversation_id: String,
    channel: String,
    state: String,
    body_sha256: String,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
    confirmation_required: bool,
    delivery_performed: bool,
    duplicate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    legacy_archived: Option<bool>,
    audit: Vec<AuditEntry>,
}

#[derive(Serialize)]
pub(crate) struct Inspection {
    request_id: String,
    platform: String,
    account_id: String,
    conversation_type: String,
    conversation_id: String,
    channel: String,
    body: String,
    body_sha256: String,
    expires_at: i64,
    challenge: String,
    challenge_expires_at: i64,
    external_action_performed: bool,
}

#[derive(Serialize)]
pub(crate) struct PendingItem {
    request_id: String,
    platform: String,
    account_id: String,
    conversation_type: String,
    conversation_id: String,
    state: String,
    body_sha256: String,
    created_at: i64,
    expires_at: i64,
}

struct Row {
    request_id: String,
    grant_id: String,
    platform: String,
    account_id: String,
    conversation_type: String,
    conversation_id: String,
    channel: String,
    body_digest: [u8; 32],
    payload_digest: [u8; 32],
    body: String,
    status: String,
    created_at: i64,
    expires_at: i64,
    updated_at: i64,
    challenge_digest: Option<[u8; 32]>,
    challenge_until: Option<i64>,
}

fn hex_token(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = Zeroizing::new(vec![0_u8; bytes]);
    getrandom::fill(buffer.as_mut_slice()).map_err(|_| Error::Storage)?;
    Ok(hex::encode(&*buffer))
}

fn sha256_json(value: &impl Serialize) -> Result<[u8; 32]> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Error::Input)?);
    Ok(Sha256::digest(bytes.as_slice()).into())
}

fn equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a.as_slice().ct_eq(b.as_slice()))
}

fn now(db: &Connection) -> Result<i64> {
    let value: i64 = db.query_row("SELECT unixepoch()", [], |r| r.get(0))?;
    if value <= 0 {
        return Err(Error::Storage);
    }
    Ok(value)
}

fn installed(db: &Connection) -> Result<bool> {
    let (objects, tables): (i64, i64) = db.query_row(
        "SELECT COUNT(*),COUNT(CASE WHEN type='table'
            AND name IN ('native_send_requests','native_send_audit') THEN 1 END)
         FROM sqlite_schema WHERE name COLLATE NOCASE IN
            ('native_send_requests','native_send_audit')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match (objects, tables) {
        (0, 0) => Ok(false),
        (2, 2) => Ok(true),
        _ => Err(Error::Storage),
    }
}

fn require_installed(db: &Connection) -> Result<()> {
    if installed(db)? {
        Ok(())
    } else {
        Err(Error::Disabled)
    }
}

fn valid_id(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'@' | b'.'))
        && !value.chars().any(char::is_control)
}

fn valid_conversation(platform: &str, value: &str) -> bool {
    if !valid_id(value, if platform == "wechat" { 73 } else { 256 }) {
        return false;
    }
    platform != "wechat" || value.len() <= 73
}

fn valid_request_id(value: &str) -> bool {
    (8..=MAX_REQUEST_ID).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_body(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_BODY_CHARS
        && value.len() <= MAX_BODY_BYTES
        && !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
}

fn payload_digest(
    archive: &str,
    grant: &str,
    platform: &str,
    account: &str,
    conversation_type: &str,
    conversation: &str,
    channel: &str,
    body_digest: &[u8; 32],
) -> Result<[u8; 32]> {
    sha256_json(&(
        "lmh-send-payload-v1",
        archive,
        grant,
        platform,
        account,
        conversation_type,
        conversation,
        channel,
        body_digest,
    ))
}

fn challenge_digest(
    archive: &str,
    row: &Row,
    until: i64,
    token: &str,
) -> Result<[u8; 32]> {
    sha256_json(&(
        "lmh-send-approval-v1",
        archive,
        &row.request_id,
        &row.grant_id,
        &row.platform,
        &row.account_id,
        &row.conversation_type,
        &row.conversation_id,
        &row.channel,
        row.body_digest,
        row.payload_digest,
        row.created_at,
        row.expires_at,
        until,
        token,
    ))
}

fn query_row(table: &str) -> String {
    format!(
        "SELECT request_id,grant_id,platform,account_id,conversation_type,conversation_id,
                channel,body_digest,payload_digest,body,status,created_at,expires_at,updated_at,
                challenge_digest,challenge_until
         FROM {table} WHERE request_id COLLATE BINARY=?1"
    )
}

fn map_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        request_id: r.get(0)?,
        grant_id: r.get(1)?,
        platform: r.get(2)?,
        account_id: r.get(3)?,
        conversation_type: r.get(4)?,
        conversation_id: r.get(5)?,
        channel: r.get(6)?,
        body_digest: r.get(7)?,
        payload_digest: r.get(8)?,
        body: r.get(9)?,
        status: r.get(10)?,
        created_at: r.get(11)?,
        expires_at: r.get(12)?,
        updated_at: r.get(13)?,
        challenge_digest: r.get(14)?,
        challenge_until: r.get(15)?,
    })
}

fn by_id(db: &Connection, request_id: &str) -> Result<Option<Row>> {
    Ok(db
        .query_row(&query_row("native_send_requests"), [request_id], map_row)
        .optional()?)
}

fn by_id_scoped(
    db: &Connection,
    request_id: &str,
    scope: Option<&AccountScope>,
    grant: Option<&str>,
) -> Result<Option<Row>> {
    let Some(row) = by_id(db, request_id)? else {
        return Ok(None);
    };
    if let Some(scope) = scope
        && (row.platform != scope.platform || row.account_id != scope.account_id)
    {
        return Ok(None);
    }
    if let Some(grant) = grant
        && row.grant_id != grant
    {
        return Ok(None);
    }
    Ok(Some(row))
}

fn state_at(row: &Row, time: i64) -> &str {
    if row.status == "pending" && time >= row.expires_at {
        "expired"
    } else {
        &row.status
    }
}

fn audit_for(db: &Connection, request_id: &str) -> Result<Vec<AuditEntry>> {
    let mut stmt = db.prepare(
        "SELECT action,status,actor,timestamp FROM native_send_audit
         WHERE request_id COLLATE BINARY=?1 ORDER BY id LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![request_id, MAX_AUDIT_ITEMS], |r| {
        Ok(AuditEntry {
            action: r.get(0)?,
            status: r.get(1)?,
            actor: r.get(2)?,
            timestamp: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn status_of(row: &Row, time: i64, audit: Vec<AuditEntry>, duplicate: bool) -> Status {
    let state = state_at(row, time).to_owned();
    Status {
        request_id: row.request_id.clone(),
        platform: row.platform.clone(),
        account_id: row.account_id.clone(),
        conversation_type: row.conversation_type.clone(),
        conversation_id: row.conversation_id.clone(),
        channel: row.channel.clone(),
        confirmation_required: state == "pending",
        delivery_performed: state == "delivered",
        state,
        body_sha256: hex::encode(row.body_digest),
        created_at: row.created_at,
        updated_at: row.updated_at,
        expires_at: row.expires_at,
        duplicate,
        legacy_archived: None,
        audit,
    }
}

fn append_audit(
    tx: &Transaction<'_>,
    request_id: &str,
    action: &str,
    status: &str,
    actor: &str,
    time: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO native_send_audit(request_id,action,status,actor,timestamp)
         VALUES (?1,?2,?3,?4,?5)",
        params![request_id, action, status, actor, time],
    )?;
    Ok(())
}

pub(crate) fn prepare(
    store: &EventStore,
    grant: &str,
    scope: Option<&AccountScope>,
    input: Prepare,
) -> Result<Status> {
    if !matches!(input.platform.as_str(), "wechat" | "qq" | "wecom")
        || !valid_id(&input.platform, 16)
        || !valid_id(&input.account_id, 256)
        || !valid_conversation(&input.platform, &input.conversation_id)
        || !valid_request_id(&input.request_id)
        || !valid_body(&input.text)
    {
        return Err(Error::Input);
    }
    if let Some(scope) = scope
        && (scope.platform != input.platform || scope.account_id != input.account_id)
    {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let channel = input.platform.clone();
    let digest: [u8; 32] = Sha256::digest(input.text.as_bytes()).into();
    let payload = payload_digest(
        store.archive_id(),
        grant,
        &input.platform,
        &input.account_id,
        input.conversation_type.as_str(),
        &input.conversation_id,
        &channel,
        &digest,
    )?;
    let mut db = store.write_connection()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    store.verify_connection(&tx)?;
    let time = now(&tx)?;
    let installed_now = installed(&tx)?;
    if installed_now {
        if let Some(existing) = by_id(&tx, &input.request_id)? {
            if existing.grant_id != grant || !equal(&existing.payload_digest, &payload) {
                return Err(Error::Conflict);
            }
            let audit = audit_for(&tx, &existing.request_id)?;
            return Ok(status_of(&existing, time, audit, true));
        }
    }
    if !installed_now {
        tx.execute_batch(SCHEMA)?;
    }
    let (total, pending): (i64, i64) = tx.query_row(
        "SELECT COUNT(*),COUNT(CASE WHEN status='pending' AND expires_at>?4 THEN 1 END)
         FROM native_send_requests WHERE platform=?1 AND account_id=?2 AND channel=?3",
        params![input.platform, input.account_id, channel, time],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if total >= MAX_ROWS || pending >= MAX_PENDING_PER_ACCOUNT {
        return Err(Error::Quota);
    }
    tx.execute(
        "INSERT INTO native_send_requests
         (request_id,grant_id,platform,account_id,conversation_type,conversation_id,channel,
          body_digest,payload_digest,body,status,created_at,expires_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',?11,?12,?11)",
        params![
            input.request_id,
            grant,
            input.platform,
            input.account_id,
            input.conversation_type.as_str(),
            input.conversation_id,
            channel,
            digest.as_slice(),
            payload.as_slice(),
            input.text,
            time,
            time + REQUEST_TTL
        ],
    )?;
    append_audit(&tx, &input.request_id, "prepared", "pending", grant, time)?;
    let row = by_id(&tx, &input.request_id)?.ok_or(Error::Storage)?;
    let audit = audit_for(&tx, &input.request_id)?;
    tx.commit()?;
    Ok(status_of(&row, time, audit, false))
}

pub(crate) fn status(
    store: &EventStore,
    grant: &str,
    scope: Option<&AccountScope>,
    request_id: &str,
) -> Result<Status> {
    if !valid_request_id(request_id) {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let mut db = store.read_connection()?;
    let tx = db.transaction()?;
    store.verify_connection(&tx)?;
    let time = now(&tx)?;
    if installed(&tx)?
        && let Some(row) = by_id_scoped(&tx, request_id, scope, Some(grant))?
    {
        let audit = audit_for(&tx, request_id)?;
        let status = status_of(&row, time, audit, false);
        tx.commit()?;
        return Ok(status);
    }
    Ok(legacy_archived(&tx, request_id, scope)?.ok_or(Error::Missing)?)
}

fn legacy_archived(
    db: &Connection,
    request_id: &str,
    scope: Option<&AccountScope>,
) -> Result<Option<Status>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type='table' AND name='send_requests' COLLATE NOCASE)",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(None);
    }
    let columns: Vec<String> = db
        .prepare("PRAGMA table_info(send_requests)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !["request_id", "platform", "account_id", "status"]
        .iter()
        .all(|name| columns.iter().any(|col| col == name))
    {
        return Ok(None);
    }
    let optional = |name: &str, fallback: &str| {
        if columns.iter().any(|col| col == name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    let conv_type = optional("conversation_type", "''");
    let conv_id = optional("conversation_id", "''");
    let created = optional("created_at", "0");
    let updated = optional("updated_at", "0");
    let sql = format!(
        "SELECT request_id,platform,account_id,{conv_type},{conv_id},status,{created},{updated}
         FROM send_requests WHERE request_id COLLATE BINARY=?1"
    );
    let row = db
        .query_row(&sql, [request_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })
        .optional()?;
    let Some((id, platform, account, conv_type, conv_id, _state, created, updated)) = row else {
        return Ok(None);
    };
    if scope.is_some_and(|scope| scope.platform != platform || scope.account_id != account) {
        return Ok(None);
    }
    let mut audit = Vec::new();
    let audit_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type='table' AND name='send_audit' COLLATE NOCASE)",
        [],
        |r| r.get(0),
    )?;
    if audit_table {
        let audit_cols: Vec<String> = db
            .prepare("PRAGMA table_info(send_audit)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<_>>()?;
        if ["request_id", "action", "status", "timestamp"]
            .iter()
            .all(|name| audit_cols.iter().any(|col| col == name))
        {
            let mut stmt = db.prepare(
                "SELECT action,status,timestamp FROM send_audit
                 WHERE request_id COLLATE BINARY=?1 ORDER BY id LIMIT 64",
            )?;
            let rows = stmt.query_map([request_id], |r| {
                Ok(AuditEntry {
                    action: r.get(0)?,
                    status: r.get(1)?,
                    actor: "legacy_archive".into(),
                    timestamp: r.get(2)?,
                })
            })?;
            audit = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        }
    }
    Ok(Some(Status {
        request_id: id,
        platform,
        account_id: account,
        conversation_type: conv_type,
        conversation_id: conv_id,
        channel: "legacy_archive".into(),
        state: "archived".into(),
        body_sha256: String::new(),
        created_at: created,
        updated_at: updated,
        expires_at: 0,
        confirmation_required: false,
        delivery_performed: false,
        duplicate: false,
        legacy_archived: Some(true),
        audit,
    }))
}

pub(crate) fn inspect(
    store: &EventStore,
    reviewer: &str,
    scope: &AccountScope,
    request_id: &str,
) -> Result<Inspection> {
    if !valid_request_id(request_id) || !valid_id(reviewer, 64) {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let mut db = store.write_connection()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    store.verify_connection(&tx)?;
    require_installed(&tx)?;
    let time = now(&tx)?;
    let row = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Missing)?;
    if state_at(&row, time) != "pending" {
        return Err(Error::Stale);
    }
    let token = random_hex(32)?;
    let until = (time + CHALLENGE_TTL).min(row.expires_at);
    if until <= time {
        return Err(Error::Stale);
    }
    let digest = challenge_digest(store.archive_id(), &row, until, &token)?;
    tx.execute(
        "UPDATE native_send_requests
         SET challenge_digest=?2,challenge_until=?3,updated_at=?4
         WHERE request_id=?1 AND status='pending'",
        params![request_id, digest.as_slice(), until, time],
    )?;
    append_audit(
        &tx,
        request_id,
        "challenge_issued",
        "pending",
        reviewer,
        time,
    )?;
    tx.commit()?;
    Ok(Inspection {
        request_id: row.request_id,
        platform: row.platform,
        account_id: row.account_id,
        conversation_type: row.conversation_type,
        conversation_id: row.conversation_id,
        channel: row.channel,
        body: row.body,
        body_sha256: hex::encode(row.body_digest),
        expires_at: row.expires_at,
        challenge: token,
        challenge_expires_at: until,
        external_action_performed: false,
    })
}

pub(crate) fn decide(
    store: &EventStore,
    reviewer: &str,
    scope: &AccountScope,
    request_id: &str,
    token: &str,
    decision: Decision,
) -> Result<Status> {
    if !valid_request_id(request_id) || !valid_id(reviewer, 64) || !hex_token(token, 64) {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let mut db = store.write_connection()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    store.verify_connection(&tx)?;
    require_installed(&tx)?;
    let time = now(&tx)?;
    let row = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Missing)?;
    if row.status != "pending" {
        let audit = audit_for(&tx, request_id)?;
        return Ok(status_of(&row, time, audit, true));
    }
    if time >= row.expires_at {
        return Err(Error::Stale);
    }
    let (saved, until) = row
        .challenge_digest
        .zip(row.challenge_until)
        .ok_or(Error::Stale)?;
    if until <= time || until > time + CHALLENGE_TTL || until > row.expires_at {
        return Err(Error::Stale);
    }
    let expected = challenge_digest(store.archive_id(), &row, until, token)?;
    if !equal(&saved, &expected) {
        return Err(Error::Stale);
    }
    let state = decision.state();
    let changed = tx.execute(
        "UPDATE native_send_requests
         SET status=?3,challenge_digest=NULL,challenge_until=NULL,decided_at=?4,updated_at=?4
         WHERE request_id=?1 AND status='pending' AND challenge_digest=?2",
        params![request_id, saved.as_slice(), state, time],
    )?;
    if changed != 1 {
        let current = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Storage)?;
        if current.status != "pending" {
            let audit = audit_for(&tx, request_id)?;
            return Ok(status_of(&current, time, audit, true));
        }
        return Err(Error::Stale);
    }
    append_audit(&tx, request_id, state, state, reviewer, time)?;
    let updated = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Storage)?;
    let audit = audit_for(&tx, request_id)?;
    tx.commit()?;
    Ok(status_of(&updated, time, audit, false))
}

/// Trusted future delivery adapter entry point. No HTTP or MCP route calls it;
/// duplicate terminal records never append another delivery audit.
#[allow(dead_code)]
pub(crate) fn record_delivery(
    store: &EventStore,
    actor: &str,
    scope: &AccountScope,
    request_id: &str,
) -> Result<Status> {
    if !valid_request_id(request_id) || !valid_id(actor, 64) {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let mut db = store.write_connection()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    store.verify_connection(&tx)?;
    require_installed(&tx)?;
    let time = now(&tx)?;
    let row = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Missing)?;
    if row.status == "delivered" {
        let audit = audit_for(&tx, request_id)?;
        return Ok(status_of(&row, time, audit, true));
    }
    if row.status != "approved" {
        return Err(Error::Stale);
    }
    let changed = tx.execute(
        "UPDATE native_send_requests SET status='delivered',delivered_at=?2,updated_at=?2
         WHERE request_id=?1 AND status='approved'",
        params![request_id, time],
    )?;
    if changed != 1 {
        return Err(Error::Stale);
    }
    append_audit(&tx, request_id, "delivered", "delivered", actor, time)?;
    let updated = by_id_scoped(&tx, request_id, Some(scope), None)?.ok_or(Error::Storage)?;
    let audit = audit_for(&tx, request_id)?;
    tx.commit()?;
    Ok(status_of(&updated, time, audit, false))
}

pub(crate) fn list_for_review(
    store: &EventStore,
    scope: &AccountScope,
    state_filter: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Vec<PendingItem>> {
    if !(1..=50).contains(&limit)
        || offset > 10_000
        || state_filter.is_some_and(|value| {
            !matches!(
                value,
                "pending" | "approved" | "rejected" | "delivered" | "expired"
            )
        })
    {
        return Err(Error::Input);
    }
    store.require_ordinary()?;
    let mut db = store.read_connection()?;
    let tx = db.transaction()?;
    store.verify_connection(&tx)?;
    require_installed(&tx)?;
    let time = now(&tx)?;
    let all = {
        let mut stmt = tx.prepare(
            "SELECT request_id,platform,account_id,conversation_type,conversation_id,status,
                    body_digest,created_at,expires_at
             FROM native_send_requests
             WHERE platform=?1 AND account_id=?2
             ORDER BY created_at DESC,request_id DESC LIMIT ?3",
        )?;
        stmt.query_map(
            params![scope.platform, scope.account_id, MAX_ROWS + 1],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, [u8; 32]>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if all.len() > MAX_ROWS as usize {
        return Err(Error::Quota);
    }
    let mut rows = Vec::new();
    let mut matched = 0usize;
    for (id, platform, account, conv_type, conv_id, status, digest, created, expires) in all {
        let state = if status == "pending" && time >= expires {
            "expired"
        } else {
            status.as_str()
        };
        if state_filter.is_some_and(|wanted| wanted != state) {
            continue;
        }
        if matched < offset {
            matched += 1;
            continue;
        }
        matched += 1;
        if rows.len() == limit {
            break;
        }
        rows.push(PendingItem {
            request_id: id,
            platform,
            account_id: account,
            conversation_type: conv_type,
            conversation_id: conv_id,
            state: state.to_owned(),
            body_sha256: hex::encode(digest),
            created_at: created,
            expires_at: expires,
        });
    }
    tx.commit()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, EventStore, AccountScope) {
        let dir = tempfile::tempdir().unwrap();
        let store = EventStore::init(dir.path()).unwrap();
        let scope = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
        };
        (dir, store, scope)
    }

    fn input(text: &str) -> Prepare {
        Prepare {
            platform: "wechat".into(),
            account_id: "wxid_fixture".into(),
            conversation_type: ConversationType::Private,
            conversation_id: "wxid_peer".into(),
            text: text.into(),
            request_id: "request_0001".into(),
        }
    }

    #[test]
    fn prepare_is_idempotent_and_reused_id_for_other_body_conflicts() {
        let (_dir, store, scope) = setup();
        let first = prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        assert_eq!(first.state, "pending");
        assert!(first.confirmation_required);
        assert!(!first.delivery_performed);
        assert!(!first.duplicate);
        let repeated = prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        assert!(repeated.duplicate);
        assert_eq!(repeated.audit.len(), 1);
        assert!(prepare(&store, "bridge", Some(&scope), input("different")).is_err());
    }

    #[test]
    fn challenge_cas_approval_never_duplicates_audit_or_delivery() {
        let (_dir, store, scope) = setup();
        prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        let inspected = inspect(&store, "desktop", &scope, "request_0001").unwrap();
        assert_eq!(inspected.body, "hello");
        assert!(!inspected.external_action_performed);
        let approved = decide(
            &store,
            "desktop",
            &scope,
            "request_0001",
            &inspected.challenge,
            Decision::Approve,
        )
        .unwrap();
        assert_eq!(approved.state, "approved");
        assert!(!approved.delivery_performed);
        assert_eq!(approved.audit.len(), 3);
        let repeated = decide(
            &store,
            "desktop",
            &scope,
            "request_0001",
            &inspected.challenge,
            Decision::Approve,
        )
        .unwrap();
        assert!(repeated.duplicate);
        assert_eq!(repeated.state, "approved");
        assert_eq!(repeated.audit.len(), 3);
        let delivered = record_delivery(&store, "sender", &scope, "request_0001").unwrap();
        assert_eq!(delivered.state, "delivered");
        assert!(delivered.delivery_performed);
        assert_eq!(delivered.audit.len(), 4);
        let duplicate = record_delivery(&store, "sender", &scope, "request_0001").unwrap();
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.audit.len(), 4);
    }

    #[test]
    fn wrong_scope_and_wrong_challenge_do_not_transition() {
        let (_dir, store, scope) = setup();
        prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        let other = AccountScope {
            platform: "wechat".into(),
            account_id: "wxid_other".into(),
        };
        assert!(inspect(&store, "desktop", &other, "request_0001").is_err());
        let inspected = inspect(&store, "desktop", &scope, "request_0001").unwrap();
        assert!(
            decide(
                &store,
                "desktop",
                &scope,
                "request_0001",
                &"0".repeat(64),
                Decision::Approve,
            )
            .is_err()
        );
        assert_eq!(
            status(&store, "bridge", Some(&scope), "request_0001").unwrap().state,
            "pending"
        );
        assert_eq!(
            decide(
                &store,
                "desktop",
                &scope,
                "request_0001",
                &inspected.challenge,
                Decision::Reject,
            )
            .unwrap()
            .state,
            "rejected"
        );
    }

    #[test]
    fn expired_confirmation_is_rejected_without_transition() {
        let (_dir, store, scope) = setup();
        prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        let mut db = store.write_connection().unwrap();
        db.execute_batch("DROP TRIGGER native_send_request_immutable").unwrap();
        db.execute(
            "UPDATE native_send_requests SET created_at=1,expires_at=2
             WHERE request_id='request_0001'",
            [],
        )
        .unwrap();
        assert_eq!(
            status(&store, "bridge", Some(&scope), "request_0001").unwrap().state,
            "expired"
        );
        assert!(inspect(&store, "desktop", &scope, "request_0001").is_err());
    }

    #[test]
    fn audit_is_append_only_and_legacy_rows_are_readonly_archive() {
        let (_dir, store, scope) = setup();
        prepare(&store, "bridge", Some(&scope), input("hello")).unwrap();
        let db = store.write_connection().unwrap();
        assert!(db.execute("DELETE FROM native_send_audit", []).is_err());
        drop(db);
        let mut db = store.write_connection().unwrap();
        db.execute_batch(
            "CREATE TABLE send_requests(request_id TEXT PRIMARY KEY,platform TEXT,account_id TEXT,
                conversation_type TEXT,conversation_id TEXT,status TEXT,created_at INTEGER,updated_at INTEGER);
             CREATE TABLE send_audit(id INTEGER PRIMARY KEY AUTOINCREMENT,request_id TEXT,action TEXT,
                status TEXT,timestamp INTEGER);
             INSERT INTO send_requests VALUES('legacy_0001','wechat','wxid_fixture','private',
                'wxid_peer','sent',1,2);
             INSERT INTO send_audit(request_id,action,status,timestamp)
                VALUES('legacy_0001','prepared','pending_approval',1);",
        )
        .unwrap();
        drop(db);
        let archived = status(&store, "bridge", Some(&scope), "legacy_0001").unwrap();
        assert_eq!(archived.state, "archived");
        assert_eq!(archived.legacy_archived, Some(true));
        assert!(!archived.confirmation_required);
        assert!(!archived.delivery_performed);
        assert!(archived.body_sha256.is_empty());
    }
}
