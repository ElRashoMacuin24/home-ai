//! Authenticated room links, 10 ms Opus packets, and room/session ownership.

mod arbitration;
mod opus;
mod transport;

pub use arbitration::{Arbiter, Assignment, Handoff, Presence, WakeCandidate, WakeDecision};
pub use opus::{Decoder, Encoder, FRAME_SAMPLES, MAX_PACKET_BYTES, WIRE_SAMPLES};
pub use transport::{connect, provision, Packet, RoomLink, RoomReader, RoomWriter, ServerSecurity};
