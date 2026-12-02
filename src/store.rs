//! The SQLite file: conversations, turns, items, memories.
//!
//! One connection behind a mutex, called synchronously: queries are small
//! and local, as in Kuri, which serializes them on an actor.

use crate::core::{Compaction, Item, ModelRef, Payload, StopReason, Usage, now};
use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct Conversation {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub title: String,
    pub model: Option<ModelRef>,
    pub system_prompt: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Conversation {
    pub fn new(model: Option<ModelRef>) -> Conversation {
        let date = now();
        Conversation {
            id: Uuid::new_v4(),
            parent_id: None,
            title: String::new(),
            model,
            system_prompt: None,
            pinned: false,
            archived: false,
            created_at: date,
            updated_at: date,
        }
    }
}

/// A folder the model may work in, mounted in the conversation's container.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationFolder {
    pub path: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Running,
    AwaitingInput,
    Completed,
    Failed,
    Cancelled,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnStatus::Running => "running",
            TurnStatus::AwaitingInput => "awaiting_input",
            TurnStatus::Completed => "completed",
            TurnStatus::Failed => "failed",
            TurnStatus::Cancelled => "cancelled",
        }
    }

    fn parse(value: &str) -> TurnStatus {
        match value {
            "running" => TurnStatus::Running,
            "awaiting_input" => TurnStatus::AwaitingInput,
            "completed" => TurnStatus::Completed,
            "cancelled" => TurnStatus::Cancelled,
            _ => TurnStatus::Failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub model: ModelRef,
    pub status: TurnStatus,
    pub stop_reason: Option<StopReason>,
    pub error: Option<String>,
    pub usage: Usage,
    pub started_at: f64,
    pub ended_at: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemorySource {
    User,
    Agent,
}

impl MemorySource {
    fn as_str(self) -> &'static str {
        match self {
            MemorySource::User => "user",
            MemorySource::Agent => "agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Memory {
    /// Short, human- and model-friendly handle (the row number), shown as
    /// `m12`. Updating a memory creates a new row, so it gets a new number.
    pub number: i64,
    pub id: Uuid,
    pub content: String,
    pub source: MemorySource,
    pub created_at: f64,
}

impl Memory {
    /// `m12`
    pub fn handle(&self) -> String {
        format!("m{}", self.number)
    }

    /// Parses `m12` or `12`.
    pub fn number_from_handle(handle: &str) -> Option<i64> {
        handle.strip_prefix('m').unwrap_or(handle).parse().ok()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MemoryChange {
    Add(String),
    Update { number: i64, content: String },
    Remove(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MemoryChangeOutcome {
    Added(Memory),
    Updated { old: i64, new: Memory },
    Removed(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub conversation_id: Uuid,
    pub conversation_title: String,
    pub item_id: Uuid,
    pub seq: i64,
    pub role: Option<String>,
    pub text: String,
    pub created_at: f64,
}

/// Schema migrations, applied in order; `PRAGMA user_version` records how
/// many have run. Kuri's, verbatim. Never edit a shipped one: append.
const MIGRATIONS: [&str; 2] = [
    r#"
    CREATE TABLE conversations (
        id            TEXT PRIMARY KEY,
        parent_id     TEXT REFERENCES conversations(id) ON DELETE CASCADE,
        title         TEXT NOT NULL DEFAULT '',
        model         TEXT,
        system_prompt TEXT,
        pinned        INTEGER NOT NULL DEFAULT 0,
        archived      INTEGER NOT NULL DEFAULT 0,
        created_at    REAL NOT NULL,
        updated_at    REAL NOT NULL
    );
    CREATE INDEX conversations_updated ON conversations(updated_at DESC);

    CREATE TABLE conversation_folders (
        conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        path            TEXT NOT NULL,
        read_only       INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (conversation_id, path)
    );

    CREATE TABLE turns (
        id               TEXT PRIMARY KEY,
        conversation_id  TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        model            TEXT NOT NULL,
        status           TEXT NOT NULL,
        stop_reason      TEXT,
        error            TEXT,
        input_tokens     INTEGER NOT NULL DEFAULT 0,
        output_tokens    INTEGER NOT NULL DEFAULT 0,
        reasoning_tokens INTEGER NOT NULL DEFAULT 0,
        cached_tokens    INTEGER NOT NULL DEFAULT 0,
        started_at       REAL NOT NULL,
        ended_at         REAL
    );
    CREATE INDEX turns_conversation ON turns(conversation_id, started_at);

    CREATE TABLE items (
        id              TEXT PRIMARY KEY,
        conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
        turn_id         TEXT REFERENCES turns(id) ON DELETE SET NULL,
        seq             INTEGER NOT NULL,
        kind            TEXT NOT NULL,
        role            TEXT,
        text            TEXT NOT NULL DEFAULT '',
        payload         TEXT NOT NULL,
        created_at      REAL NOT NULL,
        UNIQUE (conversation_id, seq)
    );

    CREATE VIRTUAL TABLE items_fts USING fts5(text, content='items', content_rowid='rowid');
    CREATE TRIGGER items_ai AFTER INSERT ON items BEGIN
        INSERT INTO items_fts(rowid, text) VALUES (new.rowid, new.text);
    END;
    CREATE TRIGGER items_ad AFTER DELETE ON items BEGIN
        INSERT INTO items_fts(items_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
    END;
    CREATE TRIGGER items_au AFTER UPDATE OF text ON items BEGIN
        INSERT INTO items_fts(items_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
        INSERT INTO items_fts(rowid, text) VALUES (new.rowid, new.text);
    END;

    CREATE TABLE memories (
        id                     TEXT PRIMARY KEY,
        content                TEXT NOT NULL,
        source                 TEXT NOT NULL,
        status                 TEXT NOT NULL DEFAULT 'active',
        supersedes_id          TEXT REFERENCES memories(id) ON DELETE SET NULL,
        origin_conversation_id TEXT REFERENCES conversations(id) ON DELETE SET NULL,
        created_at             REAL NOT NULL,
        updated_at             REAL NOT NULL
    );
    "#,
    // Gives memories a stable integer `number` (shown to the model as
    // `m12`). An implicit rowid isn't enough: VACUUM may renumber it.
    r#"
    CREATE TABLE memories_v2 (
        number                 INTEGER PRIMARY KEY AUTOINCREMENT,
        id                     TEXT NOT NULL UNIQUE,
        content                TEXT NOT NULL,
        source                 TEXT NOT NULL,
        status                 TEXT NOT NULL DEFAULT 'active',
        supersedes_id          TEXT REFERENCES memories_v2(id) ON DELETE SET NULL,
        origin_conversation_id TEXT REFERENCES conversations(id) ON DELETE SET NULL,
        created_at             REAL NOT NULL,
        updated_at             REAL NOT NULL
    );
    INSERT INTO memories_v2 (id, content, source, status, supersedes_id, origin_conversation_id, created_at, updated_at)
        SELECT id, content, source, status, supersedes_id, origin_conversation_id, created_at, updated_at
        FROM memories ORDER BY created_at;
    DROP TABLE memories;
    ALTER TABLE memories_v2 RENAME TO memories;
    "#,
];

const CONVERSATION_COLUMNS: &str =
    "id, parent_id, title, model, system_prompt, pinned, archived, created_at, updated_at";
const TURN_COLUMNS: &str = "id, conversation_id, model, status, stop_reason, error, input_tokens, output_tokens, \
     reasoning_tokens, cached_tokens, started_at, ended_at";
const HIT_COLUMNS: &str = "i.conversation_id, c.title, i.id, i.seq, i.role, i.text, i.created_at";

pub struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    /// Opens the database at `path`, or an in-memory one when `None`.
    pub fn open(path: Option<&Path>) -> Result<Store> {
        let mut connection = match path {
            Some(path) => Connection::open(path)?,
            None => Connection::open_in_memory()?,
        };
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(sql)?;
            transaction.execute_batch(&format!("PRAGMA user_version = {}", index + 1))?;
            transaction.commit()?;
        }
        Ok(Store { connection: Mutex::new(connection) })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // Conversations

    pub fn create_conversation(&self, c: &Conversation) -> Result<()> {
        self.db().execute(
            &format!("INSERT INTO conversations ({CONVERSATION_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"),
            params![
                c.id.to_string(),
                c.parent_id.map(|id| id.to_string()),
                c.title,
                c.model.as_ref().map(ModelRef::to_string),
                c.system_prompt,
                c.pinned,
                c.archived,
                c.created_at,
                c.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn update_conversation(&self, c: &Conversation) -> Result<()> {
        self.db().execute(
            "UPDATE conversations SET title = ?, model = ?, system_prompt = ?, pinned = ?, archived = ?, updated_at = ?
             WHERE id = ?",
            params![
                c.title,
                c.model.as_ref().map(ModelRef::to_string),
                c.system_prompt,
                c.pinned,
                c.archived,
                c.updated_at,
                c.id.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn delete_conversation(&self, id: Uuid) -> Result<()> {
        self.db().execute("DELETE FROM conversations WHERE id = ?", [id.to_string()])?;
        Ok(())
    }

    pub fn conversation(&self, id: Uuid) -> Result<Option<Conversation>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE id = ?"),
                [id.to_string()],
                conversation,
            )
            .optional()?)
    }

    /// Top-level conversations, pinned first, then most recently updated.
    pub fn conversations(&self, include_archived: bool) -> Result<Vec<Conversation>> {
        let db = self.db();
        let mut statement = db.prepare(&format!(
            "SELECT {CONVERSATION_COLUMNS} FROM conversations
             WHERE parent_id IS NULL AND (archived = 0 OR ?) ORDER BY pinned DESC, updated_at DESC"
        ))?;
        let rows = statement.query_map([include_archived], conversation)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn folders(&self, conversation_id: Uuid) -> Result<Vec<ConversationFolder>> {
        let db = self.db();
        let mut statement =
            db.prepare("SELECT path, read_only FROM conversation_folders WHERE conversation_id = ? ORDER BY path")?;
        let rows = statement.query_map([conversation_id.to_string()], |row| {
            Ok(ConversationFolder { path: row.get(0)?, read_only: row.get(1)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_folders(&self, folders: &[ConversationFolder], conversation_id: Uuid) -> Result<()> {
        let mut db = self.db();
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute("DELETE FROM conversation_folders WHERE conversation_id = ?", [conversation_id.to_string()])?;
        for folder in folders {
            transaction.execute(
                "INSERT INTO conversation_folders (conversation_id, path, read_only) VALUES (?, ?, ?)",
                params![conversation_id.to_string(), folder.path, folder.read_only],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    // Items

    /// Appends an item at the end of its conversation and bumps the
    /// conversation's `updated_at`.
    pub fn append(&self, item: &Item) -> Result<()> {
        let role = match &item.payload {
            Payload::Message(message) => Some(message.role.as_str()),
            _ => None,
        };
        let conversation_id = item.conversation_id.to_string();
        let mut db = self.db();
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO items (id, conversation_id, turn_id, seq, kind, role, text, payload, created_at)
             VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(seq), 0) + 1 FROM items WHERE conversation_id = ?2), ?4, ?5, ?6, ?7, ?8)",
            params![
                item.id.to_string(),
                conversation_id,
                item.turn_id.map(|id| id.to_string()),
                item.payload.kind(),
                role,
                item.payload.searchable_text(),
                item.payload.encoded_body(),
                item.created_at
            ],
        )?;
        transaction.execute("UPDATE conversations SET updated_at = ? WHERE id = ?", params![item.created_at, conversation_id])?;
        transaction.commit()?;
        Ok(())
    }

    /// Deletes every item after `item_id` in its conversation, returning
    /// their ids in order. Retrying an answer is the one time items leave
    /// the database (Kuri's decision 0016); the search index follows by trigger.
    pub fn remove_items_after(&self, item_id: Uuid, conversation_id: Uuid) -> Result<Vec<Uuid>> {
        let mut db = self.db();
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let after = "conversation_id = ?1 AND seq > (SELECT seq FROM items WHERE id = ?2)";
        let ids = {
            let mut statement = transaction.prepare(&format!("SELECT id FROM items WHERE {after} ORDER BY seq"))?;
            let rows = statement.query_map([conversation_id.to_string(), item_id.to_string()], |row| uuid(row, 0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        transaction.execute(&format!("DELETE FROM items WHERE {after}"), [conversation_id.to_string(), item_id.to_string()])?;
        transaction.commit()?;
        Ok(ids)
    }

    pub fn items(&self, conversation_id: Uuid) -> Result<Vec<Item>> {
        let db = self.db();
        let mut statement = db.prepare(
            "SELECT id, conversation_id, turn_id, kind, payload, created_at FROM items WHERE conversation_id = ? ORDER BY seq",
        )?;
        let rows = statement.query_map([conversation_id.to_string()], |row| {
            Ok((
                uuid(row, 0)?,
                uuid(row, 1)?,
                optional_uuid(row, 2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, f64>(5)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (id, conversation_id, turn_id, kind, body, created_at) = row?;
            items.push(Item { id, conversation_id, turn_id, created_at, payload: Payload::decode(&kind, &body)? });
        }
        Ok(items)
    }

    /// Full-text search over messages and compaction summaries.
    ///
    /// Any of the words may match, as a prefix; results with more of them
    /// rank first. Pass `conversation_id` to search one conversation only
    /// (optionally only items before `before_seq`), or `excluding` to leave
    /// one out.
    pub fn search(
        &self,
        query: &str,
        conversation_id: Option<Uuid>,
        before_seq: Option<i64>,
        excluding: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let terms = words(query)
            .iter()
            .map(|word| format!("\"{}\"*", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let db = self.db();
        let mut statement = db.prepare(&format!(
            "SELECT {HIT_COLUMNS} FROM items_fts f
             JOIN items i ON i.rowid = f.rowid
             JOIN conversations c ON c.id = i.conversation_id
             WHERE items_fts MATCH ?1 AND i.kind IN ('message', 'compaction')
                 AND (?2 IS NULL OR i.conversation_id = ?2) AND (?3 IS NULL OR i.conversation_id != ?3)
                 AND (?4 IS NULL OR i.seq < ?4)
             ORDER BY rank LIMIT ?5"
        ))?;
        let rows = statement.query_map(
            params![
                terms,
                conversation_id.map(|id| id.to_string()),
                excluding.map(|id| id.to_string()),
                before_seq,
                limit as i64
            ],
            hit,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The position of the last item the latest compaction summarized, if
    /// the conversation was ever compacted. Items up to it are no longer in
    /// the model's context.
    pub fn compacted_through_seq(&self, conversation_id: Uuid) -> Result<Option<i64>> {
        let db = self.db();
        let latest: Option<(i64, String)> = db
            .query_row(
                "SELECT seq, payload FROM items WHERE conversation_id = ? AND kind = 'compaction' ORDER BY seq DESC LIMIT 1",
                [conversation_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((seq, body)) = latest else { return Ok(None) };
        let Some(through) = serde_json::from_str::<Compaction>(&body).ok().and_then(|c| c.through_item_id) else {
            return Ok(Some(seq - 1));
        };
        let covered: Option<i64> = db
            .query_row("SELECT seq FROM items WHERE id = ?", [through.to_string()], |row| row.get(0))
            .optional()?;
        Ok(Some(covered.unwrap_or(seq - 1)))
    }

    /// The messages just before and after `seq` in a conversation, for
    /// showing a search hit in context. Neither goes past `limit`, when given.
    pub fn neighbours(
        &self,
        seq: i64,
        conversation_id: Uuid,
        limit: Option<i64>,
    ) -> Result<(Option<SearchHit>, Option<SearchHit>)> {
        let db = self.db();
        let fetch = |comparison: &str, order: &str| -> Result<Option<SearchHit>> {
            Ok(db
                .query_row(
                    &format!(
                        "SELECT {HIT_COLUMNS} FROM items i JOIN conversations c ON c.id = i.conversation_id
                         WHERE i.conversation_id = ?1 AND i.kind = 'message' AND i.seq {comparison} ?2
                             AND (?3 IS NULL OR i.seq < ?3)
                         ORDER BY i.seq {order} LIMIT 1"
                    ),
                    params![conversation_id.to_string(), seq, limit],
                    hit,
                )
                .optional()?)
        };
        Ok((fetch("<", "DESC")?, fetch(">", "ASC")?))
    }

    // Turns

    pub fn begin_turn(&self, conversation_id: Uuid, model: &ModelRef) -> Result<Turn> {
        let turn = Turn {
            id: Uuid::new_v4(),
            conversation_id,
            model: model.clone(),
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            usage: Usage::default(),
            started_at: now(),
            ended_at: None,
        };
        self.db().execute(
            "INSERT INTO turns (id, conversation_id, model, status, started_at) VALUES (?, ?, ?, ?, ?)",
            params![turn.id.to_string(), conversation_id.to_string(), model.to_string(), turn.status.as_str(), turn.started_at],
        )?;
        Ok(turn)
    }

    pub fn set_turn_status(&self, id: Uuid, status: TurnStatus) -> Result<()> {
        self.db().execute("UPDATE turns SET status = ? WHERE id = ?", params![status.as_str(), id.to_string()])?;
        Ok(())
    }

    pub fn finish_turn(
        &self,
        id: Uuid,
        status: TurnStatus,
        stop_reason: Option<&StopReason>,
        usage: Usage,
        error: Option<&str>,
    ) -> Result<()> {
        self.db().execute(
            "UPDATE turns SET status = ?, stop_reason = ?, error = ?, input_tokens = ?, output_tokens = ?,
                 reasoning_tokens = ?, cached_tokens = ?, ended_at = ?
             WHERE id = ?",
            params![
                status.as_str(),
                stop_reason.map(StopReason::as_str),
                error,
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.reasoning_tokens as i64,
                usage.cached_input_tokens as i64,
                now(),
                id.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn turns(&self, conversation_id: Uuid) -> Result<Vec<Turn>> {
        let db = self.db();
        let mut statement =
            db.prepare(&format!("SELECT {TURN_COLUMNS} FROM turns WHERE conversation_id = ? ORDER BY started_at"))?;
        let rows = statement.query_map([conversation_id.to_string()], turn)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Fails turns left unfinished by an engine that's gone: mid-stream (a
    /// tool might have half-run), or waiting for an answer, which only
    /// Kuri's app asks again.
    pub fn recover_interrupted_turns(&self) -> Result<()> {
        self.db().execute(
            "UPDATE turns SET status = 'failed', error = 'Interrupted', ended_at = ?
             WHERE status IN ('running', 'awaiting_input')",
            [now()],
        )?;
        Ok(())
    }

    // Memories

    pub fn memories(&self) -> Result<Vec<Memory>> {
        let db = self.db();
        let mut statement = db.prepare(
            "SELECT number, id, content, source, created_at FROM memories WHERE status = 'active' ORDER BY number",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Memory {
                number: row.get(0)?,
                id: uuid(row, 1)?,
                content: row.get(2)?,
                source: if row.get::<_, String>(3)? == "agent" { MemorySource::Agent } else { MemorySource::User },
                created_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Applies a batch of changes atomically: either all of them land, or
    /// none do. Fails if a change targets a memory that isn't active, or if
    /// the active memories would exceed `max_total_characters` afterwards.
    pub fn apply_memory_changes(
        &self,
        changes: &[MemoryChange],
        source: MemorySource,
        origin: Option<Uuid>,
        max_total_characters: Option<usize>,
    ) -> Result<Vec<MemoryChangeOutcome>> {
        let mut db = self.db();
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let date = now();
        let insert = |content: &str, supersedes: Option<Uuid>| -> Result<Memory> {
            let id = Uuid::new_v4();
            transaction.execute(
                "INSERT INTO memories (id, content, source, status, supersedes_id, origin_conversation_id, created_at, updated_at)
                 VALUES (?, ?, ?, 'active', ?, ?, ?, ?)",
                params![
                    id.to_string(),
                    content,
                    source.as_str(),
                    supersedes.map(|id| id.to_string()),
                    origin.map(|id| id.to_string()),
                    date,
                    date
                ],
            )?;
            let number = transaction.last_insert_rowid();
            Ok(Memory { number, id, content: content.into(), source, created_at: date })
        };
        let archive = |number: i64| -> Result<Uuid> {
            let id = transaction
                .query_row("SELECT id FROM memories WHERE number = ? AND status = 'active'", [number], |row| uuid(row, 0))
                .optional()?
                .ok_or(Error::MemoryNotFound(number))?;
            transaction
                .execute("UPDATE memories SET status = 'archived', updated_at = ? WHERE number = ?", params![date, number])?;
            Ok(id)
        };

        let mut outcomes = Vec::new();
        for change in changes {
            outcomes.push(match change {
                MemoryChange::Add(content) => MemoryChangeOutcome::Added(insert(content, None)?),
                MemoryChange::Update { number, content } => {
                    let old = archive(*number)?;
                    MemoryChangeOutcome::Updated { old: *number, new: insert(content, Some(old))? }
                }
                MemoryChange::Remove(number) => {
                    archive(*number)?;
                    MemoryChangeOutcome::Removed(*number)
                }
            });
        }
        if let Some(limit) = max_total_characters {
            let total: i64 = transaction.query_row(
                "SELECT COALESCE(SUM(LENGTH(content)), 0) FROM memories WHERE status = 'active'",
                [],
                |row| row.get(0),
            )?;
            if total as usize > limit {
                return Err(Error::MemoryFull { total: total as usize, limit });
            }
        }
        transaction.commit()?;
        Ok(outcomes)
    }
}

/// The words of a search query, as Kuri splits them: on whitespace and
/// punctuation.
pub fn words(query: &str) -> Vec<String> {
    query.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn uuid(row: &Row, column: usize) -> rusqlite::Result<Uuid> {
    let text: String = row.get(column)?;
    Uuid::parse_str(&text).map_err(|error| rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error)))
}

fn optional_uuid(row: &Row, column: usize) -> rusqlite::Result<Option<Uuid>> {
    let text: Option<String> = row.get(column)?;
    Ok(text.and_then(|text| Uuid::parse_str(&text).ok()))
}

fn conversation(row: &Row) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: uuid(row, 0)?,
        parent_id: optional_uuid(row, 1)?,
        title: row.get(2)?,
        model: row.get::<_, Option<String>>(3)?.and_then(|model| ModelRef::parse(&model)),
        system_prompt: row.get(4)?,
        pinned: row.get(5)?,
        archived: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn turn(row: &Row) -> rusqlite::Result<Turn> {
    let model: String = row.get(2)?;
    Ok(Turn {
        id: uuid(row, 0)?,
        conversation_id: uuid(row, 1)?,
        model: ModelRef::parse(&model).unwrap_or_else(|| ModelRef::new("?", model)),
        status: TurnStatus::parse(&row.get::<_, String>(3)?),
        stop_reason: row.get::<_, Option<String>>(4)?.map(|reason| StopReason::parse(&reason)),
        error: row.get(5)?,
        usage: Usage {
            input_tokens: row.get::<_, i64>(6)? as u64,
            output_tokens: row.get::<_, i64>(7)? as u64,
            reasoning_tokens: row.get::<_, i64>(8)? as u64,
            cached_input_tokens: row.get::<_, i64>(9)? as u64,
        },
        started_at: row.get(10)?,
        ended_at: row.get(11)?,
    })
}

fn hit(row: &Row) -> rusqlite::Result<SearchHit> {
    Ok(SearchHit {
        conversation_id: uuid(row, 0)?,
        conversation_title: row.get(1)?,
        item_id: uuid(row, 2)?,
        seq: row.get(3)?,
        role: row.get(4)?,
        text: row.get(5)?,
        created_at: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Message, ToolCall};

    fn setup() -> (Store, Conversation) {
        let store = Store::open(None).unwrap();
        let conversation = Conversation::new(Some(ModelRef::new("p", "m")));
        store.create_conversation(&conversation).unwrap();
        (store, conversation)
    }

    fn message(store: &Store, conversation: Uuid, text: &str) -> Item {
        let item = Item::new(conversation, None, Payload::Message(Message::user(text)));
        store.append(&item).unwrap();
        item
    }

    #[test]
    fn items_keep_their_order_and_retry_removes_the_rest() {
        let (store, c) = setup();
        let first = message(&store, c.id, "one");
        let second = message(&store, c.id, "two");
        let call = Item::new(c.id, None, Payload::ToolCall(ToolCall { id: "1".into(), name: "x".into(), arguments: "{}".into() }));
        store.append(&call).unwrap();
        assert_eq!(store.items(c.id).unwrap().iter().map(|i| i.id).collect::<Vec<_>>(), vec![first.id, second.id, call.id]);
        assert_eq!(store.remove_items_after(first.id, c.id).unwrap(), vec![second.id, call.id]);
        assert_eq!(store.items(c.id).unwrap(), vec![first]);
        assert!(store.search("two", None, None, None, 10).unwrap().is_empty());
    }

    #[test]
    fn search_matches_prefixes_and_scopes() {
        let (store, c) = setup();
        let other = Conversation::new(None);
        store.create_conversation(&other).unwrap();
        message(&store, c.id, "The chestnut tree is tall");
        message(&store, other.id, "Chestnuts roasting");
        let hits = store.search("chestnut", None, None, None, 10).unwrap();
        assert_eq!(hits.len(), 2);
        let hits = store.search("chestnut", None, None, Some(c.id), 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].conversation_id, other.id);
        assert_eq!(store.search("tree", Some(c.id), Some(1), None, 10).unwrap().len(), 0);
        assert!(store.search("  ", None, None, None, 10).unwrap().is_empty());
    }

    #[test]
    fn compaction_boundary() {
        let (store, c) = setup();
        assert_eq!(store.compacted_through_seq(c.id).unwrap(), None);
        let first = message(&store, c.id, "a");
        message(&store, c.id, "b");
        let summary = Compaction { summary: "s".into(), through_item_id: Some(first.id) };
        store.append(&Item::new(c.id, None, Payload::Compaction(summary))).unwrap();
        assert_eq!(store.compacted_through_seq(c.id).unwrap(), Some(1));
    }

    #[test]
    fn memories_change_atomically_within_the_limit() {
        let (store, c) = setup();
        let added = store.apply_memory_changes(&[MemoryChange::Add("likes tea".into())], MemorySource::Agent, Some(c.id), None).unwrap();
        let MemoryChangeOutcome::Added(memory) = &added[0] else { panic!() };
        assert_eq!(memory.handle(), "m1");

        let error = store
            .apply_memory_changes(&[MemoryChange::Add("x".repeat(20))], MemorySource::Agent, None, Some(25))
            .unwrap_err();
        assert_eq!(error, Error::MemoryFull { total: 29, limit: 25 });
        assert_eq!(store.memories().unwrap().len(), 1);

        let error = store.apply_memory_changes(&[MemoryChange::Remove(7)], MemorySource::User, None, None).unwrap_err();
        assert_eq!(error, Error::MemoryNotFound(7));

        let outcomes = store
            .apply_memory_changes(&[MemoryChange::Update { number: 1, content: "likes green tea".into() }], MemorySource::User, None, None)
            .unwrap();
        assert!(matches!(&outcomes[0], MemoryChangeOutcome::Updated { old: 1, new } if new.number == 2));
        assert_eq!(store.memories().unwrap().iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), vec!["likes green tea"]);
    }

    #[test]
    fn turns_and_recovery() {
        let (store, c) = setup();
        let turn = store.begin_turn(c.id, &ModelRef::new("p", "m")).unwrap();
        store.set_turn_status(turn.id, TurnStatus::AwaitingInput).unwrap();
        store.recover_interrupted_turns().unwrap();
        let turns = store.turns(c.id).unwrap();
        assert_eq!(turns[0].status, TurnStatus::Failed);
        assert_eq!(turns[0].error.as_deref(), Some("Interrupted"));
    }

    #[test]
    fn deleting_a_conversation_takes_its_items() {
        let (store, c) = setup();
        message(&store, c.id, "bye");
        store.set_folders(&[ConversationFolder { path: "/tmp".into(), read_only: true }], c.id).unwrap();
        assert_eq!(store.folders(c.id).unwrap().len(), 1);
        store.delete_conversation(c.id).unwrap();
        assert!(store.conversation(c.id).unwrap().is_none());
        assert!(store.items(c.id).unwrap().is_empty());
        assert!(store.folders(c.id).unwrap().is_empty());
    }
}
