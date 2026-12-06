use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::pending,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use anyhow::Result;
use bunker_audio::{
    AudioStream, CaptureDevice, Controls, Decoder, Encoder, FRAME, FRAME_TIME, Gate, PcmFrame,
    PlaybackDevice, next_frame, rms,
};
use bunker_core::{AudioSettings, VoiceMode};
use bunker_network::{Options, Session, Status};
use bytes::Bytes;
use tokio::{
    sync::{mpsc, watch},
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;

#[derive(Default, PartialEq, Clone)]
pub struct Levels {
    pub input_percent: u8,
    pub own_speaking: bool,
    pub speaking: BTreeSet<u64>,
    pub backend: &'static str,
    pub input_error: Option<String>,
    pub output_error: Option<String>,
}

#[derive(Clone, Copy)]
pub struct VideoStats {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub kbps: f32,
    pub last: Option<Instant>,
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
    pub audio_settings: watch::Sender<AudioSettings>,
    cancel: CancellationToken,
    closed: watch::Receiver<bool>,
}

#[derive(Clone, Copy)]
pub struct LocalAudio {
    pub muted: bool,
    pub deafened: bool,
}

impl Default for LocalAudio {
    fn default() -> Self {
        Self {
            muted: true,
            deafened: false,
        }
    }
}

struct AudioState {
    levels: watch::Sender<Levels>,
    controls: Arc<Controls>,
    gains: Arc<Mutex<BTreeMap<u64, MemberVolume>>>,
    settings: watch::Receiver<AudioSettings>,
}

impl Call {
    pub fn spawn(
        runtime: &tokio::runtime::Runtime,
        options: Options,
        settings: AudioSettings,
        local: LocalAudio,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let controls = Arc::new(Controls::default());
        controls.muted.store(local.muted, Relaxed);
        controls.deafened.store(local.deafened, Relaxed);
        let gains = Arc::new(Mutex::new(BTreeMap::new()));
        let (level_tx, levels) = watch::channel(Levels::default());
        let (audio_settings, audio_config) = watch::channel(settings);
        let audio = AudioState {
            levels: level_tx,
            controls: controls.clone(),
            gains: gains.clone(),
            settings: audio_config,
        };
        let (updates, state) = watch::channel(Status::default());
        let (finished, closed) = watch::channel(false);
        let wake = Arc::new(wake);
        let network_wake = wake.clone();
        let mut session = {
            let _enter = runtime.enter();
            Session::spawn(options, move || network_wake())
        };
        let control = session.control();
        let video_packets = std::mem::replace(&mut session.video_received, mpsc::channel(1).1);
        let video_status = session.status.clone();
        let video = Arc::new(Mutex::new(BTreeMap::new()));
        let thread_video = video.clone();
        let video_stats = Arc::new(Mutex::new(BTreeMap::new()));
        let thread_stats = video_stats.clone();
        let runtime = runtime.handle().clone();
        std::thread::Builder::new()
            .name("bunker-voice".into())
            .spawn(move || {
                let result = std::thread::scope(|scope| {
                    let close = stop.clone().drop_guard();
                    let video_stop = stop.clone();
                    let video_runtime = runtime.clone();
                    let video_wake = &*wake;
                    scope.spawn(move || {
                        video_runtime.block_on(receive_video(
                            video_packets,
                            video_status,
                            video_stop,
                            thread_video,
                            thread_stats,
                            video_wake,
                        ));
                    });
                    let result = runtime.block_on(run(&mut session, &updates, &*wake, audio, stop));
                    drop(close);
                    runtime.block_on(session.shutdown());
                    result
                });
                if let Err(error) = result {
                    updates.send_modify(|status| {
                        status.routes.clear();
                        status.error = Some(format!("{error:#}"));
                    });
                }
                finished.send_replace(true);
                wake();
            })?;
        Ok(Self {
            state,
            levels,
            controls,
            gains,
            control,
            video,
            video_stats,
            audio_settings,
            cancel,
            closed,
        })
    }

    pub fn close(&self) {
        self.cancel.cancel();
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.closed.has_changed().is_err()
    }

    pub fn local_audio(&self) -> LocalAudio {
        LocalAudio {
            muted: self.controls.muted.load(Relaxed),
            deafened: self.controls.deafened.load(Relaxed),
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct DeviceRecovery<T> {
    stream: Option<AudioStream<T>>,
    error: Option<String>,
    retry_at: Instant,
}

impl<T> DeviceRecovery<T> {
    fn new() -> Self {
        Self {
            stream: None,
            error: None,
            retry_at: Instant::now(),
        }
    }

    fn poll(&mut self, open: impl FnOnce() -> Result<AudioStream<T>>) {
        let now = Instant::now();
        if let Some(error) = self.stream.as_mut().and_then(AudioStream::take_error) {
            self.error = Some(error.to_string());
            self.stream = None;
            self.retry_at = now + Duration::from_secs(2);
        }
        if self.stream.is_none() && now >= self.retry_at {
            match open() {
                Ok(stream) => {
                    self.stream = Some(stream);
                    self.error = None;
                }
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                    self.retry_at = Instant::now() + Duration::from_secs(2);
                }
            }
        }
    }
}

struct Source {
    decoder: Decoder,
    frames: VecDeque<PcmFrame>,
    buffered: bool,
    last_spoken: Option<Instant>,
}

impl Source {
    fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new()?,
            frames: VecDeque::with_capacity(4),
            buffered: false,
            last_spoken: None,
        })
    }

    fn next_frame(&mut self) -> Option<PcmFrame> {
        // Keep one spare 20 ms frame when starting or recovering from starvation.
        self.buffered = self.frames.len() >= 2 || self.buffered && !self.frames.is_empty();
        if self.buffered {
            self.frames.pop_front()
        } else {
            None
        }
    }
}

async fn run(
    session: &mut Session,
    updates: &watch::Sender<Status>,
    wake: &impl Fn(),
    mut audio: AudioState,
    stop: CancellationToken,
) -> Result<()> {
    let mut input = DeviceRecovery::new();
    let mut output = DeviceRecovery::new();
    let mut encoder = Encoder::new()?;
    let mut sources = BTreeMap::<u64, Source>::new();
    let mut system_sources = BTreeMap::<u64, Source>::new();
    let mut settings = audio.settings.borrow_and_update().clone();
    let mut gate = Gate::new(settings.threshold_db);
    let mut data = [0; 1275];
    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut meter = interval(Duration::from_millis(100));
    meter.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut microphone = 0.0_f32;
    let mut last_spoken = None;
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            changed = audio.settings.changed() => {
                changed?;
                let updated = audio.settings.borrow_and_update().clone();
                if updated.input != settings.input {
                    input = DeviceRecovery::new();
                }
                if updated.output != settings.output {
                    output = DeviceRecovery::new();
                }
                if updated.threshold_db != settings.threshold_db || updated.mode != settings.mode || updated.input != settings.input {
                    gate = Gate::new(updated.threshold_db);
                }
                settings = updated;
            }
            changed = session.status.changed() => {
                changed?;
                let state = session.status.borrow_and_update().clone();
                sources.retain(|id, _| state.routes.contains_key(id));
                system_sources.retain(|id, _| state.routes.contains_key(id));
                audio.gains.lock().unwrap().retain(|id, _| state.members.iter().any(|member| member.id == *id));
                let failed = state.error.is_some();
                updates.send_replace(state);
                wake();
                if failed { return Ok(()) }
            }
            _ = ticker.tick() => {
                input.poll(|| CaptureDevice::open(audio.controls.clone(), settings.input.as_deref()));
                output.poll(|| PlaybackDevice::open(audio.controls.clone(), settings.output.as_deref()));
                let mut pcm = input.stream.as_mut().map_or([0.0; FRAME], |device| next_frame(&mut device.samples));
                if input.stream.is_none() {
                    gate.reset();
                }
                for sample in &mut pcm { *sample = (*sample * settings.input_gain).clamp(-1.0, 1.0); }
                let level = rms(&pcm);
                microphone = microphone.max(level);
                if audio.controls.muted.load(Relaxed)
                    || settings.mode == VoiceMode::PushToTalk && !audio.controls.ptt.load(Relaxed)
                {
                    gate.reset();
                    pcm.fill(0.0);
                } else if settings.mode == VoiceMode::Activity {
                    pcm = gate.apply(pcm, level);
                }
                if rms(&pcm) >= 0.012 {
                    last_spoken = Some(Instant::now());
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
                    if let Some(frame) = source.next_frame() {
                        let gain = gains.get(&id).map_or(1.0, |volume| if volume.muted { 0.0 } else { volume.gain }) * settings.output_gain;
                        for (out, sample) in mixed.iter_mut().zip(frame) { *out += sample * gain; }
                    }
                }
                for (&id, source) in &mut system_sources {
                    if let Some(frame) = source.next_frame() {
                        let gain = gains.get(&id).map_or(1.0, |volume| {
                            if volume.system_muted { 0.0 } else { volume.system_gain }
                        }) * settings.output_gain;
                        for (out, sample) in mixed.iter_mut().zip(frame) { *out += sample * gain; }
                    }
                }
                drop(gains);
                if let Some(device) = output.stream.as_mut() && device.samples.slots() >= FRAME {
                    for sample in mixed { let _ = device.samples.push(sample.clamp(-1.0, 1.0)); }
                }
            }
            Some(packet) = session.system_received.recv() => {
                if !session.status.borrow().routes.contains_key(&packet.peer) { continue }
                if let std::collections::btree_map::Entry::Vacant(slot) = system_sources.entry(packet.peer) {
                    slot.insert(Source::new()?);
                }
                let source = system_sources.get_mut(&packet.peer).unwrap();
                let _ = source.decoder.receive(packet.sequence, &packet.data, |pcm| {
                    if let Ok(frame) = <PcmFrame>::try_from(pcm) {
                        if source.frames.len() == 4 { source.frames.pop_front(); }
                        source.frames.push_back(frame);
                    }
                });
            }
            Some(packet) = session.received.recv() => {
                if !session.status.borrow().routes.contains_key(&packet.peer) { continue }
                if let std::collections::btree_map::Entry::Vacant(slot) = sources.entry(packet.peer) {
                    slot.insert(Source::new()?);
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
                    own_speaking: last_spoken.is_some_and(|time| time.elapsed() < Duration::from_millis(300)),
                    speaking,
                    backend: input.stream.as_ref().map(|device| device.backend)
                        .or_else(|| output.stream.as_ref().map(|device| device.backend)).unwrap_or(""),
                    input_error: input.error.clone(),
                    output_error: output.error.clone(),
                };
                if *audio.levels.borrow() != new {
                    audio.levels.send_replace(new);
                    wake();
                }
            }
        }
    }
}

#[derive(Default)]
struct VideoPlayout {
    anchor: Option<(u32, Instant)>,
    frames: VecDeque<(Instant, Arc<bunker_media::RgbaFrame>)>,
}

impl VideoPlayout {
    fn push(&mut self, timestamp: u32, now: Instant, frame: bunker_media::RgbaFrame) {
        let when = if let Some((base_ts, base_at)) = self.anchor {
            let ticks = timestamp.wrapping_sub(base_ts);
            let target = base_at + Duration::from_micros(u64::from(ticks) * 1000 / 90);
            if target < now {
                self.anchor = Some((timestamp, now));
                now
            } else if target > now + Duration::from_millis(100) {
                self.frames.clear();
                let at = now + Duration::from_millis(40);
                self.anchor = Some((timestamp, at));
                at
            } else {
                target
            }
        } else {
            let at = now + Duration::from_millis(40);
            self.anchor = Some((timestamp, at));
            at
        };
        if self.frames.len() == 4 {
            self.frames.pop_front();
        }
        self.frames.push_back((when, Arc::new(frame)));
    }

    fn take_ready(&mut self, now: Instant) -> Option<Arc<bunker_media::RgbaFrame>> {
        let mut latest = None;
        while self.frames.front().is_some_and(|(at, _)| *at <= now) {
            latest = self.frames.pop_front().map(|(_, frame)| frame);
        }
        latest
    }
}

async fn receive_video(
    mut packets: mpsc::Receiver<bunker_network::VideoPacket>,
    mut state: watch::Receiver<Status>,
    stop: CancellationToken,
    video: Arc<Mutex<BTreeMap<u64, Arc<bunker_media::RgbaFrame>>>>,
    video_stats: Arc<Mutex<BTreeMap<u64, VideoStats>>>,
    wake: &impl Fn(),
) {
    let mut video_decoders = BTreeMap::<u64, bunker_media::Decoder>::new();
    let mut playout = BTreeMap::<u64, VideoPlayout>::new();
    loop {
        let present_at = playout
            .values()
            .filter_map(|queue| queue.frames.front().map(|(at, _)| *at))
            .min();
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = async {
                if let Some(at) = present_at {
                    tokio::time::sleep_until(at.into()).await;
                } else {
                    pending::<()>().await;
                }
            } => {
                let now = Instant::now();
                let mut displayed = video.lock().unwrap();
                let mut changed = false;
                for (&id, queue) in &mut playout {
                    if let Some(frame) = queue.take_ready(now) {
                        displayed.insert(id, frame);
                        changed = true;
                    }
                }
                drop(displayed);
                if changed { wake(); }
            }
            changed = state.changed() => {
                if changed.is_err() { return; }
                let status = state.borrow_and_update();
                let active = |id: &u64| status.routes.contains_key(id) && status.sharing.contains(id);
                video_decoders.retain(|id, _| active(id));
                playout.retain(|id, _| active(id));
                video.lock().unwrap().retain(|id, _| active(id));
                video_stats.lock().unwrap().retain(|id, _| active(id));
            }
            packet = packets.recv() => {
                let Some(packet) = packet else { return };
                if !state.borrow().routes.contains_key(&packet.peer) { continue }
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
                    playout.entry(packet.peer).or_default().push(packet.timestamp, now, frame);
                }
            }
        }
    }
}

pub struct MicTest {
    pub level: watch::Receiver<Result<u8, String>>,
    pub playback_error: watch::Receiver<Option<String>>,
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
        let (playback_updates, playback_error) = watch::channel(None);
        std::thread::Builder::new()
            .name("bunker-mic-test".into())
            .spawn(move || {
                let controls = Arc::new(Controls::default());
                let mut input = DeviceRecovery::new();
                let mut output = DeviceRecovery::new();
                let mut frame = 0;
                let mut peak = 0.0_f32;
                while !stop.is_cancelled() {
                    input.poll(|| CaptureDevice::open(controls.clone(), settings.input.as_deref()));
                    if let Some(device) = input.stream.as_mut() {
                        let mut pcm = next_frame(&mut device.samples);
                        for sample in &mut pcm {
                            *sample = (*sample * settings.input_gain).clamp(-1.0, 1.0);
                        }
                        peak = peak.max(rms(&pcm));
                        if echo.load(Relaxed) {
                            output.poll(|| {
                                PlaybackDevice::open(controls.clone(), settings.output.as_deref())
                            });
                            if let Some(device) = output.stream.as_mut()
                                && device.samples.slots() >= FRAME
                            {
                                for sample in pcm {
                                    let _ = device
                                        .samples
                                        .push((sample * settings.output_gain).clamp(-1.0, 1.0));
                                }
                            }
                        } else {
                            output = DeviceRecovery::new();
                        }
                    }
                    frame += 1;
                    if frame % 5 == 0 {
                        let level = match &input.error {
                            Some(error) => Err(error.clone()),
                            None => Ok((peak.sqrt() * 100.0) as u8),
                        };
                        let _ = updates.send_replace(level);
                        playback_updates.send_replace(output.error.clone());
                        peak = 0.0;
                        wake();
                    }
                    std::thread::sleep(FRAME_TIME);
                }
            })?;
        Ok(Self {
            level,
            playback_error,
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
