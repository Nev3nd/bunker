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
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use bunker_core::{
    ChatContent, ChatHistory, ChatReject, ClientMessage, Invitation, MAX_CHAT_FRAME, MediaControl,
    Member, ROOM_CHAT_HEADER, ROOM_CHAT_VERSION, RoomError, ServerMessage, valid_token,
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
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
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
    pub timestamp: u32,
    pub data: Bytes,
}

#[derive(Clone)]
struct VideoFrame {
    data: Bytes,
    timestamp: Instant,
    keyframe: bool,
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

#[derive(Clone, Default)]
pub struct ChatState {
    pub available: bool,
    pub history: ChatHistory,
    pub receipt: Option<(u64, Result<(), ChatReject>)>,
}

pub struct Session {
    pub status: watch::Receiver<Status>,
    pub chat: watch::Receiver<ChatState>,
    pub transmit: mpsc::Sender<Bytes>,
    pub received: mpsc::Receiver<Packet>,
    pub video: mpsc::Sender<Bytes>,
    pub video_received: mpsc::Receiver<VideoPacket>,
    pub system: mpsc::Sender<Bytes>,
    pub system_received: mpsc::Receiver<Packet>,
    video_dropped: Arc<AtomicBool>,
    control: mpsc::Sender<ClientMessage>,
    stop: CancellationToken,
    closed: watch::Receiver<bool>,
}

/// Cloneable handle for room controls while the call thread owns the receivers.
#[derive(Clone)]
pub struct Control {
    pub status: watch::Receiver<Status>,
    pub chat: watch::Receiver<ChatState>,
    pub transmit: mpsc::Sender<Bytes>,
    pub video: mpsc::Sender<Bytes>,
    pub system: mpsc::Sender<Bytes>,
    video_dropped: Arc<AtomicBool>,
    control: mpsc::Sender<ClientMessage>,
}

impl Control {
    pub fn post_chat(&self, nonce: u64, content: ChatContent) -> bool {
        self.control
            .try_send(ClientMessage::ChatPost { nonce, content })
            .is_ok()
    }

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
            chat: self.chat.clone(),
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
        let (closed_tx, closed) = watch::channel(false);
        let (chat_tx, chat) = watch::channel(ChatState::default());
        let (transmit, input) = mpsc::channel(3);
        let (output, received) = mpsc::channel(32);
        let (video, video_input) = mpsc::channel(2);
        let (video_output, video_received) = mpsc::channel(8);
        let video_dropped = Arc::new(AtomicBool::new(false));
        let dropped = video_dropped.clone();
        let (system, system_input) = mpsc::channel(3);
        let (system_output, system_received) = mpsc::channel(32);
        let (control, controls) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut session = Runner {
                status: status_tx,
                chat: chat_tx,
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
                signaling: None,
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
            session.update_chat(|chat| chat.available = false);
            session.peers.clear();
            if let Some(signaling) = session.signaling.take() {
                signaling.close().await;
            }
            closed_tx.send_replace(true);
        });
        Self {
            status,
            chat,
            transmit,
            received,
            video,
            video_received,
            video_dropped,
            system,
            system_received,
            control,
            stop,
            closed,
        }
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        let _ = self.closed.wait_for(|done| *done).await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Runner<W> {
    status: watch::Sender<Status>,
    chat: watch::Sender<ChatState>,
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
    signaling: Option<Signaling>,
}

impl<W: Fn()> Runner<W> {
    fn update(&self, update: impl FnOnce(&mut Status)) {
        self.status.send_modify(update);
        (self.wake)();
    }

    fn update_chat(&self, update: impl FnOnce(&mut ChatState)) {
        self.chat.send_modify(update);
        (self.wake)();
    }

    async fn run(&mut self, options: Options) -> Result<()> {
        let (mut socket, chat_supported) = connect(&options).await?;
        write(&mut socket, options.hello).await?;
        self.signaling = Some(Signaling::spawn(socket, chat_supported));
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
            video_dropped: self.video_dropped.clone(),
        };
        let mut id = None;
        let mut last_signal = tokio::time::Instant::now();
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                message = read(&mut self.signaling) => {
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
                            self.update_chat(|chat| chat.available = chat_supported);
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
                        Some(ServerMessage::Chat { message }) if chat_supported && id.is_some()
                            && message.author.is_valid() && message.content.is_valid() => {
                            self.update_chat(|chat| {
                                if id == Some(message.author_id) {
                                    chat.receipt = Some((message.nonce, Ok(())));
                                }
                                chat.history.push(message);
                            });
                        }
                        Some(ServerMessage::ChatRejected { nonce, reason }) if chat_supported && id.is_some() => {
                            self.update_chat(|chat| chat.receipt = Some((nonce, Err(reason))));
                        }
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
                        if let Some(signal) = &self.signaling {
                            let _ = signal.outgoing.try_send(ClientMessage::Signal { to, description });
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
                    let frame = VideoFrame {
                        keyframe: data.windows(4).any(|nal| nal[..3] == [0, 0, 1] && nal[3] & 0x1f == 5),
                        timestamp: Instant::now(),
                        data,
                    };
                    for id in &status.watchers {
                        if let Some(peer) = self.peers.get(id)
                            && status.routes.contains_key(id)
                        {
                            peer.send_video(&frame, &self.video_dropped);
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
                    let nonce = match &message {
                        ClientMessage::ChatPost { nonce, .. } => Some(*nonce),
                        _ => None,
                    };
                    let sent = self.signaling.as_ref().is_some_and(|signal| {
                        (nonce.is_none() || chat_supported) && signal.outgoing.try_send(message).is_ok()
                    });
                    if let Some(nonce) = nonce.filter(|_| !sent) {
                        self.update_chat(|chat| chat.receipt = Some((nonce, Err(ChatReject::Busy))));
                    }
                }
                _ = &mut deadline, if id.is_none() => bail!("Signaling did not confirm room entry"),
                _ = timer.tick() => {
                    if self.signaling.is_some() && last_signal.elapsed() >= Duration::from_secs(35) {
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
        self.signaling = None;
        self.update(|status| status.signaling_lost = true);
        self.update_chat(|chat| chat.available = false);
        Ok(())
    }
}

async fn connect(options: &Options) -> Result<(Socket, bool)> {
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
        .max_write_buffer_size(MAX_CHAT_FRAME * 2)
        .max_message_size(Some(MAX_CHAT_FRAME))
        .max_frame_size(Some(MAX_CHAT_FRAME));
    let mut request = options.server.as_str().into_client_request()?;
    request
        .headers_mut()
        .insert(ROOM_CHAT_HEADER, ROOM_CHAT_VERSION.parse()?);
    let (socket, response) = timeout(
        IO_TIMEOUT,
        connect_async_tls_with_config(
            request,
            Some(config),
            true,
            Some(Connector::Rustls(Arc::new(tls))),
        ),
    )
    .await
    .context("Signaling TLS connection timed out")?
    .context("Could not connect to signaling over WSS")?;
    let chat = response
        .headers()
        .get(ROOM_CHAT_HEADER)
        .is_some_and(|version| version == ROOM_CHAT_VERSION);
    Ok((socket, chat))
}

async fn write(socket: &mut Socket, message: ClientMessage) -> Result<()> {
    timeout(
        IO_TIMEOUT,
        socket.send(Message::Text(serde_json::to_string(&message)?.into())),
    )
    .await??;
    Ok(())
}

struct Signaling {
    incoming: mpsc::Receiver<Result<Option<ServerMessage>>>,
    outgoing: mpsc::Sender<ClientMessage>,
}

impl Signaling {
    fn spawn(socket: Socket, chat: bool) -> Self {
        let (received, incoming) = mpsc::channel(16);
        let (outgoing, mut pending) = mpsc::channel(16);
        // A slow WSS upload must not pause forwarding WebRTC audio and video.
        tokio::spawn(async move {
            let (mut sink, mut stream) = socket.split();
            let flush = tokio::sync::Notify::new();
            let read = async {
                while let Some(Ok(frame)) = stream.next().await {
                    let event = match frame {
                        Message::Text(text)
                            if text.len()
                                <= if chat {
                                    MAX_CHAT_FRAME
                                } else {
                                    bunker_core::MAX_FRAME
                                } =>
                        {
                            serde_json::from_str(&text)
                                .map(Some)
                                .map_err(|_| anyhow!("Invalid signaling message"))
                        }
                        Message::Ping(_) => {
                            flush.notify_one();
                            Ok(None)
                        }
                        Message::Close(_) => break,
                        Message::Text(_) => Err(anyhow!("Signaling message is too large")),
                        _ => Ok(None),
                    };
                    if received.send(event).await.is_err() {
                        break;
                    }
                }
            };
            let write = async {
                loop {
                    tokio::select! {
                        _ = flush.notified() => timeout(IO_TIMEOUT, sink.flush()).await??,
                        msg = pending.recv() => {
                            let Some(msg) = msg else {
                                let _ = timeout(Duration::from_secs(1), sink.close()).await;
                                return Ok::<(), anyhow::Error>(());
                            };
                            let text = serde_json::to_string(&msg)?;
                            timeout(IO_TIMEOUT, sink.send(Message::Text(text.into()))).await??;
                        }
                    }
                }
            };
            tokio::pin!(read);
            tokio::select! {
                _ = &mut read => {}
                result = write => {
                    if result.is_ok() {
                        let _ = timeout(Duration::from_secs(1), read).await;
                    }
                }
            }
        });
        Self { incoming, outgoing }
    }

    async fn close(self) {
        let Self {
            outgoing,
            mut incoming,
        } = self;
        drop(outgoing);
        // Let the server release our slot before attempting to rejoin a full room.
        let _ = timeout(Duration::from_secs(2), async {
            while incoming.recv().await.is_some() {}
        })
        .await;
    }
}

async fn read(signal: &mut Option<Signaling>) -> Option<Result<Option<ServerMessage>>> {
    let Some(signal) = signal else {
        return pending().await;
    };
    signal.incoming.recv().await
}

#[cfg(all(test, feature = "livekit-probe"))]
mod livekit_probe;
