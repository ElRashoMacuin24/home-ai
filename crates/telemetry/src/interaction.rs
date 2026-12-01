use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Take, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use home_proto::{RoomId, SessionId, TurnId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::Timings;

const RECORD_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionRecord {
    schema_version: u16,
    pub unix_time_ms: u64,
    pub turn_id: TurnId,
    pub room_id: Option<RoomId>,
    pub session_id: Option<SessionId>,
    pub transcript: String,
    pub context: Value,
    pub response: String,
    /// Actual spoken text when playback was measured. Absent for text-only runs.
    pub spoken_response: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub corrections: Vec<String>,
    pub status: TurnStatus,
    pub error: Option<String>,
    pub timings: Timings,
}

impl InteractionRecord {
    pub fn new(turn_id: TurnId, transcript: impl Into<String>) -> Self {
        let unix_time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        Self {
            schema_version: RECORD_VERSION,
            unix_time_ms: u64::try_from(unix_time_ms).unwrap_or(u64::MAX),
            turn_id,
            room_id: None,
            session_id: None,
            transcript: transcript.into(),
            context: Value::Null,
            response: String::new(),
            spoken_response: None,
            tool_calls: Vec::new(),
            corrections: Vec::new(),
            status: TurnStatus::Completed,
            error: None,
            timings: Timings::default(),
        }
    }
}

#[derive(Debug, Error)]
pub enum LogError {
    #[error("interaction log I/O: {0}")]
    Io(#[from] io::Error),
    #[error("could not serialize interaction: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("invalid interaction at line {line}: {source}")]
    InvalidRecord {
        line: u64,
        #[source]
        source: serde_json::Error,
    },
    #[error("unsupported interaction schema version {version} at line {line}")]
    UnsupportedVersion { line: u64, version: u16 },
    #[error("cannot append an interaction with schema version {0}")]
    AppendVersion(u16),
}

/// JSON Lines storage at a local filesystem path. File I/O belongs on a worker.
pub struct InteractionLog {
    file: File,
}

impl InteractionLog {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LogError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self { file })
    }

    /// Serializes the entire record before acquiring the file lock. If a process
    /// exited partway through its previous write, the newline-less tail is
    /// discarded before appending the next record.
    pub fn append(&mut self, record: &InteractionRecord) -> Result<(), LogError> {
        if record.schema_version != RECORD_VERSION {
            return Err(LogError::AppendVersion(record.schema_version));
        }
        let mut bytes = serde_json::to_vec(record).map_err(LogError::Encode)?;
        bytes.push(b'\n');
        self.file.lock()?;
        let result = append_locked(&mut self.file, &bytes);
        let unlock = self.file.unlock();
        result?;
        unlock?;
        Ok(())
    }

    /// Flush the log data to storage when the caller needs a durable checkpoint.
    pub fn sync_data(&self) -> Result<(), LogError> {
        Ok(self.file.sync_data()?)
    }

    /// Replays the complete records present when this iterator is opened.
    pub fn replay(path: impl AsRef<Path>) -> Result<Replay, LogError> {
        let mut file = File::open(path)?;
        file.lock_shared()?;
        let end = complete_end(&mut file);
        let unlock = file.unlock();
        let (_, committed) = end?;
        unlock?;
        file.rewind()?;
        Ok(Replay {
            reader: BufReader::new(file.take(committed)),
            buffer: Vec::new(),
            line: 0,
            done: false,
        })
    }
}

fn append_locked(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    let (size, committed) = complete_end(file)?;
    if committed < size {
        file.set_len(committed)?;
    }
    file.seek(SeekFrom::Start(committed))?;
    file.write_all(bytes)
}

fn complete_end(file: &mut File) -> io::Result<(u64, u64)> {
    let size = file.seek(SeekFrom::End(0))?;
    let mut end = size;
    let mut buffer = [0; 4096];
    while end > 0 {
        let length = end.min(buffer.len() as u64) as usize;
        end -= length as u64;
        file.seek(SeekFrom::Start(end))?;
        let chunk = &mut buffer[..length];
        file.read_exact(chunk)?;
        if let Some(index) = chunk.iter().rposition(|&byte| byte == b'\n') {
            return Ok((size, end + index as u64 + 1));
        }
    }
    Ok((size, 0))
}

pub struct Replay {
    reader: BufReader<Take<File>>,
    buffer: Vec<u8>,
    line: u64,
    done: bool,
}

impl Replay {
    fn read_line(&mut self) -> io::Result<usize> {
        // Windows file locks also protect reads. Release between records so the
        // replay iterator never prevents a writer from recording the next turn.
        self.reader.get_ref().get_ref().lock_shared()?;
        self.buffer.clear();
        let read = self.reader.read_until(b'\n', &mut self.buffer);
        let unlock = self.reader.get_ref().get_ref().unlock();
        let read = read?;
        unlock?;
        Ok(read)
    }
}

impl Iterator for Replay {
    type Item = Result<InteractionRecord, LogError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.read_line() {
            Ok(0) => {
                self.done = true;
                None
            }
            Ok(_) => {
                self.line += 1;
                Some(decode_record(&self.buffer, self.line))
            }
            Err(error) => {
                self.done = true;
                Some(Err(error.into()))
            }
        }
    }
}

fn decode_record(bytes: &[u8], line: u64) -> Result<InteractionRecord, LogError> {
    #[derive(Deserialize)]
    struct Version {
        schema_version: u16,
    }

    let Version { schema_version } =
        serde_json::from_slice(bytes).map_err(|source| LogError::InvalidRecord { line, source })?;
    if schema_version != RECORD_VERSION {
        return Err(LogError::UnsupportedVersion {
            line,
            version: schema_version,
        });
    }
    serde_json::from_slice(bytes).map_err(|source| LogError::InvalidRecord { line, source })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TestFile(PathBuf);

    impl TestFile {
        fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            Self(std::env::temp_dir().join(format!(
                "home-telemetry-{}-{}-{}.jsonl",
                std::process::id(),
                timestamp.as_nanos(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            )))
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn record(id: &str) -> InteractionRecord {
        InteractionRecord::new(TurnId::new(id).unwrap(), "set a timer\nfor 5 minutes")
    }

    #[test]
    fn appends_and_replays_interactions_with_embedded_newlines() {
        let path = TestFile::new();
        let mut log = InteractionLog::open(&path.0).unwrap();
        let first = record("first");
        log.append(&first).unwrap();
        let snapshot = InteractionLog::replay(&path.0).unwrap();
        let second = record("second");
        log.append(&second).unwrap();

        let read = |replay: Replay| replay.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(read(snapshot), vec![first.clone()]);
        assert_eq!(
            read(InteractionLog::replay(&path.0).unwrap()),
            vec![first, second]
        );
    }

    #[test]
    fn recovers_an_incomplete_final_record() {
        let path = TestFile::new();
        let first = record("first");
        let mut log = InteractionLog::open(&path.0).unwrap();
        log.append(&first).unwrap();
        drop(log);
        OpenOptions::new()
            .append(true)
            .open(&path.0)
            .unwrap()
            .write_all(&vec![b'x'; 5000])
            .unwrap();

        let second = record("second");
        let mut log = InteractionLog::open(&path.0).unwrap();
        log.append(&second).unwrap();
        let records = InteractionLog::replay(&path.0)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(records, vec![first, second]);
    }

    #[test]
    fn concurrent_writers_preserve_each_record() {
        let path = TestFile::new();
        std::thread::scope(|scope| {
            for writer in 0..2 {
                let path = &path.0;
                scope.spawn(move || {
                    let mut log = InteractionLog::open(path).unwrap();
                    for index in 0..20 {
                        let interaction = record(&format!("turn-{writer}-{index}"));
                        log.append(&interaction).unwrap();
                    }
                });
            }
        });
        let ids = InteractionLog::replay(&path.0)
            .unwrap()
            .map(|result| result.unwrap().turn_id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), 40);
    }
}
