use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use cpal::{
    Device, ErrorKind, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use opus::{Application, Bitrate, Channels};
use rtrb::{Consumer, Producer, RingBuffer};

pub const RATE: u32 = 48_000;
pub const FRAME: usize = 960;
pub const FRAME_TIME: Duration = Duration::from_millis(20);
pub type PcmFrame = [f32; FRAME];

#[derive(Default)]
pub struct Controls {
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub ptt: AtomicBool,
}

pub struct Devices {
    _input: Stream,
    _output: Stream,
    input_errors: Consumer<cpal::Error>,
    output_errors: Consumer<cpal::Error>,
    pub capture: Consumer<f32>,
    pub playback: Producer<f32>,
    pub backend: &'static str,
}

impl Devices {
    pub fn start(controls: Arc<Controls>) -> Result<Self> {
        Self::open(controls, None, None)
    }

    pub fn open(
        controls: Arc<Controls>,
        input_id: Option<&str>,
        output_id: Option<&str>,
    ) -> Result<Self> {
        let host = cpal::default_host();
        let backend = host.id().name();
        let source = match input_id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_input_device(),
        }
        .context("Selected microphone unavailable")?;
        let sink = match output_id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_output_device(),
        }
        .context("Selected playback device unavailable")?;
        let (input_writer, capture) = RingBuffer::new(FRAME * 4);
        let (playback, output_reader) = RingBuffer::new(FRAME * 6);
        let (input_errors, capture_errors) = RingBuffer::new(1);
        let (output_errors, playback_errors) = RingBuffer::new(1);
        let (input_config, input_format) =
            select_config(&source, true).context("Could not configure microphone")?;
        let (output_config, output_format) =
            select_config(&sink, false).context("Could not configure playback")?;
        let input = match input_format {
            SampleFormat::F32 => input::<f32>(
                &source,
                input_config,
                input_writer,
                controls.clone(),
                input_errors,
            ),
            SampleFormat::I16 => input::<i16>(
                &source,
                input_config,
                input_writer,
                controls.clone(),
                input_errors,
            ),
            SampleFormat::I32 => input::<i32>(
                &source,
                input_config,
                input_writer,
                controls.clone(),
                input_errors,
            ),
            SampleFormat::U16 => input::<u16>(
                &source,
                input_config,
                input_writer,
                controls.clone(),
                input_errors,
            ),
            _ => bail!("Unsupported microphone sample format"),
        }
        .context("Could not open microphone stream")?;
        let output_errors = stream_errors(output_errors);
        let output = match output_format {
            SampleFormat::F32 => {
                output::<f32>(&sink, output_config, output_reader, controls, output_errors)
            }
            SampleFormat::I16 => {
                output::<i16>(&sink, output_config, output_reader, controls, output_errors)
            }
            SampleFormat::I32 => {
                output::<i32>(&sink, output_config, output_reader, controls, output_errors)
            }
            SampleFormat::U16 => {
                output::<u16>(&sink, output_config, output_reader, controls, output_errors)
            }
            _ => bail!("Unsupported playback sample format"),
        }
        .context("Could not open playback stream")?;
        input.play().context("Could not start microphone")?;
        output.play().context("Could not start playback")?;
        Ok(Self {
            _input: input,
            _output: output,
            input_errors: capture_errors,
            output_errors: playback_errors,
            capture,
            playback,
            backend,
        })
    }

    pub fn take_error(&mut self) -> Option<anyhow::Error> {
        self.input_errors
            .pop()
            .ok()
            .map(|error| anyhow::Error::new(error).context("Microphone stream interrupted"))
            .or_else(|| {
                self.output_errors
                    .pop()
                    .ok()
                    .map(|error| anyhow::Error::new(error).context("Playback stream interrupted"))
            })
    }
}

/// WASAPI loopback: an input stream opened on a render endpoint records what
/// the endpoint plays. Used for share system sound on Windows.
pub struct Loopback {
    _input: Stream,
    errors: Consumer<cpal::Error>,
    pub capture: Consumer<f32>,
    pub backend: &'static str,
}

impl Loopback {
    pub fn open(controls: Arc<Controls>, output_id: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let backend = host.id().name();
        let device = match output_id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_output_device(),
        }
        .context("Selected playback device unavailable for loopback")?;
        let (writer, capture) = RingBuffer::new(FRAME * 4);
        let (errors, stream_errors) = RingBuffer::new(1);
        let (config, format) = select_config(&device, false)?;
        let input = match format {
            SampleFormat::F32 => input::<f32>(&device, config, writer, controls, errors),
            SampleFormat::I16 => input::<i16>(&device, config, writer, controls, errors),
            SampleFormat::I32 => input::<i32>(&device, config, writer, controls, errors),
            SampleFormat::U16 => input::<u16>(&device, config, writer, controls, errors),
            _ => bail!("Unsupported loopback sample format"),
        }?;
        input.play().context("Could not start loopback capture")?;
        Ok(Self {
            _input: input,
            errors: stream_errors,
            capture,
            backend,
        })
    }

    pub fn take_error(&mut self) -> Option<cpal::Error> {
        self.errors.pop().ok()
    }
}

pub struct DeviceInfo {
    pub id: String,
    pub label: String,
}

pub type DeviceList = (Vec<DeviceInfo>, Vec<DeviceInfo>);

pub fn list_devices() -> Result<DeviceList> {
    let host = cpal::default_host();
    let describe = |device: Device| -> Option<DeviceInfo> {
        Some(DeviceInfo {
            id: device.id().ok()?.to_string(),
            label: device.description().ok()?.name().to_owned(),
        })
    };
    Ok((
        host.input_devices()?.filter_map(describe).collect(),
        host.output_devices()?.filter_map(describe).collect(),
    ))
}

pub fn rms(pcm: &[f32]) -> f32 {
    (pcm.iter().map(|sample| sample * sample).sum::<f32>() / pcm.len().max(1) as f32).sqrt()
}

pub struct Gate {
    threshold: f32,
    hold: u8,
    previous: PcmFrame,
}

impl Gate {
    pub fn new(threshold_db: f32) -> Self {
        Self {
            threshold: 10.0_f32.powf(threshold_db / 20.0),
            hold: 0,
            previous: [0.0; FRAME],
        }
    }

    /// Delay one frame to preserve the start of speech. Once open, hold for 200 ms.
    pub fn apply(&mut self, pcm: PcmFrame, level: f32) -> PcmFrame {
        let threshold = self.threshold * if self.hold > 0 { 0.63 } else { 1.0 };
        if level >= threshold {
            self.hold = 10;
        }
        let previous = std::mem::replace(&mut self.previous, pcm);
        if self.hold > 0 {
            self.hold -= 1;
            previous
        } else {
            [0.0; FRAME]
        }
    }

    pub fn reset(&mut self) {
        self.hold = 0;
        self.previous.fill(0.0);
    }
}

fn select_config(device: &Device, capture: bool) -> Result<(StreamConfig, SampleFormat)> {
    let mut configs: Vec<_> = if capture {
        device.supported_input_configs()?.collect()
    } else {
        device.supported_output_configs()?.collect()
    };
    let default = if capture {
        device.default_input_config()?
    } else {
        device.default_output_config()?
    };
    let supported_format = |format| {
        matches!(
            format,
            SampleFormat::F32 | SampleFormat::I16 | SampleFormat::I32 | SampleFormat::U16
        )
    };
    if default.sample_rate() == RATE && supported_format(default.sample_format()) {
        return Ok((default.config(), default.sample_format()));
    }
    configs.retain(|config| {
        config.min_sample_rate() <= RATE
            && config.max_sample_rate() >= RATE
            && supported_format(config.sample_format())
    });
    configs.sort_by_key(|config| {
        (
            config.channels() != default.channels(),
            config.sample_format() != SampleFormat::F32,
        )
    });
    let chosen = configs
        .into_iter()
        .next()
        .context("Default device does not advertise 48 kHz")?
        .with_sample_rate(RATE);
    Ok((chosen.config(), chosen.sample_format()))
}

fn input<T: SizedSample + Sample>(
    device: &Device,
    config: StreamConfig,
    mut writer: Producer<f32>,
    controls: Arc<Controls>,
    errors: Producer<cpal::Error>,
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mute = controls.muted.load(Relaxed);
            for frame in data.chunks_exact(channels) {
                let value = if mute {
                    0.0
                } else {
                    frame
                        .iter()
                        .map(|sample| sample.to_sample::<f32>())
                        .sum::<f32>()
                        / channels as f32
                };
                if writer.push(value).is_err() {
                    break;
                }
            }
        },
        stream_errors(errors),
        Some(Duration::from_secs(2)),
    )?)
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    mut reader: Consumer<f32>,
    controls: Arc<Controls>,
    errors: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream> {
    let channels = usize::from(config.channels);
    let mut buffered = false;
    Ok(device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            buffered |= reader.slots() >= FRAME * 2;
            let deafen = controls.deafened.load(Relaxed);
            for frame in data.chunks_exact_mut(channels) {
                let sample = if buffered {
                    reader.pop().unwrap_or_else(|_| {
                        buffered = false;
                        0.0
                    })
                } else {
                    0.0
                };
                frame.fill(T::from_sample(if deafen { 0.0 } else { sample }));
            }
        },
        errors,
        Some(Duration::from_secs(2)),
    )?)
}

fn stream_errors(mut writer: Producer<cpal::Error>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |error| {
        // CPAL reports these while the stream continues to run.
        if !matches!(
            error.kind(),
            ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied
        ) {
            let _ = writer.push(error);
        }
    }
}

/// Pull one frame and discard older samples if the consumer has fallen behind.
pub fn next_frame(reader: &mut Consumer<f32>) -> PcmFrame {
    let available = reader.slots();
    let mut frame = [0.0; FRAME];
    let stale = available.saturating_sub(FRAME * 2);
    for _ in 0..stale {
        let _ = reader.pop();
    }
    for sample in frame.iter_mut().take(available - stale) {
        *sample = reader.pop().unwrap_or(0.0);
    }
    frame
}

pub struct Encoder(opus::Encoder);

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut codec = opus::Encoder::new(RATE, Channels::Mono, Application::Voip)?;
        codec.set_bitrate(Bitrate::Bits(32_000))?;
        Ok(Self(codec))
    }

    pub fn encode(&mut self, pcm: &PcmFrame, buffer: &mut [u8]) -> Result<usize> {
        Ok(self.0.encode_float(pcm, buffer)?)
    }
}

pub struct Decoder {
    codec: opus::Decoder,
    last_sequence: Option<u16>,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            codec: opus::Decoder::new(RATE, Channels::Mono)?,
            last_sequence: None,
        })
    }

    /// Reject late packets and conceal short gaps. Long gaps restart decoder history.
    pub fn receive(
        &mut self,
        sequence: u16,
        packet: &[u8],
        mut play: impl FnMut(&[f32]),
    ) -> Result<()> {
        let mut pcm = [0.0; FRAME];
        if let Some(last) = self.last_sequence {
            let delta = sequence.wrapping_sub(last);
            match delta {
                0 | 32768.. => return Ok(()),
                2..=4 => {
                    let repeats = delta - 1;
                    for _ in 0..repeats {
                        let count = self.codec.decode_float(&[], &mut pcm, false)?;
                        play(&pcm[..count]);
                    }
                }
                5..=32767 => self.codec.reset_state()?,
                _ => {}
            }
        }
        let count = self.codec.decode_float(packet, &mut pcm, false)?;
        self.last_sequence = Some(sequence);
        play(&pcm[..count]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_stream_failure_without_treating_wasapi_xruns_as_disconnects() {
        let (writer, mut reader) = RingBuffer::new(1);
        let mut callback = stream_errors(writer);
        for kind in [
            ErrorKind::Xrun,
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
        ] {
            callback(kind.into());
        }
        assert!(reader.pop().is_err());
        let failure =
            cpal::Error::with_message(ErrorKind::StreamInvalidated, "WASAPI endpoint changed");
        callback(failure.clone());
        assert_eq!(reader.pop().unwrap(), failure);
    }

    #[test]
    fn gate_preserves_onset_then_closes_after_hold() {
        let mut gate = Gate::new(-40.0);
        let onset = [0.008; FRAME];
        assert_eq!(gate.apply(onset, rms(&onset)), [0.0; FRAME]);
        let voice = [0.08; FRAME];
        assert_eq!(gate.apply(voice, rms(&voice)), onset);
        assert_eq!(gate.apply([0.0; FRAME], 0.0), voice);
        for _ in 0..10 {
            gate.apply([0.001; FRAME], 0.001);
        }
        assert_eq!(gate.apply([0.001; FRAME], 0.001), [0.0; FRAME]);
        gate.reset();
        assert_eq!(gate.apply(voice, rms(&voice)), [0.0; FRAME]);
    }
}
