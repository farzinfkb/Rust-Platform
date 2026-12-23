//! Decoding an uploaded raster image and re-encoding it as AVIF and WebP at a few widths.
//!
//! Pure CPU work on bytes, no storage and no database: the job in [`crate::variants`] feeds it
//! and stores what comes out. It runs on a blocking thread, with limits that stop decompression
//! bombs (dimensions, pixel count, allocation) before any pixel is decoded.

use std::borrow::Cow;
use std::io::Cursor;

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, Limits,
    codecs::{
        avif::AvifEncoder,
        png::PngDecoder,
        webp::{WebPDecoder, WebPEncoder},
    },
};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use serde::{Deserialize, Serialize};

/// Widest and tallest source accepted, in pixels.
pub const MAX_SOURCE_SIDE: u32 = 8000;
/// Most pixels (width times height) of a source image.
pub const MAX_SOURCE_PIXELS: u64 = 40_000_000;
/// Widest rendition, in pixels: a full-size AVIF of a larger source would hold the encoder for
/// minutes and no screen needs it.
pub const MAX_RENDITION_WIDTH: u32 = 2560;
/// Memory the decoder may allocate.
const MAX_ALLOC: u64 = 512 * 1024 * 1024;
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
    /// AVIF image (`image/avif`).
    Avif,
    /// WebP image (`image/webp`).
    Webp,
}

impl VariantFormat {
    /// Lower-case name, also the file extension of the rendition: `avif` or `webp`.
    pub fn as_str(self) -> &'static str {
        match self {
            VariantFormat::Avif => "avif",
            VariantFormat::Webp => "webp",
        }
    }

    /// MIME type of the format.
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
    /// Encoding of `bytes`.
    pub format: VariantFormat,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The complete encoded file.
    pub bytes: Vec<u8>,
}

/// What came out of one source image (the source's own size is after EXIF rotation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcoded {
    /// Width of the source in pixels.
    pub width: u32,
    /// Height of the source in pixels.
    pub height: u32,
    /// The renditions made, at most one per format and width.
    pub variants: Vec<EncodedVariant>,
}

/// Why an image could not be transcoded. None of these is worth a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeError {
    /// A type that is not decoded here (AVIF, GIF, icons), or an animated WebP or PNG: a rendition
    /// would show its first frame only. The original is served.
    Unsupported,
    /// The bytes are not a valid JPEG, PNG or WebP image.
    Undecodable,
    /// Larger than [`MAX_SOURCE_SIDE`] or [`MAX_SOURCE_PIXELS`].
    TooLarge,
    /// A rendition could not be encoded.
    Encode,
}

/// Makes the renditions of an image. Production uses [`ImageCrateTranscoder`]; tests plug in a
/// fake so they do not pay for AVIF encoding.
pub trait ImageTranscoder: Send + Sync {
    /// Decodes `src` and encodes every format at every width in
    /// `widths` that is narrower than the source, plus the source's own width (at most
    /// [`MAX_RENDITION_WIDTH`]). `widths` is ascending. `content_type` is what the uploader
    /// declared; the bytes may be of another image format (a renamed file).
    fn transcode(
        &self,
        src: &[u8],
        content_type: &str,
        widths: &[u32],
    ) -> Result<Transcoded, TranscodeError>;
}

/// The `image` crate (pure Rust): JPEG, PNG and WebP in; AVIF (lossy, rav1e) and WebP
/// (lossless: the crate has no lossy WebP encoder) out. The declared type must be one of the three;
/// which one it really is comes from the bytes. Colours of an RGB image with an embedded profile
/// (Display P3, Adobe RGB) are converted to sRGB, because the renditions carry no profile.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageCrateTranscoder;

/// True for the source types [`ImageCrateTranscoder`] can decode.
pub(crate) fn can_decode(content_type: &str) -> bool {
    matches!(content_type, "image/jpeg" | "image/png" | "image/webp")
}

/// The format the bytes are in. Browsers declare a type by the file name, so a renamed JPEG arrives
/// as a PNG.
fn detect(src: &[u8]) -> Result<ImageFormat, TranscodeError> {
    match image::guess_format(src) {
        Ok(f @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)) => Ok(f),
        _ => Err(TranscodeError::Undecodable),
    }
}

fn decode(src: &[u8], format: ImageFormat) -> Result<DynamicImage, TranscodeError> {
    let mut decoder = open(src, format).map_err(|_| TranscodeError::Undecodable)?;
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
    let profile = decoder.icc_profile().ok().flatten();
    // Browsers rotate a JPEG by its EXIF orientation; the renditions have no EXIF, so apply it.
    let orientation = decoder.orientation().ok();
    let img = DynamicImage::from_decoder(decoder).map_err(|_| TranscodeError::Undecodable)?;
    // The renditions have 8 bits per channel; more would only double the memory of what follows.
    let color = img.color();
    let mut img = match (
        color.bits_per_pixel() / u16::from(color.channel_count()),
        color.has_alpha(),
    ) {
        (8, _) => img,
        (_, true) => DynamicImage::ImageRgba8(img.into_rgba8()),
        (_, false) => DynamicImage::ImageRgb8(img.into_rgb8()),
    };
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok(match profile {
        Some(icc) => to_srgb(img, &icc),
        None => img,
    })
}

/// The image in sRGB. A profile that cannot be read, or that is not for RGB, is ignored, as browsers
/// do.
fn to_srgb(img: DynamicImage, icc: &[u8]) -> DynamicImage {
    let Ok(profile) = ColorProfile::new_from_slice(icc) else {
        return img;
    };
    if profile.color_space != DataColorSpace::Rgb {
        return img;
    }
    let alpha = img.color().has_alpha();
    let layout = if alpha { Layout::Rgba } else { Layout::Rgb };
    let Ok(transform) = profile.create_transform_8bit(
        layout,
        &ColorProfile::new_srgb(),
        layout,
        TransformOptions::default(),
    ) else {
        return img;
    };
    let mut img = if alpha {
        DynamicImage::ImageRgba8(img.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(img.into_rgb8())
    };
    let pixels: &mut [u8] = match &mut img {
        DynamicImage::ImageRgba8(i) => i,
        DynamicImage::ImageRgb8(i) => i,
        _ => return img,
    };
    // In pieces, so that a large picture is not held twice.
    const PIECE: usize = 3 * 4 * 16 * 1024;
    let mut out = vec![0; PIECE.min(pixels.len())];
    for piece in pixels.chunks_mut(PIECE) {
        let out = &mut out[..piece.len()];
        // Fails only for lengths that do not fit the layout.
        if transform.transform(piece, out).is_ok() {
            piece.copy_from_slice(out);
        }
    }
    img
}

/// Memory for what a PNG carries beside its pixels: a colour profile, texts.
const MAX_METADATA: u64 = 16 * 1024 * 1024;

/// Opens a PNG. Its compressed colour profile is unpacked here already, and one of a few megabytes can hold
/// gigabytes: one over [`MAX_METADATA`] is dropped.
fn open_png(src: &[u8]) -> image::ImageResult<PngDecoder<Cursor<&[u8]>>> {
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(MAX_METADATA);
    PngDecoder::with_limits(Cursor::new(src), limits)
}

fn open(src: &[u8], format: ImageFormat) -> image::ImageResult<Box<dyn ImageDecoder + '_>> {
    Ok(match format {
        ImageFormat::Png => Box::new(open_png(src)?),
        f => Box::new(image::ImageReader::with_format(Cursor::new(src), f).into_decoder()?),
    })
}

/// Whether the file holds an animation.
fn is_animated(src: &[u8], format: ImageFormat) -> bool {
    match format {
        ImageFormat::WebP => WebPDecoder::new(Cursor::new(src)).is_ok_and(|d| d.has_animation()),
        ImageFormat::Png => open_png(src).and_then(|d| d.is_apng()).unwrap_or(false),
        _ => false,
    }
}

fn encode(img: &DynamicImage, format: VariantFormat) -> Result<Vec<u8>, TranscodeError> {
    let (w, h) = (img.width(), img.height());
    let alpha = img.color().has_alpha();
    // 8-bit pixels are encoded in place; only other layouts are converted (a second copy).
    let (raw, color): (Cow<'_, [u8]>, _) = match img {
        DynamicImage::ImageRgba8(i) => (Cow::Borrowed(i.as_raw()), ExtendedColorType::Rgba8),
        DynamicImage::ImageRgb8(i) => (Cow::Borrowed(i.as_raw()), ExtendedColorType::Rgb8),
        i if alpha => (
            Cow::Owned(i.to_rgba8().into_raw()),
            ExtendedColorType::Rgba8,
        ),
        i => (Cow::Owned(i.to_rgb8().into_raw()), ExtendedColorType::Rgb8),
    };
    let mut out = Vec::new();
    match format {
        VariantFormat::Avif => {
            AvifEncoder::new_with_speed_quality(&mut out, AVIF_SPEED, AVIF_QUALITY)
                .write_image(&raw, w, h, color)
        }
        VariantFormat::Webp => WebPEncoder::new_lossless(&mut out).write_image(&raw, w, h, color),
    }
    .map_err(|_| TranscodeError::Encode)?;
    Ok(out)
}

impl ImageTranscoder for ImageCrateTranscoder {
    fn transcode(
        &self,
        src: &[u8],
        content_type: &str,
        widths: &[u32],
    ) -> Result<Transcoded, TranscodeError> {
        if !can_decode(content_type) {
            return Err(TranscodeError::Unsupported);
        }
        let format = detect(src)?;
        if is_animated(src, format) {
            return Err(TranscodeError::Unsupported);
        }
        render(decode(src, format)?, widths)
    }
}

/// `img` at another size. The filter of `image` goes through 32-bit floats, 16 bytes for each pixel of a
/// picture as wide as the source; this one stays in the bytes of the source.
fn resize(img: &DynamicImage, width: u32, height: u32) -> Result<DynamicImage, TranscodeError> {
    let mut out = DynamicImage::new(width, height, img.color());
    let lanczos = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    Resizer::new()
        .resize(img, &mut out, &lanczos)
        .map_err(|_| TranscodeError::Encode)?;
    Ok(out)
}

/// Every format at every target width; a missing one would leave the formats with different widths.
///
/// From the widest down, each made from the one before: resizing a large source once for every width takes
/// several times as long, and the source would stay in memory while the renditions are encoded.
fn render(img: DynamicImage, widths: &[u32]) -> Result<Transcoded, TranscodeError> {
    let (w, h) = (img.width(), img.height());
    let mut targets: Vec<u32> = widths
        .iter()
        .copied()
        .filter(|t| *t > 0 && *t < w)
        .chain([w])
        .map(|t| t.min(MAX_RENDITION_WIDTH))
        .collect();
    targets.dedup();
    // A width listed twice would store the same rendition twice.
    targets.sort_unstable();
    targets.dedup();
    let mut variants = Vec::new();
    let mut current = img;
    for width in targets.into_iter().rev() {
        let height = if width == w {
            h
        } else {
            // Rounded, never zero.
            u32::try_from((u64::from(h) * u64::from(width) + u64::from(w) / 2) / u64::from(w))
                .unwrap_or(h)
                .max(1)
        };
        if width != w {
            current = resize(&current, width, height)?;
        }
        for f in [VariantFormat::Webp, VariantFormat::Avif] {
            variants.push(EncodedVariant {
                format: f,
                width,
                height,
                bytes: encode(&current, f)?,
            });
        }
    }
    // Listed from the narrowest, AVIF before WebP.
    variants.reverse();
    Ok(Transcoded {
        width: w,
        height: h,
        variants,
    })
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
    fn a_huge_colour_profile_is_not_unpacked() {
        let with_profile = |bytes: u64| {
            let mut out = Vec::new();
            let mut enc = image::codecs::png::PngEncoder::new(&mut out);
            enc.set_icc_profile(vec![0; usize::try_from(bytes).unwrap()])
                .unwrap();
            enc.write_image(&[1, 2, 3], 1, 1, ExtendedColorType::Rgb8)
                .unwrap();
            out
        };
        let profile = |src: &[u8]| {
            let mut decoder = open(src, ImageFormat::Png).unwrap();
            decoder.icc_profile().unwrap()
        };
        let small = with_profile(1000);
        assert!(profile(&small).is_some());
        let bomb = with_profile(MAX_METADATA + 1);
        assert!(bomb.len() < 1024 * 1024, "{}", bomb.len());
        assert!(profile(&bomb).is_none());
        assert!(!is_animated(&bomb, ImageFormat::Png));
        assert!(
            decode(&bomb, ImageFormat::Png).is_ok(),
            "only the profile is dropped"
        );
        // The limit is not one for the pixels: these take more than it.
        let large = png(MAX_SOURCE_SIDE, 600, true);
        assert!(decode(&large, ImageFormat::Png).is_ok());
    }

    #[test]
    fn a_wide_source_is_capped() {
        // One pixel high, so the test does not pay for encoding a large picture.
        let src = png(MAX_RENDITION_WIDTH + 700, 1, false);
        let t = ImageCrateTranscoder
            .transcode(&src, "image/png", &[MAX_RENDITION_WIDTH + 100])
            .unwrap();
        assert_eq!(t.width, MAX_RENDITION_WIDTH + 700, "the source's own size");
        let widths: Vec<u32> = t.variants.iter().map(|v| v.width).collect();
        assert_eq!(widths, [MAX_RENDITION_WIDTH; 2], "once per format");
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
    fn a_rendition_made_from_the_next_wider_one_looks_like_one_made_from_the_source() {
        // Waves of all lengths and hard edges.
        let source = image::RgbImage::from_fn(400, 200, |x, y| {
            let wave = (f64::from(x * x) / 600.0).sin() * 60.0;
            let edge = if (x / 23 + y / 17) % 3 == 0 {
                50.0
            } else {
                0.0
            };
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "from 65 to 235"
            )]
            let v = (125.0 + wave + edge) as u8;
            image::Rgb([v, v / 2, 255 - v])
        });
        let source = DynamicImage::ImageRgb8(source);
        let made = render(source.clone(), &[50, 100, 200]).unwrap();
        for v in &made.variants {
            // The lossless one shows the pixels that both formats were made from.
            if v.format == VariantFormat::Webp && v.width < 400 {
                let got = image::load_from_memory(&v.bytes).unwrap().to_rgb8();
                let direct = source
                    .resize_exact(v.width, v.height, image::imageops::FilterType::Lanczos3)
                    .to_rgb8();
                let squares: f64 = got
                    .iter()
                    .zip(direct.iter())
                    .map(|(a, b)| f64::from(a.abs_diff(*b)).powi(2))
                    .sum();
                let psnr = 10.0 * (255.0_f64.powi(2) * got.len() as f64 / squares).log10();
                assert!(psnr > 40.0, "{} wide: {psnr:.1} dB", v.width);
            }
        }
    }

    #[test]
    fn a_failed_encode_is_an_error_not_a_missing_rendition() {
        // Higher than a WebP can be.
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(1, 16_500));
        assert_eq!(render(img, &[]), Err(TranscodeError::Encode));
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
            .transcode(&png(64, 32, true), "image/png", crate::DEFAULT_WIDTHS)
            .unwrap();
        assert!(t.variants.iter().all(|v| v.width == 64 && v.height == 32));
        assert_eq!(t.variants.len(), 2);
    }

    #[test]
    fn a_renamed_image_is_decoded_as_what_it_is() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(16, 8));
        for real in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
            let mut src = Vec::new();
            img.write_to(&mut Cursor::new(&mut src), real).unwrap();
            for declared in ["image/jpeg", "image/png", "image/webp"] {
                let t = ImageCrateTranscoder
                    .transcode(&src, declared, &[])
                    .unwrap_or_else(|e| panic!("{real:?} declared {declared}: {e:?}"));
                assert_eq!((t.width, t.height), (16, 8));
            }
        }
        // Other formats stay out, whatever they are called.
        for other in [
            &b"GIF89a\x01\0\x01\0"[..],
            b"BM\0\0\0\0",
            b"\0\0\0\x20ftypavif",
        ] {
            assert_eq!(
                ImageCrateTranscoder.transcode(other, "image/png", &[]),
                Err(TranscodeError::Undecodable)
            );
        }
    }

    #[test]
    fn refuses_bad_and_oversized_input() {
        let tc = ImageCrateTranscoder;
        assert_eq!(
            tc.transcode(b"not an image", "image/png", crate::DEFAULT_WIDTHS),
            Err(TranscodeError::Undecodable)
        );
        assert_eq!(
            tc.transcode(&png(8, 8, false), "image/gif", crate::DEFAULT_WIDTHS),
            Err(TranscodeError::Unsupported)
        );
        assert_eq!(
            tc.transcode(&png(8, 8, false), "image/avif", crate::DEFAULT_WIDTHS),
            Err(TranscodeError::Unsupported)
        );
        // Too wide (cheap to build: one row).
        assert_eq!(
            tc.transcode(
                &png(MAX_SOURCE_SIDE + 1, 1, false),
                "image/png",
                crate::DEFAULT_WIDTHS
            ),
            Err(TranscodeError::TooLarge)
        );
        // A truncated PNG is undecodable, not a panic.
        let full = png(300, 300, false);
        assert_eq!(
            tc.transcode(&full[..full.len() / 2], "image/png", crate::DEFAULT_WIDTHS),
            Err(TranscodeError::Undecodable)
        );
    }

    #[test]
    fn a_wide_gamut_picture_keeps_its_colours_in_srgb() {
        let pixel = [200, 100, 50];
        let rgb = image::RgbImage::from_pixel(8, 8, image::Rgb(pixel));
        let encoded = |icc: Vec<u8>| {
            let mut out = Vec::new();
            let mut enc = image::codecs::png::PngEncoder::new(&mut out);
            enc.set_icc_profile(icc).unwrap();
            enc.write_image(rgb.as_raw(), 8, 8, ExtendedColorType::Rgb8)
                .unwrap();
            out
        };
        let webp = |src: &[u8]| {
            let t = ImageCrateTranscoder
                .transcode(src, "image/png", &[])
                .unwrap();
            let v = t
                .variants
                .into_iter()
                .find(|v| v.format == VariantFormat::Webp);
            image::load_from_memory(&v.unwrap().bytes)
                .unwrap()
                .to_rgb8()
                .get_pixel(3, 3)
                .0
        };
        // Computed apart from the crate: linear light, P3 to XYZ (D65) to sRGB, sRGB curve.
        let p3 = webp(&encoded(ColorProfile::new_display_p3().encode().unwrap()));
        for (got, want) in p3.iter().zip([215_u8, 93, 31]) {
            assert!(got.abs_diff(want) <= 2, "{p3:?}");
        }
        // sRGB stays what it is, and a broken profile is no reason to refuse.
        let same = webp(&encoded(ColorProfile::new_srgb().encode().unwrap()));
        assert!(same.iter().zip(pixel).all(|(a, b)| a.abs_diff(b) <= 1));
        assert_eq!(webp(&encoded(vec![1, 2, 3])), pixel);
    }

    #[test]
    fn animations_get_no_renditions() {
        // An animation chunk before the image data makes a PNG an APNG.
        let still = png(8, 8, false);
        let chunk = |name: &[u8; 4], data: &[u8]| {
            let mut c = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
            c.extend_from_slice(name);
            c.extend_from_slice(data);
            let mut crc = u32::MAX;
            for b in &c[4..] {
                crc ^= u32::from(*b);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
                }
            }
            c.extend_from_slice(&(!crc).to_be_bytes());
            c
        };
        let mut apng = still[..33].to_vec();
        apng.extend(chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
        apng.extend_from_slice(&still[33..]);

        // A WebP with the animation flag, an ANIM chunk and one frame.
        let mut frame = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::new(8, 8))
            .write_to(&mut Cursor::new(&mut frame), ImageFormat::WebP)
            .unwrap();
        let riff = |name: &[u8; 4], data: &[u8]| {
            let mut c = name.to_vec();
            c.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
            c.extend_from_slice(data);
            c.resize(c.len().next_multiple_of(2), 0);
            c
        };
        let mut body = b"WEBP".to_vec();
        body.extend(riff(b"VP8X", &[2, 0, 0, 0, 7, 0, 0, 7, 0, 0]));
        body.extend(riff(b"ANIM", &[0; 6]));
        let mut anmf = vec![0, 0, 0, 0, 0, 0, 7, 0, 0, 7, 0, 0, 100, 0, 0, 0];
        anmf.extend_from_slice(&frame[12..]);
        body.extend(riff(b"ANMF", &anmf));
        let webp = riff(b"RIFF", &body);

        for (src, ct) in [(apng, "image/png"), (webp, "image/webp")] {
            assert_eq!(
                ImageCrateTranscoder.transcode(&src, ct, &[]),
                Err(TranscodeError::Unsupported),
                "{ct}"
            );
        }
        assert!(
            ImageCrateTranscoder
                .transcode(&still, "image/png", &[])
                .is_ok()
        );
    }
}
