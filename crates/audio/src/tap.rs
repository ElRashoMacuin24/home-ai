use rtrb::{Consumer, Producer, RingBuffer};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    pub(crate) at: Instant,
    pub(crate) first_frame: Option<u64>,
    pub(crate) frames: usize,
}

pub(crate) struct TimedProducer {
    samples: Producer<f32>,
    stamps: Producer<Stamp>,
}

pub(crate) struct TimedConsumer {
    samples: Consumer<f32>,
    stamps: Consumer<Stamp>,
    partial: Option<(Stamp, usize)>,
    rate: u32,
}

pub(crate) fn timed_queue(capacity: usize, rate: u32) -> (TimedProducer, TimedConsumer) {
    let (sample_writer, sample_reader) = RingBuffer::new(capacity);
    let (stamp_writer, stamp_reader) = RingBuffer::new(capacity.min(2048));
    (
        TimedProducer {
            samples: sample_writer,
            stamps: stamp_writer,
        },
        TimedConsumer {
            samples: sample_reader,
            stamps: stamp_reader,
            partial: None,
            rate,
        },
    )
}

impl TimedProducer {
    /// Publish samples before their stamp so the reader sees only completed spans.
    pub(crate) fn push(&mut self, samples: impl Iterator<Item = f32>, mut stamp: Stamp) -> usize {
        if self.stamps.is_full() {
            return 0;
        }
        let available = self.samples.slots().min(stamp.frames);
        if available == 0 {
            return 0;
        }
        let Ok(chunk) = self.samples.write_chunk_uninit(available) else {
            return 0;
        };
        stamp.frames = chunk.fill_from_iter(samples);
        if stamp.frames != 0 {
            // A slot was available above and this is the only producer.
            let _ = self.stamps.push(stamp);
        }
        stamp.frames
    }
}

impl TimedConsumer {
    pub(crate) fn read(&mut self, output: &mut [f32]) -> Option<Stamp> {
        if output.is_empty() {
            return None;
        }
        let (stamp, offset) = match self.partial.take() {
            Some(partial) => partial,
            None => (self.stamps.pop().ok()?, 0),
        };
        let count = (stamp.frames - offset).min(output.len());
        let frames = self.samples.pop_partial_slice(&mut output[..count]).0.len();
        let consumed = offset + frames;
        if consumed < stamp.frames {
            self.partial = Some((stamp, consumed));
        }
        debug_assert!(frames != 0);
        Some(Stamp {
            at: stamp.at + frame_duration(offset, self.rate),
            first_frame: stamp.first_frame.map(|frame| frame + offset as u64),
            frames,
        })
    }
}

pub(crate) fn frame_duration(frames: usize, rate: u32) -> Duration {
    Duration::from_nanos((frames as u64).saturating_mul(1_000_000_000) / u64::from(rate))
}
