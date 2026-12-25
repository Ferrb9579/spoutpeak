use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Locking that goes on after a panic elsewhere. What these locks guard is
/// usable after any single write, so one broken thread must not break every
/// other user of the lock.
pub trait Hold<T> {
    fn hold(&self) -> MutexGuard<'_, T>;
}

impl<T> Hold<T> for Mutex<T> {
    fn hold(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Starts a named thread. `std::thread::spawn` panics when the system has
/// no thread to give; this says so.
pub fn thread<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(work)
}

/// [`thread`] for work nobody waits for: a failure is only logged.
pub fn background(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread(name, work) {
        tracing::error!(thread = name, %error, "Could not start a thread");
    }
}

use crate::theme::PHONE_OS;

/// Files waiting to be written, newest contents only.
static UNSAVED: Mutex<BTreeMap<PathBuf, Vec<u8>>> = Mutex::new(BTreeMap::new());

/// Replaces a file off the calling thread. Of several saves of one file in a
/// row the last one wins, and [`flush_saves`] finishes what is waiting.
pub fn save_file(path: PathBuf, bytes: Vec<u8>) {
    UNSAVED.hold().insert(path, bytes);
    background("save", flush_saves);
}

/// Writes every waiting file before returning. Call it before the app ends.
pub fn flush_saves() {
    // One writer at a time, or an older save could land after a newer one.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.hold();
    let files = std::mem::take(&mut *UNSAVED.hold());
    for (path, bytes) in files {
        if let Err(error) = replace_file(&path, &bytes) {
            tracing::error!(path = %path.display(), %error, "Could not save a file");
        }
    }
}

/// Writes next to `path` first, so a crash leaves the old or the new file,
/// never half of one.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)
}

/// Reads a saved file. One that can't be understood is set aside as
/// `<name>.broken`, because the next save would replace it for good.
pub fn load_file<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::error!(path = %path.display(), %error, "Could not read a saved file");
            let _ = std::fs::copy(path, path.with_extension("broken"));
            None
        }
    }
}

/// A folder of its own for one test, deleted afterwards.
#[cfg(test)]
pub struct TestDir(pub PathBuf);

#[cfg(test)]
impl TestDir {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("spoutpeak-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keeps helper processes (ffmpeg, the streaming server) from flashing a
/// console window on Windows.
pub fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// Opens a web link in the browser. Android goes through the activity, which
/// the `open` crate cannot reach.
pub fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "android")]
    return webbrowser::open(url);
    #[cfg(not(target_os = "android"))]
    open::that_detached(url)
}

/// Profile, library and settings. Android has no XDG directories (`dirs`
/// returns `None` and the working directory is the read-only `/`), so data
/// lives in the app's private files directory that Incular's shell
/// registers.
pub fn data_dir() -> PathBuf {
    let dir = if PHONE_OS {
        incular::platform::application_data_local_directory("spoutpeak")
    } else {
        dirs::data_dir().map(|dir| dir.join("spoutpeak"))
    }
    .unwrap_or_else(|| PathBuf::from("spoutpeak"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Regenerable files (images, torrents, feeds). On Android, `TMPDIR` is the
/// app's cache directory, which the system may clear when space runs low.
pub fn cache_dir() -> PathBuf {
    let dir = if PHONE_OS {
        std::env::temp_dir().join("spoutpeak")
    } else {
        dirs::cache_dir().unwrap_or_else(data_dir).join("spoutpeak")
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// `1:02:03` / `2:03`.
pub fn format_time(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn format_speed(bytes_per_second: f64) -> String {
    if bytes_per_second >= 1_048_576.0 {
        format!("{:.1} MB/s", bytes_per_second / 1_048_576.0)
    } else {
        format!("{:.0} KB/s", bytes_per_second / 1024.0)
    }
}

/// `734 MB` / `1.42 GB`.
pub fn format_bytes(bytes: u64) -> String {
    let bytes = bytes as f64;
    if bytes >= 1_073_741_824.0 {
        format!("{:.2} GB", bytes / 1_073_741_824.0)
    } else if bytes >= 1_048_576.0 {
        format!("{:.0} MB", bytes / 1_048_576.0)
    } else {
        format!("{:.0} KB", bytes / 1024.0)
    }
}

pub fn hash_hex(value: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Human name for an ISO 639 language code as used by subtitle addons.
pub fn language_name(code: &str) -> String {
    let name = match code.to_lowercase().as_str() {
        "eng" | "en" => "English",
        "spa" | "es" => "Spanish",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "ita" | "it" => "Italian",
        "por" | "pt" => "Portuguese",
        "pob" | "pt-br" => "Portuguese (BR)",
        "rus" | "ru" => "Russian",
        "jpn" | "ja" => "Japanese",
        "kor" | "ko" => "Korean",
        "chi" | "zho" | "zh" => "Chinese",
        "ara" | "ar" => "Arabic",
        "hin" | "hi" => "Hindi",
        "tur" | "tr" => "Turkish",
        "pol" | "pl" => "Polish",
        "dut" | "nld" | "nl" => "Dutch",
        "swe" | "sv" => "Swedish",
        "nor" | "no" => "Norwegian",
        "dan" | "da" => "Danish",
        "fin" | "fi" => "Finnish",
        "gre" | "ell" | "el" => "Greek",
        "heb" | "he" => "Hebrew",
        "hun" | "hu" => "Hungarian",
        "cze" | "ces" | "cs" => "Czech",
        "rum" | "ron" | "ro" => "Romanian",
        "bul" | "bg" => "Bulgarian",
        "ukr" | "uk" => "Ukrainian",
        "vie" | "vi" => "Vietnamese",
        "tha" | "th" => "Thai",
        "ind" | "id" => "Indonesian",
        "hrv" | "hr" => "Croatian",
        "srp" | "sr" => "Serbian",
        "slv" | "sl" => "Slovenian",
        "per" | "fas" | "fa" => "Persian",
        "ben" | "bn" => "Bengali",
        "tam" | "ta" => "Tamil",
        "tel" | "te" => "Telugu",
        "und" | "" => "Unknown",
        other => return other.to_uppercase(),
    };
    name.to_owned()
}

/// Loose equality between language codes of different lengths (`en`/`eng`).
pub fn same_language(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && language_name(a) == language_name(b)
}

#[cfg(test)]
mod save_tests {
    use super::*;

    #[test]
    fn the_last_of_many_saves_wins() {
        let dir = TestDir::new("saves");
        let path = dir.0.join("list.json");
        for n in 0..50 {
            save_file(path.clone(), format!("[{n}]").into_bytes());
        }
        flush_saves();
        assert_eq!(load_file::<Vec<u32>>(&path), Some(vec![49]));
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = TestDir::new("broken");
        let path = dir.0.join("list.json");
        std::fs::write(&path, "[1, 2").unwrap();
        assert_eq!(load_file::<Vec<u32>>(&path), None);
        assert_eq!(std::fs::read(path.with_extension("broken")).unwrap(), b"[1, 2");
    }
}
