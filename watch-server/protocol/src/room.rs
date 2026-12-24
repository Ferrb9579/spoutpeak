//! Room messages: one JSON object per WebSocket text message, its type
//! under `t`. The server's `main.rs` describes who may send what.

use crate::Secret;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Someone in a room, for as long as they stay connected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemberId(pub u64);

impl MemberId {
    /// The room itself: the sender of changes nobody made, such as the
    /// pause when the host drops out.
    pub const ROOM: Self = Self(0);
}

impl fmt::Display for MemberId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A chat line of a room, for editing and deleting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LineId(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Host,
    Cohost,
    #[default]
    Viewer,
}

impl Role {
    /// Hosts and co-hosts control playback and the chat.
    pub fn controls(self) -> bool {
        self != Self::Viewer
    }
}

/// The video a room watches: the app's own description of it, which the
/// server passes on without looking inside.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Media(pub serde_json::Value);

/// Where playback is, at the moment the message was sent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Playback {
    /// Seconds into the video.
    pub position: f64,
    #[serde(default = "yes")]
    pub paused: bool,
    #[serde(default = "normal_speed")]
    pub speed: f64,
    /// Length of the video in seconds, when the sender knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
}

impl Playback {
    /// The range the app's own speed controls stay within.
    pub const MIN_SPEED: f64 = 0.25;
    pub const MAX_SPEED: f64 = 4.0;

    /// The values a player can use, whatever the other side sent: a speed of
    /// zero or a negative position must not reach its arithmetic.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            position: if self.position.is_finite() { self.position.max(0.0) } else { 0.0 },
            paused: self.paused,
            speed: if self.speed.is_finite() {
                self.speed.clamp(Self::MIN_SPEED, Self::MAX_SPEED)
            } else {
                1.0
            },
            duration: self.duration.filter(|d| d.is_finite() && *d > 0.0),
        }
    }

    /// The same playback, `seconds` later.
    #[must_use]
    pub fn after(self, seconds: f64) -> Self {
        if self.paused {
            return self;
        }
        Self { position: self.position + seconds * self.speed, ..self }
    }
}

fn yes() -> bool {
    true
}

fn normal_speed() -> f64 {
    1.0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: MemberId,
    pub name: String,
    #[serde(default)]
    pub role: Role,
    /// In the room's voice chat.
    #[serde(default, rename = "voice")]
    pub in_voice: bool,
    /// Their own mute / deafen.
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
    /// Imposed by the host or a co-host.
    #[serde(default)]
    pub mod_muted: bool,
    #[serde(default)]
    pub mod_deafened: bool,
}

/// A line someone wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub from: String,
    pub id: MemberId,
    #[serde(default)]
    pub role: Role,
    pub text: String,
    /// Unix seconds.
    #[serde(default)]
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<LineId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub edited: bool,
    /// In a `welcome`'s history: the line is the receiver's own (their id
    /// changes when they reconnect).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mine: bool,
}

/// A line of the room itself (joins, role changes, ...).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub text: String,
    /// Unix seconds.
    #[serde(default)]
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<LineId>,
}

/// A line of the chat history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum HistoryLine {
    Chat(Chat),
    Notice(Notice),
    #[serde(other, skip_serializing)]
    Unknown,
}

impl HistoryLine {
    pub fn mid(&self) -> Option<LineId> {
        match self {
            Self::Chat(line) => line.mid,
            Self::Notice(line) => line.mid,
            Self::Unknown => None,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// The first message of a connection. With an empty `room` it creates one,
/// which `password` then protects.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    pub name: String,
    pub room: String,
    pub password: Secret,
    /// From an earlier `welcome`: rejoins with the same role.
    pub token: Secret,
    /// The account's session token, on servers with accounts.
    pub auth: Secret,
}

/// The answer to a `hello` that was let in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    pub room: String,
    pub you: MemberId,
    pub token: Secret,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(default)]
    pub media: Option<Media>,
    #[serde(default)]
    pub state: Option<Playback>,
    #[serde(default)]
    pub chat: Vec<HistoryLine>,
    #[serde(default)]
    pub host_online: bool,
    /// The room has a password.
    #[serde(default)]
    pub protected: bool,
}

/// App to server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello(Hello),
    Media {
        media: Media,
    },
    State {
        #[serde(flatten)]
        playback: Playback,
        /// Sent on a timer, not because someone did something.
        #[serde(default, rename = "hb")]
        heartbeat: bool,
        /// Seconds this message takes to the server.
        #[serde(default, rename = "lat")]
        latency: f64,
    },
    Buffering {
        #[serde(default)]
        on: bool,
    },
    Chat {
        text: String,
    },
    ChatEdit {
        mid: LineId,
        text: String,
    },
    ChatDelete {
        mid: LineId,
    },
    ClearChat,
    Role {
        id: MemberId,
        role: Role,
    },
    Kick {
        id: MemberId,
    },
    VoiceJoin,
    VoiceLeave,
    /// `None` leaves that part as it is, here and in `voice_mod`.
    VoiceState {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        muted: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deafened: Option<bool>,
    },
    VoiceMod {
        id: MemberId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        muted: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deafened: Option<bool>,
    },
    Ping,
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Why the server refused something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NoRoom,
    Password,
    Full,
    Forbidden,
    /// The chat line is no longer in the history.
    Gone,
    Signin,
    Unavailable,
    #[serde(other)]
    Unknown,
}

/// Server to app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome(Box<Welcome>),
    Error {
        code: ErrorCode,
        message: String,
    },
    Kicked,
    /// The same person joined on a newer connection.
    Replaced,
    Pong,
    Members {
        members: Vec<Member>,
        #[serde(default)]
        host_online: bool,
    },
    Chat(Chat),
    Notice(Notice),
    ChatEdited {
        mid: LineId,
        text: String,
    },
    ChatDeleted {
        mid: LineId,
    },
    ChatCleared {
        from: String,
        id: MemberId,
    },
    Media {
        media: Media,
        from: String,
        id: MemberId,
    },
    State {
        #[serde(flatten)]
        playback: Playback,
        #[serde(default, rename = "hb")]
        heartbeat: bool,
        #[serde(default, rename = "lat")]
        latency: f64,
        from: String,
        id: MemberId,
    },
    Buffering {
        #[serde(default)]
        on: bool,
        from: String,
        id: MemberId,
    },
    #[serde(other, skip_serializing)]
    Unknown,
}
