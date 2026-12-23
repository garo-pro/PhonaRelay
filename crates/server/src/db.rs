//! SQLite storage: peers, API tokens, jobs and statistics.
//!
//! Statements are tiny and SQLite runs in WAL mode, so the connection is shared
//! behind a mutex and used directly from async code. While a job runs, though, nobody
//! waits for the disk: what a job writes goes through [`Db::later`] to a thread with its
//! own connection, and API tokens are looked up on a connection that never writes, which
//! WAL mode lets read at any time.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;

use anyhow::Context;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tracing::warn;
use uuid::Uuid;

/// How exactly the last use of a token is known, in seconds.
const TOKEN_USE_INTERVAL: i64 = 60;

/// Current UNIX time in seconds.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS peers (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    public_key     TEXT NOT NULL,
    token_hash     TEXT NOT NULL UNIQUE,
    created_at     INTEGER NOT NULL,
    last_seen      INTEGER NOT NULL,
    client_version TEXT NOT NULL DEFAULT '',
    device_json    TEXT,
    backend        TEXT,
    score          REAL,
    score_voice    TEXT
);

CREATE TABLE IF NOT EXISTS api_tokens (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_used  INTEGER,
    expires_at INTEGER,
    revoked    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS jobs (
    id                TEXT PRIMARY KEY,
    api_token_id      TEXT,
    created_at        INTEGER NOT NULL,
    finished_at       INTEGER,
    status            TEXT NOT NULL,
    voice             TEXT NOT NULL,
    language          TEXT NOT NULL,
    text_chars        INTEGER NOT NULL,
    audio_ms          INTEGER NOT NULL,
    parts             INTEGER NOT NULL,
    queue_ms          INTEGER,
    total_ms          INTEGER,
    override_rejected INTEGER NOT NULL DEFAULT 0,
    error             TEXT
);
CREATE INDEX IF NOT EXISTS jobs_created ON jobs(created_at);

CREATE TABLE IF NOT EXISTS job_parts (
    id               TEXT PRIMARY KEY,
    job_id           TEXT NOT NULL,
    peer_id          TEXT,
    created_at       INTEGER NOT NULL,
    status           TEXT NOT NULL,
    text_chars       INTEGER NOT NULL,
    audio_ms         INTEGER NOT NULL,
    offer_ms         INTEGER,
    processing_ms    INTEGER,
    first_audio_ms   INTEGER,
    error            TEXT
);
CREATE INDEX IF NOT EXISTS job_parts_created ON job_parts(created_at);
CREATE INDEX IF NOT EXISTS job_parts_peer ON job_parts(peer_id);

CREATE TABLE IF NOT EXISTS peer_sessions (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_id         TEXT NOT NULL,
    connected_at    INTEGER NOT NULL,
    disconnected_at INTEGER
);
CREATE INDEX IF NOT EXISTS peer_sessions_peer ON peer_sessions(peer_id);
"#;

/// A stored peer.
#[derive(Debug, Clone)]
pub struct PeerRow {
    pub id: Uuid,
    pub name: String,
    pub public_key: String,
    pub created_at: i64,
    pub last_seen: i64,
    pub client_version: String,
    pub device_json: Option<String>,
    pub backend: Option<String>,
    pub score: Option<f64>,
    pub score_voice: Option<String>,
}

/// A stored API token (without the secret).
#[derive(Debug, Clone)]
pub struct ApiTokenRow {
    pub id: Uuid,
    pub name: String,
    pub created_at: i64,
    pub last_used: Option<i64>,
    pub expires_at: Option<i64>,
    pub revoked: bool,
}

/// Values recorded for a finished job.
#[derive(Debug, Clone)]
pub struct JobRecord {
    pub id: Uuid,
    pub api_token_id: Uuid,
    pub created_at: i64,
    pub status: &'static str,
    pub voice: String,
    pub language: String,
    pub text_chars: u64,
    /// 0 for failed jobs.
    pub audio_ms: u64,
    pub parts: usize,
    pub queue_ms: Option<u64>,
    pub total_ms: u64,
    pub override_rejected: bool,
    pub error: Option<String>,
}

/// Values recorded for one attempt of a job part on a peer.
#[derive(Debug, Clone)]
pub struct PartRecord {
    pub id: Uuid,
    pub job_id: Uuid,
    pub peer_id: Option<Uuid>,
    pub status: &'static str,
    pub text_chars: u64,
    /// 0 unless the attempt succeeded.
    pub audio_ms: u64,
    pub offer_ms: Option<u64>,
    pub processing_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub error: Option<String>,
}

/// Something to store that nobody waits for.
#[derive(Debug)]
pub enum Write {
    Job(JobRecord),
    Part(PartRecord),
    Score { peer: Uuid, score: f64, voice: String },
    TokenUsed { id: Uuid, at: i64 },
}

impl Write {
    fn run(&self, conn: &Connection) -> rusqlite::Result<()> {
        match self {
            Self::Job(job) => record_job(conn, job),
            Self::Part(part) => record_part(conn, part),
            Self::Score { peer, score, voice } => conn
                .prepare_cached("UPDATE peers SET score = ?2, score_voice = ?3 WHERE id = ?1")?
                .execute(params![peer.to_string(), score, voice])
                .map(drop),
            Self::TokenUsed { id, at } => conn
                .prepare_cached("UPDATE api_tokens SET last_used = ?2 WHERE id = ?1")?
                .execute(params![id.to_string(), at])
                .map(drop),
        }
    }
}

/// The parts of a database file that keep jobs from waiting for the disk.
struct Background {
    reader: Mutex<Connection>,
    /// `None` only while dropping, which ends the thread.
    writes: Option<Sender<Write>>,
    writer: Option<JoinHandle<()>>,
}

impl Background {
    fn start(path: &Path) -> anyhow::Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let reader = Connection::open_with_flags(path, flags)?;
        reader.busy_timeout(std::time::Duration::from_secs(5))?;
        let conn = Connection::open(path)?;
        configure(&conn)?;
        let (writes, queue) = channel();
        let writer = std::thread::Builder::new()
            .name("database".into())
            .spawn(move || write_all(&conn, &queue))?;
        Ok(Self {
            reader: Mutex::new(reader),
            writes: Some(writes),
            writer: Some(writer),
        })
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        // The thread stores what is still waiting and then ends.
        self.writes.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn write_all(conn: &Connection, queue: &Receiver<Write>) {
    while let Ok(write) = queue.recv() {
        if let Err(e) = write.run(conn) {
            warn!("storing statistics failed: {e:#}");
        }
    }
}

/// The database handle.
pub struct Db {
    conn: Mutex<Connection>,
    /// `None` for a database in memory, which only one connection can see.
    background: Option<Background>,
}

fn parse_uuid(text: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
}

impl Db {
    /// Opens (and creates) the database file.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let opening = || format!("opening {}", path.display());
        let mut db = Self::init(Connection::open(path).with_context(opening)?)?;
        db.background = Some(Background::start(path).with_context(opening)?);
        Ok(db)
    }

    /// An in-memory database for tests.
    #[cfg(test)]
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        configure(&conn)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
            background: None,
        })
    }

    /// Stores something without making the caller wait for the disk.
    pub fn later(&self, write: Write) {
        match self.background.as_ref().and_then(|b| b.writes.as_ref()) {
            Some(writes) => {
                let _ = writes.send(write);
            }
            None => {
                if let Err(e) = write.run(&self.conn()) {
                    warn!("storing statistics failed: {e:#}");
                }
            }
        }
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("database lock poisoned")
    }

    // ----- peers -----

    pub fn insert_peer(
        &self,
        id: Uuid,
        name: &str,
        public_key: &str,
        token_hash: &str,
        client_version: &str,
    ) -> anyhow::Result<()> {
        let t = now();
        self.conn().execute(
            "INSERT INTO peers (id, name, public_key, token_hash, created_at, last_seen, client_version) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![id.to_string(), name, public_key, token_hash, t, client_version],
        )?;
        Ok(())
    }

    const PEER_COLUMNS: &'static str =
        "id, name, public_key, created_at, last_seen, client_version, device_json, backend, score, score_voice";

    fn peer_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRow> {
        Ok(PeerRow {
            id: parse_uuid(row.get(0)?)?,
            name: row.get(1)?,
            public_key: row.get(2)?,
            created_at: row.get(3)?,
            last_seen: row.get(4)?,
            client_version: row.get(5)?,
            device_json: row.get(6)?,
            backend: row.get(7)?,
            score: row.get(8)?,
            score_voice: row.get(9)?,
        })
    }

    pub fn peer_by_token_hash(&self, token_hash: &str) -> anyhow::Result<Option<PeerRow>> {
        let sql = format!("SELECT {} FROM peers WHERE token_hash = ?1", Self::PEER_COLUMNS);
        Ok(self
            .conn()
            .query_row(&sql, params![token_hash], Self::peer_from_row)
            .optional()?)
    }

    pub fn list_peers(&self) -> anyhow::Result<Vec<PeerRow>> {
        let sql = format!("SELECT {} FROM peers ORDER BY name", Self::PEER_COLUMNS);
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], Self::peer_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Updates `last_seen`. Returns false when the peer no longer exists (revoked or expired).
    pub fn touch_peer(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(self.conn().execute(
            "UPDATE peers SET last_seen = ?2 WHERE id = ?1",
            params![id.to_string(), now()],
        )? > 0)
    }

    pub fn update_peer_hello(
        &self,
        id: Uuid,
        client_version: &str,
        device_json: &str,
        backend: &str,
    ) -> anyhow::Result<()> {
        self.conn().execute(
            "UPDATE peers SET client_version = ?2, device_json = ?3, last_seen = ?4,
                 score = CASE WHEN backend IS ?5 THEN score ELSE NULL END,
                 score_voice = CASE WHEN backend IS ?5 THEN score_voice ELSE NULL END,
                 backend = ?5
             WHERE id = ?1",
            params![id.to_string(), client_version, device_json, now(), backend],
        )?;
        Ok(())
    }

    pub fn update_peer_score(&self, id: Uuid, score: f64, voice: &str) -> anyhow::Result<()> {
        self.conn().execute(
            "UPDATE peers SET score = ?2, score_voice = ?3 WHERE id = ?1",
            params![id.to_string(), score, voice],
        )?;
        Ok(())
    }

    /// Removes a peer (revocation). Returns true if it existed.
    pub fn delete_peer(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM peers WHERE id = ?1", params![id.to_string()])?
            > 0)
    }

    /// Removes peers that have not been seen since `cutoff`. Returns their ids.
    pub fn expire_peers(&self, cutoff: i64) -> anyhow::Result<Vec<Uuid>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("DELETE FROM peers WHERE last_seen < ?1 RETURNING id")?;
        let ids = stmt
            .query_map(params![cutoff], |r| parse_uuid(r.get(0)?))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn open_session(&self, peer_id: Uuid) -> anyhow::Result<i64> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO peer_sessions (peer_id, connected_at) VALUES (?1, ?2)",
            params![peer_id.to_string(), now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn close_session(&self, session_id: i64) -> anyhow::Result<()> {
        self.conn().execute(
            "UPDATE peer_sessions SET disconnected_at = ?2 WHERE id = ?1",
            params![session_id, now()],
        )?;
        Ok(())
    }

    /// Closes sessions left open by a crash.
    pub fn close_dangling_sessions(&self) -> anyhow::Result<()> {
        self.conn().execute(
            "UPDATE peer_sessions SET disconnected_at = (SELECT MAX(last_seen) FROM peers WHERE peers.id = peer_sessions.peer_id)
             WHERE disconnected_at IS NULL",
            [],
        )?;
        self.conn().execute(
            "UPDATE peer_sessions SET disconnected_at = connected_at WHERE disconnected_at IS NULL OR disconnected_at < connected_at",
            [],
        )?;
        Ok(())
    }

    // ----- API tokens -----

    pub fn insert_api_token(
        &self,
        id: Uuid,
        name: &str,
        token_hash: &str,
        expires_at: Option<i64>,
    ) -> anyhow::Result<()> {
        self.conn().execute(
            "INSERT INTO api_tokens (id, name, token_hash, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id.to_string(), name, token_hash, now(), expires_at],
        )?;
        Ok(())
    }

    /// Returns the id of a valid (not revoked, not expired) API token and marks it as used.
    pub fn use_api_token(&self, token_hash: &str) -> anyhow::Result<Option<Uuid>> {
        let at = now();
        let found: Option<(String, Option<i64>)> = {
            let conn = match &self.background {
                Some(background) => background.reader.lock().expect("database lock poisoned"),
                None => self.conn(),
            };
            let mut stmt = conn.prepare_cached(
                "SELECT id, last_used FROM api_tokens
                 WHERE token_hash = ?1 AND revoked = 0 AND (expires_at IS NULL OR expires_at > ?2)",
            )?;
            stmt.query_row(params![token_hash, at], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
        };
        let Some((id, last_used)) = found else { return Ok(None) };
        let id = parse_uuid(id)?;
        if last_used.is_none_or(|t| at - t >= TOKEN_USE_INTERVAL) {
            self.later(Write::TokenUsed { id, at });
        }
        Ok(Some(id))
    }

    pub fn list_api_tokens(&self) -> anyhow::Result<Vec<ApiTokenRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, created_at, last_used, expires_at, revoked FROM api_tokens ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ApiTokenRow {
                    id: parse_uuid(r.get(0)?)?,
                    name: r.get(1)?,
                    created_at: r.get(2)?,
                    last_used: r.get(3)?,
                    expires_at: r.get(4)?,
                    revoked: r.get::<_, i64>(5)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn revoke_api_token(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(self.conn().execute(
            "UPDATE api_tokens SET revoked = 1 WHERE id = ?1",
            params![id.to_string()],
        )? > 0)
    }

    /// Runs a closure with the raw connection (used by the statistics queries).
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> anyhow::Result<T> {
        Ok(f(&self.conn())?)
    }
}

fn record_job(conn: &Connection, job: &JobRecord) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO jobs (id, api_token_id, created_at, finished_at, status, voice, language, text_chars, audio_ms, parts,
                                      queue_ms, total_ms, override_rejected, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?
    .execute(params![
            job.id.to_string(),
            job.api_token_id.to_string(),
            job.created_at,
            now(),
            job.status,
            job.voice,
            job.language,
            to_i64(job.text_chars),
            to_i64(job.audio_ms),
            job.parts as i64,
            job.queue_ms.map(to_i64),
            to_i64(job.total_ms),
            job.override_rejected,
            job.error,
        ])?;
    Ok(())
}

fn record_part(conn: &Connection, part: &PartRecord) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO job_parts (id, job_id, peer_id, created_at, status, text_chars, audio_ms, offer_ms, processing_ms, first_audio_ms, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?
    .execute(params![
            part.id.to_string(),
            part.job_id.to_string(),
            part.peer_id.map(|p| p.to_string()),
            now(),
            part.status,
            to_i64(part.text_chars),
            to_i64(part.audio_ms),
            part.offer_ms.map(to_i64),
            part.processing_ms.map(to_i64),
            part.first_audio_ms.map(to_i64),
            part.error,
        ])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_lifecycle() {
        let db = Db::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        db.insert_peer(id, "desk", "pk", "hash", "0.1.0").unwrap();
        assert_eq!(db.peer_by_token_hash("hash").unwrap().unwrap().id, id);
        assert!(db.peer_by_token_hash("other").unwrap().is_none());

        db.update_peer_hello(id, "0.1.1", "{}", "directml").unwrap();
        db.update_peer_score(id, 25.0, "en_US-lessac-medium").unwrap();
        let row = db.peer_by_token_hash("hash").unwrap().unwrap();
        assert_eq!(row.score, Some(25.0));

        // Changing the backend invalidates the score.
        db.update_peer_hello(id, "0.1.1", "{}", "cpu").unwrap();
        assert_eq!(db.peer_by_token_hash("hash").unwrap().unwrap().score, None);

        assert!(db.expire_peers(now() - 10).unwrap().is_empty());
        assert_eq!(db.expire_peers(now() + 10).unwrap(), vec![id]);
        assert!(db.list_peers().unwrap().is_empty());
    }

    #[test]
    fn api_tokens() {
        let db = Db::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        db.insert_api_token(id, "ci", "h1", None).unwrap();
        db.insert_api_token(Uuid::new_v4(), "old", "h2", Some(now() - 1))
            .unwrap();
        assert_eq!(db.use_api_token("h1").unwrap(), Some(id));
        assert_eq!(db.use_api_token("h2").unwrap(), None);
        assert!(db.revoke_api_token(id).unwrap());
        assert_eq!(db.use_api_token("h1").unwrap(), None);
    }

    #[test]
    fn background_writes_are_stored_before_the_database_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");
        let (token, peer) = (Uuid::new_v4(), Uuid::new_v4());
        {
            let db = Db::open(&path).unwrap();
            db.insert_api_token(token, "ci", "h1", None).unwrap();
            db.insert_peer(peer, "desk", "pk", "hash", "0.1.0").unwrap();
            // Another process revokes tokens; the reading connection has to notice.
            assert_eq!(db.use_api_token("h1").unwrap(), Some(token));
            Db::open(&path).unwrap().revoke_api_token(token).unwrap();
            assert_eq!(db.use_api_token("h1").unwrap(), None);
            for _ in 0..50 {
                db.later(Write::Part(PartRecord {
                    id: Uuid::new_v4(),
                    job_id: Uuid::new_v4(),
                    peer_id: Some(peer),
                    status: "done",
                    text_chars: 1,
                    audio_ms: 1,
                    offer_ms: None,
                    processing_ms: None,
                    first_audio_ms: None,
                    error: None,
                }));
            }
            db.later(Write::Score {
                peer,
                score: 7.0,
                voice: "tiny".into(),
            });
        }
        let db = Db::open(&path).unwrap();
        let parts: i64 = db
            .with_conn(|c| c.query_row("SELECT COUNT(*) FROM job_parts", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(parts, 50);
        assert_eq!(db.list_peers().unwrap()[0].score, Some(7.0));
        assert!(db.list_api_tokens().unwrap()[0].last_used.is_some());
    }
}
