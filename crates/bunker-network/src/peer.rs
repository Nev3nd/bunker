use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bunker_core::Description;
use bytes::{Bytes, BytesMut};
use rtc::rtp::{
    Header, Packet as RtpPacket,
    codec::h264::{H264Packet, H264Payloader},
    packetizer::{Depacketizer, Payloader},
};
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
        track_local::{
            TrackLocal, static_rtp::TrackLocalStaticRTP, static_sample::TrackLocalStaticSample,
        },
        track_remote::{TrackRemote, TrackRemoteEvent},
    },
    peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceCandidateType, RTCIceGatheringState, RTCIceServer,
        RTCIceTransportPolicy, RTCPeerConnectionState, RTCSessionDescription, Registry,
        StatsSelector, configure_nack, configure_rtcp_reports,
    },
    rtp_transceiver::RtpSender,
};

use crate::{Packet, PeerStats, Route, VideoFrame, VideoPacket, mesh::Transport};

const OPUS: &str = "audio/opus";
const H264: &str = "video/H264";
const FRAME_TIME: Duration = Duration::from_millis(20);
const MAX_ACCESS_UNIT: usize = 2 * 1024 * 1024;
const VIDEO_PRIMER: &[u8] = &[0x0c, 0xff, 0x80];
const VIDEO_REORDER_WAIT: Duration = Duration::from_millis(250);
const VIDEO_REORDER_LIMIT: usize = 512;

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
    video_sender: Arc<dyn RtpSender>,
    video_payload_type: watch::Sender<Option<u8>>,
    system_sender: Arc<dyn RtpSender>,
    system_track: Arc<TrackLocalStaticSample>,
    system_ssrc: u32,
    system_payload_type: Option<u8>,
}

pub struct VideoWriter {
    track: Arc<TrackLocalStaticRTP>,
    ssrc: u32,
    payload_type: watch::Receiver<Option<u8>>,
}

impl VideoWriter {
    pub async fn run(self, mut frames: mpsc::Receiver<VideoFrame>, dropped: &AtomicBool) {
        let epoch = Instant::now();
        let start_timestamp = getrandom::u32().unwrap_or(0);
        let mut sequence = getrandom::u32().unwrap_or(0) as u16;
        let mut payloader = H264Payloader::default();
        let mut needs_keyframe = true;
        let mut started_track = false;
        while let Some(frame) = frames.recv().await {
            let Some(payload_type) = *self.payload_type.borrow() else {
                needs_keyframe = true;
                started_track = false;
                dropped.store(true, Relaxed);
                continue;
            };
            if needs_keyframe && !frame.keyframe {
                continue;
            }
            if frame.timestamp.elapsed() > Duration::from_millis(100) {
                needs_keyframe = true;
                dropped.store(true, Relaxed);
                continue;
            }
            let Ok(payloads) = payloader.payload(1140, &frame.data) else {
                continue;
            };
            let timestamp = start_timestamp.wrapping_add(
                (frame.timestamp.saturating_duration_since(epoch).as_micros() * 90 / 1000) as u32,
            );
            let count = payloads.len();
            // Spread bursts across the first part of the frame interval so the
            // driver can service Opus between batches, even during an IDR.
            let groups = count.saturating_sub(1) / 4;
            let sent = timeout(Duration::from_millis(85), async {
                if !started_track {
                    // Give the remote track time to open before its first SPS/PPS.
                    self.write_packet(
                        sequence,
                        timestamp.wrapping_sub(1),
                        payload_type,
                        true,
                        Bytes::from_static(VIDEO_PRIMER),
                    )
                    .await?;
                    sequence = sequence.wrapping_add(1);
                    started_track = true;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                let started = tokio::time::Instant::now();
                for (i, payload) in payloads.into_iter().enumerate() {
                    if i != 0 && i.is_multiple_of(4) {
                        let spread = Duration::from_millis(groups.min(14) as u64);
                        tokio::time::sleep_until(started + spread * (i / 4) as u32 / groups as u32)
                            .await;
                    }
                    self.write_packet(sequence, timestamp, payload_type, i + 1 == count, payload)
                        .await?;
                    sequence = sequence.wrapping_add(1);
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
            needs_keyframe = !matches!(sent, Ok(Ok(())));
            if needs_keyframe {
                dropped.store(true, Relaxed);
            }
        }
    }

    async fn write_packet(
        &self,
        sequence_number: u16,
        timestamp: u32,
        payload_type: u8,
        marker: bool,
        payload: Bytes,
    ) -> Result<()> {
        self.track
            .write_rtp(RtpPacket {
                header: Header {
                    version: 2,
                    marker,
                    payload_type,
                    sequence_number,
                    timestamp,
                    ssrc: self.ssrc,
                    ..Default::default()
                },
                payload,
            })
            .await?;
        Ok(())
    }
}

struct Events {
    id: u64,
    gathered: watch::Sender<bool>,
    state: watch::Sender<RTCPeerConnectionState>,
    received: mpsc::Sender<Packet>,
    video: mpsc::Sender<VideoPacket>,
    system: mpsc::Sender<Packet>,
}

#[derive(Default)]
struct VideoAccessUnit {
    depacketizer: H264Packet,
    data: BytesMut,
    timestamp: Option<u32>,
    next_sequence: Option<u16>,
    damaged: bool,
}

impl VideoAccessUnit {
    fn push(&mut self, packet: RtpPacket) -> Option<Bytes> {
        let header = packet.header;
        if self.timestamp.is_some_and(|last| {
            header.timestamp != last && header.timestamp.wrapping_sub(last) >= 1 << 31
        }) || self
            .next_sequence
            .is_some_and(|expected| header.sequence_number.wrapping_sub(expected) >= 1 << 15)
        {
            return None;
        }
        let gap = self
            .next_sequence
            .is_some_and(|seq| seq != header.sequence_number);
        self.next_sequence = Some(header.sequence_number.wrapping_add(1));
        if self.timestamp != Some(header.timestamp) {
            self.timestamp = Some(header.timestamp);
            self.data.clear();
            self.depacketizer = H264Packet::default();
            self.damaged =
                !self.depacketizer.is_partition_head(&packet.payload) || gap && !header.marker;
        } else if gap {
            self.damaged = true;
        }
        if self.damaged {
            return None;
        }
        match self.depacketizer.depacketize(&packet.payload) {
            Ok(nals) if self.data.len() + nals.len() <= MAX_ACCESS_UNIT => {
                self.data.extend_from_slice(&nals);
            }
            _ => {
                self.damaged = true;
                return None;
            }
        }
        if header.marker && !self.data.is_empty() {
            self.damaged = true;
            return Some(self.data.split().freeze());
        }
        None
    }
}

#[derive(Default)]
struct VideoReorder {
    packets: BTreeMap<u16, RtpPacket>,
    unit: VideoAccessUnit,
    deadline: Option<tokio::time::Instant>,
}

impl VideoReorder {
    fn push(&mut self, packet: RtpPacket, emit: impl FnMut(u32, Bytes)) {
        let seq = packet.header.sequence_number;
        if self
            .unit
            .next_sequence
            .is_some_and(|next| seq.wrapping_sub(next) >= 1 << 15)
        {
            return;
        }
        self.packets.entry(seq).or_insert(packet);
        self.drain(emit);
    }

    fn drain(&mut self, mut emit: impl FnMut(u32, Bytes)) {
        while !self.packets.is_empty() {
            let expected = self
                .unit
                .next_sequence
                .unwrap_or_else(|| *self.packets.first_key_value().unwrap().0);
            let seq = if self.packets.contains_key(&expected) {
                self.deadline = None;
                expected
            } else {
                let now = tokio::time::Instant::now();
                let deadline = self.deadline.get_or_insert(now + VIDEO_REORDER_WAIT);
                if self.packets.len() < VIDEO_REORDER_LIMIT && now < *deadline {
                    return;
                }
                *self
                    .packets
                    .keys()
                    .min_by_key(|seq| seq.wrapping_sub(expected))
                    .unwrap()
            };
            let packet = self.packets.remove(&seq).unwrap();
            let timestamp = packet.header.timestamp;
            let primer = packet.payload.as_ref() == VIDEO_PRIMER;
            if let Some(data) = self.unit.push(packet)
                && !primer
            {
                emit(timestamp, data);
            }
        }
        self.deadline = None;
    }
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
        let peer = self.id;
        // on_track fires on the first RTP packet, so m-line order cannot
        // identify tracks; the negotiated track id can.
        let system_audio = track.track_id().await == "system";
        match track.kind().await {
            RtpCodecKind::Audio if system_audio => {
                let output = self.system.clone();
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
            RtpCodecKind::Audio => {
                let output = self.received.clone();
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
            RtpCodecKind::Video => {
                let output = self.video.clone();
                tokio::spawn(async move {
                    let mut reorder = VideoReorder::default();
                    let emit = |timestamp, data| {
                        let _ = output.try_send(VideoPacket {
                            peer,
                            timestamp,
                            data,
                        });
                    };
                    loop {
                        tokio::select! {
                            _ = output.closed() => break,
                            _ = tokio::time::sleep_until(reorder.deadline.unwrap_or_else(tokio::time::Instant::now)), if reorder.deadline.is_some() => {
                                reorder.drain(emit);
                            }
                            event = track.poll() => match event {
                                Some(TrackRemoteEvent::OnRtpPacket(packet)) => {
                                    reorder.push(packet, emit);
                                }
                                Some(TrackRemoteEvent::OnEnded) | None => break,
                                _ => {}
                            }
                        }
                    }
                });
            }
            _ => {}
        }
    }
}

impl Peer {
    pub async fn new(id: u64, transport: &Transport) -> Result<(Self, VideoWriter)> {
        let loopback = transport.loopback;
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
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: opus.clone(),
                payload_type: 112,
            },
            RtpCodecKind::Audio,
        )?;
        let h264 = RTCRtpCodec {
            mime_type: H264.into(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .into(),
            rtcp_feedback: vec![],
        };
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: h264.clone(),
                payload_type: 96,
            },
            RtpCodecKind::Video,
        )?;
        let mut ice = Vec::new();
        if let Some(url) = &transport.stun {
            ensure!(
                url.starts_with("stun:") && !loopback,
                "STUN requires stun:host:port on a non-loopback connection"
            );
            ice.push(RTCIceServer {
                urls: vec![url.to_owned()],
                ..Default::default()
            });
        }
        if let Some((url, user, pass)) = &transport.turn {
            ensure!(
                url.starts_with("turn:") && !loopback,
                "TURN requires turn:host:port on a non-loopback connection"
            );
            ice.push(RTCIceServer {
                urls: vec![url.clone()],
                username: user.clone(),
                credential: pass.clone(),
            });
        }
        let ice_policy = if transport.relay_only {
            ensure!(transport.turn.is_some(), "Relay-only mode requires TURN");
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };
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
                    codec: opus.clone(),
                    ..Default::default()
                }],
            ),
        )?);
        let system_ssrc = getrandom::u32().map_err(|error| anyhow::anyhow!("{error}"))?;
        let system_track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            rtc::media_stream::MediaStreamTrack::new(
                "bunker".into(),
                "system".into(),
                "System".into(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(system_ssrc),
                        ..Default::default()
                    },
                    codec: opus,
                    ..Default::default()
                }],
            ),
        )?);
        let video_ssrc = getrandom::u32().map_err(|error| anyhow::anyhow!("{error}"))?;
        let video_track = Arc::new(TrackLocalStaticRTP::new(
            rtc::media_stream::MediaStreamTrack::new(
                "bunker".into(),
                "screen".into(),
                "Screen".into(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(video_ssrc),
                        ..Default::default()
                    },
                    codec: h264,
                    ..Default::default()
                }],
            ),
        ));
        let registry = configure_nack(configure_rtcp_reports(Registry::new()), &mut media);
        let connection = PeerConnectionBuilder::new()
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_udp_addrs(vec![if loopback { "127.0.0.1:0" } else { "0.0.0.0:0" }])
            .with_configuration(
                RTCConfigurationBuilder::default()
                    .with_ice_servers(ice)
                    .with_ice_transport_policy(ice_policy)
                    .build(),
            )
            .with_handler(Arc::new(Events {
                id,
                gathered: gather_tx,
                state: state_tx,
                received: transport.audio.clone(),
                video: transport.video.clone(),
                system: transport.system.clone(),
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
        let video_sender = match connection.add_track(video_track.clone()).await {
            Ok(sender) => sender,
            Err(error) => {
                let _ = connection.close().await;
                return Err(error.into());
            }
        };
        let system_sender = match connection.add_track(system_track.clone()).await {
            Ok(sender) => sender,
            Err(error) => {
                let _ = connection.close().await;
                return Err(error.into());
            }
        };
        let (video_payload_type, negotiated) = watch::channel(None);
        let writer = VideoWriter {
            track: video_track,
            ssrc: video_ssrc,
            payload_type: negotiated,
        };
        Ok((
            Self {
                id,
                states,
                route: None,
                connection: Box::new(connection),
                gathered,
                sender,
                track,
                ssrc,
                payload_type: None,
                video_sender,
                video_payload_type,
                system_sender,
                system_track,
                system_ssrc,
                system_payload_type: None,
            },
            writer,
        ))
    }

    pub async fn local(&mut self, offer: bool) -> Result<Description> {
        let sdp = if offer {
            self.connection.create_offer(None).await?
        } else {
            self.connection.create_answer(None).await?
        };
        self.connection.set_local_description(sdp).await?;
        // A blocked STUN must not kill the call: proceed with the candidates
        // gathered so far and let diagnostics show the degraded ICE state.
        let _ = timeout(Duration::from_secs(8), self.gathered.wait_for(|done| *done)).await;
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
        self.video_payload_type.send_replace(Some(
            self.video_sender
                .get_parameters()
                .await?
                .rtp_parameters
                .codecs
                .into_iter()
                .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(H264))
                .context("Peer did not negotiate H264")?
                .payload_type,
        ));
        self.system_payload_type = Some(
            self.system_sender
                .get_parameters()
                .await?
                .rtp_parameters
                .codecs
                .into_iter()
                .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(OPUS))
                .context("Peer did not negotiate system Opus")?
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

    pub fn video_disconnected(&self) {
        self.video_payload_type.send_replace(None);
    }

    pub async fn stats(&self) -> PeerStats {
        let report = self
            .connection
            .get_stats(Instant::now(), StatsSelector::None)
            .await;
        let mut stats = PeerStats::default();
        let mut ice = crate::IceInfo {
            connection: format!("{:?}", *self.states.borrow()),
            ..Default::default()
        };
        for entry in report.iter() {
            match entry {
                rtc::statistics::report::RTCStatsReportEntry::LocalCandidate(candidate) => {
                    ice.local.push(format!(
                        "{:?} {}:{} {}",
                        candidate.candidate_type,
                        candidate.address.clone().unwrap_or_default(),
                        candidate.port,
                        candidate.protocol
                    ));
                }
                rtc::statistics::report::RTCStatsReportEntry::RemoteCandidate(candidate) => {
                    ice.remote.push(format!(
                        "{:?} {}:{} {}",
                        candidate.candidate_type,
                        candidate.address.clone().unwrap_or_default(),
                        candidate.port,
                        candidate.protocol
                    ));
                }
                rtc::statistics::report::RTCStatsReportEntry::IceCandidatePair(pair) => {
                    ice.pairs.push(format!(
                        "{:?} nominated={} checks={}/{}",
                        pair.state, pair.nominated, pair.requests_received, pair.responses_received
                    ));
                }
                _ => {}
            }
        }
        // The stats report can omit candidates received through the remote SDP.
        if let Ok(Some(transport)) = self.sender.transport().await
            && let Ok(candidates) = transport.ice_transport().get_remote_candidates().await
        {
            ice.remote = candidates
                .into_iter()
                .map(|candidate| {
                    format!(
                        "{:?} {}:{} {:?}",
                        candidate.typ, candidate.address, candidate.port, candidate.protocol
                    )
                })
                .collect();
        }
        stats.ice = ice;
        if let Some(transport) = report.transport()
            && let Some(pair) = report
                .candidate_pairs()
                .find(|pair| pair.stats.id == transport.selected_candidate_pair_id)
            && pair.responses_received != 0
        {
            stats.rtt_ms = Some(pair.current_round_trip_time * 1000.0);
        }
        if let Some(stream) = report
            .inbound_rtp_streams()
            .find(|stream| stream.track_identifier == "voice")
        {
            let rx = &stream.received_rtp_stream_stats;
            if rx.packets_received != 0 {
                let lost = rx.packets_lost.max(0) as f64;
                // rtc 0.21.2 copies RTCP RR jitter ticks into this stats field.
                stats.jitter_ms = Some(rx.jitter * 1000.0 / 48_000.0);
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

    pub async fn send_system(&self, data: Bytes) -> Result<()> {
        if let Some(payload_type) = self.system_payload_type {
            let sample = rtc::media::Sample {
                data,
                duration: FRAME_TIME,
                ..rtc::media::Sample::new(Instant::now())
            };
            self.system_track
                .write_sample(self.system_ssrc, payload_type, &sample, &[])
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_reorder_recovers_a_late_middle_fragment_across_sequence_wrap() {
        let mut reorder = VideoReorder::default();
        let mut frames = Vec::new();
        reorder.push(
            fragment(65534, 100, false, &[0x7c, 0x85, 1]),
            |timestamp, frame| frames.push((timestamp, frame)),
        );
        reorder.push(
            fragment(0, 100, true, &[0x7c, 0x45, 3]),
            |timestamp, frame| frames.push((timestamp, frame)),
        );
        assert!(frames.is_empty());
        reorder.push(
            fragment(65535, 100, false, &[0x7c, 0x05, 2]),
            |timestamp, frame| frames.push((timestamp, frame)),
        );
        assert_eq!(
            frames,
            [(100, Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3]))]
        );
        assert!(reorder.deadline.is_none());
    }

    fn fragment(seq: u16, ts: u32, marker: bool, payload: &'static [u8]) -> RtpPacket {
        RtpPacket {
            header: Header {
                sequence_number: seq,
                timestamp: ts,
                marker,
                ..Default::default()
            },
            payload: Bytes::from_static(payload),
        }
    }

    #[test]
    fn damaged_h264_unit_is_dropped_and_next_keyframe_recovers() {
        let mut unit = VideoAccessUnit::default();
        assert!(
            unit.push(fragment(65533, 100, false, &[0x7c, 0x85, 1]))
                .is_none()
        );
        assert!(
            unit.push(fragment(65535, 100, true, &[0x7c, 0x45, 3]))
                .is_none()
        );
        assert!(
            unit.push(fragment(65534, 100, false, &[0x7c, 0x05, 2]))
                .is_none()
        );
        assert!(
            unit.push(fragment(0, 200, false, &[0x7c, 0x85, 4]))
                .is_none()
        );
        let data = unit.push(fragment(1, 200, true, &[0x7c, 0x45, 5])).unwrap();
        assert_eq!(&data[..], &[0, 0, 0, 1, 0x65, 4, 5]);
    }
}
