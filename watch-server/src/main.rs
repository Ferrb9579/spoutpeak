//! Spoutpeak watch-together relay.
//!
//! A tiny room server: every viewer streams the video themselves (the
//! torrent or URL the room picked); this only passes small JSON messages
//! between the people in a room so play, pause, seek, speed and the chosen
//! stream stay in step. No video ever goes through it.
//!
//! Roles: whoever creates a room is its **host**. The host can make
//! viewers **co-hosts** (or back), hand the host role over, and remove
//! people. Hosts and co-hosts control playback; viewers follow. When the
//! host drops, a co-host takes charge; with none, the room pauses and waits
//! for the host to reconnect (their reconnect token restores the role).
//! An empty room is kept for [`ROOM_GRACE`] so people can come back.
//!
//! Protocol: one JSON object per WebSocket text message, on `GET /ws`. The
//! types are in `protocol/`, which the app uses too.
//!
//! Client to server:
//! - `hello {name, room, password, token}`: join `room` (create one when
//!   empty; `password` then protects it). `token` from an earlier `welcome`
//!   rejoins with the same role. Answered by `welcome` or `error {code}`.
//! - `media {media}`, `state {position, paused, speed, hb}`: playback, from
//!   the host and co-hosts only.
//! - `buffering {on}`: this viewer is waiting for data.
//! - `chat {text}`: a chat line. `chat_edit {mid, text}` changes your own
//!   line; `chat_delete {mid}` removes your own, or anyone's for the host and
//!   co-hosts.
//! - `clear_chat`: host and co-hosts; empties everyone's chat and the
//!   history new joiners get.
//! - `role {id, role}`: host only; `role` is `cohost`, `viewer` or `host`
//!   (hands the host role over).
//! - `kick {id}`: host only.
//! - `ping`.
//! - Voice: `voice_join`, `voice_leave`, `voice_state {muted, deafened}`;
//!   `voice_mod {id, muted, deafened}` (host and co-hosts; co-hosts can't
//!   moderate the host) mutes or deafens someone for the room. Audio is a
//!   binary message: `[seq: u16 LE][Opus packet]`, relayed to everyone else
//!   in voice as `[sender id: u32 LE][seq: u16 LE][Opus packet]`. Nothing is
//!   relayed from the muted, or to the deafened.
//!
//! Server to client: `welcome {room, you, token, role, members, media,
//! state, chat, host_online, protected}`, `members {members, host_online}`,
//! `notice {text}` (also kept in the chat history), `chat {from, id, role,
//! text, at, mid}`, `chat_edited {mid, text}`, `chat_deleted {mid, from}`,
//! `chat_cleared {from, id}`, `kicked`, `replaced`, `error {code, message}`, and the
//! `media` / `state` / `buffering` messages of others with `from` and `id`.
//!
//! The server speaks plain HTTP. Put it behind an HTTPS reverse proxy (or a
//! platform that terminates TLS) so clients connect with `wss://`.
//! `GET /health` answers `ok` for load balancers.
//!
//! Configuration: `PORT` (default 7878) or `SPOUTPEAK_WATCH_ADDR`
//! (`0.0.0.0:7878`), or the address as the first argument.
//!
//! Accounts (see [`auth`]): set `DATABASE_URL` to a Postgres-compatible
//! database, such as pgrust (`docker-compose.yml` runs both). Then
//! `/auth/*` signs people up and in, and a room's `hello` must carry a
//! session token as `auth`; the member is named after the account. Without
//! `DATABASE_URL` the server runs as before, with no accounts.

mod auth;
mod rooms;
mod socket;
mod util;

use crate::rooms::Rooms;
use crate::util::{Hold, log};
use axum::Router;
use axum::routing::{get, post};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::net::TcpListener;

/// Everything the handlers share.
#[derive(Clone)]
struct Server {
    rooms: Arc<Mutex<Rooms>>,
    /// `None` without `DATABASE_URL`: no accounts, anyone may join rooms.
    accounts: Option<auth::Shared>,
}

impl axum::extract::FromRef<Server> for Option<auth::Shared> {
    fn from_ref(server: &Server) -> Self {
        server.accounts.clone()
    }
}

/// Why the server could not start or had to stop.
#[derive(Debug, Error)]
enum ServerError {
    #[error("could not open the accounts database: {0}")]
    Accounts(#[from] auth::AccountsError),
    #[error("could not listen on {address}: {source}")]
    Listen { address: String, source: std::io::Error },
    #[error("the server stopped: {0}")]
    Serve(#[source] std::io::Error),
}

/// Where to listen; `None` when only the usage was asked for.
fn address() -> Option<String> {
    if let Some(argument) = std::env::args().nth(1) {
        return (argument != "-h" && argument != "--help").then_some(argument);
    }
    if let Ok(address) = std::env::var("SPOUTPEAK_WATCH_ADDR") {
        return Some(address);
    }
    let port = std::env::var("PORT").ok().and_then(|p| p.parse::<u16>().ok()).unwrap_or(7878);
    Some(format!("0.0.0.0:{port}"))
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            // No handler: Ctrl+C still works, so don't stop now.
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

/// The database may still be starting (a container beside this one):
/// keep trying for a minute before giving up.
async fn open_accounts(url: &str) -> Result<auth::Shared, auth::AccountsError> {
    const ATTEMPTS: u32 = 30;
    let mut attempt = 1;
    loop {
        match auth::Accounts::open(url.to_owned()).await {
            Ok(accounts) => {
                log!("Accounts on: connected to the database");
                return Ok(accounts);
            }
            Err(error) if attempt >= ATTEMPTS => return Err(error),
            Err(_) => attempt += 1,
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            log!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), ServerError> {
    let Some(address) = address() else {
        log!("watch-server [address]   (or PORT / SPOUTPEAK_WATCH_ADDR)");
        return Ok(());
    };
    let rooms: Arc<Mutex<Rooms>> = Arc::default();

    let sweeper = rooms.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            sweeper.hold().sweep();
        }
    });

    let accounts = match std::env::var("DATABASE_URL").ok().filter(|url| !url.trim().is_empty()) {
        Some(url) => Some(open_accounts(&url).await?),
        None => {
            log!("DATABASE_URL is not set: accounts are off and anyone may join rooms");
            None
        }
    };

    let app = Router::new()
        .route("/ws", get(socket::upgrade))
        .route("/health", get(|| async { "ok" }))
        .route("/", get(|| async { "Spoutpeak watch-together server. Connect with a WebSocket on /ws." }))
        .route("/auth/signup", post(auth::signup))
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/me", get(auth::me))
        .with_state(Server { rooms, accounts });

    let listener = TcpListener::bind(&address)
        .await
        .map_err(|source| ServerError::Listen { address: address.clone(), source })?;
    log!("Spoutpeak watch-together server listening on http://{address} (WebSocket on /ws)");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(ServerError::Serve)
}
