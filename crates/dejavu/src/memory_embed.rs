//! Semantic search over Claude memory and the agent wiki: chunks of each
//! memory file and wiki page, their embedding vectors, and the queue that
//! keeps the two in step.
//!
//! The chunk table is the queue. Freshness is decided by content hash: an
//! edited passage becomes a new `pending` row and its old row (with the old
//! vector and text) is deleted in the same update, so stale wording can never
//! be returned. Vectors live in the transcript index file, in tables outside
//! its versioned schema, and are searched by exact brute force.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::embed::{self, BatchPoll, EmbedError, Embedder};
use crate::memory::{self, MemoryFile, MemoryMatch, MemoryStore, SearchOptions, Source};
use crate::memory_rules::{Action, Rules};

/// A chunk grows to about this many characters before the next one starts.
const TARGET_CHARS: usize = 1600;
/// No single chunk exceeds this, far below any embedding model's input limit.
const MAX_CHARS: usize = 4000;
/// Chunks and text bytes per batch job (Gemini caps inline batches at 20 MB).
const BATCH_CHUNKS: usize = 1000;
const BATCH_BYTES: usize = 8_000_000;
const STANDARD_GROUP: usize = 100;
const RATE_LIMIT_RETRIES: usize = 3;
/// A batch still running after this long is re-embedded through the standard endpoint.
const BATCH_PATIENCE_MS: i64 = 24 * 60 * 60 * 1000;
/// `memory search` talks to the batch API at most this often.
pub const ADVANCE_INTERVAL_MS: i64 = 10 * 60 * 1000;
/// Chunks a search may embed through the standard endpoint on the way; a
/// larger backlog waits for `dejavu memory embed`.
const SEARCH_PASSAGE_BUDGET: usize = 200;
const RRF_K: f64 = 60.0;
/// A file is a semantic result when its closest passage scores at least this
/// and within `SIMILARITY_MARGIN` of the best file. Measured on
/// gemini-embedding-2 at 768 dimensions with task prefixes, where scores
/// crowd together: the best passage for an off-topic query reaches about 0.60,
/// the right note for a paraphrase 0.72-0.79, and loosely related notes sit
/// 0.05-0.10 under it.
pub const MIN_SIMILARITY: f32 = 0.65;
const SIMILARITY_MARGIN: f32 = 0.06;
/// The skip reason recorded for a file under a `skip` rule.
const IGNORED: &str = "ignored";

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Where a chunk is in the embedding queue: the `memory_chunks.status` column.
/// [`Change::rule`] says which status may follow which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkStatus {
    /// Waiting to be sent, in a batch or through the standard endpoint.
    Pending,
    /// Out with the provider in the batch named by `batch_id`.
    Submitted,
    /// Holds the vector made by `model` at `dims`.
    Done,
    /// The provider rejected its text; it stays searchable by keyword.
    Failed,
    /// A batch did not deliver its vector; it goes through the standard endpoint.
    Retry,
    /// Looks like it holds a credential: no text is stored and nothing is sent.
    Withheld,
}

impl ChunkStatus {
    const ALL: [Self; 6] = [
        Self::Pending,
        Self::Submitted,
        Self::Done,
        Self::Failed,
        Self::Retry,
        Self::Withheld,
    ];
    /// Queued and not yet with the provider: the rows a sync drops unsent.
    const UNSENT: [Self; 2] = [Self::Pending, Self::Retry];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Submitted => "submitted",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Retry => "retry",
            Self::Withheld => "withheld",
        }
    }

    /// The status as an SQL string literal.
    fn sql(self) -> String {
        format!("'{}'", self.as_str())
    }
}

/// Statuses as SQL string literals for an `IN (…)` list.
fn sql_list(statuses: &[ChunkStatus]) -> String {
    statuses
        .iter()
        .map(|status| status.sql())
        .collect::<Vec<_>>()
        .join(", ")
}

impl std::str::FromStr for ChunkStatus {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == name)
            .ok_or_else(|| format!("unknown chunk status {name:?}"))
    }
}

impl rusqlite::ToSql for ChunkStatus {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl rusqlite::types::FromSql for ChunkStatus {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error: String| rusqlite::types::FromSqlError::Other(error.into()))
    }
}

/// What moves a chunk from one status to another. Every statement that
/// writes `status` takes the status it writes from [`Change::rule`], and so
/// does its guard (the statuses a row must have for the statement to touch
/// it) wherever the guard is fixed. The guards are the concurrency
/// protection: a row another process moved meanwhile is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Sync: a new passage joins the queue.
    Queue,
    /// Sync: a new passage that looks like a credential is stored without text.
    WithholdNew,
    /// Sync: a kept passage whose title now looks like a credential loses
    /// its text and vector.
    Withhold,
    /// Sync: a withheld passage whose title is clean again gets its text back.
    Unwithhold,
    /// Submit: pending passages go out in a batch.
    Submit,
    /// Collect: a vector arrives from the standard endpoint or a finished
    /// batch. The guard is the status the row had when it was read.
    Collect,
    /// Fail: the provider rejected a passage's text (HTTP 400). The guard is
    /// the status the row had when it was read.
    Fail,
    /// Release a batch that failed, ran past a day, cannot be read, or left
    /// rows unanswered: its rows go to the standard endpoint.
    Release,
    /// Invalidate on a model change: a batch made for another model is cancelled.
    Cancel,
    /// Invalidate on a model change: a vector or rejection from another model.
    Invalidate,
    /// `dejavu memory embed --retry-failed`.
    RetryFailed,
}

impl Change {
    #[cfg(test)]
    const ALL: [Self; 11] = [
        Self::Queue,
        Self::WithholdNew,
        Self::Withhold,
        Self::Unwithhold,
        Self::Submit,
        Self::Collect,
        Self::Fail,
        Self::Release,
        Self::Cancel,
        Self::Invalidate,
        Self::RetryFailed,
    ];

    /// The transition table: the statuses a row may have for this change to
    /// move it, and the status it leaves.
    ///
    /// | change      | from                      | to        |
    /// |-------------|---------------------------|-----------|
    /// | Queue       | (new row)                 | pending   |
    /// | WithholdNew | (new row)                 | withheld  |
    /// | Withhold    | any status but withheld   | withheld  |
    /// | Unwithhold  | withheld                  | pending   |
    /// | Submit      | pending                   | submitted |
    /// | Collect     | pending, retry, submitted | done      |
    /// | Fail        | pending, retry            | failed    |
    /// | Release     | submitted                 | retry     |
    /// | Cancel      | submitted                 | pending   |
    /// | Invalidate  | done, failed              | pending   |
    /// | RetryFailed | failed                    | pending   |
    const fn rule(self) -> (Guard, ChunkStatus) {
        use ChunkStatus::{Done, Failed, Pending, Retry, Submitted, Withheld};
        match self {
            Self::Queue => (Guard::New, Pending),
            Self::WithholdNew => (Guard::New, Withheld),
            Self::Withhold => (Guard::Not(Withheld), Withheld),
            Self::Unwithhold => (Guard::In(&[Withheld]), Pending),
            Self::Submit => (Guard::In(&[Pending]), Submitted),
            Self::Collect => (Guard::In(&[Pending, Retry, Submitted]), Done),
            Self::Fail => (Guard::In(&[Pending, Retry]), Failed),
            Self::Release => (Guard::In(&[Submitted]), Retry),
            Self::Cancel => (Guard::In(&[Submitted]), Pending),
            Self::Invalidate => (Guard::In(&[Done, Failed]), Pending),
            Self::RetryFailed => (Guard::In(&[Failed]), Pending),
        }
    }

    const fn guard(self) -> Guard {
        self.rule().0
    }

    const fn target(self) -> ChunkStatus {
        self.rule().1
    }
}

/// The statuses a row may have for a [`Change`] to move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guard {
    /// No stored row: the change inserts it.
    New,
    /// One of these statuses.
    In(&'static [ChunkStatus]),
    /// Any status but this one, a status this version does not know included.
    Not(ChunkStatus),
}

impl Guard {
    /// The guard as an SQL condition on `column`. A new row has no status
    /// yet, so [`Guard::New`] matches no stored row.
    fn sql(self, column: &str) -> String {
        match self {
            Self::New => format!("{column} IS NULL"),
            Self::In(statuses) => format!("{column} IN ({})", sql_list(statuses)),
            Self::Not(status) => format!("{column} != {}", status.sql()),
        }
    }

    fn allows(self, status: ChunkStatus) -> bool {
        match self {
            Self::New => false,
            Self::In(statuses) => statuses.contains(&status),
            Self::Not(excluded) => status != excluded,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// File stem, project and frontmatter description: context every chunk carries.
    pub title: String,
    pub text: String,
    /// SHA-256 of the title and text, the chunk's identity within its file.
    pub sha: String,
    /// The text looks like it holds a credential and is never sent or stored.
    pub withheld: bool,
}

/// Why a whole file is never chunked or sent: Claude's `MEMORY.md` index
/// (pointers to the other files, and the only place gated titles appear), and
/// gated files (`DO NOT READ UNLESS …` in the file name, frontmatter name, or
/// description). The frontmatter is scanned line by line, so a marker in a
/// YAML block scalar (`description: >`) or a continuation line still counts.
fn skip_reason(file_name: &str, lines: &[&str]) -> Option<&'static str> {
    if file_name == "MEMORY.md" {
        return Some("index");
    }
    if file_name.to_lowercase().contains(memory::GATE_MARKER)
        || memory::marker_in_fields(lines, &["name", "description"])
    {
        return Some("gated");
    }
    None
}

/// True when text holds something shaped like a credential: a private-key
/// block or a token with a well-known prefix.
pub fn looks_secret(text: &str) -> bool {
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
        return true;
    }
    const PREFIXES: [(&str, usize); 14] = [
        ("sk-", 24),
        ("AKIA", 20),
        ("ASIA", 20),
        ("AIza", 35),
        ("ghp_", 30),
        ("gho_", 30),
        ("ghs_", 30),
        ("github_pat_", 30),
        ("glpat-", 20),
        ("xoxb-", 20),
        ("xoxp-", 20),
        ("hf_", 30),
        ("eyJ", 40),
        ("tvly-", 20),
    ];
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
        .any(|token| {
            PREFIXES
                .iter()
                .any(|(prefix, min)| token.len() >= *min && token.starts_with(prefix))
        })
}

/// Splits one oversized block at line ends, and an oversized line at characters.
fn split_long(block: &str) -> Vec<String> {
    if block.chars().count() <= MAX_CHARS {
        return vec![block.to_string()];
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut size = 0;
    for line in block.lines() {
        let mut rest: Vec<char> = line.chars().collect();
        if size > 0 && size + 1 + rest.len() > MAX_CHARS {
            parts.push(std::mem::take(&mut current));
            size = 0;
        }
        if size > 0 {
            current.push('\n');
            size += 1;
        }
        while size + rest.len() > MAX_CHARS {
            let tail = rest.split_off(MAX_CHARS - size);
            current.extend(rest);
            parts.push(std::mem::take(&mut current));
            size = 0;
            rest = tail;
        }
        size += rest.len();
        current.extend(rest);
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

/// A block that looks like it holds a credential stays whole, so the check
/// on its chunk sees all of it and every part is withheld.
fn flush<'a>(block: &mut Vec<&'a str>, sections: &mut [(Option<&'a str>, Vec<String>)]) {
    if !block.is_empty() {
        let joined = block.join("\n");
        if let Some(section) = sections.last_mut() {
            if looks_secret(&joined) {
                section.1.push(joined);
            } else {
                section.1.extend(split_long(&joined));
            }
        }
        block.clear();
    }
}

/// The chunks of one memory file, or the reason the file is skipped.
/// The body splits at Markdown headings and blank lines, never at fixed
/// offsets, so an edit changes only the chunks of its own section.
pub fn chunk_file(project: &str, file_name: &str, text: &str) -> Result<Vec<Chunk>, &'static str> {
    let lines = memory::lines_of(text);
    let front = memory::frontmatter(&lines);
    if let Some(reason) = skip_reason(file_name, &lines) {
        return Err(reason);
    }
    let stem = file_name.strip_suffix(".md").unwrap_or(file_name);
    let mut title = format!("{stem} [{project}]");
    if let Some(description) = &front.description {
        title.push_str(": ");
        title.push_str(description);
    }
    let body = &lines[front.body_start.min(lines.len())..];
    Ok(chunk_body(title, body, front.description.is_some()))
}

/// The chunks of one wiki page, or why it is never sent: gated pages, the
/// wiki's own index files, and pages whose frontmatter does not close.
pub fn chunk_page(file_name: &str, text: &str) -> Result<Vec<Chunk>, &'static str> {
    let lines = memory::lines_of(text);
    let front = memory::frontmatter(&lines);
    if let Some(reason) = memory::wiki_skip_reason(file_name, &lines) {
        return Err(reason);
    }
    let slug = file_name.strip_suffix(".md").unwrap_or(file_name);
    let mut title = match &front.title {
        Some(name) => format!("{name} [wiki:{slug}]"),
        None => format!("{slug} [wiki]"),
    };
    if let Some(summary) = &front.summary {
        title.push_str(": ");
        title.push_str(summary);
    }
    let body = &lines[front.body_start.min(lines.len())..];
    let described = front.title.is_some() || front.summary.is_some();
    Ok(chunk_body(title, body, described))
}

/// Splits a body (the lines after the frontmatter) into chunks that all carry
/// `title`. A file with no body still gets one chunk when its frontmatter
/// describes it.
fn chunk_body(title: String, body: &[&str], described: bool) -> Vec<Chunk> {
    // Sections: a heading line (or none, before the first) and its blocks.
    let mut sections: Vec<(Option<&str>, Vec<String>)> = vec![(None, Vec::new())];
    let mut block: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in body.iter().copied() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            block.push(line);
        } else if fenced {
            block.push(line);
        } else if line.starts_with('#') {
            flush(&mut block, &mut sections);
            sections.push((Some(line), Vec::new()));
        } else if line.trim().is_empty() {
            flush(&mut block, &mut sections);
        } else {
            block.push(line);
        }
    }
    flush(&mut block, &mut sections);

    let mut texts: Vec<String> = Vec::new();
    for (heading, blocks) in sections {
        let mut current = String::new();
        let mut emit = |current: &mut String| {
            if !current.is_empty() {
                texts.push(match heading {
                    Some(heading) => format!("{heading}\n{current}"),
                    None => std::mem::take(current),
                });
                current.clear();
            }
        };
        for block in blocks {
            if !current.is_empty() && current.len() + block.len() + 2 > TARGET_CHARS {
                emit(&mut current);
            }
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(&block);
        }
        emit(&mut current);
    }
    if texts.is_empty() && described {
        texts.push(String::new());
    }

    let mut seen = HashSet::new();
    let mut chunks = Vec::new();
    for text in texts {
        let sha = passage_sha(&title, &text);
        if seen.insert(sha.clone()) {
            let withheld = looks_secret(&text) || looks_secret(&title);
            chunks.push(Chunk {
                title: title.clone(),
                text,
                sha,
                withheld,
            });
        }
    }
    chunks
}

/// Opens the index file for the memory tables without touching the transcript
/// schema, which another dejavu version may own.
pub fn open_store(path: &str) -> Result<Connection, String> {
    if let Some(parent) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{error}: {}", parent.display()))?;
    }
    let database = Connection::open(path).map_err(sql)?;
    database
        .busy_timeout(Duration::from_secs(10))
        .map_err(sql)?;
    database
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .map_err(sql)?;
    database
        .execute_batch(
            "PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS memory_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS memory_files (
    path TEXT PRIMARY KEY,
    root TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    skipped TEXT
  );
CREATE TABLE IF NOT EXISTS memory_chunks (
    id INTEGER PRIMARY KEY,
    root TEXT NOT NULL,
    path TEXT NOT NULL,
    chunk_no INTEGER NOT NULL,
    content_sha TEXT NOT NULL,
    title TEXT NOT NULL,
    text TEXT NOT NULL,
    status TEXT NOT NULL,
    batch_id TEXT,
    batch_pos INTEGER,
    model TEXT,
    dims INTEGER,
    vec BLOB,
    updated_at INTEGER NOT NULL,
    UNIQUE (path, content_sha)
  );
CREATE INDEX IF NOT EXISTS memory_chunks_status ON memory_chunks (status);
CREATE TABLE IF NOT EXISTS memory_embed_batches (
    batch_id TEXT PRIMARY KEY,
    submitted_at INTEGER NOT NULL,
    chunk_count INTEGER NOT NULL,
    model TEXT NOT NULL,
    dims INTEGER NOT NULL
  );",
        )
        .map_err(sql)?;
    rehash_passages(&database)?;
    Ok(database)
}

/// A passage's identity within its file: the hash of its text alone, so a
/// change to the file's title, summary or description re-embeds nothing (the
/// passage keeps the vector made with the old one). A passage with no text
/// is the description itself, so it hashes the title. The `text\0` and
/// `title\0` prefixes keep the two kinds, and the title-and-text hashes of
/// indexes written before 2026-11-23, from ever naming the same passage.
fn passage_sha(title: &str, text: &str) -> String {
    let keyed = if text.is_empty() {
        format!("title\0{title}")
    } else {
        format!("text\0{text}")
    };
    hex(&Sha256::digest(keyed.as_bytes()))
}

/// Moves rows hashed with their title (before 2026-11-23) to [`passage_sha`]
/// in place, so their vectors are kept instead of re-embedded. The new keys
/// share no value with the old ones, so no update collides with a row not yet
/// moved. Withheld rows store no text; the next sync replaces them, and they
/// hold no vector. A row an older dejavu writes later keeps an old key, which
/// no passage matches, so the next sync replaces it.
fn rehash_passages(database: &Connection) -> Result<(), String> {
    const DONE: &str = "passage_sha_text";
    if meta_get(database, DONE)?.is_some() {
        return Ok(());
    }
    database.execute_batch("BEGIN IMMEDIATE").map_err(sql)?;
    let moved = (|| -> Result<(), String> {
        // Another process may have moved them while this one waited for the lock.
        if meta_get(database, DONE)?.is_some() {
            return Ok(());
        }
        let rows: Vec<(i64, String, String)> = {
            let mut statement = database
                .prepare(&format!(
                    "SELECT id, title, text FROM memory_chunks WHERE status != {}",
                    ChunkStatus::Withheld.sql()
                ))
                .map_err(sql)?;
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let mut update = database
            .prepare("UPDATE memory_chunks SET content_sha = ? WHERE id = ?")
            .map_err(sql)?;
        for (id, title, text) in rows {
            update
                .execute(params![passage_sha(&title, &text), id])
                .map_err(sql)?;
        }
        meta_set(database, DONE, "1")
    })();
    match moved {
        Ok(()) => database.execute_batch("COMMIT").map_err(sql),
        Err(error) => {
            let _ = database.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

pub fn meta_get(database: &Connection, key: &str) -> Result<Option<String>, String> {
    database
        .query_row(
            "SELECT value FROM memory_meta WHERE key = ?",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)
}

pub fn meta_set(database: &Connection, key: &str, value: &str) -> Result<(), String> {
    database
        .execute(
            "INSERT INTO memory_meta (key, value) VALUES (?, ?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )
        .map(|_| ())
        .map_err(sql)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStats {
    pub files: usize,
    pub changed_files: usize,
    pub removed_files: usize,
    pub chunks_added: usize,
    pub chunks_removed: usize,
}

/// Brings the chunk table in line with the memory files under `root` and,
/// given the wiki's page directory, its pages. Local only: nothing is sent.
/// Unchanged files (same size and mtime) are not read.
pub fn sync(
    database: &mut Connection,
    root: &str,
    wiki: Option<&str>,
    rules: &Rules,
    store: &dyn MemoryStore,
    now_ms: i64,
) -> Result<SyncStats, String> {
    let mut stats = sync_root(
        database,
        root,
        &memory::memory_files_beside_wiki(root, wiki, store)?,
        rules,
        store,
        now_ms,
    )?;
    if let Some(pages) = wiki {
        let listed = match memory::wiki_pages(pages, store)? {
            Some(listed) => listed,
            None => {
                let cached: bool = database
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM memory_files WHERE root = ?)",
                        [pages],
                        |row| row.get(0),
                    )
                    .map_err(sql)?;
                if cached {
                    return Err(format!("wiki page directory is unavailable: {pages}"));
                }
                return Ok(stats);
            }
        };
        let pages = sync_root(database, pages, &listed, rules, store, now_ms)?;
        stats.files += pages.files;
        stats.changed_files += pages.changed_files;
        stats.removed_files += pages.removed_files;
        stats.chunks_added += pages.chunks_added;
        stats.chunks_removed += pages.chunks_removed;
    }
    Ok(stats)
}

/// Syncs the files listed under one root: memory files or wiki pages.
/// `off` and `freeze` rules leave a file's rows alone and do not record its
/// size and mtime, so the file syncs as changed once the rule is removed; a
/// frozen file that becomes gated still loses its rows. A `skip` rule drops
/// the rows and records the file as skipped for [`IGNORED`].
fn sync_root(
    database: &mut Connection,
    root: &str,
    files: &[MemoryFile],
    rules: &Rules,
    store: &dyn MemoryStore,
    now_ms: i64,
) -> Result<SyncStats, String> {
    // path -> (size, mtime, skip reason)
    let mut known: HashMap<String, (i64, i64, Option<String>)> = HashMap::new();
    {
        let mut statement = database
            .prepare("SELECT path, size, mtime_ns, skipped FROM memory_files WHERE root = ?")
            .map_err(sql)?;
        let rows = statement
            .query_map([root], |row| {
                Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
            })
            .map_err(sql)?;
        for row in rows {
            let (path, known_file): (String, (i64, i64, Option<String>)) = row.map_err(sql)?;
            known.insert(path, known_file);
        }
    }
    let mut stats = SyncStats {
        files: files.len(),
        ..SyncStats::default()
    };
    let mut seen = HashSet::new();
    let mut changes = Vec::new();
    let mut off = HashSet::new();
    for file in files {
        // A path that looks like it holds a credential is never stored, not even as a
        // skipped file; rows an older version stored for it go with the removed files.
        if looks_secret(&file.path) {
            continue;
        }
        seen.insert(file.path.as_str());
        let stat = store
            .stat(&file.path)
            .map(|(size, mtime)| (i64::try_from(size).unwrap_or(i64::MAX), mtime));
        let known_file = known.get(&file.path);
        let unchanged =
            stat.is_some() && known_file.map(|(size, mtime, _)| (*size, *mtime)) == stat;
        let recorded = |reason: &str| {
            known_file.is_some_and(|(_, _, skipped)| skipped.as_deref() == Some(reason))
        };
        // Indexed with no skip reason: an unchanged file needs no read. A file last
        // skipped (gated, unreadable, ignored) is read again, as it may read fine now.
        let clean = known_file.is_some_and(|(_, _, skipped)| skipped.is_none());
        let action = rules.action_for(file);
        let chunks = match (action, file.source) {
            (Some(Action::Off), Source::Memory) => {
                off.insert(file.path.as_str());
                continue;
            }
            // Even an `off` wiki page is still gate-checked so a newly gated page loses its rows at rest.
            (Some(Action::Off), Source::Wiki) => match store.read(&file.path) {
                Ok(text) => match memory::wiki_skip_reason(&file.name, &memory::lines_of(&text)) {
                    None => {
                        off.insert(file.path.as_str());
                        continue;
                    }
                    Some(reason) => Err(reason),
                },
                Err(_) => Err("unreadable"),
            },
            (Some(Action::Skip), _) => Err(IGNORED),
            (_, Source::Memory) => {
                if unchanged && clean {
                    continue;
                }
                // An unreadable file keeps its rows until it reads again or disappears.
                let Ok(text) = store.read(&file.path) else {
                    continue;
                };
                if action == Some(Action::Freeze)
                    && skip_reason(&file.name, &memory::lines_of(&text)).is_none()
                {
                    continue;
                }
                chunk_file(&file.project, &file.name, &text)
            }
            // Every page is read and its gate checked on each sync, whatever
            // its size, mtime, or rule say; a page that is gated, malformed,
            // or unreadable loses its rows.
            (_, Source::Wiki) => match store.read(&file.path) {
                Ok(text) => match memory::wiki_skip_reason(&file.name, &memory::lines_of(&text)) {
                    None if action == Some(Action::Freeze) => continue,
                    None if unchanged && clean => continue,
                    None => chunk_page(&file.name, &text),
                    Some(reason) => Err(reason),
                },
                Err(_) => Err("unreadable"),
            },
        };
        // Already recorded as skipped for this reason: no rows left.
        if let Err(reason) = chunks
            && unchanged
            && recorded(reason)
        {
            continue;
        }
        changes.push((file, stat, chunks));
    }
    let removed: Vec<&String> = known
        .keys()
        .filter(|path| !seen.contains(path.as_str()))
        .collect();
    // Passages of an `off` file still waiting for a vector are never sent.
    let unsent_off: Vec<String> = if off.is_empty() {
        Vec::new()
    } else {
        let mut statement = database
            .prepare(&format!(
                "SELECT DISTINCT path FROM memory_chunks
                 WHERE root = ? AND status IN ({})",
                sql_list(&ChunkStatus::UNSENT)
            ))
            .map_err(sql)?;
        let paths = statement
            .query_map([root], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        paths
            .into_iter()
            .filter(|path| off.contains(path.as_str()))
            .collect()
    };
    if changes.is_empty() && removed.is_empty() && unsent_off.is_empty() {
        return Ok(stats);
    }

    let drop_unsent = format!(
        "DELETE FROM memory_chunks WHERE path = ? AND status IN ({})",
        sql_list(&ChunkStatus::UNSENT)
    );
    // IMMEDIATE takes the write lock before any check below, so a sync in another
    // process cannot commit between the re-stat and this one's writes.
    let transaction = database
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)?;
    for path in &unsent_off {
        stats.chunks_removed += transaction.execute(&drop_unsent, [path]).map_err(sql)?;
        // Forget its size and mtime, so the file is chunked again once the rule goes.
        transaction
            .execute(
                "UPDATE memory_files SET size = -1, mtime_ns = -1 WHERE path = ?",
                [path],
            )
            .map_err(sql)?;
    }
    for path in removed {
        stats.chunks_removed += transaction
            .execute("DELETE FROM memory_chunks WHERE path = ?", [path])
            .map_err(sql)?;
        transaction
            .execute("DELETE FROM memory_files WHERE path = ?", [path])
            .map_err(sql)?;
        stats.removed_files += 1;
    }
    for (file, stat, chunks) in changes {
        // The file changed again after this sync read it (another sync may already
        // have stored the newer text). Its passages still waiting for a vector may hold
        // text the edit took out (a gate, a credential), so they go, and the file is
        // read again by the next sync.
        let now = store
            .stat(&file.path)
            .map(|(size, mtime)| (i64::try_from(size).unwrap_or(i64::MAX), mtime));
        if now != stat {
            stats.chunks_removed += transaction
                .execute(&drop_unsent, [&file.path])
                .map_err(sql)?;
            transaction
                .execute(
                    "UPDATE memory_files SET size = -1, mtime_ns = -1 WHERE path = ?",
                    [&file.path],
                )
                .map_err(sql)?;
            continue;
        }
        let mut existing: HashMap<String, i64> = HashMap::new();
        {
            let mut statement = transaction
                .prepare("SELECT content_sha, id FROM memory_chunks WHERE path = ?")
                .map_err(sql)?;
            let rows = statement
                .query_map([&file.path], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(sql)?;
            for row in rows {
                let (sha, id): (String, i64) = row.map_err(sql)?;
                existing.insert(sha, id);
            }
        }
        let mut touched = false;
        for (number, chunk) in chunks.iter().flatten().enumerate() {
            match existing.remove(&chunk.sha) {
                Some(id) if chunk.withheld => {
                    // Same text, but the title now looks like a credential: keep nothing of it.
                    let changed = transaction
                        .execute(
                            &format!(
                                "UPDATE memory_chunks SET chunk_no = ?, title = '', text = '', status = {to},
                                 vec = NULL, model = NULL, dims = NULL, batch_id = NULL, batch_pos = NULL,
                                 updated_at = ? WHERE id = ? AND {guard}",
                                to = Change::Withhold.target().sql(),
                                guard = Change::Withhold.guard().sql("status")
                            ),
                            params![number as i64, now_ms, id],
                        )
                        .map_err(sql)?;
                    touched |= changed > 0;
                }
                Some(id) => {
                    // Same text: the vector stays and the title is kept current for a later
                    // re-embed. A row withheld for its old title gets its text back and queues.
                    transaction
                        .execute(
                            &format!(
                                "UPDATE memory_chunks SET chunk_no = ?, title = ?,
                                 text = CASE WHEN {guard} THEN ? ELSE text END,
                                 updated_at = CASE WHEN {guard} THEN ? ELSE updated_at END,
                                 status = CASE WHEN {guard} THEN {to} ELSE status END
                                 WHERE id = ?",
                                guard = Change::Unwithhold.guard().sql("status"),
                                to = Change::Unwithhold.target().sql()
                            ),
                            params![number as i64, chunk.title, chunk.text, now_ms, id],
                        )
                        .map_err(sql)?;
                }
                None => {
                    let (change, text) = if chunk.withheld {
                        (Change::WithholdNew, "")
                    } else {
                        (Change::Queue, chunk.text.as_str())
                    };
                    transaction
                        .execute(
                            "INSERT INTO memory_chunks
                             (root, path, chunk_no, content_sha, title, text, status, updated_at)
                             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                            params![
                                root,
                                file.path,
                                number as i64,
                                chunk.sha,
                                if chunk.withheld {
                                    ""
                                } else {
                                    chunk.title.as_str()
                                },
                                text,
                                change.target(),
                                now_ms
                            ],
                        )
                        .map_err(sql)?;
                    stats.chunks_added += 1;
                    touched = true;
                }
            }
        }
        for id in existing.into_values() {
            transaction
                .execute("DELETE FROM memory_chunks WHERE id = ?", [id])
                .map_err(sql)?;
            stats.chunks_removed += 1;
            touched = true;
        }
        stats.changed_files += usize::from(touched);
        let (size, mtime) = stat.unwrap_or((-1, -1));
        transaction
            .execute(
                "INSERT INTO memory_files (path, root, size, mtime_ns, skipped) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (path) DO UPDATE SET root = excluded.root, size = excluded.size,
                 mtime_ns = excluded.mtime_ns, skipped = excluded.skipped",
                params![file.path, root, size, mtime, chunks.as_ref().err()],
            )
            .map_err(sql)?;
    }
    transaction.commit().map_err(sql)?;
    Ok(stats)
}

fn blob(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// Stores a vector on the row that still holds the text it was made from:
/// same id, same `content_sha`, and the status it had when it was read. A
/// sync in another process may delete the row meanwhile and reuse its id.
/// Returns false when the row no longer matches and nothing was stored.
fn store_vector(
    database: &Connection,
    row: &RowKey,
    vector: &[f32],
    embedder: &dyn Embedder,
    now_ms: i64,
) -> Result<bool, String> {
    let change = Change::Collect;
    debug_assert!(
        change.guard().allows(row.status),
        "{change:?} from {:?}",
        row.status
    );
    database
        .execute(
            "UPDATE memory_chunks SET status = ?, vec = ?, model = ?, dims = ?,
             batch_id = NULL, batch_pos = NULL, updated_at = ?
             WHERE id = ? AND path = ? AND content_sha = ? AND status = ?",
            params![
                change.target(),
                blob(vector),
                embedder.model(),
                embedder.dims() as i64,
                now_ms,
                row.id,
                row.path,
                row.sha,
                row.status
            ],
        )
        .map(|changed| changed == 1)
        .map_err(sql)
}

pub struct AdvanceOptions<'a> {
    pub now_ms: i64,
    /// Embed everything through the standard endpoint now instead of batching.
    pub immediate: bool,
    pub timeout: Duration,
    /// Total passage attempts across both transports, including retries. The query is separate.
    pub passage_budget: Option<usize>,
    /// How long to wait before retrying a rate-limited (HTTP 429) standard
    /// request, up to `RATE_LIMIT_RETRIES` times in a row. `None` stops at the
    /// first one, as a search must.
    pub rate_limit_wait: Option<Duration>,
    /// Called with (embedded so far, total) during standard-endpoint work.
    pub progress: Option<&'a dyn Fn(usize, usize)>,
    /// Only queued rows under these roots are sent: the memory root and wiki
    /// page directory this invocation synced. Finished batches are collected
    /// whatever their roots.
    pub roots: &'a [&'a str],
    /// Rows of files an `off` or `skip` rule covers are never sent.
    pub rules: &'a Rules,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvanceStats {
    /// Vectors stored from finished batches.
    pub collected: usize,
    /// Vectors stored from the standard endpoint.
    pub embedded: usize,
    /// Chunks queued on the batch API in this run.
    pub submitted: usize,
    /// Results dropped because their chunk was edited or removed meanwhile.
    pub discarded: usize,
    /// Chunks the provider rejected; they stay searchable by keyword.
    pub failed: usize,
    pub notes: Vec<String>,
}

/// What identifies a queued chunk's text: a write lands only while all four
/// match. The path guards against SQLite reusing a deleted row's id for
/// another file's passage with the same text.
struct RowKey {
    id: i64,
    path: String,
    sha: String,
    status: ChunkStatus,
}

struct Row {
    key: RowKey,
    title: String,
    text: String,
}

/// Queued rows under `options.roots`, minus those of files an `off` or
/// `skip` rule covers: whatever requeued them (a model change, a failed
/// batch, `--retry-failed`), their text is never sent. A wiki slug rule is
/// checked against every row, so it also holds back a memory file of that name.
fn rows_with_status(
    database: &Connection,
    statuses: &[ChunkStatus],
    options: &AdvanceOptions,
    limit: usize,
) -> Result<Vec<Row>, String> {
    let marks = |n: usize| vec!["?"; n].join(", ");
    let mut statement = database
        .prepare(&format!(
            "SELECT id, content_sha, status, title, text, path FROM memory_chunks
             WHERE status IN ({}) AND root IN ({}) ORDER BY id",
            marks(statuses.len()),
            marks(options.roots.len())
        ))
        .map_err(sql)?;
    let held_back = |path: &str| {
        [Source::Memory, Source::Wiki].into_iter().any(|source| {
            matches!(
                options.rules.action(path, source),
                Some(Action::Off | Action::Skip)
            )
        })
    };
    let mut rows = Vec::new();
    let mut query = statement
        .query(rusqlite::params_from_iter(
            statuses
                .iter()
                .map(|status| status.as_str())
                .chain(options.roots.iter().copied()),
        ))
        .map_err(sql)?;
    while rows.len() < limit {
        let Some(row) = query.next().map_err(sql)? else {
            break;
        };
        let path: String = row.get(5).map_err(sql)?;
        if held_back(&path) {
            continue;
        }
        rows.push(Row {
            key: RowKey {
                id: row.get(0).map_err(sql)?,
                path,
                sha: row.get(1).map_err(sql)?,
                status: row.get(2).map_err(sql)?,
            },
            title: row.get(3).map_err(sql)?,
            text: row.get(4).map_err(sql)?,
        });
    }
    Ok(rows)
}

fn mark_failed(database: &Connection, row: &RowKey, embedder: &dyn Embedder) -> Result<(), String> {
    let change = Change::Fail;
    debug_assert!(
        change.guard().allows(row.status),
        "{change:?} from {:?}",
        row.status
    );
    database
        .execute(
            "UPDATE memory_chunks SET status = ?, vec = NULL, model = ?, dims = ?,
             batch_id = NULL, batch_pos = NULL
             WHERE id = ? AND path = ? AND content_sha = ? AND status = ?",
            params![
                change.target(),
                embedder.model(),
                embedder.dims() as i64,
                row.id,
                row.path,
                row.sha,
                row.status
            ],
        )
        .map(|_| ())
        .map_err(sql)
}

/// Embeds rows through the standard endpoint. Returns false when a transient
/// or account-level error stopped the run; the remaining rows keep their state.
fn embed_rows(
    database: &Connection,
    embedder: &dyn Embedder,
    rows: &[&Row],
    options: &AdvanceOptions,
    stats: &mut AdvanceStats,
    remaining: &mut usize,
) -> Result<bool, String> {
    let document = |row: &Row| embed::format_document(embedder.model(), &row.title, &row.text);
    let total = rows.len();
    let mut finished = 0;
    for chunk in rows.chunks(STANDARD_GROUP) {
        if *remaining == 0 {
            return Ok(false);
        }
        let chunk = &chunk[..chunk.len().min(*remaining)];
        if !keep_lease(database, stats)? {
            return Ok(false);
        }
        let mut group = still_queued(database, chunk.iter().copied(), stats)?;
        let mut texts: Vec<String> = group.iter().map(|row| document(row)).collect();
        let mut outcome = if group.is_empty() {
            Ok(Vec::new())
        } else {
            *remaining -= texts.len();
            embedder.embed(&texts, options.timeout)
        };
        for _ in 0..RATE_LIMIT_RETRIES {
            match (&outcome, options.rate_limit_wait) {
                (Err(error), Some(wait)) if error.status == Some(429) => {
                    std::thread::sleep(wait);
                    if !keep_lease(database, stats)? {
                        return Ok(false);
                    }
                    // A sync during the wait may have edited, removed or withheld a row.
                    group = still_queued(database, group, stats)?;
                    if group.len() > *remaining {
                        return Ok(false);
                    }
                    texts = group.iter().map(|row| document(row)).collect();
                    outcome = if group.is_empty() {
                        Ok(Vec::new())
                    } else {
                        *remaining -= texts.len();
                        embedder.embed(&texts, options.timeout)
                    };
                }
                _ => break,
            }
        }
        match outcome {
            Ok(vectors) => {
                for (row, vector) in group.iter().zip(&vectors) {
                    if store_vector(database, &row.key, vector, embedder, options.now_ms)? {
                        stats.embedded += 1;
                    } else {
                        stats.discarded += 1;
                    }
                }
            }
            // A rejected request may be one bad text: find it, keep the rest.
            Err(EmbedError {
                retryable: false,
                status: Some(400),
                ..
            }) if group.len() > 1 => {
                for &row in &group {
                    if !keep_lease(database, stats)? {
                        return Ok(false);
                    }
                    if still_queued(database, [row], stats)?.is_empty() {
                        continue;
                    }
                    if *remaining == 0 {
                        return Ok(false);
                    }
                    *remaining -= 1;
                    match embedder.embed(&[document(row)], options.timeout) {
                        Ok(vectors) => {
                            if store_vector(
                                database,
                                &row.key,
                                &vectors[0],
                                embedder,
                                options.now_ms,
                            )? {
                                stats.embedded += 1;
                            } else {
                                stats.discarded += 1;
                            }
                        }
                        Err(EmbedError {
                            retryable: false,
                            status: Some(400),
                            ..
                        }) => {
                            mark_failed(database, &row.key, embedder)?;
                            stats.failed += 1;
                        }
                        Err(error) => {
                            stats.notes.push(error.message);
                            return Ok(false);
                        }
                    }
                }
            }
            Err(EmbedError {
                retryable: false,
                status: Some(400),
                ..
            }) => {
                mark_failed(database, &group[0].key, embedder)?;
                stats.failed += 1;
            }
            Err(error) => {
                stats.notes.push(error.message);
                return Ok(false);
            }
        }
        finished += chunk.len();
        if let Some(progress) = options.progress {
            progress(finished, total);
        }
    }
    Ok(finished == total)
}

/// The rows still queued as they were read: same id, text hash and status.
/// A sync in another process may have edited, removed or withheld a row since
/// (a title that turned credential-like, a gate); its text is not sent.
fn still_queued<'a>(
    database: &Connection,
    rows: impl IntoIterator<Item = &'a Row>,
    stats: &mut AdvanceStats,
) -> Result<Vec<&'a Row>, String> {
    let mut statement = database
        .prepare_cached(
            "SELECT 1 FROM memory_chunks
             WHERE id = ? AND path = ? AND content_sha = ? AND status = ?",
        )
        .map_err(sql)?;
    let mut live = Vec::new();
    for row in rows {
        if statement
            .exists(params![
                row.key.id,
                row.key.path,
                row.key.sha,
                row.key.status
            ])
            .map_err(sql)?
        {
            live.push(row);
        } else {
            stats.discarded += 1;
        }
    }
    Ok(live)
}

/// Takes a batch's rows back from the provider ([`Change::Release`] or
/// [`Change::Cancel`]) and forgets the batch.
fn release_batch(database: &Connection, batch: &str, change: Change) -> Result<(), String> {
    database
        .execute(
            &format!(
                "UPDATE memory_chunks SET status = ?, batch_id = NULL, batch_pos = NULL
                 WHERE batch_id = ? AND {}",
                change.guard().sql("status")
            ),
            params![change.target(), batch],
        )
        .map_err(sql)?;
    database
        .execute(
            "DELETE FROM memory_embed_batches WHERE batch_id = ?",
            [batch],
        )
        .map(|_| ())
        .map_err(sql)
}

/// One process at a time moves the queue: the holder of the [`Lease`] in this
/// `memory_meta` row. The holder renews it before each provider call and
/// stops when it finds the lease gone. A holder that died without releasing
/// it (killed, crashed) loses it to the next process at once; otherwise it
/// expires. It outlasts the longest single call (a pool of keys that each
/// time out). Every write is a compare-and-swap on the value read, so of two
/// processes acting on the same lease only one succeeds.
const LEASE_KEY: &str = "advance_lease";
const LEASE_MS: i64 = 30 * 60 * 1000;
const LEASE_HELD: &str = "another dejavu process is embedding memory; skipped";
const LEASE_LOST: &str = "another dejavu process took over embedding; stopped";

fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// The advance lease, stored as `<expiry ms>:<pid>` (the format dejavu 0.7.1
/// writes). Wall-clock time, not `AdvanceOptions::now_ms`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    expires_ms: i64,
    /// The text after the first `:` (all of it without one), compared as
    /// text for ownership, as 0.7.1 did, and read as a pid only to probe
    /// whether its process is gone.
    holder: String,
}

/// Who holds the advance lease, seen from this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// No lease is stored.
    Free,
    /// This process holds it. Once it `lapsed`, another process may have taken
    /// it over and done the work this one has in hand.
    Mine { lapsed: bool },
    /// Another process holds it, and neither has it expired nor is that
    /// process known to be gone.
    Held,
    /// Another process holds it and the system confirms that process is gone.
    HeldByDeadProcess,
    /// Another process held it and it expired.
    Expired,
}

/// The integer SQLite's `CAST(text AS INTEGER)` reads, which is how 0.7.1
/// read the lease expiry: leading spaces, an optional sign and the digits
/// after it, the rest ignored, clamped to `i64`; 0 without digits.
fn sqlite_integer(text: &str) -> i64 {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i64, |value, digit| {
            let digit = i64::from(digit - b'0');
            if negative {
                value.saturating_mul(10).saturating_sub(digit)
            } else {
                value.saturating_mul(10).saturating_add(digit)
            }
        })
}

impl Lease {
    /// A lease for this process, from `now` for [`LEASE_MS`].
    fn mine(now: i64) -> Self {
        Self {
            expires_ms: now + LEASE_MS,
            holder: std::process::id().to_string(),
        }
    }

    /// Reads a stored lease as 0.7.1's SQL did. An expiry with no leading
    /// number reads as 0, so such a lease counts as expired.
    fn parse(value: &str) -> Self {
        Self {
            expires_ms: sqlite_integer(value),
            holder: value
                .split_once(':')
                .map_or(value, |(_, holder)| holder)
                .to_string(),
        }
    }

    /// Who holds the stored lease `value` at `now`. The index lives on this
    /// machine, so a holder's pid is a local process; it is probed only for a
    /// lease another process holds that has not expired.
    fn holder(value: Option<&str>, now: i64) -> Holder {
        let Some(lease) = value.map(Self::parse) else {
            return Holder::Free;
        };
        let lapsed = lease.expires_ms < now;
        if lease.holder == std::process::id().to_string() {
            Holder::Mine { lapsed }
        } else if lapsed {
            Holder::Expired
        } else if lease.holder.parse::<u32>().is_ok_and(process_gone) {
            Holder::HeldByDeadProcess
        } else {
            Holder::Held
        }
    }
}

impl std::fmt::Display for Lease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.expires_ms, self.holder)
    }
}

/// Stores `next` in place of the lease value `stored` (`None`: no lease), only
/// while the row still reads that. False when another process changed it.
fn swap_lease(database: &Connection, stored: Option<&str>, next: &Lease) -> Result<bool, String> {
    let changed = match stored {
        None => database.execute(
            "INSERT INTO memory_meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO NOTHING",
            params![LEASE_KEY, next.to_string()],
        ),
        Some(stored) => database.execute(
            "UPDATE memory_meta SET value = ?2 WHERE key = ?1 AND value = ?3",
            params![LEASE_KEY, next.to_string(), stored],
        ),
    };
    changed.map(|changed| changed == 1).map_err(sql)
}

/// Takes or renews the advance lease. False while another live process holds
/// a lease that has not expired, or when another process took it first.
fn take_lease(database: &Connection) -> Result<bool, String> {
    let now = wall_ms();
    let stored = meta_get(database, LEASE_KEY)?;
    match Lease::holder(stored.as_deref(), now) {
        Holder::Held => Ok(false),
        Holder::Free | Holder::Mine { .. } | Holder::HeldByDeadProcess | Holder::Expired => {
            swap_lease(database, stored.as_deref(), &Lease::mine(now))
        }
    }
}

/// Whether the system confirms that no local process has this id. Anything
/// else (a live process, a failed or unrecognized probe) is false, so the
/// lease then waits for its expiry as before.
fn process_gone(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .env("LC_ALL", "C")
            .output()
            .is_ok_and(|output| {
                !output.status.success()
                    && String::from_utf8_lossy(&output.stderr).contains("No such process")
            })
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .is_ok_and(|output| {
                let stdout = String::from_utf8_lossy(&output.stdout);
                output.status.success()
                    && stdout.contains("No tasks")
                    && !stdout.contains(&format!("\"{pid}\""))
            })
    }
}

/// Renews the lease before a provider call. Only a lease this process still
/// holds and that has not expired is renewed: once it lapsed, another process
/// may have done the work this one has in hand. False, with a note, then; the
/// caller makes no further calls and drops what it read.
fn keep_lease(database: &Connection, stats: &mut AdvanceStats) -> Result<bool, String> {
    let now = wall_ms();
    let stored = meta_get(database, LEASE_KEY)?;
    let held = match Lease::holder(stored.as_deref(), now) {
        Holder::Mine { lapsed: false } => {
            swap_lease(database, stored.as_deref(), &Lease::mine(now))?
        }
        Holder::Free
        | Holder::Mine { lapsed: true }
        | Holder::Held
        | Holder::HeldByDeadProcess
        | Holder::Expired => false,
    };
    if !held {
        stats.notes.push(LEASE_LOST.into());
    }
    Ok(held)
}

/// Drops the lease if this process holds it, expired or not.
fn release_lease(database: &Connection) -> Result<(), String> {
    let stored = meta_get(database, LEASE_KEY)?;
    match Lease::holder(stored.as_deref(), wall_ms()) {
        Holder::Mine { .. } => database
            .execute(
                "DELETE FROM memory_meta WHERE key = ?1 AND value = ?2",
                params![LEASE_KEY, stored],
            )
            .map(|_| ())
            .map_err(sql),
        Holder::Free | Holder::Held | Holder::HeldByDeadProcess | Holder::Expired => Ok(()),
    }
}

/// A changed model or size makes every stored vector incomparable: cancel
/// batches made for another model and queue every chunk embedded by one.
fn invalidate(database: &Connection, embedder: &dyn Embedder) -> Result<(), String> {
    let model = embedder.model();
    let dims = embedder.dims() as i64;
    let mut stale: Vec<String> = Vec::new();
    {
        let mut statement = database
            .prepare(
                "SELECT batch_id FROM memory_embed_batches WHERE model IS NOT ? OR dims IS NOT ?",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map(params![model, dims], |row| row.get(0))
            .map_err(sql)?;
        for row in rows {
            stale.push(row.map_err(sql)?);
        }
    }
    for batch in stale {
        embedder.cancel_batch(&batch);
        release_batch(database, &batch, Change::Cancel)?;
    }
    database
        .execute(
            &format!(
                "UPDATE memory_chunks SET status = {}, vec = NULL, model = NULL, dims = NULL
                 WHERE {} AND (model IS NOT ? OR dims IS NOT ?)",
                Change::Invalidate.target().sql(),
                Change::Invalidate.guard().sql("status")
            ),
            params![model, dims],
        )
        .map(|_| ())
        .map_err(sql)
}

/// Moves the queue forward: collects finished batches, re-embeds what a batch
/// failed to deliver, and submits pending chunks. Every provider error is
/// reported in `notes` and leaves the affected rows queued. While another
/// process is doing this, it returns at once with a note.
pub fn advance(
    database: &Connection,
    embedder: &dyn Embedder,
    options: &AdvanceOptions,
) -> Result<AdvanceStats, String> {
    if !take_lease(database)? {
        return Ok(AdvanceStats {
            notes: vec![LEASE_HELD.into()],
            ..AdvanceStats::default()
        });
    }
    let advanced = advance_leased(database, embedder, options);
    let released = release_lease(database);
    let stats = advanced?;
    released?;
    Ok(stats)
}

fn advance_leased(
    database: &Connection,
    embedder: &dyn Embedder,
    options: &AdvanceOptions,
) -> Result<AdvanceStats, String> {
    let mut stats = AdvanceStats::default();
    let model = embedder.model();
    let dims = embedder.dims() as i64;
    invalidate(database, embedder)?;

    let mut batches: Vec<(String, i64)> = Vec::new();
    {
        let mut statement = database
            .prepare(
                "SELECT batch_id, submitted_at FROM memory_embed_batches ORDER BY submitted_at",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(sql)?;
        for row in rows {
            batches.push(row.map_err(sql)?);
        }
    }
    for (batch, submitted_at) in batches {
        if !keep_lease(database, &mut stats)? {
            return Ok(stats);
        }
        let late = options.now_ms - submitted_at > BATCH_PATIENCE_MS;
        match embedder.poll_batch(&batch) {
            // Still running, or unreadable for now: wait, but not past a day.
            Ok(BatchPoll::Running)
            | Err(EmbedError {
                retryable: true, ..
            }) if late => {
                embedder.cancel_batch(&batch);
                release_batch(database, &batch, Change::Release)?;
                stats.notes.push(format!(
                    "{batch} was not done after 24 h; re-embedding its chunks now"
                ));
            }
            Ok(BatchPoll::Running) => {}
            Ok(BatchPoll::Done(results)) => {
                let answered = format!(
                    "SELECT id, content_sha, path FROM memory_chunks
                     WHERE batch_id = ? AND batch_pos = ? AND status = {}",
                    ChunkStatus::Submitted.sql()
                );
                for (position, result) in results.iter().enumerate() {
                    // The row is gone when its text changed while the batch was out.
                    let key: Option<RowKey> = database
                        .query_row(&answered, params![batch, position as i64], |row| {
                            Ok(RowKey {
                                id: row.get(0)?,
                                path: row.get(2)?,
                                sha: row.get(1)?,
                                status: ChunkStatus::Submitted,
                            })
                        })
                        .optional()
                        .map_err(sql)?;
                    match (key, result) {
                        (Some(key), Ok(vector)) => {
                            if store_vector(database, &key, vector, embedder, options.now_ms)? {
                                stats.collected += 1;
                            } else {
                                stats.discarded += 1;
                            }
                        }
                        (Some(_), Err(_)) => {}
                        (None, _) => stats.discarded += 1,
                    }
                }
                // Rows the batch answered with an error, or not at all.
                release_batch(database, &batch, Change::Release)?;
            }
            Ok(BatchPoll::Failed(reason)) => {
                release_batch(database, &batch, Change::Release)?;
                stats.notes.push(format!(
                    "{batch} failed ({reason}); re-embedding its chunks now"
                ));
            }
            // A batch that can never be read again (deleted, 404): give up on it.
            Err(error) if !error.retryable => {
                release_batch(database, &batch, Change::Release)?;
                stats.notes.push(format!(
                    "{batch} could not be read ({}); re-embedding its chunks now",
                    error
                        .status
                        .map_or(error.message, |status| format!("HTTP {status}"))
                ));
            }
            Err(error) => stats.notes.push(error.message),
        }
    }

    let batching = embedder.batch_supported() && !options.immediate;
    let mut remaining = options.passage_budget.unwrap_or(usize::MAX);
    let standard = rows_with_status(
        database,
        if batching {
            &[ChunkStatus::Retry]
        } else {
            &[ChunkStatus::Retry, ChunkStatus::Pending]
        },
        options,
        remaining,
    )?;
    let standard: Vec<&Row> = standard.iter().collect();
    if !embed_rows(
        database,
        embedder,
        &standard,
        options,
        &mut stats,
        &mut remaining,
    )? || !batching
        || remaining == 0
    {
        return Ok(stats);
    }

    let pending = rows_with_status(database, &[ChunkStatus::Pending], options, remaining)?;
    let submit = format!(
        "UPDATE memory_chunks SET status = {}, batch_id = ?, batch_pos = ?
         WHERE id = ? AND path = ? AND content_sha = ? AND {}",
        Change::Submit.target().sql(),
        Change::Submit.guard().sql("status")
    );
    let mut start = 0;
    while start < pending.len() {
        let mut end = start;
        let mut bytes = 0;
        // Leave room for a standard fallback if the key rejects its first batch.
        let cap = if start == 0 && options.passage_budget.is_some() {
            BATCH_CHUNKS.min(remaining.div_ceil(2))
        } else {
            BATCH_CHUNKS.min(remaining)
        };
        while end < pending.len() && end - start < cap {
            bytes += pending[end].title.len() + pending[end].text.len();
            if end > start && bytes > BATCH_BYTES {
                break;
            }
            end += 1;
        }
        let first = start;
        start = end;
        if !keep_lease(database, &mut stats)? {
            break;
        }
        let group = still_queued(database, &pending[first..end], &mut stats)?;
        if group.is_empty() {
            continue;
        }
        let texts: Vec<String> = group
            .iter()
            .map(|row| embed::format_document(model, &row.title, &row.text))
            .collect();
        remaining -= texts.len();
        match embedder.submit_batch(&texts) {
            Ok(batch) => {
                let transaction = database.unchecked_transaction().map_err(sql)?;
                transaction
                    .execute(
                        "INSERT INTO memory_embed_batches (batch_id, submitted_at, chunk_count, model, dims)
                         VALUES (?, ?, ?, ?, ?)",
                        params![batch, options.now_ms, group.len() as i64, model, dims],
                    )
                    .map_err(sql)?;
                for (position, row) in group.iter().enumerate() {
                    transaction
                        .execute(
                            &submit,
                            params![
                                batch,
                                position as i64,
                                row.key.id,
                                row.key.path,
                                row.key.sha
                            ],
                        )
                        .map_err(sql)?;
                }
                transaction.commit().map_err(sql)?;
                stats.submitted += group.len();
            }
            Err(error) if error.retryable => {
                stats.notes.push(error.message);
                break;
            }
            // The key or model has no batch API (Gemini's free tier, for one):
            // the rest of this run uses the standard endpoint.
            Err(error) => {
                stats.notes.push(format!(
                    "batch API unavailable ({}); used the standard endpoint",
                    error
                        .status
                        .map_or(error.message, |status| format!("HTTP {status}"))
                ));
                // The rows this batch dropped as no longer queued are not tried again.
                let rest: Vec<&Row> = group.iter().copied().chain(&pending[end..]).collect();
                embed_rows(
                    database,
                    embedder,
                    &rest,
                    options,
                    &mut stats,
                    &mut remaining,
                )?;
                break;
            }
        }
    }
    Ok(stats)
}

/// Gives chunks the provider rejected another try.
pub fn requeue_failed(database: &Connection) -> Result<usize, String> {
    database
        .execute(
            &format!(
                "UPDATE memory_chunks SET status = {}, model = NULL, dims = NULL
                 WHERE {}",
                Change::RetryFailed.target().sql(),
                Change::RetryFailed.guard().sql("status")
            ),
            [],
        )
        .map_err(sql)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbedStatus {
    pub files: usize,
    /// Gated files and pages, `MEMORY.md` and wiki indexes, which are never sent.
    pub skipped_files: usize,
    pub chunks: usize,
    pub done: usize,
    pub pending: usize,
    pub submitted: usize,
    pub retry: usize,
    pub failed: usize,
    /// Chunks that look like they hold a credential; never sent.
    pub withheld: usize,
    /// Batches out with the provider that hold chunks under these roots.
    pub batches: usize,
}

/// The queue for the files under `roots` (a memory root, a wiki page
/// directory, or both), summed.
pub fn status(database: &Connection, roots: &[&str]) -> Result<EmbedStatus, String> {
    let marks = vec!["?"; roots.len()].join(", ");
    let mut status = EmbedStatus {
        batches: database
            .query_row(
                &format!(
                    "SELECT count(DISTINCT batch_id) FROM memory_chunks
                     WHERE status = {} AND batch_id IS NOT NULL AND root IN ({marks})",
                    ChunkStatus::Submitted.sql()
                ),
                rusqlite::params_from_iter(roots),
                |row| row.get::<_, i64>(0),
            )
            .map_err(sql)? as usize,
        ..EmbedStatus::default()
    };
    for root in roots {
        let count = |query: &str| -> Result<usize, String> {
            database
                .query_row(query, [root], |row| row.get::<_, i64>(0))
                .map(|n| n as usize)
                .map_err(sql)
        };
        status.files += count("SELECT count(*) FROM memory_files WHERE root = ?")?;
        status.skipped_files +=
            count("SELECT count(*) FROM memory_files WHERE root = ? AND skipped IS NOT NULL")?;
        let mut statement = database
            .prepare("SELECT status, count(*) FROM memory_chunks WHERE root = ? GROUP BY status")
            .map_err(sql)?;
        let rows = statement
            .query_map([root], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(sql)?;
        for row in rows {
            let (name, n) = row.map_err(sql)?;
            let n = n as usize;
            status.chunks += n;
            match name.parse() {
                Ok(ChunkStatus::Done) => status.done += n,
                Ok(ChunkStatus::Pending) => status.pending += n,
                Ok(ChunkStatus::Submitted) => status.submitted += n,
                Ok(ChunkStatus::Retry) => status.retry += n,
                Ok(ChunkStatus::Failed) => status.failed += n,
                Ok(ChunkStatus::Withheld) => status.withheld += n,
                Err(_) => {}
            }
        }
    }
    Ok(status)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SemanticHit {
    pub path: String,
    pub source: Source,
    pub similarity: f32,
    /// The text of the file's closest chunk.
    pub passage: String,
}

/// The files whose best chunk is close enough to the query vector: exact
/// cosine over every stored vector of this model under the memory root and
/// the wiki's page directory, best chunk per file.
#[allow(clippy::too_many_arguments)]
pub fn nearest(
    database: &Connection,
    root: &str,
    wiki: Option<&str>,
    embedder: &dyn Embedder,
    query: &[f32],
    limit: usize,
    keep: &dyn Fn(&str, Source) -> bool,
) -> Result<Vec<SemanticHit>, String> {
    let mut best: HashMap<String, (f32, i64, Source)> = HashMap::new();
    {
        let mut statement = database
            .prepare(&format!(
                "SELECT id, path, vec, root FROM memory_chunks
                 WHERE root IN (?, ?) AND status = {} AND model = ? AND dims = ?",
                ChunkStatus::Done.sql()
            ))
            .map_err(sql)?;
        let mut rows = statement
            .query(params![
                root,
                wiki.unwrap_or(root),
                embedder.model(),
                embedder.dims() as i64
            ])
            .map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let path = row
                .get_ref(1)
                .map_err(sql)?
                .as_str()
                .map_err(|e| e.to_string())?;
            let source = if row.get_ref(3).map_err(sql)?.as_str().ok() == Some(root) {
                Source::Memory
            } else {
                Source::Wiki
            };
            if !keep(path, source) {
                continue;
            }
            let bytes = row
                .get_ref(2)
                .map_err(sql)?
                .as_blob()
                .map_err(|e| e.to_string())?;
            if bytes.len() != query.len() * 4 {
                continue;
            }
            let similarity: f32 = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .zip(query)
                .map(|(raw, q)| f32::from_le_bytes(*raw) * q)
                .sum();
            let id: i64 = row.get(0).map_err(sql)?;
            match best.get_mut(path) {
                Some(entry) if entry.0 >= similarity => {}
                Some(entry) => *entry = (similarity, id, source),
                None => {
                    best.insert(path.to_string(), (similarity, id, source));
                }
            }
        }
    }
    let mut ranked: Vec<(String, f32, i64, Source)> = best
        .into_iter()
        .map(|(path, (similarity, id, source))| (path, similarity, id, source))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let floor = ranked.first().map_or(MIN_SIMILARITY, |best| {
        MIN_SIMILARITY.max(best.1 - SIMILARITY_MARGIN)
    });
    ranked.retain(|hit| hit.1 >= floor);
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|(path, similarity, id, source)| {
            let passage: String = database
                .query_row("SELECT text FROM memory_chunks WHERE id = ?", [id], |row| {
                    row.get(0)
                })
                .map_err(sql)?;
            Ok(SemanticHit {
                path,
                source,
                similarity,
                passage,
            })
        })
        .collect()
}

/// One search result: how it matched, and how close its best passage is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RankedMatch {
    #[serde(flatten)]
    pub found: MemoryMatch,
    /// `keyword`, `semantic`, or `both`.
    #[serde(rename = "match")]
    pub matched: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f64>,
}

pub fn keyword_only(keyword: Vec<MemoryMatch>) -> Vec<RankedMatch> {
    keyword
        .into_iter()
        .map(|found| RankedMatch {
            found,
            matched: "keyword",
            similarity: None,
        })
        .collect()
}

/// Reciprocal-rank fusion of the keyword and semantic rankings. A file in
/// both lists keeps its keyword counts and snippets.
pub fn fuse(
    keyword: Vec<MemoryMatch>,
    semantic: Vec<(MemoryMatch, f32)>,
    limit: usize,
) -> Vec<RankedMatch> {
    let mut merged: Vec<(f64, RankedMatch)> = keyword_only(keyword)
        .into_iter()
        .enumerate()
        .map(|(rank, found)| (1.0 / (RRF_K + rank as f64 + 1.0), found))
        .collect();
    for (rank, (found, similarity)) in semantic.into_iter().enumerate() {
        let score = 1.0 / (RRF_K + rank as f64 + 1.0);
        let similarity = Some((f64::from(similarity) * 1000.0).round() / 1000.0);
        match merged
            .iter_mut()
            .find(|(_, existing)| existing.found.path == found.path)
        {
            Some((total, existing)) => {
                *total += score;
                existing.matched = "both";
                existing.similarity = similarity;
            }
            None => merged.push((
                score,
                RankedMatch {
                    found,
                    matched: "semantic",
                    similarity,
                },
            )),
        }
    }
    // Stable: equal scores keep keyword hits ahead of semantic-only ones.
    merged.sort_by(|a, b| b.0.total_cmp(&a.0));
    merged
        .into_iter()
        .take(limit)
        .map(|(_, found)| found)
        .collect()
}

/// When results hold both wiki pages and memory files, the wiki pages come
/// first; each group keeps its order.
pub fn wiki_first(mut results: Vec<RankedMatch>) -> Vec<RankedMatch> {
    results.sort_by_key(|ranked| ranked.found.source != Source::Wiki);
    results
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SemanticInfo {
    /// Chunks with a vector, and chunks still waiting for one.
    pub vectors: usize,
    pub waiting: usize,
    pub notes: Vec<String>,
}

/// The semantic leg of `memory search`: sync the chunk table (memory files
/// and, with `options.wiki`, wiki pages), move the queue when it is due,
/// embed the query, and rank files by their closest chunk.
#[allow(clippy::too_many_arguments)]
pub fn semantic_search(
    query: &str,
    root: &str,
    options: &SearchOptions,
    store: &dyn MemoryStore,
    index_path: &str,
    embedder: &dyn Embedder,
    now_ms: i64,
    limit: usize,
) -> Result<(Vec<(MemoryMatch, f32)>, SemanticInfo), String> {
    let mut database = open_store(index_path)?;
    let wiki = options.wiki.as_deref();
    sync(&mut database, root, wiki, &options.rules, store, now_ms)?;
    let roots: Vec<&str> = std::iter::once(root).chain(wiki).collect();
    // Before the pending-work gate: a model or size change with nothing
    // queued must still requeue the old vectors.
    invalidate(&database, embedder)?;
    let mut info = SemanticInfo::default();
    let before = status(&database, &roots)?;
    let due = meta_get(&database, "last_advance_ms")?
        .and_then(|value| value.parse::<i64>().ok())
        .is_none_or(|last| now_ms - last >= ADVANCE_INTERVAL_MS);
    if due && before.pending + before.retry + before.submitted > 0 {
        meta_set(&database, "last_advance_ms", &now_ms.to_string())?;
        let advanced = advance(
            &database,
            embedder,
            &AdvanceOptions {
                now_ms,
                immediate: false,
                timeout: Duration::from_secs(20),
                passage_budget: Some(SEARCH_PASSAGE_BUDGET),
                rate_limit_wait: None,
                progress: None,
                roots: &roots,
                rules: &options.rules,
            },
        )?;
        info.notes = advanced.notes;
    }
    let vector = embedder
        .embed(
            &[embed::format_query(embedder.model(), query)],
            Duration::from_secs(6),
        )
        .map_err(|error| error.message)?
        .pop()
        .ok_or("the embedding provider returned no query vector")?;
    // The filters, and for a wiki page its gate, run before `nearest`
    // applies its cut-off and limit. Each wiki page is read once per search:
    // it must still read and be ungated, and its scope is its project.
    let project = options.project.as_deref().map(str::to_lowercase);
    let decided: std::cell::RefCell<HashMap<String, bool>> = Default::default();
    let keep = |path: &str, source: Source| {
        if options.rules.action(path, source) == Some(Action::Off) {
            return false;
        }
        if source == Source::Memory {
            if project.as_deref().is_some_and(|wanted| {
                !memory::project_from_path(path)
                    .to_lowercase()
                    .contains(wanted)
            }) {
                return false;
            }
            if options.kind.is_none() {
                return true;
            }
        }
        *decided
            .borrow_mut()
            .entry(path.to_string())
            .or_insert_with(|| {
                store.read(path).is_ok_and(|text| {
                    let lines = memory::lines_of(&text);
                    let file = MemoryFile::at(path, source);
                    (source == Source::Memory
                        || memory::wiki_skip_reason(&file.name, &lines).is_none())
                        && memory::passes_filters(&file, &memory::frontmatter(&lines), options)
                })
            })
    };
    let hits = nearest(&database, root, wiki, embedder, &vector, limit, &keep)?;
    let after = status(&database, &roots)?;
    info.vectors = after.done;
    info.waiting = after.pending + after.retry + after.submitted;
    Ok((
        hits.into_iter()
            .filter_map(|hit| {
                memory::semantic_match(&hit.path, hit.source, &hit.passage, options, store)
                    .map(|found| (found, hit.similarity))
            })
            .collect(),
        info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_client::TempDir;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// Files in memory, with a version counter standing in for mtime. Memory
    /// files live under `/mem`, wiki files under `/wiki`.
    #[derive(Default)]
    struct Files(RefCell<BTreeMap<String, (String, i64)>>);

    impl Files {
        fn put(&self, name: &str, text: &str) {
            self.put_at(format!("/mem/-proj/memory/{name}"), text);
        }
        /// A file at `relative` inside the wiki home (`pages/x.md`, `inbox/y.md`).
        fn put_wiki(&self, relative: &str, text: &str) {
            self.put_at(format!("/wiki/{relative}"), text);
        }
        fn put_at(&self, path: String, text: &str) {
            let mut files = self.0.borrow_mut();
            let version = files.get(&path).map_or(1, |(_, v)| v + 1);
            files.insert(path, (text.to_string(), version));
        }
        fn remove(&self, name: &str) {
            self.0
                .borrow_mut()
                .remove(&format!("/mem/-proj/memory/{name}"));
        }
    }

    impl MemoryStore for Files {
        fn glob(&self, _root: &str) -> Result<Vec<String>, String> {
            Ok(self
                .0
                .borrow()
                .keys()
                .filter(|path| path.starts_with("/mem/"))
                .cloned()
                .collect())
        }
        /// Every wiki file, inbox and index files included: the listing must
        /// drop what is not a page.
        fn glob_wiki(&self, _pages: &str) -> Result<Option<Vec<String>>, String> {
            Ok(Some(
                self.0
                    .borrow()
                    .keys()
                    .filter(|path| path.starts_with("/wiki/"))
                    .cloned()
                    .collect(),
            ))
        }
        fn read(&self, path: &str) -> Result<String, String> {
            self.0
                .borrow()
                .get(path)
                .map(|(text, _)| text.clone())
                .ok_or_else(|| "missing".into())
        }
        fn stat(&self, path: &str) -> Option<(u64, i64)> {
            self.0
                .borrow()
                .get(path)
                .map(|(text, version)| (text.len() as u64, *version))
        }
    }

    /// Vectors by topic word, so "meaning" is testable: texts that mention a
    /// topic or one of its synonyms point the same way.
    struct Fake {
        model: String,
        batch: bool,
        sent: RefCell<Vec<String>>,
        batches: RefCell<Vec<(Vec<String>, bool)>>,
        reject: Option<&'static str>,
        /// Standard calls that answer HTTP 429 before one succeeds.
        limited: std::cell::Cell<usize>,
        /// What every poll answers instead of the batch state.
        poll_error: Option<EmbedError>,
        /// What every batch submission answers, and how many were tried.
        submit_error: Option<EmbedError>,
        submits: std::cell::Cell<usize>,
        batch_attempts: std::cell::Cell<usize>,
        /// Runs inside each standard call, while the provider "works".
        on_embed: Option<Box<dyn Fn()>>,
    }

    impl Fake {
        fn new(batch: bool) -> Self {
            Fake {
                model: "fake-1".into(),
                batch,
                sent: RefCell::new(Vec::new()),
                batches: RefCell::new(Vec::new()),
                reject: None,
                limited: std::cell::Cell::new(0),
                poll_error: None,
                submit_error: None,
                submits: std::cell::Cell::new(0),
                batch_attempts: std::cell::Cell::new(0),
                on_embed: None,
            }
        }
        fn vector(text: &str) -> Vec<f32> {
            let lower = text.to_lowercase();
            let topics: [&[&str]; 3] = [
                &["disk", "storage", "partition", "space"],
                &["deploy", "release", "ship"],
                &["pancake", "breakfast"],
            ];
            let mut vector: Vec<f32> = topics
                .iter()
                .map(|words| {
                    if words.iter().any(|word| lower.contains(word)) {
                        1.0
                    } else {
                        0.0
                    }
                })
                .collect();
            vector.push(0.05);
            embed::normalize(&mut vector);
            vector
        }
        fn finish_batches(&self) {
            for batch in self.batches.borrow_mut().iter_mut() {
                batch.1 = true;
            }
        }
    }

    impl Embedder for Fake {
        fn model(&self) -> &str {
            &self.model
        }
        fn dims(&self) -> usize {
            4
        }
        fn embed(&self, texts: &[String], _: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
            if self.limited.get() > 0 {
                self.limited.set(self.limited.get() - 1);
                return Err(EmbedError {
                    retryable: true,
                    status: Some(429),
                    message: "slow down".into(),
                });
            }
            if let Some(bad) = self.reject
                && texts.iter().any(|text| text.contains(bad))
            {
                return Err(EmbedError {
                    retryable: false,
                    status: Some(400),
                    message: "rejected".into(),
                });
            }
            if let Some(hook) = &self.on_embed {
                hook();
            }
            self.sent.borrow_mut().extend(texts.iter().cloned());
            Ok(texts.iter().map(|text| Fake::vector(text)).collect())
        }
        fn batch_supported(&self) -> bool {
            self.batch
        }
        fn submit_batch(&self, texts: &[String]) -> Result<String, EmbedError> {
            self.submits.set(self.submits.get() + 1);
            self.batch_attempts
                .set(self.batch_attempts.get() + texts.len());
            if let Some(error) = &self.submit_error {
                return Err(error.clone());
            }
            let mut batches = self.batches.borrow_mut();
            batches.push((texts.to_vec(), false));
            self.sent.borrow_mut().extend(texts.iter().cloned());
            Ok(format!("batches/{}", batches.len() - 1))
        }
        fn poll_batch(&self, name: &str) -> Result<BatchPoll, EmbedError> {
            if let Some(error) = &self.poll_error {
                return Err(error.clone());
            }
            let index: usize = name.trim_start_matches("batches/").parse().unwrap();
            let (texts, done) = &self.batches.borrow()[index];
            Ok(if *done {
                BatchPoll::Done(texts.iter().map(|text| Ok(Fake::vector(text))).collect())
            } else {
                BatchPoll::Running
            })
        }
        fn cancel_batch(&self, _: &str) {}
    }

    fn note(description: &str, body: &str) -> String {
        format!(
            "---\nname: n\ndescription: {description}\nmetadata:\n  type: project\n---\n\n{body}"
        )
    }

    fn open_unchecked(dir: &TempDir) -> Connection {
        open_store(dir.path().join("index.sqlite").to_str().unwrap()).unwrap()
    }

    /// The index, with this connection refusing any status change that
    /// [`Change::rule`] does not list: every test that writes through it
    /// checks the transitions the code makes against the table.
    fn open(dir: &TempDir) -> Connection {
        let database = open_unchecked(dir);
        let mut inserts = Vec::new();
        let mut moves = Vec::new();
        for change in Change::ALL {
            let to = change.target().sql();
            match change.guard() {
                Guard::New => inserts.push(format!("new.status = {to}")),
                guard => moves.push(format!(
                    "(new.status = {to} AND {})",
                    guard.sql("old.status")
                )),
            }
        }
        database
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER chunk_insert_checked BEFORE INSERT ON memory_chunks
                 WHEN NOT ({})
                 BEGIN SELECT RAISE(ABORT, 'no transition inserts a chunk with this status'); END;
                 CREATE TEMP TRIGGER chunk_update_checked BEFORE UPDATE OF status ON memory_chunks
                 WHEN old.status IS NOT new.status AND NOT ({})
                 BEGIN SELECT RAISE(ABORT, 'chunk status change not in the transition table'); END;",
                inserts.join(" OR "),
                moves.join(" OR ")
            ))
            .unwrap();
        database
    }

    #[test]
    fn the_transition_table_is_checked_on_every_status_write() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        // Nothing moves a chunk from pending to retry; only a batch's rows go there.
        let refused = database.execute(
            &format!(
                "UPDATE memory_chunks SET status = {}",
                ChunkStatus::Retry.sql()
            ),
            [],
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("transition table")
        );
        let refused = database.execute(
            &format!(
                "INSERT INTO memory_chunks (root, path, chunk_no, content_sha, title, text, status, updated_at)
                 VALUES ('/mem', 'b.md', 0, 'x', '', '', {}, 1)",
                ChunkStatus::Done.sql()
            ),
            [],
        );
        assert!(refused.is_err());
        // Any status but withheld may be withheld, one this version does not know included.
        open_unchecked(&dir)
            .execute("UPDATE memory_chunks SET status = 'queued'", [])
            .unwrap();
        database
            .execute(
                &format!(
                    "UPDATE memory_chunks SET status = {}",
                    ChunkStatus::Withheld.sql()
                ),
                [],
            )
            .unwrap();
    }

    #[test]
    fn chunk_statuses_read_back_and_no_change_starts_where_it_ends() {
        for status in ChunkStatus::ALL {
            assert_eq!(status.as_str().parse::<ChunkStatus>(), Ok(status));
        }
        assert!("queued".parse::<ChunkStatus>().is_err());
        for change in Change::ALL {
            assert!(!change.guard().allows(change.target()), "{change:?}");
        }
        assert_eq!(
            Change::Withhold.guard().sql("status"),
            format!("status != {}", ChunkStatus::Withheld.sql())
        );
    }

    static NO_RULES: std::sync::LazyLock<Rules> = std::sync::LazyLock::new(Rules::default);

    #[test]
    fn rows_an_off_or_skip_rule_covers_are_never_sent_whatever_requeued_them() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        files.put("b.md", "Ship on Friday.");
        files.put("c.md", "Pancakes for breakfast.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        // As a model change or --retry-failed would leave them. A fixture, not
        // a transition the code makes, so it skips the transition check.
        open_unchecked(&dir)
            .execute(
                &format!(
                    "UPDATE memory_chunks SET status = {}",
                    ChunkStatus::Retry.sql()
                ),
                [],
            )
            .unwrap();
        let rules = Rules::parse(
            "off /mem/-proj/memory/a.md\nskip /mem/-proj/memory/b.md",
            "/h",
        )
        .unwrap();
        let fake = Fake::new(false);
        let ruled = AdvanceOptions {
            rules: &rules,
            ..options(1, true)
        };
        assert_eq!(advance(&database, &fake, &ruled).unwrap().embedded, 1);
        let sent = fake.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].ends_with("Pancakes for breakfast."));
    }

    fn options(now_ms: i64, immediate: bool) -> AdvanceOptions<'static> {
        AdvanceOptions {
            now_ms,
            immediate,
            timeout: Duration::from_secs(1),
            passage_budget: None,
            rate_limit_wait: Some(Duration::ZERO),
            progress: None,
            roots: &["/mem", "/wiki/pages"],
            rules: &NO_RULES,
        }
    }

    fn paths(database: &Connection, fake: &Fake, query: &str) -> Vec<String> {
        nearest(
            database,
            "/mem",
            None,
            fake,
            &Fake::vector(query),
            10,
            &|_, _| true,
        )
        .unwrap()
        .into_iter()
        .map(|hit| hit.path.rsplit('/').next().unwrap().to_string())
        .collect()
    }

    #[test]
    fn chunks_split_at_headings_and_carry_the_file_context() {
        let text = note(
            "Disk notes",
            "Intro line.\n\n## Cleanup\nStep one.\n\nStep two.\n\n## Other\nTail.",
        );
        let chunks = chunk_file("-proj", "disk.md", &text).unwrap();
        let texts: Vec<&str> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Intro line.",
                "## Cleanup\nStep one.\n\nStep two.",
                "## Other\nTail."
            ]
        );
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.title == "disk [-proj]: Disk notes")
        );

        // Editing one section changes only that section's hash.
        let edited = chunk_file("-proj", "disk.md", &text.replace("Tail.", "New tail.")).unwrap();
        assert_eq!(chunks[0].sha, edited[0].sha);
        assert_eq!(chunks[1].sha, edited[1].sha);
        assert_ne!(chunks[2].sha, edited[2].sha);
    }

    #[test]
    fn long_text_stays_under_the_chunk_cap_without_losing_words() {
        let paragraph = |word: &str| format!("{word} ").repeat(300);
        let digits: String = (0..3000).map(|n| n.to_string()).collect();
        assert!(digits.len() > MAX_CHARS * 2);
        let body = format!(
            "{}\n\n{}\n\n{digits}",
            paragraph("alpha"),
            paragraph("beta")
        );
        let chunks = chunk_file("-proj", "long.md", &body).unwrap();
        assert_eq!(chunks.len(), 5);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.text.chars().count() <= MAX_CHARS)
        );
        let rejoined: String = chunks[2..]
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect();
        assert_eq!(rejoined, digits);
    }

    #[test]
    fn gated_files_indexes_and_credentials_are_never_sent() {
        let files = Files::default();
        files.put("MEMORY.md", "- [Gated thing](x.md) disk storage");
        files.put("DO NOT READ UNLESS X MENTIONED.md", "disk secret plan");
        files.put(
            "quiet.md",
            &note(
                "Do not read unless the vendor is named",
                "disk vendor notes",
            ),
        );
        files.put(
            "keys.md",
            "disk key sk-abcdefghijklmnopqrstuvwxyz012345\n\n## Safe\ndisk cleanup steps",
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        advance(&database, &fake, &options(1, true)).unwrap();
        let sent = fake.sent.borrow().join("\n");
        assert!(sent.contains("disk cleanup steps"));
        for hidden in ["Gated thing", "secret plan", "vendor notes", "sk-abc"] {
            assert!(!sent.contains(hidden), "{hidden} was sent");
        }
        let stored: String = database
            .query_row(
                "SELECT group_concat(text || title) FROM memory_chunks",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!stored.contains("sk-abc"));
        let state = status(&database, &["/mem"]).unwrap();
        assert_eq!((state.skipped_files, state.withheld, state.done), (3, 1, 1));
    }

    #[test]
    fn an_edit_replaces_its_chunk_and_a_stale_batch_result_is_discarded() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.\n\n## Deploy\nShip on Friday.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(true);
        let first = advance(&database, &fake, &options(1, false)).unwrap();
        assert_eq!((first.submitted, first.embedded), (2, 0));
        // Until the batch returns, nothing is searchable by meaning.
        assert!(paths(&database, &fake, "storage").is_empty());

        // The disk passage changes topic while the batch is out.
        files.put(
            "a.md",
            "Pancakes for breakfast.\n\n## Deploy\nShip on Friday.",
        );
        let synced = sync(&mut database, "/mem", None, &Rules::default(), &files, 2).unwrap();
        assert_eq!((synced.chunks_added, synced.chunks_removed), (1, 1));

        fake.finish_batches();
        let second = advance(&database, &fake, &options(2, false)).unwrap();
        assert_eq!(
            (second.collected, second.discarded, second.submitted),
            (1, 1, 1)
        );
        // The old wording's vector never lands: a disk query finds nothing.
        assert!(paths(&database, &fake, "storage").is_empty());
        assert_eq!(paths(&database, &fake, "release"), ["a.md"]);

        fake.finish_batches();
        advance(&database, &fake, &options(3, false)).unwrap();
        assert_eq!(paths(&database, &fake, "breakfast"), ["a.md"]);

        files.remove("a.md");
        sync(&mut database, "/mem", None, &Rules::default(), &files, 4).unwrap();
        assert!(paths(&database, &fake, "breakfast").is_empty());
        assert_eq!(status(&database, &["/mem"]).unwrap().chunks, 0);
    }

    #[test]
    fn unchanged_files_are_not_sent_twice_and_a_model_change_requeues_everything() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        files.put("b.md", "Deploy on Friday.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        let mut fake = Fake::new(false);
        for round in 1..=2 {
            sync(
                &mut database,
                "/mem",
                None,
                &Rules::default(),
                &files,
                round,
            )
            .unwrap();
            advance(&database, &fake, &options(round, false)).unwrap();
        }
        assert_eq!(fake.sent.borrow().len(), 2);

        fake.model = "fake-2".into();
        // Old vectors belong to another model and must not rank.
        assert!(paths(&database, &fake, "storage").is_empty());
        advance(&database, &fake, &options(3, false)).unwrap();
        assert_eq!(fake.sent.borrow().len(), 4);
        assert_eq!(paths(&database, &fake, "storage"), ["a.md"]);
    }

    #[test]
    fn a_batch_out_for_a_day_and_a_rejected_text_fall_back_cleanly() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        files.put("b.md", "POISON deploy text.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 0).unwrap();
        let mut fake = Fake::new(true);
        fake.reject = Some("POISON");
        assert_eq!(
            advance(&database, &fake, &options(0, false))
                .unwrap()
                .submitted,
            2
        );
        // A day later the batch is still running: its chunks go standard.
        let late = advance(&database, &fake, &options(BATCH_PATIENCE_MS + 1, false)).unwrap();
        assert_eq!((late.embedded, late.failed), (1, 1));
        assert_eq!(paths(&database, &fake, "storage"), ["a.md"]);
        let state = status(&database, &["/mem"]).unwrap();
        assert_eq!((state.done, state.failed, state.batches), (1, 1, 0));
        // The rejected chunk is not retried on every run.
        let again = advance(&database, &fake, &options(BATCH_PATIENCE_MS + 2, false)).unwrap();
        assert_eq!((again.embedded, again.failed, again.submitted), (0, 0, 0));
    }

    #[test]
    fn a_rate_limit_is_waited_out_by_embed_and_stops_a_search_without_losing_the_queue() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        fake.limited.set(1);
        let impatient = AdvanceOptions {
            rate_limit_wait: None,
            ..options(1, false)
        };
        let stopped = advance(&database, &fake, &impatient).unwrap();
        assert_eq!((stopped.embedded, stopped.notes.len()), (0, 1));
        assert_eq!(status(&database, &["/mem"]).unwrap().pending, 1);

        fake.limited.set(2);
        let waited = advance(&database, &fake, &options(2, false)).unwrap();
        assert_eq!((waited.embedded, waited.notes.len()), (1, 0));
    }

    fn found(name: &str) -> MemoryMatch {
        MemoryMatch {
            project: "-proj".into(),
            name: name.into(),
            path: format!("/mem/-proj/memory/{name}"),
            count: 1,
            snippets: vec![],
            description: None,
            kind: None,
            source: Source::Memory,
        }
    }

    #[test]
    fn fusion_puts_files_found_both_ways_first_and_labels_each_match() {
        let ranked = fuse(
            vec![found("k1.md"), found("both.md")],
            vec![(found("s1.md"), 0.9), (found("both.md"), 0.8123456)],
            3,
        );
        let summary: Vec<(&str, &str, Option<f64>)> = ranked
            .iter()
            .map(|m| (m.found.name.as_str(), m.matched, m.similarity))
            .collect();
        assert_eq!(
            summary,
            [
                ("both.md", "both", Some(0.812)),
                ("k1.md", "keyword", None),
                ("s1.md", "semantic", Some(0.9)),
            ]
        );
    }

    #[test]
    fn semantic_search_finds_a_paraphrase_and_honors_the_filters() {
        let files = Files::default();
        files.put(
            "space.md",
            &note("Root partition", "The root partition ran out of room."),
        );
        files.put("ship.md", &note("Releases", "Deploy on Friday."));
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let index = dir.path().join("index.sqlite");
        let index = index.to_str().unwrap();
        let fake = Fake::new(false);
        let search = |query: &str, options: &SearchOptions| {
            semantic_search(query, "/mem", options, &files, index, &fake, 1, 10)
                .unwrap()
                .0
                .into_iter()
                .map(|(found, _)| found.name)
                .collect::<Vec<_>>()
        };
        let all = SearchOptions {
            limit: 10,
            snippets: 2,
            ..SearchOptions::default()
        };
        // "storage" appears in neither file; the first search also embeds them.
        assert_eq!(search("storage is full", &all), ["space.md"]);
        let other_project = SearchOptions {
            project: Some("elsewhere".into()),
            ..all.clone()
        };
        assert!(search("storage is full", &other_project).is_empty());
        let other_type = SearchOptions {
            kind: Some("feedback".into()),
            ..all.clone()
        };
        assert!(search("storage is full", &other_type).is_empty());
        // An `off` file keeps its vector but is not a result.
        let off = SearchOptions {
            rules: Rules::parse("off /mem/-proj/memory/space.md", "/h").unwrap(),
            ..all.clone()
        };
        assert!(search("storage is full", &off).is_empty());
        assert_eq!(search("storage is full", &all), ["space.md"]);
    }

    #[test]
    fn every_part_of_an_oversized_credential_block_is_withheld() {
        let key: String = (0..100)
            .map(|_| "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj\n")
            .collect();
        assert!(key.len() > MAX_CHARS);
        let body = format!(
            "Before.\n\n-----BEGIN PRIVATE KEY-----\n{key}-----END PRIVATE KEY-----\n\nAfter."
        );
        let chunks = chunk_file("-proj", "k.md", &body).unwrap();
        assert!(chunks.iter().any(|chunk| chunk.withheld));
        for chunk in chunks.iter().filter(|chunk| !chunk.withheld) {
            assert!(!chunk.text.contains("MIIEvQ"), "sendable: {}", chunk.text);
        }
        assert!(
            chunks
                .iter()
                .any(|chunk| !chunk.withheld && chunk.text == "After.")
        );
    }

    #[test]
    fn a_gate_marker_in_a_multi_line_frontmatter_field_gates_the_file() {
        for field in [
            "description: >\n  Do not read unless the vendor is named\n",
            "name: |\n  DO NOT READ UNLESS asked\n",
            "description: Vendor notes,\n  do not read unless asked\n",
            "description: >\n  DO NOT READ\n  UNLESS asked\n",
            "description: Vendor notes, do not\n    read   unless asked\n",
        ] {
            let text = format!("---\n{field}metadata:\n  type: project\n---\n\nvendor notes");
            assert_eq!(chunk_file("-proj", "v.md", &text), Err("gated"), "{field}");
        }
        let elsewhere = "---\nname: v\nmetadata:\n  note: do not read unless\n---\n\nbody";
        assert!(chunk_file("-proj", "v.md", elsewhere).is_ok());
    }

    #[test]
    fn a_vector_lands_only_on_the_row_that_still_holds_its_text() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let path = dir
            .path()
            .join("index.sqlite")
            .to_str()
            .unwrap()
            .to_string();
        let mut fake = Fake::new(false);
        // While the provider works, another process gives the row's id other text.
        fake.on_embed = Some(Box::new(move || {
            open_store(&path)
                .unwrap()
                .execute(
                    "UPDATE memory_chunks SET content_sha = 'other', text = 'Pancakes.'",
                    [],
                )
                .unwrap();
        }));
        let stats = advance(&database, &fake, &options(1, false)).unwrap();
        assert_eq!((stats.embedded, stats.discarded), (0, 1));
        let state = status(&database, &["/mem"]).unwrap();
        assert_eq!((state.done, state.pending), (0, 1));
    }

    #[test]
    fn a_search_requeues_old_vectors_after_a_model_change_with_nothing_pending() {
        let files = Files::default();
        files.put(
            "space.md",
            &note("Root partition", "The root partition ran out of room."),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let index = dir.path().join("index.sqlite");
        let index = index.to_str().unwrap();
        let mut fake = Fake::new(false);
        {
            let mut database = open_store(index).unwrap();
            sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
            advance(&database, &fake, &options(1, false)).unwrap();
            assert_eq!(status(&database, &["/mem"]).unwrap().pending, 0);
        }
        fake.model = "fake-2".into();
        let all = SearchOptions {
            limit: 10,
            snippets: 2,
            ..SearchOptions::default()
        };
        let (found, _) =
            semantic_search("storage is full", "/mem", &all, &files, index, &fake, 2, 10).unwrap();
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn a_batch_that_cannot_be_polled_is_released() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 0).unwrap();
        let mut fake = Fake::new(true);
        assert_eq!(
            advance(&database, &fake, &options(0, false))
                .unwrap()
                .submitted,
            1
        );

        // A transient poll failure is waited out for a day, and no longer.
        fake.poll_error = Some(EmbedError {
            retryable: true,
            status: Some(503),
            message: "busy".into(),
        });
        advance(&database, &fake, &options(1, false)).unwrap();
        assert_eq!(status(&database, &["/mem"]).unwrap().submitted, 1);
        advance(&database, &fake, &options(BATCH_PATIENCE_MS + 1, false)).unwrap();
        let state = status(&database, &["/mem"]).unwrap();
        assert_eq!((state.done, state.submitted, state.batches), (1, 0, 0));

        // A batch that is gone (HTTP 404) is released at once.
        files.put("b.md", "Deploy on Friday.");
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        fake.poll_error = None;
        let later = BATCH_PATIENCE_MS + 2;
        assert_eq!(
            advance(&database, &fake, &options(later, false))
                .unwrap()
                .submitted,
            1
        );
        fake.poll_error = Some(EmbedError {
            retryable: false,
            status: Some(404),
            message: "not found".into(),
        });
        advance(&database, &fake, &options(later + 1, false)).unwrap();
        let state = status(&database, &["/mem"]).unwrap();
        assert_eq!((state.done, state.submitted, state.batches), (2, 0, 0));
    }

    #[test]
    fn a_second_process_does_not_embed_while_another_holds_the_lease() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        meta_set(
            &database,
            LEASE_KEY,
            &format!("{}:other", wall_ms() + 60_000),
        )
        .unwrap();
        let skipped = advance(&database, &fake, &options(1, false)).unwrap();
        assert_eq!(skipped.notes, [LEASE_HELD]);
        assert!(fake.sent.borrow().is_empty());

        // An expired lease is taken over, and released when the run ends.
        meta_set(&database, LEASE_KEY, &format!("{}:other", wall_ms() - 1)).unwrap();
        assert_eq!(
            advance(&database, &fake, &options(2, false))
                .unwrap()
                .embedded,
            1
        );
        assert_eq!(meta_get(&database, LEASE_KEY).unwrap(), None);
    }

    /// A process that ends at once, and one that runs for about five seconds.
    fn short_and_long_processes() -> (std::process::Command, std::process::Command) {
        #[cfg(unix)]
        let pair = {
            let mut long = std::process::Command::new("sleep");
            long.arg("5");
            (std::process::Command::new("true"), long)
        };
        #[cfg(windows)]
        let pair = {
            let mut short = std::process::Command::new("cmd");
            short.args(["/C", "exit"]);
            let mut long = std::process::Command::new("ping");
            long.args(["-n", "6", "127.0.0.1"])
                .stdout(std::process::Stdio::null());
            (short, long)
        };
        pair
    }

    #[test]
    fn a_lease_left_by_a_killed_process_is_taken_at_once() {
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let database = open(&dir);
        let (mut short, mut long) = short_and_long_processes();
        let mut gone = short.spawn().unwrap();
        gone.wait().unwrap();
        let lease = format!("{}:{}", wall_ms() + 60_000, gone.id());
        meta_set(&database, LEASE_KEY, &lease).unwrap();
        assert_eq!(
            Lease::holder(Some(&lease), wall_ms()),
            Holder::HeldByDeadProcess
        );
        assert!(take_lease(&database).unwrap());
        let owner = std::process::id().to_string();
        let held = meta_get(&database, LEASE_KEY).unwrap().unwrap();
        assert!(held.ends_with(&format!(":{owner}")));

        // A live holder keeps it until it expires.
        let mut alive = long.spawn().unwrap();
        let lease = format!("{}:{}", wall_ms() + 60_000, alive.id());
        meta_set(&database, LEASE_KEY, &lease).unwrap();
        assert_eq!(Lease::holder(Some(&lease), wall_ms()), Holder::Held);
        assert!(!take_lease(&database).unwrap());
        assert_eq!(meta_get(&database, LEASE_KEY).unwrap(), Some(lease));

        // Once expired, even a live holder's lease is taken.
        let lease = format!("{}:{}", wall_ms() - 1, alive.id());
        meta_set(&database, LEASE_KEY, &lease).unwrap();
        assert_eq!(Lease::holder(Some(&lease), wall_ms()), Holder::Expired);
        assert!(take_lease(&database).unwrap());
        alive.kill().unwrap();
        alive.wait().unwrap();
    }

    #[test]
    fn a_lapsed_lease_is_not_renewed_after_another_process_used_it() {
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let database = open(&dir);
        let mut stats = AdvanceStats::default();
        assert!(take_lease(&database).unwrap());
        assert!(keep_lease(&database, &mut stats).unwrap());
        // It expired while this process was paused, then another took it,
        // finished and released it: renewing must not bring it back.
        let owner = std::process::id();
        meta_set(&database, LEASE_KEY, &format!("{}:{owner}", wall_ms() - 1)).unwrap();
        assert!(!keep_lease(&database, &mut stats).unwrap());
        // Another process took the lapsed lease: it is neither renewed nor released.
        let theirs = format!("{}:other", wall_ms() + 60_000);
        meta_set(&database, LEASE_KEY, &theirs).unwrap();
        assert!(!keep_lease(&database, &mut stats).unwrap());
        release_lease(&database).unwrap();
        assert_eq!(meta_get(&database, LEASE_KEY).unwrap(), Some(theirs));
        database
            .execute("DELETE FROM memory_meta WHERE key = ?", [LEASE_KEY])
            .unwrap();
        assert!(!keep_lease(&database, &mut stats).unwrap());
        assert_eq!(meta_get(&database, LEASE_KEY).unwrap(), None);
        assert_eq!(stats.notes, [LEASE_LOST, LEASE_LOST, LEASE_LOST]);
    }

    #[test]
    fn a_lease_is_stored_as_0_7_1_wrote_it_and_swapped_only_while_unchanged() {
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let database = open(&dir);
        let now = wall_ms();
        let me = std::process::id();
        let mine = Lease::mine(now);
        assert_eq!(mine.to_string(), format!("{}:{me}", now + LEASE_MS));
        assert_eq!(Lease::parse(&mine.to_string()), mine);
        assert_eq!(
            Lease::parse("123:other"),
            Lease {
                expires_ms: 123,
                holder: "other".into()
            }
        );
        assert_eq!(Lease::parse("unreadable").expires_ms, 0);
        let at = |expires_ms: i64, holder: &str| format!("{expires_ms}:{holder}");
        assert_eq!(Lease::holder(None, now), Holder::Free);
        assert_eq!(
            Lease::holder(Some(&at(now + 1, &me.to_string())), now),
            Holder::Mine { lapsed: false }
        );
        assert_eq!(
            Lease::holder(Some(&at(now - 1, &me.to_string())), now),
            Holder::Mine { lapsed: true }
        );
        assert_eq!(
            Lease::holder(Some(&at(now - 1, "other")), now),
            Holder::Expired
        );
        assert_eq!(
            Lease::holder(Some(&at(now + 1, "other")), now),
            Holder::Held
        );
        // Ownership is the holder text itself: another spelling of this
        // process's id is another holder, whose (live) process is probed.
        for spelling in [format!("+{me}"), format!("0{me}")] {
            let lease = at(now + 60_000, &spelling);
            assert_eq!(Lease::holder(Some(&lease), now), Holder::Held, "{lease}");
            meta_set(&database, LEASE_KEY, &lease).unwrap();
            assert!(!take_lease(&database).unwrap(), "{lease}");
            assert_eq!(meta_get(&database, LEASE_KEY).unwrap(), Some(lease));
        }

        // A lease another process wrote after this one read it is left alone.
        meta_set(&database, LEASE_KEY, &at(now - 1, "other")).unwrap();
        assert!(!swap_lease(&database, None, &mine).unwrap());
        assert!(!swap_lease(&database, Some(&at(now - 2, "other")), &mine).unwrap());
        assert_eq!(
            meta_get(&database, LEASE_KEY).unwrap(),
            Some(at(now - 1, "other"))
        );
        assert!(swap_lease(&database, Some(&at(now - 1, "other")), &mine).unwrap());
        assert_eq!(
            meta_get(&database, LEASE_KEY).unwrap(),
            Some(mine.to_string())
        );
    }

    #[test]
    fn a_lease_expiry_reads_as_sqlite_cast_read_it_in_0_7_1() {
        // A future expiry with text after it and no pid is still held.
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let database = open(&dir);
        let lease = "9999999999999ms";
        meta_set(&database, LEASE_KEY, lease).unwrap();
        assert_eq!(Lease::holder(Some(lease), wall_ms()), Holder::Held);
        assert!(!take_lease(&database).unwrap());
        assert_eq!(
            meta_get(&database, LEASE_KEY).unwrap().as_deref(),
            Some(lease)
        );

        let sqlite = Connection::open_in_memory().unwrap();
        for text in [
            "1764400000000:123",
            "9999999999999ms",
            "  42:x",
            "\t-7:x",
            "\x0b5",
            "\u{a0}5",
            "+15",
            "-",
            "",
            "abc",
            "12abc",
            "1.9e3",
            "0x10",
            "99999999999999999999999",
            "-99999999999999999999999",
        ] {
            let cast: i64 = sqlite
                .query_row("SELECT CAST(?1 AS INTEGER)", [text], |row| row.get(0))
                .unwrap();
            assert_eq!(sqlite_integer(text), cast, "{text:?}");
        }
    }

    #[test]
    fn the_type_filter_runs_before_the_similarity_cut_off() {
        let typed = |kind: &str, body: &str| {
            format!(
                "---\nname: n\ndescription: {kind} note\nmetadata:\n  type: {kind}\n---\n\n{body}"
            )
        };
        let files = Files::default();
        // The closest file overall is feedback; the project file is further off.
        files.put("disk.md", &typed("feedback", "The disk filled up."));
        files.put(
            "mixed.md",
            &typed("project", "The disk filled up before the deploy."),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let index = dir.path().join("index.sqlite");
        let index = index.to_str().unwrap();
        let fake = Fake::new(false);
        let projects = SearchOptions {
            limit: 10,
            snippets: 2,
            kind: Some("project".into()),
            ..SearchOptions::default()
        };
        let (found, _) =
            semantic_search("storage", "/mem", &projects, &files, index, &fake, 1, 10).unwrap();
        let names: Vec<&str> = found.iter().map(|(found, _)| found.name.as_str()).collect();
        assert_eq!(names, ["mixed.md"]);
    }

    #[test]
    fn search_limits_passage_attempts_across_transports_and_fallback() {
        for reject in [false, true] {
            let files = Files::default();
            for n in 0..=SEARCH_PASSAGE_BUDGET {
                files.put(&format!("n{n:03}.md"), &format!("Disk note {n:03}"));
            }
            let dir = TempDir::new("dejavu-embed-budget-").unwrap();
            let index = dir.path().join("index.sqlite");
            let mut fake = Fake::new(true);
            if reject {
                fake.submit_error = Some(EmbedError {
                    retryable: false,
                    status: Some(400),
                    message: "unavailable".into(),
                });
            }
            semantic_search(
                "storage query",
                "/mem",
                &SearchOptions::default(),
                &files,
                index.to_str().unwrap(),
                &fake,
                1,
                10,
            )
            .unwrap();
            let sent = fake.sent.borrow();
            assert!(sent.last().unwrap().contains("storage query"));
            let accepted: usize = fake
                .batches
                .borrow()
                .iter()
                .map(|(rows, _)| rows.len())
                .sum();
            assert_eq!(
                fake.batch_attempts.get() + sent.len() - accepted - 1,
                SEARCH_PASSAGE_BUDGET
            );
            assert_eq!(fake.batch_attempts.get(), if reject { 100 } else { 200 });
            drop(sent);
            fake.finish_batches();
            let db = open(&dir);
            advance(&db, &fake, &options(2, true)).unwrap();
            let after = status(&db, &["/mem"]).unwrap();
            assert_eq!(after.pending + after.retry + after.submitted, 0);
            assert_eq!(after.done, 201);
        }
    }

    #[test]
    fn a_rejected_batch_submit_is_tried_once_per_run_with_a_one_line_note() {
        let files = Files::default();
        for n in 0..=BATCH_CHUNKS {
            files.put(&format!("n{n}.md"), "The disk filled up.");
        }
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let mut fake = Fake::new(true);
        fake.submit_error = Some(EmbedError {
            retryable: false,
            status: Some(400),
            message:
                "embedding provider returned HTTP 400: {\n  \"error\": \"FAILED_PRECONDITION\"\n}"
                    .into(),
        });
        let stats = advance(&database, &fake, &options(1, false)).unwrap();
        assert_eq!((fake.submits.get(), stats.embedded), (1, BATCH_CHUNKS + 1));
        assert_eq!(
            stats.notes,
            ["batch API unavailable (HTTP 400); used the standard endpoint"]
        );
    }

    fn page(title: &str, summary: &str, extra: &str, body: &str) -> String {
        format!(
            "---\ntitle: {title}\nsummary: {summary}\nkind: topic\nscope:\n  - /Users/me/Development/api\n{extra}updated: 2026-11-14\n---\n\n{body}"
        )
    }

    /// The wiki home holds pages, two gated pages (one with a folded trigger),
    /// the wiki's own index, and an inbox note that is not a page yet.
    fn wiki_corpus() -> Files {
        let files = Files::default();
        files.put(
            "space.md",
            &note("Root partition", "The root partition ran out of room."),
        );
        files.put_wiki(
            "pages/disk-cleanup.md",
            &page(
                "Disk cleanup",
                "Clearing caches on the Mac",
                "tags: [disk]\n",
                "The partition filled; clear the build caches.",
            ),
        );
        files.put_wiki(
            "pages/gated-vault.md",
            &page(
                "\"Gated: VAULT\"",
                "DO NOT READ UNLESS VAULT",
                "gated: VAULT MENTIONED\n",
                "secret partition plan, storage of the vault",
            ),
        );
        files.put_wiki(
            "pages/folded.md",
            &page(
                "Folded",
                "plain",
                "gated: >\n  PANCAKE TALK\n",
                "hidden partition pancake storage",
            ),
        );
        files.put_wiki("pages/index.md", "partition index of the wiki");
        files.put_wiki("pages/inbox/raw.md", "inbox partition storage draft");
        files.put_wiki("inbox/raw.md", "inbox partition storage note");
        files
    }

    fn with_wiki(options: SearchOptions) -> SearchOptions {
        SearchOptions {
            wiki: Some("/wiki/pages".into()),
            ..options
        }
    }

    #[test]
    fn wiki_listing_failure_preserves_vectors_without_using_them() {
        let dir = TempDir::new("dejavu-wiki-listing-").unwrap();
        let pages = dir.path().join("pages");
        let moved = dir.path().join("moved");
        let root = dir.path().join("mem");
        let index = dir.path().join("index.sqlite");
        std::fs::create_dir(&pages).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            pages.join("disk.md"),
            page("Disk", "Full disk", "", "The partition filled."),
        )
        .unwrap();
        let options = SearchOptions {
            wiki: Some(pages.to_str().unwrap().into()),
            limit: 10,
            ..Default::default()
        };
        let fake = Fake::new(false);
        let search = || {
            semantic_search(
                "storage is full",
                root.to_str().unwrap(),
                &options,
                &memory::Disk,
                index.to_str().unwrap(),
                &fake,
                1,
                10,
            )
        };
        assert_eq!(search().unwrap().0.len(), 1);
        fake.sent.borrow_mut().clear();
        std::fs::rename(&pages, &moved).unwrap();
        assert!(search().unwrap_err().contains(pages.to_str().unwrap()));
        std::fs::write(&pages, "not a directory").unwrap();
        assert!(search().unwrap_err().contains(pages.to_str().unwrap()));
        assert!(fake.sent.borrow().is_empty());
        std::fs::remove_file(&pages).unwrap();
        std::fs::rename(&moved, &pages).unwrap();
        assert_eq!(search().unwrap().0.len(), 1);
        assert_eq!(fake.sent.borrow().len(), 1); // query, not passage
        std::fs::remove_file(pages.join("disk.md")).unwrap();
        assert!(search().unwrap().0.is_empty());
        assert_eq!(
            status(&open(&dir), &[pages.to_str().unwrap()])
                .unwrap()
                .files,
            0
        );
    }

    #[test]
    fn wiki_pages_are_embedded_and_found_but_gated_pages_never_leave() {
        let files = wiki_corpus();
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let index = dir.path().join("index.sqlite");
        let index = index.to_str().unwrap();
        let fake = Fake::new(false);
        let all = with_wiki(SearchOptions {
            limit: 10,
            snippets: 2,
            ..SearchOptions::default()
        });

        // Meaning: "storage" is in neither readable file.
        let (found, _) =
            semantic_search("storage is full", "/mem", &all, &files, index, &fake, 1, 10).unwrap();
        let mut names: Vec<(&str, Source)> = found
            .iter()
            .map(|(found, _)| (found.name.as_str(), found.source))
            .collect();
        names.sort_by_key(|(name, _)| *name);
        assert_eq!(
            names,
            [
                ("disk-cleanup.md", Source::Wiki),
                ("space.md", Source::Memory)
            ]
        );
        let wiki = found
            .iter()
            .find(|(found, _)| found.source == Source::Wiki)
            .unwrap();
        assert_eq!(wiki.0.label(), "wiki:disk-cleanup");
        assert_eq!(
            wiki.0.description.as_deref(),
            Some("Clearing caches on the Mac")
        );
        assert_eq!(wiki.0.kind.as_deref(), Some("topic"));

        // Nothing gated, indexed, or outside pages/ was sent.
        let sent = fake.sent.borrow().join("\n");
        assert!(sent.contains("clear the build caches") && sent.contains("Disk cleanup"));
        for withheld in [
            "VAULT",
            "vault",
            "PANCAKE",
            "pancake",
            "index of the wiki",
            "inbox",
        ] {
            assert!(!sent.contains(withheld), "{withheld} was sent");
        }
        let database = open(&dir);
        let pages = status(&database, &["/wiki/pages"]).unwrap();
        assert_eq!((pages.files, pages.skipped_files), (3, 2));
        let stored: i64 = database
            .query_row(
                "SELECT count(*) FROM memory_chunks WHERE path LIKE '%gated%' OR path LIKE '%folded%' OR text LIKE '%vault%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0);

        // Keywords: gated pages never match, even on their own words.
        let keyword = |query: &str, options: &SearchOptions| {
            memory::search_memories(query, "/mem", options, &files)
                .unwrap()
                .0
                .into_iter()
                .map(|found| found.label())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keyword("partition", &all),
            ["-proj/space.md", "wiki:disk-cleanup"]
        );
        assert!(keyword("vault", &all).is_empty());
        assert!(keyword("pancake", &all).is_empty());
        assert!(keyword("inbox", &all).is_empty());

        // A page's scope places it in a project; its kind is its type.
        let api = SearchOptions {
            project: Some("development-api".into()),
            ..all.clone()
        };
        assert_eq!(keyword("partition", &api), ["wiki:disk-cleanup"]);
        let (found, _) =
            semantic_search("storage is full", "/mem", &api, &files, index, &fake, 2, 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.name, "disk-cleanup.md");
        let topics = SearchOptions {
            kind: Some("Topic".into()),
            ..all.clone()
        };
        assert_eq!(keyword("partition", &topics), ["wiki:disk-cleanup"]);

        // Gating a page later deletes its stored passages.
        files.put_wiki(
            "pages/disk-cleanup.md",
            &page(
                "Disk cleanup",
                "Clearing caches on the Mac",
                "gated: SOMETHING\n",
                "The partition filled; clear the build caches.",
            ),
        );
        let mut database = open(&dir);
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &files,
            3,
        )
        .unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 0);
        let (found, _) =
            semantic_search("storage is full", "/mem", &all, &files, index, &fake, 4, 10).unwrap();
        assert!(
            found
                .iter()
                .all(|(found, _)| found.source == Source::Memory)
        );
    }

    #[test]
    fn wiki_hits_list_first_and_each_group_keeps_its_order() {
        let wiki = |name: &str| MemoryMatch {
            project: "wiki".into(),
            path: format!("/wiki/pages/{name}"),
            source: Source::Wiki,
            ..found(name)
        };
        let ranked = fuse(
            vec![found("m1.md"), wiki("w1.md"), found("m2.md"), wiki("w2.md")],
            vec![],
            10,
        );
        let names: Vec<String> = wiki_first(ranked)
            .into_iter()
            .map(|ranked| ranked.found.name)
            .collect();
        assert_eq!(names, ["w1.md", "w2.md", "m1.md", "m2.md"]);
    }

    #[test]
    fn any_gated_key_marker_or_odd_frontmatter_skips_a_page() {
        let reason = |extra: &str| {
            let text = page("t", "s", extra, "body");
            chunk_page("p.md", &text).err()
        };
        assert_eq!(reason(""), None);
        assert_eq!(reason("tags: [gated, wiki]\n"), None);
        assert_eq!(reason("notes: delegated: soon\n"), None);
        for gated in [
            "gated: TRIGGER\n",
            "gated: \"no\"\n",
            "gated: false\n",
            "gated:\n",
            "Gated: |\n  multi\n  line\n",
            "gated:\n  - TRIGGER\n",
            "\"gated\": TRIGGER\n",
            "'gated' : TRIGGER\n",
            "meta: {gated: no}\n",
            "meta: {\"gated\": \"x\"}\n",
            "  gated private\n",
            "notes: >\n  please do not\n  read unless asked\n",
        ] {
            assert_eq!(reason(gated), Some("gated"), "{gated}");
        }
        // A quoted title carrying the marker gates the page.
        assert_eq!(
            chunk_page(
                "p.md",
                "---\ntitle: \"Gated: DO NOT READ UNLESS X\"\nsummary: s\n---\n\nbody"
            )
            .err(),
            Some("gated")
        );
        assert_eq!(
            chunk_page("Do Not Read Unless X.md", &page("t", "s", "", "body")).err(),
            Some("gated")
        );
        // Frontmatter that is missing, never closes, or has a line of another
        // shape could hide a trigger: the page is skipped.
        for malformed in [
            "plain body, no frontmatter",
            "---\ntitle: t\nsummary: s\n\nbody",
            "---\ntitle: t\n{weird: yes}\n---\n\nbody",
            "---\ntitle: t\njust words\n---\n\nbody",
            "---\ntitle:t\n---\n\nbody",
        ] {
            assert_eq!(
                chunk_page("p.md", malformed).err(),
                Some("malformed"),
                "{malformed}"
            );
        }
        assert_eq!(chunk_page("index.md", "anything").err(), Some("index"));
        assert_eq!(chunk_page("SCHEMA.md", "anything").err(), Some("index"));
    }

    #[test]
    fn a_page_gated_without_a_size_or_mtime_change_loses_its_rows_unsent() {
        let files = Files::default();
        let open_page = page("Disk", "s", "notes: TOPIC\n", "The disk filled up.");
        let gated_page = page("Disk", "s", "gated: TOPIC\n", "The disk filled up.");
        assert_eq!(open_page.len(), gated_page.len());
        files.put_wiki("pages/disk.md", &open_page);
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &files,
            1,
        )
        .unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().pending, 1);

        // Same length and the same version: the stat shortcut would skip it.
        files
            .0
            .borrow_mut()
            .get_mut("/wiki/pages/disk.md")
            .unwrap()
            .0 = gated_page;
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &files,
            2,
        )
        .unwrap();
        let state = status(&database, &["/wiki/pages"]).unwrap();
        assert_eq!((state.chunks, state.skipped_files), (0, 1));
        let fake = Fake::new(false);
        let advanced = advance(&database, &fake, &options(3, true)).unwrap();
        assert_eq!(advanced.embedded, 0);
        assert!(fake.sent.borrow().is_empty());

        // An unreadable page loses its rows too.
        files.put_wiki("pages/disk.md", &open_page);
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &files,
            4,
        )
        .unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().pending, 1);
        struct Unreadable<'a>(&'a Files);
        impl MemoryStore for Unreadable<'_> {
            fn glob(&self, root: &str) -> Result<Vec<String>, String> {
                self.0.glob(root)
            }
            fn glob_wiki(&self, pages: &str) -> Result<Option<Vec<String>>, String> {
                self.0.glob_wiki(pages)
            }
            fn read(&self, _: &str) -> Result<String, String> {
                Err("EACCES".into())
            }
            fn stat(&self, path: &str) -> Option<(u64, i64)> {
                self.0.stat(path)
            }
        }
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &Unreadable(&files),
            5,
        )
        .unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 0);
    }

    #[test]
    fn a_run_sends_only_rows_under_the_roots_it_synced() {
        let files = Files::default();
        files.put("disk.md", &note("Disk", "The disk filled up."));
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        let elsewhere = AdvanceOptions {
            roots: &["/other"],
            ..options(2, true)
        };
        assert_eq!(advance(&database, &fake, &elsewhere).unwrap().embedded, 0);
        assert!(fake.sent.borrow().is_empty());
        assert_eq!(
            advance(&database, &fake, &options(3, true))
                .unwrap()
                .embedded,
            1
        );
    }

    #[test]
    fn a_page_gated_after_the_sync_does_not_push_valid_hits_out() {
        let files = std::rc::Rc::new(Files::default());
        let open_page = page("Disk", "s", "", "The disk filled up.");
        files.put_wiki("pages/disk.md", &open_page);
        files.put(
            "mixed.md",
            &note("Deploy notes", "The disk filled up before the deploy."),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let index = dir.path().join("index.sqlite");
        let index = index.to_str().unwrap();
        let one = with_wiki(SearchOptions {
            limit: 1,
            snippets: 2,
            ..SearchOptions::default()
        });
        let (found, _) = semantic_search(
            "storage",
            "/mem",
            &one,
            &*files,
            index,
            &Fake::new(false),
            1,
            1,
        )
        .unwrap();
        assert_eq!(found[0].0.name, "disk.md");

        // The page is gated after this search synced and before it ranks:
        // its stored vector is the closest, yet the memory file still shows.
        let mut fake = Fake::new(false);
        let shared = files.clone();
        fake.on_embed = Some(Box::new(move || {
            shared.put_wiki(
                "pages/disk.md",
                &page("Disk", "s", "gated: TOPIC\n", "The disk filled up."),
            );
        }));
        let (found, _) =
            semantic_search("storage", "/mem", &one, &*files, index, &fake, 2, 1).unwrap();
        let names: Vec<&str> = found.iter().map(|(found, _)| found.name.as_str()).collect();
        assert_eq!(names, ["mixed.md"]);
    }

    #[test]
    fn wiki_batches_count_only_batches_holding_wiki_chunks() {
        let files = wiki_corpus();
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(
            &mut database,
            "/mem",
            Some("/wiki/pages"),
            &Rules::default(),
            &files,
            1,
        )
        .unwrap();
        let fake = Fake::new(true);
        let memory_only = AdvanceOptions {
            roots: &["/mem"],
            ..options(2, false)
        };
        assert_eq!(
            advance(&database, &fake, &memory_only).unwrap().submitted,
            1
        );
        assert_eq!(status(&database, &["/mem"]).unwrap().batches, 1);
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().batches, 0);
        advance(&database, &fake, &options(3, false)).unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().batches, 1);
        assert_eq!(
            status(&database, &["/mem", "/wiki/pages"]).unwrap().batches,
            2
        );
    }

    fn texts_of(database: &Connection, name: &str) -> Vec<String> {
        let mut statement = database
            .prepare("SELECT text FROM memory_chunks WHERE path = ? ORDER BY chunk_no")
            .unwrap();
        statement
            .query_map([format!("/mem/-proj/memory/{name}")], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn rules_keep_off_and_frozen_vectors_drop_skipped_ones_and_resync_when_removed() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        files.put("b.md", "Ship on Friday.");
        files.put("c.md", "Pancakes for breakfast.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        assert_eq!(
            advance(&database, &fake, &options(1, true))
                .unwrap()
                .embedded,
            3
        );

        let rules = Rules::parse(
            "off /mem/-proj/memory/a.md\nfreeze /mem/-proj/memory/b.md\nskip /mem/-proj/memory/c.md",
            "/h",
        )
        .unwrap();
        files.put("a.md", "The disk filled up again.");
        files.put("b.md", "Ship on Monday.");
        sync(&mut database, "/mem", None, &rules, &files, 2).unwrap();
        assert_eq!(
            advance(&database, &fake, &options(2, true))
                .unwrap()
                .embedded,
            0
        );
        assert_eq!(texts_of(&database, "a.md"), ["The disk filled up."]);
        assert_eq!(texts_of(&database, "b.md"), ["Ship on Friday."]);
        assert!(texts_of(&database, "c.md").is_empty());
        // A second sync under the same rules changes nothing.
        let again = sync(&mut database, "/mem", None, &rules, &files, 3).unwrap();
        assert_eq!((again.chunks_added, again.chunks_removed), (0, 0));

        // Without the rules every file syncs again, the unedited one included.
        fake.sent.borrow_mut().clear();
        sync(&mut database, "/mem", None, &Rules::default(), &files, 4).unwrap();
        assert_eq!(
            advance(&database, &fake, &options(4, true))
                .unwrap()
                .embedded,
            3
        );
        let sent = fake.sent.borrow();
        for text in [
            "Pancakes for breakfast.",
            "Ship on Monday.",
            "The disk filled up again.",
        ] {
            assert!(
                sent.iter().any(|line| line.ends_with(text)),
                "{text} not sent"
            );
        }
    }

    #[test]
    fn an_off_file_is_never_sent_and_a_frozen_file_that_becomes_gated_loses_its_rows() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        files.put("b.md", "Ship on Friday.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let rules = Rules::parse(
            "off /mem/-proj/memory/a.md\nfreeze /mem/-proj/memory/b.md",
            "/h",
        )
        .unwrap();
        let fake = Fake::new(false);
        sync(&mut database, "/mem", None, &rules, &files, 2).unwrap();
        advance(&database, &fake, &options(2, true)).unwrap();
        assert_eq!(fake.sent.borrow().len(), 1);
        assert!(fake.sent.borrow()[0].ends_with("Ship on Friday."));
        assert!(texts_of(&database, "a.md").is_empty());

        files.put(
            "b.md",
            &note("Do not read unless the release is named", "Ship on Friday."),
        );
        sync(&mut database, "/mem", None, &rules, &files, 3).unwrap();
        assert!(texts_of(&database, "b.md").is_empty());
    }

    #[test]
    fn a_new_summary_or_title_re_embeds_nothing_and_is_stored_for_later() {
        let files = Files::default();
        files.put_wiki(
            "pages/disk.md",
            &page(
                "Disk",
                "Root partition",
                "",
                "The disk filled up.\n\n## Ship\nDeploy on Friday.",
            ),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        let wiki = Some("/wiki/pages");
        sync(&mut database, "/mem", wiki, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        assert_eq!(
            advance(&database, &fake, &options(1, true))
                .unwrap()
                .embedded,
            2
        );

        files.put_wiki(
            "pages/disk.md",
            &page(
                "Disks",
                "Root partition, cleaned weekly",
                "",
                "The disk filled up.\n\n## Ship\nDeploy on Monday.",
            ),
        );
        let synced = sync(&mut database, "/mem", wiki, &Rules::default(), &files, 2).unwrap();
        assert_eq!((synced.chunks_added, synced.chunks_removed), (1, 1));
        fake.sent.borrow_mut().clear();
        assert_eq!(
            advance(&database, &fake, &options(2, true))
                .unwrap()
                .embedded,
            1
        );
        assert!(fake.sent.borrow()[0].ends_with("Deploy on Monday."));
        let titles: Vec<String> = database
            .prepare("SELECT DISTINCT title FROM memory_chunks")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            titles,
            ["Disks [wiki:disk]: Root partition, cleaned weekly"]
        );
    }

    #[test]
    fn a_title_that_turns_secret_withholds_the_passage_and_queues_it_again_once_clean() {
        let files = Files::default();
        files.put("a.md", &note("Disk notes", "The disk filled up."));
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        advance(&database, &fake, &options(1, true)).unwrap();

        files.put(
            "a.md",
            &note(
                "Disk notes ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "The disk filled up.",
            ),
        );
        sync(&mut database, "/mem", None, &Rules::default(), &files, 2).unwrap();
        let (row_status, stored): (ChunkStatus, String) = database
            .query_row(
                "SELECT status, title || text FROM memory_chunks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((row_status, stored.as_str()), (ChunkStatus::Withheld, ""));

        files.put("a.md", &note("Disk notes", "The disk filled up."));
        sync(&mut database, "/mem", None, &Rules::default(), &files, 3).unwrap();
        assert_eq!(status(&database, &["/mem"]).unwrap().pending, 1);
    }

    #[test]
    fn rows_hashed_with_their_title_keep_their_vectors_after_the_move() {
        // One passage's text is another's old title-and-text key material:
        // `T\nX` and `X`, apart because the first fills a chunk on its own.
        let title = "a [-proj]: Disk notes";
        let long = "disk ".repeat(330);
        let body = format!("{title}\n{long}\n\n{long}\n\n## Ship\nDeploy on Friday.");
        let files = Files::default();
        files.put("a.md", &note("Disk notes", &body));
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let fake = Fake::new(false);
        assert_eq!(
            advance(&database, &fake, &options(1, true))
                .unwrap()
                .embedded,
            3
        );
        // As an index written before 2026-11-23 holds them: sha256(title \n text).
        let rows: Vec<(i64, String, String)> = database
            .prepare("SELECT id, title, text FROM memory_chunks")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (id, title, text) in rows {
            let old = hex(&Sha256::digest(format!("{title}\n{text}").as_bytes()));
            database
                .execute(
                    "UPDATE memory_chunks SET content_sha = ? WHERE id = ?",
                    params![old, id],
                )
                .unwrap();
        }
        database
            .execute("DELETE FROM memory_meta WHERE key = 'passage_sha_text'", [])
            .unwrap();
        rehash_passages(&database).unwrap();
        files.put("a.md", &note("Disk notes, edited", &body));
        let synced = sync(&mut database, "/mem", None, &Rules::default(), &files, 2).unwrap();
        assert_eq!((synced.chunks_added, synced.chunks_removed), (0, 0));
        assert_eq!(status(&database, &["/mem"]).unwrap().done, 3);
    }

    #[test]
    fn a_path_that_looks_like_a_credential_is_never_stored_and_old_rows_go() {
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        // As an older dejavu stored it.
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        database
            .execute(
                "UPDATE memory_chunks SET path = '/mem/-proj/memory/' || ? || '.md'",
                [token],
            )
            .unwrap();
        database
            .execute(
                "UPDATE memory_files SET path = '/mem/-proj/memory/' || ? || '.md'",
                [token],
            )
            .unwrap();
        files.remove("a.md");
        files.put(&format!("{token}.md"), "The disk filled up.");
        sync(&mut database, "/mem", None, &Rules::default(), &files, 2).unwrap();
        let stored: i64 = database
            .query_row(
                "SELECT (SELECT count(*) FROM memory_chunks WHERE path LIKE '%ghp_%')
                      + (SELECT count(*) FROM memory_files WHERE path LIKE '%ghp_%')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[test]
    fn a_sync_that_read_a_file_before_its_next_edit_leaves_it_for_the_next_sync() {
        /// Reads a file, then sees it edited before the sync writes anything.
        struct EditedAfterRead<'a>(&'a Files);
        impl MemoryStore for EditedAfterRead<'_> {
            fn glob(&self, root: &str) -> Result<Vec<String>, String> {
                self.0.glob(root)
            }
            fn read(&self, path: &str) -> Result<String, String> {
                let text = self.0.read(path)?;
                self.0.put_at(path.to_string(), "Pancakes for breakfast.");
                Ok(text)
            }
            fn stat(&self, path: &str) -> Option<(u64, i64)> {
                self.0.stat(path)
            }
        }
        let files = Files::default();
        files.put("a.md", "The disk filled up.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        // The first version is queued; then a sync reads the second while a third lands.
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        files.put("a.md", "Ship on Friday.");
        let raced = sync(
            &mut database,
            "/mem",
            None,
            &Rules::default(),
            &EditedAfterRead(&files),
            2,
        )
        .unwrap();
        assert_eq!((raced.chunks_added, raced.chunks_removed), (0, 1));
        assert!(texts_of(&database, "a.md").is_empty());
        sync(&mut database, "/mem", None, &Rules::default(), &files, 3).unwrap();
        assert_eq!(texts_of(&database, "a.md"), ["Pancakes for breakfast."]);
    }

    #[test]
    fn a_page_that_reads_again_after_failing_gets_its_rows_back() {
        struct Unreadable<'a>(&'a Files);
        impl MemoryStore for Unreadable<'_> {
            fn glob(&self, root: &str) -> Result<Vec<String>, String> {
                self.0.glob(root)
            }
            fn glob_wiki(&self, pages: &str) -> Result<Option<Vec<String>>, String> {
                self.0.glob_wiki(pages)
            }
            fn read(&self, _: &str) -> Result<String, String> {
                Err("EACCES".into())
            }
            fn stat(&self, path: &str) -> Option<(u64, i64)> {
                self.0.stat(path)
            }
        }
        let files = Files::default();
        files.put_wiki(
            "pages/disk.md",
            &page("Disk", "Root", "", "The disk filled up."),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        let wiki = Some("/wiki/pages");
        sync(
            &mut database,
            "/mem",
            wiki,
            &Rules::default(),
            &Unreadable(&files),
            1,
        )
        .unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 0);
        // Permissions restored: same size and mtime.
        sync(&mut database, "/mem", wiki, &Rules::default(), &files, 2).unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 1);
    }

    #[test]
    fn a_passage_withheld_while_an_earlier_group_was_sent_is_not_sent() {
        let files = Files::default();
        for n in 0..STANDARD_GROUP {
            files.put(&format!("n{n:03}.md"), &format!("Deploy note {n}."));
        }
        files.put("z.md", "Last disk note.");
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        sync(&mut database, "/mem", None, &Rules::default(), &files, 1).unwrap();
        let path = dir
            .path()
            .join("index.sqlite")
            .to_str()
            .unwrap()
            .to_string();
        let mut fake = Fake::new(false);
        // While the first group is out, another process withholds the last passage.
        fake.on_embed = Some(Box::new(move || {
            open_store(&path)
                .unwrap()
                .execute(
                    &format!(
                        "UPDATE memory_chunks SET status = {}, text = '', title = ''
                         WHERE path LIKE '%/z.md'",
                        Change::Withhold.target().sql()
                    ),
                    [],
                )
                .unwrap();
        }));
        let stats = advance(&database, &fake, &options(1, true)).unwrap();
        assert_eq!((stats.embedded, stats.discarded), (STANDARD_GROUP, 1));
        assert!(
            !fake
                .sent
                .borrow()
                .iter()
                .any(|text| text.contains("Last disk note"))
        );
    }

    #[test]
    fn an_off_wiki_page_that_becomes_gated_still_loses_its_rows() {
        let files = Files::default();
        files.put_wiki(
            "pages/disk.md",
            &page("Disk", "Root partition", "", "The disk filled up."),
        );
        let dir = TempDir::new("dejavu-embed-").unwrap();
        let mut database = open(&dir);
        let wiki = Some("/wiki/pages");
        sync(&mut database, "/mem", wiki, &Rules::default(), &files, 1).unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 1);

        let rules = Rules::parse("off wiki:disk", "/h").unwrap();
        files.put_wiki(
            "pages/disk.md",
            &page(
                "Disk",
                "Root partition",
                "gated: DISK SECRET\n",
                "The disk filled up.",
            ),
        );
        sync(&mut database, "/mem", wiki, &rules, &files, 2).unwrap();
        assert_eq!(status(&database, &["/wiki/pages"]).unwrap().chunks, 0);
    }
}
