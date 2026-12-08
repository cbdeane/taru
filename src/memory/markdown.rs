use std::path::Path;
use std::sync::{Arc, Mutex};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{CuratedLookup, CuratedRecord, CuratedStore, MemoryError};

/// Markdown-authored records with a durable, app-scoped SQLite index.
#[derive(Clone)]
pub struct MarkdownMemory(Arc<Mutex<Connection>>, Arc<tokio::sync::Semaphore>);

#[derive(Debug, thiserror::Error)]
pub enum MarkdownMemoryError {
    #[error("Curated memory index operation failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Curated memory worker stopped")]
    Worker(#[from] tokio::task::JoinError),
    #[error("Curated memory connection lock poisoned")]
    Lock,
    #[error("A managed heading needs a valid ID and exactly one positive integer revision")]
    InvalidHeading,
    #[error("Duplicate managed heading ID: {0}")]
    DuplicateId(String),
    #[error("Curated record ID and revision must be valid")]
    InvalidRevision,
    #[error("Conflicting entries for curated record {id} at revision {revision}")]
    Conflict { id: String, revision: i64 },
}

impl MarkdownMemory {
    pub async fn open(index: impl AsRef<Path>) -> Result<Self, MarkdownMemoryError> {
        let index = index.as_ref().to_owned();
        crate::blocking::run(move || {
            let connection = Connection::open(index)?;
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS taru_curated (
                    id TEXT PRIMARY KEY NOT NULL,
                    revision INTEGER NOT NULL,
                    heading TEXT,
                    content TEXT,
                    source TEXT
                );",
            )?;
            Ok(Self(
                Arc::new(Mutex::new(connection)),
                Arc::new(tokio::sync::Semaphore::new(1)),
            ))
        })
        .await?
    }

    /// Imports root-level headings marked `{#stable-id revision=1}` and their bodies.
    /// `source` is an app-chosen citation label. Missing sections leave the index intact.
    pub async fn import_markdown(
        &self,
        source: impl Into<String>,
        markdown: impl Into<String>,
    ) -> Result<(), MarkdownMemoryError> {
        let source = source.into();
        let markdown = markdown.into();
        self.with_connection(move |connection| {
            let records = sections(&source, &markdown)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for record in records {
                apply(&transaction, &record.id, record.revision, Some(&record))?;
            }
            Ok(transaction.commit()?)
        })
        .await
    }

    /// Writes a tombstone, even if this ID has not yet been imported.
    /// Older revisions are ignored; a different entry at the same revision is an error.
    pub async fn withdraw(
        &self,
        id: impl Into<String>,
        revision: i64,
    ) -> Result<(), MarkdownMemoryError> {
        let id = id.into();
        if !super::valid_curated_id(&id) || revision <= 0 {
            return Err(MarkdownMemoryError::InvalidRevision);
        }
        self.with_connection(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            apply(&transaction, &id, revision, None)?;
            Ok(transaction.commit()?)
        })
        .await
    }

    async fn with_connection<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, MarkdownMemoryError> + Send + 'static,
    ) -> Result<T, MarkdownMemoryError> {
        let permit = Arc::clone(&self.1)
            .acquire_owned()
            .await
            .expect("connection semaphore never closes");
        let connection = Arc::clone(&self.0);
        crate::blocking::run(move || {
            let _permit = permit;
            let mut connection = connection.lock().map_err(|_| MarkdownMemoryError::Lock)?;
            operation(&mut connection)
        })
        .await?
    }
}

impl CuratedStore for MarkdownMemory {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<CuratedRecord>, MemoryError> {
        let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        Ok(self
            .with_connection(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT id, revision, heading, content, source FROM taru_curated
                 WHERE heading IS NOT NULL ORDER BY id",
                )?;
                let mut records = Vec::new();
                let mut text = String::new();
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    // Validate every scanned record, but only copy its fields
                    // into owned strings when the caller will receive it.
                    let id = text_column(row, 0)?;
                    let revision = row.get(1)?;
                    let heading = text_column(row, 2)?;
                    let content = text_column(row, 3)?;
                    let source = text_column(row, 4)?;
                    text.clear();
                    text.push_str(heading);
                    text.push('\n');
                    text.push_str(content);
                    let matches = if text.is_ascii() {
                        text.make_ascii_lowercase();
                        terms.iter().all(|term| text.contains(term))
                    } else {
                        // Unicode lowercasing is contextual (e.g. Greek final sigma).
                        // Preserve the original whole-string lowercase operation.
                        let lower = text.to_lowercase();
                        terms.iter().all(|term| lower.contains(term))
                    };
                    if matches {
                        records.push(CuratedRecord {
                            id: id.into(),
                            revision,
                            heading: heading.into(),
                            content: content.into(),
                            source: source.into(),
                        });
                        if records.len() == limit {
                            break;
                        }
                    }
                }
                Ok(records)
            })
            .await?)
    }

    async fn lookup(&self, id: &str) -> Result<CuratedLookup, MemoryError> {
        let id = id.to_owned();
        Ok(self
            .with_connection(move |connection| Ok(lookup(connection, &id)?))
            .await?)
    }
}

fn text_column<'row>(row: &'row rusqlite::Row<'_>, index: usize) -> rusqlite::Result<&'row str> {
    use rusqlite::types::FromSqlError;

    let value = row.get_ref(index)?;
    value.as_str().map_err(|error| match error {
        FromSqlError::InvalidType => rusqlite::Error::InvalidColumnType(
            index,
            row.as_ref().column_name(index).unwrap_or_default().into(),
            value.data_type(),
        ),
        FromSqlError::Other(error) => {
            rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), error)
        }
        error => {
            rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), Box::new(error))
        }
    })
}

fn read_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<CuratedRecord> {
    Ok(CuratedRecord {
        id: row.get(0)?,
        revision: row.get(1)?,
        heading: row.get(2)?,
        content: row.get(3)?,
        source: row.get(4)?,
    })
}

fn lookup(connection: &Connection, id: &str) -> rusqlite::Result<CuratedLookup> {
    let result = connection
        .query_row(
            "SELECT id, revision, heading, content, source FROM taru_curated WHERE id = ?1",
            [id],
            |row| match row.get::<_, Option<String>>(2)? {
                Some(_) => Ok(CuratedLookup::Current {
                    record: read_record(row)?,
                }),
                None => Ok(CuratedLookup::Withdrawn {
                    revision: row.get(1)?,
                }),
            },
        )
        .optional()?;
    Ok(result.unwrap_or(CuratedLookup::NotFound))
}

fn apply(
    connection: &Connection,
    id: &str,
    revision: i64,
    incoming: Option<&CuratedRecord>,
) -> Result<(), MarkdownMemoryError> {
    let (current_revision, current) = match lookup(connection, id)? {
        CuratedLookup::Current { record } => (record.revision, Some(record)),
        CuratedLookup::Withdrawn { revision } => (revision, None),
        CuratedLookup::NotFound => (0, None),
    };
    if revision < current_revision || (revision == current_revision && incoming == current.as_ref())
    {
        return Ok(());
    }
    if revision == current_revision {
        return Err(MarkdownMemoryError::Conflict {
            id: id.into(),
            revision,
        });
    }
    connection.execute(
        "INSERT INTO taru_curated (id, revision, heading, content, source)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET revision = excluded.revision,
         heading = excluded.heading, content = excluded.content, source = excluded.source",
        params![
            id,
            revision,
            incoming.map(|r| &r.heading),
            incoming.map(|r| &r.content),
            incoming.map(|r| &r.source)
        ],
    )?;
    Ok(())
}

fn sections(source: &str, markdown: &str) -> Result<Vec<CuratedRecord>, MarkdownMemoryError> {
    let mut records = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let mut pending: Option<(CuratedRecord, usize)> = None;
    let mut depth = 0;
    let mut events =
        Parser::new_ext(markdown, Options::ENABLE_HEADING_ATTRIBUTES).into_offset_iter();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::Heading { id, attrs, .. }) if depth == 0 => {
                if let Some((mut record, start)) = pending.take() {
                    record.content = markdown[start..range.start].trim().into();
                    records.push(record);
                }
                let mut heading = String::new();
                for (event, _) in events.by_ref() {
                    match event {
                        Event::End(TagEnd::Heading(_)) => break,
                        Event::Text(text) | Event::Code(text) => heading.push_str(&text),
                        Event::SoftBreak | Event::HardBreak => heading.push(' '),
                        _ => {}
                    }
                }
                let mut revisions = attrs.iter().filter(|(key, _)| key.as_ref() == "revision");
                let Some(first) = revisions.next() else {
                    continue;
                };
                let ((_, Some(value)), None) = (first, revisions.next()) else {
                    return Err(MarkdownMemoryError::InvalidHeading);
                };
                let revision = value
                    .parse::<i64>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or(MarkdownMemoryError::InvalidHeading)?;
                let id = id
                    .filter(|id| super::valid_curated_id(id))
                    .ok_or(MarkdownMemoryError::InvalidHeading)?
                    .into_string();
                if !ids.insert(id.clone()) {
                    return Err(MarkdownMemoryError::DuplicateId(id));
                }
                pending = Some((
                    CuratedRecord {
                        id,
                        revision,
                        heading,
                        content: String::new(),
                        source: source.into(),
                    },
                    range.end,
                ));
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    if let Some((mut record, start)) = pending {
        record.content = markdown[start..].trim().into();
        records.push(record);
    }
    Ok(records)
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_waiter_does_not_release_connection_admission() {
        let memory = MarkdownMemory::open(":memory:").await.unwrap();
        let (entered, started) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let store = memory.clone();
        let worker = tokio::spawn(async move {
            store
                .with_connection(move |connection| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    connection.execute(
                        "INSERT INTO taru_curated (id, revision) VALUES ('test', 1)",
                        [],
                    )?;
                    Ok(())
                })
                .await
        });
        started.await.unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let mut lookup = Box::pin(memory.lookup("test"));
        assert!(futures_util::poll!(&mut lookup).is_pending());
        assert_eq!(memory.1.available_permits(), 0);
        release.send(()).unwrap();
        assert!(matches!(
            lookup.await.unwrap(),
            CuratedLookup::Withdrawn { revision: 1 }
        ));
    }
}
