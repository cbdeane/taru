use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, params, params_from_iter};

use super::{Episode, EpisodeWriter, EpisodicStore, SearchResult};

/// A local store. Bind each database to a scope chosen by the application.
#[derive(Clone)]
pub struct SqliteMemory(Arc<Mutex<Connection>>, Arc<tokio::sync::Semaphore>);

#[derive(Debug, thiserror::Error)]
pub enum SqliteMemoryError {
    #[error("SQLite memory operation failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Could not encode or decode an episode")]
    Json(#[from] serde_json::Error),
    #[error("SQLite memory worker stopped")]
    Worker(#[from] tokio::task::JoinError),
    #[error("SQLite memory connection lock poisoned")]
    Lock,
}

impl SqliteMemory {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, SqliteMemoryError> {
        let path = path.as_ref().to_owned();
        crate::blocking::run(move || {
            let connection = Connection::open(path)?;
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS taru_episodes (
                    id TEXT PRIMARY KEY NOT NULL,
                    recorded_seconds INTEGER NOT NULL,
                    content TEXT NOT NULL,
                    episode TEXT NOT NULL
                );",
            )?;
            Ok(Self(
                Arc::new(Mutex::new(connection)),
                Arc::new(tokio::sync::Semaphore::new(1)),
            ))
        })
        .await?
    }

    /// Records an episode from application code. Duplicate IDs are rejected.
    pub async fn record(&self, episode: Episode) -> Result<(), SqliteMemoryError> {
        let permit = Arc::clone(&self.1)
            .acquire_owned()
            .await
            .expect("connection semaphore never closes");
        let connection = Arc::clone(&self.0);
        crate::blocking::run(move || {
            let _permit = permit;
            let payload = serde_json::to_string(&episode)?;
            connection.lock().map_err(|_| SqliteMemoryError::Lock)?.execute(
                "INSERT INTO taru_episodes (id, recorded_seconds, content, episode) VALUES (?1, ?2, ?3, ?4)",
                params![episode.id, episode.recorded_at.unix_timestamp(), episode.content, payload],
            )?;
            Ok(())
        }).await?
    }

    async fn search_local(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Episode>, SqliteMemoryError> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let permit = Arc::clone(&self.1)
            .acquire_owned()
            .await
            .expect("connection semaphore never closes");
        let connection = Arc::clone(&self.0);
        crate::blocking::run(move || {
            let _permit = permit;
            let filter = vec!["instr(lower(content), ?) > 0"; terms.len()].join(" AND ");
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let sql = format!(
                "SELECT episode FROM taru_episodes WHERE {filter} \
                 ORDER BY recorded_seconds DESC, id ASC LIMIT ?"
            );
            let connection = connection.lock().map_err(|_| SqliteMemoryError::Lock)?;
            let mut statement = connection.prepare(&sql)?;
            let args = terms
                .iter()
                .map(|term| term as &dyn rusqlite::ToSql)
                .chain(std::iter::once(&limit as &dyn rusqlite::ToSql));
            let mut rows = statement.query(params_from_iter(args))?;
            let mut episodes = Vec::new();
            while let Some(row) = rows.next()? {
                let payload: String = row.get(0)?;
                episodes.push(serde_json::from_str(&payload)?);
            }
            Ok(episodes)
        })
        .await?
    }
}

impl EpisodicStore for SqliteMemory {
    async fn search(&self, query: &str, limit: usize) -> SearchResult {
        Ok(self.search_local(query, limit).await?)
    }
}

impl EpisodeWriter for SqliteMemory {
    async fn record(
        &self,
        episode: Episode,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(SqliteMemory::record(self, episode).await?)
    }
}
