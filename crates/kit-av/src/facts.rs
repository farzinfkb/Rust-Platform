use serde::Deserialize;

/// What is known about a file without decoding it. What the file does not tell is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MediaFacts {
    /// Width of the picture in pixels as it is shown, so after the rotation that phones note in their videos.
    pub width: Option<u32>,
    /// Its height.
    pub height: Option<u32>,
    /// Length of a recording in milliseconds.
    pub duration_ms: Option<u64>,
}

impl MediaFacts {
    /// Facts for the double of a test.
    #[must_use]
    pub const fn new(width: Option<u32>, height: Option<u32>, duration_ms: Option<u64>) -> Self {
        Self {
            width,
            height,
            duration_ms,
        }
    }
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
}

/// Reads the JSON of `ffprobe`. `None` if it is not that, or if the file has neither a picture nor sound.
#[must_use]
pub fn parse_probe(json: &[u8]) -> Option<MediaFacts> {
    let probe: Probe = serde_json::from_slice(json).ok()?;
    let of_kind = |kind: &'static str| {
        probe.streams.iter().find(move |s| {
            // The cover of a song is not its picture.
            s.codec_type.as_deref() == Some(kind) && s.disposition.attached_pic == 0
        })
    };
    let (picture, sound) = (of_kind("video"), of_kind("audio"));
    let main = picture.or(sound)?;

    let side = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    let (mut width, mut height) = (side(main.width), side(main.height));
    let rotation = main.side_data_list.iter().find_map(|s| s.rotation);
    if rotation.is_some_and(|r| (r.abs() % 180.0 - 90.0).abs() < 45.0) {
        std::mem::swap(&mut width, &mut height);
    }

    // ffprobe takes a still for a video of one frame.
    let still = probe
        .format
        .format_name
        .is_some_and(|name| name.ends_with("_pipe"));
    let duration_ms = [&probe.format.duration, &main.duration]
        .into_iter()
        .filter(|_| !still)
        .find_map(|d| milliseconds(d.as_deref()?));
    Some(MediaFacts {
        width,
        height,
        duration_ms,
    })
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
            r#"{"streams":[{"codec_type":"video","disposition":{"attached_pic":1}}]}"#,
        ] {
            assert_eq!(facts(nothing), None, "{nothing}");
        }
    }
}
