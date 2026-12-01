use crate::TtsError;

pub(crate) const INIT: u8 = 1;
pub(crate) const READY: u8 = 2;
pub(crate) const SPEAK: u8 = 3;
pub(crate) const CANCEL: u8 = 4;
pub(crate) const PCM: u8 = 5;
pub(crate) const DONE: u8 = 6;
pub(crate) const FAILURE: u8 = 7;
pub(crate) const HEADER_SIZE: usize = 13;
pub(crate) const MAX_PAYLOAD: usize = 16_384;
pub(crate) const MAX_TEXT: usize = 4_096;
pub(crate) const FRAME_SAMPLES: usize = 480;

pub(crate) struct Header {
    pub(crate) kind: u8,
    pub(crate) len: usize,
    pub(crate) id: u64,
}

impl Header {
    pub(crate) fn decode(bytes: [u8; HEADER_SIZE]) -> Result<Self, TtsError> {
        let kind = bytes[0];
        let len = u32::from_le_bytes(bytes[1..5].try_into().expect("four bytes")) as usize;
        let id = u64::from_le_bytes(bytes[5..13].try_into().expect("eight bytes"));
        if !matches!(kind, INIT..=FAILURE) || len > MAX_PAYLOAD {
            return Err(TtsError::Protocol("invalid frame type or size"));
        }
        Ok(Self { kind, len, id })
    }

    pub(crate) fn encode(kind: u8, id: u64, len: usize) -> Result<[u8; HEADER_SIZE], TtsError> {
        if len > MAX_PAYLOAD {
            return Err(TtsError::Protocol("frame exceeds size limit"));
        }
        let mut bytes = [0; HEADER_SIZE];
        bytes[0] = kind;
        bytes[1..5].copy_from_slice(&(len as u32).to_le_bytes());
        bytes[5..13].copy_from_slice(&id.to_le_bytes());
        Ok(bytes)
    }
}
