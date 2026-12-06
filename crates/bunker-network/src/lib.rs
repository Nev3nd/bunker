use std::{
    collections::{BTreeMap, BTreeSet},
    future::pending,
    io::BufReader,
    net::IpAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bunker_core::{
    ClientMessage, Invitation, MAX_FRAME, MediaControl, Member, RoomError, ServerMessage,
    valid_token,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
mod mesh;
mod peer;
use mesh::{Event, Link, Transport};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const IO_TIMEOUT: Duration = Duration::from_secs(6);

pub struct Options {
    pub server: Url,
    pub trusted_ca: Option<PathBuf>,
    pub stun: Option<String>,
    /// turn:host:port with long-term credentials.
    pub turn: Option<(String, String, String)>,
    /// Force a relay when verifying TURN independently of direct connectivity.
    pub relay_only: bool,
    pub hello: ClientMessage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Unknown,
    Direct,
    Relayed,
}

#[derive(Clone, Copy, Default)]
pub struct SdpCount {
    pub sent: u32,
    pub recv: u32,
}

#[derive(Clone, Default)]
pub struct IceInfo {
    pub connection: String,
    pub local: Vec<String>,
    pub remote: Vec<String>,
    pub pairs: Vec<String>,
}

#[derive(Clone, Default)]
pub struct PeerStats {
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_percent: Option<f64>,
    pub ice: IceInfo,
}

pub struct Packet {
    pub peer: u64,
    pub sequence: u16,
    pub data: Bytes,
}

/// One reassembled H264 access unit in Annex-B form.
pub struct VideoPacket {
    pub peer: u64,
    pub data: Bytes,
}

#[derive(Default, Clone)]
pub struct Status {
    pub link: Option<String>,
    pub members: Vec<Member>,
    pub own_id: Option<u64>,
    pub routes: BTreeMap<u64, Route>,
    pub failed: BTreeSet<u64>,
    pub peer_errors: BTreeMap<u64, String>,
    pub sdp: BTreeMap<u64, SdpCount>,
    pub stats: BTreeMap<u64, PeerStats>,
    /// Peers that announced an active screen share.
    pub sharing: BTreeSet<u64>,
    /// Peers subscribed to our own screen share.
    pub watchers: BTreeSet<u64>,
    pub signaling_lost: bool,
    pub error: Option<String>,
}

pub struct Session {
    pub status: watch::Receiver<Status>,
    pub transmit: mpsc::Sender<Bytes>,
    pub received: mpsc::Receiver<Packet>,
    pub video: mpsc::Sender<Bytes>,
    pub video_received: mpsc::Receiver<VideoPacket>,
    pub system: mpsc::Sender<Bytes>,
    pub system_received: mpsc::Receiver<Packet>,
    video_dropped: Arc<AtomicBool>,
    control: mpsc::Sender<ClientMessage>,
    stop: CancellationToken,
}

/// Cloneable handle for room controls while the call thread owns the receivers.
#[derive(Clone)]
pub struct Control {
    pub status: watch::Receiver<Status>,
    pub transmit: mpsc::Sender<Bytes>,
    pub video: mpsc::Sender<Bytes>,
    pub system: mpsc::Sender<Bytes>,
    video_dropped: Arc<AtomicBool>,
    control: mpsc::Sender<ClientMessage>,
}

impl Control {
    pub fn take_video_drop(&self) -> bool {
        self.video_dropped.swap(false, Relaxed)
    }

    pub fn share(&self, sharing: bool) {
        let _ = self.control.try_send(ClientMessage::Media {
            to: 0,
            control: MediaControl::Sharing(sharing),
        });
    }

    pub fn watch(&self, peer: u64, subscribe: bool) {
        let _ = self.control.try_send(ClientMessage::Media {
            to: peer,
            control: if subscribe {
                MediaControl::Subscribe
            } else {
                MediaControl::Unsubscribe
            },
        });
    }
}

impl Session {
    pub fn control(&self) -> Control {
        Control {
            status: self.status.clone(),
            transmit: self.transmit.clone(),
            video: self.video.clone(),
            system: self.system.clone(),
            video_dropped: self.video_dropped.clone(),
            control: self.control.clone(),
        }
    }
}

impl Session {
    pub fn spawn(options: Options, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let (status_tx, status) = watch::channel(Status::default());
        let (transmit, input) = mpsc::channel(3);
        let (output, received) = mpsc::channel(32);
        let (video, video_input) = mpsc::channel(3);
        let (video_output, video_received) = mpsc::channel(8);
        let video_dropped = Arc::new(AtomicBool::new(false));
        let dropped = video_dropped.clone();
        let (system, system_input) = mpsc::channel(3);
        let (system_output, system_received) = mpsc::channel(32);
        let (control, controls) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut session = Runner {
                status: status_tx,
                wake,
                input,
                output,
                video_input,
                video_output,
                video_dropped: dropped,
                system_input,
                system_output,
                controls,
                peers: BTreeMap::new(),
                socket: None,
            };
            let result = tokio::select! {
                result = session.run(options) => result,
                _ = cancel.cancelled() => Ok(()),
            };
            session.update(|status| {
                status.routes.clear();
                status.stats.clear();
                status.peer_errors.clear();
                status.sdp.clear();
                status.sharing.clear();
                status.watchers.clear();
                status.error = result.err().map(|error| format!("{error:#}"));
            });
            session.peers.clear();
            if let Some(mut socket) = session.socket {
                let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
            }
        });
        Self {
            status,
            transmit,
            received,
            video,
            video_received,
            video_dropped,
            system,
            system_received,
            control,
            stop,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Runner<W> {
    status: watch::Sender<Status>,
    wake: W,
    input: mpsc::Receiver<Bytes>,
    output: mpsc::Sender<Packet>,
    video_input: mpsc::Receiver<Bytes>,
    video_output: mpsc::Sender<VideoPacket>,
    video_dropped: Arc<AtomicBool>,
    system_input: mpsc::Receiver<Bytes>,
    system_output: mpsc::Sender<Packet>,
    controls: mpsc::Receiver<ClientMessage>,
    peers: BTreeMap<u64, Link>,
    socket: Option<Socket>,
}

impl<W: Fn()> Runner<W> {
    fn update(&self, update: impl FnOnce(&mut Status)) {
        self.status.send_modify(update);
        (self.wake)();
    }

    async fn run(&mut self, options: Options) -> Result<()> {
        self.socket = Some(connect(&options).await?);
        write(self.socket.as_mut().unwrap(), options.hello).await?;
        let deadline = tokio::time::sleep(IO_TIMEOUT);
        tokio::pin!(deadline);
        let loopback = match options.server.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
            Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        let (events, mut peer_events) = mpsc::channel(32);
        let transport = Transport {
            loopback: loopback && !options.relay_only,
            relay_only: options.relay_only,
            stun: options.stun,
            turn: options.turn,
            audio: self.output.clone(),
            video: self.video_output.clone(),
            system: self.system_output.clone(),
            events,
        };
        let mut id = None;
        let mut last_signal = tokio::time::Instant::now();
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                message = read(&mut self.socket) => {
                    let Some(message) = message else {
                        self.lose_signaling()?;
                        continue;
                    };
                    last_signal = tokio::time::Instant::now();
                    match message? {
                        Some(ServerMessage::Joined { id: member_id, token }) if id.is_none() && valid_token(&token) => {
                            id = Some(member_id);
                            let link = Invitation { server: options.server.clone(), token }.link();
                            self.update(|status| {
                                status.link = Some(link);
                                status.own_id = Some(member_id);
                            });
                        }
                        Some(ServerMessage::Roster { members }) => self.roster(members, id.context("Unexpected roster")?, &transport)?,
                        Some(ServerMessage::Signal { from, description }) if description.valid_size() => {
                            self.update(|status| { status.sdp.entry(from).or_default().recv += 1; });
                            if let Some(peer) = self.peers.get(&from) {
                                let _ = peer.signal.try_send(description);
                            }
                        }
                        Some(ServerMessage::Media { from, control }) => self.update(|status| match control {
                            MediaControl::Sharing(active) => {
                                if active { status.sharing.insert(from); } else { status.sharing.remove(&from); }
                            }
                            MediaControl::Subscribe => { status.watchers.insert(from); }
                            MediaControl::Unsubscribe => { status.watchers.remove(&from); }
                        }),
                        Some(ServerMessage::Error { code }) => bail!("{}", match code {
                            RoomError::Invalid => "The server rejected the request",
                            RoomError::Missing => "The invitation expired or the room is unknown",
                            RoomError::Full => "The room is full",
                            RoomError::Busy | RoomError::RateLimited => "The server is busy. Try again shortly",
                        }),
                        None => {}
                        _ => bail!("Unexpected signaling message"),
                    }
                }
                Some(event) = peer_events.recv() => match event {
                    Event::Signal(to, description) if self.peers.contains_key(&to) => {
                        if let Some(socket) = self.socket.as_mut()
                            && write(socket, ClientMessage::Signal { to, description }).await.is_err()
                        {
                            self.lose_signaling()?;
                        }
                        self.update(|status| { status.sdp.entry(to).or_default().sent += 1; });
                    }
                    Event::Route(peer, route) if self.peers.contains_key(&peer) => self.update(|status| {
                        if let Some(route) = route { status.routes.insert(peer, route); }
                        else { status.routes.remove(&peer); }
                    }),
                    Event::Stats(peer, stats) if self.peers.contains_key(&peer) => self.update(|status| { status.stats.insert(peer, stats); }),
                    Event::Failed(peer, reason) if self.peers.contains_key(&peer) => self.update(|status| {
                        status.routes.remove(&peer);
                        status.failed.insert(peer);
                        status.peer_errors.insert(peer, reason);
                    }),
                    _ => {}
                },
                Some(data) = self.input.recv() => {
                    let status = self.status.borrow();
                    for id in status.routes.keys() {
                        if let Some(peer) = self.peers.get(id) {
                            let _ = peer.audio.try_send(data.clone());
                        }
                    }
                }
                Some(data) = self.video_input.recv() => {
                    let status = self.status.borrow();
                    for id in &status.watchers {
                        if let Some(peer) = self.peers.get(id)
                            && let Err(mpsc::error::TrySendError::Full(_)) = peer.video.try_send(data.clone())
                        {
                            self.video_dropped.store(true, Relaxed);
                        }
                    }
                }
                Some(data) = self.system_input.recv() => {
                    let status = self.status.borrow();
                    for id in &status.watchers {
                        if let Some(peer) = self.peers.get(id) {
                            let _ = peer.system.try_send(data.clone());
                        }
                    }
                }
                Some(message) = self.controls.recv() => {
                    if let Some(socket) = self.socket.as_mut()
                        && write(socket, message).await.is_err()
                    {
                        self.lose_signaling()?;
                    }
                }
                _ = &mut deadline, if id.is_none() => bail!("Signaling did not confirm room entry"),
                _ = timer.tick() => {
                    if self.socket.is_some() && last_signal.elapsed() >= Duration::from_secs(35) {
                        self.lose_signaling()?;
                    }
                }
            }
        }
    }

    fn roster(&mut self, members: Vec<Member>, own: u64, transport: &Transport) -> Result<()> {
        let ids: BTreeSet<_> = members.iter().map(|member| member.id).collect();
        ensure!(
            ids.len() == members.len()
                && members.len() <= bunker_core::ROOM_CAPACITY
                && ids.contains(&own)
                && members.iter().all(|member| member.profile.is_valid()),
            "Invalid roster"
        );
        self.peers.retain(|id, _| ids.contains(id));
        for id in ids.iter().copied().filter(|id| *id != own) {
            self.peers
                .entry(id)
                .or_insert_with(|| Link::spawn(id, own < id, transport.clone()));
        }
        self.update(|status| {
            status.members = members;
            status.routes.retain(|id, _| ids.contains(id));
            status.stats.retain(|id, _| ids.contains(id));
            status.failed.retain(|id| ids.contains(id));
            status.peer_errors.retain(|id, _| ids.contains(id));
            status.sdp.retain(|id, _| ids.contains(id));
            status.sharing.retain(|id| ids.contains(id));
            status.watchers.retain(|id| ids.contains(id));
        });
        Ok(())
    }

    fn lose_signaling(&mut self) -> Result<()> {
        ensure!(
            !self.status.borrow().routes.is_empty(),
            "Signaling connection closed"
        );
        self.socket = None;
        self.update(|status| status.signaling_lost = true);
        Ok(())
    }
}

async fn connect(options: &Options) -> Result<Socket> {
    bunker_core::server_url(options.server.as_str())?;
    let mut roots = RootCertStore::empty();
    if let Some(path) = &options.trusted_ca {
        let mut file = BufReader::new(
            std::fs::File::open(path).context("Could not read the trusted CA file")?,
        );
        let (loaded, rejected) = roots.add_parsable_certificates(
            rustls_pemfile::certs(&mut file).collect::<std::io::Result<Vec<_>>>()?,
        );
        ensure!(loaded != 0 && rejected == 0, "Invalid trusted CA file");
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    // Keep the TLS provider explicit when the optional SDK also enables other providers.
    #[allow(deprecated)]
    let tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let config = WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(4096)
        .max_write_buffer_size(MAX_FRAME * 2)
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let (socket, _) = timeout(
        IO_TIMEOUT,
        connect_async_tls_with_config(
            options.server.as_str(),
            Some(config),
            true,
            Some(Connector::Rustls(Arc::new(tls))),
        ),
    )
    .await
    .context("Signaling TLS connection timed out")?
    .context("Could not connect to signaling over WSS")?;
    Ok(socket)
}

async fn write(socket: &mut Socket, message: ClientMessage) -> Result<()> {
    timeout(
        IO_TIMEOUT,
        socket.send(Message::Text(serde_json::to_string(&message)?.into())),
    )
    .await??;
    Ok(())
}

async fn read(socket: &mut Option<Socket>) -> Option<Result<Option<ServerMessage>>> {
    let Some(socket) = socket else {
        return pending().await;
    };
    match socket.next().await {
        Some(Ok(Message::Text(text))) => Some(
            serde_json::from_str(&text)
                .map(Some)
                .context("Invalid signaling message"),
        ),
        Some(Ok(Message::Ping(_))) => Some(
            timeout(IO_TIMEOUT, socket.flush())
                .await
                .context("Signaling pong timed out")
                .and_then(|result| Ok(result.map(|_| None)?)),
        ),
        Some(Ok(Message::Close(_)) | Err(_)) | None => None,
        Some(Ok(_)) => Some(Ok(None)),
    }
}

#[cfg(all(test, feature = "livekit-probe"))]
mod livekit_probe;
