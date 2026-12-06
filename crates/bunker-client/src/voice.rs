use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use anyhow::Result;
use bunker_audio::{
    Controls, Decoder, Devices, Encoder, FRAME, FRAME_TIME, Gate, PcmFrame, next_frame, rms,
};
use bunker_core::{AudioSettings, VoiceMode};
use bunker_network::{Options, Session, Status};
use bytes::Bytes;
use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;

#[derive(Default, PartialEq, Clone)]
pub struct Levels {
    pub input_percent: u8,
    pub speaking: BTreeSet<u64>,
    pub backend: &'static str,
    pub device_error: Option<String>,
}

#[derive(Clone, Copy)]
pub struct VideoStats {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub kbps: f32,
    last: Option<Instant>,
}

pub struct MemberVolume {
    pub gain: f32,
    pub muted: bool,
    pub system_gain: f32,
    pub system_muted: bool,
}

impl Default for MemberVolume {
    fn default() -> Self {
        Self {
            gain: 1.0,
            muted: false,
            system_gain: 1.0,
            system_muted: false,
        }
    }
}

pub struct Call {
    pub state: watch::Receiver<Status>,
    pub levels: watch::Receiver<Levels>,
    pub controls: Arc<Controls>,
    pub gains: Arc<Mutex<BTreeMap<u64, MemberVolume>>>,
    pub control: bunker_network::Control,
    pub video: Arc<Mutex<BTreeMap<u64, Arc<bunker_media::RgbaFrame>>>>,
    pub video_stats: Arc<Mutex<BTreeMap<u64, VideoStats>>>,
    cancel: CancellationToken,
}

struct AudioState {
    levels: watch::Sender<Levels>,
    controls: Arc<Controls>,
    gains: Arc<Mutex<BTreeMap<u64, MemberVolume>>>,
    settings: AudioSettings,
}

impl Call {
    pub fn spawn(
        runtime: &tokio::runtime::Runtime,
        options: Options,
        settings: AudioSettings,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let controls = Arc::new(Controls::default());
        controls.muted.store(true, Relaxed);
        let gains = Arc::new(Mutex::new(BTreeMap::new()));
        let (level_tx, levels) = watch::channel(Levels::default());
        let audio = AudioState {
            levels: level_tx,
            controls: controls.clone(),
            gains: gains.clone(),
            settings,
        };
        let (updates, state) = watch::channel(Status::default());
        let session = {
            let _enter = runtime.enter();
            Session::spawn(options, || {})
        };
        let control = session.control();
        let video = Arc::new(Mutex::new(BTreeMap::new()));
        let thread_video = video.clone();
        let video_stats = Arc::new(Mutex::new(BTreeMap::new()));
        let thread_stats = video_stats.clone();
        let runtime = runtime.handle().clone();
        std::thread::Builder::new()
            .name("bunker-voice".into())
            .spawn(move || {
                let result = runtime.block_on(run(
                    session,
                    &updates,
                    &wake,
                    audio,
                    stop,
                    thread_video,
                    thread_stats,
                ));
                if let Err(error) = result {
                    updates.send_modify(|status| {
                        status.routes.clear();
                        status.error = Some(format!("{error:#}"));
                    });
                    wake();
                }
            })?;
        Ok(Self {
            state,
            levels,
            controls,
            gains,
            control,
            video,
            video_stats,
            cancel,
        })
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl AudioState {
    fn open(&self) -> Result<Devices> {
        Devices::open(
            self.controls.clone(),
            self.settings.input.as_deref(),
            self.settings.output.as_deref(),
        )
    }
}

struct Source {
    decoder: Decoder,
    frames: VecDeque<PcmFrame>,
    last_spoken: Option<Instant>,
}

async fn run(
    mut session: Session,
    updates: &watch::Sender<Status>,
    wake: &impl Fn(),
    audio: AudioState,
    stop: CancellationToken,
    video: Arc<Mutex<BTreeMap<u64, Arc<bunker_media::RgbaFrame>>>>,
    video_stats: Arc<Mutex<BTreeMap<u64, VideoStats>>>,
) -> Result<()> {
    let (mut devices, mut device_error) = match audio.open() {
        Ok(devices) => (Some(devices), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    if stop.is_cancelled() {
        return Ok(());
    }
    let mut encoder = Encoder::new()?;
    let mut sources = BTreeMap::<u64, Source>::new();
    let mut system_sources = BTreeMap::<u64, Source>::new();
    let mut video_decoders = BTreeMap::<u64, bunker_media::Decoder>::new();
    let mut gate = Gate::new(audio.settings.threshold_db);
    let mut data = [0; 1275];
    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut meter = interval(Duration::from_millis(100));
    meter.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut microphone = 0.0_f32;
    let mut reconnect = devices.is_none().then(Instant::now);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            changed = session.status.changed() => {
                changed?;
                let state = session.status.borrow_and_update().clone();
                sources.retain(|id, _| state.routes.contains_key(id));
                system_sources.retain(|id, _| state.routes.contains_key(id));
                video_decoders.retain(|id, _| state.routes.contains_key(id));
                video.lock().unwrap().retain(|id, _| state.routes.contains_key(id));
                video_stats.lock().unwrap().retain(|id, _| state.routes.contains_key(id));
                audio.gains.lock().unwrap().retain(|id, _| state.members.iter().any(|member| member.id == *id));
                let failed = state.error.is_some();
                updates.send_replace(state);
                wake();
                if failed { return Ok(()) }
            }
            _ = ticker.tick() => {
                if let Some(error) = devices.as_mut().and_then(Devices::take_error) {
                    device_error = Some(format!("{error:#}"));
                    devices = None;
                    reconnect = Some(Instant::now());
                    gate.reset();
                }
                if reconnect.is_some_and(|since| since.elapsed() >= Duration::from_secs(2)) {
                    reconnect = Some(Instant::now());
                    match audio.open() {
                        Ok(reopened) => {
                            devices = Some(reopened);
                            device_error = None;
                            reconnect = None;
                        }
                        Err(error) => device_error = Some(format!("{error:#}")),
                    }
                }
                let mut pcm = devices.as_mut().map_or([0.0; FRAME], |device| next_frame(&mut device.capture));
                for sample in &mut pcm { *sample = (*sample * audio.settings.input_gain).clamp(-1.0, 1.0); }
                let level = rms(&pcm);
                microphone = microphone.max(level);
                if audio.controls.muted.load(Relaxed)
                    || audio.settings.mode == VoiceMode::PushToTalk && !audio.controls.ptt.load(Relaxed)
                {
                    gate.reset();
                    pcm.fill(0.0);
                } else if audio.settings.mode == VoiceMode::Activity {
                    pcm = gate.apply(pcm, level);
                }
                if !session.status.borrow().routes.is_empty()
                    && let Ok(permit) = session.transmit.try_reserve()
                {
                    let count = encoder.encode(&pcm, &mut data)?;
                    permit.send(Bytes::copy_from_slice(&data[..count]));
                }
                let mut mixed = [0.0_f32; FRAME];
                let gains = audio.gains.lock().unwrap();
                for (&id, source) in &mut sources {
                    if let Some(frame) = source.frames.pop_front() {
                        let gain = gains.get(&id).map_or(1.0, |volume| if volume.muted { 0.0 } else { volume.gain }) * audio.settings.output_gain;
                        for (out, sample) in mixed.iter_mut().zip(frame) { *out += sample * gain; }
                    }
                }
                for (&id, source) in &mut system_sources {
                    if let Some(frame) = source.frames.pop_front() {
                        let gain = gains.get(&id).map_or(1.0, |volume| {
                            if volume.system_muted { 0.0 } else { volume.system_gain }
                        }) * audio.settings.output_gain;
                        for (out, sample) in mixed.iter_mut().zip(frame) { *out += sample * gain; }
                    }
                }
                drop(gains);
                if let Some(devices) = devices.as_mut() && devices.playback.slots() >= FRAME {
                    for sample in mixed { let _ = devices.playback.push(sample.clamp(-1.0, 1.0)); }
                }
            }
            Some(packet) = session.system_received.recv() => {
                if !session.status.borrow().routes.contains_key(&packet.peer) { continue }
                if let std::collections::btree_map::Entry::Vacant(slot) = system_sources.entry(packet.peer) {
                    slot.insert(Source { decoder: Decoder::new()?, frames: VecDeque::with_capacity(4), last_spoken: None });
                }
                let source = system_sources.get_mut(&packet.peer).unwrap();
                let _ = source.decoder.receive(packet.sequence, &packet.data, |pcm| {
                    if let Ok(frame) = <PcmFrame>::try_from(pcm) {
                        if source.frames.len() == 4 { source.frames.pop_front(); }
                        source.frames.push_back(frame);
                    }
                });
            }
            Some(packet) = session.video_received.recv() => {
                if !session.status.borrow().routes.contains_key(&packet.peer) { continue }
                let decoder = match video_decoders.entry(packet.peer) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        match bunker_media::Decoder::new() {
                            Ok(decoder) => slot.insert(decoder),
                            Err(_) => continue,
                        }
                    }
                };
                if let Ok(Some(frame)) = decoder.decode(&packet.data) {
                    let mut stats = video_stats.lock().unwrap();
                    let entry = stats.entry(packet.peer).or_insert(VideoStats {
                        width: frame.width,
                        height: frame.height,
                        fps: 0.0,
                        kbps: 0.0,
                        last: None,
                    });
                    entry.width = frame.width;
                    entry.height = frame.height;
                    let now = Instant::now();
                    if let Some(last) = entry.last {
                        let dt = now.duration_since(last).as_secs_f32().max(0.001);
                        let instant_fps = 1.0 / dt;
                        entry.fps = if entry.fps == 0.0 {
                            instant_fps
                        } else {
                            entry.fps * 0.8 + instant_fps * 0.2
                        };
                        let instant_kbps = packet.data.len() as f32 * 8.0 / dt / 1000.0;
                        entry.kbps = entry.kbps * 0.8 + instant_kbps * 0.2;
                    }
                    entry.last = Some(now);
                    drop(stats);
                    video.lock().unwrap().insert(packet.peer, Arc::new(frame));
                    wake();
                }
            }
            Some(packet) = session.received.recv() => {
                if !session.status.borrow().routes.contains_key(&packet.peer) { continue }
                if let std::collections::btree_map::Entry::Vacant(slot) = sources.entry(packet.peer) {
                    slot.insert(Source { decoder: Decoder::new()?, frames: VecDeque::with_capacity(4), last_spoken: None });
                }
                let source = sources.get_mut(&packet.peer).unwrap();
                let _ = source.decoder.receive(packet.sequence, &packet.data, |pcm| {
                    if rms(pcm) >= 0.012 {
                        source.last_spoken = Some(Instant::now());
                    }
                    if let Ok(frame) = <PcmFrame>::try_from(pcm) {
                        if source.frames.len() == 4 { source.frames.pop_front(); }
                        source.frames.push_back(frame);
                    }
                });
            }
            _ = meter.tick() => {
                let input_percent = (100.0 * ((20.0 * microphone.max(0.0001).log10() + 70.0) / 70.0).clamp(0.0, 1.0)) as u8;
                microphone = 0.0;
                let speaking = sources.iter().filter_map(|(&id, source)| {
                    source.last_spoken.filter(|time| time.elapsed() < Duration::from_millis(300)).map(|_| id)
                }).collect();
                let new = Levels {
                    input_percent,
                    speaking,
                    backend: devices.as_ref().map_or("", |device| device.backend),
                    device_error: device_error.clone(),
                };
                if *audio.levels.borrow() != new {
                    audio.levels.send_replace(new);
                    wake();
                }
            }
        }
    }
}

pub struct MicTest {
    pub level: watch::Receiver<Result<u8, String>>,
    pub listen: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
}

impl MicTest {
    pub fn start(settings: AudioSettings, wake: impl Fn() + Send + 'static) -> Result<Self> {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let listen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let echo = listen.clone();
        let (updates, level) = watch::channel(Ok(0));
        std::thread::Builder::new()
            .name("bunker-mic-test".into())
            .spawn(move || {
                let controls = Arc::new(Controls::default());
                let mut devices = match Devices::open(
                    controls.clone(),
                    settings.input.as_deref(),
                    settings.output.as_deref(),
                ) {
                    Ok(devices) => devices,
                    Err(error) => {
                        let _ = updates.send_replace(Err(format!("{error:#}")));
                        wake();
                        return;
                    }
                };
                let mut frame = 0;
                let mut peak = 0.0_f32;
                while !stop.is_cancelled() {
                    if let Some(error) = devices.take_error() {
                        let _ = updates.send_replace(Err(format!("{error:#}")));
                        wake();
                        break;
                    }
                    std::thread::sleep(FRAME_TIME);
                    let mut pcm = next_frame(&mut devices.capture);
                    for sample in &mut pcm {
                        *sample = (*sample * settings.input_gain).clamp(-1.0, 1.0);
                    }
                    peak = peak.max(rms(&pcm));
                    let enabled = echo.load(Relaxed);
                    controls.deafened.store(!enabled, Relaxed);
                    if enabled && devices.playback.slots() >= FRAME {
                        for sample in pcm {
                            let _ = devices
                                .playback
                                .push((sample * settings.output_gain).clamp(-1.0, 1.0));
                        }
                    }
                    frame += 1;
                    if frame % 5 == 0 {
                        let _ = updates.send_replace(Ok((peak.sqrt() * 100.0) as u8));
                        peak = 0.0;
                        wake();
                    }
                }
            })?;
        Ok(Self {
            level,
            listen,
            cancel,
        })
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
