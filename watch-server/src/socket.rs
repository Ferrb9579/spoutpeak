//! One WebSocket connection: reads an app's messages, passes them to its
//! room and writes what the room sends back.

use crate::Server;
use crate::rooms::{Joined, Outbox, Presence, Refusal};
use crate::util::{Hold, log, peer};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use spoutpeak_protocol::room::{ClientMessage, Hello, ServerMessage};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Longest message a client may send; a series' episode list can be large.
const MAX_LINE: usize = 4 * 1024 * 1024;
/// Smallest audio packet: a sequence number and a byte of Opus.
const MIN_VOICE_FRAME: usize = 3;
/// Largest audio packet relayed (Opus voice frames are a few hundred bytes).
const MAX_VOICE_FRAME: usize = 1500;
/// Audio packets a listener may have waiting; past this they are dropped
/// (late audio is worse than lost audio).
const VOICE_QUEUE: usize = 50;
/// Audio packets per second accepted from one speaker (20 ms frames: 50).
const VOICE_RATE: u32 = 80;

pub async fn upgrade(
    ws: WebSocketUpgrade,
    State(server): State<Server>,
    ConnectInfo(socket): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let peer = peer(&headers, socket);
    ws.max_message_size(MAX_LINE)
        .max_frame_size(MAX_LINE)
        .on_upgrade(move |socket| client(socket, server, peer))
}

/// Caps how many audio packets a second one app may send.
struct VoiceLimit {
    since: Instant,
    count: u32,
}

impl VoiceLimit {
    fn new() -> Self {
        Self { since: Instant::now(), count: 0 }
    }

    fn allows_one_more(&mut self) -> bool {
        if self.since.elapsed() >= Duration::from_secs(1) {
            *self = Self::new();
        }
        self.count = self.count.saturating_add(1);
        self.count <= VOICE_RATE
    }
}

async fn client(socket: WebSocket, server: Server, peer: String) {
    let (mut sink, mut stream) = socket.split();
    let (text, mut text_rx) = mpsc::unbounded_channel::<String>();
    let (voice, mut voice_rx) = mpsc::channel::<Vec<u8>>(VOICE_QUEUE);
    let outbox = Outbox { text, voice };
    let writer = tokio::spawn(async move {
        // Keeps idle proxies from closing the connection.
        let mut keepalive = tokio::time::interval(Duration::from_secs(25));
        keepalive.tick().await;
        loop {
            let message = tokio::select! {
                line = text_rx.recv() => match line {
                    Some(line) => Message::Text(line.into()),
                    None => break,
                },
                Some(audio) = voice_rx.recv() => Message::Binary(audio.into()),
                _ = keepalive.tick() => Message::Ping(Vec::new().into()),
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let mut joined: Option<Joined> = None;
    let mut voice_limit = VoiceLimit::new();
    while let Some(Ok(frame)) = stream.next().await {
        let text = match frame {
            Message::Text(text) => text,
            Message::Binary(packet) => {
                let sized = (MIN_VOICE_FRAME..=MAX_VOICE_FRAME).contains(&packet.len());
                if voice_limit.allows_one_more()
                    && sized
                    && let Some(me) = &joined
                {
                    server.rooms.hold().relay_voice(me, &packet);
                }
                continue;
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        // Not something this server understands: ignored.
        let Ok(message) = serde_json::from_str::<ClientMessage>(text.as_str()) else { continue };
        match (&joined, message) {
            (_, ClientMessage::Ping) => outbox.send(&ServerMessage::Pong),
            (None, ClientMessage::Hello(hello)) => match join(&server, hello, &outbox).await {
                Ok(me) => {
                    log!("{peer} joined {} as member {}", me.code, me.id);
                    joined = Some(me);
                }
                Err(refusal) => outbox.refuse(refusal),
            },
            (None, _) => {}
            (Some(me), message) => {
                if server.rooms.hold().message(me, message) == Presence::Gone {
                    // Leave without announcing: the room did already.
                    joined = None;
                    break;
                }
            }
        }
    }

    if let Some(me) = joined {
        server.rooms.hold().leave(&me);
        log!("{peer} left {}", me.code);
    }
    // Let the last messages (kicked / replaced) go out, then close.
    drop(outbox);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
}

/// With accounts, a room is joined as the signed-in account: its name, not
/// one the client picks.
async fn join(server: &Server, mut hello: Hello, outbox: &Outbox) -> Result<Joined, Refusal> {
    if let Some(accounts) = &server.accounts {
        let user = accounts.user_for_token(&hello.auth).await.map_err(|error| {
            log!("accounts: {error}");
            Refusal::AccountsUnavailable
        })?;
        hello.name = user.ok_or(Refusal::SignIn)?.name;
    }
    server.rooms.hold().join(&hello, outbox)
}
