use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use pipewire as pw;
use pw::{properties::properties, spa};
use rtrb::{Producer, RingBuffer};

use crate::SystemAudio;

const RATE: u32 = 48_000;
const FRAME: usize = 960;

pub fn start_system_audio(output: Option<&str>) -> Result<SystemAudio> {
    let target = output
        .map(|value| {
            let id = bunker_audio::explicit_output_id(value)
                .context("Select a PipeWire playback device")?;
            anyhow::ensure!(
                id.host().name() == "PipeWire",
                "Select a PipeWire playback device"
            );
            Ok::<_, anyhow::Error>(id.id().to_owned())
        })
        .transpose()?;
    let (producer, capture) = RingBuffer::new(FRAME * 4);
    let stop = Arc::new(AtomicBool::new(false));
    let error = Arc::new(Mutex::new(None));
    let thread_stop = stop.clone();
    let thread_error = error.clone();
    let thread = std::thread::Builder::new()
        .name("bunker-system-audio".into())
        .spawn(move || {
            if let Err(failure) = run(producer, thread_stop, target) {
                *thread_error.lock().unwrap() = Some(failure.to_string());
            }
        })
        .context("Could not spawn the system audio thread")?;
    Ok(SystemAudio::new(capture, error, stop, thread))
}

struct State {
    producer: Producer<f32>,
    stop: Arc<AtomicBool>,
    channels: usize,
}

fn run(producer: Producer<f32>, stop: Arc<AtomicBool>, target: Option<String>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("PipeWire main loop")?;
    let context = pw::context::ContextRc::new(&mainloop, None).context("PipeWire context")?;
    let core = context.connect_rc(None).context("PipeWire remote")?;
    let registry = core.get_registry().context("PipeWire registry")?;

    let sinks: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let default_sink: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let metadata_global: Rc<
        RefCell<Option<pw::registry::GlobalObject<pw::properties::PropertiesBox>>>,
    > = Rc::new(RefCell::new(None));
    let global_sinks = sinks.clone();
    let global_metadata = metadata_global.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |obj| {
            let Some(props) = obj.props else { return };
            match obj.type_ {
                pw::types::ObjectType::Node => {
                    if props.get(*pw::keys::MEDIA_CLASS) == Some("Audio/Sink")
                        && let Some(name) = props.get(*pw::keys::NODE_NAME)
                    {
                        global_sinks.borrow_mut().push(name.to_owned());
                    }
                }
                pw::types::ObjectType::Metadata
                    if props.get("metadata.name") == Some("default") =>
                {
                    let mut owned = pw::properties::PropertiesBox::new();
                    owned.extend(props.iter());
                    *global_metadata.borrow_mut() = Some(pw::registry::GlobalObject {
                        id: obj.id,
                        permissions: obj.permissions,
                        type_: obj.type_.clone(),
                        version: obj.version,
                        props: Some(owned),
                    });
                }
                _ => {}
            }
        })
        .register();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !stop.load(Relaxed)
        && target.as_ref().map_or_else(
            || sinks.borrow().is_empty(),
            |name| !sinks.borrow().contains(name),
        )
        && Instant::now() < deadline
    {
        let _ = mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }
    if target.is_none()
        && let Some(object) = metadata_global.borrow().as_ref()
        && let Ok(metadata) = registry.bind::<pw::metadata::Metadata, _>(object)
    {
        let default = default_sink.clone();
        let _metadata_listener = metadata
            .add_listener_local()
            .property(move |_subject, key, _type, value| {
                if key == Some("default.audio.sink")
                    && let Some(value) = value
                    && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value)
                    && let Some(name) = parsed["name"].as_str()
                {
                    *default.borrow_mut() = Some(name.to_owned());
                }
                0
            })
            .register();
        let deadline = Instant::now() + Duration::from_millis(500);
        while default_sink.borrow().is_none() && Instant::now() < deadline {
            let _ = mainloop
                .loop_()
                .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        }
    }
    let sink = if let Some(target) = target {
        anyhow::ensure!(
            sinks.borrow().contains(&target),
            "Selected playback sink is unavailable"
        );
        target
    } else {
        default_sink
            .borrow()
            .clone()
            .or_else(|| sinks.borrow().first().cloned())
            .context("No playback sink available to monitor")?
    };
    drop(_registry_listener);
    drop(registry);

    let stream = pw::stream::StreamBox::new(
        &core,
        "bunker-system-audio",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::STREAM_CAPTURE_SINK => "true",
            *pw::keys::TARGET_OBJECT => sink.as_str(),
            "node.dont-fallback" => "true",
            "node.dont-move" => "true",
        },
    )
    .context("PipeWire monitor stream")?;

    let state = State {
        producer,
        stop: stop.clone(),
        channels: 2,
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
            if media_type != spa::param::format::MediaType::Audio
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            let mut info = spa::param::audio::AudioInfoRaw::default();
            if info.parse(param).is_ok() {
                state.channels = info.channels().max(1) as usize;
            }
        })
        .process(|stream, state| {
            if state.stop.load(Relaxed) {
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let bytes = data.chunk().size() as usize;
            let Some(samples) = data.data() else { return };
            let count = bytes.min(samples.len()) / 4;
            let frames = count / state.channels;
            for frame in 0..frames {
                let mut sum = 0.0_f32;
                for channel in 0..state.channels {
                    let at = (frame * state.channels + channel) * 4;
                    sum += f32::from_le_bytes([
                        samples[at],
                        samples[at + 1],
                        samples[at + 2],
                        samples[at + 3],
                    ]);
                }
                if state.producer.push(sum / state.channels as f32).is_err() {
                    break;
                }
            }
        })
        .register()
        .context("Could not register the monitor stream")?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let object = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(object),
    )
    .context("Could not serialize the audio pod")?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&values).context("Invalid audio pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .context("Could not connect to the sink monitor")?;

    while !stop.load(Relaxed) {
        let _ = mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
        if let pw::stream::StreamState::Error(message) = stream.state() {
            anyhow::bail!(message);
        }
    }
    Ok(())
}
