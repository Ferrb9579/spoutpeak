//! The rooms: who is in them, what they watch and what they may do.

use crate::util::{RandomError, log, random_text, unix_now};
use spoutpeak_protocol::Secret;
use spoutpeak_protocol::room::{
    Chat, ClientMessage, ErrorCode, Hello, HistoryLine, LineId, Media, Member as MemberView, MemberId, Notice,
    Playback, Role, ServerMessage, Welcome,
};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::mpsc;

const MAX_ROOM_MEMBERS: usize = 32;
const MAX_NAME: usize = 32;
const MAX_PASSWORD: usize = 128;
const MAX_CHAT: usize = 500;
const CHAT_HISTORY: usize = 100;
/// How long an empty room waits for people to come back.
const ROOM_GRACE: Duration = Duration::from_secs(15 * 60);

/// A request the server turns down. The text is shown to the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum Refusal {
    #[error("No room with that code")]
    NoRoom,
    #[error("This room needs a password")]
    PasswordNeeded,
    #[error("Wrong password")]
    WrongPassword,
    #[error("That room is full")]
    Full,
    #[error("Only the host and co-hosts can control playback")]
    ControlPlayback,
    #[error("You can only edit your own messages")]
    EditOthers,
    #[error("Only the host and co-hosts can delete others' messages")]
    DeleteOthers,
    #[error("That message can no longer be edited")]
    LineGone,
    #[error("Only the host and co-hosts can mute or deafen others")]
    Moderate,
    #[error("You can't moderate the host")]
    ModerateHost,
    #[error("Only the host and co-hosts can clear the chat")]
    ClearChat,
    #[error("Only the host can change roles")]
    ChangeRoles,
    #[error("Only the host can remove people")]
    Remove,
    #[error("Sign in to use watch together")]
    SignIn,
    #[error("Accounts are unavailable right now. Try again soon.")]
    AccountsUnavailable,
    #[error("The server has a problem right now. Try again soon.")]
    Unavailable,
}

impl Refusal {
    fn code(self) -> ErrorCode {
        match self {
            Self::NoRoom => ErrorCode::NoRoom,
            Self::PasswordNeeded | Self::WrongPassword => ErrorCode::Password,
            Self::Full => ErrorCode::Full,
            Self::ControlPlayback
            | Self::EditOthers
            | Self::DeleteOthers
            | Self::Moderate
            | Self::ModerateHost
            | Self::ClearChat
            | Self::ChangeRoles
            | Self::Remove => ErrorCode::Forbidden,
            Self::LineGone => ErrorCode::Gone,
            Self::SignIn => ErrorCode::Signin,
            Self::AccountsUnavailable | Self::Unavailable => ErrorCode::Unavailable,
        }
    }
}

impl From<RandomError> for Refusal {
    fn from(error: RandomError) -> Self {
        log!("rooms: {error}");
        Self::Unavailable
    }
}

/// The way to one connected app. Sending to one that has gone does nothing:
/// its connection is about to end by itself.
#[derive(Clone)]
pub struct Outbox {
    /// Messages, already in JSON.
    pub text: mpsc::UnboundedSender<String>,
    /// Audio (binary WebSocket messages).
    pub voice: mpsc::Sender<Vec<u8>>,
}

impl Outbox {
    pub fn send(&self, message: &ServerMessage) {
        if let Some(line) = encode(message) {
            let _ = self.text.send(line);
        }
    }

    pub fn refuse(&self, refusal: Refusal) {
        self.send(&ServerMessage::Error { code: refusal.code(), message: refusal.to_string() });
    }
}

fn encode(message: &ServerMessage) -> Option<String> {
    serde_json::to_string(message).inspect_err(|error| log!("could not encode a message: {error}")).ok()
}

struct Member {
    name: String,
    role: Role,
    token: Secret,
    outbox: Outbox,
    voice: Voice,
}

/// Someone's place in the room's voice chat.
#[derive(Clone, Copy, Default)]
struct Voice {
    joined: bool,
    /// Their own choice.
    muted: bool,
    deafened: bool,
}

/// Set by the host or a co-host; outlasts a reconnect.
#[derive(Clone, Copy, Default, PartialEq)]
struct Moderation {
    muted: bool,
    deafened: bool,
}

/// A chat line and its author's reconnect token, so they can still edit or
/// delete it after reconnecting.
struct StoredLine {
    line: HistoryLine,
    by: Option<Secret>,
}

#[derive(Default)]
struct Room {
    password: Secret,
    members: HashMap<MemberId, Member>,
    /// Reconnect token -> role, for everyone who has been in the room.
    roles: HashMap<Secret, Role>,
    media: Option<Media>,
    /// Last playback state and when it was set.
    state: Option<(Playback, Instant)>,
    chat: VecDeque<StoredLine>,
    /// The last chat line's id.
    last_line: u64,
    /// Reconnect token -> what the host or co-hosts imposed.
    moderation: HashMap<Secret, Moderation>,
    empty_since: Option<Instant>,
}

#[derive(Default)]
pub struct Rooms {
    rooms: HashMap<String, Room>,
    last_id: u64,
}

/// Where a connection joined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Joined {
    pub code: String,
    pub id: MemberId,
}

/// Whether a connection still belongs to its room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Here,
    /// Replaced by a newer connection, or removed.
    Gone,
}

/// The sender of a message, as the room knows them.
struct Sender {
    id: MemberId,
    name: String,
    role: Role,
    token: Secret,
}

impl Room {
    fn host_online(&self) -> bool {
        self.members.values().any(|m| m.role == Role::Host)
    }

    fn moderation_of(&self, member: &Member) -> Moderation {
        self.moderation.get(&member.token).copied().unwrap_or_default()
    }

    /// The host first, then co-hosts, then viewers, each in joining order.
    fn member_list(&self) -> Vec<MemberView> {
        let mut list: Vec<(&MemberId, &Member)> = self.members.iter().collect();
        list.sort_by_key(|(id, m)| (m.role, **id));
        list.into_iter()
            .map(|(id, member)| {
                let moderation = self.moderation_of(member);
                MemberView {
                    id: *id,
                    name: member.name.clone(),
                    role: member.role,
                    in_voice: member.voice.joined,
                    muted: member.voice.muted,
                    deafened: member.voice.deafened,
                    mod_muted: moderation.muted,
                    mod_deafened: moderation.deafened,
                }
            })
            .collect()
    }

    fn broadcast(&self, message: &ServerMessage) {
        self.broadcast_except(None, message);
    }

    fn broadcast_except(&self, except: Option<MemberId>, message: &ServerMessage) {
        let Some(line) = encode(message) else { return };
        for (id, member) in &self.members {
            if Some(*id) != except {
                let _ = member.outbox.text.send(line.clone());
            }
        }
    }

    fn send_members(&self) {
        self.broadcast(&ServerMessage::Members { members: self.member_list(), host_online: self.host_online() });
    }

    /// A system line in the chat.
    fn notice(&mut self, text: String) {
        let notice = Notice { text, at: unix_now(), mid: Some(self.next_line()) };
        self.remember(HistoryLine::Notice(notice.clone()), None);
        self.broadcast(&ServerMessage::Notice(notice));
    }

    fn next_line(&mut self) -> LineId {
        self.last_line += 1;
        LineId(self.last_line)
    }

    fn remember(&mut self, line: HistoryLine, by: Option<Secret>) {
        self.chat.push_back(StoredLine { line, by });
        while self.chat.len() > CHAT_HISTORY {
            self.chat.pop_front();
        }
    }

    /// The history as `token` should get it, its own lines marked.
    fn chat_for(&self, token: &Secret) -> Vec<HistoryLine> {
        self.chat
            .iter()
            .map(|stored| match &stored.line {
                HistoryLine::Chat(chat) => {
                    HistoryLine::Chat(Chat { mine: stored.by.as_ref() == Some(token), ..chat.clone() })
                }
                other => other.clone(),
            })
            .collect()
    }

    /// Relays an audio packet from `from` to everyone else listening.
    fn relay_voice(&self, from: MemberId, packet: &[u8]) {
        let Some(speaker) = self.members.get(&from) else { return };
        let moderation = self.moderation_of(speaker);
        let silenced = speaker.voice.muted || speaker.voice.deafened || moderation.muted || moderation.deafened;
        // Voice frames carry the sender in 32 bits.
        let Ok(sender) = u32::try_from(from.0) else { return };
        if !speaker.voice.joined || silenced {
            return;
        }
        let mut frame = Vec::with_capacity(packet.len() + 4);
        frame.extend_from_slice(&sender.to_le_bytes());
        frame.extend_from_slice(packet);
        for (id, member) in &self.members {
            let deaf = member.voice.deafened || self.moderation_of(member).deafened;
            if *id != from && member.voice.joined && !deaf {
                // Full queue: this listener is behind; drop the packet.
                let _ = member.outbox.voice.try_send(frame.clone());
            }
        }
    }

    /// The stored state with its position moved forward by the time it has
    /// been playing since.
    fn current_state(&self) -> Option<Playback> {
        self.state.map(|(state, at)| state.after(at.elapsed().as_secs_f64()))
    }

    /// Stops playback for everyone where it is now.
    fn pause_all(&mut self, by: &str) {
        let Some(state) = self.current_state().filter(|s| !s.paused) else { return };
        let playback = Playback { paused: true, ..state };
        self.state = Some((playback, Instant::now()));
        self.broadcast(&ServerMessage::State {
            playback,
            heartbeat: false,
            latency: 0.0,
            from: by.to_owned(),
            id: MemberId::ROOM,
        });
    }

    fn set_media(&mut self, sender: Sender, media: Media) -> Result<(), Refusal> {
        sender.require_controls(Refusal::ControlPlayback)?;
        self.media = Some(media.clone());
        // A new video starts from its own beginning.
        self.state = None;
        self.broadcast_except(Some(sender.id), &ServerMessage::Media { media, from: sender.name, id: sender.id });
        Ok(())
    }

    fn set_state(&mut self, sender: Sender, playback: Playback, heartbeat: bool, latency: f64) -> Result<(), Refusal> {
        sender.require_controls(Refusal::ControlPlayback)?;
        let playback = playback.sanitized();
        self.state = Some((playback, Instant::now()));
        self.broadcast_except(
            Some(sender.id),
            &ServerMessage::State { playback, heartbeat, latency, from: sender.name, id: sender.id },
        );
        Ok(())
    }

    fn say(&mut self, sender: Sender, text: &str) {
        let text = clean(text, MAX_CHAT);
        if text.is_empty() {
            return;
        }
        let chat = Chat {
            from: sender.name,
            id: sender.id,
            role: sender.role,
            text,
            at: unix_now(),
            mid: Some(self.next_line()),
            edited: false,
            mine: false,
        };
        self.broadcast(&ServerMessage::Chat(chat.clone()));
        self.remember(HistoryLine::Chat(chat), Some(sender.token));
    }

    fn edit_line(&mut self, sender: &Sender, mid: LineId, text: &str) -> Result<(), Refusal> {
        let text = clean(text, MAX_CHAT);
        // Too old lines are no longer in the history.
        let (chat, by) = self
            .chat
            .iter_mut()
            .find_map(|stored| match &mut stored.line {
                HistoryLine::Chat(chat) if chat.mid == Some(mid) => Some((chat, &stored.by)),
                _ => None,
            })
            .ok_or(Refusal::LineGone)?;
        if text.is_empty() {
            return Ok(());
        }
        if by.as_ref() != Some(&sender.token) {
            return Err(Refusal::EditOthers);
        }
        chat.text.clone_from(&text);
        chat.edited = true;
        self.broadcast(&ServerMessage::ChatEdited { mid, text });
        Ok(())
    }

    fn delete_line(&mut self, sender: &Sender, mid: LineId) -> Result<(), Refusal> {
        // A line already gone here is still announced, in case others kept it.
        if let Some(at) = self.chat.iter().position(|stored| stored.line.mid() == Some(mid)) {
            let own = self.chat.get(at).and_then(|stored| stored.by.as_ref()) == Some(&sender.token);
            if !own && !sender.role.controls() {
                return Err(Refusal::DeleteOthers);
            }
            self.chat.remove(at);
        }
        self.broadcast(&ServerMessage::ChatDeleted { mid });
        Ok(())
    }

    fn clear_chat(&mut self, sender: Sender) -> Result<(), Refusal> {
        sender.require_controls(Refusal::ClearChat)?;
        self.chat.clear();
        self.broadcast(&ServerMessage::ChatCleared { from: sender.name.clone(), id: sender.id });
        self.notice(format!("{} cleared the chat", sender.name));
        Ok(())
    }

    fn change_voice(&mut self, id: MemberId, change: impl FnOnce(&mut Voice)) {
        if let Some(member) = self.members.get_mut(&id) {
            change(&mut member.voice);
        }
        self.send_members();
    }

    fn moderate(
        &mut self,
        sender: &Sender,
        target: MemberId,
        muted: Option<bool>,
        deafened: Option<bool>,
    ) -> Result<(), Refusal> {
        sender.require_controls(Refusal::Moderate)?;
        let Some(member) = self.members.get(&target) else { return Ok(()) };
        if target == sender.id || (member.role == Role::Host && sender.role != Role::Host) {
            return Err(Refusal::ModerateHost);
        }
        let before = self.moderation_of(member);
        let after =
            Moderation { muted: muted.unwrap_or(before.muted), deafened: deafened.unwrap_or(before.deafened) };
        if after == before {
            return Ok(());
        }
        let what = match (after.muted != before.muted, after) {
            (true, Moderation { muted: true, .. }) => "muted",
            (true, _) => "unmuted",
            (false, Moderation { deafened: true, .. }) => "deafened",
            (false, _) => "undeafened",
        };
        let text = format!("{} {what} {}", sender.name, member.name);
        self.moderation.insert(member.token.clone(), after);
        self.notice(text);
        self.send_members();
        Ok(())
    }

    fn set_role(&mut self, sender: &Sender, target: MemberId, wanted: Role) -> Result<(), Refusal> {
        sender.require_host(Refusal::ChangeRoles)?;
        if target == sender.id {
            return Ok(());
        }
        let Some(member) = self.members.get_mut(&target) else { return Ok(()) };
        member.role = wanted;
        let name = member.name.clone();
        self.roles.insert(member.token.clone(), wanted);
        if wanted == Role::Host {
            // Handing over: the old host becomes a co-host.
            if let Some(old) = self.members.get_mut(&sender.id) {
                old.role = Role::Cohost;
                self.roles.insert(old.token.clone(), Role::Cohost);
            }
        }
        self.notice(match wanted {
            Role::Host => format!("{} made {name} the host", sender.name),
            Role::Cohost => format!("{} made {name} a co-host", sender.name),
            Role::Viewer => format!("{name} is now a viewer"),
        });
        self.send_members();
        Ok(())
    }

    fn kick(&mut self, sender: &Sender, target: MemberId) -> Result<(), Refusal> {
        sender.require_host(Refusal::Remove)?;
        if target == sender.id {
            return Ok(());
        }
        if let Some(member) = self.members.remove(&target) {
            // A removed person cannot rejoin with their token.
            self.roles.remove(&member.token);
            member.outbox.send(&ServerMessage::Kicked);
            self.notice(format!("{} was removed by {}", member.name, sender.name));
            self.send_members();
        }
        Ok(())
    }

    fn handle(&mut self, sender: Sender, message: ClientMessage) -> Result<(), Refusal> {
        match message {
            ClientMessage::Media { media } => self.set_media(sender, media)?,
            ClientMessage::State { playback, heartbeat, latency } => {
                self.set_state(sender, playback, heartbeat, latency)?;
            }
            ClientMessage::Buffering { on } => self.broadcast_except(
                Some(sender.id),
                &ServerMessage::Buffering { on, from: sender.name, id: sender.id },
            ),
            ClientMessage::Chat { text } => self.say(sender, &text),
            ClientMessage::ChatEdit { mid, text } => self.edit_line(&sender, mid, &text)?,
            ClientMessage::ChatDelete { mid } => self.delete_line(&sender, mid)?,
            ClientMessage::ClearChat => self.clear_chat(sender)?,
            ClientMessage::Role { id, role } => self.set_role(&sender, id, role)?,
            ClientMessage::Kick { id } => self.kick(&sender, id)?,
            ClientMessage::VoiceJoin => self.change_voice(sender.id, |voice| voice.joined = true),
            ClientMessage::VoiceLeave => self.change_voice(sender.id, |voice| *voice = Voice::default()),
            ClientMessage::VoiceState { muted, deafened } => self.change_voice(sender.id, |voice| {
                voice.muted = muted.unwrap_or(voice.muted);
                voice.deafened = deafened.unwrap_or(voice.deafened);
            }),
            ClientMessage::VoiceMod { id, muted, deafened } => self.moderate(&sender, id, muted, deafened)?,
            // `hello` only counts once, and the socket answers pings.
            ClientMessage::Hello(_) | ClientMessage::Ping | ClientMessage::Unknown => {}
        }
        Ok(())
    }
}

impl Sender {
    fn require_controls(&self, otherwise: Refusal) -> Result<(), Refusal> {
        if self.role.controls() { Ok(()) } else { Err(otherwise) }
    }

    fn require_host(&self, otherwise: Refusal) -> Result<(), Refusal> {
        if self.role == Role::Host { Ok(()) } else { Err(otherwise) }
    }
}

impl Rooms {
    fn unused_code(&self) -> Result<String, RandomError> {
        // No 0/O/1/I: codes get read out loud.
        loop {
            let code = random_text(6, b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789")?;
            if !self.rooms.contains_key(&code) {
                return Ok(code);
            }
        }
    }

    /// Finds the room a `hello` asks for, or makes one: its code, and the
    /// role and reconnect token the person gets there.
    fn admit(&mut self, hello: &Hello) -> Result<(String, Role, Secret), Refusal> {
        let wanted = clean(&hello.room, 12).to_ascii_uppercase();
        if wanted.is_empty() {
            let code = self.unused_code()?;
            let token = new_token()?;
            let password = Secret::new(hello.password.expose().chars().take(MAX_PASSWORD).collect::<String>());
            self.rooms.insert(code.clone(), Room { password, ..Room::default() });
            return Ok((code, Role::Host, token));
        }
        let room = self.rooms.get(&wanted).ok_or(Refusal::NoRoom)?;
        let known = room.roles.get(&hello.token).copied();
        if known.is_none() && !room.password.is_empty() && room.password != hello.password {
            return Err(if hello.password.is_empty() { Refusal::PasswordNeeded } else { Refusal::WrongPassword });
        }
        if room.members.len() >= MAX_ROOM_MEMBERS {
            return Err(Refusal::Full);
        }
        match known {
            Some(role) => Ok((wanted, role, hello.token.clone())),
            None => Ok((wanted, Role::Viewer, new_token()?)),
        }
    }

    /// Lets someone in and tells everyone.
    pub fn join(&mut self, hello: &Hello, outbox: &Outbox) -> Result<Joined, Refusal> {
        let name = clean(&hello.name, MAX_NAME);
        let name = if name.is_empty() { "Guest".to_owned() } else { name };
        let (code, role, token) = self.admit(hello)?;
        self.last_id += 1;
        let id = MemberId(self.last_id);
        let room = self.rooms.get_mut(&code).ok_or(Refusal::NoRoom)?;

        // The same person connected twice (a stale socket): drop the old one.
        let mut returning = false;
        room.members.retain(|_, member| {
            let stale = member.token == token;
            if stale {
                returning = true;
                member.outbox.send(&ServerMessage::Replaced);
            }
            !stale
        });
        room.roles.insert(token.clone(), role);
        room.empty_since = None;
        let member =
            Member { name: name.clone(), role, token: token.clone(), outbox: outbox.clone(), voice: Voice::default() };
        room.members.insert(id, member);
        outbox.send(&ServerMessage::Welcome(Box::new(Welcome {
            room: code.clone(),
            you: id,
            role,
            members: room.member_list(),
            media: room.media.clone(),
            state: room.current_state(),
            chat: room.chat_for(&token),
            host_online: room.host_online(),
            protected: !room.password.is_empty(),
            token,
        })));
        if !returning {
            let used = room.media.is_some() || room.chat.len() > 1;
            room.notice(match role {
                Role::Host if used => format!("{name} (host) is back"),
                Role::Host => format!("{name} created the room"),
                Role::Cohost => format!("{name} (co-host) is back"),
                Role::Viewer => format!("{name} joined"),
            });
        }
        room.send_members();
        Ok(Joined { code, id })
    }

    /// Handles a message from someone in a room.
    pub fn message(&mut self, me: &Joined, message: ClientMessage) -> Presence {
        let Some(room) = self.rooms.get_mut(&me.code) else { return Presence::Gone };
        let Some(member) = room.members.get(&me.id) else { return Presence::Gone };
        let outbox = member.outbox.clone();
        let sender =
            Sender { id: me.id, name: member.name.clone(), role: member.role, token: member.token.clone() };
        if let Err(refusal) = room.handle(sender, message) {
            outbox.refuse(refusal);
        }
        Presence::Here
    }

    pub fn relay_voice(&self, me: &Joined, packet: &[u8]) {
        if let Some(room) = self.rooms.get(&me.code) {
            room.relay_voice(me.id, packet);
        }
    }

    /// A connection ended.
    pub fn leave(&mut self, me: &Joined) {
        let Some(room) = self.rooms.get_mut(&me.code) else { return };
        let Some(member) = room.members.remove(&me.id) else { return };
        if room.members.is_empty() {
            room.empty_since = Some(Instant::now());
            room.pause_all(&member.name);
            return;
        }
        // Whoever was waiting on this viewer can go on.
        room.broadcast(&ServerMessage::Buffering { on: false, from: member.name.clone(), id: me.id });
        if member.role == Role::Host {
            let cohost = room.members.values().find(|m| m.role == Role::Cohost).map(|m| m.name.clone());
            match cohost {
                Some(cohost) => room.notice(format!(
                    "The host {} disconnected. {cohost} (co-host) is in charge until they return.",
                    member.name
                )),
                None => {
                    room.pause_all(&member.name);
                    room.notice(format!("The host {} disconnected. Paused until they reconnect.", member.name));
                }
            }
        } else {
            room.notice(format!("{} left", member.name));
        }
        room.send_members();
    }

    /// Closes the rooms nobody came back to.
    pub fn sweep(&mut self) {
        self.rooms.retain(|code, room| {
            let expired = room.empty_since.is_some_and(|t| t.elapsed() > ROOM_GRACE);
            if expired {
                log!("{code} closed");
            }
            !expired
        });
    }
}

/// A reconnect token: whoever has it gets the role that goes with it.
fn new_token() -> Result<Secret, RandomError> {
    random_text(24, b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789").map(Secret::new)
}

fn clean(value: &str, limit: usize) -> String {
    value.trim().chars().filter(|c| !c.is_control()).take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Person {
        joined: Joined,
        token: Secret,
        text: mpsc::UnboundedReceiver<String>,
        voice: mpsc::Receiver<Vec<u8>>,
    }

    impl Person {
        fn inbox(&mut self) -> Vec<ServerMessage> {
            std::iter::from_fn(|| self.text.try_recv().ok()).map(|line| serde_json::from_str(&line).unwrap()).collect()
        }
    }

    fn connect(rooms: &mut Rooms, hello: &Hello) -> Result<Person, Refusal> {
        let (text, mut text_rx) = mpsc::unbounded_channel();
        let (voice, voice_rx) = mpsc::channel(4);
        let joined = rooms.join(hello, &Outbox { text, voice })?;
        let ServerMessage::Welcome(welcome) = serde_json::from_str(&text_rx.try_recv().unwrap()).unwrap() else {
            panic!("no welcome")
        };
        assert_eq!(welcome.you, joined.id);
        Ok(Person { joined, token: welcome.token, text: text_rx, voice: voice_rx })
    }

    fn hello(name: &str, room: &str) -> Hello {
        Hello { name: name.into(), room: room.into(), ..Hello::default() }
    }

    fn pair(rooms: &mut Rooms) -> (Person, Person) {
        let mut host = connect(rooms, &hello("Ann", "")).unwrap();
        let mut viewer = connect(rooms, &hello("Bob", &host.joined.code)).unwrap();
        host.inbox();
        viewer.inbox();
        (host, viewer)
    }

    fn playing(position: f64, speed: f64) -> ClientMessage {
        let playback = Playback { position, paused: false, speed, duration: None };
        ClientMessage::State { playback, heartbeat: false, latency: 0.0 }
    }

    #[test]
    fn viewers_follow_and_cannot_control() {
        let mut rooms = Rooms::default();
        let (mut host, mut viewer) = pair(&mut rooms);
        rooms.message(&viewer.joined, playing(5.0, 1.0));
        assert_eq!(
            viewer.inbox(),
            [ServerMessage::Error { code: ErrorCode::Forbidden, message: Refusal::ControlPlayback.to_string() }]
        );
        assert!(host.inbox().is_empty());
        rooms.message(&host.joined, playing(5.0, 0.0));
        let inbox = viewer.inbox();
        let [ServerMessage::State { playback, id, .. }] = inbox.as_slice() else { panic!("{inbox:?}") };
        assert_eq!((*id, playback.position), (host.joined.id, 5.0));
        assert_eq!(playback.speed, Playback::MIN_SPEED, "a speed of 0 is not passed on");
        assert!(host.inbox().is_empty(), "the sender doesn't hear themselves");
    }

    #[test]
    fn passwords_guard_the_room_and_tokens_restore_roles() {
        let mut rooms = Rooms::default();
        let host = connect(&mut rooms, &Hello { password: Secret::new("pw"), ..hello("Ann", "") }).unwrap();
        let code = host.joined.code.clone();
        assert_eq!(connect(&mut rooms, &hello("Bob", "NOSUCH")).err(), Some(Refusal::NoRoom));
        assert_eq!(connect(&mut rooms, &hello("Bob", &code)).err(), Some(Refusal::PasswordNeeded));
        let wrong = Hello { password: Secret::new("no"), ..hello("Bob", &code) };
        assert_eq!(connect(&mut rooms, &wrong).err(), Some(Refusal::WrongPassword));
        rooms.leave(&host.joined);
        let back = connect(&mut rooms, &Hello { token: host.token.clone(), ..hello("Ann", &code) }).unwrap();
        assert_eq!(rooms.rooms[&code].members[&back.joined.id].role, Role::Host);
    }

    #[test]
    fn a_second_connection_replaces_the_first() {
        let mut rooms = Rooms::default();
        let (mut host, _viewer) = pair(&mut rooms);
        let again = Hello { token: host.token.clone(), ..hello("Ann", &host.joined.code) };
        connect(&mut rooms, &again).unwrap();
        assert_eq!(host.inbox(), [ServerMessage::Replaced]);
        assert_eq!(rooms.message(&host.joined, ClientMessage::Ping), Presence::Gone);
    }

    #[test]
    fn chat_lines_belong_to_their_author() {
        let mut rooms = Rooms::default();
        let (mut host, mut viewer) = pair(&mut rooms);
        rooms.message(&host.joined, ClientMessage::Chat { text: " hi\n".into() });
        let inbox = viewer.inbox();
        let [ServerMessage::Chat(chat)] = inbox.as_slice() else { panic!("{inbox:?}") };
        assert_eq!((chat.text.as_str(), chat.mine), ("hi", false));
        let mid = chat.mid.unwrap();
        host.inbox();
        rooms.message(&viewer.joined, ClientMessage::ChatEdit { mid, text: "mine".into() });
        rooms.message(&viewer.joined, ClientMessage::ChatDelete { mid });
        assert!(viewer.inbox().iter().all(|m| matches!(m, ServerMessage::Error { code: ErrorCode::Forbidden, .. })));
        rooms.message(&host.joined, ClientMessage::ChatEdit { mid, text: "hello".into() });
        assert_eq!(host.inbox(), [ServerMessage::ChatEdited { mid, text: "hello".into() }]);
        let mine = |token: &Secret| {
            rooms.rooms[&host.joined.code]
                .chat_for(token)
                .into_iter()
                .filter(|line| matches!(line, HistoryLine::Chat(chat) if chat.mine && chat.edited))
                .count()
        };
        assert_eq!((mine(&host.token), mine(&viewer.token)), (1, 0));
        let missing = ClientMessage::ChatEdit { mid: LineId(999), text: "x".into() };
        rooms.message(&host.joined, missing);
        assert!(matches!(host.inbox()[..], [ServerMessage::Error { code: ErrorCode::Gone, .. }]));
    }

    #[test]
    fn handing_over_makes_the_old_host_a_cohost() {
        let mut rooms = Rooms::default();
        let (host, viewer) = pair(&mut rooms);
        rooms.message(&host.joined, ClientMessage::Role { id: viewer.joined.id, role: Role::Host });
        let room = &rooms.rooms[&host.joined.code];
        assert_eq!(room.members[&viewer.joined.id].role, Role::Host);
        assert_eq!(room.members[&host.joined.id].role, Role::Cohost);
    }

    #[test]
    fn a_kicked_person_cannot_return_with_their_token() {
        let mut rooms = Rooms::default();
        let (host, mut viewer) = pair(&mut rooms);
        rooms.message(&host.joined, ClientMessage::Kick { id: viewer.joined.id });
        assert_eq!(viewer.inbox(), [ServerMessage::Kicked]);
        assert!(!rooms.rooms[&host.joined.code].roles.contains_key(&viewer.token));
    }

    #[test]
    fn the_room_pauses_when_the_host_drops() {
        let mut rooms = Rooms::default();
        let (host, mut viewer) = pair(&mut rooms);
        rooms.message(&host.joined, playing(30.0, 1.0));
        viewer.inbox();
        rooms.leave(&host.joined);
        let paused = viewer.inbox().into_iter().find_map(|m| match m {
            ServerMessage::State { playback, id: MemberId::ROOM, .. } => Some(playback),
            _ => None,
        });
        assert!(paused.is_some_and(|p| p.paused && p.position >= 30.0));
    }

    #[test]
    fn voice_reaches_listeners_unless_silenced() {
        let mut rooms = Rooms::default();
        let (mut host, mut viewer) = pair(&mut rooms);
        rooms.message(&host.joined, ClientMessage::VoiceJoin);
        rooms.message(&viewer.joined, ClientMessage::VoiceJoin);
        rooms.relay_voice(&viewer.joined, &[1, 0, 42]);
        let frame = host.voice.try_recv().unwrap();
        let sender = u32::try_from(viewer.joined.id.0).unwrap().to_le_bytes();
        assert_eq!(frame, [&sender[..], &[1, 0, 42]].concat());
        assert!(viewer.voice.try_recv().is_err());
        let mute = ClientMessage::VoiceMod { id: viewer.joined.id, muted: Some(true), deafened: None };
        rooms.message(&host.joined, mute);
        rooms.relay_voice(&viewer.joined, &[2, 0, 42]);
        assert!(host.voice.try_recv().is_err());
    }
}
