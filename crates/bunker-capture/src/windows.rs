use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use windows_capture::{
    capture::{Context as CaptureContext, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
};

use crate::{BufferKind, Capture, Event, Frame as OutFrame, PixelFormat, SystemAudio};

pub struct Grant {
    monitor: Monitor,
}

impl Grant {
    pub fn description(&self) -> String {
        format!(
            "monitor {} {}x{}",
            self.monitor.name().unwrap_or_default(),
            self.monitor.width().unwrap_or_default(),
            self.monitor.height().unwrap_or_default()
        )
    }
}

/// Windows Graphics Capture takes the primary monitor; the source picker
/// arrives with the Windows UI slice.
pub async fn request() -> Result<Grant> {
    Ok(Grant {
        monitor: Monitor::primary().context("No primary monitor")?,
    })
}

struct Handler {
    sender: mpsc::SyncSender<Event>,
    stop: Arc<AtomicBool>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (mpsc::SyncSender<Event>, Arc<AtomicBool>);
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            sender: ctx.flags.0,
            stop: ctx.flags.1,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.stop.load(Relaxed) {
            capture_control.stop();
            return Ok(());
        }
        let mut buffer = frame.buffer()?;
        let (width, height) = (buffer.width(), buffer.height());
        let pitch = buffer.row_pitch() as usize;
        let row = width as usize * 4;
        let raw = buffer.as_raw_buffer();
        let mut packed = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            let at = y * pitch;
            packed.extend_from_slice(&raw[at..at + row]);
        }
        let _ = self.sender.try_send(Event::Frame(OutFrame {
            width,
            height,
            stride: row as u32,
            format: PixelFormat::Bgra,
            buffer: BufferKind::MemPtr,
            data: packed,
        }));
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        let _ = self.sender.try_send(Event::Ended);
        Ok(())
    }
}

pub fn start(grant: Grant) -> Result<Capture> {
    let (sender, events) = mpsc::sync_channel(2);
    let stop = Arc::new(AtomicBool::new(false));
    let settings = Settings::new(
        grant.monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        (sender.clone(), stop.clone()),
    );
    let control = <Handler as GraphicsCaptureApiHandler>::start_free_threaded(settings)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("bunker-capture".into())
        .spawn(move || {
            while !thread_stop.load(Relaxed) && !control.is_finished() {
                std::thread::sleep(Duration::from_millis(50));
            }
            if thread_stop.load(Relaxed) {
                let _ = control.stop();
            } else {
                let event = match control.wait() {
                    Ok(()) => Event::Ended,
                    Err(error) => Event::Error(format!("Screen capture interrupted: {error:?}")),
                };
                let _ = sender.try_send(event);
            }
        })
        .context("Could not spawn the capture watcher")?;
    Ok(Capture::new(events, stop, thread))
}

pub fn start_system_audio(output: Option<&str>) -> Result<SystemAudio> {
    let output = output.map(str::to_owned);
    let (producer, capture) = rtrb::RingBuffer::new(960 * 4);
    let stop = Arc::new(AtomicBool::new(false));
    let error = Arc::new(Mutex::new(None));
    let thread_stop = stop.clone();
    let thread_error = error.clone();
    let thread = std::thread::Builder::new()
        .name("bunker-system-audio".into())
        .spawn(move || {
            let controls = Arc::new(bunker_audio::Controls::default());
            let mut loopback =
                match bunker_audio::CaptureDevice::loopback(controls, output.as_deref()) {
                    Ok(loopback) => loopback,
                    Err(failure) => {
                        *thread_error.lock().unwrap() = Some(failure.to_string());
                        return;
                    }
                };
            let mut producer = producer;
            while !thread_stop.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                if let Some(failure) = loopback.take_error() {
                    *thread_error.lock().unwrap() = Some(failure.to_string());
                    return;
                }
                while let Ok(sample) = loopback.samples.pop() {
                    if producer.push(sample).is_err() {
                        break;
                    }
                }
            }
        })
        .context("Could not spawn the loopback thread")?;
    Ok(SystemAudio::new(capture, error, stop, thread))
}
