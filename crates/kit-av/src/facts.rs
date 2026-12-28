use serde::Deserialize;

/// What is known about a file without decoding it. What the file does not tell is `None`.
///
/// The double of a test starts with `MediaFacts::default()` and sets what it needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MediaFacts {
    /// There is something to hear.
    pub has_audio: bool,
    /// There is a moving picture. Not for a photo, nor for the cover of a song.
    pub has_video: bool,
    /// Width of the picture in square pixels as it is shown, so after the rotation that phones note in their videos. The
    /// rotation that a camera notes in a photo (EXIF) is not applied.
    pub width: Option<u32>,
    /// Its height.
    pub height: Option<u32>,
    /// Length of a recording in milliseconds.
    pub duration_ms: Option<u64>,
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    #[serde(default)]
    format: Format,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
    sample_aspect_ratio: Option<String>,
    duration: Option<String>,
    #[serde(default)]
    disposition: Disposition,
    #[serde(default)]
    side_data_list: Vec<SideData>,
}

#[derive(Default, Deserialize)]
struct Disposition {
    #[serde(default)]
    attached_pic: i64,
}

#[derive(Deserialize)]
struct SideData {
    rotation: Option<f64>,
}

#[derive(Default, Deserialize)]
struct Format {
    format_name: Option<String>,
    duration: Option<String>,
    #[serde(default)]
    tags: Tags,
}

#[derive(Default, Deserialize)]
struct Tags {
    major_brand: Option<String>,
}

/// Photos in the container of a video (HEIC, AVIF). Many consist of tiles, and older versions of `ffprobe` give the size of
/// one tile for that of the photo.
pub(crate) const PHOTO_BRANDS: [&str; 8] = [
    "heic", "heix", "heim", "heis", "mif1", "mif2", "miaf", "avif",
];

/// Reads the JSON of `ffprobe`. `None` if it is not that, if the file has neither a picture nor sound, or if it is a photo in
/// the container of a video (HEIC, AVIF), whose size it does not tell reliably. `None` also for a photo without a size, which
/// is all that `ffprobe` says of one that is broken or too large.
#[must_use]
pub fn parse_probe(json: &[u8]) -> Option<MediaFacts> {
    let probe: Probe = serde_json::from_slice(json).ok()?;
    let brand = probe.format.tags.major_brand.as_deref();
    if brand.is_some_and(|b| PHOTO_BRANDS.contains(&b)) {
        return None;
    }
    let of_kind = |kind: &'static str| {
        probe.streams.iter().find(move |s| {
            // The cover of a song is not its picture.
            s.codec_type.as_deref() == Some(kind) && s.disposition.attached_pic == 0
        })
    };
    let (picture, sound) = (of_kind("video"), of_kind("audio"));
    let main = picture.or(sound)?;

    // ffprobe takes a still for a video of one frame.
    let still = probe
        .format
        .format_name
        .is_some_and(|name| name.ends_with("_pipe"));

    let side = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    // In a photo it is the resolution for printing, which no viewer applies.
    let stretch = main.sample_aspect_ratio.as_deref().filter(|_| !still);
    let stretch = stretch.and_then(ratio);
    let shown = main.width.map(|w| stretched(w, stretch));
    let (mut width, mut height) = (side(shown), side(main.height));
    let rotation = main.side_data_list.iter().find_map(|s| s.rotation);
    if rotation.is_some_and(|r| (r.abs() % 180.0 - 90.0).abs() < 45.0) {
        std::mem::swap(&mut width, &mut height);
    }

    if still && (width.is_none() || height.is_none()) {
        return None;
    }
    let duration_ms = [&probe.format.duration, &main.duration]
        .into_iter()
        .filter(|_| !still)
        .find_map(|d| milliseconds(d.as_deref()?));
    Some(MediaFacts {
        has_audio: sound.is_some(),
        has_video: picture.is_some() && !still,
        width,
        height,
        duration_ms,
    })
}

/// `4:3` as two numbers. `0:1` stands for unknown.
fn ratio(text: &str) -> Option<(i64, i64)> {
    let (wide, high) = text.split_once(':')?;
    let (wide, high) = (wide.parse().ok()?, high.parse().ok()?);
    (wide > 0 && high > 0).then_some((wide, high))
}

/// The width in square pixels.
fn stretched(width: i64, ratio: Option<(i64, i64)>) -> i64 {
    let Some((wide, high)) = ratio else {
        return width;
    };
    // To the nearest, as players do. A number beyond all reason is no width at all.
    width
        .checked_mul(wide)
        .and_then(|w| w.checked_add(high / 2))
        .map_or(0, |w| w / high)
}

fn milliseconds(seconds: &str) -> Option<u64> {
    let ms = (seconds.parse::<f64>().ok()? * 1000.0).round();
    // Up to a year: whatever says more is broken.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "in range, as checked"
    )]
    (1.0..=31_536_000_000.0).contains(&ms).then_some(ms as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(json: &str) -> Option<(Option<u32>, Option<u32>, Option<u64>)> {
        parse_probe(json.as_bytes()).map(|f| (f.width, f.height, f.duration_ms))
    }

    #[test]
    fn pictures_and_videos() {
        let video = r#"{"streams":[{"codec_type":"audio","duration":"9"},
            {"codec_type":"video","width":640,"height":360,"duration":"2.0"}],
            "format":{"format_name":"mov,mp4","duration":"2.0416"}}"#;
        assert_eq!(facts(video), Some((Some(640), Some(360), Some(2042))));
        let only_stream = r#"{"streams":[{"codec_type":"video","width":4,"height":2,"duration":"1.5"}],
            "format":{"format_name":"mov","duration":"N/A"}}"#;
        assert_eq!(facts(only_stream), Some((Some(4), Some(2), Some(1500))));
        let still = r#"{"streams":[{"codec_type":"video","width":4,"height":2,"duration":"0.04"}],
            "format":{"format_name":"png_pipe","duration":"0.04"}}"#;
        assert_eq!(facts(still), Some((Some(4), Some(2), None)));
        for (rotation, sides) in [
            ("-90", (2, 4)),
            ("90.0", (2, 4)),
            ("180", (4, 2)),
            ("270", (2, 4)),
        ] {
            let phone = format!(
                r#"{{"streams":[{{"codec_type":"video","width":4,"height":2,
                    "side_data_list":[{{}},{{"rotation":{rotation}}}]}}]}}"#
            );
            assert_eq!(
                facts(&phone),
                Some((Some(sides.0), Some(sides.1), None)),
                "{rotation}"
            );
        }
    }

    #[test]
    fn pixels_that_are_not_square() {
        for (ratio, width) in [
            ("4:3", Some(1920)),
            ("1:1", Some(1440)),
            ("0:1", Some(1440)),
            ("N/A", Some(1440)),
            ("3:0", Some(1440)),
            ("1:9000", None),
            ("9223372036854775807:1", None),
        ] {
            let video = format!(
                r#"{{"streams":[{{"codec_type":"video","width":1440,"height":1080,
                    "sample_aspect_ratio":"{ratio}"}}]}}"#
            );
            assert_eq!(facts(&video), Some((width, Some(1080), None)), "{ratio}");
        }
        let scan = r#"{"streams":[{"codec_type":"video","width":1728,"height":1100,
            "sample_aspect_ratio":"204:98"}],"format":{"format_name":"jpeg_pipe"}}"#;
        assert_eq!(facts(scan), Some((Some(1728), Some(1100), None)));
    }

    #[test]
    fn what_can_be_heard_and_seen() {
        let kinds = |json: &str| parse_probe(json.as_bytes()).map(|f| (f.has_audio, f.has_video));
        let sound = r#"{"codec_type":"audio"}"#;
        let picture = r#"{"codec_type":"video","width":4,"height":2}"#;
        let cover = r#"{"codec_type":"video","disposition":{"attached_pic":1}}"#;
        for (streams, format, expected) in [
            (format!("{picture},{sound}"), "mov,mp4", (true, true)),
            (picture.to_owned(), "mov,mp4", (false, true)),
            (format!("{cover},{sound}"), "mp3", (true, false)),
            (picture.to_owned(), "jpeg_pipe", (false, false)),
        ] {
            let json =
                format!(r#"{{"streams":[{streams}],"format":{{"format_name":"{format}"}}}}"#);
            assert_eq!(kinds(&json), Some(expected), "{json}");
        }
        for (brand, known) in [("heic", false), ("avif", false), ("isom", true)] {
            let json = format!(
                r#"{{"streams":[{picture}],"format":{{"tags":{{"major_brand":"{brand}"}}}}}}"#
            );
            assert_eq!(kinds(&json).is_some(), known, "{brand}");
        }
    }

    #[test]
    fn sound_has_no_picture_even_with_a_cover() {
        let song = r#"{"streams":[{"codec_type":"video","width":500,"height":500,
            "disposition":{"attached_pic":1}},{"codec_type":"audio"}],"format":{"duration":"61"}}"#;
        assert_eq!(facts(song), Some((None, None, Some(61_000))));
    }

    #[test]
    fn what_makes_no_sense_is_left_out() {
        for duration in ["0", "-3", "NaN", "inf", "1e300", "", "0.0001"] {
            let odd = format!(
                r#"{{"streams":[{{"codec_type":"video","width":0,"height":-1}}],
                    "format":{{"duration":"{duration}"}}}}"#
            );
            assert_eq!(facts(&odd), Some((None, None, None)), "{duration}");
        }
        for nothing in [
            "",
            "[]",
            "{}",
            r#"{"streams":[{"codec_type":"subtitle"}]}"#,
            r#"{"streams":[{"codec_type":"video"}],"format":{"format_name":"jpeg_pipe"}}"#,
            r#"{"streams":[{"codec_type":"video","disposition":{"attached_pic":1}}]}"#,
        ] {
            assert_eq!(facts(nothing), None, "{nothing}");
        }
    }
}
