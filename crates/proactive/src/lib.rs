//! Durable local reminders addressed to a user and room. The voice loop
//! acknowledges a reminder after rendering it or defers an interrupted one.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{watch, Semaphore};
use uuid::Uuid;

const REMINDERS: TableDefinition<&str, &[u8]> = TableDefinition::new("reminders_v1");
const BY_DUE: TableDefinition<&str, &str> = TableDefinition::new("reminder_due_v1");
const MAX_TEXT_BYTES: usize = 512;
const MAX_PENDING_PER_USER: usize = 128;
const MAX_DUE_BATCH: usize = 16;
const CLOCK_CHECK_INTERVAL_MS: u64 = 1_000;

/// Session is recorded as provenance. User and room remain stable across
/// process restarts, so they identify the delivery route.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub user: String,
    pub room: String,
    pub session: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub target: Target,
    pub text: String,
    pub due_unix_ms: u64,
}

#[derive(Debug, Error)]
pub enum ScheduleError {
    #[error("invalid reminder destination")]
    InvalidTarget,
    #[error("a reminder must contain 1 to {MAX_TEXT_BYTES} bytes")]
    InvalidText,
    #[error("reminder deadline exceeds the supported time range")]
    InvalidDeadline,
    #[error("the user already has {MAX_PENDING_PER_USER} pending reminders")]
    PendingLimit,
    #[error("reminder store is busy")]
    Busy,
    #[error("reminder index does not match stored reminders")]
    InvalidIndex,
    #[error("reminder storage: {0}")]
    Storage(#[from] redb::Error),
    #[error("reminder data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("reminder worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("could not create reminder directory: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, ScheduleError>;

#[derive(Clone)]
pub struct Scheduler {
    db: Arc<Database>,
    workers: Arc<Semaphore>,
    changed: watch::Sender<()>,
}

impl Scheduler {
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
            write.open_table(REMINDERS).map_err(redb::Error::from)?;
            write.open_table(BY_DUE).map_err(redb::Error::from)?;
            write.commit().map_err(redb::Error::from)?;
            Ok(db)
        })
        .await??;
        let (changed, _) = watch::channel(());
        Ok(Self {
            db: Arc::new(db),
            workers: Arc::new(Semaphore::new(8)),
            changed,
        })
    }

    pub async fn schedule(
        &self,
        target: Target,
        delay: Duration,
        text: String,
    ) -> Result<Reminder> {
        target.validate()?;
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(ScheduleError::InvalidText);
        }
        let reminder = Reminder {
            id: Uuid::new_v4().to_string(),
            target,
            text: text.split_whitespace().collect::<Vec<_>>().join(" "),
            due_unix_ms: deadline(delay)?,
        };
        let reminder = self
            .run(move |db| {
                let write = db.begin_write().map_err(redb::Error::from)?;
                {
                    let mut reminders = write.open_table(REMINDERS).map_err(redb::Error::from)?;
                    let mut route = write.open_table(BY_DUE).map_err(redb::Error::from)?;
                    let (start, end) = user_bounds(&reminder.target.user);
                    if route
                        .range(start.as_str()..end.as_str())
                        .map_err(redb::Error::from)?
                        .nth(MAX_PENDING_PER_USER - 1)
                        .transpose()
                        .map_err(redb::Error::from)?
                        .is_some()
                    {
                        return Err(ScheduleError::PendingLimit);
                    }
                    let encoded = serde_json::to_vec(&reminder)?;
                    if reminders
                        .insert(reminder.id.as_str(), encoded.as_slice())
                        .map_err(redb::Error::from)?
                        .is_some()
                    {
                        return Err(ScheduleError::InvalidIndex);
                    }
                    route
                        .insert(reminder.due_key().as_str(), reminder.id.as_str())
                        .map_err(redb::Error::from)?;
                }
                write.commit().map_err(redb::Error::from)?;
                Ok(reminder)
            })
            .await?;
        self.changed.send_replace(());
        Ok(reminder)
    }

    /// List pending reminders for one user across their rooms, earliest first.
    pub async fn list_for(&self, user: &str) -> Result<Vec<Reminder>> {
        if !valid_identifier(user) {
            return Err(ScheduleError::InvalidTarget);
        }
        let (start, end) = user_bounds(user);
        self.run(move |db| {
            let read = db.begin_read().map_err(redb::Error::from)?;
            let routes = read.open_table(BY_DUE).map_err(redb::Error::from)?;
            let table = read.open_table(REMINDERS).map_err(redb::Error::from)?;
            let mut reminders = Vec::new();
            for entry in routes
                .range(start.as_str()..end.as_str())
                .map_err(redb::Error::from)?
            {
                let (_, id) = entry.map_err(redb::Error::from)?;
                let reminder =
                    read_reminder(&table, id.value())?.ok_or(ScheduleError::InvalidIndex)?;
                reminders.push(reminder);
            }
            reminders.sort_by(|left, right| {
                (left.due_unix_ms, &left.id).cmp(&(right.due_unix_ms, &right.id))
            });
            Ok(reminders)
        })
        .await
    }

    /// Due reminders remain eligible until acknowledged, cancelled or deferred.
    /// Run one delivery loop for each active user-and-room route.
    pub async fn due(&self, target: &Target) -> Result<Vec<Reminder>> {
        Ok(self.due_snapshot(target).await?.0)
    }

    /// Wait for at least one due reminder without a sleep or a database read
    /// on the voice loop. Dropping this future cancels the wait.
    pub async fn wait_due(&self, target: &Target) -> Result<Vec<Reminder>> {
        let mut changed = self.changed.subscribe();
        loop {
            let (due, next) = self.due_snapshot(target).await?;
            if !due.is_empty() {
                return Ok(due);
            }
            // Check the wall clock periodically in case it jumped or another
            // process updated the database without this process's notification.
            let delay_ms = next.map_or(CLOCK_CHECK_INTERVAL_MS, |next| {
                next.saturating_sub(now_ms()).min(CLOCK_CHECK_INTERVAL_MS)
            });
            tokio::select! {
                _ = changed.changed() => {},
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {},
            }
        }
    }

    /// Permanently remove a reminder owned by the requesting user.
    pub async fn cancel_for(&self, user: &str, id: &str) -> Result<bool> {
        if !valid_identifier(user) {
            return Err(ScheduleError::InvalidTarget);
        }
        self.update(id, Some(user.to_owned()), None).await
    }

    /// Permanently remove a reminder that the delivery loop selected.
    pub async fn cancel(&self, id: &str) -> Result<bool> {
        self.update(id, None, None).await
    }

    /// Call after the reminder has played. A crash before acknowledgement
    /// leaves the reminder available for delivery after restart.
    pub async fn acknowledge(&self, id: &str) -> Result<bool> {
        self.cancel(id).await
    }

    /// Reschedule an interrupted reminder without changing its identifier.
    pub async fn defer(&self, id: &str, delay: Duration) -> Result<bool> {
        self.update(id, None, Some(deadline(delay)?)).await
    }

    async fn due_snapshot(&self, target: &Target) -> Result<(Vec<Reminder>, Option<u64>)> {
        target.validate()?;
        let start = format!("{}:{}:", target.user, target.room);
        let end = format!("{}:{};", target.user, target.room);
        self.run(move |db| {
            let now = now_ms();
            let read = db.begin_read().map_err(redb::Error::from)?;
            let routes = read.open_table(BY_DUE).map_err(redb::Error::from)?;
            let table = read.open_table(REMINDERS).map_err(redb::Error::from)?;
            let mut due = Vec::new();
            for entry in routes
                .range(start.as_str()..end.as_str())
                .map_err(redb::Error::from)?
                .take(MAX_DUE_BATCH)
            {
                let (_, id) = entry.map_err(redb::Error::from)?;
                let reminder =
                    read_reminder(&table, id.value())?.ok_or(ScheduleError::InvalidIndex)?;
                if reminder.due_unix_ms > now {
                    return Ok((due, Some(reminder.due_unix_ms)));
                }
                due.push(reminder);
            }
            Ok((due, None))
        })
        .await
    }

    async fn update(
        &self,
        id: &str,
        owner: Option<String>,
        due_unix_ms: Option<u64>,
    ) -> Result<bool> {
        let Ok(id) = Uuid::parse_str(id) else {
            return Ok(false);
        };
        let id = id.to_string();
        let changed = self
            .run(move |db| {
                let write = db.begin_write().map_err(redb::Error::from)?;
                {
                    let mut reminders = write.open_table(REMINDERS).map_err(redb::Error::from)?;
                    let Some(mut reminder) = read_reminder(&reminders, &id)? else {
                        return Ok(false);
                    };
                    if owner.is_some_and(|owner| owner != reminder.target.user) {
                        return Ok(false);
                    }
                    let mut route = write.open_table(BY_DUE).map_err(redb::Error::from)?;
                    if route
                        .remove(reminder.due_key().as_str())
                        .map_err(redb::Error::from)?
                        .is_none()
                    {
                        return Err(ScheduleError::InvalidIndex);
                    }
                    if let Some(due_unix_ms) = due_unix_ms {
                        reminder.due_unix_ms = due_unix_ms;
                        let encoded = serde_json::to_vec(&reminder)?;
                        reminders
                            .insert(id.as_str(), encoded.as_slice())
                            .map_err(redb::Error::from)?;
                        route
                            .insert(reminder.due_key().as_str(), id.as_str())
                            .map_err(redb::Error::from)?;
                    } else {
                        reminders.remove(id.as_str()).map_err(redb::Error::from)?;
                    }
                }
                write.commit().map_err(redb::Error::from)?;
                Ok(true)
            })
            .await?;
        if changed {
            self.changed.send_replace(());
        }
        Ok(changed)
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| ScheduleError::Busy)?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation(&db)
        })
        .await?
    }
}

impl Target {
    fn validate(&self) -> Result<()> {
        if valid_identifier(&self.user)
            && valid_identifier(&self.room)
            && self.session.as_deref().is_none_or(valid_identifier)
        {
            Ok(())
        } else {
            Err(ScheduleError::InvalidTarget)
        }
    }
}

impl Reminder {
    fn due_key(&self) -> String {
        format!(
            "{}:{}:{:020}:{}",
            self.target.user, self.target.room, self.due_unix_ms, self.id
        )
    }
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn user_bounds(user: &str) -> (String, String) {
    // IDs cannot contain separators, and ';' follows ':' in the key order.
    (format!("{user}:"), format!("{user};"))
}

fn read_reminder(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<Reminder>> {
    match table.get(id).map_err(redb::Error::from)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(bytes.value())?)),
        None => Ok(None),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn deadline(delay: Duration) -> Result<u64> {
    let millis = u64::try_from(delay.as_nanos().div_ceil(1_000_000))
        .map_err(|_| ScheduleError::InvalidDeadline)?;
    now_ms()
        .checked_add(millis)
        .ok_or(ScheduleError::InvalidDeadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(user: &str, room: &str, session: &str) -> Target {
        Target {
            user: user.to_owned(),
            room: room.to_owned(),
            session: Some(session.to_owned()),
        }
    }

    #[tokio::test]
    async fn routes_by_user_and_room_and_preserves_unacknowledged_reminders_across_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.redb");
        let scheduler = Scheduler::open(&path).await.unwrap();
        let first = scheduler
            .schedule(
                target("mike", "office", "old"),
                Duration::ZERO,
                "Check the oven".into(),
            )
            .await
            .unwrap();
        scheduler
            .schedule(
                target("mike", "kitchen", "old"),
                Duration::ZERO,
                "Clean the counter".into(),
            )
            .await
            .unwrap();
        scheduler
            .schedule(
                target("other", "office", "old"),
                Duration::ZERO,
                "Open the window".into(),
            )
            .await
            .unwrap();
        assert_eq!(scheduler.list_for("mike").await.unwrap().len(), 2);
        drop(scheduler);

        let scheduler = Scheduler::open(&path).await.unwrap();
        let route = target("mike", "office", "new");
        assert_eq!(
            scheduler.due(&route).await.unwrap(),
            std::slice::from_ref(&first)
        );
        assert!(!scheduler.cancel_for("other", &first.id).await.unwrap());
        assert!(scheduler.acknowledge(&first.id).await.unwrap());
        assert!(scheduler.due(&route).await.unwrap().is_empty());
        drop(scheduler);

        let scheduler = Scheduler::open(&path).await.unwrap();
        assert!(scheduler.due(&route).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn waiter_wakes_for_new_reminder_and_deferral_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.redb");
        let scheduler = Scheduler::open(&path).await.unwrap();
        let route = target("mike", "office", "session");
        let waiter = tokio::spawn({
            let scheduler = scheduler.clone();
            let route = route.clone();
            async move { scheduler.wait_due(&route).await }
        });
        tokio::task::yield_now().await;
        let reminder = scheduler
            .schedule(route.clone(), Duration::ZERO, "Turn off the stove".into())
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), waiter)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            std::slice::from_ref(&reminder)
        );
        assert!(scheduler
            .defer(&reminder.id, Duration::from_secs(60))
            .await
            .unwrap());
        drop(scheduler);

        let scheduler = Scheduler::open(&path).await.unwrap();
        assert!(scheduler.due(&route).await.unwrap().is_empty());
        assert_eq!(scheduler.list_for("mike").await.unwrap()[0].id, reminder.id);
        assert!(scheduler.cancel_for("mike", &reminder.id).await.unwrap());
        assert!(scheduler.list_for("mike").await.unwrap().is_empty());
    }
}
