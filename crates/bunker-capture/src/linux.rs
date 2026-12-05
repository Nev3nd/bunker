use std::{
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use ashpd::desktop::{
    Session,
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        StartCastOptions,
    },
};
use pipewire as pw;
use pw::{properties::properties, spa};

use crate::{BufferKind, Capture, Event, Format, Frame, PixelFormat};

mod audio;
pub use audio::start_system_audio;

pub struct Grant {
    session: Session<Screencast>,
    fd: OwnedFd,
    pub node: u32,
    pub size: Option<(i32, i32)>,
}

impl Grant {
    pub fn description(&self) -> String {
        format!("node {} size {:?}", self.node, self.size)
    }
}

/// Ask the portal which screen or window to share. Shows the desktop dialog.
pub async fn request() -> Result<Grant> {
    let proxy = Screencast::new()
        .await
        .context("ScreenCast portal unavailable")?;
    let session = proxy
        .create_session(Default::default())
        .await
        .context("Portal rejected the capture session")?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_multiple(false),
        )
        .await
        .context("Portal source selection failed")?;
    let streams = proxy
        .start(&session, None, StartCastOptions::default())
        .await
        .context("Portal did not start the cast")?
        .response()?;
    let stream = streams
        .streams()
        .first()
        .context("Portal granted no stream")?;
    let fd = proxy
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .context("Portal did not hand over the PipeWire remote")?;
    Ok(Grant {
        session,
        fd,
        node: stream.pipe_wire_node_id(),
        size: stream.size(),
    })
}

struct State {
    sender: mpsc::SyncSender<Event>,
    stop: Arc<AtomicBool>,
    format: Option<Format>,
}

/// Map an fd-backed buffer for the duration of one frame copy.
fn map_buffer(data: &spa::buffer::Data) -> Option<(*mut u8, usize)> {
    let len = data.as_raw().maxsize as usize;
    if len == 0 {
        return None;
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            data.fd(),
            0,
        )
    } as *mut u8;
    if ptr == libc::MAP_FAILED as *mut u8 {
        return None;
    }
    Some((ptr, len))
}

pub fn start(grant: Grant) -> Result<Capture> {
    let (sender, events) = mpsc::sync_channel(2);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("bunker-capture".into())
        .spawn(move || {
            if let Err(error) = run(grant, sender.clone(), thread_stop) {
                let _ = sender.try_send(Event::Error(error.to_string()));
            }
            let _ = sender.try_send(Event::Ended);
        })
        .context("Could not spawn the capture thread")?;
    Ok(Capture::new(events, stop, thread))
}

fn run(grant: Grant, sender: mpsc::SyncSender<Event>, stop: Arc<AtomicBool>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("PipeWire main loop")?;
    let context = pw::context::ContextRc::new(&mainloop, None).context("PipeWire context")?;
    let core = context
        .connect_fd_rc(grant.fd, None)
        .context("Could not open the portal PipeWire remote")?;
    let _session = grant.session;

    let stream = pw::stream::StreamBox::new(
        &core,
        "bunker-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .context("PipeWire stream")?;

    let state = State {
        sender,
        stop: stop.clone(),
        format: None,
    };
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .param_changed(|_, state, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = pw::spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != pw::spa::param::format::MediaType::Video
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            let mut info = spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            let format = match info.format() {
                spa::param::video::VideoFormat::BGRx => PixelFormat::Bgrx,
                spa::param::video::VideoFormat::BGRA => PixelFormat::Bgra,
                spa::param::video::VideoFormat::RGBx => PixelFormat::Rgbx,
                spa::param::video::VideoFormat::RGBA => PixelFormat::Rgba,
                other => {
                    let _ = state.sender.try_send(Event::Error(format!(
                        "Portal negotiated unsupported format {other:?}"
                    )));
                    return;
                }
            };
            let negotiated = Format {
                width: info.size().width,
                height: info.size().height,
                framerate: (info.framerate().num, info.framerate().denom),
                format,
            };
            state.format = Some(negotiated);
            let _ = state.sender.try_send(Event::Format(negotiated));
        })
        .process(|stream, state| {
            if state.stop.load(Relaxed) {
                return;
            }
            let Some(format) = state.format else { return };
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let offset = chunk.offset() as usize;
            let stride = if chunk.stride() > 0 {
                chunk.stride() as usize
            } else {
                format.width as usize * 4
            };
            let row = format.width as usize * 4;
            if chunk.size() == 0 || stride < row {
                return;
            }
            let kind = match data.type_() {
                spa::buffer::DataType::MemPtr => BufferKind::MemPtr,
                spa::buffer::DataType::MemFd => BufferKind::MemFd,
                spa::buffer::DataType::DmaBuf => BufferKind::DmaBuf,
                _ => return,
            };
            let mapped = match kind {
                BufferKind::MemPtr => None,
                _ => map_buffer(data),
            };
            let base = match kind {
                BufferKind::MemPtr => data.data().map(|slice| slice.as_mut_ptr()),
                _ => mapped.map(|(ptr, _)| ptr),
            };
            let Some(base) = base else { return };
            let needed = offset + stride * (format.height as usize - 1) + row;
            let available = match kind {
                BufferKind::MemPtr => data.as_raw().maxsize as usize,
                _ => mapped.map_or(0, |(_, len)| len),
            };
            if needed > available {
                if let Some((ptr, len)) = mapped {
                    unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
                }
                return;
            }
            let mut packed = Vec::with_capacity(row * format.height as usize);
            for y in 0..format.height as usize {
                let src = unsafe { base.add(offset + y * stride) };
                packed.extend_from_slice(unsafe { std::slice::from_raw_parts(src, row) });
            }
            if let Some((ptr, len)) = mapped {
                unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
            }
            let _ = state.sender.try_send(Event::Frame(Frame {
                width: format.width,
                height: format.height,
                stride: stride as u32,
                format: format.format,
                buffer: kind,
                data: packed,
            }));
        })
        .register()
        .context("Could not register the capture stream")?;

    let object = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::RGBx,
            pw::spa::param::video::VideoFormat::RGBA,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            pw::spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            pw::spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 60, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(object),
    )
    .context("Could not serialize the format pod")?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&values).context("Invalid format pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(grant.node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .context("Could not connect to the granted PipeWire node")?;

    while !stop.load(Relaxed) {
        let _ = mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }

    drop(_listener);
    drop(stream);
    Ok(())
}
