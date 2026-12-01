//! Local audio I/O. The application exchanges mono f32 PCM with each stream at
//! its native sample rate. CPAL uses WASAPI by default on Windows.

mod devices;
mod diagnostic;
mod frontend;
mod resample;
mod silero;
mod stream;
mod tap;

pub use devices::{probe_devices, AudioDevice, AudioDevices, DeviceFormat};
pub use diagnostic::{diagnose, diagnose_on, AudioDiagnostics};
pub use frontend::{
    EchoCancellation, SpeechActivity, SpeechFrontEnd, SPEECH_FRAME_SAMPLES, SPEECH_SAMPLE_RATE,
};
pub use resample::StreamingResampler;
pub use stream::{
    CaptureRead, CaptureStream, PlaybackRead, PlaybackStream, PlaybackTap, StreamStats,
};

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("audio backend failed while {action}: {source}")]
    Backend {
        action: &'static str,
        #[source]
        source: cpal::Error,
    },
    #[error("no default {0} audio endpoint; check the system sound settings or select a device from the probe")]
    MissingDevice(&'static str),
    #[error(
        "invalid {side} audio endpoint ID {id:?}; copy the full ID from the device probe: {source}"
    )]
    InvalidDeviceId {
        side: &'static str,
        id: String,
        #[source]
        source: cpal::Error,
    },
    #[error("no available {side} audio endpoint matches {id:?}; check the device probe")]
    UnknownDeviceId { side: &'static str, id: String },
    #[error("{0} endpoint returned a zero sample rate or channel count")]
    InvalidFormat(&'static str),
    #[error("{0} endpoint uses an unsupported audio sample format: {1:?}")]
    UnsupportedFormat(&'static str, cpal::SampleFormat),
    #[error("audio queue duration must be greater than zero and at most two seconds")]
    InvalidQueueDuration,
    #[error("audio diagnostic duration must be between 250 ms and 30 seconds")]
    InvalidDiagnosticDuration,
    #[error(
        "{side} audio stream reported {count} backend callback error(s); first error: {source}"
    )]
    Callback {
        side: &'static str,
        count: u64,
        #[source]
        source: cpal::Error,
    },
    #[error("{0} audio stream produced no frames during the diagnostic")]
    NoFrames(&'static str),
    #[error("speakers submitted {submitted} of {queued} diagnostic tone frames")]
    IncompleteTone { submitted: u64, queued: usize },
    #[error("audio diagnostic worker stopped: {0}")]
    DiagnosticWorker(#[from] tokio::task::JoinError),
    #[error("WASAPI playback loopback is available only on Windows")]
    LoopbackUnavailable,
    #[error("sample rates must be between 8 kHz and 384 kHz, got {0} and {1}")]
    InvalidSampleRates(u32, u32),
    #[error("could not construct the sample-rate converter: {0}")]
    ResamplerSetup(#[from] rubato::ResamplerConstructionError),
    #[error("could not convert PCM sample rate: {0}")]
    Resample(#[from] rubato::ResampleError),
    #[error("echo cancellation failed: {0}")]
    EchoCancellation(#[from] sonora::Error),
    #[error("VAD threshold must be 0.05–0.99 and silence must be 32–1500 ms")]
    InvalidVadConfig,
    #[error("could not load the Silero VAD model at {0}")]
    VadModel(std::path::PathBuf),
    #[error("Silero VAD inference failed: {0}")]
    VadInference(#[from] ort::Error),
}

impl AudioError {
    fn backend(action: &'static str, source: cpal::Error) -> Self {
        Self::Backend { action, source }
    }
}
