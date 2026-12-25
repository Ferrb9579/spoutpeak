//! Spoutpeak: a native, addon-based media center built with Incular.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod account;
mod addons;
mod ai;
mod cache;
mod convert;
mod devtools;
mod diagnostics;
mod downloads;
mod error;
mod images;
mod player;
mod state;
mod store;
mod streaming;
mod suggest;
mod theme;
mod branding;
mod together;
mod ui;
mod util;
mod voice;
mod voice_processing;
mod window;

#[cfg(test)]
mod text_tests;

use incular::prelude::*;
use std::io::Write;

/// Why the app could not start or had to stop.
#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("could not open the logs: {0}")]
    Open(#[from] std::io::Error),
    #[error("could not export diagnostics: {0}")]
    Report(#[from] diagnostics::ReportError),
    #[error("could not create the window: {0}")]
    Window(#[from] incular::runtime::WindowError),
    /// Each platform's event loop has an error type of its own.
    #[error("the window failed: {0}")]
    EventLoop(error::Cause),
    #[cfg(all(debug_assertions, windows))]
    #[error("native crash self-test unexpectedly returned")]
    SelfTest,
}

fn main() -> std::process::ExitCode {
    let diagnostics = diagnostics::init();
    let result = run();
    // Android keeps running after `main` returns (see `run`); the session
    // stays open until the process dies.
    if let Some(diagnostics) = diagnostics
        && (cfg!(not(target_os = "android")) || result.is_err())
    {
        diagnostics.finish(result.is_ok());
    }
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "Application exited with an error");
            let _ = writeln!(std::io::stderr(), "Spoutpeak: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), AppError> {
    match std::env::args().nth(1).as_deref() {
        Some("--open-logs") => return Ok(open::that(diagnostics::directory())?),
        Some("--export-diagnostics") => {
            let report = diagnostics::export_report()?;
            let _ = writeln!(std::io::stdout(), "{}", report.display());
            if let Some(parent) = report.parent() { open::that(parent)?; }
            return Ok(());
        }
        #[cfg(debug_assertions)]
        #[expect(clippy::panic, reason = "tests the panic report")]
        Some("--diagnostics-test-panic") => panic!("diagnostics panic self-test"),
        #[cfg(all(debug_assertions, windows))]
        Some("--diagnostics-test-native-crash") => {
            // SAFETY: raising an exception takes no pointers here; ending the
            // process is the point.
            unsafe {
                windows::Win32::System::Diagnostics::Debug::RaiseException(0xE0000001, 1, None);
            }
            return Err(AppError::SelfTest);
        }
        _ => {}
    }
    tracing::info!("Loading profile and creating application state");
    let app_state = state::App::new();
    state::install_app(app_state.clone());

    tracing::info!("Creating native window and graphics renderer");
    let mobile_root = theme::MOBILE.then(|| ui::mobile_root(&app_state));
    let application = Application::new_with_options(
        WindowOptions {
            title: "Spoutpeak".into(),
            initial_logical_size: Size::new(1320.0, 820.0),
            minimum_logical_size: Some(Size::new(960.0, 620.0)),
            decorations: false,
            background_color: theme::BG,
            window_icon: theme::logo_rgba()
                .and_then(|(w, h, px)| WindowIcon::from_rgba(px, w, h).ok()),
            ..WindowOptions::default()
        },
        move |cx| {
            // The window only exists once building starts; the player needs
            // its handle for fullscreen.
            if let Some(window) = cx.window_handle() {
                *app_state.player.window.borrow_mut() = Some(window);
            }
            window::configure_corners();
            mobile_root.clone().unwrap_or_else(|| ui::root(&app_state))
        },
    )?;
    tracing::info!("Native window and graphics renderer initialized");

    // Background work needs the runtime's dispatcher, which only exists
    // once the runtime does; everything network-bound starts from here.
    let tokio = application.tokio_handle();
    application.dispatch(move |runtime| {
        state::install_bridge(tokio, runtime.dispatcher());
        state::with_app(|app| {
            app.startup();
            // `spoutpeak <url-or-file>` plays it straight away.
            if let Some(target) = std::env::args().nth(1) {
                app.play_url(target);
            }
        });
    });

    // Fullscreen needs the window's command handle; the application is the
    // only place that can look it up.
    let main_window = application
        .active_window_ids()
        .into_iter()
        .next()
        .and_then(|id| application.window_handle(id));
    tracing::debug!(available = main_window.is_some(), "Main window handle");
    state::with_app(|app| *app.player.window.borrow_mut() = main_window);

    devtools::start(application.simulation());
    tracing::info!("Entering application event loop");
    let result = incular::run(application);
    // On Android `incular::run` hands the application to the activity and
    // returns at once: the app is just starting, so there is nothing to stop.
    if cfg!(target_os = "android") {
        return result.map_err(|error| AppError::EventLoop(error::Cause::new(error)));
    }
    tracing::info!(success = result.is_ok(), "Application event loop stopped");
    // Native close requests (including Alt+F4) must release playback before
    // Windows begins destroying this thread's local application state.
    state::with_app(|app| { app.ai.cancel(); app.stop_playback(); });
    // What was just changed may still be waiting for its thread.
    util::flush_saves();
    result.map_err(|error| AppError::EventLoop(error::Cause::new(error)))
}
