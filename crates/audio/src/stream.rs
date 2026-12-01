use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use serde::Serialize;

use crate::devices::device_by_id;
use crate::tap::{frame_duration, timed_queue, Stamp, TimedConsumer, TimedProducer};
use crate::{AudioError, DeviceFormat};

const INIT_TIMEOUT: Duration = Duration::from_secs(3);

/// One application-owned capture reader. Reads are nonblocking and use a caller buffer.
pub struct CaptureStream {
    stream: Stream,
    queue: TimedConsumer,
    stats: Arc<CallbackStats>,
    format: DeviceFormat,
}

/// One application-owned playback writer. PCM is duplicated across the output channels.
pub struct PlaybackStream {
    stream: Stream,
    queue: Producer<f32>,
    queue_tail: u64,
    discard_before: Arc<AtomicU64>,
    held: Arc<AtomicBool>,
    stats: Arc<CallbackStats>,
    format: DeviceFormat,
}

#[derive(Debug, Clone, Copy)]
pub struct CaptureRead {
    pub frames: usize,
    /// Absolute device frame, including gaps caused by a full capture queue.
    pub first_frame: u64,
    pub estimated_capture_at: Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct PlaybackRead {
    pub frames: usize,
    /// Absolute queued frame for submitted PCM. `None` denotes callback-generated silence.
    pub first_frame: Option<u64>,
    pub estimated_playback_at: Instant,
}

/// One reader of the PCM submitted by the output callback, including silence.
pub struct PlaybackTap {
    queue: TimedConsumer,
    dropped: Arc<AtomicU64>,
}

impl PlaybackTap {
    pub fn read(&mut self, output: &mut [f32]) -> Option<PlaybackRead> {
        self.queue.read(output).map(|span| PlaybackRead {
            frames: span.frames,
            first_frame: span.first_frame,
            estimated_playback_at: span.at,
        })
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Relaxed)
    }
}

#[derive(Debug, Serialize)]
pub struct StreamStats {
    pub callbacks: u64,
    pub device_frames: u64,
    /// Capture frames written to the queue or playback frames submitted to the backend.
    pub transferred_frames: u64,
    /// Capture drops due to a full queue or playback silence inserted by the callback.
    pub unfilled_frames: u64,
    /// Playback frames skipped in response to an application discard request.
    pub discarded_playback_frames: u64,
    pub max_callback_frames: u64,
    /// Maximum CPAL-reported device timestamp offset. Playback offset is predicted.
    pub max_estimated_device_latency_us: Option<u64>,
    /// Device underruns or overruns reported by CPAL. The stream can recover.
    pub xruns: u64,
    pub backend_errors: u64,
}

#[derive(Default)]
struct CallbackStats {
    callbacks: AtomicU64,
    device_frames: AtomicU64,
    transferred_frames: AtomicU64,
    unfilled_frames: AtomicU64,
    discarded_playback_frames: AtomicU64,
    max_callback_frames: AtomicU64,
    // Zero denotes no valid estimate. A valid estimate is stored as microseconds + 1.
    max_latency_plus_one: AtomicU64,
    xruns: AtomicU64,
    backend_errors: AtomicU64,
    first_backend_error: OnceLock<cpal::Error>,
}

impl CallbackStats {
    fn record_backend_error(&self, error: cpal::Error) {
        // This only runs in CPAL's separate error callback. Keep the error as supplied
        // and let the diagnostic worker format it when needed.
        if error.kind() == cpal::ErrorKind::Xrun {
            self.xruns.fetch_add(1, Relaxed);
            return;
        }
        // Only the first error initializes the cell, so the callback never waits
        // for a concurrent initialization.
        if self.backend_errors.fetch_add(1, Relaxed) == 0 {
            let _ = self.first_backend_error.set(error);
        }
    }

    fn check_backend_error(&self, side: &'static str) -> Result<(), AudioError> {
        if let Some(source) = self.first_backend_error.get() {
            return Err(AudioError::Callback {
                side,
                count: self.backend_errors.load(Relaxed).max(1),
                source: source.clone(),
            });
        }
        Ok(())
    }

    fn observe(&self, frames: usize, transferred: usize, latency: Option<Duration>) {
        self.callbacks.fetch_add(1, Relaxed);
        self.device_frames.fetch_add(frames as u64, Relaxed);
        self.transferred_frames
            .fetch_add(transferred as u64, Relaxed);
        if frames != transferred {
            self.unfilled_frames
                .fetch_add((frames - transferred) as u64, Relaxed);
        }
        self.max_callback_frames.fetch_max(frames as u64, Relaxed);
        if let Some(latency) = latency {
            let value = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
            self.max_latency_plus_one
                .fetch_max(value.saturating_add(1), Relaxed);
        }
    }

    fn snapshot(&self) -> StreamStats {
        StreamStats {
            callbacks: self.callbacks.load(Relaxed),
            device_frames: self.device_frames.load(Relaxed),
            transferred_frames: self.transferred_frames.load(Relaxed),
            unfilled_frames: self.unfilled_frames.load(Relaxed),
            discarded_playback_frames: self.discarded_playback_frames.load(Relaxed),
            max_callback_frames: self.max_callback_frames.load(Relaxed),
            max_estimated_device_latency_us: self.max_latency_plus_one.load(Relaxed).checked_sub(1),
            xruns: self.xruns.load(Relaxed),
            backend_errors: self.backend_errors.load(Relaxed),
        }
    }
}

impl CaptureStream {
    /// Prepare the current default microphone. Call `start` when ready to capture.
    pub fn open_default(queue_duration: Duration) -> Result<Self, AudioError> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or(AudioError::MissingDevice("input"))?;
        Self::open(device, queue_duration, false)
    }

    /// Prepare a specific microphone using its full ID from `probe_devices`.
    pub fn open_device(device_id: &str, queue_duration: Duration) -> Result<Self, AudioError> {
        let device = device_by_id(device_id, "input", Device::supports_input)?;
        Self::open(device, queue_duration, false)
    }

    /// Capture the digital signal from a Windows render endpoint through WASAPI.
    #[cfg(windows)]
    pub fn open_loopback(
        device_id: Option<&str>,
        queue_duration: Duration,
    ) -> Result<Self, AudioError> {
        let device = output_device(device_id)?;
        Self::open(device, queue_duration, true)
    }

    #[cfg(not(windows))]
    pub fn open_loopback(
        _device_id: Option<&str>,
        _queue_duration: Duration,
    ) -> Result<Self, AudioError> {
        Err(AudioError::LoopbackUnavailable)
    }

    fn open(device: Device, queue_duration: Duration, loopback: bool) -> Result<Self, AudioError> {
        let supported = if loopback {
            device.default_output_config()
        } else {
            device.default_input_config()
        }
        .map_err(|error| AudioError::backend("reading capture format", error))?;
        let config = supported.config();
        let (producer, queue) = timed_queue(
            queue_frames(&config, queue_duration, "input")?,
            config.sample_rate,
        );
        let stats = Arc::new(CallbackStats::default());
        let stream = match supported.sample_format() {
            SampleFormat::U8 => build_input::<u8>(&device, config, producer, &stats),
            SampleFormat::I16 => build_input::<i16>(&device, config, producer, &stats),
            SampleFormat::I24 => build_input::<cpal::I24>(&device, config, producer, &stats),
            SampleFormat::I32 => build_input::<i32>(&device, config, producer, &stats),
            SampleFormat::I64 => build_input::<i64>(&device, config, producer, &stats),
            SampleFormat::F32 => build_input::<f32>(&device, config, producer, &stats),
            SampleFormat::F64 => build_input::<f64>(&device, config, producer, &stats),
            format => return Err(AudioError::UnsupportedFormat("input", format)),
        }
        .map_err(|error| AudioError::backend("opening microphone", error))?;
        Ok(Self {
            stream,
            queue,
            stats,
            format: DeviceFormat::from(&supported),
        })
    }

    pub fn start(&self) -> Result<(), AudioError> {
        self.stream
            .play()
            .map_err(|error| AudioError::backend("starting microphone", error))
    }

    pub fn format(&self) -> &DeviceFormat {
        &self.format
    }

    /// Fill as much of `output` as available with mono PCM in device sample order.
    /// On overflow the callback drops newly arrived frames and increments `unfilled_frames`.
    pub fn read(&mut self, output: &mut [f32]) -> usize {
        let mut offset = 0;
        while let Some(span) = self.queue.read(&mut output[offset..]) {
            offset += span.frames;
        }
        offset
    }

    /// Return one contiguous capture span and its estimated first-sample timestamp.
    pub fn read_timed(&mut self, output: &mut [f32]) -> Option<CaptureRead> {
        self.queue.read(output).map(|span| CaptureRead {
            frames: span.frames,
            first_frame: span
                .first_frame
                .expect("capture spans always have frame indices"),
            estimated_capture_at: span.at,
        })
    }

    pub fn stats(&self) -> StreamStats {
        self.stats.snapshot()
    }

    pub fn check_backend_error(&self) -> Result<(), AudioError> {
        self.stats.check_backend_error("input")
    }
}

impl PlaybackStream {
    /// Prepare the current default speakers. PCM can be queued before calling `start`.
    pub fn open_default(queue_duration: Duration) -> Result<Self, AudioError> {
        Self::open(output_device(None)?, queue_duration, false).map(|(stream, _)| stream)
    }

    /// Prepare specific speakers using their full ID from `probe_devices`.
    pub fn open_device(device_id: &str, queue_duration: Duration) -> Result<Self, AudioError> {
        Self::open(output_device(Some(device_id))?, queue_duration, false).map(|(stream, _)| stream)
    }

    /// Prepare speakers and a tap of the PCM actually delivered to the output callback.
    pub fn open_with_tap(
        device_id: Option<&str>,
        queue_duration: Duration,
    ) -> Result<(Self, PlaybackTap), AudioError> {
        let (stream, tap) = Self::open(output_device(device_id)?, queue_duration, true)?;
        Ok((stream, tap.expect("tap was requested")))
    }

    fn open(
        device: Device,
        queue_duration: Duration,
        tap: bool,
    ) -> Result<(Self, Option<PlaybackTap>), AudioError> {
        let supported = device
            .default_output_config()
            .map_err(|error| AudioError::backend("reading speaker format", error))?;
        let config = supported.config();
        let capacity = queue_frames(&config, queue_duration, "output")?;
        let (queue, consumer) = RingBuffer::new(capacity);
        let stats = Arc::new(CallbackStats::default());
        let discard_before = Arc::new(AtomicU64::new(0));
        let held = Arc::new(AtomicBool::new(false));
        let (mut tap_writer, mut tap_reader) = (None, None);
        if tap {
            // The monitor needs enough space to cover the worker's scheduling jitter,
            // even when the speech playback queue itself is kept short.
            let (producer, consumer) = timed_queue(
                capacity.max(config.sample_rate as usize / 4),
                config.sample_rate,
            );
            let dropped = Arc::new(AtomicU64::new(0));
            tap_writer = Some((producer, Arc::clone(&dropped)));
            tap_reader = Some(PlaybackTap {
                queue: consumer,
                dropped,
            });
        }
        let output = OutputQueue {
            consumer,
            cursor: 0,
            discard_before: Arc::clone(&discard_before),
            held: Arc::clone(&held),
            tap: tap_writer,
        };
        let stream = match supported.sample_format() {
            SampleFormat::U8 => build_output::<u8>(&device, config, output, &stats),
            SampleFormat::I16 => build_output::<i16>(&device, config, output, &stats),
            SampleFormat::I24 => build_output::<cpal::I24>(&device, config, output, &stats),
            SampleFormat::I32 => build_output::<i32>(&device, config, output, &stats),
            SampleFormat::I64 => build_output::<i64>(&device, config, output, &stats),
            SampleFormat::F32 => build_output::<f32>(&device, config, output, &stats),
            SampleFormat::F64 => build_output::<f64>(&device, config, output, &stats),
            format => return Err(AudioError::UnsupportedFormat("output", format)),
        }
        .map_err(|error| AudioError::backend("opening speakers", error))?;
        Ok((
            Self {
                stream,
                queue,
                queue_tail: 0,
                discard_before,
                held,
                stats,
                format: DeviceFormat::from(&supported),
            },
            tap_reader,
        ))
    }

    pub fn start(&self) -> Result<(), AudioError> {
        self.stream
            .play()
            .map_err(|error| AudioError::backend("starting speakers", error))
    }

    pub fn format(&self) -> &DeviceFormat {
        &self.format
    }

    /// Queue the prefix that fits and return the number accepted. The caller owns retries.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let accepted = self.queue.push_partial_slice(samples).0.len();
        self.queue_tail += accepted as u64;
        accepted
    }

    /// Monotonic count of all PCM frames accepted into the playback queue.
    pub fn queued_frames(&self) -> u64 {
        self.queue_tail
    }

    /// Frames waiting for the output callback, including pending discards.
    pub fn pending_frames(&self) -> usize {
        self.queue.buffer().capacity() - self.queue.slots()
    }

    /// Ask the next callback to skip PCM written so far. Later writes stay queued.
    /// The callback currently running and PCM already submitted to WASAPI can still play.
    pub fn discard_pending(&mut self) {
        self.discard_before.store(self.queue_tail, Release);
    }

    /// Output silence without consuming queued speech. A discard request still
    /// takes effect during the hold. Call `discard_pending` before releasing a
    /// confirmed interruption to keep canceled PCM out of the next callback.
    pub fn hold(&mut self, paused: bool) {
        self.held.store(paused, Release);
    }

    pub fn stats(&self) -> StreamStats {
        self.stats.snapshot()
    }

    pub fn check_backend_error(&self) -> Result<(), AudioError> {
        self.stats.check_backend_error("output")
    }
}

fn output_device(device_id: Option<&str>) -> Result<Device, AudioError> {
    match device_id {
        Some(id) => device_by_id(id, "output", Device::supports_output),
        None => cpal::default_host()
            .default_output_device()
            .ok_or(AudioError::MissingDevice("output")),
    }
}

fn queue_frames(
    config: &StreamConfig,
    duration: Duration,
    side: &'static str,
) -> Result<usize, AudioError> {
    if config.sample_rate == 0 || config.channels == 0 {
        return Err(AudioError::InvalidFormat(side));
    }
    if duration.is_zero() || duration > Duration::from_secs(2) {
        return Err(AudioError::InvalidQueueDuration);
    }
    let frames = (duration.as_nanos() * u128::from(config.sample_rate)).div_ceil(1_000_000_000);
    usize::try_from(frames).map_err(|_| AudioError::InvalidQueueDuration)
}

fn build_input<T>(
    device: &Device,
    config: StreamConfig,
    mut queue: TimedProducer,
    stats: &Arc<CallbackStats>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut cursor = 0;
    let stats = Arc::clone(stats);
    let error_stats = Arc::clone(&stats);
    device.build_input_stream(
        config,
        move |data: &[T], info| {
            let timestamp = info.timestamp();
            let now = Instant::now();
            let offset = timestamp.callback.checked_duration_since(timestamp.capture);
            let at = offset
                .and_then(|duration| now.checked_sub(duration))
                .unwrap_or(now);
            let frames = data.len() / channels;
            let transferred = capture_frames(
                data,
                channels,
                &mut queue,
                Stamp {
                    at,
                    first_frame: Some(cursor),
                    frames,
                },
            );
            cursor += frames as u64;
            stats.observe(frames, transferred, offset);
        },
        move |error| error_stats.record_backend_error(error),
        Some(INIT_TIMEOUT),
    )
}

fn build_output<T>(
    device: &Device,
    config: StreamConfig,
    mut queue: OutputQueue,
    stats: &Arc<CallbackStats>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    let stats = Arc::clone(stats);
    let error_stats = Arc::clone(&stats);
    device.build_output_stream(
        config,
        move |data: &mut [T], info| {
            let now = Instant::now();
            let (first_frame, transferred, discarded) = queue.submit(data, channels);
            if discarded != 0 {
                stats
                    .discarded_playback_frames
                    .fetch_add(discarded as u64, Relaxed);
            }
            let timestamp = info.timestamp();
            let offset = timestamp
                .playback
                .checked_duration_since(timestamp.callback);
            let frames = data.len() / channels;
            if let Some((tap, dropped)) = &mut queue.tap {
                let at = offset
                    .and_then(|duration| now.checked_add(duration))
                    .unwrap_or(now);
                let submitted = data[..transferred * channels]
                    .chunks_exact(channels)
                    .map(|frame| f32::from_sample(frame[0]));
                let copied = tap.push(
                    submitted,
                    Stamp {
                        at,
                        first_frame: Some(first_frame),
                        frames: transferred,
                    },
                );
                let copied_silence = tap.push(
                    std::iter::repeat(0.0),
                    Stamp {
                        at: at + frame_duration(transferred, rate),
                        first_frame: None,
                        frames: frames - transferred,
                    },
                );
                if copied + copied_silence != frames {
                    dropped.fetch_add((frames - copied - copied_silence) as u64, Relaxed);
                }
            }
            stats.observe(frames, transferred, offset);
        },
        move |error| error_stats.record_backend_error(error),
        Some(INIT_TIMEOUT),
    )
}

struct OutputQueue {
    consumer: Consumer<f32>,
    /// Absolute number of frames consumed, including discards.
    cursor: u64,
    discard_before: Arc<AtomicU64>,
    held: Arc<AtomicBool>,
    tap: Option<(TimedProducer, Arc<AtomicU64>)>,
}

impl OutputQueue {
    fn submit<T>(&mut self, data: &mut [T], channels: usize) -> (u64, usize, usize)
    where
        T: Sample + FromSample<f32>,
    {
        // A release of the hold publishes any preceding discard request.
        let held = self.held.load(Acquire);
        let discarded = self.discard_pending();
        let first_frame = self.cursor;
        let transferred = if held {
            data.fill(T::EQUILIBRIUM);
            0
        } else {
            playback_frames(data, channels, &mut self.consumer)
        };
        self.cursor += transferred as u64;
        (first_frame, transferred, discarded)
    }

    fn discard_pending(&mut self) -> usize {
        // This synchronizes with the writer's release store after the PCM it is skipping.
        let cutoff = self.discard_before.load(Acquire);
        let pending = cutoff.saturating_sub(self.cursor);
        if pending == 0 {
            return 0;
        }
        // The cutoff can be at most one ring's capacity ahead of the consumer.
        let Ok(chunk) = self.consumer.read_chunk(pending as usize) else {
            return 0;
        };
        chunk.commit_all();
        self.cursor = cutoff;
        pending as usize
    }
}

fn capture_frames<T>(data: &[T], channels: usize, queue: &mut TimedProducer, stamp: Stamp) -> usize
where
    T: Copy,
    f32: FromSample<T>,
{
    let scale = 1.0 / channels as f32;
    queue.push(
        data.chunks_exact(channels).map(|frame| {
            let sum = frame.iter().copied().map(f32::from_sample).sum::<f32>();
            sanitize_pcm(sum * scale)
        }),
        stamp,
    )
}

fn playback_frames<T>(data: &mut [T], channels: usize, queue: &mut Consumer<f32>) -> usize
where
    T: Sample + FromSample<f32>,
{
    let available = queue.slots().min(data.len() / channels);
    let copied = if let Ok(chunk) = queue.read_chunk(available) {
        for (output, sample) in data.chunks_exact_mut(channels).zip(chunk) {
            output.fill(T::from_sample(sanitize_pcm(sample)));
        }
        available
    } else {
        0
    };
    data[copied * channels..].fill(T::EQUILIBRIUM);
    copied
}

fn sanitize_pcm(value: f32) -> f32 {
    if value.is_finite() {
        // Integer sample formats are symmetric around zero with an exclusive positive bound.
        value.clamp(-1.0, 1.0_f32.next_down())
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_failure_keeps_the_first_cpal_error() {
        let stats = CallbackStats::default();
        stats.record_backend_error(cpal::Error::new(cpal::ErrorKind::Xrun));
        stats.check_backend_error("input").unwrap();
        assert_eq!(stats.snapshot().xruns, 1);
        let first = cpal::Error::with_message(cpal::ErrorKind::BackendError, "first failure");
        stats.record_backend_error(first.clone());
        stats.record_backend_error(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable));

        let error = stats.check_backend_error("input").unwrap_err();
        assert!(matches!(
            error,
            AudioError::Callback { side: "input", count: 2, source } if source == first
        ));
    }

    #[test]
    fn capture_downmixes_whole_frames_and_drops_new_frames_when_full() {
        let (mut producer, mut consumer) = timed_queue(2, 16000);
        let samples = [8192i16, 24576, -16384, 0, 16384, 16384, 8192];
        let at = Instant::now();
        assert_eq!(
            capture_frames(
                &samples,
                2,
                &mut producer,
                Stamp {
                    at,
                    first_frame: Some(10),
                    frames: 3
                }
            ),
            2
        );
        let mut buffer = [0.0];
        let first = consumer.read(&mut buffer).unwrap();
        assert_eq!(first.first_frame, Some(10));
        assert_eq!(first.at, at);
        assert_eq!(buffer, [0.5]);
        let second = consumer.read(&mut buffer).unwrap();
        assert_eq!(second.first_frame, Some(11));
        assert_eq!(
            second.at,
            at + Duration::from_micros(62) + Duration::from_nanos(500)
        );
        assert_eq!(buffer, [-0.25]);
        assert!(consumer.read(&mut buffer).is_none());
    }

    #[test]
    fn playback_duplicates_pcm_and_fills_unsigned_underruns_with_silence() {
        let (mut producer, mut consumer) = RingBuffer::new(2);
        producer.push_entire_slice(&[0.5, -0.5]).unwrap();
        let mut output = [0u8; 6];
        assert_eq!(playback_frames(&mut output, 2, &mut consumer), 2);
        assert_eq!(output, [192, 192, 64, 64, 128, 128]);
        assert!(consumer.is_empty());
    }

    #[test]
    fn playback_sanitizes_nonfinite_and_out_of_range_values() {
        let (mut producer, mut consumer) = RingBuffer::new(3);
        producer.push_entire_slice(&[f32::NAN, -2.0, 2.0]).unwrap();
        let mut output = [0i16; 3];
        assert_eq!(playback_frames(&mut output, 1, &mut consumer), 3);
        assert_eq!(output, [0, i16::MIN, i16::MAX]);
    }

    #[test]
    fn playback_discards_only_pending_frames_written_before_the_cutoff() {
        let (mut producer, consumer) = RingBuffer::new(4);
        let mut queue = OutputQueue {
            consumer,
            cursor: 0,
            discard_before: Arc::new(AtomicU64::new(0)),
            held: Arc::new(AtomicBool::new(false)),
            tap: None,
        };
        producer.push_entire_slice(&[0.1, 0.2, 0.3]).unwrap();
        let mut output = [0.0f32; 2];
        let transferred = playback_frames(&mut output[..1], 1, &mut queue.consumer);
        assert_eq!(output[0], 0.1);
        queue.cursor += transferred as u64;
        queue.discard_before.store(3, Release);
        producer.push_entire_slice(&[0.4, 0.5]).unwrap();

        assert_eq!(queue.discard_pending(), 2);
        assert_eq!(queue.discard_pending(), 0);
        assert_eq!(playback_frames(&mut output, 1, &mut queue.consumer), 2);
        assert_eq!(output, [0.4, 0.5]);
    }

    #[test]
    fn hold_outputs_silence_preserves_queue_and_honors_discards() {
        let (mut producer, consumer) = RingBuffer::new(4);
        let mut queue = OutputQueue {
            consumer,
            cursor: 0,
            discard_before: Arc::new(AtomicU64::new(0)),
            held: Arc::new(AtomicBool::new(true)),
            tap: None,
        };
        let mut output = [1.0_f32; 2];
        producer.push_entire_slice(&[0.1, 0.2]).unwrap();
        assert_eq!(queue.submit(&mut output, 1), (0, 0, 0));
        assert_eq!(output, [0.0, 0.0]);

        queue.held.store(false, Release);
        assert_eq!(queue.submit(&mut output, 1), (0, 2, 0));
        assert_eq!(output, [0.1, 0.2]);

        queue.held.store(true, Release);
        producer.push_entire_slice(&[0.3, 0.4, 0.5]).unwrap();
        queue.discard_before.store(4, Release);
        assert_eq!(queue.submit(&mut output, 1), (4, 0, 2));
        assert_eq!(output, [0.0, 0.0]);

        queue.held.store(false, Release);
        assert_eq!(queue.submit(&mut output, 1), (4, 1, 0));
        assert_eq!(output, [0.5, 0.0]);
    }
}
