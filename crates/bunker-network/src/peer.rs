use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bunker_core::Description;
use bytes::Bytes;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use webrtc::{
    media_stream::{
        track_local::static_sample::TrackLocalStaticSample,
        track_remote::{TrackRemote, TrackRemoteEvent},
    },
    peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceCandidateType, RTCIceGatheringState, RTCIceServer,
        RTCPeerConnectionState, RTCSessionDescription, Registry, StatsSelector,
        configure_rtcp_reports,
    },
    rtp_transceiver::RtpSender,
};

use crate::{Packet, PeerStats, Route};

const OPUS: &str = "audio/opus";
const FRAME_TIME: Duration = Duration::from_millis(20);

pub struct Peer {
    pub id: u64,
    pub states: watch::Receiver<RTCPeerConnectionState>,
    pub route: Option<Route>,
    pub connection: Box<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    sender: Arc<dyn RtpSender>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload_type: Option<u8>,
}

struct Events {
    id: u64,
    gathered: watch::Sender<bool>,
    state: watch::Sender<RTCPeerConnectionState>,
    received: mpsc::Sender<Packet>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathered
            .send_replace(state == RTCIceGatheringState::Complete);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        self.state.send_replace(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if track.kind().await != RtpCodecKind::Audio {
            return;
        }
        let output = self.received.clone();
        let peer = self.id;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = output.closed() => break,
                    event = track.poll() => match event {
                        Some(TrackRemoteEvent::OnRtpPacket(packet)) if (1..=1275).contains(&packet.payload.len()) => {
                            let _ = output.try_send(Packet { peer, sequence: packet.header.sequence_number, data: packet.payload });
                        }
                        Some(TrackRemoteEvent::OnEnded) | None => break,
                        _ => {}
                    }
                }
            }
        });
    }
}

impl Peer {
    pub async fn new(
        id: u64,
        loopback: bool,
        stun: Option<&str>,
        received: mpsc::Sender<Packet>,
    ) -> Result<Self> {
        let (gather_tx, gathered) = watch::channel(false);
        let (state_tx, states) = watch::channel(RTCPeerConnectionState::New);
        let mut media = MediaEngine::default();
        let opus = RTCRtpCodec {
            mime_type: OPUS.into(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=0".into(),
            rtcp_feedback: vec![],
        };
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: opus.clone(),
                payload_type: 111,
            },
            RtpCodecKind::Audio,
        )?;
        let mut ice = Vec::new();
        if let Some(url) = stun {
            ensure!(
                url.starts_with("stun:") && !loopback,
                "STUN requires stun:host:port on a non-loopback connection"
            );
            ice.push(RTCIceServer {
                urls: vec![url.to_owned()],
                ..Default::default()
            });
        }
        let ssrc = getrandom::u32().map_err(|error| anyhow::anyhow!("{error}"))?;
        let track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            rtc::media_stream::MediaStreamTrack::new(
                "bunker".into(),
                "voice".into(),
                "Voice".into(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: opus,
                    ..Default::default()
                }],
            ),
        )?);
        let connection = PeerConnectionBuilder::new()
            .with_media_engine(media)
            .with_interceptor_registry(configure_rtcp_reports(Registry::new()))
            .with_udp_addrs(vec![if loopback { "127.0.0.1:0" } else { "0.0.0.0:0" }])
            .with_configuration(
                RTCConfigurationBuilder::default()
                    .with_ice_servers(ice)
                    .build(),
            )
            .with_handler(Arc::new(Events {
                id,
                gathered: gather_tx,
                state: state_tx,
                received,
            }))
            .build()
            .await?;
        let sender = match connection.add_track(track.clone()).await {
            Ok(sender) => sender,
            Err(error) => {
                let _ = connection.close().await;
                return Err(error.into());
            }
        };
        Ok(Self {
            id,
            states,
            route: None,
            connection: Box::new(connection),
            gathered,
            sender,
            track,
            ssrc,
            payload_type: None,
        })
    }

    pub async fn local(&mut self, offer: bool) -> Result<Description> {
        let sdp = if offer {
            self.connection.create_offer(None).await?
        } else {
            self.connection.create_answer(None).await?
        };
        self.connection.set_local_description(sdp).await?;
        timeout(Duration::from_secs(8), self.gathered.wait_for(|done| *done))
            .await
            .context("ICE gathering timed out")??;
        let sdp = self
            .connection
            .local_description()
            .await
            .context("Missing local SDP")?
            .sdp;
        Ok(if offer {
            Description::Offer(sdp)
        } else {
            Description::Answer(sdp)
        })
    }

    pub async fn remote(&self, description: Description) -> Result<()> {
        let sdp = match description {
            Description::Offer(sdp) => RTCSessionDescription::offer(sdp),
            Description::Answer(sdp) => RTCSessionDescription::answer(sdp),
        }
        .map_err(|_| anyhow::anyhow!("Invalid remote SDP"))?;
        self.connection
            .set_remote_description(sdp)
            .await
            .map_err(|_| anyhow::anyhow!("Remote SDP was rejected"))
    }

    pub async fn connected(&mut self) -> Result<()> {
        self.payload_type = Some(
            self.sender
                .get_parameters()
                .await?
                .rtp_parameters
                .codecs
                .into_iter()
                .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(OPUS))
                .context("Peer did not negotiate Opus")?
                .payload_type,
        );
        let selected = match self.sender.transport().await? {
            Some(transport) => {
                transport
                    .ice_transport()
                    .get_selected_candidate_pair()
                    .await?
            }
            None => None,
        };
        self.route = Some(match selected {
            Some(pair)
                if [pair.local().typ, pair.remote().typ].contains(&RTCIceCandidateType::Relay) =>
            {
                Route::Relayed
            }
            Some(pair)
                if ![pair.local().typ, pair.remote().typ]
                    .contains(&RTCIceCandidateType::Unspecified) =>
            {
                Route::Direct
            }
            _ => Route::Unknown,
        });
        Ok(())
    }

    pub async fn stats(&self) -> PeerStats {
        let report = self
            .connection
            .get_stats(Instant::now(), StatsSelector::None)
            .await;
        let mut stats = PeerStats::default();
        if let Some(transport) = report.transport()
            && let Some(pair) = report
                .candidate_pairs()
                .find(|pair| pair.stats.id == transport.selected_candidate_pair_id)
            && pair.responses_received != 0
        {
            stats.rtt_ms = Some(pair.current_round_trip_time * 1000.0);
        }
        if let Some(stream) = report.inbound_rtp_streams().next() {
            let rx = &stream.received_rtp_stream_stats;
            if rx.packets_received != 0 {
                let lost = rx.packets_lost.max(0) as f64;
                stats.jitter_ms = Some(rx.jitter * 1000.0);
                stats.loss_percent = Some(100.0 * lost / (rx.packets_received as f64 + lost));
            }
        }
        stats
    }

    pub async fn send(&self, data: Bytes) -> Result<()> {
        if let Some(payload_type) = self.payload_type {
            let sample = rtc::media::Sample {
                data,
                duration: FRAME_TIME,
                ..rtc::media::Sample::new(Instant::now())
            };
            self.track
                .write_sample(self.ssrc, payload_type, &sample, &[])
                .await?;
        }
        Ok(())
    }
}
