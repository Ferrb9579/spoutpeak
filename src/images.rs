//! Network images: fetched on Tokio, cached on disk, decoded and downscaled
//! off the UI thread, then published through a per-image signal so only the
//! widget showing that image rebuilds.

use crate::state::spawn;
use crate::addons::http;
use crate::util::{Hold, cache_dir, hash_hex};
use incular::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Clone, Debug, PartialEq)]
pub enum Picture {
    Loading,
    Ready(ImageHandle),
    Failed,
}

/// Decoded images kept in memory, and downloaded ones on disk, in bytes.
const MEMORY_LIMIT: usize = if crate::theme::PHONE_OS { 96 } else { 256 } * 1024 * 1024;
const DISK_LIMIT: u64 = if crate::theme::PHONE_OS { 100 } else { 250 } * 1024 * 1024;
/// The disk cache is trimmed again after this much was added to it.
const TRIM_EVERY: u64 = 32 * 1024 * 1024;
/// An image that could not be loaded is tried again after this long.
const RETRY_AFTER: Duration = Duration::from_secs(60);

struct Cached {
    signal: Signal<Picture>,
    state: Loaded,
    /// When it was last asked for, in [`Memory::clock`] ticks.
    used: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Loaded {
    Waiting,
    Bytes(usize),
    Failed(Instant),
}

/// The images in use lately. Widgets hold their own signal, so dropping an
/// entry never blanks one; it reloads from disk if shown anew.
#[derive(Default)]
struct Memory {
    entries: HashMap<String, Cached>,
    clock: u64,
}

impl Memory {
    fn get(&mut self, key: &str) -> Option<Signal<Picture>> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        if matches!(entry.state, Loaded::Failed(at) if at.elapsed() > RETRY_AFTER) {
            return None;
        }
        entry.used = self.clock;
        Some(entry.signal.clone())
    }

    fn start(&mut self, key: String, signal: Signal<Picture>) {
        let entry = Cached { signal, state: Loaded::Waiting, used: self.clock };
        self.entries.insert(key, entry);
    }

    /// Records how a load ended, then drops the least recently used images
    /// over `limit`. One still loading stays: its result finds its widgets
    /// through the entry.
    fn finish(&mut self, key: &str, state: Loaded, limit: usize) -> Option<Signal<Picture>> {
        let entry = self.entries.get_mut(key)?;
        entry.state = state;
        let signal = entry.signal.clone();
        let size = |e: &Cached| if let Loaded::Bytes(bytes) = e.state { bytes } else { 0 };
        let mut total: usize = self.entries.values().map(size).sum();
        while total > limit {
            let oldest = self
                .entries
                .iter()
                .filter(|(name, e)| size(e) > 0 && name.as_str() != key)
                .min_by_key(|(_, e)| e.used)
                .map(|(name, _)| name.clone());
            let Some(entry) = oldest.and_then(|name| self.entries.remove(&name)) else { break };
            total -= size(&entry);
        }
        Some(signal)
    }
}

thread_local! {
    static MEMORY: RefCell<Memory> = RefCell::default();
}

fn folder() -> PathBuf {
    cache_dir().join("images")
}

/// Trims the images on disk to their limit.
pub fn clean_cache() {
    crate::cache::trim(&folder(), DISK_LIMIT);
}

fn limiter() -> Arc<Semaphore> {
    static LIMIT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    LIMIT.get_or_init(|| Arc::new(Semaphore::new(8))).clone()
}

/// Returns the signal for `url` scaled down to at most `max_width` pixels,
/// starting the load on first use. UI thread only.
pub fn picture(url: &str, max_width: u32) -> Signal<Picture> {
    shaped(url, max_width, None)
}

/// `url` shrunk to a thumbnail and Gaussian-blurred on the CPU, for the
/// window's ambient backdrop. Blurring once here is far cheaper than a
/// full-window blur filter every frame, and the GPU's upscaling of an
/// already soft image adds no visible blockiness.
pub fn blurred(url: &str) -> Signal<Picture> {
    load_signal(format!("blur|{url}"), url, AMBIENT_WIDTH, None, true)
}

/// Width of the ambient thumbnail, and the blur on it (in its pixels).
const AMBIENT_WIDTH: u32 = 240;
const AMBIENT_SIGMA: f32 = 9.0;

/// Richer colour for the ambient wash: blurring averages hues towards grey,
/// so saturation is pushed back up (about 1.6x around each pixel's luma).
fn vivid(image: &mut image::RgbaImage) {
    for pixel in image.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let (r, g, b) = (f32::from(r), f32::from(g), f32::from(b));
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let push = |c: f32| (luma + (c - luma) * 1.6).clamp(0.0, 255.0) as u8;
        pixel.0 = [push(r), push(g), push(b), a];
    }
}

/// How an image is cropped before upload: the box it will be shown in
/// (logical units).
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub width: f32,
    pub height: f32,
}

/// Like [`picture`], but cover-cropped to `shape`, so the uploaded texture
/// holds only what is shown.
pub fn shaped(url: &str, max_width: u32, shape: Option<Shape>) -> Signal<Picture> {
    let key = match shape {
        Some(s) => format!("{max_width}|{}x{}|{url}", s.width, s.height),
        None => format!("{max_width}|{url}"),
    };
    load_signal(key, url, max_width, shape, false)
}

fn load_signal(
    key: String,
    url: &str,
    max_width: u32,
    shape: Option<Shape>,
    blur: bool,
) -> Signal<Picture> {
    if let Some(existing) = MEMORY.with(|memory| memory.borrow_mut().get(&key)) {
        return existing;
    }
    let signal = Signal::new(Picture::Loading);
    MEMORY.with(|memory| memory.borrow_mut().start(key.clone(), signal.clone()));
    let url = url.to_owned();
    spawn(
        async move {
            let handle = load(&url, max_width, shape, blur).await;
            if handle.is_none() {
                tracing::debug!(%url, "Could not load an image");
            }
            handle
        },
        move |_, handle| {
            let state = handle.as_ref().map_or_else(
                || Loaded::Failed(Instant::now()),
                |handle| Loaded::Bytes(handle.size_bytes()),
            );
            let signal =
                MEMORY.with(|memory| memory.borrow_mut().finish(&key, state, MEMORY_LIMIT));
            if let Some(signal) = signal {
                signal.set(match handle {
                    Some(handle) => Picture::Ready(handle),
                    None => Picture::Failed,
                });
            }
        },
    );
    signal
}

/// Hosts that keep timing out are skipped for a while, so one dead image
/// CDN cannot hold every download slot and starve the others.
fn host_health() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static HEALTH: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    HEALTH.get_or_init(|| Mutex::new(HashMap::new()))
}

fn host_of(url: &str) -> String {
    url.split('/').nth(2).unwrap_or("").to_owned()
}

fn host_is_down(host: &str) -> bool {
    host_health()
        .hold()
        .get(host)
        .is_some_and(|(failures, since)| *failures >= 3 && since.elapsed() < Duration::from_secs(90))
}

fn record_host(host: &str, reachable: bool) {
    let mut health = host_health().hold();
    if reachable {
        health.remove(host);
    } else {
        let entry = health.entry(host.to_owned()).or_insert((0, Instant::now()));
        entry.0 += 1;
        entry.1 = Instant::now();
    }
}

async fn load(url: &str, max_width: u32, shape: Option<Shape>, blur: bool) -> Option<ImageHandle> {
    let path = folder().join(hash_hex(url));
    if let Ok(bytes) = tokio::fs::read(&path).await {
        let file = path.clone();
        let handle = tokio::task::spawn_blocking(move || {
            let handle = decode(&bytes, max_width, shape, blur);
            if handle.is_some() {
                crate::cache::touch(&file);
            }
            handle
        })
        .await
        .ok()?;
        // A damaged file is downloaded again.
        if handle.is_some() {
            return handle;
        }
    }
    let bytes = {
        let host = host_of(url);
        if host_is_down(&host) {
            return None;
        }
        let _permit = limiter().acquire_owned().await.ok()?;
        if host_is_down(&host) {
            return None;
        }
        let response = match http().ok()?.get(url).timeout(Duration::from_secs(8)).send().await {
            Ok(response) => {
                record_host(&host, true);
                response
            }
            Err(_) => {
                record_host(&host, false);
                return None;
            }
        };
        if !response.status().is_success() {
            return None;
        }
        response.bytes().await.ok()?
    };
    tokio::task::spawn_blocking(move || {
        let handle = decode(&bytes, max_width, shape, blur)?;
        store(&path, &bytes);
        Some(handle)
    })
    .await
    .ok()?
}

/// Keeps a downloaded image on disk. The same image may be loading at
/// several sizes, so each writes a file of its own and renames it.
fn store(path: &Path, bytes: &[u8]) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static ADDED: AtomicU64 = AtomicU64::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("{}-{number}.tmp", std::process::id()));
    let _ = std::fs::create_dir_all(folder());
    if std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path)).is_err() {
        let _ = std::fs::remove_file(&temp);
        return;
    }
    let size = bytes.len() as u64;
    if ADDED.fetch_add(size, Ordering::Relaxed) + size >= TRIM_EVERY {
        ADDED.store(0, Ordering::Relaxed);
        clean_cache();
    }
}

fn decode(bytes: &[u8], max_width: u32, shape: Option<Shape>, blur: bool) -> Option<ImageHandle> {
    let mut decoded = image::load_from_memory(bytes).ok()?;
    if let Some(shape) = shape.filter(|s| s.width > 0.0 && s.height > 0.0) {
        // Cover-crop to the display box's aspect ratio, centred.
        let (w, h) = (decoded.width() as f32, decoded.height() as f32);
        let aspect = shape.width / shape.height;
        let (cw, ch) = if w / h > aspect { (h * aspect, h) } else { (w, w / aspect) };
        let (cw, ch) = ((cw.round() as u32).max(1), (ch.round() as u32).max(1));
        decoded = decoded.crop_imm(
            (decoded.width() - cw.min(decoded.width())) / 2,
            (decoded.height() - ch.min(decoded.height())) / 2,
            cw,
            ch,
        );
    }
    if decoded.width() > max_width {
        let height = (decoded.height() as u64 * max_width as u64 / decoded.width() as u64) as u32;
        decoded = decoded.resize_exact(
            max_width,
            height.max(1),
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = if blur {
        let mut soft = image::imageops::blur(&decoded.into_rgba8(), AMBIENT_SIGMA);
        vivid(&mut soft);
        soft
    } else {
        decoded.into_rgba8()
    };
    let (width, height) = (rgba.width(), rgba.height());
    ImageHandle::from_rgba8(width, height, rgba.into_raw()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_drops_the_least_recently_used_and_never_a_loading_image() {
        let mut memory = Memory::default();
        for key in ["a", "b", "c", "loading"] {
            assert!(memory.get(key).is_none());
            memory.start(key.to_owned(), Signal::new(Picture::Loading));
        }
        memory.finish("a", Loaded::Bytes(40), 100);
        memory.finish("b", Loaded::Bytes(40), 100);
        assert!(memory.get("a").is_some());
        memory.finish("c", Loaded::Bytes(40), 100);
        assert!(memory.get("b").is_none(), "used longest ago");
        assert!(memory.get("a").is_some() && memory.get("c").is_some());
        assert!(memory.finish("loading", Loaded::Bytes(1), 100).is_some());
    }

    #[test]
    fn a_failed_image_is_tried_again_later() {
        let mut memory = Memory::default();
        memory.start("x".to_owned(), Signal::new(Picture::Loading));
        memory.finish("x", Loaded::Failed(Instant::now()), 100);
        assert!(memory.get("x").is_some(), "not at once");
        let Some(long_ago) = Instant::now().checked_sub(RETRY_AFTER * 2) else { return };
        memory.finish("x", Loaded::Failed(long_ago), 100);
        assert!(memory.get("x").is_none());
    }
}
