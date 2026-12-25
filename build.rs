#![allow(clippy::print_stdout, reason = "Cargo reads a build script's output")]

#[path = "src/branding.rs"]
#[cfg_attr(not(windows), expect(dead_code, reason = "only Windows needs straight-alpha icons here"))]
mod branding;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Why the build could not prepare the app's icons and resources.
#[derive(Debug, thiserror::Error)]
enum BuildError {
    #[error("Cargo set no OUT_DIR")]
    NoOutDir,
    #[error("no profile directory above {}", .0.display())]
    NoProfileDir(PathBuf),
    #[error("assets/logo.svg does not render")]
    Logo,
    #[error("could not write {}: {reason}", .path.display())]
    Icon { path: PathBuf, reason: String },
    #[error("could not copy {} for Android: {reason}", .path.display())]
    Android { path: PathBuf, reason: std::io::Error },
    #[cfg(windows)]
    #[error("could not embed the Windows resources: {0}")]
    Resources(#[from] std::io::Error),
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            println!("cargo::error={error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), BuildError> {
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    if let Ok(output) = std::process::Command::new("git").args(["rev-parse", "--short=12", "HEAD"]).output()
        && output.status.success()
    {
        println!("cargo:rustc-env=SPOUTPEAK_BUILD_REVISION={}", String::from_utf8_lossy(&output.stdout).trim());
    }
    println!("cargo:rerun-if-changed=assets/logo.svg");
    println!("cargo:rerun-if-changed=src/branding.rs");
    let out = out_dir()?;
    let profile = profile_dir(&out)?;
    for (filename, size) in [("spoutpeak.png", 512), ("spoutpeak-macos.png", 1024)] {
        let path = profile.join(filename);
        branding::render_pixmap(size, true)
            .ok_or(BuildError::Logo)?
            .save_png(&path)
            .map_err(|error| BuildError::Icon { path, reason: error.to_string() })?;
    }
    watch_url();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        android_files(profile)?;
    }
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        let icon = windows_icon()?;
        res.set_icon(&icon.to_string_lossy());
        res.set("ProductName", "Spoutpeak");
        res.set("FileDescription", "Spoutpeak");
        res.compile()?;
    }
    Ok(())
}

fn out_dir() -> Result<PathBuf, BuildError> {
    std::env::var_os("OUT_DIR").map(PathBuf::from).ok_or(BuildError::NoOutDir)
}

/// Cargo 1.100 nests package names beneath `build/`; older Cargo puts the
/// package and hash in one directory. Find the profile without counting levels.
fn profile_dir(out: &Path) -> Result<&Path, BuildError> {
    out.ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .ok_or_else(|| BuildError::NoProfileDir(out.to_owned()))
}

/// Puts the app's icon and its part of the manifest into the Gradle project
/// that `cargo incular` generates, which it leaves alone there.
fn android_files(profile: &Path) -> Result<(), BuildError> {
    // target/<triple>/<profile>
    let Some(target) = profile.ancestors().nth(2) else {
        return Err(BuildError::NoProfileDir(profile.to_owned()));
    };
    let sources = target.join("incular/spoutpeak/android/app/src");
    let from = Path::new("assets/android");
    println!("cargo:rerun-if-changed={}", from.display());
    // `main` holds the generated manifest; these are merged into it.
    for variant in ["debug", "release"] {
        copy_file(&from.join("AndroidManifest.xml"), &sources.join(variant).join("AndroidManifest.xml"))?;
    }
    copy_dir(&from.join("res"), &sources.join("main/res"))
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), BuildError> {
    let failed = |reason| BuildError::Android { path: from.to_owned(), reason };
    for entry in std::fs::read_dir(from).map_err(failed)? {
        let path = entry.map_err(failed)?.path();
        let Some(name) = path.file_name() else { continue };
        if path.is_dir() {
            copy_dir(&path, &to.join(name))?;
        } else {
            copy_file(&path, &to.join(name))?;
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> Result<(), BuildError> {
    let copy = || {
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::copy(from, to)
    };
    copy().map_err(|reason| BuildError::Android { path: from.to_owned(), reason })?;
    // Comes back when the generated project was deleted.
    println!("cargo:rerun-if-changed={}", to.display());
    Ok(())
}

/// Build both the PE resource and installer icon from the same SVG. ICO uses
/// standard 32-bit DIB frames, so the build needs no PNG intermediates.
#[cfg(windows)]
fn windows_icon() -> Result<PathBuf, BuildError> {
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut frames = Vec::new();
    for size in sizes {
        let (_, _, rgba) = branding::render_logo(size, true).ok_or(BuildError::Logo)?;
        let mask_stride = size.div_ceil(32) as usize * 4;
        let mut frame = Vec::new();
        frame.extend_from_slice(&40u32.to_le_bytes());
        frame.extend_from_slice(&(size as i32).to_le_bytes());
        frame.extend_from_slice(&((size * 2) as i32).to_le_bytes());
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.extend_from_slice(&32u16.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&(size * size * 4).to_le_bytes());
        frame.extend_from_slice(&[0; 16]);
        // Bottom row first: colours as BGRA, then a 1-bit mask of what is
        // fully transparent.
        let (pixels, _) = rgba.as_chunks::<4>();
        let rows = || pixels.chunks_exact(size as usize).rev();
        for [r, g, b, a] in rows().flatten() {
            frame.extend_from_slice(&[*b, *g, *r, *a]);
        }
        for row in rows() {
            let mut mask: Vec<u8> = row
                .chunks(8)
                .map(|bits| {
                    let transparent = bits.iter().zip(0..).filter(|([.., a], _)| *a == 0);
                    transparent.fold(0, |mask, (_, x)| mask | 0x80 >> x)
                })
                .collect();
            mask.resize(mask_stride, 0);
            frame.extend_from_slice(&mask);
        }
        frames.push(frame);
    }
    let mut ico = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + sizes.len() * 16;
    for (size, frame) in sizes.into_iter().zip(&frames) {
        ico.extend_from_slice(&[size as u8, size as u8, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += frame.len();
    }
    for frame in frames {
        ico.extend_from_slice(&frame);
    }
    let out = out_dir()?;
    let icon = out.join("spoutpeak.ico");
    let write = |path: &Path| {
        std::fs::write(path, &ico).map_err(|error| BuildError::Icon { path: path.to_owned(), reason: error.to_string() })
    };
    write(&icon)?;
    // The installer already consumes target/release/spoutpeak.exe; keep its
    // generated icon beside that executable for either Cargo build profile.
    let profile = profile_dir(&out)?;
    write(&profile.join("spoutpeak.ico"))?;
    Ok(icon)
}

/// Bakes the watch-together server URL into the app: `SPOUTPEAK_WATCH_URL`
/// from the environment, else from `.env`.
fn watch_url() {
    println!("cargo:rerun-if-changed=.env");
    println!("cargo:rerun-if-env-changed=SPOUTPEAK_WATCH_URL");
    let from_file = std::fs::read_to_string(".env").ok().and_then(|file| {
        file.lines().find_map(|line| {
            let (key, value) = line.trim().split_once('=')?;
            (key.trim() == "SPOUTPEAK_WATCH_URL")
                .then(|| value.trim().trim_matches('"').trim_matches('\'').to_owned())
        })
    });
    let url = std::env::var("SPOUTPEAK_WATCH_URL")
        .ok()
        .or(from_file)
        .unwrap_or_default();
    if !url.is_empty() {
        println!("cargo:rustc-env=SPOUTPEAK_WATCH_URL={url}");
    }
}
