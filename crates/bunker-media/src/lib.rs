//! Software H264 for screen sharing: openh264 encode/decode over Annex-B access
//! units. Hardware paths and adaptive bitrate arrive with the stability stage.

use anyhow::{Result, ensure};
use openh264::{
    decoder::Decoder as H264Decoder,
    encoder::{
        BitRate, Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, RateControlMode,
        UsageType,
    },
    formats::{BgraSliceU8, YUVBuffer},
};

/// BGRx/BGRA rows, four bytes per pixel. Odd sizes are cropped to even.
pub struct Encoder {
    codec: H264Encoder,
    planes: YUVBuffer,
    width: usize,
    height: usize,
    frame: u64,
    fps: u32,
}

impl Encoder {
    pub fn new(bitrate_bps: u32, fps: u32) -> Result<Self> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Low)
            .adaptive_quantization(false)
            .background_detection(false)
            .num_threads(4)
            .skip_frames(true);
        Ok(Self {
            codec: H264Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?,
            planes: YUVBuffer::new(2, 2),
            width: 0,
            height: 0,
            frame: 0,
            fps: fps.max(1),
        })
    }

    pub fn encode(&mut self, bgra: &[u8], width: u32, height: u32) -> Result<Option<Vec<u8>>> {
        let width = width as usize & !1;
        let height = height as usize & !1;
        ensure!(width >= 2 && height >= 2, "Frame too small to encode");
        ensure!(
            bgra.len() >= width * height * 4,
            "Frame buffer smaller than its dimensions"
        );
        if (width, height) != (self.width, self.height) {
            self.planes = YUVBuffer::new(width, height);
            self.width = width;
            self.height = height;
        }
        if bgra.len() == width * height * 4 {
            self.planes
                .read_rgb8(BgraSliceU8::new(bgra, (width, height)));
        } else {
            let mut packed = Vec::with_capacity(width * height * 4);
            for y in 0..height {
                let row = &bgra[y * width * 4..(y + 1) * width * 4];
                packed.extend_from_slice(row);
            }
            self.planes
                .read_rgb8(BgraSliceU8::new(&packed, (width, height)));
        }
        let timestamp = openh264::Timestamp::from_millis(self.frame * 1000 / u64::from(self.fps));
        self.frame += 1;
        let stream = self.codec.encode_at(&self.planes, timestamp)?;
        let unit = stream.to_vec();
        Ok((!unit.is_empty()).then_some(unit))
    }

    pub fn force_keyframe(&mut self) {
        if self.width != 0 {
            self.codec.force_intra_frame();
        }
    }
}

#[derive(Default)]
pub struct Scaler {
    resizer: fast_image_resize::Resizer,
    destination: Option<fast_image_resize::images::Image<'static>>,
}

impl Scaler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bilinear scale of packed BGRx/BGRA rows. Reuse the output buffer.
    pub fn scale<'a>(
        &'a mut self,
        bgra: &'a [u8],
        width: u32,
        height: u32,
        target: (u32, u32),
    ) -> Result<&'a [u8]> {
        if (width, height) == target {
            return Ok(bgra);
        }
        let source = fast_image_resize::images::ImageRef::new(
            width,
            height,
            bgra,
            fast_image_resize::PixelType::U8x4,
        )?;
        if self
            .destination
            .as_ref()
            .is_none_or(|image| (image.width(), image.height()) != target)
        {
            self.destination = Some(fast_image_resize::images::Image::new(
                target.0,
                target.1,
                fast_image_resize::PixelType::U8x4,
            ));
        }
        let destination = self.destination.as_mut().unwrap();
        let options = fast_image_resize::ResizeOptions::new().resize_alg(
            fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear),
        );
        self.resizer.resize(&source, destination, &options)?;
        Ok(destination.buffer())
    }
}

pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub struct Decoder {
    codec: H264Decoder,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            codec: H264Decoder::new()?,
        })
    }

    pub fn decode(&mut self, unit: &[u8]) -> Result<Option<RgbaFrame>> {
        let Some(yuv) = self.codec.decode(unit)? else {
            return Ok(None);
        };
        let (half_w, half_h) = yuv.dimensions_uv();
        let (width, height) = (half_w * 2, half_h * 2);
        let mut data = vec![0_u8; width * height * 4];
        yuv.write_rgba8(&mut data);
        Ok(Some(RgbaFrame {
            width: width as u32,
            height: height as u32,
            data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forced_keyframe_can_be_decoded_by_a_new_viewer() -> Result<()> {
        let mut encoder = Encoder::new(1_000_000, 30)?;
        let bgra = vec![120; 64 * 64 * 4];
        encoder.encode(&bgra, 64, 64)?;
        encoder.force_keyframe();
        let keyframe = encoder.encode(&bgra, 64, 64)?.unwrap();
        assert!(Decoder::new()?.decode(&keyframe)?.is_some());
        Ok(())
    }

    #[test]
    fn h264_roundtrip_preserves_image() {
        let (width, height) = (64_usize, 64_usize);
        let mut bgra = vec![0_u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let pixel = &mut bgra[(y * width + x) * 4..];
                pixel[0] = (x * 4) as u8;
                pixel[1] = (y * 4) as u8;
                pixel[2] = 128;
                pixel[3] = 255;
            }
        }
        let mut encoder = Encoder::new(1_000_000, 30).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut decoded = None;
        for index in 0..6 {
            let unit = encoder
                .encode(&bgra, width as u32, height as u32)
                .unwrap()
                .expect("encoder produced an access unit");
            if index == 0 {
                assert!(
                    unit.windows(5)
                        .any(|window| window[..4] == [0, 0, 0, 1] && window[4] & 0x1F == 7),
                    "first access unit must carry SPS"
                );
            }
            decoded = decoder.decode(&unit).unwrap();
        }
        let frame = decoded.expect("decoder produced a frame");
        assert_eq!(
            (frame.width as usize, frame.height as usize),
            (width, height)
        );
        let mut error = 0_u64;
        let (got, _) = frame.data.as_chunks::<4>();
        let (want, _) = bgra.as_chunks::<4>();
        for (got, want) in got.iter().zip(want) {
            error += u64::from(got[0].abs_diff(want[2]));
            error += u64::from(got[1].abs_diff(want[1]));
            error += u64::from(got[2].abs_diff(want[0]));
        }
        let mean = error as f64 / (width * height * 3) as f64;
        assert!(mean < 12.0, "mean channel error {mean}");
    }

    #[test]
    fn scaler_halves_even_frame() {
        let (width, height) = (64_u32, 32_u32);
        let bgra = vec![120_u8; (width * height * 4) as usize];
        let mut scaler = Scaler::new();
        let scaled = scaler.scale(&bgra, width, height, (32, 16)).unwrap();
        assert_eq!(scaled.len(), 32 * 16 * 4);
        assert!(scaled.iter().all(|&byte| byte > 100 && byte < 140));
        let same = scaler.scale(&bgra, width, height, (width, height)).unwrap();
        assert_eq!(same, bgra);
    }
}
