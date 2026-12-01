use anyhow::{ensure, Result};
use home_proto::AUDIO_CLOCK_HZ;
use opus_rs::{Application, OpusDecoder, OpusEncoder};

const SAMPLE_RATE: i32 = 16_000;
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE / 100) as usize;
pub const WIRE_SAMPLES: u16 = (AUDIO_CLOCK_HZ / 100) as u16;
pub const MAX_PACKET_BYTES: usize = 1276;

pub struct Encoder(OpusEncoder);

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut encoder = OpusEncoder::new(SAMPLE_RATE, 1, Application::RestrictedLowDelay)
            .map_err(|reason| anyhow::anyhow!("initialize room Opus encoder: {reason}"))?;
        encoder.bitrate_bps = 32_000;
        Ok(Self(encoder))
    }

    pub fn encode(
        &mut self,
        frame: &[f32; FRAME_SAMPLES],
        packet: &mut [u8; MAX_PACKET_BYTES],
    ) -> Result<usize> {
        self.0
            .encode(frame, FRAME_SAMPLES, packet)
            .map_err(|reason| anyhow::anyhow!("encode room Opus frame: {reason}"))
    }
}

pub struct Decoder(OpusDecoder);

impl Decoder {
    pub fn new() -> Result<Self> {
        let decoder = OpusDecoder::new(SAMPLE_RATE, 1)
            .map_err(|reason| anyhow::anyhow!("initialize room Opus decoder: {reason}"))?;
        Ok(Self(decoder))
    }

    pub fn decode(&mut self, packet: &[u8], frame: &mut [f32; FRAME_SAMPLES]) -> Result<()> {
        ensure!(
            (2..=MAX_PACKET_BYTES).contains(&packet.len()),
            "invalid room Opus packet size"
        );
        let count = self
            .0
            .decode(packet, FRAME_SAMPLES, frame)
            .map_err(|reason| anyhow::anyhow!("decode room Opus frame: {reason}"))?;
        ensure!(count == FRAME_SAMPLES, "room Opus packet must span 10 ms");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_ten_millisecond_opus_packets() {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut packet = [0; MAX_PACKET_BYTES];
        let mut decoded = [0.0; FRAME_SAMPLES];
        assert!(decoder.decode(&[], &mut decoded).is_err());
        let mut input = [0.0; FRAME_SAMPLES];
        for (i, sample) in input.iter_mut().enumerate() {
            *sample = (std::f32::consts::TAU * i as f32 / 40.0).sin() * 0.45;
        }
        for _ in 0..8 {
            let size = encoder.encode(&input, &mut packet).unwrap();
            assert!((2..120).contains(&size));
            decoder.decode(&packet[..size], &mut decoded).unwrap();
        }
        let rms =
            (decoded.iter().map(|value| value * value).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        assert!((0.2..0.4).contains(&rms), "decoded RMS {rms}");
    }
}
