//! Decoding an uploaded raster image and re-encoding it as AVIF and WebP at a few widths.
//!
//! Pure CPU work on bytes, no storage and no database: the job in [`crate::variants`] feeds it
//! and stores what comes out. It runs on a blocking thread, with limits that stop decompression
//! bombs (dimensions, pixel count, allocation) before any pixel is decoded.

use std::io::Cursor;

use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, Limits,
    codecs::{avif::AvifEncoder, webp::WebPEncoder},
    imageops::FilterType,
};
use serde::{Deserialize, Serialize};

/// Widest and tallest source accepted, in pixels.
pub const MAX_SOURCE_SIDE: u32 = 8000;
/// Most pixels (width times height) of a source image.
pub const MAX_SOURCE_PIXELS: u64 = 40_000_000;
/// Memory the decoder may allocate.
const MAX_ALLOC: u64 = 512 * 1024 * 1024;
/// Target widths; only those narrower than the source are made, plus the source's own width.
pub const TARGET_WIDTHS: [u32; 3] = [480, 960, 1600];
/// Target widths of product images (decisions §122): square app-icon logos shown as small cards
/// (112 css px, so 128 and 256 cover 1x and 2x) and a 560 css px gallery (512 and 1024).
pub const CATALOG_TARGET_WIDTHS: [u32; 4] = [128, 256, 512, 1024];
/// AVIF encoder speed (1 slowest, 10 fastest) and quality (1 worst, 100 best).
const AVIF_SPEED: u8 = 7;
const AVIF_QUALITY: u8 = 60;

/// An output format.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum VariantFormat {
    Avif,
    Webp,
}

impl VariantFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            VariantFormat::Avif => "avif",
            VariantFormat::Webp => "webp",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            VariantFormat::Avif => "image/avif",
            VariantFormat::Webp => "image/webp",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<VariantFormat> {
        match s {
            "avif" => Some(VariantFormat::Avif),
            "webp" => Some(VariantFormat::Webp),
            _ => None,
        }
    }
}

/// One encoded rendition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVariant {
    pub format: VariantFormat,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

/// What came out of one source image (the source's own size is after EXIF rotation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcoded {
    pub width: u32,
    pub height: u32,
    pub variants: Vec<EncodedVariant>,
}

/// Why an image could not be transcoded. None of these is worth a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeError {
    /// A type that is not decoded here (AVIF, GIF, icons).
    Unsupported,
    /// The bytes are not a valid image of the declared type.
    Undecodable,
    /// Larger than [`MAX_SOURCE_SIDE`] or [`MAX_SOURCE_PIXELS`].
    TooLarge,
}

/// Makes the renditions of an image. Production uses [`ImageCrateTranscoder`]; tests plug in a
/// fake so they do not pay for AVIF encoding.
pub trait ImageTranscoder: Send + Sync {
    /// Decodes `src` (declared `content_type`) and encodes every format at every width in
    /// `widths` that is narrower than the source, plus the source's own width. `widths` is
    /// ascending. The caller decides which results are worth keeping.
    fn transcode(
        &self,
        src: &[u8],
        content_type: &str,
        widths: &[u32],
    ) -> Result<Transcoded, TranscodeError>;
}

/// The `image` crate (pure Rust): JPEG, PNG and WebP in; AVIF (lossy, rav1e) and WebP
/// (lossless: the crate has no lossy WebP encoder) out.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageCrateTranscoder;

fn format_of(content_type: &str) -> Option<ImageFormat> {
    match content_type {
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/png" => Some(ImageFormat::Png),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

/// True for the source types [`ImageCrateTranscoder`] can decode.
pub fn can_decode(content_type: &str) -> bool {
    format_of(content_type).is_some()
}

fn decode(src: &[u8], format: ImageFormat) -> Result<DynamicImage, TranscodeError> {
    let reader = image::ImageReader::with_format(Cursor::new(src), format);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| TranscodeError::Undecodable)?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(TranscodeError::Undecodable);
    }
    if w > MAX_SOURCE_SIDE || h > MAX_SOURCE_SIDE || u64::from(w) * u64::from(h) > MAX_SOURCE_PIXELS
    {
        return Err(TranscodeError::TooLarge);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    decoder
        .set_limits(limits)
        .map_err(|_| TranscodeError::TooLarge)?;
    // Browsers rotate a JPEG by its EXIF orientation; the renditions have no EXIF, so apply it.
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(|_| TranscodeError::Undecodable)?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok(img)
}

fn encode(img: &DynamicImage, format: VariantFormat) -> Option<Vec<u8>> {
    let (w, h) = (img.width(), img.height());
    let alpha = img.color().has_alpha();
    let (raw, color) = if alpha {
        (img.to_rgba8().into_raw(), ExtendedColorType::Rgba8)
    } else {
        (img.to_rgb8().into_raw(), ExtendedColorType::Rgb8)
    };
    let mut out = Vec::new();
    match format {
        VariantFormat::Avif => {
            AvifEncoder::new_with_speed_quality(&mut out, AVIF_SPEED, AVIF_QUALITY)
                .write_image(&raw, w, h, color)
                .ok()?
        }
        VariantFormat::Webp => WebPEncoder::new_lossless(&mut out)
            .write_image(&raw, w, h, color)
            .ok()?,
    }
    Some(out)
}

impl ImageTranscoder for ImageCrateTranscoder {
    fn transcode(
        &self,
        src: &[u8],
        content_type: &str,
        widths: &[u32],
    ) -> Result<Transcoded, TranscodeError> {
        let format = format_of(content_type).ok_or(TranscodeError::Unsupported)?;
        let img = decode(src, format)?;
        let (w, h) = (img.width(), img.height());
        let mut targets: Vec<u32> = widths
            .iter()
            .copied()
            .filter(|t| *t > 0 && *t < w)
            .collect();
        targets.push(w);
        let mut variants = Vec::new();
        for width in targets {
            let height = if width == w {
                h
            } else {
                // Rounded, never zero.
                u32::try_from((u64::from(h) * u64::from(width) + u64::from(w) / 2) / u64::from(w))
                    .unwrap_or(h)
                    .max(1)
            };
            let scaled;
            let view = if width == w {
                &img
            } else {
                scaled = img.resize_exact(width, height, FilterType::Lanczos3);
                &scaled
            };
            for f in [VariantFormat::Avif, VariantFormat::Webp] {
                if let Some(bytes) = encode(view, f) {
                    variants.push(EncodedVariant {
                        format: f,
                        width,
                        height,
                        bytes,
                    });
                }
            }
        }
        Ok(Transcoded {
            width: w,
            height: h,
            variants,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, alpha: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([
                u8::try_from(x % 256).unwrap(),
                u8::try_from(y % 256).unwrap(),
                128,
                if alpha { 200 } else { 255 },
            ])
        }));
        let img = if alpha {
            img
        } else {
            DynamicImage::ImageRgb8(img.to_rgb8())
        };
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn makes_both_formats_at_narrower_widths_and_the_original() {
        let t = ImageCrateTranscoder
            .transcode(&png(160, 80, false), "image/png", &[64, 160, 5000])
            .unwrap();
        assert_eq!((t.width, t.height), (160, 80));
        let got: Vec<(VariantFormat, u32, u32)> = t
            .variants
            .iter()
            .map(|v| (v.format, v.width, v.height))
            .collect();
        assert_eq!(
            got,
            vec![
                (VariantFormat::Avif, 64, 32),
                (VariantFormat::Webp, 64, 32),
                (VariantFormat::Avif, 160, 80),
                (VariantFormat::Webp, 160, 80),
            ]
        );
        for v in &t.variants {
            match v.format {
                VariantFormat::Avif => assert_eq!(&v.bytes[4..12], b"ftypavif"),
                VariantFormat::Webp => {
                    assert_eq!(&v.bytes[..4], b"RIFF");
                    assert_eq!(&v.bytes[8..12], b"WEBP");
                }
            }
        }
    }

    #[test]
    fn exif_orientation_is_applied_to_the_renditions() {
        // Little-endian TIFF with one tag: Orientation = 6 (rotate 90 degrees clockwise).
        let exif = vec![
            0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let rgb = image::RgbImage::from_pixel(40, 20, image::Rgb([200, 30, 30]));
        let mut jpeg = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
        enc.set_exif_metadata(exif).unwrap();
        enc.write_image(rgb.as_raw(), 40, 20, ExtendedColorType::Rgb8)
            .unwrap();
        let t = ImageCrateTranscoder
            .transcode(&jpeg, "image/jpeg", &[])
            .unwrap();
        assert_eq!((t.width, t.height), (20, 40));
        assert!(t.variants.iter().all(|v| (v.width, v.height) == (20, 40)));
    }

    #[test]
    fn a_small_image_only_gets_its_own_width() {
        let t = ImageCrateTranscoder
            .transcode(&png(64, 32, true), "image/png", &TARGET_WIDTHS)
            .unwrap();
        assert!(t.variants.iter().all(|v| v.width == 64 && v.height == 32));
        assert_eq!(t.variants.len(), 2);
    }

    #[test]
    fn refuses_bad_and_oversized_input() {
        let tc = ImageCrateTranscoder;
        assert_eq!(
            tc.transcode(b"not an image", "image/png", &TARGET_WIDTHS),
            Err(TranscodeError::Undecodable)
        );
        assert_eq!(
            tc.transcode(&png(8, 8, false), "image/gif", &TARGET_WIDTHS),
            Err(TranscodeError::Unsupported)
        );
        assert_eq!(
            tc.transcode(&png(8, 8, false), "image/avif", &TARGET_WIDTHS),
            Err(TranscodeError::Unsupported)
        );
        // Too wide (cheap to build: one row).
        assert_eq!(
            tc.transcode(
                &png(MAX_SOURCE_SIDE + 1, 1, false),
                "image/png",
                &TARGET_WIDTHS
            ),
            Err(TranscodeError::TooLarge)
        );
        // A truncated PNG is undecodable, not a panic.
        let full = png(300, 300, false);
        assert_eq!(
            tc.transcode(&full[..full.len() / 2], "image/png", &TARGET_WIDTHS),
            Err(TranscodeError::Undecodable)
        );
    }
}
