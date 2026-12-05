use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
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
    pub device_error: AtomicBool,
}

pub struct Devices {
    _input: Stream,
    _output: Stream,
    pub capture: Consumer<f32>,
    pub playback: Producer<f32>,
    pub backend: &'static str,
}

impl Devices {
    pub fn start(controls: Arc<Controls>) -> Result<Self> {
        let host = cpal::default_host();
        let backend = host.id().name();
        let source = host
            .default_input_device()
            .context("No default microphone")?;
        let sink = host
            .default_output_device()
            .context("No default playback device")?;
        let (input_writer, capture) = RingBuffer::new(FRAME * 4);
        let (playback, output_reader) = RingBuffer::new(FRAME * 6);
        let (input_config, input_format) = select_config(&source, true)?;
        let (output_config, output_format) = select_config(&sink, false)?;
        let input = match input_format {
            SampleFormat::F32 => {
                input::<f32>(&source, input_config, input_writer, controls.clone())
            }
            SampleFormat::I16 => {
                input::<i16>(&source, input_config, input_writer, controls.clone())
            }
            SampleFormat::I32 => {
                input::<i32>(&source, input_config, input_writer, controls.clone())
            }
            SampleFormat::U16 => {
                input::<u16>(&source, input_config, input_writer, controls.clone())
            }
            _ => bail!("Unsupported microphone sample format"),
        }?;
        let output = match output_format {
            SampleFormat::F32 => {
                output::<f32>(&sink, output_config, output_reader, controls.clone())
            }
            SampleFormat::I16 => {
                output::<i16>(&sink, output_config, output_reader, controls.clone())
            }
            SampleFormat::I32 => {
                output::<i32>(&sink, output_config, output_reader, controls.clone())
            }
            SampleFormat::U16 => {
                output::<u16>(&sink, output_config, output_reader, controls.clone())
            }
            _ => bail!("Unsupported playback sample format"),
        }?;
        input.play().context("Could not start microphone")?;
        output.play().context("Could not start playback")?;
        Ok(Self {
            _input: input,
            _output: output,
            capture,
            playback,
            backend,
        })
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
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let errors = controls.clone();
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
        move |_| errors.device_error.store(true, Relaxed),
        Some(Duration::from_secs(2)),
    )?)
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    mut reader: Consumer<f32>,
    controls: Arc<Controls>,
) -> Result<Stream> {
    let channels = usize::from(config.channels);
    let errors = controls.clone();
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
        move |_| errors.device_error.store(true, Relaxed),
        Some(Duration::from_secs(2)),
    )?)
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
