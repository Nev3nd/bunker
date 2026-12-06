use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use bunker_core::Description;
use bytes::Bytes;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;
use webrtc::peer_connection::RTCPeerConnectionState;

use crate::{Packet, PeerStats, Route, VideoFrame, VideoPacket, peer::Peer};

#[derive(Clone)]
pub struct Transport {
    pub loopback: bool,
    pub relay_only: bool,
    pub stun: Option<String>,
    pub turn: Option<(String, String, String)>,
    pub audio: mpsc::Sender<Packet>,
    pub video: mpsc::Sender<VideoPacket>,
    pub system: mpsc::Sender<Packet>,
    pub events: mpsc::Sender<Event>,
    pub video_dropped: Arc<AtomicBool>,
}

pub enum Event {
    Signal(u64, Description),
    Route(u64, Option<Route>),
    Stats(u64, PeerStats),
    Failed(u64, String),
}

pub struct Link {
    pub signal: mpsc::Sender<Description>,
    pub audio: mpsc::Sender<Bytes>,
    video: mpsc::Sender<VideoFrame>,
    video_needs_keyframe: AtomicBool,
    pub system: mpsc::Sender<Bytes>,
    stop: CancellationToken,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Link {
    pub fn spawn(id: u64, offerer: bool, transport: Transport) -> Self {
        let (signal, mut descriptions) = mpsc::channel(4);
        let (audio, mut frames) = mpsc::channel(3);
        let (video, video_frames) = mpsc::channel(2);
        let (system, mut system_frames) = mpsc::channel(3);
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        tokio::spawn(async move {
            let init = Peer::new(id, &transport);
            let (mut peer, writer) = match tokio::select! {
                _ = cancel.cancelled() => return,
                peer = init => peer,
            } {
                Ok(peer) => peer,
                Err(error) => {
                    let _ = transport
                        .events
                        .send(Event::Failed(id, format!("{error:#}")))
                        .await;
                    return;
                }
            };
            let outcome = tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                result = run(&mut peer, offerer, &transport.events, &mut descriptions, &mut frames, &mut system_frames) => result,
                () = writer.run(video_frames, &transport.video_dropped) => Ok(()),
            };
            if let Err(error) = outcome {
                let _ = transport
                    .events
                    .send(Event::Failed(id, format!("{error:#}")))
                    .await;
            }
            let _ = timeout(Duration::from_secs(1), peer.connection.close()).await;
        });
        Self {
            signal,
            audio,
            video,
            video_needs_keyframe: AtomicBool::new(true),
            system,
            stop,
        }
    }

    pub fn send_video(&self, frame: &VideoFrame, dropped: &AtomicBool) {
        if self.video_needs_keyframe.load(Relaxed) && !frame.keyframe {
            return;
        }
        match self.video.try_send(frame.clone()) {
            Ok(()) => self.video_needs_keyframe.store(false, Relaxed),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.video_needs_keyframe.store(true, Relaxed);
                dropped.store(true, Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

async fn run(
    peer: &mut Peer,
    offerer: bool,
    events: &mpsc::Sender<Event>,
    descriptions: &mut mpsc::Receiver<Description>,
    frames: &mut mpsc::Receiver<Bytes>,
    system_frames: &mut mpsc::Receiver<Bytes>,
) -> Result<()> {
    let deadline = tokio::time::sleep(Duration::from_secs(24));
    tokio::pin!(deadline);
    let mut last_offer = None;
    let mut last_answer = None;
    if offerer {
        let offer = peer.local(true).await?;
        last_offer = Some(offer.clone());
        events.send(Event::Signal(peer.id, offer)).await?;
    }
    let mut negotiated = false;
    let mut diagnostics = tokio::time::interval(Duration::from_secs(3));
    diagnostics.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Signaling messages can be lost (session reconnect, queue drop): keep
    // re-sending the offer until the answer arrives, and re-answer offers.
    let mut retry = tokio::time::interval(Duration::from_secs(3));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some(description) = descriptions.recv() => {
                match description {
                    Description::Offer(_) if offerer => continue,
                    Description::Answer(_) if !offerer => continue,
                    Description::Offer(_) => {
                        if !negotiated {
                            peer.remote(description).await?;
                            let answer = peer.local(false).await?;
                            last_answer = Some(answer.clone());
                            events.send(Event::Signal(peer.id, answer)).await?;
                            negotiated = true;
                        } else if let Some(answer) = last_answer.clone() {
                            events.send(Event::Signal(peer.id, answer)).await?;
                        }
                    }
                    Description::Answer(_) => {
                        if !negotiated {
                            peer.remote(description).await?;
                            negotiated = true;
                        }
                    }
                }
            }
            _ = retry.tick(), if !negotiated => {
                if let Some(offer) = last_offer.clone() {
                    events.send(Event::Signal(peer.id, offer)).await?;
                }
            }
            state = peer.states.changed() => {
                state.context("WebRTC state closed")?;
                let state = *peer.states.borrow_and_update();
                match state {
                    RTCPeerConnectionState::Connected => {
                        peer.connected().await?;
                        events.send(Event::Route(peer.id, peer.route)).await?;
                    }
                    RTCPeerConnectionState::Disconnected => {
                        peer.route = None;
                        peer.video_disconnected();
                        deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(20));
                        events.send(Event::Route(peer.id, None)).await?;
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => bail!("WebRTC connection closed"),
                    _ => {}
                }
            }
            Some(frame) = frames.recv() => {
                if peer.route.is_some() {
                    timeout(Duration::from_secs(2), peer.send(frame)).await??;
                }
            }
            Some(frame) = system_frames.recv() => {
                if peer.route.is_some() {
                    timeout(Duration::from_secs(2), peer.send_system(frame)).await??;
                }
            }
            _ = diagnostics.tick() => {
                if let Ok(stats) = timeout(Duration::from_millis(250), peer.stats()).await {
                    let _ = events.try_send(Event::Stats(peer.id, stats));
                }
            }
            _ = &mut deadline, if peer.route.is_none() => bail!("WebRTC connection timed out"),
        }
    }
}
