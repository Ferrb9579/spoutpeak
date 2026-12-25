//! Watch together: keeps several viewers' players in step through a small
//! relay server (`watch-server/`).
//!
//! Only control messages travel through the server: which stream to play,
//! play/pause, seeks, speed, "I'm buffering", chat and room management.
//! Every viewer fetches the video itself, through the same torrent or URL.
//!
//! The room's creator is its host; the host can make others co-hosts.
//! Hosts and co-hosts control playback, viewers follow. Whoever acted last
//! leads: they send a heartbeat of their position every few seconds and the
//! others jump to it when they drift too far. A dropped connection is
//! retried with the reconnect token, which keeps the role.
//!
//! The connection is a WebSocket to the server baked in at build time
//! (`SPOUTPEAK_WATCH_URL` in `.env`); `wss://` gets normal HTTPS
//! certificate checks.

use crate::addons::types::{Meta, Stream, Video};
use crate::player::{Menu, Status};
use crate::state::{App, Shared, ui};
use crate::util::Hold;
use spoutpeak_protocol::Secret;
use spoutpeak_protocol::room::{
    ClientMessage, Hello, HistoryLine, LineId, Media, Member, MemberId, Playback, Role, ServerMessage, Welcome,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{self, Message};

/// The watch-together server, from `.env` at build time.
pub const SERVER_URL: &str = match option_env!("SPOUTPEAK_WATCH_URL") {
    Some(url) => url,
    None => "ws://127.0.0.1:7878/ws",
};

/// Heartbeat interval of the leader (and of the latency probe).
const BEAT: Duration = Duration::from_secs(1);
/// Drift left alone: well under what anyone notices.
const SYNC_DRIFT: f64 = 0.04;
/// Up to this much drift is slewed away (playing a few percent fast or
/// slow); more than this is a seek.
const SLEW_LIMIT: f64 = 1.5;
/// A paused player is moved when it is further off than this.
const PAUSED_DRIFT: f64 = 0.1;
/// Reconnect attempts after a dropped connection, and the waits between.
const RETRY_WAITS: [u64; 8] = [1, 2, 3, 5, 8, 13, 20, 30];
/// How long a chat line floats over the video.
pub const BUBBLE_SECONDS: u64 = 8;
const CHAT_KEEP: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Link {
    #[default]
    Off,
    Connecting,
    /// The connection dropped; trying again.
    Reconnecting,
    Connected,
}

/// What a role is called.
pub fn role_label(role: Role) -> &'static str {
    match role {
        Role::Host => "Host",
        Role::Cohost => "Co-host",
        Role::Viewer => "Viewer",
    }
}

/// Why the room's server could not be reached. Not retried here; the room
/// decides that.
#[derive(Debug, thiserror::Error)]
enum ConnectError {
    #[error("The watch-together server did not answer")]
    TimedOut,
    #[error("Could not reach the watch-together server: {0}")]
    Tls(#[from] rustls::Error),
    #[error("Could not reach the watch-together server: {0}")]
    Socket(#[from] Box<tungstenite::Error>),
}

/// How a connection ended without us leaving.
#[derive(Debug, thiserror::Error)]
enum Dropped {
    #[error(transparent)]
    Refused(#[from] ConnectError),
    #[error("Lost the connection to the watch-together room")]
    Lost,
}

#[derive(Clone, Debug)]
pub struct ChatLine {
    /// `None` for room notices (joins, role changes, ...).
    pub from: Option<String>,
    pub role: Role,
    pub text: String,
    /// Unix seconds.
    pub at: u64,
    /// This app's clock when it arrived (for the floating bubbles).
    pub received: Instant,
    pub mine: bool,
    /// The line's id in the room, for editing and deleting.
    pub mid: Option<LineId>,
    pub edited: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TogetherState {
    pub link: Link,
    pub room: String,
    pub me: MemberId,
    pub role: Role,
    pub members: Vec<Member>,
    pub host_online: bool,
    /// The room has a password.
    pub protected: bool,
    /// The password this app joined or created the room with (empty when
    /// it has none), to show and copy.
    pub password: Secret,
    pub chat: Vec<ChatLine>,
    /// Chat lines that arrived while the room panel was closed.
    pub unread: usize,
    /// Viewers whose player is waiting for data: (id, name).
    pub waiting: Vec<(MemberId, String)>,
    /// What the room is watching, for the room page.
    pub now_playing: Option<NowPlaying>,
    /// Where the room's playback was at a moment, to work out where it is
    /// now without the player open.
    pub clock: Option<RoomClock>,
    pub voice: VoiceState,
}

/// This app's place in the room's voice chat.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VoiceState {
    pub joined: bool,
    pub muted: bool,
    pub deafened: bool,
    /// Room ids of the people talking now.
    pub speaking: Vec<MemberId>,
    /// Our own microphone is sending speech.
    pub talking: bool,
    /// Why the microphone or speakers don't work.
    pub problem: Option<crate::voice::VoiceProblem>,
}

/// What goes out on the room connection.
enum Out {
    Text(String),
    /// A voice frame.
    Binary(Vec<u8>),
}

type NetSlot = std::sync::Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<Out>>>>;
type VoiceSlot = std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::voice::Voice>>>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub episode: String,
    pub poster: Option<String>,
    /// Year, runtime and the like.
    pub facts: String,
}

#[derive(Clone, Copy, Debug)]
pub struct RoomClock {
    pub position: f64,
    pub paused: bool,
    pub speed: f64,
    /// Length of the video, when someone in the room knows it.
    pub duration: Option<f64>,
    pub at: Instant,
}

impl RoomClock {
    /// Seconds into the video now.
    pub fn now(&self) -> f64 {
        let position = if self.paused {
            self.position
        } else {
            self.position + self.at.elapsed().as_secs_f64() * self.speed
        };
        match self.duration {
            Some(duration) if duration > 0.0 => position.min(duration),
            _ => position,
        }
    }
}

#[derive(Clone, Copy)]
struct Pending {
    playback: Playback,
    received: Instant,
}

impl Pending {
    /// Playback another app described, made safe to act on.
    fn new(playback: Playback) -> Self {
        Self { playback: playback.sanitized(), received: Instant::now() }
    }

    /// Seconds into the video now.
    fn position_now(&self) -> f64 {
        self.playback.after(self.received.elapsed().as_secs_f64()).position
    }
}

/// Where to reconnect to.
#[derive(Clone, Default)]
struct Ticket {
    room: String,
    password: Secret,
    token: Secret,
}

struct Inner {
    /// The room's current video, to open it again from the room page.
    media: RefCell<Option<Media>>,
    /// The current connection's outgoing queue; shared with the voice
    /// thread, which sends its frames through it.
    tx: NetSlot,
    /// The running voice session, shared with the network thread that
    /// hands it incoming frames.
    voice: VoiceSlot,
    /// Bumped per connection, so messages of an old one are ignored.
    connection: Cell<u64>,
    ticket: RefCell<Ticket>,
    retries: Cell<usize>,
    /// Set while applying a remote change, so it is not sent back.
    quiet: Cell<bool>,
    leader: Cell<bool>,
    last_beat: Cell<Instant>,
    was_stalled: Cell<bool>,
    /// This player was paused because someone else is buffering.
    auto_paused: Cell<bool>,
    /// Room state to apply once the player has opened the stream.
    pending: Cell<Option<Pending>>,
    /// When the latency probe in flight was sent.
    ping_sent: Cell<Option<Instant>>,
    last_probe: Cell<Instant>,
    /// Smoothed one-way delay to the server, in seconds.
    half_rtt: Cell<f64>,
    /// Chat this app cleared for itself: lines sent before this unix time
    /// stay hidden, also when a reconnect brings the history back.
    chat_cleared_at: Cell<u64>,
}

#[derive(Clone)]
pub struct Together {
    pub state: Shared<TogetherState>,
    inner: Rc<Inner>,
}

impl Together {
    pub fn new() -> Self {
        Self {
            state: Shared::new(TogetherState::default()),
            inner: Rc::new(Inner {
                media: RefCell::new(None),
                tx: NetSlot::default(),
                voice: VoiceSlot::default(),
                connection: Cell::new(0),
                ticket: RefCell::new(Ticket::default()),
                retries: Cell::new(0),
                quiet: Cell::new(false),
                leader: Cell::new(false),
                last_beat: Cell::new(Instant::now()),
                was_stalled: Cell::new(false),
                auto_paused: Cell::new(false),
                pending: Cell::new(None),
                ping_sent: Cell::new(None),
                last_probe: Cell::new(Instant::now()),
                half_rtt: Cell::new(0.05),
                chat_cleared_at: Cell::new(0),
            }),
        }
    }

    pub fn connected(&self) -> bool {
        self.state.peek(|s| s.link == Link::Connected)
    }

    fn send(&self, message: &ClientMessage) {
        if let Some(tx) = self.inner.tx.hold().as_ref()
            && let Some(message) = encode(message)
        {
            let _ = tx.send(message);
        }
    }

    /// The running voice session.
    fn voice(&self) -> Option<std::sync::Arc<crate::voice::Voice>> {
        self.inner.voice.hold().clone()
    }

    /// Runs `apply` without echoing the changes it makes to the room.
    fn quietly(&self, apply: impl FnOnce()) {
        let before = self.inner.quiet.replace(true);
        apply();
        self.inner.quiet.set(before);
    }
}

fn encode(message: &ClientMessage) -> Option<Out> {
    serde_json::to_string(message)
        .inspect_err(|error| tracing::error!(%error, "Could not encode a room message"))
        .ok()
        .map(Out::Text)
}

/// What this app puts in a room's [`Media`].
#[derive(serde::Serialize, serde::Deserialize)]
struct SharedMedia {
    stream: Stream,
    #[serde(default)]
    meta: Option<Meta>,
    #[serde(default)]
    video: Option<Video>,
}

impl SharedMedia {
    fn from_wire(media: &Media) -> Result<Self, serde_json::Error> {
        serde_json::from_value(media.0.clone())
    }

    fn to_wire(&self) -> Result<Media, serde_json::Error> {
        serde_json::to_value(self).map(Media)
    }

    fn now_playing(&self) -> NowPlaying {
        let title = self
            .meta
            .as_ref()
            .and_then(|m| m.name.clone())
            .or_else(|| self.stream.title.clone())
            .or_else(|| self.stream.name.clone())
            .unwrap_or_else(|| "A video".to_owned());
        let episode = self.video.as_ref().map(|v| v.label()).unwrap_or_default();
        let poster = self
            .meta
            .as_ref()
            .and_then(|m| m.poster.clone())
            .or_else(|| self.video.as_ref().and_then(|v| v.thumbnail.clone()));
        let mut facts: Vec<String> = Vec::new();
        if let Some(meta) = &self.meta {
            facts.extend(meta.release_line());
            facts.extend(meta.runtime.clone());
        }
        NowPlaying { title, episode, poster, facts: facts.join(" · ") }
    }
}

impl App {
    // --------------------------------------------------------- connection

    /// Creates a room (empty `code`; `password` then protects it) or joins
    /// one.
    pub fn together_join(&self, code: &str, password: &str) {
        self.together_leave();
        *self.together.inner.ticket.borrow_mut() = Ticket {
            room: code.trim().to_ascii_uppercase(),
            password: Secret::new(password),
            token: Secret::default(),
        };
        self.together.inner.retries.set(0);
        self.together.state.write(|s| {
            *s = TogetherState { link: Link::Connecting, ..TogetherState::default() };
        });
        self.together_connect();
    }

    fn together_connect(&self) {
        let (name, auth) = self.profile.peek(|p| {
            let account = p.account.as_ref();
            (
                account.map_or_else(|| p.settings.watch_name.trim().to_owned(), |a| a.name.clone()),
                account.map(|a| a.token.clone()).unwrap_or_default(),
            )
        });
        let Some(handle) = crate::state::tokio() else { return };
        let together = &self.together;
        let connection = together.inner.connection.get() + 1;
        together.inner.connection.set(connection);
        let ticket = together.inner.ticket.borrow().clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
        let hello = ClientMessage::Hello(Hello {
            name,
            room: ticket.room,
            password: ticket.password,
            token: ticket.token,
            // The server names us after the account it belongs to.
            auth,
        });
        if let Some(hello) = encode(&hello) {
            let _ = tx.send(hello);
        }
        *together.inner.tx.hold() = Some(tx);
        let voice = together.inner.voice.clone();

        handle.spawn(async move {
            let socket = match tokio::time::timeout(Duration::from_secs(45), connect(SERVER_URL)).await {
                Ok(Ok(socket)) => socket,
                Ok(Err(error)) => {
                    ui(move |app| app.together_dropped(connection, &error.into()));
                    return;
                }
                Err(_) => {
                    ui(move |app| app.together_dropped(connection, &ConnectError::TimedOut.into()));
                    return;
                }
            };
            let (mut sink, mut stream) = socket.split();
            let writer = tokio::spawn(async move {
                while let Some(out) = rx.recv().await {
                    let message = match out {
                        Out::Text(line) => Message::Text(line.into()),
                        Out::Binary(frame) => Message::Binary(frame.into()),
                    };
                    if sink.send(message).await.is_err() {
                        break;
                    }
                }
                let _ = sink.close().await;
            });
            while let Some(Ok(frame)) = stream.next().await {
                match frame {
                    Message::Text(text) => {
                        if let Ok(message) = serde_json::from_str::<ServerMessage>(text.as_str()) {
                            ui(move |app| app.together_message(connection, message));
                        }
                    }
                    // Voice: decoded right here, off the UI thread.
                    Message::Binary(frame) => {
                        let session = voice.hold().clone();
                        if let Some(session) = session {
                            session.receive(&frame);
                        }
                    }
                    Message::Close(_) => break,
                    // Pings are answered by the library.
                    _ => {}
                }
            }
            writer.abort();
            ui(move |app| app.together_dropped(connection, &Dropped::Lost));
        });
    }

    /// Leaves the room (or stops trying to join).
    pub fn together_leave(&self) {
        let together = &self.together;
        together.inner.connection.set(together.inner.connection.get() + 1);
        // Dropping the sender ends the writer, which closes the socket.
        together.inner.tx.hold().take();
        self.together_stop_voice();
        *together.inner.ticket.borrow_mut() = Ticket::default();
        together.inner.media.borrow_mut().take();
        together.inner.pending.set(None);
        together.inner.leader.set(false);
        together.inner.chat_cleared_at.set(0);
        if together.inner.auto_paused.replace(false) {
            self.together_resume_after_wait();
        }
        if together.state.peek(|s| s.link != Link::Off) {
            together.state.write(|s| *s = TogetherState::default());
        }
        if self.player.state.peek(|s| s.menu == Menu::Together) {
            self.player.state.write(|s| s.menu = Menu::None);
        }
    }

    /// The connection ended without us leaving: retry while there is a
    /// room to go back to.
    fn together_dropped(&self, connection: u64, reason: &Dropped) {
        let together = &self.together;
        if together.inner.connection.get() != connection {
            return;
        }
        together.inner.tx.hold().take();
        let can_retry = !together.inner.ticket.borrow().token.is_empty();
        let attempt = together.inner.retries.get();
        let Some(&wait) = RETRY_WAITS.get(attempt).filter(|_| can_retry) else {
            self.together_leave();
            self.notify(reason.to_string());
            return;
        };
        together.inner.retries.set(attempt + 1);
        if attempt == 0 {
            self.notify("Connection to the room dropped. Reconnecting…");
        }
        together.state.write(|s| {
            s.link = Link::Reconnecting;
            s.waiting.clear();
        });
        crate::state::spawn(
            async move { tokio::time::sleep(Duration::from_secs(wait)).await },
            move |app, ()| {
                let together = &app.together;
                if together.inner.connection.get() == connection
                    && together.state.peek(|s| s.link == Link::Reconnecting)
                {
                    app.together_connect();
                }
            },
        );
    }

    fn together_message(&self, connection: u64, message: ServerMessage) {
        if self.together.inner.connection.get() != connection {
            return;
        }
        let state = &self.together.state;
        match message {
            ServerMessage::Welcome(welcome) => self.together_welcome(*welcome),
            ServerMessage::Error { message, .. } => {
                // In a room it is one refused action; else we weren't let in.
                if !self.together.connected() {
                    self.together_leave();
                }
                self.notify(message);
            }
            ServerMessage::Kicked => {
                self.together_leave();
                self.notify("You were removed from the room");
            }
            ServerMessage::Pong => self.together_pong(),
            ServerMessage::Members { members, host_online } => self.together_members(members, host_online),
            ServerMessage::Chat(chat) => self.together_chat_line(HistoryLine::Chat(chat)),
            ServerMessage::Notice(notice) => self.together_chat_line(HistoryLine::Notice(notice)),
            ServerMessage::ChatEdited { mid, text } => state.write(|s| {
                if let Some(line) = s.chat.iter_mut().find(|l| l.mid == Some(mid)) {
                    line.text = text;
                    line.edited = true;
                }
            }),
            ServerMessage::ChatDeleted { mid } => {
                if state.peek(|s| s.chat.iter().any(|l| l.mid == Some(mid))) {
                    state.write(|s| s.chat.retain(|l| l.mid != Some(mid)));
                }
            }
            ServerMessage::ChatCleared { from, id } => {
                let by_me = state.peek(|s| s.me) == id;
                state.write(|s| {
                    s.chat.clear();
                    s.unread = 0;
                });
                if !by_me {
                    self.notify(format!("{from} cleared the chat"));
                }
            }
            ServerMessage::Media { media, .. } => {
                self.together.inner.leader.set(false);
                state.write(|s| s.clock = None);
                self.together_play_media(&media);
            }
            ServerMessage::State { playback, heartbeat, latency, from, id } => {
                self.together_remote_state(playback, heartbeat, latency, &from, id);
            }
            ServerMessage::Buffering { on, from, id } => self.together_buffering(id, from, on),
            // This app rejoined on a newer connection; that one carries on.
            ServerMessage::Replaced | ServerMessage::Unknown => {}
        }
    }

    fn together_pong(&self) {
        let inner = &self.together.inner;
        if let Some(sent) = inner.ping_sent.take() {
            let half = sent.elapsed().as_secs_f64() / 2.0;
            let old = inner.half_rtt.get();
            // Spikes come and go: follow drops at once, rises slowly.
            inner.half_rtt.set(if half < old { half } else { old * 0.8 + half * 0.2 });
        }
    }

    fn together_chat_line(&self, line: HistoryLine) {
        let state = &self.together.state;
        let Some(line) = ChatLine::new(line, state.peek(|s| s.me)) else { return };
        let open = self.player.state.peek(|s| s.menu == Menu::Together);
        let counts = line.from.is_some() && !line.mine && !open;
        state.write(|s| {
            s.chat.push(line);
            let excess = s.chat.len().saturating_sub(CHAT_KEEP);
            s.chat.drain(..excess);
            if counts {
                s.unread += 1;
            }
        });
        // Hide the floating bubble again.
        crate::state::spawn(
            async { tokio::time::sleep(Duration::from_secs(BUBBLE_SECONDS) + Duration::from_millis(100)).await },
            |app, ()| app.together.state.write(|_| ()),
        );
    }

    /// Someone else played, paused, sought or sent their heartbeat.
    fn together_remote_state(&self, playback: Playback, heartbeat: bool, latency: f64, from: &str, by: MemberId) {
        let inner = &self.together.inner;
        if !heartbeat {
            inner.leader.set(false);
        }
        let mut pending = Pending::new(playback);
        self.together_set_clock(pending);
        // It was sent this long ago: the sender's trip to the server, plus
        // ours from it.
        let latency = if latency.is_finite() { latency.clamp(0.0, 2.0) } else { 0.0 };
        pending.received = Duration::try_from_secs_f64(latency + inner.half_rtt.get())
            .ok()
            .and_then(|delay| Instant::now().checked_sub(delay))
            .unwrap_or(pending.received);
        let was_paused = self.player.state.peek(|s| s.paused);
        let paused = pending.playback.paused;
        self.together_apply_state(pending);
        if !heartbeat && by != MemberId::ROOM && was_paused != paused {
            self.notify(format!("{from} {}", if paused { "paused" } else { "resumed" }));
        }
    }

    /// Everyone waits while someone's player has no data.
    fn together_buffering(&self, id: MemberId, name: String, on: bool) {
        let together = &self.together;
        together.state.write(|s| {
            s.waiting.retain(|(other, _)| *other != id);
            if on {
                s.waiting.push((id, name));
            }
        });
        let anyone = together.state.peek(|s| !s.waiting.is_empty());
        let (paused, playing) = self.player.state.peek(|s| (s.paused, s.status == Status::Playing));
        if anyone && playing && !paused {
            together.inner.auto_paused.set(true);
            together.quietly(|| self.toggle_pause());
        } else if !anyone && together.inner.auto_paused.replace(false) {
            self.together_resume_after_wait();
        }
    }

    fn together_welcome(&self, welcome: Welcome) {
        let Welcome { room, you: me, token, role, members, media, state, chat, host_online, protected } = welcome;
        let together = &self.together;
        let rejoined = together.state.peek(|s| s.link == Link::Reconnecting);
        let password = {
            let mut ticket = together.inner.ticket.borrow_mut();
            ticket.room.clone_from(&room);
            ticket.token = token;
            if protected { ticket.password.clone() } else { Secret::default() }
        };
        let cleared_at = together.inner.chat_cleared_at.get();
        together.inner.retries.set(0);
        // History, not news: no floating bubbles.
        let long_ago = Instant::now().checked_sub(Duration::from_secs(3600));
        let chat: Vec<ChatLine> = chat
            .into_iter()
            .filter_map(|line| ChatLine::new(line, me))
            .filter(|line| line.at >= cleared_at)
            .map(|line| ChatLine { received: long_ago.unwrap_or(line.received), ..line })
            .collect();
        let voice = together.state.peek(|s| s.voice.clone());
        together.state.write(|s| {
            s.link = Link::Connected;
            s.room.clone_from(&room);
            s.me = me;
            s.role = role;
            s.members = members;
            s.host_online = host_online;
            s.protected = protected;
            s.password = password;
            s.chat = chat;
            s.waiting.clear();
            s.clock = None;
        });

        if voice.joined {
            // Back in the room after a dropped connection: back in voice too.
            together.send(&ClientMessage::VoiceJoin);
            together.send(&ClientMessage::VoiceState { muted: Some(voice.muted), deafened: Some(voice.deafened) });
        }

        let state = state.map(Pending::new);
        if let Some(state) = state {
            self.together_set_clock(state);
        }
        let Some(media) = media else {
            // A new room, or nobody has picked anything yet: share what is
            // playing here.
            self.together_remember_media(None);
            together.inner.leader.set(role.controls());
            if role.controls() && self.player.state.peek(|s| s.status == Status::Playing) {
                self.together_share_current();
            }
            if !rejoined {
                self.notify(format!("Room {room} is open. Share the code to watch together."));
            }
            return;
        };
        together.inner.leader.set(false);
        // After a reconnect with the same video still open, only catch up.
        let same = rejoined
            && SharedMedia::from_wire(&media).is_ok_and(|shared| {
                self.player.current_media().is_some_and(|(stream, _, _)| stream == shared.stream)
            });
        self.notify(if rejoined {
            "Reconnected to the room".to_owned()
        } else {
            format!("Joined room {room} as {}", role_label(role).to_lowercase())
        });
        if same {
            self.together_remember_media(Some(&media));
        } else {
            self.together_play_media(&media);
        }
        if let Some(state) = state {
            self.together_apply_state(state);
        }
    }

    fn together_members(&self, list: Vec<Member>, host_online: bool) {
        let together = &self.together;
        let (before, me) = together.state.peek(|s| (s.role, s.me));
        let mine = list.iter().find(|m| m.id == me).cloned();
        let role = mine.as_ref().map_or(before, |m| m.role);
        let first_cohost = list.iter().find(|m| m.role == Role::Cohost).map(|m| m.id);
        together.state.write(|s| {
            // Someone who left is no longer holding anyone up.
            s.waiting.retain(|(id, _)| list.iter().any(|m| m.id == *id));
            s.members = list;
            s.host_online = host_online;
            s.role = role;
        });
        if let Some(mine) = mine
            && let Some(session) = together.voice()
        {
            let (muted, deafened) = together.state.peek(|s| (s.voice.muted, s.voice.deafened));
            session.set_muted(muted || mine.mod_muted);
            session.set_deafened(deafened || mine.mod_deafened);
        }
        if role != before {
            self.notify(match role {
                Role::Host => "You are now the host",
                Role::Cohost => "You are now a co-host: you can control playback",
                Role::Viewer => "You are now a viewer",
            });
        }
        if !role.controls() {
            together.inner.leader.set(false);
        } else if !host_online && first_cohost == Some(me) {
            // The host is away: the first co-host keeps everyone in step.
            together.inner.leader.set(true);
        }
        if together.state.peek(|s| s.waiting.is_empty()) && together.inner.auto_paused.replace(false) {
            self.together_resume_after_wait();
        }
    }

    fn together_resume_after_wait(&self) {
        if self.player.state.peek(|s| s.paused && s.status == Status::Playing) {
            self.together.quietly(|| self.toggle_pause());
        }
    }

    fn together_play_media(&self, media: &Media) {
        self.together_remember_media(Some(media));
        let shared = match SharedMedia::from_wire(media) {
            Ok(shared) => shared,
            Err(error) => {
                tracing::warn!(%error, "Could not read the room's video");
                self.notify("Could not open the room's video");
                return;
            }
        };
        self.together.inner.pending.set(None);
        self.together.quietly(|| self.play_with(&shared.stream, shared.meta, shared.video));
    }

    fn together_remember_media(&self, media: Option<&Media>) {
        *self.together.inner.media.borrow_mut() = media.cloned();
        let now = media.and_then(|media| SharedMedia::from_wire(media).ok()).map(|shared| shared.now_playing());
        self.together.state.write(|s| s.now_playing = now);
    }

    /// Opens the room's current video again (after leaving the player).
    pub fn together_watch(&self) {
        let media = self.together.inner.media.borrow().clone();
        match media {
            Some(media) => self.together_play_media(&media),
            None => self.notify("Nothing is playing in the room yet"),
        }
    }

    /// Applies the room's playback state now, or once the stream is open.
    fn together_apply_state(&self, state: Pending) {
        let ready = self.player.state.peek(|s| s.status == Status::Playing);
        if !ready {
            self.together.inner.pending.set(Some(state));
            return;
        }
        let (paused, speed) = self.player.state.peek(|s| (s.paused, s.speed));
        let target = state.position_now();
        let state = state.playback;
        let local = self.player.precise_position().unwrap_or_else(|| self.player.position.get_untracked());
        let drift = target - local;
        self.together.quietly(|| {
            if (state.speed - speed).abs() > 0.01 {
                self.set_speed(state.speed);
            }
            if state.paused {
                if drift.abs() > PAUSED_DRIFT {
                    self.seek_to(target);
                }
            } else if drift.abs() > SLEW_LIMIT {
                self.seek_to(target);
            } else if drift.abs() > SYNC_DRIFT {
                self.player.nudge(drift);
            } else {
                // Close enough: stop any correction still running.
                self.player.nudge(0.0);
            }
            // Someone buffering keeps this player paused; it resumes with them.
            let held = self.together.inner.auto_paused.get();
            if state.paused != paused && !(held && !state.paused) {
                self.toggle_pause();
            }
        });
    }

    // ------------------------------------------------------ room actions

    pub fn together_chat(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() || !self.together.connected() {
            return;
        }
        self.together.send(&ClientMessage::Chat { text: text.to_owned() });
    }

    /// Changes the text of one of our own chat lines.
    pub fn together_edit_chat(&self, mid: LineId, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.together.send(&ClientMessage::ChatEdit { mid, text: text.to_owned() });
        }
    }

    /// Deletes a chat line (our own; anyone's for the host and co-hosts).
    pub fn together_delete_chat(&self, mid: LineId) {
        self.together.send(&ClientMessage::ChatDelete { mid });
    }

    // ------------------------------------------------------------ voice

    pub fn together_voice_join(&self) {
        if !self.together.connected() || self.together.state.peek(|s| s.voice.joined) {
            return;
        }
        // The answer calls `together_start_voice`.
        #[cfg(target_os = "android")]
        crate::player::native::ask_to_record();
        #[cfg(not(target_os = "android"))]
        self.together_start_voice();
    }

    /// Joins voice; without a usable microphone only to listen.
    pub fn together_start_voice(&self) {
        let together = &self.together;
        if !together.connected() || together.state.peek(|s| s.voice.joined) {
            return;
        }
        let net = together.inner.tx.clone();
        let outbox: crate::voice::Outbox = Box::new(move |frame| {
            if let Some(tx) = net.hold().as_ref() {
                let _ = tx.send(Out::Binary(frame));
            }
        });
        let (muted, deafened) = together
            .state
            .peek(|s| s.members.iter().find(|m| m.id == s.me).map(|m| (m.mod_muted, m.mod_deafened)))
            .unwrap_or_default();
        let settings = self.profile.peek(|p| p.settings.voice);
        let session = std::sync::Arc::new(crate::voice::Voice::start(outbox, muted, deafened, settings));
        *together.inner.voice.hold() = Some(session);
        together.state.write(|s| {
            s.voice = VoiceState { joined: true, ..VoiceState::default() };
        });
        together.send(&ClientMessage::VoiceJoin);
        self.together_voice_tick();
    }

    /// Voice preferences changed: the running session picks them up.
    pub fn together_voice_settings(&self, settings: crate::voice_processing::VoiceSettings) {
        self.update_settings(|s| s.voice = settings);
        if let Some(session) = self.together.inner.voice.hold().as_ref() {
            session.set_settings(settings);
        }
    }

    pub fn together_voice_leave(&self) {
        if self.together.state.peek(|s| s.voice.joined) {
            self.together.send(&ClientMessage::VoiceLeave);
        }
        self.together_stop_voice();
    }

    fn together_stop_voice(&self) {
        if let Some(session) = self.together.inner.voice.hold().take() {
            session.stop();
        }
        if self.together.state.peek(|s| s.voice != VoiceState::default()) {
            self.together.state.write(|s| s.voice = VoiceState::default());
        }
    }

    /// Our own moderation, as the members list says.
    fn together_moderation(&self) -> (bool, bool) {
        self.together
            .state
            .peek(|s| s.members.iter().find(|m| m.id == s.me).map(|m| (m.mod_muted, m.mod_deafened)))
            .unwrap_or_default()
    }

    pub fn together_toggle_mute(&self) {
        let (mod_muted, mod_deafened) = self.together_moderation();
        let (muted, deafened) = self.together.state.peek(|s| (s.voice.muted, s.voice.deafened));
        if muted && (mod_muted || mod_deafened) {
            self.notify("The host muted you for this room");
            return;
        }
        // Unmuting also undeafens: you can't talk without hearing.
        let (muted, deafened) = if muted { (false, false) } else { (true, deafened) };
        self.together_set_voice(muted, deafened);
    }

    pub fn together_toggle_deafen(&self) {
        let (_, mod_deafened) = self.together_moderation();
        let deafened = self.together.state.peek(|s| s.voice.deafened);
        if deafened && mod_deafened {
            self.notify("The host deafened you for this room");
            return;
        }
        // Deafening also mutes, as in most voice apps.
        if deafened { self.together_set_voice(false, false) } else { self.together_set_voice(true, true) }
    }

    fn together_set_voice(&self, muted: bool, deafened: bool) {
        let together = &self.together;
        let (mod_muted, mod_deafened) = self.together_moderation();
        if let Some(session) = together.inner.voice.hold().as_ref() {
            session.set_muted(muted || mod_muted);
            session.set_deafened(deafened || mod_deafened);
        }
        together.state.write(|s| {
            s.voice.muted = muted;
            s.voice.deafened = deafened;
        });
        together.send(&ClientMessage::VoiceState { muted: Some(muted), deafened: Some(deafened) });
    }

    /// Host and co-hosts: mutes or deafens someone (or lifts it).
    pub fn together_moderate(&self, id: MemberId, muted: Option<bool>, deafened: Option<bool>) {
        self.together.send(&ClientMessage::VoiceMod { id, muted, deafened });
    }

    /// While in voice: who is talking, five times a second.
    fn together_voice_tick(&self) {
        let Some(session) = self.together.voice() else { return };
        let mut speaking = session.speaking();
        speaking.sort_unstable();
        let (talking, problem) = (session.talking(), session.problem());
        let changed = self.together.state.peek(|s| {
            s.voice.speaking != speaking || s.voice.talking != talking || s.voice.problem != problem
        });
        if changed {
            self.together.state.write(|s| {
                s.voice.speaking = speaking;
                s.voice.talking = talking;
                s.voice.problem = problem;
            });
        }
        crate::state::spawn(async { tokio::time::sleep(Duration::from_millis(200)).await }, |app, ()| {
            app.together_voice_tick()
        });
    }

    /// Empties this app's copy of the chat; others keep theirs.
    pub fn together_clear_chat_here(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.together.inner.chat_cleared_at.set(now);
        self.together.state.write(|s| {
            s.chat.clear();
            s.unread = 0;
        });
    }

    /// Host and co-hosts: empties the chat for everyone in the room.
    pub fn together_clear_chat_everywhere(&self) {
        if self.together.state.peek(|s| s.role.controls()) {
            self.together.send(&ClientMessage::ClearChat);
        }
    }

    pub fn together_set_role(&self, id: MemberId, role: Role) {
        self.together.send(&ClientMessage::Role { id, role });
    }

    pub fn together_kick(&self, id: MemberId) {
        self.together.send(&ClientMessage::Kick { id });
    }

    pub fn together_mark_read(&self) {
        if self.together.state.peek(|s| s.unread > 0) {
            self.together.state.write(|s| s.unread = 0);
        }
    }

    // ------------------------------------------------- hooks from the player

    /// Viewers in a room follow the host: their own play / pause / seek /
    /// speed / stream changes are refused. True when refused.
    pub(crate) fn together_blocks_control(&self) -> bool {
        let together = &self.together;
        if together.inner.quiet.get() {
            return false;
        }
        let blocked = together.state.peek(|s| s.link == Link::Connected && !s.role.controls());
        if blocked {
            self.notify("Only the host and co-hosts can control playback in this room");
        }
        blocked
    }

    /// A stream was picked here.
    pub(crate) fn together_local_media(&self, stream: &Stream, meta: Option<&Meta>, video: Option<&Video>) {
        let together = &self.together;
        if !together.connected() || together.inner.quiet.get() {
            return;
        }
        together.inner.leader.set(true);
        together.inner.pending.set(None);
        let shared = SharedMedia { stream: stream.clone(), meta: meta.cloned(), video: video.cloned() };
        match shared.to_wire() {
            Ok(media) => {
                self.together_remember_media(Some(&media));
                together.send(&ClientMessage::Media { media });
            }
            Err(error) => {
                tracing::error!(%error, "Could not encode the video for the room");
                self.notify("Could not share this video with the room");
            }
        }
    }

    fn together_share_current(&self) {
        if let Some((stream, meta, video)) = self.player.current_media() {
            self.together_local_media(&stream, meta.as_ref(), video.as_ref());
            self.together_send_state(false);
        }
    }

    /// Play, pause, seek or speed changed here.
    pub(crate) fn together_local_change(&self) {
        let together = &self.together;
        if !together.connected() || together.inner.quiet.get() {
            return;
        }
        if !together.state.peek(|s| s.role.controls()) {
            return;
        }
        together.inner.leader.set(true);
        // A deliberate play overrides waiting for others.
        together.inner.auto_paused.set(false);
        self.together_send_state(false);
    }

    fn together_send_state(&self, heartbeat: bool) {
        let (paused, speed, duration) = self.player.state.peek(|s| (s.paused, s.speed, s.duration));
        let position = self.player.precise_position().unwrap_or_else(|| self.player.position.get_untracked());
        self.together.inner.last_beat.set(Instant::now());
        let playback = Playback { position, paused, speed, duration: Some(duration) }.sanitized();
        self.together_set_clock(Pending::new(playback));
        self.together.send(&ClientMessage::State {
            playback,
            heartbeat,
            latency: self.together.inner.half_rtt.get(),
        });
    }

    /// Remembers the room's playback position (for the room page).
    fn together_set_clock(&self, state: Pending) {
        let Pending { playback: state, received } = state;
        let duration = state.duration;
        let changed = self.together.state.peek(|s| match &s.clock {
            Some(old) => old.paused != state.paused || (old.now() - state.position).abs() > 1.5 || duration.is_some() != old.duration.is_some(),
            None => true,
        });
        let clock = RoomClock {
            position: state.position,
            paused: state.paused,
            speed: state.speed,
            duration: duration.or_else(|| self.together.state.peek(|s| s.clock.and_then(|c| c.duration))),
            at: received,
        };
        // Heartbeats only move the clock along: no rebuild for those.
        if changed {
            self.together.state.write(|s| s.clock = Some(clock));
        } else {
            self.together.state.write_silent(|s| s.clock = Some(clock));
        }
    }

    /// The player opened the stream and knows its length.
    pub(crate) fn together_player_ready(&self) {
        let together = self.together.clone();
        if !together.connected() {
            return;
        }
        if let Some(pending) = together.inner.pending.take() {
            self.together_apply_state(pending);
        } else if together.inner.leader.get() {
            self.together_send_state(false);
        }
    }

    /// Every player clock tick.
    pub(crate) fn together_tick(&self, stalled: bool) {
        let together = &self.together;
        if !together.connected() {
            return;
        }
        if together.inner.was_stalled.replace(stalled) != stalled {
            together.send(&ClientMessage::Buffering { on: stalled });
        }
        // Latency probe, one in flight at a time (a lost one expires).
        let probe_due = match together.inner.ping_sent.get() {
            Some(sent) => sent.elapsed() > BEAT * 5,
            None => together.inner.last_probe.get().elapsed() >= BEAT,
        };
        if probe_due {
            together.inner.last_probe.set(Instant::now());
            together.inner.ping_sent.set(Some(Instant::now()));
            together.send(&ClientMessage::Ping);
        }
        let playing = self.player.state.peek(|s| s.status == Status::Playing);
        if together.inner.leader.get()
            && together.state.peek(|s| s.role.controls())
            && playing
            && !stalled
            && together.inner.last_beat.get().elapsed() >= BEAT
        {
            self.together_send_state(true);
        }
    }

    /// Names of the viewers holding playback up, for the buffering card.
    pub fn together_waiting_for(&self) -> Vec<String> {
        self.together.state.peek(|s| s.waiting.iter().map(|(_, n)| n.clone()).collect())
    }
}

impl ChatLine {
    fn new(line: HistoryLine, me: MemberId) -> Option<Self> {
        match line {
            HistoryLine::Chat(chat) => Some(Self {
                // History says whose lines are ours (our id changes on
                // reconnect).
                mine: chat.mine || chat.id == me,
                from: Some(chat.from),
                role: chat.role,
                text: chat.text,
                at: chat.at,
                received: Instant::now(),
                mid: chat.mid,
                edited: chat.edited,
            }),
            HistoryLine::Notice(notice) => Some(Self {
                from: None,
                role: Role::default(),
                text: notice.text,
                at: notice.at,
                received: Instant::now(),
                mine: false,
                mid: notice.mid,
                edited: false,
            }),
            HistoryLine::Unknown => None,
        }
    }
}

/// Opens the WebSocket; `wss://` checks the certificate against the usual
/// public authorities.
async fn connect(
    url: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    ConnectError,
> {
    use std::sync::Arc;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let config = Arc::new(config);
    // A host that scales to zero answers 502/503 while the server wakes up:
    // keep knocking for a while.
    let mut attempt = 0;
    loop {
        let connector = tokio_tungstenite::Connector::Rustls(config.clone());
        match tokio_tungstenite::connect_async_tls_with_config(url, None, true, Some(connector)).await {
            Ok((socket, _)) => return Ok(socket),
            Err(tungstenite::Error::Http(response))
                if matches!(response.status().as_u16(), 502..=504) && attempt < WAKE_RETRIES =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(error) => return Err(Box::new(error).into()),
        }
    }
}

/// Retries (2 s apart) while the server is starting up.
const WAKE_RETRIES: u32 = 15;
