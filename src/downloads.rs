//! Saving streams to disk.
//!
//! Direct links are fetched into a `.part` file that resumes with a Range
//! request. Torrents are downloaded in full by the torrent engine into a
//! staging folder inside the downloads folder (pieces in any order), then
//! hard-linked to their final name, so the data is never stored twice.
//! Optionally the saved file is then converted to MP4 (see `crate::convert`).

use crate::addons::http;
use crate::convert::ConvertError;
use crate::error::NetworkError;
use crate::streaming::{InfoHash, TorrentError};
use crate::addons::types::{Meta, Stream, StreamSource, Video};
use crate::state::{App, spawn, ui};
use crate::store::DownloadFormat;
use crate::util::{Hold, background, data_dir, load_file, save_file};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Why a download or its conversion stopped.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    /// By the user, through Pause, Cancel or Delete.
    #[error("cancelled")]
    Cancelled,
    #[error("Playlist (HLS) streams can't be downloaded")]
    Playlist,
    #[error("This stream can't be downloaded")]
    Unsupported,
    #[error("Could not connect: {0}")]
    Connect(#[from] NetworkError),
    #[error("Server answered HTTP {0}")]
    Status(u16),
    #[error("The download stalled")]
    Stalled,
    #[error("Connection lost: {0}")]
    ConnectionLost(#[source] NetworkError),
    #[error("The connection closed early")]
    ClosedEarly,
    #[error("Could not write the file: {0}")]
    Write(#[source] std::io::Error),
    #[error("Could not save the file: {0}")]
    Save(#[source] std::io::Error),
    #[error(transparent)]
    Torrent(TorrentError),
    #[error(transparent)]
    Convert(ConvertError),
    #[error("The download stopped unexpectedly: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl From<TorrentError> for DownloadError {
    fn from(error: TorrentError) -> Self {
        match error {
            TorrentError::Cancelled => Self::Cancelled,
            error => Self::Torrent(error),
        }
    }
}

impl From<ConvertError> for DownloadError {
    fn from(error: ConvertError) -> Self {
        match error {
            ConvertError::Cancelled => Self::Cancelled,
            error => Self::Convert(error),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DownloadStatus {
    /// Connecting, or waiting for a torrent's details from peers.
    Preparing,
    Downloading,
    /// Re-encoding the saved file into the chosen format.
    Converting,
    Done,
    /// With the reason as shown: the list is saved, errors aren't.
    Failed(String),
    Cancelled,
    /// Stopped by the user; Resume continues from what is on disk.
    Paused,
}

/// Why a download stopped: the app closed while it ran.
const INTERRUPTED: &str = "Interrupted";

impl DownloadStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Preparing | Self::Downloading | Self::Converting)
    }

    /// Stopped with its partial file kept, so Resume can continue it.
    pub fn can_resume(&self) -> bool {
        matches!(self, Self::Paused | Self::Cancelled | Self::Failed(_))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Download {
    pub id: u64,
    /// "Show - S1E2 Title" or the movie name.
    pub title: String,
    /// The stream's own name (quality, addon tag).
    pub source: String,
    pub poster: Option<String>,
    pub stream: Stream,
    /// Name without extension; the extension is known once the server
    /// answers.
    pub stem: String,
    /// The saved file, once there is one. While a conversion is pending this
    /// is the original; afterwards the converted MP4.
    pub file: Option<PathBuf>,
    pub received: u64,
    pub total: Option<u64>,
    pub status: DownloadStatus,
    /// Chosen when the download started.
    #[serde(default)]
    pub format: DownloadFormat,
    #[serde(skip)]
    pub speed: f64,
    /// Torrent peers while downloading.
    #[serde(skip)]
    pub swarm: Option<crate::streaming::Swarm>,
    /// Share of the conversion done, 0 to 1.
    #[serde(skip)]
    pub converted: f32,
    /// The encoder doing the conversion ("NVIDIA GPU", …).
    #[serde(skip)]
    pub encoder: Option<&'static str>,
    #[serde(skip)]
    cancel: Arc<AtomicBool>,
    /// The running task was stopped by Pause (rather than Cancel).
    #[serde(skip)]
    pausing: bool,
}

impl Download {
    pub fn fraction(&self) -> Option<f32> {
        if self.status == DownloadStatus::Converting {
            return Some(self.converted);
        }
        self.total
            .filter(|t| *t > 0)
            .map(|t| (self.received as f64 / t as f64).clamp(0.0, 1.0) as f32)
    }

    /// Its torrent pieces are still needed. Once the file is saved only the
    /// conversion is left, which reads that file.
    fn needs_pieces(&self) -> bool {
        self.file.is_none() && self.status != DownloadStatus::Done
    }

    fn info_hash(&self) -> Option<InfoHash> {
        match self.stream.source() {
            StreamSource::Torrent { info_hash, .. } => info_hash.parse().ok(),
            _ => None,
        }
    }
}

/// Unfinished torrent downloads, one sub-folder per info hash. Inside the
/// downloads folder so finished files can be hard-linked out of it.
fn staging_folder() -> PathBuf {
    folder().join(".incomplete")
}

/// Removes staging folders no unfinished download needs (left behind when
/// the app closed before a finished download's copy was cleaned up).
pub fn clean_staging(list: &[Download]) {
    let needed: std::collections::HashSet<String> = list
        .iter()
        .filter(|d| d.needs_pieces())
        .filter_map(Download::info_hash)
        .map(|hash| hash.to_string())
        .collect();
    let Ok(entries) = std::fs::read_dir(staging_folder()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !needed.contains(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Hard-links `from` to `to` (same drive: instant, no extra space), else
/// copies it.
async fn link_or_copy(from: PathBuf, to: PathBuf) -> Result<(), DownloadError> {
    tokio::task::spawn_blocking(move || {
        std::fs::hard_link(&from, &to)
            .or_else(|_| std::fs::copy(&from, &to).map(|_| ()))
            .map_err(DownloadError::Save)
    })
    .await?
}

static CUSTOM_FOLDER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Uses `dir` for new downloads; empty restores the default.
pub fn set_custom_folder(dir: &str) {
    *CUSTOM_FOLDER.hold() = dir.trim().to_owned();
}

/// The chosen folder, else `<Downloads>/Spoutpeak`.
pub fn folder() -> PathBuf {
    let custom = CUSTOM_FOLDER.hold().clone();
    let dir = if custom.is_empty() {
        dirs::download_dir()
            .unwrap_or_else(|| data_dir().join("downloads"))
            .join("Spoutpeak")
    } else {
        PathBuf::from(custom)
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn part_path(stem: &str) -> PathBuf {
    folder().join(format!("{stem}.part"))
}

fn list_path() -> PathBuf {
    data_dir().join("downloads.json")
}

pub fn load() -> Vec<Download> {
    let mut list: Vec<Download> = load_file(&list_path()).unwrap_or_default();
    for item in &mut list {
        // The app closed mid-download; the .part file lets Retry resume.
        if item.status.is_active() {
            item.status = DownloadStatus::Failed(INTERRUPTED.into());
        }
    }
    list
}

fn save(list: &[Download]) {
    if let Ok(bytes) = serde_json::to_vec_pretty(list) {
        save_file(list_path(), bytes);
    }
}

/// Keeps characters every file system accepts.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(['.', ' ']).chars().take(120).collect::<String>();
    if trimmed.is_empty() { "Video".to_owned() } else { trimmed }
}

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "webm", "m4v", "ts", "wmv", "flv", "mpg", "mpeg", "m2ts",
];

fn extension_of(name: &str) -> Option<String> {
    let name = name.split(['?', '#']).next().unwrap_or(name);
    let ext = Path::new(name).extension()?.to_str()?.to_lowercase();
    VIDEO_EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

fn extension_for(stream: &Stream, url: &str, content_type: Option<&str>) -> String {
    stream
        .behavior_hints
        .filename
        .as_deref()
        .and_then(extension_of)
        .or_else(|| extension_of(url))
        .or_else(|| {
            let kind = content_type?.split(';').next()?.trim().to_lowercase();
            Some(
                match kind.as_str() {
                    "video/mp4" => "mp4",
                    "video/webm" => "webm",
                    "video/x-msvideo" => "avi",
                    "video/quicktime" => "mov",
                    "video/mp2t" => "ts",
                    _ => "mkv",
                }
                .to_owned(),
            )
        })
        .unwrap_or_else(|| "mkv".to_owned())
}

/// A free `<stem>.<ext>` in the downloads folder.
fn unique_file(stem: &str, ext: &str) -> PathBuf {
    let dir = folder();
    let mut candidate = dir.join(format!("{stem}.{ext}"));
    let mut number = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({number}).{ext}"));
        number += 1;
    }
    candidate
}

/// Puts the converted file in the original's place and returns its path. The
/// original goes last, so a failure never costs both.
fn replace_original(
    source: &Path,
    converted: &Path,
    name: impl FnOnce() -> PathBuf,
) -> std::io::Result<PathBuf> {
    if source.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")) {
        std::fs::rename(converted, source)?;
        return Ok(source.to_owned());
    }
    let target = name();
    std::fs::rename(converted, &target)?;
    let _ = std::fs::remove_file(source);
    Ok(target)
}

enum Progress {
    Started { total: Option<u64>, received: u64 },
    Tick { received: u64, speed: f64, swarm: Option<crate::streaming::Swarm> },
}

/// Streams `url` into `part`, resuming when the file already has bytes and
/// the server honours ranges. Returns the response's content type.
async fn fetch(
    url: String,
    headers: Vec<(String, String)>,
    part: PathBuf,
    cancel: Arc<AtomicBool>,
    report: impl Fn(Progress) + Send + 'static,
) -> Result<Option<String>, DownloadError> {
    use tokio::io::AsyncWriteExt;

    if url.contains(".m3u8") {
        return Err(DownloadError::Playlist);
    }
    let existing = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    let mut request = http()?.get(&url).timeout(Duration::from_secs(60 * 60 * 24));
    for (key, value) in &headers {
        request = request.header(key, value);
    }
    if existing > 0 {
        request = request.header("Range", format!("bytes={existing}-"));
    }
    let mut response = request
        .send()
        .await
        .map_err(NetworkError::from)?;
    let status = response.status();
    if !status.is_success() {
        return Err(DownloadError::Status(status.as_u16()));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if content_type.as_deref().is_some_and(|t| t.contains("mpegurl")) {
        return Err(DownloadError::Playlist);
    }
    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing > 0;
    let start = if resumed { existing } else { 0 };
    let total = response.content_length().map(|length| length + start);
    let mut file = if resumed {
        tokio::fs::OpenOptions::new().append(true).open(&part).await
    } else {
        tokio::fs::File::create(&part).await
    }
    .map_err(DownloadError::Write)?;
    report(Progress::Started { total, received: start });

    let mut received = start;
    let mut window_bytes = 0u64;
    let mut window_start = Instant::now();
    let mut last_report = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = file.flush().await;
            return Err(DownloadError::Cancelled);
        }
        let chunk = match tokio::time::timeout(Duration::from_secs(120), response.chunk()).await {
            Err(_) => return Err(DownloadError::Stalled),
            Ok(Err(e)) => return Err(DownloadError::ConnectionLost(e.into())),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => chunk,
        };
        file.write_all(&chunk)
            .await
            .map_err(DownloadError::Write)?;
        received += chunk.len() as u64;
        window_bytes += chunk.len() as u64;
        if last_report.elapsed() >= Duration::from_millis(500) {
            let elapsed = window_start.elapsed().as_secs_f64().max(0.001);
            report(Progress::Tick { received, speed: window_bytes as f64 / elapsed, swarm: None });
            last_report = Instant::now();
            if elapsed > 3.0 {
                window_bytes = 0;
                window_start = Instant::now();
            }
        }
    }
    file.flush().await.map_err(DownloadError::Write)?;
    if total.is_some_and(|t| received < t) {
        return Err(DownloadError::ClosedEarly);
    }
    report(Progress::Tick { received, speed: 0.0, swarm: None });
    Ok(content_type)
}

impl App {
    /// Starts saving `stream` for the title open in the detail view.
    pub fn download_stream(&self, stream: &Stream) {
        let (meta, video) = self.detail.peek(|d| (d.best_meta(), d.video.clone()));
        self.download_with(stream, meta, video);
    }

    /// Use the playing video's metadata; the detail page may show another title.
    pub fn download_current_video(&self) {
        if let Some((stream, meta, video)) = self.player.current_media() {
            self.download_with(&stream, meta, video);
        }
    }

    fn download_with(&self, stream: &Stream, meta: Option<Meta>, video: Option<Video>) {
        if !matches!(stream.source(), StreamSource::Url(_) | StreamSource::Torrent { .. }) {
            self.notify("This stream can't be downloaded");
            return;
        }
        if matches!(stream.source(), StreamSource::Url(url) if Path::new(&url).is_absolute() || url.starts_with("file:")) {
            self.notify("This video is already saved on your device");
            return;
        }
        let title = download_title(meta.as_ref(), video.as_ref(), stream);
        let duplicate = self.downloads.peek(|list| {
            list.iter()
                .any(|d| d.stream == *stream && d.status != DownloadStatus::Cancelled)
        });
        if duplicate {
            self.notify("Already in Downloads");
            return;
        }
        let stem = {
            let base = sanitize(&title);
            let taken = |s: &str| self.downloads.peek(|l| l.iter().any(|d| d.stem == s));
            let mut stem = base.clone();
            let mut number = 2;
            while taken(&stem) || part_path(&stem).exists() {
                stem = format!("{base} ({number})");
                number += 1;
            }
            stem
        };
        let id = self.downloads.peek(|l| l.iter().map(|d| d.id).max().unwrap_or(0) + 1);
        let item = Download {
            id,
            title,
            source: stream.headline().replace('\n', " "),
            poster: meta.as_ref().and_then(|m| m.poster.clone()),
            stream: stream.clone(),
            stem,
            file: None,
            received: 0,
            total: None,
            status: DownloadStatus::Preparing,
            format: self.profile.peek(|p| p.settings.download_format),
            speed: 0.0,
            swarm: None,
            converted: 0.0,
            encoder: None,
            cancel: Arc::new(AtomicBool::new(false)),
            pausing: false,
        };
        self.downloads.write(|list| list.insert(0, item));
        self.save_downloads();
        self.notify("Download started. Follow it under Downloads.");
        self.run_download(id);
    }

    fn save_downloads(&self) {
        self.downloads.peek(|list| save(list));
        self.keep_unfinished_torrents();
    }

    /// A download that began as a stream continues in the torrent cache:
    /// what it has so far must outlive the cache's limits.
    pub fn keep_unfinished_torrents(&self) {
        let hashes = self.downloads.peek(|list| {
            list.iter()
                .filter(|d| d.needs_pieces() && d.status != DownloadStatus::Cancelled)
                .filter_map(Download::info_hash)
                .collect()
        });
        crate::streaming::keep(hashes);
    }

    /// Lets go of a torrent's staging folder, unless another download (an
    /// episode of the same season, say) still collects pieces there.
    fn release_staging(&self, hash: InfoHash) {
        let needed = self.downloads.peek(|list| {
            list.iter().any(|d| d.needs_pieces() && d.info_hash() == Some(hash))
        });
        if !needed {
            background("release-staging", move || {
                crate::streaming::finish_download(hash, &staging_folder());
            });
        }
    }

    fn update_download(&self, id: u64, change: impl FnOnce(&mut Download)) {
        self.downloads.write(|list| {
            if let Some(item) = list.iter_mut().find(|d| d.id == id) {
                change(item);
            }
        });
    }

    fn run_download(&self, id: u64) {
        let Some((stream, stem, cancel, format, file)) = self.downloads.peek(|l| {
            l.iter().find(|d| d.id == id).map(|d| {
                (d.stream.clone(), d.stem.clone(), d.cancel.clone(), d.format, d.file.clone())
            })
        }) else {
            return;
        };
        // Saved already, but the conversion did not finish (failed,
        // cancelled or the app closed): only convert again.
        if format != DownloadFormat::Original
            && let Some(file) = file.filter(|f| f.exists())
        {
            self.convert_download(id, file);
            return;
        }
        let headers: Vec<(String, String)> = stream
            .behavior_hints
            .proxy_headers
            .request
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let source = stream.source();
        spawn(
            async move {
                let report = move |progress: Progress| {
                    ui(move |app| {
                        app.update_download(id, |d| match progress {
                            Progress::Started { total, received } => {
                                d.status = DownloadStatus::Downloading;
                                d.total = total;
                                d.received = received;
                            }
                            Progress::Tick { received, speed, swarm } => {
                                d.received = received;
                                d.speed = speed;
                                d.swarm = swarm;
                            }
                        })
                    })
                };
                match source {
                    StreamSource::Url(url) => {
                        let part = part_path(&stem);
                        let content_type =
                            fetch(url.clone(), headers, part.clone(), cancel, report).await?;
                        let ext = extension_for(&stream, &url, content_type.as_deref());
                        let target = unique_file(&stem, &ext);
                        tokio::fs::rename(&part, &target)
                            .await
                            .map_err(DownloadError::Save)?;
                        Ok(target)
                    }
                    StreamSource::Torrent { info_hash, file_idx, trackers } => {
                        let staging = staging_folder();
                        let started = AtomicBool::new(false);
                        let downloaded = crate::streaming::download_file(
                            &info_hash,
                            file_idx,
                            &trackers,
                            &staging,
                            &cancel,
                            |p| {
                                if !started.swap(true, Ordering::Relaxed) {
                                    report(Progress::Started { total: Some(p.total), received: p.received });
                                } else {
                                    report(Progress::Tick {
                                        received: p.received,
                                        speed: p.speed,
                                        swarm: p.swarm,
                                    });
                                }
                            },
                        )
                        .await?;
                        let ext = stream
                            .behavior_hints
                            .filename
                            .as_deref()
                            .and_then(extension_of)
                            .or_else(|| extension_of(&downloaded.name))
                            .unwrap_or_else(|| "mkv".to_owned());
                        let target = unique_file(&stem, &ext);
                        link_or_copy(downloaded.path, target.clone()).await?;
                        Ok(target)
                    }
                    _ => Err(DownloadError::Unsupported),
                }
            },
            move |app, result: Result<PathBuf, DownloadError>| match result {
                Ok(target) => {
                    app.update_download(id, |d| {
                        d.file = Some(target.clone());
                        d.speed = 0.0;
                        d.swarm = None;
                    });
                    let hash = app.downloads.peek(|l| {
                        l.iter().find(|d| d.id == id).and_then(Download::info_hash)
                    });
                    if let Some(hash) = hash {
                        app.release_staging(hash);
                    }
                    if format == DownloadFormat::Original {
                        app.download_done(id);
                    } else {
                        app.save_downloads();
                        app.convert_download(id, target);
                    }
                }
                Err(error) => app.download_failed(id, &error),
            },
        );
    }

    /// Converts the saved original `source` into the download's format,
    /// then replaces it with the MP4.
    fn convert_download(&self, id: u64, source: PathBuf) {
        let Some((stem, cancel, format)) = self.downloads.peek(|l| {
            l.iter().find(|d| d.id == id).map(|d| (d.stem.clone(), d.cancel.clone(), d.format))
        }) else {
            return;
        };
        self.update_download(id, |d| {
            d.status = DownloadStatus::Converting;
            d.converted = 0.0;
            d.encoder = None;
        });
        self.save_downloads();
        spawn(
            async move {
                tokio::task::spawn_blocking(move || {
                    let temp = folder().join(format!("{stem}.converting.mp4"));
                    let encoder = crate::convert::encoder();
                    ui(move |app| app.update_download(id, |d| d.encoder = encoder.map(|e| e.label)));
                    let last = std::sync::Mutex::new(Instant::now());
                    let used = crate::convert::convert(&source, &temp, format, &cancel, |share| {
                        let mut last = last.hold();
                        if last.elapsed() >= Duration::from_millis(400) || share >= 1.0 {
                            *last = Instant::now();
                            ui(move |app| app.update_download(id, |d| d.converted = share));
                        }
                    })?;
                    let target = replace_original(&source, &temp, || unique_file(&stem, "mp4"))
                        .map_err(DownloadError::Save)?;
                    Ok::<_, DownloadError>((target, used))
                })
                .await?
            },
            move |app, result| match result {
                Ok((target, used)) => {
                    let total = std::fs::metadata(&target).map(|m| m.len()).ok();
                    app.update_download(id, |d| {
                        d.file = Some(target);
                        d.total = total;
                        d.received = total.unwrap_or(d.received);
                        // `None`: the video was already compatible and only copied.
                        d.encoder = used.map(|e| e.label);
                    });
                    app.download_done(id);
                }
                Err(error) => app.download_failed(id, &error),
            },
        );
    }

    fn download_done(&self, id: u64) {
        self.update_download(id, |d| {
            d.status = DownloadStatus::Done;
            d.speed = 0.0;
            d.swarm = None;
        });
        let title = self.downloads.peek(|l| l.iter().find(|d| d.id == id).map(|d| d.title.clone()));
        self.notify(format!("Downloaded {}", title.unwrap_or_default()));
        self.save_downloads();
    }

    fn download_failed(&self, id: u64, error: &DownloadError) {
        self.update_download(id, |d| {
            d.speed = 0.0;
            d.swarm = None;
            d.status = match error {
                DownloadError::Cancelled if d.pausing => DownloadStatus::Paused,
                DownloadError::Cancelled => DownloadStatus::Cancelled,
                error => DownloadStatus::Failed(error.to_string()),
            };
        });
        self.save_downloads();
    }

    pub fn cancel_download(&self, id: u64) {
        self.downloads.peek(|l| {
            if let Some(item) = l.iter().find(|d| d.id == id) {
                item.cancel.store(true, Ordering::Release);
            }
        });
    }

    /// Stops a running download, keeping what is on disk for Resume. A
    /// conversion can't be paused, so it is cancelled.
    pub fn pause_download(&self, id: u64) {
        self.update_download(id, |d| {
            if d.status.is_active() {
                d.pausing = d.status != DownloadStatus::Converting;
                d.cancel.store(true, Ordering::Release);
            }
        });
    }

    pub fn pause_all_downloads(&self) {
        let ids: Vec<u64> = self.downloads.peek(|l| {
            l.iter()
                .filter(|d| matches!(d.status, DownloadStatus::Preparing | DownloadStatus::Downloading))
                .map(|d| d.id)
                .collect()
        });
        for id in ids {
            self.pause_download(id);
        }
    }

    /// Resumes every paused, cancelled or failed download.
    pub fn resume_all_downloads(&self) {
        let ids: Vec<u64> = self.downloads.peek(|l| {
            l.iter().filter(|d| d.status.can_resume()).map(|d| d.id).collect()
        });
        for id in ids {
            self.retry_download(id);
        }
    }

    /// Picks up downloads the app was running when it last closed.
    pub fn resume_interrupted_downloads(&self) {
        let ids: Vec<u64> = self.downloads.peek(|l| {
            l.iter()
                .filter(|d| matches!(&d.status, DownloadStatus::Failed(r) if r == INTERRUPTED))
                .map(|d| d.id)
                .collect()
        });
        for id in ids {
            self.retry_download(id);
        }
    }

    /// Takes finished downloads off the list. Their files stay.
    pub fn clear_finished_downloads(&self) {
        self.downloads.write(|l| l.retain(|d| d.status != DownloadStatus::Done));
        self.save_downloads();
    }

    /// Plays a download that is still coming in, from the torrent engine
    /// (which shares pieces with the download) or the original link.
    pub fn watch_download(&self, id: u64) {
        if let Some(stream) = self.downloads.peek(|l| l.iter().find(|d| d.id == id).map(|d| d.stream.clone())) {
            self.play_with(&stream, None, None);
        }
    }

    /// Restarts a failed or cancelled download, continuing its partial file.
    pub fn retry_download(&self, id: u64) {
        self.update_download(id, |d| {
            d.cancel = Arc::new(AtomicBool::new(false));
            d.pausing = false;
            d.status = DownloadStatus::Preparing;
            d.speed = 0.0;
            d.swarm = None;
        });
        self.save_downloads();
        self.run_download(id);
    }

    /// Forgets the entry and deletes its file (finished or partial).
    pub fn delete_download(&self, id: u64) {
        let removed = self.downloads.write(|list| {
            let index = list.iter().position(|d| d.id == id)?;
            Some(list.remove(index))
        });
        if let Some(item) = removed {
            item.cancel.store(true, Ordering::Release);
            let part = part_path(&item.stem);
            let converting = folder().join(format!("{}.converting.mp4", item.stem));
            let file = item.file.clone();
            let hash = item.info_hash();
            // Give a running task a moment to notice the cancel and close
            // its handle before the files go.
            background("delete-download", move || {
                std::thread::sleep(Duration::from_millis(800));
                let _ = std::fs::remove_file(part);
                let _ = std::fs::remove_file(converting);
                if let Some(file) = file {
                    let _ = std::fs::remove_file(file);
                }
                if let Some(hash) = hash {
                    ui(move |app| app.release_staging(hash));
                }
            });
        }
        self.save_downloads();
    }

    pub fn play_download(&self, id: u64) {
        let file = self.downloads.peek(|l| {
            l.iter().find(|d| d.id == id).and_then(|d| d.file.clone())
        });
        match file {
            Some(file) if file.exists() => {
                self.play_url(file.to_string_lossy().into_owned());
            }
            _ => self.notify("The file is missing. It may have been moved or deleted."),
        }
    }

    pub fn reveal_download(&self, id: u64) {
        let file = self.downloads.peek(|l| {
            l.iter().find(|d| d.id == id).and_then(|d| d.file.clone())
        });
        let target = file
            .and_then(|f| f.parent().map(Path::to_path_buf))
            .unwrap_or_else(folder);
        if open::that_detached(&target).is_err() {
            self.notify("Could not open the folder");
        }
    }

    pub fn open_download_folder(&self) {
        if open::that_detached(folder()).is_err() {
            self.notify("Could not open the folder");
        }
    }
}

fn download_title(meta: Option<&Meta>, video: Option<&Video>, stream: &Stream) -> String {
    let name = meta
        .map(|m| m.title().to_owned())
        .or_else(|| stream.behavior_hints.filename.clone())
        .or_else(|| stream.name.clone())
        .unwrap_or_else(|| "Video".to_owned());
    match (meta, video) {
        (Some(meta), Some(video)) if meta.videos.len() > 1 => {
            format!("{name} - {}", video.label())
        }
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_replaces_the_original_only_once_it_is_in_place() {
        let dir = crate::util::TestDir::new("convert");
        let (mkv, mp4, temp) = (dir.0.join("a.mkv"), dir.0.join("a.mp4"), dir.0.join("temp"));
        std::fs::write(&mkv, "original").unwrap();
        assert!(replace_original(&mkv, &temp, || mp4.clone()).is_err());
        assert!(mkv.exists(), "a failed swap keeps the original");
        std::fs::write(&temp, "first").unwrap();
        assert_eq!(replace_original(&mkv, &temp, || mp4.clone()).unwrap(), mp4);
        assert!(!mkv.exists());
        std::fs::write(&temp, "second").unwrap();
        assert_eq!(replace_original(&mp4, &temp, || dir.0.join("unused")).unwrap(), mp4);
        assert_eq!(std::fs::read(&mp4).unwrap(), b"second");
    }
}
