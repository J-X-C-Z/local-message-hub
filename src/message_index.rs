//! Derived search data in an ordinary native archive. The model is an owner-supplied local file.
use crate::events::EventStore;
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::Path,
    time::{Duration, Instant},
};

const MAX_MODEL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MODEL_TERMS: usize = 250_000;
const MAX_DIMENSIONS: usize = 512;
const MAX_INPUT_CHARS: usize = 2048;
const MAX_HAN_TERM_CHARS: usize = 16;
pub(crate) const DEFAULT_BATCH: u64 = 200;
pub(crate) const MAX_BATCH: u64 = 500;

// Each message has a durable checkpoint for one model. A NULL model marks queued work;
// a NULL vector with a model marks text for which that model had no vocabulary.
// FTS rowids refer to explicit index IDs, which survive VACUUM of the messages table.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS native_message_embeddings (
        index_id INTEGER PRIMARY KEY,
        platform TEXT NOT NULL, account_id TEXT NOT NULL, message_id TEXT NOT NULL,
        model_id TEXT, content_hash BLOB, vector BLOB,
        UNIQUE (platform, account_id, message_id)
    );
    CREATE INDEX IF NOT EXISTS native_message_embeddings_model
        ON native_message_embeddings(model_id, platform, account_id);
    CREATE INDEX IF NOT EXISTS native_message_embeddings_pending
        ON native_message_embeddings(model_id, index_id);
    CREATE VIRTUAL TABLE IF NOT EXISTS native_message_fts
        USING fts5(text, content='', contentless_delete=1, tokenize='trigram');
    CREATE TRIGGER IF NOT EXISTS native_message_embedding_insert AFTER INSERT ON messages
        WHEN new.text IS NOT NULL AND new.text <> '' BEGIN
        INSERT INTO native_message_embeddings(platform, account_id, message_id)
        VALUES (new.platform, new.account_id, new.id);
    END;
    CREATE TRIGGER IF NOT EXISTS native_message_embedding_update AFTER UPDATE OF text ON messages
        WHEN old.text IS NOT new.text BEGIN
        DELETE FROM native_message_fts WHERE rowid=(SELECT index_id FROM native_message_embeddings
            WHERE platform=old.platform AND account_id=old.account_id AND message_id=old.id);
        DELETE FROM native_message_embeddings
            WHERE platform=old.platform AND account_id=old.account_id AND message_id=old.id;
        INSERT INTO native_message_embeddings(platform, account_id, message_id)
        SELECT new.platform, new.account_id, new.id WHERE new.text IS NOT NULL AND new.text <> '';
    END;
    CREATE TRIGGER IF NOT EXISTS native_message_embedding_delete AFTER DELETE ON messages BEGIN
        DELETE FROM native_message_fts WHERE rowid=(SELECT index_id FROM native_message_embeddings
            WHERE platform=old.platform AND account_id=old.account_id AND message_id=old.id);
        DELETE FROM native_message_embeddings
            WHERE platform=old.platform AND account_id=old.account_id AND message_id=old.id;
    END;
";

pub(crate) enum Embeddings {
    Ready(Model),
    Missing,
    Invalid,
}

impl Embeddings {
    pub(crate) fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::Missing;
        };
        match Model::load(path) {
            Ok(Some(model)) => Self::Ready(model),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Invalid,
        }
    }

    pub(crate) fn model(&self) -> Option<&Model> {
        match self {
            Self::Ready(model) => Some(model),
            _ => None,
        }
    }

    pub(crate) fn status(&self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::Missing => "model_missing",
            Self::Invalid => "model_invalid",
        }
    }

    pub(crate) fn status_value(&self) -> Value {
        json!({"status": self.status(), "model_id": self.model().map(Model::id)})
    }
}

pub(crate) struct Model {
    id: String,
    dimensions: usize,
    words: HashMap<String, Box<[f32]>>,
    max_han_chars: usize,
}

impl Model {
    fn load(path: &Path) -> io::Result<Option<Self>> {
        let meta = path.metadata()?;
        if !meta.is_file() || meta.len() > MAX_MODEL_BYTES {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_MODEL_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MODEL_BYTES {
            return Ok(None);
        }
        Ok(Self::parse(&bytes))
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut lines = std::str::from_utf8(bytes)
            .ok()?
            .trim_start_matches('\u{feff}')
            .lines()
            .filter(|line| !line.trim().is_empty());
        let mut header = lines.next()?.split_whitespace();
        let terms: usize = header.next()?.parse().ok()?;
        let dimensions: usize = header.next()?.parse().ok()?;
        if header.next().is_some()
            || !(1..=MAX_MODEL_TERMS).contains(&terms)
            || !(1..=MAX_DIMENSIONS).contains(&dimensions)
        {
            return None;
        }
        let mut words = HashMap::with_capacity(terms);
        let mut max_han_chars = 1;
        for _ in 0..terms {
            let mut fields = lines.next()?.split_whitespace();
            let word = fields.next()?.to_lowercase();
            let mut vector = Vec::with_capacity(dimensions);
            for _ in 0..dimensions {
                let weight: f32 = fields.next()?.parse().ok()?;
                if !weight.is_finite() {
                    return None;
                }
                vector.push(weight);
            }
            if fields.next().is_some() {
                return None;
            }
            if !normalize(&mut vector) {
                continue;
            }
            if word.chars().all(is_han) {
                max_han_chars = max_han_chars.max(word.chars().count().min(MAX_HAN_TERM_CHARS));
            }
            words
                .entry(word)
                .or_insert_with(|| vector.into_boxed_slice());
        }
        if words.is_empty() || lines.next().is_some() {
            return None;
        }
        let id = format!("word2vec-mean-i8-v1:{}", hex::encode(Sha256::digest(bytes)));
        Some(Self {
            id,
            dimensions,
            words,
            max_han_chars,
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub(crate) fn embed(&self, text: &str) -> Option<Vec<u8>> {
        let lower: String = text
            .chars()
            .take(MAX_INPUT_CHARS)
            .flat_map(char::to_lowercase)
            .collect();
        let mut rest = lower.as_str();
        let mut vector = vec![0.0; self.dimensions];
        while let Some(first) = rest.chars().next() {
            let end = if is_han(first) {
                let mut end = first.len_utf8();
                for (offset, ch) in rest.char_indices().take(self.max_han_chars) {
                    if !is_han(ch) {
                        break;
                    }
                    let boundary = offset + ch.len_utf8();
                    if self.words.contains_key(&rest[..boundary]) {
                        end = boundary;
                    }
                }
                end
            } else if first.is_alphanumeric() {
                rest.find(|ch: char| !ch.is_alphanumeric() || is_han(ch))
                    .unwrap_or(rest.len())
            } else {
                rest = &rest[first.len_utf8()..];
                continue;
            };
            if let Some(word) = self.words.get(&rest[..end]) {
                for (value, weight) in vector.iter_mut().zip(word) {
                    *value += weight;
                }
            }
            rest = &rest[end..];
        }
        normalize(&mut vector).then(|| {
            vector
                .into_iter()
                .map(|v| (v * 127.0).round() as i8 as u8)
                .collect()
        })
    }
}

fn is_han(ch: char) -> bool {
    matches!(ch as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af)
}

fn normalize(vector: &mut [f32]) -> bool {
    let norm = vector
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if norm == 0.0 {
        return false;
    }
    for value in vector {
        *value = (f64::from(*value) / norm) as f32;
    }
    true
}

pub(crate) fn cosine(left: &[u8], right: &[u8]) -> Option<f64> {
    if left.len() != right.len() || left.len() > MAX_DIMENSIONS {
        return None;
    }
    let (mut dot, mut ll, mut rr) = (0, 0, 0);
    for (&left, &right) in left.iter().zip(right) {
        let (l, r) = (i32::from(left as i8), i32::from(right as i8));
        dot += l * r;
        ll += l * l;
        rr += r * r;
    }
    (ll > 0 && rr > 0).then(|| f64::from(dot) / (f64::from(ll) * f64::from(rr)).sqrt())
}

#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) platform: Option<&'a str>,
    pub(crate) account_id: Option<&'a str>,
}

impl<'a> Scope<'a> {
    fn predicates(self, table: &str) -> (String, Vec<Sql>) {
        let mut sql = String::new();
        let mut args = Vec::new();
        for (column, value) in [("platform", self.platform), ("account_id", self.account_id)] {
            if let Some(value) = value {
                sql.push_str(&format!(" AND {table}.{column}=?"));
                args.push(Sql::Text(value.to_owned()));
            }
        }
        (sql, args)
    }
}

pub(crate) fn installed(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
        WHERE type='table' AND name='native_message_embeddings')",
        [],
        |row| row.get(0),
    )
}

type IndexResult<T> = Result<T, &'static str>;
const INDEX_ERROR: &str = "Local message indexing failed; try a smaller batch.";

/// Install the queue before starting source sync so it captures self messages and text revisions.
pub(crate) fn prepare(events: &EventStore) -> IndexResult<()> {
    let mut db = events.write_connection().map_err(|_| INDEX_ERROR)?;
    if installed(&db).map_err(|_| INDEX_ERROR)? {
        return Ok(());
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| INDEX_ERROR)?;
    events.verify_connection(&tx).map_err(|_| INDEX_ERROR)?;
    tx.execute_batch(SCHEMA).map_err(|_| INDEX_ERROR)?;
    backfill_queue(&tx).map_err(|_| INDEX_ERROR)?;
    tx.commit().map_err(|_| INDEX_ERROR)
}

fn backfill_queue(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO native_message_embeddings(platform,account_id,message_id)
         SELECT platform,account_id,id FROM messages
         WHERE text IS NOT NULL AND text<>''",
        [],
    )?;
    Ok(())
}

fn stale_model_pending(db: &Connection, scope: Scope<'_>, model_id: &str)
    -> rusqlite::Result<bool>
{
    let (predicates, mut args) = scope.predicates("e");
    args.insert(0, Sql::Text(model_id.to_owned()));
    let sql = format!(
        "SELECT EXISTS(
           SELECT 1 FROM native_message_embeddings e
           INDEXED BY native_message_embeddings_model
           WHERE e.model_id IS NOT NULL AND e.model_id <> ?{predicates} LIMIT 1)"
    );
    db.query_row(&sql, params_from_iter(args), |row| row.get::<_, i64>(0))
        .map(|value| value != 0)
}

fn pending(db: &Connection, scope: Scope<'_>, model: Option<&Model>) -> rusqlite::Result<i64> {
    if installed(db)? {
        let (predicates, mut args) = scope.predicates("e");
        let sql = if let Some(model) = model {
            if stale_model_pending(db, scope, model.id())? {
                args.insert(0, Sql::Text(model.id().to_owned()));
                format!(
                    "SELECT count(*) FROM native_message_embeddings e
                     WHERE (e.model_id IS NULL OR e.model_id <> ?){predicates}"
                )
            } else {
                format!(
                    "SELECT count(*) FROM native_message_embeddings e
                     WHERE e.model_id IS NULL{predicates}"
                )
            }
        } else {
            format!("SELECT count(*) FROM native_message_embeddings e WHERE 1=1{predicates}")
        };
        return db.query_row(&sql, params_from_iter(args), |row| row.get(0));
    }
    let (predicates, args) = scope.predicates("m");
    let total: i64 = db.query_row(
        &format!(
            "SELECT count(*) FROM messages m
        WHERE m.text IS NOT NULL AND m.text<>'' {predicates}"
        ),
        params_from_iter(args),
        |row| row.get(0),
    )?;
    let Some(model) = model else {
        return Ok(total);
    };
    let (predicates, args) = scope.predicates("e");
    let completed: i64 = db.query_row(
        &format!(
            "SELECT count(*) FROM native_message_embeddings e
        WHERE e.model_id=? {predicates}"
        ),
        params_from_iter([Sql::Text(model.id().to_owned())].into_iter().chain(args)),
        |row| row.get(0),
    )?;
    Ok(total - completed)
}

pub(crate) fn build(
    events: &EventStore,
    embeddings: &Embeddings,
    scope: Scope<'_>,
    limit: u64,
    queued_only: bool,
) -> IndexResult<Value> {
    let started = Instant::now();
    let Some(model) = embeddings.model() else {
        let db = events.read_connection().map_err(|_| INDEX_ERROR)?;
        let remaining = pending(&db, scope, None).map_err(|_| INDEX_ERROR)?;
        let mut status = embeddings.status_value();
        status["processed"] = json!(0);
        status["indexed"] = json!(0);
        status["pending"] = json!(remaining);
        status["elapsed_ms"] = json!(started.elapsed().as_millis());
        return Ok(status);
    };

    let mut db = events.write_connection().map_err(|_| INDEX_ERROR)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| INDEX_ERROR)?;
    events.verify_connection(&tx).map_err(|_| INDEX_ERROR)?;
    if !installed(&tx).map_err(|_| INDEX_ERROR)? {
        tx.execute_batch(SCHEMA).map_err(|_| INDEX_ERROR)?;
        backfill_queue(&tx).map_err(|_| INDEX_ERROR)?;
    }
    let (processed, indexed) =
        build_batch(&tx, model, scope, limit, queued_only).map_err(|_| INDEX_ERROR)?;
    let remaining = pending(&tx, scope, Some(model)).map_err(|_| INDEX_ERROR)?;
    tx.commit().map_err(|_| INDEX_ERROR)?;
    Ok(
        json!({"status":"ready", "model_id":model.id(), "processed":processed, "indexed":indexed,
        "pending":remaining, "elapsed_ms":started.elapsed().as_millis()}),
    )
}

fn build_batch(
    db: &Connection,
    model: &Model,
    scope: Scope<'_>,
    limit: u64,
    queued_only: bool,
) -> rusqlite::Result<(usize, usize)> {
    let keys = {
        let (predicates, mut args) = scope.predicates("e");
        let stale = if queued_only {
            false
        } else {
            stale_model_pending(db, scope, model.id())?
        };
        let sql = if queued_only {
            format!(
                "SELECT e.platform,e.account_id,e.message_id,0
                 FROM native_message_embeddings e
                 JOIN messages m ON m.platform=e.platform AND m.account_id=e.account_id AND m.id=e.message_id
                 WHERE e.model_id IS NULL AND m.text IS NOT NULL AND m.text<>'' {predicates}
                 LIMIT ?"
            )
        } else if !stale {
            format!(
                "SELECT e.platform,e.account_id,e.message_id,0
                 FROM native_message_embeddings e
                 JOIN messages m ON m.platform=e.platform AND m.account_id=e.account_id AND m.id=e.message_id
                 WHERE e.model_id IS NULL AND m.text IS NOT NULL AND m.text<>'' {predicates}
                 LIMIT ?"
            )
        } else {
            args.insert(0, Sql::Text(model.id().to_owned()));
            format!(
                "SELECT e.platform,e.account_id,e.message_id,e.content_hash IS NOT NULL
                 FROM native_message_embeddings e
                 JOIN messages m ON m.platform=e.platform AND m.account_id=e.account_id AND m.id=e.message_id
                 WHERE (e.model_id IS NULL OR e.model_id <> ?)
                   AND m.text IS NOT NULL AND m.text<>'' {predicates}
                 LIMIT ?"
            )
        };
        args.push(Sql::Integer(limit as i64));
        let mut stmt = db.prepare(&sql)?;
        stmt.query_map(params_from_iter(args), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut content =
        db.prepare("SELECT text FROM messages WHERE platform=? AND account_id=? AND id=?")?;
    let mut save = db.prepare("INSERT INTO native_message_embeddings(platform,account_id,message_id,model_id,content_hash,vector)
        VALUES (?,?,?,?,?,?) ON CONFLICT(platform,account_id,message_id) DO UPDATE SET
        model_id=excluded.model_id,content_hash=excluded.content_hash,vector=excluded.vector RETURNING index_id")?;
    let mut fts = db.prepare("INSERT INTO native_message_fts(rowid,text) VALUES (?,?)")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut processed = 0;
    let mut indexed = 0;
    for (platform, account, message_id, has_fts) in &keys {
        if Instant::now() >= deadline {
            break;
        }
        let text: String = content.query_row((platform, account, message_id), |row| row.get(0))?;
        let vector = model.embed(&text);
        let hash = Sha256::digest(text.as_bytes());
        let index_id: i64 = save.query_row(
            params![platform, account, message_id, model.id(), &hash[..], vector],
            |row| row.get(0),
        )?;
        if !has_fts {
            fts.execute((index_id, text))?;
        }
        processed += 1;
        indexed += usize::from(vector.is_some());
    }
    Ok((processed, indexed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{IngestRequest, MessageMeta, NormalizedMessage};
    use crate::store::{Query, RankedSearch, Store};

    #[test]
    fn local_model_matches_synonyms_and_longest_han_tokens() {
        let model =
            Model::parse("4 2\nautomobile 1 0\n汽车 1 0\n汽 0 1\n车 0 1\n".as_bytes()).unwrap();
        let synonym = model.embed("AUTOMOBILE").unwrap();
        assert_eq!(
            cosine(&synonym, &model.embed("这辆汽车").unwrap()),
            Some(1.0)
        );
        assert_eq!(cosine(&synonym, &model.embed("车").unwrap()), Some(0.0));
        assert_eq!(model.embed("unknown punctuation!?"), None);
        assert_eq!(cosine(&synonym, &[1]), None);
        assert!(Model::parse(b"1 2\na NaN 0\n").is_none());
        assert!(Model::parse(b"2 2\na 1 0\n").is_none());
    }

    #[test]
    fn persisted_checkpoint_changes_with_model_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventStore::init(dir.path()).unwrap();
        let ingest = |batch: &str, text: &str| {
            events
                .ingest(
                    "fixture",
                    IngestRequest {
                        idempotency_key: batch.into(),
                        messages: vec![NormalizedMessage {
                            platform: "qq".into(),
                            account_id: "owner".into(),
                            conversation_id: "room".into(),
                            message_id: "m1".into(),
                            title: None,
                            sender_id: None,
                            sender_name: None,
                            timestamp: 1,
                            is_self: true,
                            text: Some(text.into()),
                        }],
                    },
                )
                .unwrap();
        };
        ingest("original", "automobile");
        let scope = Scope {
            platform: Some("qq"),
            account_id: Some("owner"),
        };
        let original = Embeddings::Ready(Model::parse(b"1 2\nautomobile 1 0").unwrap());
        let replacement = Embeddings::Ready(Model::parse(b"1 2\nautomobile 0 1").unwrap());
        let first = build(&events, &original, scope, 1, false).unwrap();
        let replaced = build(&events, &replacement, scope, 1, false).unwrap();
        assert_ne!(first["model_id"], replaced["model_id"]);
        assert_eq!(replaced["indexed"], 1);
        let get = || {
            let db = events.read_connection().unwrap();
            db.query_row("SELECT model_id,content_hash,vector FROM native_message_embeddings WHERE message_id='m1'",
                [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, Option<Vec<u8>>>(2)?))).unwrap()
        };
        let (model_id, hash, vector) = get();
        assert_eq!(model_id, replacement.model().unwrap().id());
        assert_eq!(hash, Sha256::digest(b"automobile").to_vec());
        assert_eq!(vector, Some(vec![0, 127]));

        ingest("revision", "car"); // outside both model vocabularies
        let updated = build(&events, &replacement, scope, 1, true).unwrap();
        assert_eq!(updated["processed"], 1);
        assert_eq!(updated["indexed"], 0);
        assert_eq!(updated["pending"], 0);
        let (_, hash, vector) = get();
        assert_eq!(hash, Sha256::digest(b"car").to_vec());
        assert_eq!(vector, None);
        let db = events.read_connection().unwrap();
        let matches = |phrase: &str| {
            db.query_row(
                "SELECT count(*) FROM native_message_fts WHERE native_message_fts MATCH ?",
                [phrase],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(matches("automobile"), 0);
        assert_eq!(matches("car"), 1);
    }

    #[test]
    fn native_status_reports_coverage_and_rejects_partial_ranked_index() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventStore::init(dir.path()).unwrap();
        for (key, id, text) in [
            ("first", "semantic", "automobile"),
            ("second", "unknown", "unknown punctuation!?"),
        ] {
            events
                .ingest(
                    "fixture",
                    IngestRequest {
                        idempotency_key: key.into(),
                        messages: vec![NormalizedMessage {
                            platform: "qq".into(),
                            account_id: "owner".into(),
                            conversation_id: "room".into(),
                            message_id: id.into(),
                            title: None,
                            sender_id: None,
                            sender_name: None,
                            timestamp: 1,
                            is_self: false,
                            text: Some(text.into()),
                        }],
                    },
                )
                .unwrap();
        }
        prepare(&events).unwrap();
        let store = Store::open_live(events.clone()).unwrap();
        let embeddings =
            Embeddings::Ready(Model::parse(b"1 2\nautomobile 1 0\n").unwrap());
        let scope = Scope { platform: Some("qq"), account_id: Some("owner") };
        let query = Query {
            platform: "qq".into(),
            account_id: "owner".into(),
            q: "automobile".into(),
            ..Query::default()
        };

        let first = build(&events, &embeddings, scope, 1, false).unwrap();
        assert_eq!(first["pending"], 1);
        let partial = store.status().unwrap();
        assert_eq!(partial["fts_enabled"], true);
        assert_eq!(partial["fts_indexed_count"], 1);
        assert_eq!(partial["vector_indexed_count"], 1);
        assert_eq!(partial["total_messages"], 2);
        let fallback = store
            .ranked_search(&query, RankedSearch::Hybrid, Some(&embeddings))
            .unwrap();
        assert_eq!(fallback["mode"], "keyword");
        assert_eq!(fallback["message_index"]["status"], "index_incomplete");

        let second = build(&events, &embeddings, scope, 1, false).unwrap();
        assert_eq!(second["pending"], 0);
        assert_eq!(second["indexed"], 0);
        let complete = store.status().unwrap();
        assert_eq!(complete["fts_indexed_count"], 2);
        assert_eq!(complete["vector_indexed_count"], 2);
        let hybrid = store
            .ranked_search(&query, RankedSearch::Hybrid, Some(&embeddings))
            .unwrap();
        assert_eq!(hybrid["mode"], "hybrid");
        assert_eq!(hybrid["items"][0]["id"], "semantic");
        let bounded = Query {
            platform: "qq".into(),
            account_id: "owner".into(),
            q: "automobile".into(),
            start: "0".into(),
            end: "2".into(),
            ..Query::default()
        };
        let bounded_hybrid = store
            .ranked_search(&bounded, RankedSearch::Hybrid, Some(&embeddings))
            .unwrap();
        assert_eq!(bounded_hybrid["mode"], "hybrid");
        assert_eq!(bounded_hybrid["items"][0]["id"], "semantic");
    }

    #[test]
    fn revised_transfer_text_and_extra_requeue_and_replace_fts_and_vector() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventStore::init(dir.path()).unwrap();
        prepare(&events).unwrap();
        let message = NormalizedMessage {
            platform: "wechat".into(),
            account_id: "owner".into(),
            conversation_id: "peer".into(),
            message_id: "transfer-1".into(),
            title: Some("peer".into()),
            sender_id: None,
            sender_name: None,
            timestamp: 1,
            is_self: false,
            text: Some("old rough transfer".into()),
        };
        let old_meta = MessageMeta {
            msg_type: Some("link".into()),
            raw_type: Some("49".into()),
            extra: Some(r#"{"card":{"title":"old"}}"#.into()),
            ..Default::default()
        };
        events
            .ingest_with_meta(
                "fixture",
                IngestRequest {
                    idempotency_key: "transfer-old".into(),
                    messages: vec![message.clone()],
                },
                &[old_meta],
            )
            .unwrap();
        let scope = Scope {
            platform: Some("wechat"),
            account_id: Some("owner"),
        };
        let embeddings =
            Embeddings::Ready(Model::parse(b"2 2\ntransfer 1 0\nrefund 0 1\n").unwrap());
        assert_eq!(build(&events, &embeddings, scope, 10, true).unwrap()["pending"], 0);

        let mut revised = message;
        revised.text = Some("refund notice".into());
        let new_meta = MessageMeta {
            msg_type: Some("link".into()),
            raw_type: Some("49".into()),
            extra: Some(r#"{"payment":{"kind":"wechat_transfer","status":"refunded"}}"#.into()),
            ..Default::default()
        };
        let receipt = events
            .ingest_with_meta(
                "fixture",
                IngestRequest {
                    idempotency_key: "transfer-revised".into(),
                    messages: vec![revised],
                },
                &[new_meta],
            )
            .unwrap();
        assert_eq!((receipt.created, receipt.revised), (0, 1));

        let db = events.read_connection().unwrap();
        let (model_id, hash, vector): (Option<String>, Option<Vec<u8>>, Option<Vec<u8>>) = db
            .query_row(
                "SELECT model_id,content_hash,vector FROM native_message_embeddings
                 WHERE platform='wechat' AND account_id='owner' AND message_id='transfer-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(model_id, None);
        assert_eq!(hash, None);
        assert_eq!(vector, None);
        let old_fts: i64 = db
            .query_row(
                "SELECT count(*) FROM native_message_fts WHERE native_message_fts MATCH 'transfer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_fts, 0);
        drop(db);

        assert_eq!(build(&events, &embeddings, scope, 10, true).unwrap()["pending"], 0);
        let db = events.read_connection().unwrap();
        let new_fts: i64 = db
            .query_row(
                "SELECT count(*) FROM native_message_fts WHERE native_message_fts MATCH 'refund'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_fts, 1);
        let extra: String = db
            .query_row(
                "SELECT extra FROM messages WHERE platform='wechat' AND account_id='owner' AND id='transfer-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(extra.contains("refunded"));
    }
}
