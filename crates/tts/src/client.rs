use crate::{wire::*, TtsConfig, TtsError};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::mpsc,
    time::timeout,
};

const PIPE_DEPTH: usize = 4;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct TtsClient {
    jobs: mpsc::Sender<Job>,
    sample_rate: u32,
}

/// PCM delivery for one request. Dropping the receiver immediately makes its
/// queued samples inaccessible and asks the worker to stop at its next callback.
pub struct PcmStream {
    samples: mpsc::Receiver<Result<Option<Vec<f32>>, TtsError>>,
    finished: bool,
}

struct Job {
    text: String,
    samples: mpsc::Sender<Result<Option<Vec<f32>>, TtsError>>,
}

struct Frame {
    header: Header,
    payload: Vec<u8>,
}

impl TtsClient {
    pub async fn spawn(worker_exe: &Path, config: &TtsConfig) -> Result<Self, TtsError> {
        let mut command = Command::new(worker_exe);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|source| TtsError::Spawn {
            path: worker_exe.to_owned(),
            source,
        })?;
        let mut input = child.stdin.take().ok_or(TtsError::WorkerExited)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(TtsError::WorkerExited)?);
        let setup = serde_json::to_vec(config)?;
        let sample_rate = timeout(STARTUP_TIMEOUT, async {
            write_frame(&mut input, INIT, 0, &setup).await?;
            let ready = read_frame(&mut output).await?;
            match ready.header.kind {
                READY if ready.header.id == 0 => {
                    let bytes: [u8; 4] = ready
                        .payload
                        .try_into()
                        .map_err(|_| TtsError::Protocol("invalid sample rate frame"))?;
                    let sample_rate = u32::from_le_bytes(bytes);
                    if !(8_000..=192_000).contains(&sample_rate) {
                        return Err(TtsError::Protocol("sample rate is outside supported range"));
                    }
                    Ok(sample_rate)
                }
                FAILURE => Err(worker_error(ready.payload)),
                _ => Err(TtsError::Protocol("expected worker readiness")),
            }
        })
        .await
        .map_err(|_| TtsError::StartupTimeout)??;

        let (frames, responses) = mpsc::channel(PIPE_DEPTH);
        tokio::spawn(async move {
            loop {
                let frame = read_frame(&mut output).await;
                let closed = frame.is_err();
                if frames.send(frame).await.is_err() || closed {
                    break;
                }
            }
        });
        let (jobs, queue) = mpsc::channel(PIPE_DEPTH);
        tokio::spawn(run_client(child, input, responses, queue));
        Ok(Self { jobs, sample_rate })
    }

    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate
    }

    pub fn synthesize(&self, text: &str) -> Result<PcmStream, TtsError> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_TEXT || text.contains('\0') {
            return Err(TtsError::InvalidText);
        }
        let (samples, receiver) = mpsc::channel(PIPE_DEPTH);
        self.jobs
            .try_send(Job {
                text: text.to_owned(),
                samples,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => TtsError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => TtsError::WorkerExited,
            })?;
        Ok(PcmStream {
            samples: receiver,
            finished: false,
        })
    }
}

impl PcmStream {
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<f32>>, TtsError> {
        if self.finished {
            return Ok(None);
        }
        let chunk = self.samples.recv().await.ok_or(TtsError::WorkerExited)?;
        self.finished = !matches!(chunk, Ok(Some(_)));
        chunk
    }
}

async fn run_client(
    _child: Child,
    mut input: ChildStdin,
    mut responses: mpsc::Receiver<Result<Frame, TtsError>>,
    mut queue: mpsc::Receiver<Job>,
) {
    let mut id = 0;
    while let Some(job) = queue.recv().await {
        if job.samples.is_closed() {
            continue;
        }
        id += 1;
        match request(&mut input, &mut responses, &job, id).await {
            Ok(result) => {
                let _ = job.samples.send(result.map(|()| None)).await;
            }
            Err(error) => {
                let _ = job.samples.send(Err(error)).await;
                break;
            }
        }
    }
}

async fn request(
    input: &mut ChildStdin,
    responses: &mut mpsc::Receiver<Result<Frame, TtsError>>,
    job: &Job,
    id: u64,
) -> Result<Result<(), TtsError>, TtsError> {
    write_frame(input, SPEAK, id, job.text.as_bytes()).await?;
    let mut canceled = false;
    loop {
        let frame = tokio::select! {
            biased;
            () = job.samples.closed(), if !canceled => {
                write_frame(input, CANCEL, id, &[]).await?;
                canceled = true;
                continue;
            }
            frame = responses.recv() => frame.ok_or(TtsError::WorkerExited)??,
        };
        if frame.header.id != id {
            return Err(TtsError::Protocol("worker replied for the wrong request"));
        }
        match frame.header.kind {
            PCM if !canceled => {
                let samples = parse_pcm(&frame.payload)?;
                let _ = job.samples.send(Ok(Some(samples))).await;
            }
            PCM => {}
            DONE if frame.payload.is_empty() => return Ok(Ok(())),
            FAILURE => return Ok(Err(worker_error(frame.payload))),
            _ => return Err(TtsError::Protocol("invalid response during synthesis")),
        }
    }
}

fn parse_pcm(bytes: &[u8]) -> Result<Vec<f32>, TtsError> {
    let (samples, remainder) = bytes.as_chunks::<4>();
    if samples.is_empty() || samples.len() > FRAME_SAMPLES || !remainder.is_empty() {
        return Err(TtsError::Protocol("invalid PCM frame length"));
    }
    Ok(samples.iter().copied().map(f32::from_le_bytes).collect())
}

fn worker_error(payload: Vec<u8>) -> TtsError {
    TtsError::Worker(String::from_utf8_lossy(&payload).into_owned())
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<Frame, TtsError> {
    let mut bytes = [0; HEADER_SIZE];
    reader.read_exact(&mut bytes).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            TtsError::WorkerExited
        } else {
            error.into()
        }
    })?;
    let header = Header::decode(bytes)?;
    let mut payload = vec![0; header.len];
    reader.read_exact(&mut payload).await?;
    Ok(Frame { header, payload })
}

async fn write_frame(
    input: &mut ChildStdin,
    kind: u8,
    id: u64,
    payload: &[u8],
) -> Result<(), TtsError> {
    input
        .write_all(&Header::encode(kind, id, payload.len())?)
        .await?;
    input.write_all(payload).await?;
    Ok(())
}
