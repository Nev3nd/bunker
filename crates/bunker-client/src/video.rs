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
use bunker_core::{Settings, ShareSettings};
use bunker_media::{Encoder, Scaler};
use bunker_network::{Control, Route};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, PartialEq)]
pub enum ShareState {
    Requesting,
    Active,
    Error(String),
    Stopped,
}

const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const STARTUP_KEYFRAME_DELAY: Duration = Duration::from_millis(300);

#[derive(Clone, PartialEq, Eq)]
pub struct ShareConfig {
    video: ShareSettings,
    sound: Option<String>,
    call_output: Option<String>,
}

impl From<&Settings> for ShareConfig {
    fn from(settings: &Settings) -> Self {
        Self {
            video: settings.share,
            sound: settings.share_audio_output.clone(),
            call_output: settings.audio.output.clone(),
        }
    }
}

impl ShareConfig {
    fn sound_output(&self) -> Result<Option<&str>> {
        let Some(sound) = self.sound.as_deref() else {
            return Ok(None);
        };
        let capture = bunker_audio::explicit_output_id(sound);
        let playback = self
            .call_output
            .as_deref()
            .and_then(bunker_audio::explicit_output_id);
        anyhow::ensure!(
            capture.is_some() && playback.is_some() && capture != playback,
            "Select distinct playback devices for the call and screen share",
        );
        Ok(Some(sound))
    }
}

pub struct Share {
    pub state: watch::Receiver<ShareState>,
    pub system_error: watch::Receiver<Option<String>>,
    pub settings: watch::Sender<ShareConfig>,
    stop: Arc<AtomicBool>,
    request: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        self.request.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Ask the portal for a source, then encode granted frames for subscribers only.
pub fn start(
    runtime: &tokio::runtime::Runtime,
    settings: ShareConfig,
    control: Control,
    wake: impl Fn() + Send + Sync + 'static,
) -> Result<Share> {
    let (updates, state) = watch::channel(ShareState::Requesting);
    let (system_updates, system_error) = watch::channel(None);
    let (settings, config) = watch::channel(settings);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let request = CancellationToken::new();
    let cancel_request = request.clone();
    let handle = runtime.handle().clone();
    let thread = std::thread::Builder::new()
        .name("bunker-share".into())
        .spawn(move || {
            let grant = match handle.block_on(async {
                tokio::select! {
                    _ = cancel_request.cancelled() => None,
                    result = bunker_capture::request() => Some(result),
                }
            }) {
                None => return,
                Some(Ok(grant)) => grant,
                Some(Err(error)) => {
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
            control.share(true);
            updates.send_replace(ShareState::Active);
            wake();
            let result = std::thread::scope(|scope| {
                let audio_control = control.clone();
                let audio_config = config.clone();
                let audio_stop = &thread_stop;
                let audio_updates = &system_updates;
                let wake = &wake;
                if let Err(error) = std::thread::Builder::new()
                    .name("bunker-share-audio".into())
                    .spawn_scoped(scope, move || {
                        if let Err(error) = run_system_audio(
                            audio_config,
                            audio_control,
                            audio_stop,
                            audio_updates,
                            wake,
                        ) {
                            audio_updates.send_replace(Some(format!("{error:#}")));
                            wake();
                        }
                    })
                {
                    system_updates.send_replace(Some(error.to_string()));
                    wake();
                }
                let result = run(capture, config, &control, &thread_stop);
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
        settings,
        stop,
        request,
        thread: Some(thread),
    })
}

fn run(
    capture: bunker_capture::Capture,
    config: watch::Receiver<ShareConfig>,
    control: &Control,
    stop: &AtomicBool,
) -> Result<()> {
    let mut active_settings = config.borrow().video;
    let mut encoder = Encoder::new(active_settings.bitrate_kbps * 1000, active_settings.fps)?;
    let mut scaler = Scaler::new();
    let mut next_frame = Instant::now();
    let mut next_keyframe = next_frame;
    let mut repeat_keyframe = false;
    let mut last_keyframe = None;
    let mut previous_watchers = BTreeSet::new();
    let mut latest = None;
    let mut frame_pending = false;
    while !stop.load(Relaxed) {
        let event = capture.events.recv_timeout(Duration::from_millis(20));
        let queued = match event {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => anyhow::bail!("Screen capture stream closed"),
        };
        // At most the two queued frames plus the one just received.
        for event in queued.into_iter().chain(capture.events.try_iter().take(2)) {
            match event {
                Event::Frame(frame) => {
                    latest = Some(frame);
                    frame_pending = true;
                }
                Event::Error(error) => anyhow::bail!(error),
                Event::Ended => return Ok(()),
                Event::Format(_) => {}
            }
        }
        let now = Instant::now();
        let (watching, relay_now) = {
            let status = control.status.borrow();
            if status.watchers != previous_watchers {
                if !status.watchers.is_subset(&previous_watchers) {
                    next_keyframe = now;
                    repeat_keyframe = true;
                }
                previous_watchers.clone_from(&status.watchers);
            }
            (
                !status.watchers.is_empty(),
                status
                    .watchers
                    .iter()
                    .any(|id| status.routes.get(id) == Some(&Route::Relayed)),
            )
        };
        let settings = config.borrow().video;
        let wanted = if relay_now {
            settings.for_relay()
        } else {
            settings
        };
        if wanted != active_settings {
            active_settings = wanted;
            encoder = Encoder::new(active_settings.bitrate_kbps * 1000, active_settings.fps)?;
            next_keyframe = now;
            next_frame = now;
            repeat_keyframe = true;
        }
        if last_keyframe.is_none_or(|last: Instant| last.elapsed() >= STARTUP_KEYFRAME_DELAY)
            && control.take_video_drop()
        {
            next_keyframe = now;
        }
        let keyframe_due = now >= next_keyframe;
        if !watching
            || now + Duration::from_millis(2) < next_frame
            || !(frame_pending || keyframe_due)
        {
            continue;
        }
        let Some(frame) = latest.as_ref() else {
            continue;
        };
        // Avoid advancing H264 reference frames when the session queue is full.
        let Ok(permit) = control.video.try_reserve() else {
            continue;
        };
        let interval = Duration::from_secs_f64(1.0 / f64::from(active_settings.fps.max(1)));
        // Keep the cadence on a steady clock when capture arrives slightly
        // early or late. Reset after a long pause instead of encoding a burst.
        next_frame = (next_frame + interval).max(now + interval / 2);
        let target = active_settings.resolution.target(frame.width, frame.height);
        let scaled = scaler.scale(&frame.data, frame.width, frame.height, target)?;
        if keyframe_due {
            encoder.force_keyframe();
        }
        if let Some(unit) = encoder.encode(scaled, target.0, target.1)? {
            permit.send(bytes::Bytes::from(unit));
            if keyframe_due {
                last_keyframe = Some(now);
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
    mut config: watch::Receiver<ShareConfig>,
    control: Control,
    stop: &AtomicBool,
    errors: &watch::Sender<Option<String>>,
    wake: &impl Fn(),
) -> Result<()> {
    use bunker_audio::{FRAME, FRAME_TIME, next_frame};

    let mut encoder = bunker_audio::Encoder::new()?;
    let mut opus = [0_u8; 1275];
    let mut tick = Instant::now() + FRAME_TIME;
    let mut buffered = false;
    let mut system = None;
    let mut outputs = None;
    while !stop.load(Relaxed) {
        std::thread::sleep(tick.saturating_duration_since(Instant::now()));
        tick = (tick + FRAME_TIME).max(Instant::now() + FRAME_TIME / 2);
        let current = config.borrow_and_update();
        let wanted = (&current.sound, &current.call_output);
        if outputs.as_ref().map(|(sound, call)| (sound, call)) != Some(wanted) {
            let selected = (wanted.0.clone(), wanted.1.clone());
            let source = current.sound_output().map(|value| value.map(str::to_owned));
            drop(current);
            system = None;
            buffered = false;
            let opened = source.and_then(|source| {
                source
                    .as_deref()
                    .map(|id| bunker_capture::start_system_audio(Some(id)))
                    .transpose()
            });
            match opened {
                Ok(capture) => {
                    system = capture;
                    errors.send_replace(None);
                }
                Err(error) => {
                    errors.send_replace(Some(format!("{error:#}")));
                }
            }
            wake();
            outputs = Some(selected);
        } else {
            drop(current);
        }
        let Some(capture) = system.as_mut() else {
            continue;
        };
        let failure = capture.error.lock().unwrap().take();
        if let Some(error) = failure {
            system = None;
            errors.send_replace(Some(error));
            wake();
            continue;
        }
        if control.status.borrow().watchers.is_empty() {
            buffered = false;
            continue;
        }
        let available = capture.capture.slots();
        buffered = available >= FRAME * 2 || buffered && available >= FRAME;
        let pcm = if buffered {
            next_frame(&mut capture.capture)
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn screen_audio_requires_two_explicit_and_distinct_devices() {
        let mut config = ShareConfig::from(&Settings::default());
        assert_eq!(config.sound_output().unwrap(), None);
        config.sound = Some("PipeWire:media".into());
        assert!(config.sound_output().is_err());
        config.call_output = Some("PipeWire:output_default".into());
        assert!(config.sound_output().is_err());
        config.call_output = config.sound.clone();
        assert!(config.sound_output().is_err());
        config.call_output = Some("PipeWire:chat".into());
        assert_eq!(config.sound_output().unwrap(), Some("PipeWire:media"));
    }
}
