//! Converting saved videos to MP4 (H.264 video, AAC audio) so they play on
//! phones, TVs and browsers, optionally scaled down to save space.
//!
//! Video is re-encoded on the GPU when the PC has an encoder ffmpeg can use
//! (NVIDIA NVENC, Intel Quick Sync, AMD AMF, Media Foundation), else with
//! OpenH264 on the CPU. Streams that are already compatible are copied
//! as they are, so an H.264/AAC MKV just changes container in seconds.

use crate::player::probe::{Probe, ProbedStream, StreamKind};
use crate::store::DownloadFormat;
use crate::util::{hide_console, thread};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// An H.264 encoder that works on this PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder {
    pub name: &'static str,
    pub label: &'static str,
}

const ENCODERS: &[Encoder] = &[
    Encoder { name: "h264_nvenc", label: "NVIDIA GPU" },
    Encoder { name: "h264_qsv", label: "Intel GPU" },
    Encoder { name: "h264_amf", label: "AMD GPU" },
    Encoder { name: "h264_mf", label: "Windows Media Foundation" },
    Encoder { name: "libopenh264", label: "CPU" },
];

/// Why a saved video could not be converted.
#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("ffmpeg is missing from the Spoutpeak folder")]
    MissingFfmpeg,
    #[error("could not run ffprobe: {0}")]
    Probe(#[source] io::Error),
    #[error("could not read the video file")]
    Unreadable(#[from] serde_json::Error),
    #[error("the file has no video")]
    NoVideo,
    #[error("no H.264 encoder works on this PC")]
    NoEncoder,
    #[error("could not run ffmpeg: {0}")]
    Start(#[source] io::Error),
    #[error("ffmpeg failed: {0}")]
    Wait(#[source] io::Error),
    /// ffmpeg gave up; its last line of output says why.
    #[error("Conversion failed: {reason}")]
    Failed { reason: String },
    #[error("cancelled")]
    Cancelled,
}

fn ffmpeg_tools() -> Result<(std::path::PathBuf, std::path::PathBuf), ConvertError> {
    crate::player::engine::tools().ok_or(ConvertError::MissingFfmpeg)
}

static FOUND: OnceLock<Option<Encoder>> = OnceLock::new();

/// The encoder search result if it has run, without blocking.
pub fn encoder_if_known() -> Option<Option<Encoder>> {
    FOUND.get().copied()
}

/// The first encoder that can encode a short test clip (cached; the test
/// takes about a second, so call it off the UI thread first).
pub fn encoder() -> Option<Encoder> {
    *FOUND.get_or_init(|| {
        let (ffmpeg, _) = ffmpeg_tools().ok()?;
        ENCODERS.iter().copied().find(|encoder| {
            let mut command = Command::new(&ffmpeg);
            command
                .args(["-hide_banner", "-v", "error", "-nostdin", "-f", "lavfi"])
                .args(["-i", "color=black:s=320x240:d=0.2", "-pix_fmt", "yuv420p"])
                .args(["-c:v", encoder.name, "-f", "null", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_console(&mut command);
            command.status().is_ok_and(|s| s.success())
        })
    })
}

fn probe(ffprobe: &Path, input: &Path) -> Result<Probe, ConvertError> {
    let mut command = Command::new(ffprobe);
    command
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(input)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    hide_console(&mut command);
    let output = command.output().map_err(ConvertError::Probe)?;
    Ok(Probe::from_json(&output.stdout)?)
}

/// Text subtitles; MP4 can't hold picture ones.
fn is_text_subtitle(stream: &ProbedStream) -> bool {
    stream.kind == StreamKind::Subtitle
        && matches!(stream.codec.as_str(), "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text")
}

/// Target bitrate in kbit/s for an output height; generous enough that the
/// conversion is hard to tell from the source on a TV.
fn bitrate_kbps(height: u32) -> u32 {
    match height {
        0..=480 => 1_800,
        481..=720 => 3_500,
        721..=1080 => 7_000,
        _ => 16_000,
    }
}

/// Converts `input` into an MP4 at `output` according to `format`.
/// `progress` gets the finished share (0 to 1) about twice a second.
/// Returns the encoder used, or `None` when the video could be copied.
pub fn convert(
    input: &Path,
    output: &Path,
    format: DownloadFormat,
    cancel: &AtomicBool,
    progress: impl Fn(f32),
) -> Result<Option<Encoder>, ConvertError> {
    let (ffmpeg, ffprobe) = ffmpeg_tools()?;
    let info = probe(&ffprobe, input)?;
    let video = info.streams.iter().find(|s| s.is_film()).ok_or(ConvertError::NoVideo)?;
    let target_height = format.max_height().map_or(video.height, |max| video.height.min(max));
    let scale = target_height < video.height;
    let compatible = video.codec == "h264" && matches!(video.pixel_format.as_str(), "yuv420p" | "yuvj420p");
    let duration = info.duration();

    let mut command = Command::new(&ffmpeg);
    command
        .args(["-hide_banner", "-nostdin", "-y", "-v", "error"])
        .arg("-i")
        .arg(input)
        .args(["-map", "0:v:0"]);
    let encoder = if compatible && !scale {
        command.args(["-c:v", "copy"]);
        None
    } else {
        let encoder = encoder().ok_or(ConvertError::NoEncoder)?;
        let rate = bitrate_kbps(target_height);
        if scale {
            command.args(["-vf", &format!("scale=-2:{target_height}")]);
        }
        command
            .args(["-c:v", encoder.name, "-pix_fmt", "yuv420p"])
            .args(["-b:v", &format!("{rate}k")])
            .args(["-maxrate", &format!("{}k", rate * 3 / 2)])
            .args(["-bufsize", &format!("{}k", rate * 2)]);
        Some(encoder)
    };
    for (n, audio) in info.streams.iter().filter(|s| s.kind == StreamKind::Audio).enumerate() {
        command.args(["-map", &format!("0:{}", audio.index)]);
        if audio.codec == "aac" {
            command.args([format!("-c:a:{n}"), "copy".to_owned()]);
        } else {
            command.args([format!("-c:a:{n}"), "aac".to_owned(), format!("-b:a:{n}"), "320k".to_owned()]);
        }
    }
    let mut subtitled = false;
    for subtitles in info.streams.iter().filter(|s| is_text_subtitle(s)) {
        command.args(["-map", &format!("0:{}", subtitles.index)]);
        subtitled = true;
    }
    if subtitled {
        command.args(["-c:s", "mov_text"]);
    }
    command
        .args(["-map_metadata", "0", "-movflags", "+faststart"])
        .args(["-progress", "pipe:1", "-nostats", "-f", "mp4"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut command);

    let mut child = command.spawn().map_err(ConvertError::Start)?;
    let mut stderr = child.stderr.take();
    let errors = thread("convert-stderr", move || {
        let mut text = String::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });
    let errors = match errors {
        Ok(errors) => errors,
        Err(error) => {
            // Nobody would drain its output: don't leave it running.
            let _ = child.kill();
            let _ = child.wait();
            return Err(ConvertError::Start(error));
        }
    };
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            if cancel.load(Ordering::Acquire) {
                let _ = child.kill();
                break;
            }
            let Ok(line) = line else { break };
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok())
                && duration > 0.0
            {
                progress(((us / 1_000_000.0) / duration).clamp(0.0, 1.0) as f32);
            }
        }
    }
    let status = child.wait().map_err(ConvertError::Wait)?;
    let errors = errors.join().unwrap_or_default();
    if cancel.load(Ordering::Acquire) {
        let _ = std::fs::remove_file(output);
        return Err(ConvertError::Cancelled);
    }
    if !status.success() {
        let _ = std::fs::remove_file(output);
        let last = errors.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error");
        return Err(ConvertError::Failed { reason: last.trim().to_owned() });
    }
    progress(1.0);
    Ok(encoder)
}
