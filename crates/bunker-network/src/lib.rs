use std::{future::pending, io::BufReader, net::IpAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bunker_core::{
    ClientMessage, Description, Invitation, MAX_FRAME, Member, RoomError, ServerMessage,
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
use webrtc::peer_connection::RTCPeerConnectionState;

mod peer;
use peer::Peer;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const IO_TIMEOUT: Duration = Duration::from_secs(6);

pub struct Options {
    pub server: Url,
    pub trusted_ca: Option<PathBuf>,
    pub stun: Option<String>,
    pub hello: ClientMessage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Unknown,
    Direct,
    Relayed,
}

pub struct Packet {
    pub peer: u64,
    pub sequence: u16,
    pub data: Bytes,
}

#[derive(Default, Clone)]
pub struct Status {
    pub link: Option<String>,
    pub members: Vec<Member>,
    pub connected: Option<Route>,
    pub signaling_lost: bool,
    pub error: Option<String>,
}

pub struct Session {
    pub status: watch::Receiver<Status>,
    pub transmit: mpsc::Sender<Bytes>,
    pub received: mpsc::Receiver<Packet>,
    stop: CancellationToken,
}

impl Session {
    pub fn spawn(options: Options, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let (status_tx, status) = watch::channel(Status::default());
        let (transmit, input) = mpsc::channel(3);
        let (output, received) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut session = Runner {
                status: status_tx,
                wake,
                input,
                output,
                peer: None,
                socket: None,
            };
            let result = tokio::select! {
                result = session.run(options) => result,
                _ = cancel.cancelled() => Ok(()),
            };
            session.update(|status| {
                status.connected = None;
                status.error = result.err().map(|error| error.to_string());
            });
            session.close_peer().await;
            if let Some(mut socket) = session.socket {
                let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
            }
        });
        Self {
            status,
            transmit,
            received,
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
    peer: Option<Peer>,
    socket: Option<Socket>,
}

impl<W: Fn()> Runner<W> {
    fn update(&self, update: impl FnOnce(&mut Status)) {
        self.status.send_modify(update);
        (self.wake)();
    }

    async fn close_peer(&mut self) {
        if let Some(peer) = self.peer.take() {
            let _ = timeout(Duration::from_secs(1), peer.connection.close()).await;
        }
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
        let mut id = None;
        let mut last_signal = tokio::time::Instant::now();
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        let mut negotiation_started = None;
        loop {
            tokio::select! {
                message = read(&mut self.socket) => {
                    let Some(message) = message else {
                        ensure!(self.status.borrow().connected.is_some(), "Signaling connection closed");
                        self.socket = None;
                        self.update(|status| status.signaling_lost = true);
                        continue;
                    };
                    last_signal = tokio::time::Instant::now();
                    match message? {
                        Some(ServerMessage::Joined { id: member_id, token }) if id.is_none() && valid_token(&token) => {
                            id = Some(member_id);
                            let link = Invitation { server: options.server.clone(), token }.link();
                            self.update(|status| status.link = Some(link));
                        }
                        Some(ServerMessage::Roster { members }) => {
                            let own = id.context("Unexpected roster")?;
                            ensure!(members.len() <= bunker_core::ROOM_CAPACITY
                                && members.iter().any(|member| member.id == own)
                                && members.iter().all(|member| bunker_core::valid_name(&member.name)), "Invalid roster");
                            let other = members.iter().find(|member| member.id != own).map(|member| member.id);
                            if other != self.peer.as_ref().map(|peer| peer.id) {
                                self.close_peer().await;
                                self.update(|status| status.connected = None);
                                negotiation_started = None;
                                if let Some(other) = other {
                                    negotiation_started = Some(tokio::time::Instant::now());
                                    self.peer = Some(Peer::new(other, loopback, options.stun.as_deref(), self.output.clone()).await?);
                                    if own < other {
                                        let description = self.peer.as_mut().unwrap().local(true).await?;
                                        write(self.socket.as_mut().unwrap(), ClientMessage::Signal { to: other, description }).await?;
                                    }
                                }
                            }
                            self.update(|status| status.members = members);
                        }
                        Some(ServerMessage::Signal { from, description }) if description.valid_size() => {
                            if let Some(peer) = self.peer.as_mut().filter(|peer| peer.id == from) {
                                let offer = matches!(description, Description::Offer(_));
                                peer.remote(description).await?;
                                if offer {
                                    let description = peer.local(false).await?;
                                    write(self.socket.as_mut().unwrap(), ClientMessage::Signal { to: from, description }).await?;
                                }
                            }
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
                state = next_state(&mut self.peer) => match state {
                    RTCPeerConnectionState::Connected => {
                        let peer = self.peer.as_mut().unwrap();
                        peer.connected().await?;
                        let route = peer.route;
                        self.update(|status| status.connected = route);
                        negotiation_started = None;
                    }
                    RTCPeerConnectionState::Disconnected => {
                        self.update(|status| status.connected = None);
                        negotiation_started = Some(tokio::time::Instant::now());
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => bail!("WebRTC connection closed"),
                    _ => {}
                },
                Some(data) = self.input.recv() => {
                    if self.status.borrow().connected.is_some() && let Some(peer) = &self.peer {
                        timeout(IO_TIMEOUT, peer.send(data)).await??;
                    }
                }
                _ = &mut deadline, if id.is_none() => bail!("Signaling did not confirm room entry"),
                _ = timer.tick() => {
                    ensure!(!negotiation_started.is_some_and(|start| start.elapsed() >= Duration::from_secs(20)),
                        "WebRTC connection timed out");
                    if self.socket.is_some() && last_signal.elapsed() >= Duration::from_secs(35) {
                        ensure!(self.status.borrow().connected.is_some(), "Signaling connection timed out");
                        self.socket = None;
                        self.update(|status| status.signaling_lost = true);
                    }
                }
            }
        }
    }
}

async fn next_state(peer: &mut Option<Peer>) -> RTCPeerConnectionState {
    if let Some(peer) = peer
        && peer.states.changed().await.is_ok()
    {
        return *peer.states.borrow_and_update();
    }
    pending().await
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
