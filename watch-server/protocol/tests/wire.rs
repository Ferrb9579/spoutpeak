//! The JSON that apps and servers in use already speak.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use serde_json::{Value, json};
use spoutpeak_protocol::Secret;
use spoutpeak_protocol::room::*;

/// `message` is sent as `wire` and `wire` reads back as `message`.
fn both_ways<T>(message: T, wire: Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(&message).unwrap(), wire);
    assert_eq!(serde_json::from_value::<T>(wire).unwrap(), message);
}

#[test]
fn client_messages_keep_their_wire_format() {
    both_ways(
        ClientMessage::Hello(Hello {
            name: "Ann".into(),
            room: "ABC234".into(),
            password: Secret::new("pw"),
            token: Secret::default(),
            auth: Secret::new("session"),
        }),
        json!({ "t": "hello", "name": "Ann", "room": "ABC234", "password": "pw", "token": "", "auth": "session" }),
    );
    both_ways(
        ClientMessage::State {
            playback: Playback { position: 12.5, paused: false, speed: 1.25, duration: Some(60.0) },
            heartbeat: true,
            latency: 0.05,
        },
        json!({ "t": "state", "position": 12.5, "paused": false, "speed": 1.25, "duration": 60.0, "hb": true, "lat": 0.05 }),
    );
    both_ways(
        ClientMessage::VoiceMod { id: MemberId(4), muted: Some(true), deafened: None },
        json!({ "t": "voice_mod", "id": 4, "muted": true }),
    );
    both_ways(ClientMessage::ChatEdit { mid: LineId(3), text: "hi".into() }, json!({ "t": "chat_edit", "mid": 3, "text": "hi" }));
    both_ways(ClientMessage::Role { id: MemberId(2), role: Role::Cohost }, json!({ "t": "role", "id": 2, "role": "cohost" }));
    both_ways(ClientMessage::ClearChat, json!({ "t": "clear_chat" }));
    both_ways(ClientMessage::Ping, json!({ "t": "ping" }));
}

#[test]
fn a_welcome_from_the_previous_server_reads() {
    let welcome = json!({
        "t": "welcome", "room": "ABC234", "you": 2, "token": "tok", "role": "viewer",
        "members": [{ "id": 1, "name": "Ann", "role": "host", "voice": true, "muted": false,
                      "deafened": false, "mod_muted": true, "mod_deafened": false }],
        "media": null, "state": null,
        "chat": [
            { "t": "notice", "text": "Ann created the room", "at": 10, "mid": 1, "mine": false },
            { "t": "chat", "from": "Ann", "id": 1, "role": "host", "text": "hi", "at": 11, "mid": 2, "mine": true },
            { "t": "poll", "text": "from a newer server" },
        ],
        "host_online": true, "protected": false,
    });
    let ServerMessage::Welcome(welcome) = serde_json::from_value(welcome).unwrap() else { panic!("not a welcome") };
    assert_eq!((welcome.media, welcome.state), (None, None));
    assert!(welcome.members[0].in_voice && welcome.members[0].mod_muted);
    assert!(matches!(&welcome.chat[1], HistoryLine::Chat(line) if line.mine && line.mid == Some(LineId(2))));
    assert_eq!(welcome.chat[2], HistoryLine::Unknown);
}

#[test]
fn relayed_messages_with_extra_fields_read() {
    // The previous server copied the sender's whole message.
    let state = json!({ "t": "state", "position": 3, "paused": true, "speed": 1.0, "duration": 0.0,
                        "hb": false, "lat": 0.02, "from": "Ann", "id": 1, "extra": [1, 2] });
    let ServerMessage::State { playback, id, heartbeat, .. } = serde_json::from_value(state).unwrap() else {
        panic!("not a state")
    };
    assert_eq!((playback.position, id, heartbeat), (3.0, MemberId(1), false));
    // The pause when the host drops carries no latency and the room's id.
    let pause = json!({ "t": "state", "position": 3.5, "paused": true, "speed": 1.0, "hb": false, "from": "Ann", "id": 0 });
    assert!(matches!(serde_json::from_value(pause).unwrap(), ServerMessage::State { id: MemberId::ROOM, .. }));
}

#[test]
fn unknown_types_and_codes_are_not_errors() {
    assert_eq!(serde_json::from_value::<ServerMessage>(json!({ "t": "later", "x": 1 })).unwrap(), ServerMessage::Unknown);
    assert_eq!(serde_json::from_value::<ClientMessage>(json!({ "t": "later", "x": 1 })).unwrap(), ClientMessage::Unknown);
    let refused = json!({ "t": "error", "code": "later", "message": "No" });
    assert_eq!(
        serde_json::from_value::<ServerMessage>(refused).unwrap(),
        ServerMessage::Error { code: ErrorCode::Unknown, message: "No".into() }
    );
}

#[test]
fn hostile_playback_values_are_made_usable() {
    let playback = Playback { position: -5.0, paused: false, speed: 0.0, duration: Some(0.0) }.sanitized();
    assert_eq!(playback, Playback { position: 0.0, paused: false, speed: Playback::MIN_SPEED, duration: None });
    let playback = Playback { position: f64::NAN, paused: true, speed: f64::INFINITY, duration: Some(f64::NAN) }.sanitized();
    assert_eq!(playback, Playback { position: 0.0, paused: true, speed: 1.0, duration: None });
}

#[test]
fn secrets_stay_out_of_debug_output() {
    let hello = Hello { password: Secret::new("hunter2"), ..Hello::default() };
    assert!(!format!("{hello:?}").contains("hunter2"));
}
