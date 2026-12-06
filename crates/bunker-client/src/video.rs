use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::RecvTimeoutError,
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use bunker_capture::Event;
use bunker_core::ShareSettings;
use bunker_media::{Encoder, Scaler};
use bunker_network::Control;
use tokio::sync::watch;

#[derive(Clone, PartialEq)]
pub enum ShareState {
    Requesting,
    Active,
    Error(String),
    Stopped,
}

const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const STARTUP_KEYFRAME_DELAY: Duration = Duration::from_millis(300);

pub struct Share {
    pub state: watch::Receiver<ShareState>,
    pub system_error: watch::Receiver<Option<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Ask the portal for a source, then encode granted frames for subscribers only.
pub fn start(
    runtime: &tokio::runtime::Runtime,
    settings: ShareSettings,
    control: Control,
    wake: impl Fn() + Send + Sync + 'static,
) -> Result<Share> {
    let (updates, state) = watch::channel(ShareState::Requesting);
    let (system_updates, system_error) = watch::channel(None);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let handle = runtime.handle().clone();
    let thread = std::thread::Builder::new()
        .name("bunker-share".into())
        .spawn(move || {
            let grant = match handle.block_on(bunker_capture::request()) {
                Ok(grant) => grant,
                Err(error) => {
                    updates.send_replace(ShareState::Error(error.to_string()));
                    wake();
                    return;
                }
            };
            let capture = match bunker_capture::start(grant) {
                Ok(capture) => capture,
                Err(error) => {
                    updates.send_replace(ShareState::Error(error.to_string()));
                    wake();
                    return;
                }
            };
            let system = match bunker_capture::start_system_audio() {
                Ok(system) => Some(system),
                Err(error) => {
                    system_updates.send_replace(Some(error.to_string()));
                    None
                }
            };
            control.share(true);
            updates.send_replace(ShareState::Active);
            wake();
            let result = std::thread::scope(|scope| {
                if let Some(system) = system {
                    let audio_control = control.clone();
                    let audio_stop = &thread_stop;
                    let audio_updates = &system_updates;
                    let wake = &wake;
                    if let Err(error) = std::thread::Builder::new()
                        .name("bunker-share-audio".into())
                        .spawn_scoped(scope, move || {
                            if let Err(error) = run_system_audio(system, audio_control, audio_stop)
                            {
                                audio_updates.send_replace(Some(format!("{error:#}")));
                                wake();
                            }
                        })
                    {
                        system_updates.send_replace(Some(error.to_string()));
                        wake();
                    }
                }
                let result = run(capture, settings, &control, &thread_stop);
                thread_stop.store(true, Relaxed);
                result
            });
            control.share(false);
            if let Err(error) = result {
                updates.send_replace(ShareState::Error(error.to_string()));
            } else {
                updates.send_replace(ShareState::Stopped);
            }
            wake();
        })?;
    Ok(Share {
        state,
        system_error,
        stop,
        thread: Some(thread),
    })
}

fn run(
    capture: bunker_capture::Capture,
    settings: ShareSettings,
    control: &Control,
    stop: &AtomicBool,
) -> Result<()> {
    let mut encoder = Encoder::new(settings.bitrate_kbps * 1000, settings.fps)?;
    let mut scaler = Scaler::new();
    let mut next_frame = Instant::now();
    let mut next_keyframe = next_frame;
    let mut repeat_keyframe = false;
    let mut previous_watchers = BTreeSet::new();
    let mut latest = None;
    let mut frame_pending = false;
    let period = Duration::from_secs_f64(1.0 / f64::from(settings.fps.max(1)));
    while !stop.load(Relaxed) {
        match capture.events.recv_timeout(Duration::from_millis(20)) {
            Ok(Event::Frame(frame)) => {
                latest = Some(frame);
                frame_pending = true;
            }
            Ok(Event::Error(error)) => anyhow::bail!(error),
            Ok(Event::Ended) => return Ok(()),
            Ok(Event::Format(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => anyhow::bail!("Screen capture stream closed"),
        }
        let now = Instant::now();
        let watching = {
            let status = control.status.borrow();
            if status.watchers != previous_watchers {
                if !status.watchers.is_subset(&previous_watchers) {
                    next_keyframe = now;
                    repeat_keyframe = true;
                }
                previous_watchers.clone_from(&status.watchers);
            }
            !status.watchers.is_empty()
        };
        let keyframe_due = now >= next_keyframe;
        if !watching || now < next_frame || !(frame_pending || keyframe_due) {
            continue;
        }
        let Some(frame) = latest.as_ref() else {
            continue;
        };
        // Avoid advancing H264 reference frames when the session queue is full.
        let Ok(permit) = control.video.try_reserve() else {
            continue;
        };
        next_frame = now + period;
        let target = settings.resolution.target(frame.width, frame.height);
        let scaled = scaler.scale(&frame.data, frame.width, frame.height, target)?;
        if keyframe_due {
            encoder.force_keyframe();
        }
        if let Some(unit) = encoder.encode(&scaled, target.0, target.1)? {
            permit.send(bytes::Bytes::from(unit));
            if keyframe_due {
                let delay = if repeat_keyframe {
                    // A relay can deliver the first RTP batch before the receiver opens the track.
                    repeat_keyframe = false;
                    STARTUP_KEYFRAME_DELAY
                } else {
                    KEYFRAME_INTERVAL
                };
                next_keyframe = now + delay;
            }
        }
        frame_pending = false;
    }
    Ok(())
}

fn run_system_audio(
    mut system: bunker_capture::SystemAudio,
    control: Control,
    stop: &AtomicBool,
) -> Result<()> {
    use bunker_audio::{FRAME, FRAME_TIME, next_frame};

    let mut encoder = bunker_audio::Encoder::new()?;
    let mut opus = [0_u8; 1275];
    let mut tick = Instant::now() + FRAME_TIME;
    let mut buffered = false;
    while !stop.load(Relaxed) {
        std::thread::sleep(tick.saturating_duration_since(Instant::now()));
        tick = (tick + FRAME_TIME).max(Instant::now() + FRAME_TIME / 2);
        if let Some(error) = system.error.lock().unwrap().take() {
            anyhow::bail!(error);
        }
        if control.status.borrow().watchers.is_empty() {
            buffered = false;
            continue;
        }
        let available = system.capture.slots();
        buffered = available >= FRAME * 2 || buffered && available >= FRAME;
        let pcm = if buffered {
            next_frame(&mut system.capture)
        } else {
            [0.0; FRAME]
        };
        if let Ok(permit) = control.system.try_reserve() {
            let count = encoder.encode(&pcm, &mut opus)?;
            permit.send(bytes::Bytes::copy_from_slice(&opus[..count]));
        }
    }
    Ok(())
}
