use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bunker_core::Description;
use livekit::webrtc::{
    audio_frame::AudioFrame,
    audio_source::{AudioSourceOptions, native::NativeAudioSource},
    media_stream_track::MediaStreamTrack,
    peer_connection::{AnswerOptions, IceGatheringState, PeerConnectionState},
    peer_connection_factory::{
        ContinualGatheringPolicy, PeerConnectionFactory, RtcConfiguration,
        native::PeerConnectionFactoryExt,
    },
    session_description::{SdpType, SessionDescription},
};
use tokio::{
    sync::{mpsc, watch},
    time::{interval, timeout},
};
use webrtc::peer_connection::RTCPeerConnectionState;

use crate::peer::Peer;

#[tokio::test]
#[ignore = "opens ephemeral UDP sockets on local interfaces"]
async fn livekit_native_endpoint_exchanges_opus_with_webrtc_rs() -> Result<()> {
    let (rtp, mut incoming) = mpsc::channel(32);
    let mut rust = Peer::new(1, false, None, rtp).await?;
    let result = timeout(Duration::from_secs(25), async {
        let factory = PeerConnectionFactory::default();
        let mut config = RtcConfiguration::default();
        config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
        let cpp = factory.create_peer_connection(config)?;
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        let voice = factory.create_audio_track("probe-voice", source.clone());
        cpp.add_track(MediaStreamTrack::Audio(voice), &["probe"])?;
        let (gathered, mut gathering) = watch::channel(false);
        cpp.on_ice_gathering_state_change(Some(Box::new(move |state| {
            gathered.send_replace(state == IceGatheringState::Complete);
        })));

        let Description::Offer(offer) = rust.local(true).await? else {
            unreachable!()
        };
        cpp.set_remote_description(SessionDescription::parse(&offer, SdpType::Offer)?)
            .await?;
        cpp.set_local_description(cpp.create_answer(AnswerOptions::default()).await?)
            .await?;
        timeout(Duration::from_secs(8), gathering.wait_for(|done| *done))
            .await
            .context("LiveKit ICE gathering timed out")??;
        let answer = cpp
            .current_local_description()
            .context("LiveKit did not produce an answer")?;
        let answer = answer.to_string();
        println!(
            "ICE candidates in offer / answer: {} / {}",
            offer
                .lines()
                .filter(|l| l.starts_with("a=candidate:"))
                .count(),
            answer
                .lines()
                .filter(|l| l.starts_with("a=candidate:"))
                .count()
        );
        rust.remote(Description::Answer(answer)).await?;
        timeout(
            Duration::from_secs(10),
            rust.states
                .wait_for(|state| *state == RTCPeerConnectionState::Connected),
        )
        .await
        .context("WebRTC did not connect")??;
        rust.connected().await?;
        ensure!(
            cpp.connection_state() == PeerConnectionState::Connected,
            "LiveKit WebRTC did not connect"
        );

        let mut frames = interval(Duration::from_millis(20));
        for n in 0..50 {
            frames.tick().await;
            let mut frame = AudioFrame::new(48_000, 1, 960);
            for (i, sample) in frame.data.to_mut().iter_mut().enumerate() {
                let t = (n * 960 + i) as f64 / 48_000.0;
                *sample = (6000.0 * (t * 440.0 * std::f64::consts::TAU).sin()) as i16;
            }
            source.capture_frame(&frame).await?;
        }
        let count = std::iter::from_fn(|| incoming.try_recv().ok())
            .filter(|packet| packet.data.len() > 5)
            .count();
        ensure!(
            count >= 20,
            "Expected Opus RTP from LiveKit's native audio source, got {count}"
        );
        println!("LiveKit native audio → webrtc-rs: {count} Opus packets");
        cpp.close();
        Ok::<(), anyhow::Error>(())
    })
    .await;
    rust.connection.close().await?;
    result?
}
