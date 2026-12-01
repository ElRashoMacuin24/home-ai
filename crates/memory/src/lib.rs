//! Local facts with separate user and household scopes. Database work never
//! runs on the async caller's thread.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Semaphore;

const NOTES: TableDefinition<&str, &[u8]> = TableDefinition::new("scoped_memory_v1");
const MAX_NOTE_BYTES: usize = 512;
const MAX_SCOPE_NOTES: usize = 128;
const COMPACT_TO: usize = 96;
const MAX_HITS: usize = 6;
const MAX_CONTEXT_BYTES: usize = 768;
const MAX_QUERY_BYTES: usize = 1_024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    User(String),
    Household,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryHit {
    pub scope: Scope,
    pub text: String,
    pub updated_unix_ms: u64,
}

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("invalid user identifier")]
    InvalidUser,
    #[error("a memory note must contain 1 to {MAX_NOTE_BYTES} bytes")]
    InvalidNote,
    #[error("memory is busy")]
    Busy,
    #[error("memory storage: {0}")]
    Storage(#[from] redb::Error),
    #[error("memory data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("memory worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("could not create memory directory: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, MemoryError>;

#[derive(Clone)]
pub struct Memory {
    db: Arc<Database>,
    workers: Arc<Semaphore>,
}

#[derive(Deserialize, Serialize)]
struct Note {
    text: String,
    updated_unix_ms: u64,
    mentions: u16,
}

impl Memory {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_owned();
        let db = tokio::task::spawn_blocking(move || -> Result<_> {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)?;
            }
            let db = Database::create(path).map_err(redb::Error::from)?;
            let write = db.begin_write().map_err(redb::Error::from)?;
            write.open_table(NOTES).map_err(redb::Error::from)?;
            write.commit().map_err(redb::Error::from)?;
            Ok(db)
        })
        .await??;
        Ok(Self {
            db: Arc::new(db),
            workers: Arc::new(Semaphore::new(8)),
        })
    }

    /// Save an explicit fact. Repeated facts refresh the existing note.
    pub async fn remember(&self, scope: Scope, text: String) -> Result<()> {
        let key = scope.key()?;
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_NOTE_BYTES {
            return Err(MemoryError::InvalidNote);
        }
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.run(move |db| {
            let write = db.begin_write().map_err(redb::Error::from)?;
            {
                let mut table = write.open_table(NOTES).map_err(redb::Error::from)?;
                let mut notes = read_notes(&table, &key)?;
                let identity = text.to_lowercase();
                let index = notes
                    .iter()
                    .position(|note| note.text.to_lowercase() == identity);
                let mentions =
                    index.map_or(1, |index| notes.remove(index).mentions.saturating_add(1));
                notes.push(Note {
                    text,
                    updated_unix_ms: now_ms(),
                    mentions,
                });
                compact(&mut notes);
                let encoded = serde_json::to_vec(&notes)?;
                table
                    .insert(key.as_str(), encoded.as_slice())
                    .map_err(redb::Error::from)?;
            }
            write.commit().map_err(redb::Error::from)?;
            Ok(())
        })
        .await
    }

    /// Search just the requesting user's facts and shared household facts.
    /// Callers can start this future alongside routing or response generation.
    pub async fn recall(&self, user: &str, query: &str, limit: usize) -> Result<Vec<MemoryHit>> {
        let mut end = query.len().min(MAX_QUERY_BYTES);
        while !query.is_char_boundary(end) {
            end -= 1;
        }
        let terms = search_terms(&query[..end]);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        self.search(user, Some(terms), limit).await
    }

    /// Explicitly list recent personal and household facts when a request has
    /// no search subject, such as "what do you remember about me?"
    pub async fn recent(&self, user: &str, limit: usize) -> Result<Vec<MemoryHit>> {
        self.search(user, None, limit).await
    }

    async fn search(
        &self,
        user: &str,
        terms: Option<HashSet<String>>,
        limit: usize,
    ) -> Result<Vec<MemoryHit>> {
        let scope = Scope::User(user.to_owned());
        let user_key = scope.key()?;
        self.run(move |db| {
            let read = db.begin_read().map_err(redb::Error::from)?;
            let table = read.open_table(NOTES).map_err(redb::Error::from)?;
            let personal = read_notes(&table, &user_key)?;
            let shared = read_notes(&table, "household")?;
            Ok(rank(personal, shared, scope, terms.as_ref(), limit))
        })
        .await
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| MemoryError::Busy)?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation(&db)
        })
        .await?
    }
}

impl Scope {
    fn key(&self) -> Result<String> {
        match self {
            Self::Household => Ok("household".to_owned()),
            Self::User(user) if valid_user(user) => Ok(format!("user:{user}")),
            Self::User(_) => Err(MemoryError::InvalidUser),
        }
    }
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn read_notes(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Vec<Note>> {
    match table.get(key).map_err(redb::Error::from)? {
        Some(bytes) => Ok(serde_json::from_slice(bytes.value())?),
        None => Ok(Vec::new()),
    }
}

fn compact(notes: &mut Vec<Note>) {
    if notes.len() > MAX_SCOPE_NOTES {
        // Repeated facts survive along with the freshest facts. Ordering by
        // stored sequence also makes same-millisecond writes deterministic.
        notes.sort_by_key(|note| (note.mentions, note.updated_unix_ms));
        notes.drain(..notes.len() - COMPACT_TO);
    }
}

fn rank(
    personal: Vec<Note>,
    shared: Vec<Note>,
    scope: Scope,
    terms: Option<&HashSet<String>>,
    limit: usize,
) -> Vec<MemoryHit> {
    let mut ranked = Vec::with_capacity(personal.len() + shared.len());
    for (is_personal, notes) in [(true, personal), (false, shared)] {
        for note in notes {
            let score = terms.map_or(1, |terms| {
                search_terms(&note.text).intersection(terms).count()
            });
            if score > 0 {
                ranked.push((score, is_personal, note));
            }
        }
    }
    ranked.sort_by_key(|(score, personal, note)| {
        std::cmp::Reverse((*score, *personal, note.updated_unix_ms, note.mentions))
    });

    let mut seen = HashSet::new();
    let mut used = 0;
    let mut hits = Vec::new();
    for (_, is_personal, note) in ranked {
        if hits.len() >= limit.min(MAX_HITS) {
            break;
        }
        if used + note.text.len() <= MAX_CONTEXT_BYTES && seen.insert(note.text.to_lowercase()) {
            used += note.text.len();
            hits.push(MemoryHit {
                scope: if is_personal {
                    scope.clone()
                } else {
                    Scope::Household
                },
                text: note.text,
                updated_unix_ms: note.updated_unix_ms,
            });
        }
    }
    hits
}

fn search_terms(text: &str) -> HashSet<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.len() > 2)
        .map(str::to_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "the"
                    | "and"
                    | "for"
                    | "are"
                    | "was"
                    | "you"
                    | "your"
                    | "what"
                    | "which"
                    | "who"
                    | "can"
                    | "with"
                    | "about"
                    | "remember"
                    | "have"
                    | "this"
                    | "that"
            )
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reopens_and_searches_only_personal_and_household_facts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory.redb");
        let memory = Memory::open(&path).await.unwrap();
        memory
            .remember(Scope::User("mike".into()), "I prefer green tea".into())
            .await
            .unwrap();
        memory
            .remember(Scope::User("other".into()), "I prefer black tea".into())
            .await
            .unwrap();
        memory
            .remember(Scope::Household, "The tea is in the pantry".into())
            .await
            .unwrap();
        drop(memory);

        let memory = Memory::open(&path).await.unwrap();
        let results = memory
            .recall("mike", "what tea do I prefer?", 8)
            .await
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|hit| hit.text.as_str())
                .collect::<Vec<_>>(),
            ["I prefer green tea", "The tea is in the pantry"]
        );
        assert_eq!(
            memory.recent("another_user", 6).await.unwrap()[0].scope,
            Scope::Household
        );
        assert!(memory
            .recall("mike", "schedule recycling", 6)
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn compaction_keeps_repeated_and_recent_facts_and_bounds_prompt() {
        let mut notes = (0..MAX_SCOPE_NOTES as u64)
            .map(|index| Note {
                text: format!("pantry {index} {}", "a".repeat(190)),
                updated_unix_ms: index,
                mentions: if index == 0 { 2 } else { 1 },
            })
            .collect::<Vec<_>>();
        notes.push(Note {
            text: "new pantry note".into(),
            updated_unix_ms: MAX_SCOPE_NOTES as u64,
            mentions: 1,
        });
        compact(&mut notes);
        assert_eq!(notes.len(), COMPACT_TO);
        assert!(notes.iter().any(|note| note.updated_unix_ms == 0));
        assert!(notes.iter().any(|note| note.text == "new pantry note"));
        let hits = rank(
            notes,
            Vec::new(),
            Scope::User("mike".into()),
            Some(&search_terms("pantry")),
            100,
        );
        assert_eq!(hits[0].text, "new pantry note");
        assert!(hits.iter().map(|hit| hit.text.len()).sum::<usize>() <= MAX_CONTEXT_BYTES);
        assert!(hits.len() <= MAX_HITS);
    }
}
