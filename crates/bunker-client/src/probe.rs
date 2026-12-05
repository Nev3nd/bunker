use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bunker_audio::{
    Controls, Decoder, Devices, Encoder, FRAME, FRAME_TIME, PcmFrame, RATE, next_frame,
};
use bunker_core::{ClientMessage, Invitation, Settings, server_url};
use bunker_network::{Options, Route, Session};
use bytes::Bytes;
use tokio::time::{MissedTickBehavior, interval, timeout};

pub fn devices() -> Result<()> {
    let mut devices = Devices::start(Arc::new(Controls::default()))?;
    let mut peak = 0.0_f32;
    let mut samples = 0;
    for _ in 0..100 {
        std::thread::sleep(FRAME_TIME);
        samples += devices.capture.slots().min(FRAME);
        for sample in next_frame(&mut devices.capture) {
            peak = peak.max(sample.abs());
        }
        // Exercise the playback callback with silence to avoid a feedback loop.
        for _ in 0..FRAME {
            let _ = devices.playback.push(0.0);
        }
    }
    println!(
        "backend={} capture_samples={samples} peak={peak:.5} playback_queued={}",
        devices.backend,
        FRAME * 6 - devices.playback.slots()
    );
    ensure!(samples >= RATE as usize, "No sustained microphone capture");
    ensure!(
        devices.playback.slots() >= FRAME,
        "No sustained playback consumption"
    );
    Ok(())
}

pub async fn direct(endpoint: &str, ca: PathBuf, device_audio: bool) -> Result<()> {
    let options = |hello, trusted_ca| -> Result<_> {
        Ok(Options {
            server: server_url(endpoint)?,
            trusted_ca,
            stun: None,
            hello,
        })
    };
    let create = || ClientMessage::Create {
        name: "Probe A".into(),
    };
    let mut untrusted = Session::spawn(options(create(), None)?, || {});
    timeout(
        Duration::from_secs(8),
        untrusted.status.wait_for(|status| status.error.is_some()),
    )
    .await??;
    ensure!(
        untrusted.status.borrow().link.is_none(),
        "Untrusted TLS was accepted"
    );
    drop(untrusted);

    let mut a = Session::spawn(options(create(), Some(ca.clone()))?, || {});
    let linked = timeout(
        Duration::from_secs(8),
        a.status
            .wait_for(|status| status.link.is_some() || status.error.is_some()),
    )
    .await??;
    let link = linked
        .link
        .clone()
        .with_context(|| linked.error.clone().unwrap_or_default())?;
    drop(linked);
    let invitation = Invitation::parse(&link, "")?;
    let mut b = Session::spawn(
        options(
            ClientMessage::Join {
                name: "Probe B".into(),
                token: invitation.token.clone(),
            },
            Some(ca.clone()),
        )?,
        || {},
    );
    wait_for_media(&mut a).await?;
    wait_for_media(&mut b).await?;
    let mut overflow = Session::spawn(
        options(
            ClientMessage::Join {
                name: "Probe C".into(),
                token: invitation.token,
            },
            Some(ca.clone()),
        )?,
        || {},
    );
    let rejected = timeout(
        Duration::from_secs(8),
        overflow.status.wait_for(|status| status.error.is_some()),
    )
    .await??;
    ensure!(
        rejected.error.as_deref() == Some("The room is full"),
        "Unexpected result for third participant"
    );
    drop(rejected);
    println!("WSS rejected an untrusted CA; room rejected a third participant");

    let verify = |(a, b): (&mut Session, &mut Session)| -> Result<()> {
        ensure!(
            a.status.borrow().members.len() == 2 && b.status.borrow().members.len() == 2,
            "Unexpected roster"
        );
        Ok(())
    };
    verify((&mut a, &mut b))?;
    let mut devices = if device_audio {
        let controls = Arc::new(Controls::default());
        controls
            .deafened
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Some(Devices::start(controls)?)
    } else {
        None
    };
    let tx_a = a.transmit.clone();
    let tx_b = b.transmit.clone();
    let mut audio_a = Meter::new(Some(523.25))?;
    let mut audio_b = Meter::new((!device_audio).then_some(329.63))?;
    let mut encoder_a = Encoder::new()?;
    let mut encoder_b = Encoder::new()?;
    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut capture_energy = 0.0_f64;
    let mut capture_samples = 0;
    for frame in 0..120 {
        ticker.tick().await;
        let pcm = match &mut devices {
            Some(devices) => {
                capture_samples += devices.capture.slots().min(FRAME);
                let mut pcm = next_frame(&mut devices.capture);
                for sample in &mut pcm {
                    capture_energy += f64::from(*sample).powi(2);
                    // The device probe raises quiet room noise above the codec floor.
                    // Production capture keeps the original level.
                    *sample = (*sample * 8.0).clamp(-1.0, 1.0);
                }
                pcm
            }
            None => tone(frame, 329.63),
        };
        tx_a.try_send(encode(&mut encoder_a, &pcm)?)?;
        tx_b.try_send(encode(&mut encoder_b, &tone(frame, 523.25))?)?;
        while let Ok(packet) = a.received.try_recv() {
            audio_a.record(packet, None)?;
        }
        while let Ok(packet) = b.received.try_recv() {
            audio_b.record(packet, devices.as_mut())?;
        }
    }
    if devices.is_some() {
        let rms = (capture_energy / capture_samples as f64).sqrt();
        println!("Mic input: samples={capture_samples} rms={rms:.7}");
        ensure!(
            capture_samples >= RATE as usize * 2 && rms > 0.000001,
            "Microphone capture was unavailable or silent"
        );
    }
    audio_a.verify("B → A")?;
    audio_b.verify("A → B")?;
    if let Some(devices) = devices {
        ensure!(
            devices.playback.slots() >= FRAME,
            "Audio output callback did not drain received PCM"
        );
        println!(
            "{} microphone crossed WebRTC, decoded PCM drained by the playback callback (muted)",
            devices.backend
        );
    }

    drop(b);
    let roster = timeout(
        Duration::from_secs(8),
        a.status.wait_for(|status| status.members.len() == 1),
    )
    .await??;
    ensure!(
        roster.connected.is_none(),
        "Peer state survived peer departure"
    );
    println!("Peer departure returned the host to the waiting room");
    Ok(())
}

fn tone(frame: usize, frequency: f64) -> PcmFrame {
    std::array::from_fn(|i| (phase(frame * FRAME + i, frequency).sin() * 0.18) as f32)
}

fn encode(encoder: &mut Encoder, pcm: &PcmFrame) -> Result<Bytes> {
    let mut buffer = [0; 1275];
    let size = encoder.encode(pcm, &mut buffer)?;
    Ok(Bytes::copy_from_slice(&buffer[..size]))
}

fn phase(sample: usize, hz: f64) -> f64 {
    sample as f64 * hz * std::f64::consts::TAU / f64::from(RATE)
}

async fn wait_for_media(session: &mut Session) -> Result<()> {
    let status = timeout(
        Duration::from_secs(20),
        session
            .status
            .wait_for(|status| status.connected.is_some() || status.error.is_some()),
    )
    .await??;
    if let Some(error) = &status.error {
        bail!("{error}")
    }
    ensure!(
        status.connected == Some(Route::Direct),
        "ICE did not select a direct route"
    );
    Ok(())
}

struct Meter {
    codec: Decoder,
    frequency: Option<f64>,
    samples: usize,
    energy: f64,
    tone_amplitude: f64,
}

impl Meter {
    fn new(frequency: Option<f64>) -> Result<Self> {
        Ok(Self {
            codec: Decoder::new()?,
            frequency,
            samples: 0,
            energy: 0.0,
            tone_amplitude: 0.0,
        })
    }

    fn record(
        &mut self,
        packet: bunker_network::Packet,
        mut devices: Option<&mut Devices>,
    ) -> Result<()> {
        self.codec.receive(packet.sequence, &packet.data, |pcm| {
            let (mut sin, mut cos): (f64, f64) = (0.0, 0.0);
            for (i, &sample) in pcm.iter().enumerate() {
                let sample = f64::from(sample);
                self.energy += sample * sample;
                if let Some(frequency) = self.frequency {
                    let (s, c) = phase(i, frequency).sin_cos();
                    sin += sample * s;
                    cos += sample * c;
                }
            }
            // Compute coherent power per frame so gaps do not shift the oscillator phase.
            self.tone_amplitude += sin.hypot(cos);
            self.samples += pcm.len();
            if let Some(devices) = devices.as_mut()
                && devices.playback.slots() >= pcm.len()
            {
                for &sample in pcm {
                    let _ = devices.playback.push(sample);
                }
            }
        })
    }

    fn verify(&self, label: &str) -> Result<()> {
        let rms = (self.energy / self.samples as f64).sqrt();
        let tone = self.tone_amplitude / self.samples as f64;
        println!("{label}: decoded_samples={} rms={rms:.5}", self.samples);
        ensure!(
            self.samples >= RATE as usize * 2,
            "Insufficient decoded audio"
        );
        if self.frequency.is_some() {
            println!("{label}: expected tone amplitude={tone:.4}");
            ensure!(
                rms > 0.03 && tone > 0.03,
                "Decoded stream did not contain the expected test audio"
            );
        } else {
            ensure!(rms > 0.00001, "Decoded microphone signal was silent");
        }
        Ok(())
    }
}

pub fn settings_path() -> Result<(PathBuf, Settings)> {
    let path = Settings::path()?;
    let settings = Settings::load(&path)?;
    Ok((path, settings))
}
