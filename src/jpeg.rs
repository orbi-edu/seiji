//! JPEGs for vision models: screenshots and image previews of run files.

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;

/// Vision models reject larger images.
pub const MAX_SIDE: u32 = 2000;
const QUALITY: u8 = 85;

/// Decodes a PNG or JPEG, shrinks it to fit in [`MAX_SIDE`] px on its longest side (keeping the
/// aspect ratio; it never grows an image) and encodes it as a JPEG of quality 85. CPU-bound: call
/// it from `spawn_blocking`.
pub fn encode(bytes: &[u8]) -> Result<Vec<u8>> {
    let image = image::load_from_memory(bytes).context("decoding the image")?;
    let image = if image.width().max(image.height()) > MAX_SIDE {
        image.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle)
    } else {
        image
    };
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, QUALITY).encode_image(&image.to_rgb8()).context("encoding the JPEG")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        RgbaImage::from_pixel(width, height, image::Rgba([10, 120, 200, 255]))
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn decoded(jpeg: &[u8]) -> image::DynamicImage {
        assert_eq!(image::guess_format(jpeg).unwrap(), ImageFormat::Jpeg);
        image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).unwrap()
    }

    #[test]
    fn shrinks_a_large_png_to_fit_and_keeps_the_aspect_ratio() {
        let out = decoded(&encode(&png(1290, 2796)).unwrap());
        assert_eq!(out.height(), MAX_SIDE);
        assert_eq!(out.width(), 923);
        let out = decoded(&encode(&png(4000, 1000)).unwrap());
        assert_eq!((out.width(), out.height()), (MAX_SIDE, 500));
    }

    #[test]
    fn keeps_the_size_of_a_small_png() {
        let out = decoded(&encode(&png(1080, 2000)).unwrap());
        assert_eq!((out.width(), out.height()), (1080, 2000));
        let out = decoded(&encode(&png(1, 1)).unwrap());
        assert_eq!((out.width(), out.height()), (1, 1));
    }

    #[test]
    fn reencodes_a_jpeg_and_rejects_other_data() {
        let jpeg = encode(&png(300, 200)).unwrap();
        let out = decoded(&encode(&jpeg).unwrap());
        assert_eq!((out.width(), out.height()), (300, 200));
        assert!(encode(b"not an image").is_err());
    }
}
