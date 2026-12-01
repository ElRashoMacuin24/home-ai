use anyhow::{ensure, Context, Result};
use home_proto::{
    Address, AudioStream, AudioTiming, Control, Message, Metadata, RoomId, SessionId, TurnId,
};
use home_rooms::{Encoder, Packet, MAX_PACKET_BYTES, WIRE_SAMPLES};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{audio::Pcm, ConnectArgs};

// The capture loop hands off bounded PCM blocks instead of running a burst of
// Opus encodes itself when a wake sends its buffered audio.
struct Outgoing {
    metadata: Metadata,
    pcm: Option<Pcm>,
}

pub struct Wire {
    room: RoomId,
    sequence: u64,
    outgoing: mpsc::Sender<Outgoing>,
    incoming: mpsc::Receiver<Result<Packet>>,
    receive: JoinHandle<()>,
    transmit: JoinHandle<Result<()>>,
}

impl Wire {
    pub async fn connect(args: &ConnectArgs) -> Result<Self> {
        let room = RoomId::new(&args.room)?;
        let link = home_rooms::connect(args.core, room.clone(), &args.cert, &args.token).await?;
        let mut encoder = Encoder::new()?;
        let (outgoing, mut next) = mpsc::channel::<Outgoing>(256);
        let (packets, incoming) = mpsc::channel(96);
        let mut reader = link.reader;
        let receive = tokio::spawn(async move {
            loop {
                let packet = match reader.read().await {
                    Ok(Some(packet)) => Ok(packet),
                    Ok(None) => break,
                    Err(error) => {
                        let _ = packets.send(Err(error)).await;
                        break;
                    }
                };
                if packets.send(packet).await.is_err() {
                    break;
                }
            }
        });
        let mut writer = link.writer;
        let transmit = tokio::spawn(async move {
            let mut encoded = [0; MAX_PACKET_BYTES];
            let mut batch_size = 0;
            while let Some(packet) = next.recv().await {
                let count = match packet.pcm {
                    Some(pcm) => encoder.encode(&pcm, &mut encoded)?,
                    None => 0,
                };
                writer.write(&packet.metadata, &encoded[..count]).await?;
                batch_size += 1;
                if batch_size == 8 {
                    // A write to an uncongested socket may complete immediately.
                    // Don't make local capture wait for the whole pre-roll burst.
                    tokio::task::yield_now().await;
                    batch_size = 0;
                }
            }
            Ok(())
        });
        Ok(Self {
            room,
            sequence: 0,
            outgoing,
            incoming,
            receive,
            transmit,
        })
    }

    pub fn room(&self) -> &RoomId {
        &self.room
    }

    pub fn next(&mut self) -> Result<Option<Packet>> {
        ensure!(!self.transmit.is_finished(), "room send writer stopped");
        match self.incoming.try_recv() {
            Ok(packet) => {
                let packet = packet?;
                ensure!(
                    packet.metadata.address.room_id == self.room,
                    "wrong room on core packet"
                );
                Ok(Some(packet))
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => anyhow::bail!("core connection closed"),
        }
    }

    pub fn capture(
        &mut self,
        pcm: &Pcm,
        first_sample: u64,
        session: Option<&SessionId>,
    ) -> Result<()> {
        let timing = AudioTiming {
            stream: AudioStream::Capture,
            sequence: self.sequence,
            first_sample,
            sample_count: WIRE_SAMPLES,
        };
        self.sequence = self.sequence.wrapping_add(1);
        self.send(session, None, Message::Audio(timing), Some(*pcm))
    }

    pub fn control(
        &self,
        control: Control,
        session: Option<&SessionId>,
        turn: Option<&TurnId>,
    ) -> Result<()> {
        self.send(session, turn, Message::Control(control), None)
    }

    fn send(
        &self,
        session: Option<&SessionId>,
        turn: Option<&TurnId>,
        message: Message,
        pcm: Option<Pcm>,
    ) -> Result<()> {
        self.outgoing
            .try_send(Outgoing {
                metadata: Metadata {
                    address: Address {
                        room_id: self.room.clone(),
                        session_id: session.cloned(),
                        turn_id: turn.cloned(),
                    },
                    message,
                },
                pcm,
            })
            .context("room send queue is full or the core connection closed")
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.receive.abort();
        self.transmit.abort();
    }
}
