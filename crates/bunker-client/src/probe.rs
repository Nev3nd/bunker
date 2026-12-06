use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bunker_audio::{
    CaptureDevice, Controls, Decoder, Encoder, FRAME, FRAME_TIME, PcmFrame, PlaybackDevice, RATE,
    next_frame,
};
use bunker_core::{
    AVATARS, ChatContent, ChatReject, ClientMessage, Invitation, Profile, ROOM_CAPACITY, Settings,
    server_url,
};
use bunker_network::{Options, Route, Session};
use bytes::Bytes;
use tokio::time::{MissedTickBehavior, interval, timeout};

pub fn devices() -> Result<()> {
    let controls = Arc::new(Controls::default());
    let mut capture = CaptureDevice::open(controls.clone(), None)?;
    let mut playback = PlaybackDevice::open(controls, None)?;
    let mut peak = 0.0_f32;
    let mut samples = 0;
    for _ in 0..100 {
        std::thread::sleep(FRAME_TIME);
        if let Some(error) = capture.take_error().or_else(|| playback.take_error()) {
            return Err(error.into());
        }
        samples += capture.samples.slots().min(FRAME);
        for sample in next_frame(&mut capture.samples) {
            peak = peak.max(sample.abs());
        }
        // Exercise the playback callback with silence to avoid a feedback loop.
        for _ in 0..FRAME {
            let _ = playback.samples.push(0.0);
        }
    }
    println!(
        "backend={} capture_samples={samples} peak={peak:.5} playback_queued={}",
        capture.backend,
        FRAME * 6 - playback.samples.slots()
    );
    ensure!(samples >= RATE as usize, "No sustained microphone capture");
    ensure!(
        playback.samples.slots() >= FRAME,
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
            turn: None,
            relay_only: false,
            hello,
        })
    };
    let create = || ClientMessage::Create {
        profile: profile(0),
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
                profile: profile(1),
                token: invitation.token.clone(),
            },
            Some(ca.clone()),
        )?,
        || {},
    );
    wait_for_media(&mut a, 1, Route::Direct).await?;
    wait_for_media(&mut b, 1, Route::Direct).await?;
    for session in [&a, &b] {
        let state = session.status.borrow();
        ensure!(state.members.len() == 2, "Unexpected roster");
        ensure!(
            state
                .members
                .iter()
                .any(|member| member.profile == profile(0)),
            "Host profile missing"
        );
        ensure!(
            state
                .members
                .iter()
                .any(|member| member.profile == profile(1)),
            "Guest profile missing"
        );
    }
    println!("WSS rejected an untrusted CA; both clients received the names and avatars");
    let mut devices = if device_audio {
        let controls = Arc::new(Controls::default());
        controls
            .deafened
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Some((
            CaptureDevice::open(controls.clone(), None)?,
            PlaybackDevice::open(controls, None)?,
        ))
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
            Some((capture, _)) => {
                capture_samples += capture.samples.slots().min(FRAME);
                let mut pcm = next_frame(&mut capture.samples);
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
            audio_b.record(packet, devices.as_mut().map(|(_, playback)| playback))?;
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
    if let Some((capture, playback)) = devices {
        ensure!(
            playback.samples.slots() >= FRAME,
            "Audio output callback did not drain received PCM"
        );
        println!(
            "{} microphone crossed WebRTC, decoded PCM drained by the playback callback (muted)",
            capture.backend
        );
    }
    if !device_audio {
        verify_chat(&mut a, &mut b).await?;
    }

    drop(b);
    let roster = timeout(
        Duration::from_secs(8),
        a.status.wait_for(|status| status.members.len() == 1),
    )
    .await??;
    ensure!(
        roster.routes.is_empty(),
        "Peer state survived peer departure"
    );
    drop(roster);
    println!("Peer departure returned the host to the waiting room");
    if device_audio {
        return Ok(());
    }
    let join = |profile| {
        options(
            ClientMessage::Join {
                profile,
                token: invitation.token.clone(),
            },
            Some(ca.clone()),
        )
    };
    let mut wrong_profile = profile(1);
    wrong_profile.avatar = Some("😀👻".into());
    let mut invalid = Session::spawn(join(wrong_profile)?, || {});
    let rejected = timeout(
        Duration::from_secs(8),
        invalid.status.wait_for(|status| status.error.is_some()),
    )
    .await??;
    ensure!(
        rejected.error.as_deref() == Some("The server rejected the request"),
        "Invalid avatar was accepted"
    );
    drop(rejected);
    drop(invalid);

    let mut mesh = vec![a];
    for index in 1..ROOM_CAPACITY {
        mesh.push(Session::spawn(join(profile(index))?, || {}));
    }
    for session in &mut mesh {
        wait_for_media(session, ROOM_CAPACITY - 1, Route::Direct).await?;
        timeout(
            Duration::from_secs(8),
            session.chat.wait_for(|chat| {
                let messages = chat.history.messages();
                messages.len() == 2 && messages[1].content.image.is_some()
            }),
        )
        .await??;
    }
    let mut overflow = Session::spawn(join(profile(ROOM_CAPACITY))?, || {});
    let rejected = timeout(
        Duration::from_secs(8),
        overflow.status.wait_for(|status| status.error.is_some()),
    )
    .await??;
    ensure!(
        rejected.error.as_deref() == Some("The room is full"),
        "Unexpected result for seventh participant"
    );
    drop(rejected);
    drop(overflow);
    println!("Late joiners received both messages in the temporary room history");

    let host = mesh[0].status.borrow().own_id.context("Missing host ID")?;
    mesh[0].control().share(true);
    let mut leaving = mesh.pop().context("Missing participant to reconnect")?;
    let old_id = leaving
        .status
        .borrow()
        .own_id
        .context("Missing participant ID")?;
    timeout(
        Duration::from_secs(8),
        leaving
            .status
            .wait_for(|status| status.sharing.contains(&host)),
    )
    .await??;
    leaving.shutdown().await;
    let mut returned = Session::spawn(join(profile(ROOM_CAPACITY - 1))?, || {});
    wait_for_media(&mut returned, ROOM_CAPACITY - 1, Route::Direct).await?;
    timeout(
        Duration::from_secs(8),
        returned
            .status
            .wait_for(|status| status.sharing.contains(&host)),
    )
    .await??;
    timeout(
        Duration::from_secs(8),
        returned
            .chat
            .wait_for(|chat| chat.history.messages().len() == 2),
    )
    .await??;
    let replacement_id = returned
        .status
        .borrow()
        .own_id
        .context("Missing reconnected participant ID")?;
    ensure!(
        replacement_id != old_id,
        "Reconnection reused the old connection"
    );
    for session in &mut mesh {
        timeout(
            Duration::from_secs(8),
            session.status.wait_for(|status| {
                status.routes.len() == ROOM_CAPACITY - 1
                    && status.routes.contains_key(&replacement_id)
            }),
        )
        .await??;
    }
    mesh[0].control().share(false);
    mesh.push(returned);
    println!("Rejoined a full room with chat history and the current screen share announcement");
    verify_mesh(mesh).await
}

async fn verify_chat(a: &mut Session, b: &mut Session) -> Result<()> {
    let chat = |session: &Session| session.chat.borrow().available;
    ensure!(chat(a) && chat(b), "Room chat negotiation failed");
    ensure!(
        a.control().post_chat(1, ChatContent::default()),
        "Could not queue invalid-post probe"
    );
    timeout(
        Duration::from_secs(8),
        a.chat
            .wait_for(|state| state.receipt == Some((1, Err(ChatReject::Invalid)))),
    )
    .await??;
    let text = "Проверка комнатного чата";
    ensure!(
        a.control().post_chat(
            2,
            ChatContent {
                text: text.into(),
                image: None
            }
        ),
        "Could not queue text probe"
    );
    {
        let state = timeout(
            Duration::from_secs(8),
            b.chat.wait_for(|state| state.history.messages().len() == 1),
        )
        .await??;
        let message = &state.history.messages()[0];
        ensure!(
            message.author == profile(0) && message.sent_at > 0 && message.content.text == text,
            "Unexpected received text or metadata"
        );
    }
    let image = crate::chat::prepare_bytes(include_bytes!("../../../assets/bunker-emoji.png"))
        .map_err(|_| anyhow::anyhow!("Could not prepare the test PNG attachment"))?;
    let jpeg = image.jpeg.clone();
    ensure!(
        b.control().post_chat(
            3,
            ChatContent {
                text: String::new(),
                image: Some(image)
            }
        ),
        "Could not queue image probe"
    );
    let state = timeout(
        Duration::from_secs(8),
        a.chat.wait_for(|state| state.history.messages().len() == 2),
    )
    .await??;
    let message = &state.history.messages()[1];
    ensure!(
        message.id > state.history.messages()[0].id
            && message.author == profile(1)
            && message
                .content
                .image
                .as_ref()
                .is_some_and(|image| image.jpeg == jpeg),
        "Unexpected received image or metadata"
    );
    println!("WSS chat delivered Russian text, server timestamps, authors and the same JPEG bytes");
    Ok(())
}

fn profile(index: usize) -> Profile {
    Profile {
        name: format!("Probe {index}"),
        avatar: Some(AVATARS[index].into()),
    }
}

async fn verify_mesh(mut sessions: Vec<Session>) -> Result<()> {
    let own_ids: Vec<_> = sessions
        .iter()
        .map(|session| session.status.borrow().own_id.unwrap())
        .collect();
    let frequencies: Vec<_> = (0..ROOM_CAPACITY)
        .map(|i| 330.0 + i as f64 * 62.0)
        .collect();
    let mut encoders = (0..ROOM_CAPACITY)
        .map(|_| Encoder::new())
        .collect::<Result<Vec<_>>>()?;
    let mut meters = vec![];
    for (receiver, session) in sessions.iter().enumerate() {
        let status = session.status.borrow();
        let mut incoming = BTreeMap::new();
        for (index, &id) in own_ids.iter().enumerate() {
            ensure!(
                status
                    .members
                    .iter()
                    .any(|member| member.id == id && member.profile == profile(index)),
                "Invalid mesh profile"
            );
            if index != receiver {
                incoming.insert(id, Meter::new(Some(frequencies[index]))?);
            }
        }
        meters.push(incoming);
    }

    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    for frame in 0..120 {
        ticker.tick().await;
        for (index, session) in sessions.iter_mut().enumerate() {
            let pcm = tone(frame, frequencies[index]);
            session
                .transmit
                .try_send(encode(&mut encoders[index], &pcm)?)?;
            while let Ok(packet) = session.received.try_recv() {
                if let Some(meter) = meters[index].get_mut(&packet.peer) {
                    meter.record(packet, None)?;
                }
            }
        }
    }
    for meter in meters.iter().flat_map(|incoming| incoming.values()) {
        ensure!(
            meter.samples >= RATE as usize * 2
                && meter.tone_amplitude / meter.samples as f64 > 0.03,
            "Missing expected audio in one mesh direction"
        );
    }
    println!(
        "6 participants, 15 direct ICE pairs, 30 verified audio directions; invalid avatar and seventh join rejected"
    );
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

async fn wait_for_media(session: &mut Session, peers: usize, route: Route) -> Result<()> {
    let status = timeout(
        Duration::from_secs(32),
        session.status.wait_for(|status| {
            status.routes.len() == peers || !status.failed.is_empty() || status.error.is_some()
        }),
    )
    .await??;
    if let Some(error) = &status.error {
        bail!("{error}")
    }
    if let Some(error) = status.peer_errors.values().next() {
        for (peer, stats) in &status.stats {
            let count_relay = |candidates: &[String]| {
                candidates
                    .iter()
                    .filter(|value| value.starts_with("Relay "))
                    .count()
            };
            eprintln!(
                "ICE {}, relay candidates local={} remote={}, SDP sent={} recv={}",
                stats.ice.connection,
                count_relay(&stats.ice.local),
                count_relay(&stats.ice.remote),
                status.sdp.get(peer).map_or(0, |count| count.sent),
                status.sdp.get(peer).map_or(0, |count| count.recv),
            );
            for pair in &stats.ice.pairs {
                eprintln!("ICE pair {pair}");
            }
        }
        bail!("{error}");
    }
    ensure!(
        status.routes.len() == peers && status.routes.values().all(|selected| *selected == route),
        "ICE did not select the expected media route"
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
        mut playback: Option<&mut PlaybackDevice>,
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
            if let Some(playback) = playback.as_mut()
                && playback.samples.slots() >= pcm.len()
            {
                for &sample in pcm {
                    let _ = playback.samples.push(sample);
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

pub async fn wss(endpoint: &str) -> Result<()> {
    let options = Options {
        server: server_url(endpoint)?,
        trusted_ca: None,
        stun: None,
        turn: None,
        relay_only: false,
        hello: ClientMessage::Create {
            profile: profile(0),
        },
    };
    let mut session = Session::spawn(options, || {});
    let linked = timeout(
        Duration::from_secs(20),
        session
            .status
            .wait_for(|status| status.link.is_some() || status.error.is_some()),
    )
    .await??;
    if let Some(error) = &linked.error {
        bail!("{error}");
    }
    println!(
        "WSS linked with webpki roots: {}",
        linked.link.clone().unwrap()
    );
    Ok(())
}

pub fn encode_load(seconds: u64) -> Result<()> {
    let (source_w, source_h) = (2560_usize, 1440_usize);
    let target = (1920_u32, 1080_u32);
    let mut source = vec![0_u8; source_w * source_h * 4];
    for y in 0..source_h {
        for x in 0..source_w {
            let pixel = &mut source[(y * source_w + x) * 4..];
            pixel[0] = (y % 256) as u8;
            pixel[1] = (x % 256) as u8;
            pixel[2] = 128;
            pixel[3] = 255;
        }
    }
    let mut encoder = bunker_media::Encoder::new(10_000_000, 60)?;
    let mut scaler = bunker_media::Scaler::new();
    let period = Duration::from_secs_f64(1.0 / 60.0);
    let start = std::time::Instant::now();
    let mut next = start;
    let mut frames = 0_u64;
    let mut bytes = 0_u64;
    let mut scale_ns = 0_u128;
    let mut encode_ns = 0_u128;
    while start.elapsed() < Duration::from_secs(seconds) {
        let band = (frames as usize * 7) % source_h;
        for y in band..(band + 64).min(source_h) {
            for x in 0..source_w {
                let pixel = &mut source[(y * source_w + x) * 4..];
                pixel[0] = ((y + frames as usize) % 256) as u8;
                pixel[1] = ((x + frames as usize) % 256) as u8;
            }
        }
        let t0 = std::time::Instant::now();
        let scaled = scaler.scale(&source, source_w as u32, source_h as u32, target)?;
        let t1 = std::time::Instant::now();
        let unit = encoder.encode(scaled, target.0, target.1)?;
        let t2 = std::time::Instant::now();
        scale_ns += (t1 - t0).as_nanos();
        encode_ns += (t2 - t1).as_nanos();
        if let Some(unit) = unit {
            bytes += unit.len() as u64;
        }
        frames += 1;
        next += period;
        let now = std::time::Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let fps = frames as f64 / elapsed;
    println!(
        "1080p60 software: frames={frames} fps={fps:.1} scale_ms={:.2} encode_ms={:.2} bitrate_Mbps={:.2}",
        scale_ns as f64 / frames as f64 / 1e6,
        encode_ns as f64 / frames as f64 / 1e6,
        bytes as f64 * 8.0 / elapsed / 1e6
    );
    ensure!(fps > 55.0, "Software encode cannot sustain 60 fps");
    Ok(())
}

pub fn system_audio(seconds: u64, output: Option<&str>) -> Result<()> {
    let mut system = bunker_capture::start_system_audio(output)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    let mut samples = 0_usize;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        if let Some(error) = system.error.lock().unwrap().clone() {
            bail!(error);
        }
        samples += system.capture.slots().min(FRAME);
        let _ = next_frame(&mut system.capture);
    }
    println!("Sink monitor samples={samples}");
    ensure!(
        samples >= RATE as usize,
        "No sustained sink monitor capture"
    );
    Ok(())
}

pub async fn video(endpoint: &str, ca: PathBuf, relay_only: bool) -> Result<()> {
    let turn = if relay_only {
        let (_, settings) = settings_path()?;
        Some((
            settings.turn.context("Missing TURN URL in profile")?,
            settings
                .turn_user
                .context("Missing TURN username in profile")?,
            settings
                .turn_pass
                .context("Missing TURN password in profile")?,
        ))
    } else {
        None
    };
    let options = |hello| -> Result<_> {
        Ok(Options {
            server: server_url(endpoint)?,
            trusted_ca: Some(ca.clone()),
            stun: None,
            turn: turn.clone(),
            relay_only,
            hello,
        })
    };
    let mut a = Session::spawn(
        options(ClientMessage::Create {
            profile: profile(0),
        })?,
        || {},
    );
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
        options(ClientMessage::Join {
            profile: profile(1),
            token: invitation.token,
        })?,
        || {},
    );
    let route = if relay_only {
        Route::Relayed
    } else {
        Route::Direct
    };
    let (a_route, b_route) = tokio::join!(
        wait_for_media(&mut a, 1, route),
        wait_for_media(&mut b, 1, route),
    );
    a_route?;
    b_route?;
    println!(
        "Both clients selected {}",
        if relay_only { "Relayed" } else { "Direct" }
    );
    let a_id = a.status.borrow().own_id.unwrap();
    let b_id = b.status.borrow().own_id.unwrap();

    let (width, height) = (320_usize, 240_usize);
    let mut bgra = vec![0_u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let pixel = &mut bgra[(y * width + x) * 4..];
            pixel[0] = (x % 256) as u8;
            pixel[1] = (y % 256) as u8;
            pixel[2] = 96;
            pixel[3] = 255;
        }
    }
    let mut encoder = bunker_media::Encoder::new(2_000_000, 25)?;
    let send_frames =
        |encoder: &mut bunker_media::Encoder, session: &Session, count: usize| -> Result<()> {
            for _ in 0..count {
                if let Some(unit) = encoder.encode(&bgra, width as u32, height as u32)? {
                    session.video.try_send(Bytes::from(unit))?;
                }
                std::thread::sleep(Duration::from_millis(33));
            }
            Ok(())
        };

    a.control().share(true);
    timeout(
        Duration::from_secs(8),
        b.status.wait_for(|status| status.sharing.contains(&a_id)),
    )
    .await??;
    send_frames(&mut encoder, &a, 10)?;
    ensure!(
        b.video_received.try_recv().is_err(),
        "Video flowed before the viewer subscribed"
    );
    println!("Sharing announced; no video before subscribe");

    b.control().watch(a_id, true);
    timeout(
        Duration::from_secs(8),
        a.status.wait_for(|status| status.watchers.contains(&b_id)),
    )
    .await??;
    encoder.force_keyframe();
    let mut decoder = bunker_media::Decoder::new()?;
    let mut decoded = None;
    let mut units = 0;
    let mut frames_decoded = 0;
    let mut video_errors = 0;
    let mut voice_a = Encoder::new()?;
    let mut voice_b = Encoder::new()?;
    let mut system = Encoder::new()?;
    let mut a_to_b = Meter::new(Some(329.63))?;
    let mut b_to_a = Meter::new(Some(523.25))?;
    let mut system_to_b = Meter::new(Some(660.0))?;
    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let startup_keyframe_tick =
        usize::try_from(crate::video::STARTUP_KEYFRAME_DELAY.as_millis() / FRAME_TIME.as_millis())?;
    for frame in 0..130 {
        ticker.tick().await;
        if frame == startup_keyframe_tick {
            encoder.force_keyframe();
        }
        a.transmit
            .try_send(encode(&mut voice_a, &tone(frame, 329.63))?)?;
        b.transmit
            .try_send(encode(&mut voice_b, &tone(frame, 523.25))?)?;
        a.system
            .try_send(encode(&mut system, &tone(frame, 660.0))?)?;
        if frame % 2 == 0
            && let Some(unit) = encoder.encode(&bgra, width as u32, height as u32)?
        {
            a.video.try_send(Bytes::from(unit))?;
        }
        while let Ok(packet) = b.video_received.try_recv() {
            units += 1;
            match decoder.decode(&packet.data) {
                Ok(Some(frame)) => {
                    frames_decoded += 1;
                    decoded = Some(frame);
                }
                Ok(None) => {}
                Err(_) => video_errors += 1,
            }
        }
        while let Ok(packet) = a.received.try_recv() {
            b_to_a.record(packet, None)?;
        }
        while let Ok(packet) = b.received.try_recv() {
            a_to_b.record(packet, None)?;
        }
        while let Ok(packet) = b.system_received.try_recv() {
            system_to_b.record(packet, None)?;
        }
    }
    a_to_b.verify("Voice A → B")?;
    b_to_a.verify("Voice B → A")?;
    system_to_b.verify("System audio A → B")?;
    ensure!(
        units >= 20,
        "Too few H264 access units reached the viewer: {units}"
    );
    ensure!(
        frames_decoded >= 45,
        "Only {frames_decoded} video frames decoded from {units} access units ({video_errors} decoder errors)"
    );
    let frame = decoded.context("No decoded video frame")?;
    assert_eq!(
        (frame.width as usize, frame.height as usize),
        (width, height)
    );
    let mut error = 0_u64;
    let (got, _) = frame.data.as_chunks::<4>();
    let (want, _) = bgra.as_chunks::<4>();
    for (got, want) in got.iter().zip(want) {
        error += u64::from(got[0].abs_diff(want[2]));
        error += u64::from(got[1].abs_diff(want[1]));
        error += u64::from(got[2].abs_diff(want[0]));
    }
    let mean = error as f64 / (width * height * 3) as f64;
    ensure!(mean < 12.0, "Decoded video diverged: mean error {mean}");
    println!(
        "Viewer decoded {frames_decoded} frames from {units} H264 access units, mean error {mean:.2}, decoder errors {video_errors}"
    );

    b.control().watch(a_id, false);
    timeout(
        Duration::from_secs(8),
        a.status.wait_for(|status| !status.watchers.contains(&b_id)),
    )
    .await??;
    tokio::time::sleep(Duration::from_millis(250)).await;
    while b.video_received.try_recv().is_ok() {}
    while b.system_received.try_recv().is_ok() {}
    send_frames(&mut encoder, &a, 10)?;
    a.system.try_send(encode(&mut system, &tone(0, 660.0))?)?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    ensure!(
        b.video_received.try_recv().is_err(),
        "Video kept flowing after unsubscribe"
    );
    ensure!(
        b.system_received.try_recv().is_err(),
        "System audio kept flowing after unsubscribe"
    );
    a.control().share(false);
    timeout(
        Duration::from_secs(8),
        b.status.wait_for(|status| !status.sharing.contains(&a_id)),
    )
    .await??;
    println!("Unsubscribe stopped video and system audio; sharing announcement withdrawn");
    Ok(())
}

pub async fn capture(seconds: u64) -> Result<()> {
    let grant = bunker_capture::request().await?;
    println!("Capture granted {}", grant.description());
    let capture = bunker_capture::start(grant)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    let mut frames = 0_u64;
    let mut bytes = 0_u64;
    let mut started = None;
    let mut last = None;
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match capture.events.recv_timeout(remaining) {
            Ok(bunker_capture::Event::Format(format)) => println!(
                "Negotiated {}x{} {} {}/{} fps",
                format.width,
                format.height,
                format.format.name(),
                format.framerate.0,
                format.framerate.1
            ),
            Ok(bunker_capture::Event::Frame(frame)) => {
                started.get_or_insert_with(std::time::Instant::now);
                frames += 1;
                bytes += frame.data.len() as u64;
                last = Some(frame);
            }
            Ok(bunker_capture::Event::Error(error)) => bail!(error),
            Ok(bunker_capture::Event::Ended) => break,
            Err(_) => break,
        }
    }
    let frame = last.context("No frames captured")?;
    let elapsed = started.unwrap().elapsed().as_secs_f64().max(0.001);
    let fps = frames as f64 / elapsed;
    println!(
        "Captured frames={frames} fps={fps:.1} copy_MBps={:.1} format={} buffer={:?} {}x{} stride={}",
        bytes as f64 / elapsed / 1e6,
        frame.format.name(),
        frame.buffer,
        frame.width,
        frame.height,
        frame.stride
    );
    ensure!(fps > 1.0, "Capture stalled");
    Ok(())
}

pub fn settings_path() -> Result<(PathBuf, Settings)> {
    let path = Settings::path()?;
    let settings = Settings::load(&path)?;
    Ok((path, settings))
}
