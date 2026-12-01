//! Transport-independent room message framing. The fixed header contains magic
//! bytes, a little-endian version, body length, and metadata length. The body
//! is UTF-8 JSON metadata followed by the original Opus packet for audio.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAGIC: &[u8; 2] = b"HA";
const HEADER_BYTES: usize = 10;
const MAX_METADATA_BYTES: usize = 2048;
const MAX_ID_BYTES: usize = 64;

pub const VERSION: u16 = 1;
pub const MAX_OPUS_PACKET_BYTES: usize = 4096;
pub const MAX_FRAME_BYTES: usize = HEADER_BYTES + MAX_METADATA_BYTES + MAX_OPUS_PACKET_BYTES;
/// The wire sample clock follows RFC 7587 §4.1 across encoder sample rates.
pub const AUDIO_CLOCK_HZ: u32 = 48_000;

#[derive(Debug, Error)]
#[error(
    "identifier must contain 1 to {MAX_ID_BYTES} ASCII letters, digits, hyphens or underscores"
)]
pub struct IdError;

macro_rules! identifier {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                Self::try_from(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if value.is_empty()
                    || value.len() > MAX_ID_BYTES
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                {
                    return Err(IdError);
                }
                Ok(Self(value))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

identifier!(RoomId);
identifier!(SessionId);
identifier!(TurnId);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub room_id: RoomId,
    pub session_id: Option<SessionId>,
    pub turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStream {
    Capture,
    Playback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTiming {
    pub stream: AudioStream,
    pub sequence: u64,
    /// Sample index relative to the start of this stream at [`AUDIO_CLOCK_HZ`].
    pub first_sample: u64,
    /// Number of samples per channel at [`AUDIO_CLOCK_HZ`].
    pub sample_count: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Control {
    Hello,
    WakeDetected {
        capture_sample: u64,
        level: u8,
        /// VAD onset for the segment containing the wake, on the same clock.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speech_sample: Option<u64>,
    },
    WakeAccepted,
    WakeRejected,
    Sleep,
    SpeechStarted {
        capture_sample: u64,
    },
    SpeechEnded {
        capture_sample: u64,
    },
    BargeIn {
        capture_sample: u64,
    },
    PlaybackStarted,
    PlaybackEnded,
    StopPlayback,
    /// Total samples actually played for the addressed turn at [`AUDIO_CLOCK_HZ`].
    PlaybackProgress {
        played_samples: u64,
    },
    /// Occupancy observation for the addressed room. Confidence ranges from 0 to 255.
    Presence {
        occupied: bool,
        confidence: u8,
    },
    Handoff {
        destination: RoomId,
    },
    /// Confirms the source room discarded pending playback for this transfer.
    HandoffReady,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaceState {
    Idle,
    Attentive,
    Listening,
    Thinking,
    Speaking,
    Alert,
    Sleeping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateUpdate {
    pub face: FaceState,
    /// Quantized speech amplitude from 0 to 255.
    pub speech_level: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Message {
    Audio(AudioTiming),
    Control(Control),
    State(StateUpdate),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub address: Address,
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame<'a> {
    pub metadata: Metadata,
    /// A single encoded Opus packet for audio messages. Empty for other messages.
    pub opus: &'a [u8],
}

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("invalid frame magic")]
    InvalidMagic,
    #[error("unsupported frame version {0}")]
    UnsupportedVersion(u16),
    #[error("invalid frame length")]
    InvalidLength,
    #[error("invalid frame metadata: {0}")]
    Metadata(#[from] serde_json::Error),
    #[error("audio frame must contain one bounded Opus packet")]
    InvalidOpusLength,
    #[error("invalid Opus sample range")]
    InvalidSampleRange,
    #[error("only audio frames can carry an Opus packet")]
    UnexpectedAudio,
}

/// Appends a complete frame to a reusable buffer. On failure the buffer is unchanged.
pub fn encode_into(frame: &Frame<'_>, output: &mut Vec<u8>) -> Result<(), CodecError> {
    encode_packet_into(&frame.metadata, frame.opus, output)
}

/// Appends a complete frame using an existing address and packet without cloning either.
pub fn encode_packet_into(
    metadata: &Metadata,
    opus: &[u8],
    output: &mut Vec<u8>,
) -> Result<(), CodecError> {
    validate_payload(&metadata.message, opus)?;
    let start = output.len();
    output.resize(start + HEADER_BYTES, 0);
    if let Err(error) = serde_json::to_writer(&mut *output, metadata) {
        output.truncate(start);
        return Err(error.into());
    }

    let metadata_len = output.len() - start - HEADER_BYTES;
    if metadata_len > MAX_METADATA_BYTES {
        output.truncate(start);
        return Err(CodecError::InvalidLength);
    }

    let body_len = metadata_len + opus.len();
    let header = &mut output[start..start + HEADER_BYTES];
    header[..2].copy_from_slice(MAGIC);
    header[2..4].copy_from_slice(&VERSION.to_le_bytes());
    header[4..8].copy_from_slice(&(body_len as u32).to_le_bytes());
    header[8..10].copy_from_slice(&(metadata_len as u16).to_le_bytes());
    output.extend_from_slice(opus);
    Ok(())
}

/// Reads the first complete frame and its consumed byte count, or returns `None`
/// for incomplete input. The Opus packet borrows the input buffer.
pub fn decode_prefix(input: &[u8]) -> Result<Option<(Frame<'_>, usize)>, CodecError> {
    let Some((header, rest)) = input.split_first_chunk::<HEADER_BYTES>() else {
        return Ok(None);
    };
    if &header[..2] != MAGIC {
        return Err(CodecError::InvalidMagic);
    }
    let version = u16::from_le_bytes([header[2], header[3]]);
    if version != VERSION {
        return Err(CodecError::UnsupportedVersion(version));
    }
    let body_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let metadata_len = u16::from_le_bytes([header[8], header[9]]) as usize;
    if metadata_len == 0
        || metadata_len > MAX_METADATA_BYTES
        || body_len < metadata_len
        || body_len - metadata_len > MAX_OPUS_PACKET_BYTES
    {
        return Err(CodecError::InvalidLength);
    }

    let Some(body) = rest.get(..body_len) else {
        return Ok(None);
    };
    let (metadata, opus) = body.split_at(metadata_len);
    let metadata: Metadata = serde_json::from_slice(metadata)?;
    validate_payload(&metadata.message, opus)?;
    Ok(Some((Frame { metadata, opus }, HEADER_BYTES + body_len)))
}

fn validate_payload(message: &Message, opus: &[u8]) -> Result<(), CodecError> {
    match message {
        Message::Audio(timing) => {
            if opus.is_empty() || opus.len() > MAX_OPUS_PACKET_BYTES {
                return Err(CodecError::InvalidOpusLength);
            }
            // RFC 6716 §2.1.4. Packet contents are interpreted by the Opus decoder.
            if !(120..=5760).contains(&timing.sample_count)
                || !timing.sample_count.is_multiple_of(120)
                || timing
                    .first_sample
                    .checked_add(u64::from(timing.sample_count))
                    .is_none()
            {
                return Err(CodecError::InvalidSampleRange);
            }
        }
        _ if !opus.is_empty() => return Err(CodecError::UnexpectedAudio),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(message: Message, opus: &[u8]) -> Frame<'_> {
        Frame {
            metadata: Metadata {
                address: Address {
                    room_id: RoomId::new("room-1").unwrap(),
                    session_id: Some(SessionId::new("session-1").unwrap()),
                    turn_id: Some(TurnId::new("turn-1").unwrap()),
                },
                message,
            },
            opus,
        }
    }

    #[test]
    fn frames_round_trip_and_borrow_binary_audio() {
        let hello = frame(Message::Control(Control::Hello), &[]);
        let packet = [0xf8, 0xff, 0xfe];
        let audio = frame(
            Message::Audio(AudioTiming {
                stream: AudioStream::Capture,
                sequence: 10,
                first_sample: 9600,
                sample_count: 960,
            }),
            &packet,
        );
        let state = frame(
            Message::State(StateUpdate {
                face: FaceState::Listening,
                speech_level: 0,
            }),
            &[],
        );
        let mut bytes = Vec::with_capacity(MAX_FRAME_BYTES);
        encode_into(&hello, &mut bytes).unwrap();
        encode_into(&audio, &mut bytes).unwrap();
        encode_into(&state, &mut bytes).unwrap();

        let (decoded, first_size) = decode_prefix(&bytes).unwrap().unwrap();
        assert_eq!(decoded, hello);
        for split in 0..first_size {
            assert!(decode_prefix(&bytes[..split]).unwrap().is_none());
        }
        let (decoded, second_size) = decode_prefix(&bytes[first_size..]).unwrap().unwrap();
        assert_eq!(decoded, audio);
        assert_eq!(
            decoded.opus.as_ptr(),
            bytes[first_size + second_size - packet.len()..].as_ptr(),
        );
        let (decoded, third_size) = decode_prefix(&bytes[first_size + second_size..])
            .unwrap()
            .unwrap();
        assert_eq!(decoded, state);
        assert_eq!(first_size + second_size + third_size, bytes.len());
    }

    #[test]
    fn rejects_unsupported_versions_and_unbounded_lengths_from_header() {
        let mut bytes = Vec::new();
        encode_into(&frame(Message::Control(Control::Hello), &[]), &mut bytes).unwrap();
        bytes[2..4].copy_from_slice(&2_u16.to_le_bytes());
        assert!(matches!(
            decode_prefix(&bytes[..HEADER_BYTES]),
            Err(CodecError::UnsupportedVersion(2))
        ));
        bytes[2..4].copy_from_slice(&VERSION.to_le_bytes());
        bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode_prefix(&bytes[..HEADER_BYTES]),
            Err(CodecError::InvalidLength)
        ));
    }

    #[test]
    fn validates_ids_and_payload_relationships() {
        assert!(RoomId::new("home/room").is_err());
        assert!(TurnId::new("a".repeat(MAX_ID_BYTES + 1)).is_err());
        assert!(serde_json::from_str::<TurnId>(r#""illegal id""#).is_err());
        let mut bytes = vec![1, 2, 3];
        assert!(matches!(
            encode_into(&frame(Message::Control(Control::Hello), &[4]), &mut bytes),
            Err(CodecError::UnexpectedAudio)
        ));
        assert_eq!(bytes, [1, 2, 3]);
    }
}
