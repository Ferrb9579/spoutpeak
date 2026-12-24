//! What ffprobe says about a file (`-print_format json -show_format
//! -show_streams`), as far as the app uses it. Whatever a container leaves
//! out reads as empty or zero.

use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Probe {
    pub streams: Vec<ProbedStream>,
    format: Format,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Format {
    duration: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProbedStream {
    pub index: usize,
    #[serde(rename = "codec_type")]
    pub kind: StreamKind,
    #[serde(rename = "codec_name")]
    pub codec: String,
    #[serde(rename = "pix_fmt")]
    pub pixel_format: String,
    pub width: u32,
    pub height: u32,
    pub color_transfer: String,
    pub color_space: String,
    avg_frame_rate: String,
    r_frame_rate: String,
    disposition: Disposition,
    tags: HashMap<String, String>,
    side_data_list: Vec<SideData>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Disposition {
    attached_pic: u8,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SideData {
    side_data_type: String,
    dv_profile: Option<i64>,
    dv_bl_signal_compatibility_id: Option<i64>,
}

impl Probe {
    pub fn from_json(json: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(json)
    }

    /// Length in seconds; 0 when unknown.
    pub fn duration(&self) -> f64 {
        self.format.duration.parse().unwrap_or(0.0)
    }
}

impl ProbedStream {
    /// Moving pictures, not a cover image.
    pub fn is_film(&self) -> bool {
        self.kind == StreamKind::Video && self.disposition.attached_pic != 1 && self.width > 0 && self.height > 0
    }

    /// A tag's value; containers disagree on the case of the names.
    pub fn tag(&self, name: &str) -> &str {
        self.tags.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map_or("", |(_, value)| value)
    }

    /// Frames per second; 0 when unknown.
    pub fn frame_rate(&self) -> f64 {
        let average = parse_rate(&self.avg_frame_rate);
        if average > 1.0 { average } else { parse_rate(&self.r_frame_rate) }
    }

    /// Dolby Vision whose base layer only looks right after reshaping:
    /// profile 5, or compatibility id 0.
    pub fn needs_dolby_vision(&self) -> bool {
        self.side_data_list
            .iter()
            .find(|data| data.side_data_type == "DOVI configuration record")
            .is_some_and(|data| data.dv_profile == Some(5) || data.dv_bl_signal_compatibility_id == Some(0))
    }
}

/// `24000/1001` or `25`.
fn parse_rate(value: &str) -> f64 {
    match value.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<f64>().unwrap_or(0.0), d.parse::<f64>().unwrap_or(0.0));
            if d > 0.0 { n / d } else { 0.0 }
        }
        None => value.parse().unwrap_or(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_ffprobe_prints() {
        let probe = Probe::from_json(
            br#"{ "streams": [
                { "index": 0, "codec_name": "hevc", "codec_type": "video", "width": 3840, "height": 2160,
                  "pix_fmt": "yuv420p10le", "color_transfer": "smpte2084", "avg_frame_rate": "24000/1001",
                  "r_frame_rate": "24000/1001", "disposition": { "default": 1, "attached_pic": 0 },
                  "side_data_list": [{ "side_data_type": "DOVI configuration record", "dv_profile": 5 }] },
                { "index": 1, "codec_name": "ac3", "codec_type": "audio", "tags": { "LANGUAGE": "eng" } },
                { "index": 2, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 900,
                  "avg_frame_rate": "0/0", "disposition": { "attached_pic": 1 } },
                { "index": 3, "codec_type": "attachment" } ],
              "format": { "filename": "a.mkv", "duration": "5400.5" } }"#,
        )
        .unwrap();
        assert_eq!(probe.duration(), 5400.5);
        let [film, audio, cover, font] = probe.streams.as_slice() else { panic!("{probe:?}") };
        assert!(film.is_film() && film.needs_dolby_vision());
        assert!((film.frame_rate() - 23.976).abs() < 0.001);
        assert_eq!((audio.kind, audio.tag("language"), audio.tag("title")), (StreamKind::Audio, "eng", ""));
        assert!(!cover.is_film());
        assert_eq!(cover.frame_rate(), 0.0);
        assert_eq!(font.kind, StreamKind::Other);
        assert!(Probe::from_json(b"").is_err());
        assert_eq!(Probe::from_json(b"{}").unwrap().duration(), 0.0);
    }
}
