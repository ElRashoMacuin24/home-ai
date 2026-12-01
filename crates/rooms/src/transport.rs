use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use bytes::{Buf, Bytes, BytesMut};
use home_proto::{decode_prefix, encode_packet_into, Metadata, RoomId, MAX_FRAME_BYTES};
use rcgen::{generate_simple_self_signed, CertifiedKey};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::{
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
    ClientConfig, RootCertStore, ServerConfig,
};
#[cfg(any(windows, target_os = "linux"))]
use socket2::{SockRef, TcpKeepalive};
use subtle::ConstantTimeEq;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

const CERTIFICATE_NAME: &str = "home-ai.local";
const ALPN: &[u8] = b"home-ai/1";
const AUTH_MAGIC: &[u8; 4] = b"HAR1";
const TOKEN_BYTES: usize = 32;
const MAX_ROOM_NAME: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(any(windows, target_os = "linux"))]
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
#[cfg(any(windows, target_os = "linux"))]
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);
#[cfg(any(windows, target_os = "linux"))]
const KEEPALIVE_PROBES: u32 = 3;
type Token = [u8; TOKEN_BYTES];

fn configure_socket(tcp: &TcpStream) -> Result<()> {
    tcp.set_nodelay(true)?;
    // A sleeping room can have no application traffic until the next wake.
    // Detect a vanished peer before its idle connection can block reconnection.
    #[cfg(any(windows, target_os = "linux"))]
    SockRef::from(tcp)
        .set_tcp_keepalive(
            &TcpKeepalive::new()
                .with_time(KEEPALIVE_IDLE)
                .with_interval(KEEPALIVE_INTERVAL)
                .with_retries(KEEPALIVE_PROBES),
        )
        .context("configure room TCP keepalive")?;
    Ok(())
}

pub struct Packet {
    pub metadata: Metadata,
    pub opus: Bytes,
}

pub struct RoomLink {
    pub room: RoomId,
    pub reader: RoomReader,
    pub writer: RoomWriter,
}

impl RoomLink {
    fn new(room: RoomId, stream: TlsStream<TcpStream>) -> Self {
        let (reader, writer) = io::split(stream);
        Self {
            reader: RoomReader {
                room: room.clone(),
                stream: reader,
                buffer: BytesMut::with_capacity(MAX_FRAME_BYTES),
            },
            writer: RoomWriter {
                room: room.clone(),
                stream: writer,
                buffer: Vec::with_capacity(MAX_FRAME_BYTES),
                usable: true,
            },
            room,
        }
    }
}

pub struct RoomReader {
    room: RoomId,
    stream: io::ReadHalf<TlsStream<TcpStream>>,
    buffer: BytesMut,
}

impl RoomReader {
    /// Retains partial framing if this read is cancelled by a select branch.
    pub async fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some((frame, count)) = decode_prefix(&self.buffer)? {
                ensure!(
                    frame.metadata.address.room_id == self.room,
                    "frame room does not match the authenticated connection"
                );
                let opus_bytes = frame.opus.len();
                let metadata = frame.metadata;
                let opus = if opus_bytes == 0 {
                    self.buffer.advance(count);
                    Bytes::new()
                } else {
                    self.buffer
                        .split_to(count)
                        .freeze()
                        .slice(count - opus_bytes..)
                };
                return Ok(Some(Packet { metadata, opus }));
            }
            ensure!(
                self.buffer.len() < MAX_FRAME_BYTES,
                "room frame exceeds framing limit"
            );
            // Limit even a coalesced read to one maximum-sized frame of buffered bytes.
            let available = (MAX_FRAME_BYTES - self.buffer.len()) as u64;
            self.buffer.reserve(available as usize);
            if (&mut self.stream)
                .take(available)
                .read_buf(&mut self.buffer)
                .await?
                == 0
            {
                ensure!(self.buffer.is_empty(), "room disconnected during a frame");
                return Ok(None);
            }
        }
    }
}

pub struct RoomWriter {
    room: RoomId,
    stream: io::WriteHalf<TlsStream<TcpStream>>,
    buffer: Vec<u8>,
    usable: bool,
}

impl RoomWriter {
    /// A failed or cancelled write invalidates this writer. Reconnect to send more frames.
    pub async fn write(&mut self, metadata: &Metadata, opus: &[u8]) -> Result<()> {
        ensure!(self.usable, "room writer was interrupted during a frame");
        ensure!(
            metadata.address.room_id == self.room,
            "frame room does not match the authenticated connection"
        );
        self.buffer.clear();
        encode_packet_into(metadata, opus, &mut self.buffer)?;
        self.usable = false;
        timeout(IO_TIMEOUT, async {
            self.stream.write_all(&self.buffer).await?;
            self.stream.flush().await
        })
        .await
        .context("room write timed out")??;
        self.usable = true;
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.usable = false;
        timeout(IO_TIMEOUT, self.stream.shutdown())
            .await
            .context("room close timed out")??;
        Ok(())
    }
}

#[derive(Clone)]
pub struct ServerSecurity {
    acceptor: TlsAcceptor,
    tokens: Arc<HashMap<RoomId, Token>>,
}

impl ServerSecurity {
    pub fn load(
        certificate: &Path,
        key: &Path,
        rooms: impl IntoIterator<Item = (RoomId, PathBuf)>,
    ) -> Result<Self> {
        let certificate = load_certificate(certificate)?;
        let key = PrivatePkcs8KeyDer::from(
            fs::read(key).with_context(|| format!("read TLS key {}", key.display()))?,
        );
        let mut tls =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_no_client_auth()
                .with_single_cert(vec![certificate], key.into())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut tokens = HashMap::new();
        let mut unique_tokens = HashSet::new();
        for (room, path) in rooms {
            let token = load_token(&path)?;
            ensure!(unique_tokens.insert(token), "room tokens must be distinct");
            ensure!(
                tokens.insert(room, token).is_none(),
                "duplicate configured room"
            );
        }
        ensure!(
            !tokens.is_empty(),
            "at least one room credential is required"
        );
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(tls)),
            tokens: Arc::new(tokens),
        })
    }

    /// Authenticate independently of the socket accept loop so slow peers cannot hold it up.
    pub async fn accept(&self, tcp: TcpStream) -> Result<RoomLink> {
        timeout(IO_TIMEOUT, self.authenticate(tcp))
            .await
            .context("room authentication timed out")?
    }

    async fn authenticate(&self, tcp: TcpStream) -> Result<RoomLink> {
        configure_socket(&tcp)?;
        let mut stream = self
            .acceptor
            .accept(tcp)
            .await
            .context("room TLS handshake")?;
        ensure!(
            stream.get_ref().1.alpn_protocol() == Some(ALPN),
            "invalid room transport protocol"
        );
        let mut magic = [0; AUTH_MAGIC.len()];
        stream.read_exact(&mut magic).await?;
        ensure!(&magic == AUTH_MAGIC, "invalid room authentication version");
        let room_len = usize::from(stream.read_u8().await?);
        ensure!(
            (1..=MAX_ROOM_NAME).contains(&room_len),
            "invalid room identity"
        );
        let mut room_bytes = [0; MAX_ROOM_NAME];
        stream.read_exact(&mut room_bytes[..room_len]).await?;
        let room = RoomId::new(std::str::from_utf8(&room_bytes[..room_len])?)?;
        let mut supplied = [0; TOKEN_BYTES];
        stream.read_exact(&mut supplied).await?;
        let expected = self.tokens.get(&room).context("invalid room credentials")?;
        ensure!(
            bool::from(expected.ct_eq(&supplied)),
            "invalid room credentials"
        );
        stream.write_u8(1).await?;
        stream.flush().await?;
        Ok(RoomLink::new(room, stream.into()))
    }
}

/// Authenticate the core using the provisioned self-signed certificate and its fixed SAN.
pub async fn connect(
    address: SocketAddr,
    room: RoomId,
    certificate: &Path,
    token: &Path,
) -> Result<RoomLink> {
    let mut roots = RootCertStore::empty();
    roots.add(load_certificate(certificate)?)?;
    let mut tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let token = load_token(token)?;
    timeout(IO_TIMEOUT, async {
        let tcp = TcpStream::connect(address).await?;
        configure_socket(&tcp)?;
        let server_name = ServerName::try_from(CERTIFICATE_NAME)?;
        let mut stream = TlsConnector::from(Arc::new(tls))
            .connect(server_name, tcp)
            .await
            .context("verify the provisioned core certificate")?;
        ensure!(
            stream.get_ref().1.alpn_protocol() == Some(ALPN),
            "invalid room transport protocol"
        );
        let room_bytes = room.as_str().as_bytes();
        let mut auth = Vec::with_capacity(AUTH_MAGIC.len() + 1 + room_bytes.len() + TOKEN_BYTES);
        auth.extend_from_slice(AUTH_MAGIC);
        auth.push(u8::try_from(room_bytes.len())?);
        auth.extend_from_slice(room_bytes);
        auth.extend_from_slice(&token);
        stream.write_all(&auth).await?;
        stream.flush().await?;
        ensure!(
            stream
                .read_u8()
                .await
                .context("room credential was rejected")?
                == 1,
            "room credential was rejected"
        );
        Ok(RoomLink::new(room, stream.into()))
    })
    .await
    .context("room connection timed out")?
}

/// Make a fresh credential directory. Only the certificate and the matching token go to each room.
pub fn provision(directory: &Path, rooms: &[RoomId]) -> Result<()> {
    ensure!(!rooms.is_empty(), "provide at least one room identifier");
    ensure!(
        rooms
            .iter()
            .map(|room| room.as_str().to_ascii_lowercase())
            .collect::<HashSet<_>>()
            .len()
            == rooms.len(),
        "room identifiers must be unique regardless of case"
    );
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![CERTIFICATE_NAME.to_owned()])?;
    let rng = SystemRandom::new();
    let mut tokens = vec![[0; TOKEN_BYTES]; rooms.len()];
    for token in &mut tokens {
        rng.fill(token)
            .map_err(|_| anyhow::anyhow!("room token RNG failed"))?;
    }
    if let Some(parent) = directory
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(directory).with_context(|| {
        format!(
            "create a new room credential directory {}",
            directory.display()
        )
    })?;
    write_new(&directory.join("server-cert.der"), cert.der())?;
    write_new(
        &directory.join("server-key.der"),
        &signing_key.serialize_der(),
    )?;
    for (room, token) in rooms.iter().zip(tokens) {
        write_new(&directory.join(format!("{room}.token")), &token)?;
    }
    Ok(())
}

fn load_certificate(path: &Path) -> Result<CertificateDer<'static>> {
    Ok(CertificateDer::from(fs::read(path).with_context(|| {
        format!("read TLS certificate {}", path.display())
    })?))
}

fn load_token(path: &Path) -> Result<Token> {
    let bytes =
        fs::read(path).with_context(|| format!("read room credential {}", path.display()))?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("room credential must be {TOKEN_BYTES} bytes"))
}

fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("create credential file {}", path.display()))?;
    file.write_all(data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use home_proto::{Address, Control, Message};
    use tokio::net::TcpListener;

    fn state(room: RoomId) -> Metadata {
        Metadata {
            address: Address {
                room_id: room,
                session_id: None,
                turn_id: None,
            },
            message: Message::Control(Control::Presence {
                occupied: true,
                confidence: 225,
            }),
        }
    }

    #[tokio::test]
    async fn tls_frames_survive_cancelled_read_and_enforce_room_address() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("rooms");
        let room = RoomId::new("kitchen").unwrap();
        provision(&directory, std::slice::from_ref(&room)).unwrap();
        let cert = directory.join("server-cert.der");
        let token = directory.join("kitchen.token");
        let security = ServerSecurity::load(
            &cert,
            &directory.join("server-key.der"),
            [(room.clone(), token.clone())],
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(connect(address, room.clone(), &cert, &token), async {
            security.accept(listener.accept().await.unwrap().0).await
        },);
        let mut client = client.unwrap();
        let mut server = server.unwrap();
        assert_eq!(server.room, room);
        let message = state(room);
        let mut serialized = Vec::new();
        encode_packet_into(&message, &[], &mut serialized).unwrap();
        client
            .writer
            .stream
            .write_all(&serialized[..15])
            .await
            .unwrap();
        client.writer.stream.flush().await.unwrap();
        assert!(timeout(Duration::from_millis(15), server.reader.read())
            .await
            .is_err());
        client
            .writer
            .stream
            .write_all(&serialized[15..])
            .await
            .unwrap();
        client.writer.stream.flush().await.unwrap();
        assert_eq!(
            server.reader.read().await.unwrap().unwrap().metadata,
            message
        );

        let wrong = state(RoomId::new("hall").unwrap());
        assert!(server.writer.write(&wrong, &[]).await.is_err());
        server.writer.write(&message, &[]).await.unwrap();
        assert_eq!(
            client.reader.read().await.unwrap().unwrap().metadata,
            message
        );
        client.writer.shutdown().await.unwrap();
        assert!(server.reader.read().await.unwrap().is_none());

        #[cfg(any(windows, target_os = "linux"))]
        for link in [client, server] {
            let tls = link.reader.stream.unsplit(link.writer.stream);
            let socket = SockRef::from(tls.get_ref().0);
            assert!(socket.keepalive().unwrap());
            assert_eq!(socket.tcp_keepalive_retries().unwrap(), KEEPALIVE_PROBES);
            #[cfg(target_os = "linux")]
            {
                assert_eq!(socket.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
                assert_eq!(socket.tcp_keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
            }
        }
    }

    #[tokio::test]
    async fn wrong_core_certificate_or_room_token_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("rooms");
        let unrelated = temp.path().join("unrelated");
        let room = RoomId::new("kitchen").unwrap();
        let second = RoomId::new("office").unwrap();
        provision(&directory, &[room.clone(), second]).unwrap();
        assert!(provision(&directory, std::slice::from_ref(&room)).is_err());
        provision(&unrelated, std::slice::from_ref(&room)).unwrap();
        let cert = directory.join("server-cert.der");
        let correct_token = directory.join("kitchen.token");
        let security = ServerSecurity::load(
            &cert,
            &directory.join("server-key.der"),
            [(room.clone(), correct_token.clone())],
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        for (client_cert, client_token) in [
            (unrelated.join("server-cert.der"), correct_token),
            (cert, directory.join("office.token")),
        ] {
            let (client, server) = tokio::join!(
                connect(address, room.clone(), &client_cert, &client_token),
                async { security.accept(listener.accept().await.unwrap().0).await },
            );
            assert!(client.is_err());
            assert!(server.is_err());
        }
    }
}
