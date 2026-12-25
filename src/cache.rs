//! Keeps the folders of regenerable files from growing without end.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// A file's age is renewed when it is used, but at most this often.
const TOUCH_EVERY: Duration = DAY;

/// Deletes the least recently used files directly in `dir` until the rest
/// takes at most `limit` bytes. Folders inside are left alone.
pub fn trim(dir: &Path, limit: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    files.sort();
    let (before, mut deleted) = (total, 0);
    for (_, size, path) in files {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= size;
            deleted += 1;
        }
    }
    if deleted > 0 {
        tracing::info!(dir = %dir.display(), deleted, freed = before - total, "Trimmed a cache");
    }
}

/// Deletes folders in `dir` whose name starts with `prefix` and that nothing
/// has written to for a day: work a crash or a kill left behind.
pub fn remove_abandoned(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().is_ok_and(|m| m.is_dir() && older_than(&m, DAY));
        if old && entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Marks a cached file as just used, so [`trim`] keeps it longest.
pub fn touch(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| older_than(&m, TOUCH_EVERY))
        && let Ok(file) = std::fs::File::options().write(true).open(path)
    {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn older_than(meta: &std::fs::Metadata, age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|past| past > age)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, name: &str, size: usize, days_ago: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![0; size]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - DAY * days_ago).unwrap();
        path
    }

    #[test]
    fn the_least_recently_used_files_go_first() {
        let dir = crate::util::TestDir::new("trim");
        let old = file(&dir.0, "old", 40, 9);
        let used = file(&dir.0, "used", 40, 10);
        let new = file(&dir.0, "new", 40, 0);
        touch(&used);
        trim(&dir.0, 120);
        assert!(old.exists(), "nothing goes while the files fit");
        trim(&dir.0, 80);
        assert!(!old.exists() && used.exists() && new.exists());
    }

    #[test]
    fn only_abandoned_work_folders_go() {
        let dir = crate::util::TestDir::new("abandoned");
        let fresh = dir.0.join("work-1");
        std::fs::create_dir(&fresh).unwrap();
        let kept = file(&dir.0, "work-file", 1, 5);
        remove_abandoned(&dir.0, "work-");
        assert!(fresh.exists() && kept.exists());
    }
}
