use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use cpal::{
    Device, ErrorKind, FromSample, I24, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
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

pub struct AudioStream<T> {
    _stream: Stream,
    errors: Consumer<cpal::Error>,
    pub samples: T,
    pub backend: &'static str,
}

pub type CaptureDevice = AudioStream<Consumer<f32>>;
pub type PlaybackDevice = AudioStream<Producer<f32>>;

impl<T> AudioStream<T> {
    pub fn take_error(&mut self) -> Option<cpal::Error> {
        self.errors.pop().ok()
    }
}

impl CaptureDevice {
    pub fn open(controls: Arc<Controls>, id: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_input_device(),
        }
        .context("Selected microphone unavailable")?;
        let config = device
            .default_input_config()
            .context("Could not configure microphone")?;
        Self::start_stream(device, config, controls, host.id().name())
            .context("Could not open microphone stream")
    }

    /// WASAPI loopback opens capture on a render endpoint's native format.
    pub fn loopback(controls: Arc<Controls>, id: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_output_device(),
        }
        .context("Selected playback device unavailable for loopback")?;
        let config = device
            .default_output_config()
            .context("Could not configure loopback")?;
        Self::start_stream(device, config, controls, host.id().name())
            .context("Could not open loopback stream")
    }

    fn start_stream(
        device: Device,
        native: cpal::SupportedStreamConfig,
        controls: Arc<Controls>,
        backend: &'static str,
    ) -> Result<Self> {
        let (writer, samples) = RingBuffer::new(FRAME * 4);
        let (error_tx, errors) = RingBuffer::new(1);
        let config = native.config();
        let stream = match native.sample_format() {
            SampleFormat::F32 => input::<f32>(&device, config, writer, controls, error_tx),
            SampleFormat::F64 => input::<f64>(&device, config, writer, controls, error_tx),
            SampleFormat::I16 => input::<i16>(&device, config, writer, controls, error_tx),
            SampleFormat::I24 => input::<I24>(&device, config, writer, controls, error_tx),
            SampleFormat::I32 => input::<i32>(&device, config, writer, controls, error_tx),
            SampleFormat::U8 => input::<u8>(&device, config, writer, controls, error_tx),
            SampleFormat::U16 => input::<u16>(&device, config, writer, controls, error_tx),
            format => bail!("Unsupported capture sample format: {format}"),
        }?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            errors,
            samples,
            backend,
        })
    }
}

impl PlaybackDevice {
    pub fn open(controls: Arc<Controls>, id: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = match id {
            Some(id) => host.device_by_id(&id.parse()?),
            None => host.default_output_device(),
        }
        .context("Selected playback device unavailable")?;
        let (config, format) = playback_config(&device).context("Could not configure playback")?;
        let (samples, reader) = RingBuffer::new(FRAME * 6);
        let (error_tx, errors) = RingBuffer::new(1);
        let error_callback = stream_errors(error_tx);
        let stream = match format {
            SampleFormat::F32 => output::<f32>(&device, config, reader, controls, error_callback),
            SampleFormat::F64 => output::<f64>(&device, config, reader, controls, error_callback),
            SampleFormat::I16 => output::<i16>(&device, config, reader, controls, error_callback),
            SampleFormat::I24 => output::<I24>(&device, config, reader, controls, error_callback),
            SampleFormat::I32 => output::<i32>(&device, config, reader, controls, error_callback),
            SampleFormat::U8 => output::<u8>(&device, config, reader, controls, error_callback),
            SampleFormat::U16 => output::<u16>(&device, config, reader, controls, error_callback),
            format => bail!("Unsupported playback sample format: {format}"),
        }
        .context("Could not open playback stream")?;
        stream.play().context("Could not start playback")?;
        Ok(Self {
            _stream: stream,
            errors,
            samples,
            backend: host.id().name(),
        })
    }
}

pub struct DeviceInfo {
    pub id: String,
    pub label: String,
}

pub type DeviceList = (Vec<DeviceInfo>, Vec<DeviceInfo>);

pub fn explicit_output_id(value: &str) -> Option<cpal::DeviceId> {
    let id: cpal::DeviceId = value.parse().ok()?;
    let explicit = match id.host().name() {
        "PipeWire" => !matches!(
            id.id(),
            "" | "sink_default" | "output_default" | "input_default"
        ),
        "WASAPI" => !id.id().is_empty(),
        _ => false,
    };
    explicit.then_some(id)
}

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

fn playback_config(device: &Device) -> Result<(StreamConfig, SampleFormat)> {
    let default = device.default_output_config()?;
    // WASAPI can resample playback in shared mode. Capture uses the native format.
    if cfg!(target_os = "windows") {
        let mut config = default.config();
        config.sample_rate = RATE;
        return Ok((config, SampleFormat::F32));
    }
    let supported_format = |format| {
        matches!(
            format,
            SampleFormat::F32
                | SampleFormat::F64
                | SampleFormat::I16
                | SampleFormat::I24
                | SampleFormat::I32
                | SampleFormat::U8
                | SampleFormat::U16
        )
    };
    if default.sample_rate() == RATE && supported_format(default.sample_format()) {
        return Ok((default.config(), default.sample_format()));
    }
    let chosen = device
        .supported_output_configs()?
        .filter(|config| {
            (config.min_sample_rate()..=config.max_sample_rate()).contains(&RATE)
                && supported_format(config.sample_format())
        })
        .min_by_key(|config| {
            (
                config.channels() != default.channels(),
                config.sample_format() != SampleFormat::F32,
            )
        })
        .context("Selected playback device does not advertise 48 kHz")?
        .with_sample_rate(RATE);
    Ok((chosen.config(), chosen.sample_format()))
}

/// Average the input sample intervals that overlap each 48 kHz output interval.
/// Integer phase keeps the exact rate across callbacks, with no allocation.
struct CaptureResampler {
    rate: u32,
    remaining: u32,
    sum: f32,
}

impl CaptureResampler {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            remaining: rate,
            sum: 0.0,
        }
    }

    fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        let mut duration = RATE;
        while duration != 0 {
            let count = duration.min(self.remaining);
            self.sum += sample * count as f32;
            duration -= count;
            self.remaining -= count;
            if self.remaining == 0 {
                emit(self.sum / self.rate as f32);
                self.sum = 0.0;
                self.remaining = self.rate;
            }
        }
    }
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
    let native_rate = config.sample_rate;
    anyhow::ensure!(
        native_rate != 0 && channels != 0,
        "Invalid native capture format"
    );
    let mut resampler = CaptureResampler::new(native_rate);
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
                if native_rate == RATE {
                    if writer.push(value).is_err() {
                        break;
                    }
                } else {
                    resampler.push(value, |sample| {
                        let _ = writer.push(sample);
                    });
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
    fn capture_resampling_keeps_48_khz_timing_at_common_native_rates() {
        for rate in [16_000, 44_100, 48_000, 96_000] {
            let mut converter = CaptureResampler::new(rate);
            let mut count = 0;
            for _ in 0..(rate / 50) {
                converter.push(0.25, |sample| {
                    assert!((sample - 0.25).abs() < 0.00001);
                    count += 1;
                });
            }
            assert_eq!(count, FRAME);
        }
    }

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
