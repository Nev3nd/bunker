use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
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

pub struct Share {
    pub state: watch::Receiver<ShareState>,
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
            control.share(true);
            updates.send_replace(ShareState::Active);
            wake();
            let result = run(
                capture,
                settings,
                control.clone(),
                thread_stop,
                &updates,
                &wake,
            );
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
        stop,
        thread: Some(thread),
    })
}

fn run(
    capture: bunker_capture::Capture,
    settings: ShareSettings,
    control: Control,
    stop: Arc<AtomicBool>,
    updates: &watch::Sender<ShareState>,
    wake: &impl Fn(),
) -> Result<()> {
    let mut encoder = Encoder::new(settings.bitrate_kbps * 1000, settings.fps)?;
    let mut scaler = Scaler::new();
    let mut next_frame = Instant::now();
    let mut had_watchers = false;
    let period = Duration::from_secs_f64(1.0 / f64::from(settings.fps.max(1)));
    while !stop.load(Relaxed) {
        let Ok(event) = capture.events.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let frame = match event {
            Event::Frame(frame) => frame,
            Event::Error(error) => {
                updates.send_replace(ShareState::Error(error));
                wake();
                return Ok(());
            }
            Event::Ended => return Ok(()),
            Event::Format(_) => continue,
        };
        let watchers = !control.status.borrow().watchers.is_empty();
        if watchers && !had_watchers {
            encoder.force_keyframe();
        }
        had_watchers = watchers;
        if !watchers {
            continue;
        }
        let now = Instant::now();
        if now < next_frame {
            continue;
        }
        next_frame = now + period;
        let target = settings.resolution.target(frame.width, frame.height);
        let scaled = scaler.scale(&frame.data, frame.width, frame.height, target)?;
        if let Some(unit) = encoder.encode(&scaled, target.0, target.1)? {
            let _ = control.video.try_send(bytes::Bytes::from(unit));
        }
    }
    Ok(())
}
