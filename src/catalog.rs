use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_APPROVED: &str = "approved";
pub const STATUS_REJECTED: &str = "rejected";

pub const KIND_TORRENT: &str = "torrent";
pub const KIND_EMBED: &str = "embed";

pub const MEDIA_MOVIE: &str = "movie";
pub const MEDIA_TV: &str = "tv";

/// One candidate or approved source for a TMDB identity.
///
/// A TMDB id can own many `Source` rows (different qualities, releases, or an
/// embed fallback). Only `status == approved` is ever served by the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub media_key: String,
    #[serde(default)]
    pub tmdb_id: Option<i64>,
    #[serde(default = "default_media_type")]
    pub media_type: String,
    /// TV only: the season this source serves. `None` for movies.
    #[serde(default)]
    pub season: Option<i64>,
    /// TV only: the episode this source serves. `None` for a season pack.
    #[serde(default)]
    pub episode: Option<i64>,
    pub title: String,
    #[serde(default)]
    pub year: Option<i64>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default = "default_kind")]
    pub kind: String,
    /// `magnet:?...` or an https URL to a `.torrent` file (torrent kind).
    ///
    /// Never serialized to public clients: the engine is the source of record,
    /// and magnets should not leak out of it. Admin views add it explicitly.
    #[serde(skip_serializing)]
    pub source_url: String,
    #[serde(default)]
    pub quality: Option<String>,
    /// Lower is preferred when ordering sources for a TMDB id.
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default = "default_status")]
    pub status: String,
    /// `"seed"` | `"manual"` | `"resolver:<adapter>"` | `"legacy"`.
    #[serde(default)]
    pub provenance: String,
    #[serde(default)]
    pub expected_infohash: Option<String>,
    #[serde(default)]
    pub file_path_hint: Option<String>,
    #[serde(default)]
    pub expected_size: Option<i64>,
    #[serde(default)]
    pub expected_runtime_secs: Option<i64>,
    #[serde(default)]
    pub mime_hint: Option<String>,
    /// Advisory matcher output, filled on import when TMDB metadata is present.
    #[serde(default)]
    pub match_score: Option<f64>,
    #[serde(default)]
    pub match_note: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_media_type() -> String {
    MEDIA_MOVIE.to_string()
}
fn default_kind() -> String {
    KIND_TORRENT.to_string()
}
fn default_priority() -> i64 {
    100
}
fn default_status() -> String {
    STATUS_PENDING.to_string()
}

impl Source {
    pub fn is_torrent(&self) -> bool {
        self.kind == KIND_TORRENT
    }

    pub fn is_approved(&self) -> bool {
        self.status == STATUS_APPROVED
    }

    /// A stable media key when the admin did not supply one.
    pub fn derive_key(&self) -> Option<String> {
        if let Some(tmdb_id) = self.tmdb_id {
            let mut key = format!("tmdb:{tmdb_id}");
            if let Some(season) = self.season {
                match self.episode {
                    Some(episode) => key.push_str(&format!(":s{season:02}e{episode:02}")),
                    None => key.push_str(&format!(":s{season:02}")),
                }
            }
            if let Some(quality) = self
                .quality
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                key.push(':');
                key.push_str(&quality.to_lowercase().replace(' ', "-"));
            }
            return Some(key);
        }
        if let Some(infohash) = self
            .expected_infohash
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            return Some(format!("torrent:{}", infohash.to_lowercase()));
        }
        None
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct Catalog {
    db_path: PathBuf,
}

impl Catalog {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
        })
    }

    fn conn(&self) -> Result<Connection> {
        Connection::open(&self.db_path).context("opening catalog database")
    }

    /// Create the schema, migrate the old single-source `media` table, and seed
    /// from `seed_path` when the catalog is empty.
    pub fn init(&self, seed_path: &Path) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sources (
                media_key             TEXT PRIMARY KEY,
                tmdb_id               INTEGER,
                media_type            TEXT NOT NULL DEFAULT 'movie',
                season                INTEGER,
                episode               INTEGER,
                title                 TEXT NOT NULL,
                year                  INTEGER,
                license               TEXT,
                kind                  TEXT NOT NULL DEFAULT 'torrent',
                source_url            TEXT NOT NULL,
                quality               TEXT,
                priority              INTEGER NOT NULL DEFAULT 100,
                status                TEXT NOT NULL DEFAULT 'pending',
                provenance            TEXT NOT NULL DEFAULT 'manual',
                expected_infohash     TEXT,
                file_path_hint        TEXT,
                expected_size         INTEGER,
                expected_runtime_secs INTEGER,
                mime_hint             TEXT,
                match_score           REAL,
                match_note            TEXT,
                created_at            INTEGER NOT NULL DEFAULT 0,
                updated_at            INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_sources_tmdb
                ON sources (tmdb_id, media_type, season, episode);
            CREATE INDEX IF NOT EXISTS idx_sources_status
                ON sources (status, priority);
            "#,
        )
        .context("creating sources schema")?;

        // Additive columns for databases created by an earlier Phase A build.
        ensure_column(&conn, "sources", "match_score", "REAL")?;
        ensure_column(&conn, "sources", "match_note", "TEXT")?;

        // The previous build used a single `media` table with one row per key.
        // Copy those rows in as approved sources so existing catalogs survive.
        if table_exists(&conn, "media")? {
            let now = now_secs();
            let _ = conn.execute(
                "INSERT OR IGNORE INTO sources (
                    media_key, tmdb_id, media_type, season, episode, title, year,
                    license, kind, source_url, quality, priority, status, provenance,
                    expected_infohash, file_path_hint, expected_size,
                    expected_runtime_secs, mime_hint, match_score, match_note,
                    created_at, updated_at
                 )
                 SELECT media_key, tmdb_id, 'movie', NULL, NULL, title, year,
                        license, 'torrent', source_url, NULL, 100, 'approved', 'legacy',
                        expected_infohash, file_path_hint, expected_size,
                        NULL, mime_hint, NULL, NULL, ?1, ?1
                 FROM media",
                params![now],
            );
        }

        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sources", [], |r| r.get(0))?;
        drop(conn);
        if count == 0 {
            self.import_seed(seed_path)?;
        }
        Ok(())
    }

    /// Import `seed.json` as approved, seed-provenance sources. Idempotent.
    pub fn import_seed(&self, seed_path: &Path) -> Result<usize> {
        if !seed_path.exists() {
            tracing::warn!(path = %seed_path.display(), "no seed file, catalog stays empty");
            return Ok(0);
        }
        let raw = std::fs::read_to_string(seed_path)
            .with_context(|| format!("reading seed {}", seed_path.display()))?;
        let mut rows: Vec<Source> =
            serde_json::from_str(&raw).context("parsing seed catalog")?;

        let now = now_secs();
        for row in &mut rows {
            row.status = STATUS_APPROVED.to_string();
            row.provenance = "seed".to_string();
            row.created_at = self
                .get(&row.media_key)?
                .map(|existing| existing.created_at)
                .unwrap_or(now);
            row.updated_at = now;
            self.upsert(row)?;
        }
        tracing::info!(count = rows.len(), "seeded catalog");
        Ok(rows.len())
    }

    /// Approved sources, ordered for the production catalog.
    pub fn list_approved(&self) -> Result<Vec<Source>> {
        self.query_sources(
            "SELECT * FROM sources WHERE status = ?1 ORDER BY priority, title, media_key",
            params![STATUS_APPROVED],
        )
    }

    /// Every source, pending first, then approved, then rejected.
    pub fn list_all(&self) -> Result<Vec<Source>> {
        self.query_sources(
            "SELECT * FROM sources
             ORDER BY CASE status WHEN 'pending' THEN 0 WHEN 'approved' THEN 1 ELSE 2 END,
                      priority, title, media_key",
            [],
        )
    }

    pub fn list_by_status(&self, status: &str) -> Result<Vec<Source>> {
        self.query_sources(
            "SELECT * FROM sources WHERE status = ?1 ORDER BY priority, title, media_key",
            params![status],
        )
    }

    pub fn get(&self, media_key: &str) -> Result<Option<Source>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT * FROM sources WHERE media_key = ?1",
            params![media_key],
            row_from_sql,
        )
        .optional()
        .context("reading source")
    }

    /// Approved sources for a TMDB id, best (lowest priority) first.
    pub fn by_tmdb(&self, tmdb_id: i64) -> Result<Vec<Source>> {
        self.query_sources(
            "SELECT * FROM sources
             WHERE tmdb_id = ?1 AND status = ?2
             ORDER BY priority, media_type, season, episode, media_key",
            params![tmdb_id, STATUS_APPROVED],
        )
    }

    /// All sources for a TMDB id, regardless of status (admin view).
    pub fn by_tmdb_all(&self, tmdb_id: i64) -> Result<Vec<Source>> {
        self.query_sources(
            "SELECT * FROM sources
             WHERE tmdb_id = ?1
             ORDER BY CASE status WHEN 'pending' THEN 0 WHEN 'approved' THEN 1 ELSE 2 END,
                      priority, media_key",
            params![tmdb_id],
        )
    }

    pub fn upsert(&self, s: &Source) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO sources (
                media_key, tmdb_id, media_type, season, episode, title, year,
                license, kind, source_url, quality, priority, status, provenance,
                expected_infohash, file_path_hint, expected_size,
                expected_runtime_secs, mime_hint, match_score, match_note,
                created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,
                       ?15,?16,?17,?18,?19,?20,?21,?22,?23)",
            params![
                s.media_key,
                s.tmdb_id,
                s.media_type,
                s.season,
                s.episode,
                s.title,
                s.year,
                s.license,
                s.kind,
                s.source_url,
                s.quality,
                s.priority,
                s.status,
                s.provenance,
                s.expected_infohash,
                s.file_path_hint,
                s.expected_size,
                s.expected_runtime_secs,
                s.mime_hint,
                s.match_score,
                s.match_note,
                s.created_at,
                s.updated_at,
            ],
        )
        .context("writing source")?;
        Ok(())
    }

    pub fn set_status(&self, media_key: &str, status: &str) -> Result<bool> {
        let conn = self.conn()?;
        let n = conn
            .execute(
                "UPDATE sources SET status = ?1, updated_at = ?2 WHERE media_key = ?3",
                params![status, now_secs(), media_key],
            )
            .context("updating source status")?;
        Ok(n > 0)
    }

    pub fn count_by_status(&self, status: &str) -> Result<i64> {
        let conn = self.conn()?;
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM sources WHERE status = ?1",
            params![status],
            |r| r.get(0),
        )?)
    }

    fn query_sources(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Source>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(p, row_from_sql)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// `ALTER TABLE ... ADD COLUMN` when an older database is missing it.
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
        params![column],
        |r| r.get(0),
    )?;
    if count == 0 {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
            [],
        )
        .with_context(|| format!("adding {table}.{column}"))?;
    }
    Ok(())
}

fn row_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        media_key: row.get("media_key")?,
        tmdb_id: row.get("tmdb_id")?,
        media_type: row.get("media_type")?,
        season: row.get("season")?,
        episode: row.get("episode")?,
        title: row.get("title")?,
        year: row.get("year")?,
        license: row.get("license")?,
        kind: row.get("kind")?,
        source_url: row.get("source_url")?,
        quality: row.get("quality")?,
        priority: row.get("priority")?,
        status: row.get("status")?,
        provenance: row.get("provenance")?,
        expected_infohash: row.get("expected_infohash")?,
        file_path_hint: row.get("file_path_hint")?,
        expected_size: row.get("expected_size")?,
        expected_runtime_secs: row.get("expected_runtime_secs")?,
        mime_hint: row.get("mime_hint")?,
        match_score: row.get("match_score")?,
        match_note: row.get("match_note")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}
