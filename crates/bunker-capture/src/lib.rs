//! Screen capture behind one frame contract: 32-bit RGB rows, bounded queues.
//! Linux reads only the PipeWire node granted by the ScreenCast portal.

use std::sync::{Arc, Mutex, atomic::AtomicBool, mpsc};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
}

impl PixelFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Bgrx => "BGRx",
            Self::Bgra => "BGRA",
            Self::Rgbx => "RGBx",
            Self::Rgba => "RGBA",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BufferKind {
    MemPtr,
    MemFd,
    DmaBuf,
}

#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub framerate: (u32, u32),
    pub format: PixelFormat,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub buffer: BufferKind,
    /// Tightly packed rows, `width * 4` bytes each.
    pub data: Vec<u8>,
}

pub enum Event {
    Format(Format),
    Frame(Frame),
    Error(String),
    Ended,
}

pub struct Capture {
    pub events: mpsc::Receiver<Event>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    pub(crate) fn new(
        events: mpsc::Receiver<Event>,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    ) -> Self {
        Self {
            events,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Mono f32 48 kHz monitor of the playback sink, for share system sound.
pub struct SystemAudio {
    pub capture: rtrb::Consumer<f32>,
    pub error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SystemAudio {
    pub(crate) fn new(
        capture: rtrb::Consumer<f32>,
        error: Arc<Mutex<Option<String>>>,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    ) -> Self {
        Self {
            capture,
            error,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for SystemAudio {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Grant, request, start, start_system_audio};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{Grant, request, start, start_system_audio};

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub use unsupported::{Grant, request, start, start_system_audio};
