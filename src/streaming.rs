//! Built-in torrent streaming engine.
//!
//! The app asks [`stream_url`] for a torrent file and gets back a plain HTTP
//! URL that ffmpeg (or an external player) can read with seeking. Behind it,
//! librqbit downloads the pieces around the read position first. The HTTP
//! listener only binds to 127.0.0.1 on a random port, and every URL carries
//! a random per-run token, so nothing else on the machine or network can use
//! it. Downloaded pieces stay in a cache for faster replays, limited by size
//! and by how long ago each torrent was last played.

use crate::error::Cause;
use crate::store::{ReadAhead, TorrentSettings};
use crate::util::Hold as _;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{DhtPersistenceConfig, Id20};
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, DhtSessionConfig, FileStream, ListenerMode, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, StreamPriority,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::SeekFrom;
use std::num::NonZeroU32;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};

/// A torrent nobody has streamed for this long stops downloading.
const IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
/// librqbit fetches this much ahead of every open stream (its
/// `PER_STREAM_BUF_DEFAULT`), in file order.
const STREAM_WINDOW: u64 = 32 * 1024 * 1024;
/// A response counts as playback (rather than a probe) once it has sent this
/// much and stayed open this long; only then does read-ahead start. Kept low
/// so a paused player, which stops reading soon after a seek, still counts.
const PLAYING_BYTES: u64 = 1024 * 1024;
const PLAYING_AFTER: Duration = Duration::from_secs(3);
/// A reader that waited this long for a piece is starving: read-ahead backs
/// off so every peer works on the pieces it needs next.
const STARVING_AFTER: Duration = Duration::from_millis(250);
const STARVED_COOLDOWN: Duration = Duration::from_secs(3);
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(30);
/// TCP and uTP port other peers connect to (forwarded by UPnP).
const PEER_PORT: u16 = 49_473;
/// Touched in a cached torrent's folder while it is in use, so its age is
/// the time since it was last played, not since a piece was last written.
const USED_MARKER: &str = ".spoutpeak-used";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long to wait for the torrent's metadata from peers.
const METADATA_TIMEOUT: Duration = Duration::from_secs(50);
const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "webm", "m4v", "ts", "wmv", "flv", "mpg", "mpeg", "m2ts",
];

/// A torrent asked for this recently is about to be read: opening it takes a
/// moment, and cleanup must not delete it in between.
const SETTLING: Duration = Duration::from_secs(10);

type Handle = Arc<ManagedTorrent>;

/// Why a torrent can't be streamed or downloaded.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum TorrentError {
    #[error("invalid info hash")]
    InvalidHash,
    #[error("could not open a local port: {0}")]
    Port(Cause),
    #[error("cannot create the torrent cache: {0}")]
    Cache(Cause),
    #[error("could not start the torrent engine: {0}")]
    Engine(Cause),
    #[error("no peers sent the torrent's details in time")]
    NoPeers,
    #[error("could not open the torrent: {0}")]
    Open(Cause),
    #[error("the torrent was not added")]
    NotAdded,
    #[error("the torrent has no such file")]
    NoSuchFile,
    #[error("the torrent has no video file")]
    NoVideo,
    #[error("could not start the torrent: {0}")]
    Prepare(Cause),
    #[error("could not read the torrent: {0}")]
    Read(Cause),
    #[error("the torrent closed unexpectedly")]
    Closed,
    #[error("torrent error: {0}")]
    Failed(String),
    #[error("the torrent lost its file list")]
    NoFileList,
    #[error("cancelled")]
    Cancelled,
    #[error("a background task stopped: {0}")]
    Task(Cause),
}

impl TorrentError {
    /// How the local server tells the player.
    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidHash => StatusCode::BAD_REQUEST,
            Self::NoSuchFile | Self::NoVideo | Self::Closed => StatusCode::NOT_FOUND,
            Self::NoPeers | Self::Open(_) | Self::NotAdded => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for TorrentError {
    fn into_response(self) -> Response {
        (self.status(), self.to_string()).into_response()
    }
}

/// A torrent's info hash. Addons supply these and they name folders that
/// get created and deleted, so only a real one (40 hex digits) becomes an
/// `InfoHash`. Shows in lower case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InfoHash(Id20);

impl FromStr for InfoHash {
    type Err = TorrentError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // `Id20` also reads base32, which nothing here uses.
        if text.len() != 40 {
            return Err(TorrentError::InvalidHash);
        }
        Id20::from_str(text).map(Self).map_err(|_| TorrentError::InvalidHash)
    }
}

impl std::fmt::Display for InfoHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.as_string())
    }
}

impl InfoHash {
    fn id(self) -> TorrentIdOrHash {
        TorrentIdOrHash::Hash(self.0)
    }

    /// This torrent's folder in `parent`.
    fn folder(self, parent: &FsPath) -> PathBuf {
        parent.join(self.to_string())
    }
}

// ------------------------------------------------------------- public API

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TorrentStats {
    pub peers: u64,
    pub connecting: u64,
    pub discovered: u64,
    pub seeders: u64,
    pub tcp_peers: u64,
    pub utp_peers: u64,
    pub proxy_peers: u64,
    /// Bytes per second.
    pub download_speed: f64,
    /// Share of the streamed file downloaded so far, 0 to 1.
    pub progress: f64,
    /// Downloaded stretches of the file as (start, end) fractions, in order.
    pub ranges: Vec<(f32, f32)>,
}

#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub address: String,
    pub client: String,
    pub transport: String,
    pub downloaded: u64,
    pub uploaded: u64,
}

/// Only connected peers, read on demand while the player dialog is open.
pub fn peers(info_hash: &str) -> Vec<PeerInfo> {
    let Some(engine) = ENGINE.get() else { return Vec::new() };
    let Ok(hash) = info_hash.parse::<InfoHash>() else { return Vec::new() };
    let api = librqbit::Api::new(engine.session.clone(), None);
    let Ok(snapshot) = api.api_peer_stats(hash.id(), Default::default()) else {
        return Vec::new();
    };
    let mut peers: Vec<_> = snapshot.peers.into_iter().map(|(address, stats)| PeerInfo {
        address,
        client: stats.client_name.unwrap_or_else(|| "Unknown client".into()),
        transport: stats.conn_kind.map(|kind| kind.to_string()).unwrap_or_else(|| "—".into()),
        downloaded: stats.counters.fetched_bytes,
        uploaded: stats.counters.uploaded_bytes,
    }).collect();
    peers.sort_by(|a, b| a.address.cmp(&b.address));
    peers
}

/// Presets for how hard the engine pulls from the swarm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TorrentProfile {
    Soft,
    Default,
    Fast,
    UltraFast,
}

impl TorrentProfile {
    pub const ALL: [TorrentProfile; 4] = [Self::Soft, Self::Default, Self::Fast, Self::UltraFast];

    pub fn label(self) -> &'static str {
        match self {
            Self::Soft => "Soft",
            Self::Default => "Default",
            Self::Fast => "Fast",
            Self::UltraFast => "Ultra fast",
        }
    }

    /// (max peer connections, download cap in bytes/s).
    fn values(self) -> (u32, Option<u64>) {
        match self {
            Self::Soft => (35, Some(1_677_721)),
            Self::Default => (55, Some(3_145_728)),
            Self::Fast => (200, Some(39_321_600)),
            Self::UltraFast => (400, None),
        }
    }

    pub fn apply(self, settings: &mut TorrentSettings) {
        (settings.max_connections, settings.speed_limit) = self.values();
    }

    /// The preset the settings match, if any (else "custom").
    pub fn detect(settings: &TorrentSettings) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.values() == (settings.max_connections, settings.speed_limit))
    }
}

/// Starts the engine (idempotent; a failed start can be retried).
pub async fn start() -> Result<(), TorrentError> {
    engine().await.map(|_| ())
}

/// Applies changed settings. The speed cap applies at once, the peer limit
/// to torrents opened from now on, the cache limits at the next cleanup.
pub fn configure(settings: &TorrentSettings) {
    *config().hold() = settings.clone();
    if let Some(engine) = ENGINE.get() {
        engine.session.set_encryption(settings.encryption);
        engine.session.ratelimits.set_download_bps(speed_cap(settings));
    }
}

/// Registers the torrent and returns a local HTTP URL for the requested
/// file, or for its largest video file when `file_idx` is `None`.
pub async fn stream_url(
    info_hash: &str,
    file_idx: Option<u32>,
    trackers: &[String],
) -> Result<String, TorrentError> {
    let engine = engine().await?;
    let hash: InfoHash = info_hash.parse()?;
    let wanted = file_idx.map(|i| i as usize);
    let handle = engine.torrent(hash, trackers.to_vec(), wanted, None, false).await?;
    let _in_use = engine.hold_open(hash)?;
    let files = file_list(&handle);
    let (index, _) = pick_file(&files, wanted)?;
    engine.prepare(&handle, index, false).await?;
    engine.watch(hash, &handle, index);
    let mut url = format!("{}/{hash}/{index}", engine.base);
    if !trackers.is_empty() {
        let query = trackers
            .iter()
            .map(|t| format!("tr={}", urlencoding::encode(t)))
            .collect::<Vec<_>>()
            .join("&");
        url = format!("{url}?{query}");
    }
    Ok(url)
}

/// Tells the engine how long the file behind a [`stream_url`] URL plays, so
/// a read-ahead set in seconds can be turned into bytes.
pub fn set_duration(url: &str, seconds: f64) {
    let Some(engine) = ENGINE.get() else { return };
    let Some((hash, file)) = engine.stream_of(url) else { return };
    let torrents = engine.torrents.hold();
    if let Some(watcher) = torrents.get(&hash).and_then(|e| e.watchers.get(&file))
        && seconds.is_finite()
        && seconds > 0.0
    {
        *watcher.readahead.duration.hold() = Some(seconds);
    }
}

/// Statistics for a local stream URL, or an info hash while preparing a stream.
/// Metadata discovery has no managed torrent yet, so it returns `None`.
pub fn stats(source: &str) -> Option<TorrentStats> {
    let engine = ENGINE.get()?;
    let (hash, file) = match engine.stream_of(source) {
        Some((hash, file)) => (hash, Some(file)),
        None => (source.parse::<InfoHash>().ok()?, None),
    };
    let handle = engine.lookup(hash).or_else(|| engine.session.get(hash.id()))?;
    let stats = handle.stats();
    let live = stats.live.as_ref();
    let file_len = file.and_then(|file| file_list(&handle).get(file).map(|f| f.len)).unwrap_or(0);
    let done = file.and_then(|file| stats.file_progress.get(file).copied()).unwrap_or(0);
    Some(TorrentStats {
        peers: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.live)),
        connecting: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.connecting)),
        discovered: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.seen)),
        seeders: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.live_seeders)),
        tcp_peers: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.live_tcp)),
        utp_peers: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.live_utp)),
        proxy_peers: live.map_or(0, |l| u64::from(l.snapshot.peer_stats.live_socks)),
        download_speed: live.map_or(0.0, |l| l.download_speed.as_bytes() as f64),
        progress: if file_len > 0 { (done as f64 / file_len as f64).clamp(0.0, 1.0) } else { 0.0 },
        ranges: file.map_or_else(Vec::new, |file| have_ranges(engine, &handle, file)),
    })
}

/// Which parts of one file of a torrent are on disk, as merged
/// (start, end) fractions of the file.
fn have_ranges(engine: &Engine, handle: &Handle, file: usize) -> Vec<(f32, f32)> {
    let Some(metadata) = handle.metadata.load_full() else { return Vec::new() };
    let Some(info) = metadata.file_infos.get(file) else { return Vec::new() };
    if info.len == 0 {
        return Vec::new();
    }
    let api = librqbit::Api::new(engine.session.clone(), None);
    let Ok((haves, total)) = api.api_dump_haves(TorrentIdOrHash::Id(handle.id())) else {
        return Vec::new();
    };
    let piece_len = u64::from(metadata.lengths().default_piece_length());
    let (file_start, file_len) = (info.offset_in_torrent, info.len);
    let mut ranges: Vec<(f32, f32)> = Vec::new();
    for piece in info.piece_range.clone() {
        if piece >= total || !haves.get(piece as usize).is_some_and(|bit| *bit) {
            continue;
        }
        let start = (u64::from(piece) * piece_len).max(file_start) - file_start;
        let end = ((u64::from(piece) + 1) * piece_len).min(file_start + file_len) - file_start;
        let (a, b) = (start as f32 / file_len as f32, end as f32 / file_len as f32);
        match ranges.last_mut() {
            Some(last) if a - last.1 < 0.0005 => last.1 = b,
            _ => ranges.push((a, b)),
        }
    }
    ranges
}

/// Where torrent data is cached.
pub fn cache_folder() -> PathBuf {
    crate::util::cache_dir().join("torrents")
}

/// A complete cached file can be scanned without another HTTP reader.
/// Check every verified piece: sparse torrent files have their final length
/// even while most of their contents are still missing.
pub fn completed_stream_file(url: &str) -> Option<PathBuf> {
    let engine = ENGINE.get()?;
    let (hash, index) = engine.stream_of(url)?;
    let handle = engine.lookup(hash)?;
    let metadata = handle.metadata.load_full()?;
    let file = metadata.file_infos.get(index)?;
    if file.len == 0 { return None; }
    let api = librqbit::Api::new(engine.session.clone(), None);
    let (haves, total) = api.api_dump_haves(TorrentIdOrHash::Id(handle.id())).ok()?;
    if !file.piece_range.clone().all(|piece| piece < total && haves.get(piece as usize).is_some_and(|have| *have)) {
        return None;
    }
    let path = handle.output_folder().join(&file.relative_filename);
    (std::fs::metadata(&path).ok()?.len() == file.len).then_some(path)
}

/// Deletes every cached torrent that is not being streamed or downloaded
/// right now, and returns the disk space freed.
pub async fn clear_cache() -> Result<u64, TorrentError> {
    match ENGINE.get() {
        Some(engine) => {
            let busy = engine.busy();
            let root = engine.root.clone();
            let victims = tokio::task::spawn_blocking(move || {
                evictable(&root).into_iter().filter(|f| !busy.contains(&f.name)).collect()
            })
            .await
            .map_err(|e| TorrentError::Task(Cause::new(e)))?;
            Ok(engine.evict(victims).await)
        }
        None => tokio::task::spawn_blocking(|| {
            evictable(&cache_folder())
                .into_iter()
                .filter(|f| remove_folder(&f.path))
                .map(|f| f.size)
                .sum()
        })
        .await
        .map_err(|e| TorrentError::Task(Cause::new(e))),
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DownloadProgress {
    pub received: u64,
    pub total: u64,
    /// Bytes per second.
    pub speed: f64,
    /// The swarm right now; `None` while the torrent is not live.
    pub swarm: Option<Swarm>,
}

/// Who a torrent is connected to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Swarm {
    /// Peers sending or able to send data.
    pub peers: u32,
    /// Of `peers`, those holding the whole torrent.
    pub seeders: u32,
    /// Connections being opened.
    pub connecting: u32,
    /// Every address heard of (DHT, trackers, peer exchange).
    pub discovered: u32,
    /// The per-torrent connection limit, `None` = unlimited.
    pub limit: Option<u32>,
}

/// A torrent file downloaded in full by [`download_file`].
pub struct Downloaded {
    pub path: PathBuf,
    /// The file's name inside the torrent.
    pub name: String,
}

/// Downloads one file of a torrent completely, fetching pieces in whatever
/// order the swarm serves fastest, and returns where it is on disk.
///
/// A torrent that is not open yet is written to `staging/<hash>`, a folder
/// the caller keeps on the same drive as the final file so it can be
/// hard-linked there instead of copied. If the torrent is already open for
/// streaming, or the cache still has it, that copy is completed instead.
/// Call [`finish_download`] once the file has been saved elsewhere.
pub async fn download_file(
    info_hash: &str,
    file_idx: Option<u32>,
    trackers: &[String],
    staging: &FsPath,
    cancel: &AtomicBool,
    progress: impl Fn(DownloadProgress),
) -> Result<Downloaded, TorrentError> {
    let engine = engine().await?;
    let hash: InfoHash = info_hash.parse()?;
    let cached = hash.folder(&engine.root);
    let folder = if cached.is_dir() { cached } else { hash.folder(staging) };
    let wanted = file_idx.map(|i| i as usize);
    let handle = engine
        .torrent(hash, trackers.to_vec(), wanted, Some(folder), true)
        .await?;
    let in_use = engine.hold_open(hash)?;
    // An earlier download of it may have been deleted moments ago.
    if let Some(entry) = engine.torrents.hold().get(&hash) {
        entry.discard.store(false, Ordering::SeqCst);
    }
    let files = file_list(&handle);
    let (index, file) = pick_file(&files, wanted)?;
    let total = file.len;
    engine.prepare(&handle, index, true).await?;
    loop {
        if cancel.load(Ordering::Acquire) {
            // Back to streaming only: deselect the file so a player still
            // using it fetches just what it reads, and stop altogether if
            // nobody is. Pieces so far stay on disk for Resume.
            engine.deselect(&handle, index).await;
            if in_use.active.load(Ordering::SeqCst) == 1 {
                let _ = engine.session.pause(&handle).await;
            }
            return Err(TorrentError::Cancelled);
        }
        let stats = handle.stats();
        if let Some(error) = stats.error {
            return Err(TorrentError::Failed(error.to_string()));
        }
        let received = stats.file_progress.get(index).copied().unwrap_or(0);
        let live = stats.live.as_ref();
        let speed = live.map_or(0.0, |l| l.download_speed.as_bytes() as f64);
        let swarm = live.map(|l| {
            let peers = &l.snapshot.peer_stats;
            let limit = config().hold().max_connections;
            Swarm {
                peers: peers.live,
                seeders: peers.live_seeders,
                connecting: peers.connecting,
                discovered: peers.seen,
                limit: (limit > 0).then_some(limit),
            }
        });
        progress(DownloadProgress { received, total, speed, swarm });
        if received >= total {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let path = handle.output_folder().join(
        handle
            .metadata
            .load_full()
            .and_then(|m| m.file_infos.get(index).map(|f| f.relative_filename.clone()))
            .ok_or(TorrentError::NoFileList)?,
    );
    let name = file.name.rsplit('/').next().unwrap_or(&file.name).to_owned();
    Ok(Downloaded { path, name })
}

/// Torrents an unfinished download needs: the cache keeps them whatever its
/// limits, and they do not count towards those.
static KEPT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

pub fn keep(hashes: Vec<InfoHash>) {
    *KEPT.hold() = hashes.iter().map(InfoHash::to_string).collect();
}

/// The download of `info_hash` has been saved (or deleted): its staging
/// copy can go once nothing streams from it any more.
pub fn finish_download(hash: InfoHash, staging: &FsPath) {
    let open = ENGINE.get().and_then(|engine| {
        let torrents = engine.torrents.hold();
        torrents.get(&hash).map(|e| e.discard.store(true, Ordering::SeqCst))
    });
    if open.is_none() {
        let _ = std::fs::remove_dir_all(hash.folder(staging));
    }
}

/// Counts a running download (or open stream) against its torrent.
struct InUse {
    active: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

impl InUse {
    fn new(active: Arc<AtomicUsize>, last_used: Arc<Mutex<Instant>>) -> Self {
        active.fetch_add(1, Ordering::SeqCst);
        Self { active, last_used }
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        *self.last_used.hold() = Instant::now();
    }
}

// ------------------------------------------------------------- engine

static ENGINE: tokio::sync::OnceCell<Arc<Engine>> = tokio::sync::OnceCell::const_new();

fn config() -> &'static Mutex<TorrentSettings> {
    static CONFIG: OnceLock<Mutex<TorrentSettings>> = OnceLock::new();
    CONFIG.get_or_init(|| Mutex::new(TorrentSettings::default()))
}

async fn engine() -> Result<&'static Arc<Engine>, TorrentError> {
    ENGINE.get_or_try_init(launch).await
}

struct Entry {
    handle: Handle,
    /// Open HTTP responses and running downloads using this torrent.
    active: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
    /// Set for torrents a download added: they are written to a staging
    /// folder next to the downloads instead of the cache.
    staging: Option<PathBuf>,
    /// Delete `staging` once the torrent is closed (its download finished
    /// or was deleted).
    discard: Arc<AtomicBool>,
    /// Read-ahead for each file being streamed.
    watchers: HashMap<usize, Watcher>,
}

struct Watcher {
    readahead: Arc<Readahead>,
    task: tokio::task::JoinHandle<()>,
}

impl Entry {
    /// Being read or downloaded, or about to be.
    fn in_use(&self) -> bool {
        self.active.load(Ordering::SeqCst) > 0 || self.last_used.hold().elapsed() < SETTLING
    }

    /// Stops the read-ahead tasks and waits until they have let go of the
    /// torrent's files (Windows cannot delete open files).
    async fn stop_watchers(&mut self) {
        for (_, watcher) in self.watchers.drain() {
            watcher.readahead.stop.store(true, Ordering::SeqCst);
            let _ = tokio::time::timeout(Duration::from_secs(3), watcher.task).await;
        }
    }
}

struct Engine {
    session: Arc<Session>,
    /// One sub-folder per torrent, named by info hash.
    root: PathBuf,
    /// `http://127.0.0.1:<port>/<token>`.
    base: String,
    torrents: Mutex<HashMap<InfoHash, Entry>>,
    /// Serialises adding the same torrent from concurrent requests.
    adding: Mutex<HashMap<InfoHash, Arc<tokio::sync::Mutex<()>>>>,
}

/// 128 random bits from the OS-seeded hasher keys, as hex.
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos());
        hasher.finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

async fn launch() -> Result<Arc<Engine>, TorrentError> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| TorrentError::Port(Cause::new(e)))?;
    let port = listener.local_addr().map_err(|e| TorrentError::Port(Cause::new(e)))?.port();
    let token = random_token();

    let root = cache_folder();
    std::fs::create_dir_all(&root).map_err(|e| TorrentError::Cache(Cause::new(e)))?;
    let settings = config().hold().clone();
    // Listening matters as much as dialling out: most of a swarm is behind
    // NAT and only reachable when it connects to us, and many clients
    // prefer uTP, which librqbit only speaks (both ways) with a uTP socket.
    // A fixed port lets UPnP mappings and other peers' memory of us carry
    // over between runs.
    let listen = |port: u16| ListenerOptions {
        mode: ListenerMode::TcpAndUtp,
        listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, port).into(),
        enable_upnp_port_forwarding: true,
        ..Default::default()
    };
    let options = |persist: bool, port: u16| SessionOptions {
        encryption: settings.encryption,
        listen: Some(listen(port)),
        dht: Some(DhtSessionConfig {
            persistence: persist.then(|| DhtPersistenceConfig {
                config_filename: Some(crate::util::cache_dir().join("dht.json")),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ratelimits: LimitsConfig {
            download_bps: speed_cap(&settings),
            ..Default::default()
        },
        // librqbit's blocking-I/O permits (default 8) are also held by every
        // open file stream for its whole life. A player opens up to five at
        // once (probe, video, audio, subtitles, read-ahead) and more briefly
        // during a seek, which left too few for writing received pieces.
        runtime_worker_threads: Some(32),
        ..Default::default()
    };
    // The saved DHT state and the peer port are fixed; a second running
    // instance cannot bind them, so that one starts a fresh, unsaved DHT on
    // a random port instead.
    let session = match Session::new_with_opts(root.clone(), options(true, PEER_PORT)).await {
        Ok(session) => session,
        Err(_) => Session::new_with_opts(root.clone(), options(false, 0))
            .await
            .map_err(|e| TorrentError::Engine(Cause::new(e)))?,
    };

    let engine = Arc::new(Engine {
        session,
        root,
        base: format!("http://127.0.0.1:{port}/{token}"),
        torrents: Mutex::new(HashMap::new()),
        adding: Mutex::new(HashMap::new()),
    });

    let router = Router::new()
        .route(&format!("/{token}/{{hash}}/{{file}}"), get(serve_file))
        .with_state(engine.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let housekeeper = engine.clone();
    tokio::spawn(async move {
        loop {
            housekeeper.housekeeping().await;
            tokio::time::sleep(HOUSEKEEPING_EVERY).await;
        }
    });
    Ok(engine)
}

fn speed_cap(settings: &TorrentSettings) -> Option<NonZeroU32> {
    settings
        .speed_limit
        .and_then(|bps| NonZeroU32::new(bps.min(u64::from(u32::MAX)) as u32))
}

impl Engine {
    /// The torrent and file index behind one of our stream URLs.
    fn stream_of(&self, url: &str) -> Option<(InfoHash, usize)> {
        let path = url.strip_prefix(&self.base)?.split('?').next()?;
        let (hash, file) = path.trim_start_matches('/').split_once('/')?;
        Some((hash.parse().ok()?, file.parse().ok()?))
    }

    fn lookup(&self, hash: InfoHash) -> Option<Handle> {
        let torrents = self.torrents.hold();
        let entry = torrents.get(&hash)?;
        *entry.last_used.hold() = Instant::now();
        Some(entry.handle.clone())
    }

    /// The torrent for `hash`, adding it (and resolving metadata from
    /// peers) if needed.
    ///
    /// For streaming no file is selected, so librqbit fetches only the
    /// pieces around what is being read (it serves streams of unselected
    /// files). A selected file is downloaded whole, in whatever order peers
    /// offer, which is right for a download but competes with playback and
    /// fills the cache. A download without a file in mind starts paused
    /// until [`Engine::prepare`] picks one.
    async fn torrent(
        &self,
        hash: InfoHash,
        trackers: Vec<String>,
        file: Option<usize>,
        folder: Option<PathBuf>,
        download: bool,
    ) -> Result<Handle, TorrentError> {
        if let Some(handle) = self.lookup(hash) {
            return Ok(handle);
        }
        let lock = self.adding.hold().entry(hash).or_default().clone();
        let _adding = lock.lock().await;
        if let Some(handle) = self.lookup(hash) {
            return Ok(handle);
        }
        let folder = folder.unwrap_or_else(|| hash.folder(&self.root));
        let staging = (!folder.starts_with(&self.root)).then(|| folder.clone());
        if let Some(handle) = self.session.get(hash.id()) {
            return Ok(self.remember(hash, handle, staging));
        }
        let settings = config().hold().clone();
        let options = AddTorrentOptions {
            paused: download && file.is_none(),
            only_files: Some(if download { file.into_iter().collect() } else { Vec::new() }),
            // Reuse pieces already on disk from an earlier session.
            overwrite: true,
            output_folder: Some(folder.to_string_lossy().into_owned()),
            trackers: (!trackers.is_empty()).then_some(trackers),
            peer_limit: (settings.max_connections > 0).then_some(settings.max_connections as usize),
            ..Default::default()
        };
        let magnet = format!("magnet:?xt=urn:btih:{hash}");
        let added = tokio::time::timeout(
            METADATA_TIMEOUT,
            self.session.add_torrent(AddTorrent::from_url(magnet), Some(options)),
        )
        .await
        .map_err(|_| TorrentError::NoPeers)?
        .map_err(|e| TorrentError::Open(Cause::new(e)))?;
        let handle = added.into_handle().ok_or(TorrentError::NotAdded)?;
        Ok(self.remember(hash, handle, staging))
    }

    fn remember(&self, hash: InfoHash, handle: Handle, staging: Option<PathBuf>) -> Handle {
        if staging.is_none() {
            mark_used(&hash.folder(&self.root));
        }
        self.torrents.hold().insert(
            hash,
            Entry {
                handle: handle.clone(),
                active: Arc::new(AtomicUsize::new(0)),
                last_used: Arc::new(Mutex::new(Instant::now())),
                staging,
                discard: Arc::new(AtomicBool::new(false)),
                watchers: HashMap::new(),
            },
        );
        handle
    }

    /// Makes sure the torrent is running, and for a download that `file` is
    /// selected so all of it comes in.
    async fn prepare(&self, handle: &Handle, file: usize, download: bool) -> Result<(), TorrentError> {
        let failed = |e| TorrentError::Prepare(Cause::new(e));
        handle.wait_until_initialized().await.map_err(failed)?;
        let current = handle.only_files();
        if download && current.as_ref().is_none_or(|files| !files.contains(&file)) {
            let mut files: HashSet<usize> = current.unwrap_or_default().into_iter().collect();
            files.insert(file);
            self.session
                .update_only_files(handle, &files)
                .await
                .map_err(failed)?;
        }
        if handle.is_paused() {
            self.session.unpause(handle).await.map_err(failed)?;
        }
        Ok(())
    }

    /// Stops downloading `file` as a whole (streams of it keep working).
    async fn deselect(&self, handle: &Handle, file: usize) {
        let Some(current) = handle.only_files() else { return };
        if !current.contains(&file) {
            return;
        }
        let files: HashSet<usize> = current.into_iter().filter(|&f| f != file).collect();
        let _ = self.session.update_only_files(handle, &files).await;
    }

    /// Starts read-ahead for `file` of `hash`, once.
    fn watch(&self, hash: InfoHash, handle: &Handle, file: usize) -> Option<Arc<Readahead>> {
        let mut torrents = self.torrents.hold();
        let entry = torrents.get_mut(&hash)?;
        if let Some(watcher) = entry.watchers.get(&file) {
            return Some(watcher.readahead.clone());
        }
        let len = file_list(handle).get(file)?.len;
        let readahead = Arc::new(Readahead::default());
        let task = tokio::spawn(run_readahead(readahead.clone(), handle.clone(), file, len));
        entry.watchers.insert(file, Watcher { readahead: readahead.clone(), task });
        Some(readahead)
    }

    /// Stops a torrent and forgets it. Its files stay on disk.
    async fn close(&self, mut entry: Entry) {
        entry.stop_watchers().await;
        let _ = self.session.delete(TorrentIdOrHash::Id(entry.handle.id()), false).await;
    }

    /// Keeps the torrent open and its files in place until dropped.
    fn hold_open(&self, hash: InfoHash) -> Result<InUse, TorrentError> {
        let torrents = self.torrents.hold();
        let entry = torrents.get(&hash).ok_or(TorrentError::Closed)?;
        Ok(InUse::new(entry.active.clone(), entry.last_used.clone()))
    }

    /// Takes the lock that opening `hash` needs, so it cannot be reopened
    /// while it is being closed or deleted. `None` while it is being opened.
    fn lock_closed(&self, hash: InfoHash) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.adding.hold().entry(hash).or_default().clone().try_lock_owned().ok()
    }

    /// Takes out the entry of `hash` if it is unused and `when` agrees.
    fn take_unused(&self, hash: InfoHash, when: impl Fn(&Entry) -> bool) -> Option<Entry> {
        let mut torrents = self.torrents.hold();
        if torrents.get(&hash).is_some_and(|e| !e.in_use() && when(e)) {
            torrents.remove(&hash)
        } else {
            None
        }
    }

    /// Stops torrents nobody is watching and trims the cache to its limit.
    async fn housekeeping(&self) {
        let hashes: Vec<InfoHash> = self.torrents.hold().keys().copied().collect();
        for hash in hashes {
            let Some(_closed) = self.lock_closed(hash) else { continue };
            // A finished download's staging copy goes right away.
            let idle = self.take_unused(hash, |e| {
                e.discard.load(Ordering::SeqCst) || e.last_used.hold().elapsed() > IDLE_AFTER
            });
            let Some(entry) = idle else { continue };
            // Keep the files: in the cache they speed up replays, in a
            // staging folder they let an unfinished download resume.
            let discard = entry.staging.clone().filter(|_| entry.discard.load(Ordering::SeqCst));
            self.close(entry).await;
            if let Some(folder) = discard {
                let _ = tokio::task::spawn_blocking(move || remove_folder(&folder)).await;
            }
        }
        // Torrents being read or downloaded right now are protected, and
        // count as just used. A torrent that is merely still open (closed
        // less than `IDLE_AFTER` ago) is shut first if its folder has to go.
        let busy = self.busy();
        for hash in &busy {
            mark_used(&self.root.join(hash));
        }
        let (limit, max_age) = {
            let config = config().hold();
            (config.cache_size, config.cache_max_age_days)
        };
        if limit.is_none() && max_age.is_none() {
            return;
        }
        let open: HashSet<String> = self.torrents.hold().keys().map(InfoHash::to_string).collect();
        let root = self.root.clone();
        let victims = tokio::task::spawn_blocking(move || {
            cache_victims(evictable(&root), limit, max_age, &busy, &open)
        })
        .await
        .unwrap_or_default();
        self.evict(victims).await;
    }

    /// Folder names of the torrents being read or downloaded right now.
    fn busy(&self) -> HashSet<String> {
        self.torrents
            .hold()
            .iter()
            .filter(|(_, e)| e.in_use())
            .map(|(hash, _)| hash.to_string())
            .collect()
    }

    /// Closes and deletes cached torrents, skipping any that started being
    /// read since they were chosen, and returns the disk space freed. A
    /// folder that cannot be deleted yet (a file still open) is chosen
    /// again, and retried, at the next cleanup.
    async fn evict(&self, victims: Vec<CachedTorrent>) -> u64 {
        let mut freed = 0;
        for victim in victims {
            // A folder of another name can't belong to an open torrent.
            let hash = victim.name.parse::<InfoHash>().ok();
            let _closed = match hash.map(|hash| self.lock_closed(hash)) {
                Some(None) => continue,
                Some(guard) => guard,
                None => None,
            };
            if let Some(hash) = hash {
                if let Some(entry) = self.take_unused(hash, |_| true) {
                    self.close(entry).await;
                } else if self.torrents.hold().contains_key(&hash) {
                    continue;
                }
            }
            let path = victim.path.clone();
            if tokio::task::spawn_blocking(move || remove_folder(&path)).await.unwrap_or(false) {
                freed += victim.size;
            }
        }
        freed
    }
}

/// Deletes a torrent folder. Windows refuses while a just-closed file is
/// still being released, so a failed attempt is retried briefly.
fn remove_folder(path: &FsPath) -> bool {
    for attempt in 0..3 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(500)),
            Err(_) => {}
        }
    }
    false
}

/// Records that a cached torrent was just used (see `USED_MARKER`).
fn mark_used(folder: &FsPath) {
    if std::fs::create_dir_all(folder).is_ok() {
        let _ = std::fs::File::create(folder.join(USED_MARKER));
    }
}

/// One torrent folder in the cache.
struct CachedTorrent {
    /// The folder's name: the info hash, in lower case.
    name: String,
    path: PathBuf,
    /// Space it takes on disk.
    size: u64,
    /// When it was last played (without a marker: last written).
    last_used: SystemTime,
}

/// Every torrent folder in the cache.
fn scan_cache(root: &FsPath) -> Vec<CachedTorrent> {
    fn walk(path: &FsPath, size: &mut u64, newest: &mut SystemTime) {
        let Ok(entries) = std::fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                walk(&entry.path(), size, newest);
            } else {
                *size += size_on_disk(&entry.path(), meta.len());
                if let Ok(modified) = meta.modified() {
                    *newest = (*newest).max(modified);
                }
            }
        }
    }
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let (mut size, mut last_used) = (0, SystemTime::UNIX_EPOCH);
            walk(&e.path(), &mut size, &mut last_used);
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            CachedTorrent { name, path: e.path(), size, last_used }
        })
        .collect()
}

/// The cached torrents no unfinished download needs (see [`keep`]).
fn evictable(root: &FsPath) -> Vec<CachedTorrent> {
    let kept = KEPT.hold().clone();
    scan_cache(root).into_iter().filter(|t| !kept.contains(&t.name)).collect()
}

/// The cached torrents to delete:
/// - with a maximum age of 0 days, every one that is no longer open;
/// - otherwise every one not played for longer than the maximum age;
/// - then the least recently used ones until the rest fits in `limit`.
///
/// `busy` torrents are never chosen, so a busy torrent bigger than the limit
/// can only go once it is closed: its data is in use.
fn cache_victims(
    mut cached: Vec<CachedTorrent>,
    limit: Option<u64>,
    max_age_days: Option<u32>,
    busy: &HashSet<String>,
    open: &HashSet<String>,
) -> Vec<CachedTorrent> {
    let now = SystemTime::now();
    let expired = |t: &CachedTorrent| match max_age_days {
        None => false,
        Some(0) => !open.contains(&t.name),
        Some(days) => now.duration_since(t.last_used).is_ok_and(|age| age > DAY * days),
    };
    let mut total: u64 = cached.iter().map(|t| t.size).sum();
    cached.sort_by_key(|t| t.last_used);
    let mut victims = Vec::new();
    for torrent in cached {
        if busy.contains(&torrent.name) {
            continue;
        }
        if expired(&torrent) || limit.is_some_and(|limit| total > limit) {
            total = total.saturating_sub(torrent.size);
            victims.push(torrent);
        }
    }
    victims
}

/// The space a file takes on disk. Torrent files are sparse (librqbit marks
/// them so on Windows) and their length is the full size from the start, so
/// a 17 GB film streamed for ten minutes is 17 GB long but holds far less.
#[cfg(windows)]
fn size_on_disk(path: &FsPath, len: u64) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{GetLastError, NO_ERROR};
    use windows::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut high = 0u32;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call,
    // and `high` is a valid out pointer.
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(wide.as_ptr()), Some(&mut high)) };
    // INVALID_FILE_SIZE is also a valid low half; only the last error tells.
    #[allow(unused_unsafe)]
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return len;
    }
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(unix)]
fn size_on_disk(path: &FsPath, len: u64) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(len, |m| m.blocks() * 512)
}

#[cfg(not(any(windows, unix)))]
fn size_on_disk(_path: &FsPath, len: u64) -> u64 {
    len
}

// ------------------------------------------------------------- files

/// A file of a torrent.
#[derive(Clone, Debug)]
struct TorrentFile {
    /// Path inside the torrent, with `/` separators.
    name: String,
    len: u64,
    /// Filler between files, not content.
    padding: bool,
}

fn file_list(handle: &Handle) -> Vec<TorrentFile> {
    let Some(metadata) = handle.metadata.load_full() else {
        return Vec::new();
    };
    metadata
        .file_infos
        .iter()
        .map(|f| {
            let name = f
                .relative_filename
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            TorrentFile { name, len: f.len, padding: f.attrs.padding }
        })
        .collect()
}

/// The `wanted` file and its index, or the largest video without one.
fn pick_file(files: &[TorrentFile], wanted: Option<usize>) -> Result<(usize, &TorrentFile), TorrentError> {
    match wanted {
        Some(index) => files.get(index).map(|file| (index, file)).ok_or(TorrentError::NoSuchFile),
        None => largest_video(files).ok_or(TorrentError::NoVideo),
    }
}

fn largest_video(files: &[TorrentFile]) -> Option<(usize, &TorrentFile)> {
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            let lower = file.name.to_ascii_lowercase();
            !file.padding && VIDEO_EXTENSIONS.iter().any(|ext| lower.ends_with(&format!(".{ext}")))
        })
        .max_by_key(|(_, file)| file.len)
}

fn mime_type(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "mpg" | "mpeg" => "video/mpeg",
        _ => "application/octet-stream",
    }
}

// ------------------------------------------------------------- HTTP

/// Repeated `tr=` query parameters, as [`stream_url`] appends them.
fn trackers_from_query(query: Option<&str>) -> Vec<String> {
    query
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.strip_prefix("tr="))
        .filter_map(|value| urlencoding::decode(value).ok().map(|v| v.into_owned()))
        .collect()
}

/// What a `Range` header asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Requested {
    /// No range, or none this server reads: all of it.
    Whole,
    Part(std::ops::Range<u64>),
    /// Past the end of the file.
    OutOfRange,
}

/// Reads `bytes=a-b`, `bytes=a-` or `bytes=-n`.
fn requested(header: Option<&HeaderValue>, len: u64) -> Requested {
    match header.and_then(|header| parse_range(header, len)) {
        None => Requested::Whole,
        Some(range) if range.is_empty() => Requested::OutOfRange,
        Some(range) => Requested::Part(range),
    }
}

fn parse_range(header: &HeaderValue, len: u64) -> Option<std::ops::Range<u64>> {
    let spec = header.to_str().ok()?.strip_prefix("bytes=")?;
    let spec = spec.split(',').next()?.trim();
    let (start, end) = spec.split_once('-')?;
    Some(if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        len.saturating_sub(suffix)..len
    } else {
        let start: u64 = start.parse().ok()?;
        let end = if end.is_empty() {
            len
        } else {
            end.parse::<u64>().ok()?.saturating_add(1).min(len)
        };
        start..end
    })
}

/// Counts an open response against its torrent so it is not stopped or
/// evicted mid-stream.
/// Also reports where it is reading to the file's read-ahead, and when it
/// is starved of pieces.
struct Tracked {
    inner: Box<dyn AsyncRead + Send + Unpin>,
    _in_use: InUse,
    readahead: Option<Arc<Readahead>>,
    id: u64,
    position: u64,
    opened: Instant,
    sent: u64,
    /// Since when the current read has been waiting for a piece.
    waiting: Option<Instant>,
}

impl AsyncRead for Tracked {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = (buf.filled().len() - before) as u64;
        let this = &mut *self;
        match &polled {
            Poll::Pending => {
                let since = *this.waiting.get_or_insert_with(Instant::now);
                if since.elapsed() >= STARVING_AFTER
                    && let Some(readahead) = &this.readahead
                {
                    readahead.note_starving();
                }
            }
            Poll::Ready(_) => {
                this.waiting = None;
                this.position += read;
                this.sent += read;
                if let Some(readahead) = &this.readahead {
                    readahead.note_reader(this.id, this.position, this.sent, this.opened);
                }
            }
        }
        polled
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(readahead) = &self.readahead {
            readahead.readers.hold().remove(&self.id);
        }
    }
}

// ------------------------------------------------------------- read-ahead

/// Read-ahead for one streamed file.
///
/// The file is not selected for download (see [`Engine::torrent`]), so
/// librqbit fetches only `STREAM_WINDOW` past each open stream. That is a
/// few seconds of a 4K remux. Player responses are `Playback` streams; this
/// keeps one `Background` stream of its own whose window covers the stretch
/// after theirs, up to a size based on the file (`lookahead`). Background
/// pieces are only requested once no playback piece is missing (our patched
/// librqbit, `patches/librqbit`), so read-ahead never delays playback.
///
/// The stream stays open the whole time, so the torrent always has one.
/// With none, librqbit treats a torrent with nothing selected as finished:
/// peers pause for five seconds and seeds are dropped, which happens in the
/// gap between the probe and the decoders. While nothing plays its window is
/// the file's last piece, which MKV and MP4 seeking usually need.
#[derive(Default)]
struct Readahead {
    /// Open responses: id -> (position, bytes sent, opened at).
    readers: Mutex<HashMap<u64, (u64, u64, Instant)>>,
    starved_at: Mutex<Option<Instant>>,
    stop: AtomicBool,
    /// The file's play time in seconds, once the player knows it.
    duration: Mutex<Option<f64>>,
}

impl Readahead {
    fn note_reader(&self, id: u64, position: u64, sent: u64, opened: Instant) {
        self.readers.hold().insert(id, (position, sent, opened));
    }

    fn note_starving(&self) {
        *self.starved_at.hold() = Some(Instant::now());
    }

    /// The position of the response that is playing: of those past the
    /// probe stage, the one that sent the most (a probe of the file's end
    /// can stay open, but it reads little).
    fn playhead(&self) -> Option<u64> {
        self.readers
            .hold()
            .values()
            .filter(|(_, sent, opened)| *sent >= PLAYING_BYTES && opened.elapsed() >= PLAYING_AFTER)
            .max_by_key(|(_, sent, _)| *sent)
            .map(|(position, _, _)| *position)
    }

    fn starving(&self) -> bool {
        self.starved_at
            .hold()
            .is_some_and(|at| at.elapsed() < STARVED_COOLDOWN)
    }
}

/// How far ahead of playback to fetch, per the Read ahead setting. `Auto`
/// is about 2.5% of the file, so roughly the same play time for any
/// quality (a 2 h film: about 3 minutes), but at least 64 MB. Seconds use
/// the file's average bitrate, so they are approximate for variable-rate
/// video; without a known duration they fall back to `Auto`.
fn lookahead(len: u64, setting: ReadAhead, duration: Option<f64>) -> u64 {
    match setting {
        ReadAhead::Seconds(seconds) if duration.is_some_and(|d| d > 0.0) => {
            let per_second = len as f64 / duration.unwrap_or(1.0);
            ((per_second * f64::from(seconds)) as u64).min(len)
        }
        ReadAhead::Auto | ReadAhead::Seconds(_) => {
            (len / 40).clamp(64 * 1024 * 1024, 512 * 1024 * 1024)
        }
        ReadAhead::Megabytes(mb) => u64::from(mb) * 1024 * 1024,
        ReadAhead::WholeFile => len,
    }
}

async fn run_readahead(readahead: Arc<Readahead>, handle: Handle, file: usize, len: u64) {
    let Ok(mut stream) = handle.clone().stream(file).await else { return };
    stream.set_priority(StreamPriority::Background);
    let park = |stream: &mut FileStream| {
        stream.set_window(1);
        stream.set_position_now(len.saturating_sub(1));
    };
    park(&mut stream);
    while !readahead.stop.load(Ordering::SeqCst) {
        // Read every round, so a changed setting applies at once.
        let setting = config().hold().read_ahead;
        let ahead = lookahead(len, setting, *readahead.duration.hold());
        // While playback waits for a piece, even background requests take
        // peers' upload slots away from it: park the window.
        match readahead.playhead().filter(|_| !readahead.starving()) {
            // librqbit already fetches the first window past the playhead.
            Some(playhead) if playhead + STREAM_WINDOW < len && ahead > STREAM_WINDOW => {
                let from = playhead + STREAM_WINDOW;
                stream.set_position_now(from);
                stream.set_window((playhead + ahead).min(len) - from);
            }
            _ => park(&mut stream),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn next_reader_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

async fn serve_file(
    State(engine): State<Arc<Engine>>,
    Path((hash, file)): Path<(String, usize)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, TorrentError> {
    let hash: InfoHash = hash.parse()?;
    // The torrent may have been stopped while idle (e.g. a long pause):
    // reopen it with the trackers carried in the URL.
    let trackers = trackers_from_query(query.as_deref());
    let handle = engine.torrent(hash, trackers, Some(file), None, false).await?;
    let in_use = engine.hold_open(hash)?;
    let files = file_list(&handle);
    let (_, info) = pick_file(&files, Some(file))?;
    engine.prepare(&handle, file, false).await?;
    let readahead = engine.watch(hash, &handle, file);
    let mut reader = handle.clone().stream(file).await.map_err(|e| TorrentError::Read(Cause::new(e)))?;
    // A player is waiting on this response: its pieces come before any
    // read-ahead.
    let background = headers.get("x-spoutpeak-preview").is_some_and(|value| value == "1")
        || headers.get("x-spoutpeak-subtitles").is_some_and(|value| value == "1");
    reader.set_priority(if background { StreamPriority::Background } else { StreamPriority::Playback });
    let len = reader.len();

    let mut out = HeaderMap::new();
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_type(&info.name)));
    let mut start = 0;
    let (status, body): (StatusCode, Box<dyn AsyncRead + Send + Unpin>) =
        match requested(headers.get(header::RANGE), len) {
            Requested::OutOfRange => {
                let range = [(header::CONTENT_RANGE, format!("bytes */{len}"))];
                return Ok((StatusCode::RANGE_NOT_SATISFIABLE, range, out).into_response());
            }
            Requested::Part(part) => {
                start = part.start;
                let sent = part.end - part.start;
                reader.seek(SeekFrom::Start(start)).await.map_err(|e| TorrentError::Read(Cause::new(e)))?;
                out.insert(header::CONTENT_LENGTH, HeaderValue::from(sent));
                let range = format!("bytes {start}-{}/{len}", part.end - 1);
                out.insert(header::CONTENT_RANGE, HeaderValue::try_from(range).map_err(|e| TorrentError::Read(Cause::new(e)))?);
                (StatusCode::PARTIAL_CONTENT, Box::new(reader.take(sent)))
            }
            Requested::Whole => {
                out.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
                (StatusCode::OK, Box::new(reader))
            }
        };

    let tracked = Tracked {
        inner: body,
        _in_use: in_use,
        readahead: if background { None } else { readahead },
        id: next_reader_id(),
        position: start,
        opened: Instant::now(),
        sent: 0,
        waiting: None,
    };
    let chunks = tokio_util::io::ReaderStream::with_capacity(tracked, 64 * 1024);
    Ok((status, out, Body::from_stream(chunks)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(name: &str, size: u64, days_ago: u32) -> CachedTorrent {
        CachedTorrent {
            name: name.to_owned(),
            path: PathBuf::from(name),
            size,
            last_used: SystemTime::now() - DAY * days_ago,
        }
    }

    fn victims(
        torrents: Vec<CachedTorrent>,
        limit: Option<u64>,
        max_age: Option<u32>,
        busy: &[&str],
        open: &[&str],
    ) -> Vec<String> {
        let set = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<HashSet<_>>();
        cache_victims(torrents, limit, max_age, &set(busy), &set(open))
            .into_iter()
            .map(|t| t.name)
            .collect()
    }

    #[test]
    fn size_limit_evicts_least_recently_used() {
        let all = vec![cached("new", 40, 0), cached("old", 40, 2), cached("mid", 40, 1)];
        assert_eq!(victims(all, Some(80), None, &[], &[]), ["old"]);
    }

    #[test]
    fn max_age_evicts_stale_torrents_under_the_size_limit() {
        let all = vec![cached("fresh", 1, 1), cached("stale", 1, 8)];
        assert_eq!(victims(all, Some(1000), Some(7), &[], &[]), ["stale"]);
    }

    #[test]
    fn zero_days_keeps_only_open_torrents() {
        let all = vec![cached("open", 1, 0), cached("closed", 1, 0)];
        assert_eq!(victims(all, None, Some(0), &[], &["open"]), ["closed"]);
    }

    #[test]
    fn busy_torrents_are_never_evicted() {
        let all = vec![cached("busy", 100, 30), cached("idle", 10, 0)];
        assert_eq!(victims(all, Some(50), Some(7), &["busy"], &["busy"]), ["idle"]);
    }

    #[test]
    fn read_ahead_seconds_use_the_average_bitrate() {
        const MB: u64 = 1024 * 1024;
        // 600 MB over 600 s: 1 MB a second.
        assert_eq!(lookahead(600 * MB, ReadAhead::Seconds(120), Some(600.0)), 120 * MB);
        assert_eq!(lookahead(600 * MB, ReadAhead::Seconds(9999), Some(600.0)), 600 * MB);
        // Unknown duration: the Auto size.
        assert_eq!(lookahead(600 * MB, ReadAhead::Seconds(120), None), 64 * MB);
    }

    #[test]
    fn only_real_info_hashes_name_folders() {
        let hash: InfoHash = "ABCDEF0123456789abcdef0123456789ABCDEF01".parse().unwrap();
        assert_eq!(hash.folder(FsPath::new("staging")), FsPath::new("staging/abcdef0123456789abcdef0123456789abcdef01"));
        let escape = format!("..{}", "/".repeat(38));
        for bad in ["", "..", "/home/user", "abc", escape.as_str(), "zzcdef0123456789abcdef0123456789abcdef01"] {
            assert_eq!(bad.parse::<InfoHash>(), Err(TorrentError::InvalidHash), "{bad}");
        }
    }

    #[test]
    fn range_headers() {
        let read = |spec: &str| requested(Some(&HeaderValue::from_str(spec).unwrap()), 100);
        assert_eq!(read("bytes=10-19"), Requested::Part(10..20));
        assert_eq!(read("bytes=90-"), Requested::Part(90..100));
        assert_eq!(read("bytes=-5"), Requested::Part(95..100));
        assert_eq!(read("bytes=0-18446744073709551615"), Requested::Part(0..100));
        assert_eq!(read("bytes=100-"), Requested::OutOfRange);
        assert_eq!(read("bytes=20-10"), Requested::OutOfRange);
        assert_eq!(read("lines=1-2"), Requested::Whole);
        assert_eq!(requested(None, 100), Requested::Whole);
    }

    #[test]
    fn picks_the_largest_video() {
        let file = |name: &str, len, padding| TorrentFile { name: name.into(), len, padding };
        let files = [file("a.txt", 900, false), file("s/a.MKV", 5, false), file("b.mp4", 9, false), file("p.mp4", 99, true)];
        assert_eq!(pick_file(&files, None).unwrap().0, 2);
        assert_eq!(pick_file(&files, Some(0)).unwrap().1.len, 900);
        assert_eq!(pick_file(&files, Some(4)).unwrap_err(), TorrentError::NoSuchFile);
        assert_eq!(pick_file(&files[..1], None).unwrap_err(), TorrentError::NoVideo);
    }

    #[test]
    fn no_limits_keep_everything() {
        let all = vec![cached("a", 1 << 40, 365)];
        assert!(victims(all, None, None, &[], &[]).is_empty());
    }

    #[test]
    fn an_unfinished_download_stays_in_the_cache() {
        let dir = crate::util::TestDir::new("kept");
        let (kept, other) = ("a".repeat(40), "b".repeat(40));
        for name in [&kept, &other] {
            std::fs::create_dir(dir.0.join(name)).unwrap();
        }
        keep(vec![kept.parse().unwrap()]);
        let names: Vec<String> = evictable(&dir.0).into_iter().map(|t| t.name).collect();
        keep(Vec::new());
        assert_eq!(names, [other]);
    }
}
