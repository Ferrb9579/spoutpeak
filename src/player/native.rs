//! Playback on Android: Media3 plays in the Kotlin half (`android/Player.kt`)
//! and this side tells it what to do. [`Engine`] stands in for the desktop's
//! `engine::Engine`, so everything around it is shared. Both halves exchange
//! small JSON messages.

use super::engine::{Event, MediaInfo, OpenRequest, PlaybackError, Track};
use super::{Menu, Status, SubChoice};
use crate::state::{App, ui};
use crate::store::{HdrMode, ScreenFit, SubtitleEdge};
use crate::util::Hold;
use incular::prelude::ImageHandle;
use jni::errors::LogErrorAndDefault;
use jni::objects::{JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::Global;
use jni::{Env, EnvUnowned, JavaVM, NativeMethod, jni_sig, jni_str};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// The view that shows the picture, by its Kotlin factory's name.
pub const VIEW: &str = "io.github.ferrb9579.spoutpeak.PlayerViewFactory";

// ------------------------------------------------------------- the bridge

/// Sends a command to the Kotlin half.
fn command(message: &Value) {
    if let Err(error) = call(&message.to_string()) {
        tracing::error!(%error, "Could not reach the Android player");
    }
}

fn call(message: &str) -> jni::errors::Result<()> {
    static PLAYER: OnceLock<Global<JClass<'static>>> = OnceLock::new();
    let android = ndk_context::android_context();
    // SAFETY: Incular's shell published the process's JavaVM before `main`.
    let vm = unsafe { JavaVM::from_raw(android.vm().cast()) };
    vm.attach_current_thread(|env| {
        let raw: jni::sys::jobject = android.context().cast();
        // SAFETY: `ndk-context` holds a global reference to the application
        // context for the life of the process; the cast only borrows it.
        let context = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
        if PLAYER.get().is_none() {
            let class = connect(env, &context)?;
            let _ = PLAYER.set(class);
        }
        let Some(class) = PLAYER.get() else { return Ok(()) };
        let text = env.new_string(message)?;
        env.call_static_method(
            class,
            jni_str!("command"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
            &[JValue::Object(&context), JValue::Object(&text)],
        )?;
        Ok(())
    })
}

/// Finds the Kotlin half and gives it the way back. Threads that Java did
/// not start only find system classes, so the app's own loader is asked.
fn connect(env: &mut Env<'_>, context: &JObject<'_>) -> jni::errors::Result<Global<JClass<'static>>> {
    let loader = env
        .call_method(context, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?
        .l()?;
    let loader = env.cast_local::<JClassLoader>(loader)?;
    let name = env.new_string("io.github.ferrb9579.spoutpeak.Player")?;
    let class = JClass::for_name_with_loader(env, name, true, &loader)?;
    // SAFETY: `native_event` has the parameters of a static native method
    // that takes a String and returns nothing, as `nativeEvent` is declared.
    unsafe {
        let method = NativeMethod::from_raw_parts(
            jni_str!("nativeEvent"),
            jni_str!("(Ljava/lang/String;)V"),
            native_event as *mut std::ffi::c_void,
        );
        env.register_native_methods(&class, &[method])?;
    }
    env.new_global_ref(class)
}

extern "system" fn native_event<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    message: JString<'local>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        receive(&message.try_to_string(env)?);
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[derive(Deserialize)]
struct Message {
    session: u64,
    generation: u64,
    #[serde(flatten)]
    news: News,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
enum News {
    #[serde(rename_all = "camelCase")]
    Info {
        duration: f64,
        live: bool,
        has_video: bool,
        width: u32,
        height: u32,
        audio: Vec<NativeTrack>,
        subtitles: Vec<NativeTrack>,
    },
    Position { seconds: f64, stalled: bool, playing: bool },
    /// The system stopped the video: a call, unplugged headphones, or the app
    /// went to the background.
    Paused,
    Ended,
    Error { reason: String },
    /// The answer to `ask_to_record`.
    Microphone { allowed: bool },
    /// A control was used.
    Act { action: String, seconds: f64 },
}

#[derive(Deserialize)]
struct NativeTrack {
    language: String,
    title: String,
    codec: String,
    supported: bool,
}

fn receive(message: &str) {
    match serde_json::from_str::<Message>(message) {
        Ok(Message { news: News::Act { action, seconds }, .. }) => ui(move |app| act(app, &action, seconds)),
        Ok(Message { news: News::Paused, .. }) => ui(App::paused_by_system),
        Ok(Message { news: News::Microphone { allowed }, .. }) => {
            MAY_RECORD.store(allowed, Ordering::Release);
            ui(move |app| {
                app.together_start_voice();
                if !allowed {
                    app.notify("You can listen, but not talk. To talk, allow the microphone in Android's settings and join again.");
                }
            });
        }
        Ok(message) => {
            let shared = CURRENT.hold().clone();
            if let Some(shared) = shared.filter(|s| s.session == message.session) {
                shared.receive(message);
            }
        }
        Err(error) => tracing::error!(%error, "Unreadable message from the Android player"),
    }
}

/// `seconds` is the volume for that action.
fn act(app: &App, action: &str, seconds: f64) {
    match action {
        "toggle" => app.toggle_pause(),
        "seek" => app.seek_to(seconds),
        "seekBy" => app.seek_by(seconds),
        "back" => app.back(),
        "close" => app.set_player_menu(Menu::None),
        "room" => app.set_player_menu(Menu::Together),
        "peers" => app.set_player_menu(Menu::Peers),
        "picture" => app.set_player_menu(Menu::Picture),
        "volume" => app.set_volume(seconds as f32),
        "mute" => app.toggle_mute(),
        "fullscreen" => app.toggle_fullscreen(),
        "speed" => app.set_player_menu(Menu::Speed),
        "audio" => app.set_player_menu(Menu::Audio),
        "subtitles" => app.set_player_menu(Menu::Subtitles),
        "more" => app.set_player_menu(Menu::More),
        "cancelNext" => app.cancel_up_next(),
        "next" => {
            if let Some(next) = app.player.state.peek(|s| s.next.clone()) {
                app.play_next(next);
            }
        }
        _ => tracing::warn!(action, "Unknown player action"),
    }
}

// ------------------------------------------------------------- microphone

static MAY_RECORD: AtomicBool = AtomicBool::new(false);

/// Whether the user lets the app hear them, as of the last answer.
pub fn may_record() -> bool {
    MAY_RECORD.load(Ordering::Acquire)
}

/// Asks for the microphone, unless it is allowed already; voice chat starts
/// with the answer.
pub fn ask_to_record() {
    command(&json!({"do": "microphone"}));
}

// ------------------------------------------------------------- the engine

struct Clock {
    seconds: f64,
    at: Instant,
    playing: bool,
    speed: f64,
}

struct Shared {
    session: u64,
    generation: AtomicU64,
    clock: Mutex<Clock>,
    preferred_audio: String,
    live: OnceLock<bool>,
    emit: Box<dyn Fn(Event) + Send + Sync>,
}

/// The video that plays now; there is one at a time.
static CURRENT: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

impl Shared {
    fn send(&self, mut message: Value) {
        if let Some(fields) = message.as_object_mut() {
            fields.insert("session".into(), self.session.into());
        }
        command(&message);
    }

    fn receive(&self, message: Message) {
        let generation = message.generation;
        match message.news {
            News::Info { duration, live, has_video, width, height, audio, subtitles } => {
                let _ = self.live.set(live);
                let supported: Vec<bool> = audio.iter().map(|track| track.supported).collect();
                let tracks = |all: Vec<NativeTrack>| {
                    all.into_iter()
                        .enumerate()
                        .map(|(index, track)| Track {
                            language: track.language,
                            title: match (track.supported, track.title.is_empty()) {
                                (true, _) => track.title,
                                (false, true) => "not supported by this phone".into(),
                                (false, false) => format!("{} (not supported by this phone)", track.title),
                            },
                            codec: track.codec,
                            stream_index: index + 1,
                        })
                        .collect()
                };
                let info = MediaInfo {
                    duration, live, has_video, width, height,
                    audio: tracks(audio), subtitles: tracks(subtitles),
                    ..MediaInfo::default()
                };
                // Media3 already chose a track it can play; it only has to
                // change for the preferred language.
                let preferred = info.preferred_audio_index(&self.preferred_audio);
                if supported.get(preferred) == Some(&true) {
                    self.send(json!({"do": "audio", "index": preferred}));
                }
                if !supported.is_empty() && !supported.contains(&true) {
                    ui(|app| app.notify("This phone can't play the sound of this video. Try another source."));
                }
                (self.emit)(Event::Info(info));
            }
            News::Position { seconds, stalled, playing } => {
                if generation != self.generation.load(Ordering::Acquire) {
                    return;
                }
                {
                    let mut clock = self.clock.hold();
                    (clock.seconds, clock.at, clock.playing) = (seconds, Instant::now(), playing);
                }
                (self.emit)(Event::Position { generation, seconds, stalled });
            }
            News::Ended => (self.emit)(Event::Ended { generation }),
            News::Error { reason } => {
                // A failure is no less true after a seek that crossed it.
                let generation = self.generation.load(Ordering::Acquire);
                (self.emit)(Event::Error { generation, error: PlaybackError::Failed { reason } });
            }
            News::Paused | News::Microphone { .. } | News::Act { .. } => {}
        }
    }
}

pub struct Engine {
    shared: Arc<Shared>,
}

impl Engine {
    pub fn open(request: OpenRequest, emit: impl Fn(Event) + Send + Sync + 'static) -> Self {
        static SESSIONS: AtomicU64 = AtomicU64::new(1);
        static ICONS: std::sync::Once = std::sync::Once::new();
        ICONS.call_once(|| {
            if let Ok(icons) = serde_json::from_str::<Value>(crate::theme::icons::SOURCE) {
                command(&json!({"do": "icons", "icons": icons}));
            }
        });
        tracing::info!(source = crate::diagnostics::source_kind(&request.url),
            start = request.start, max_height = request.max_height, "Opening media");
        let shared = Arc::new(Shared {
            session: SESSIONS.fetch_add(1, Ordering::Relaxed),
            generation: AtomicU64::new(0),
            clock: Mutex::new(Clock { seconds: request.start, at: Instant::now(), playing: false, speed: 1.0 }),
            preferred_audio: request.preferred_audio,
            live: OnceLock::new(),
            emit: Box::new(emit),
        });
        *CURRENT.hold() = Some(shared.clone());
        let headers: serde_json::Map<String, Value> =
            request.headers.into_iter().map(|(name, value)| (name, value.into())).collect();
        shared.send(json!({
            "do": "open", "url": request.url, "headers": headers, "start": request.start,
            "maxHeight": request.max_height, "speed": 1.0,
            "volume": request.volume,
        }));
        Self { shared }
    }

    /// The picture goes straight to the screen.
    pub fn take_frame(&self) -> Option<ImageHandle> {
        None
    }

    pub fn position(&self) -> f64 {
        let clock = self.shared.clock.hold();
        // Positions stop coming while the app is in the background.
        let since = clock.at.elapsed().as_secs_f64().min(1.0);
        clock.seconds + if clock.playing { since * clock.speed } else { 0.0 }
    }

    /// Matching speech to subtitles needs the desktop's tools.
    pub(crate) fn audio_sample(&self, _position: f64) -> Option<crate::ai::AudioSample> {
        None
    }

    pub fn is_current_generation(&self, generation: u64) -> bool {
        generation == self.shared.generation.load(Ordering::Acquire)
    }

    pub fn nudge(&self, seconds: f64) {
        self.shared.send(json!({"do": "nudge", "seconds": seconds}));
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.send(json!({"do": "pause", "paused": paused}));
        if !paused && self.shared.live.get() == Some(&true) {
            self.shared.send(json!({"do": "live"}));
        }
    }

    pub fn seek(&self, seconds: f64) {
        let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut clock = self.shared.clock.hold();
            (clock.seconds, clock.at) = (seconds, Instant::now());
        }
        self.shared.send(json!({"do": "seek", "seconds": seconds, "generation": generation}));
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared.send(json!({"do": "volume", "volume": volume}));
    }

    pub fn set_speed(&self, speed: f64) {
        self.shared.clock.hold().speed = speed;
        self.shared.send(json!({"do": "speed", "speed": speed}));
    }

    pub fn set_audio_track(&self, index: usize) {
        self.shared.send(json!({"do": "audio", "index": index}));
    }

    pub fn set_audio_delay(&self, _seconds: f64) {}

    /// Media3 shows the video's own subtitles by itself.
    pub fn set_subtitle_track(&self, index: Option<usize>, revision: u64) {
        let track = index.and_then(|index| i32::try_from(index).ok()).unwrap_or(-1);
        self.shared.send(json!({"do": "subtitle", "index": track}));
        if index.is_some() {
            (self.shared.emit)(Event::SubtitleProgress { revision, until: 0.0, done: true });
        }
    }

    pub fn set_subtitle_loading(&self, _fast: bool) {}

    pub fn load_all_subtitles(&self) {}

    pub fn stop(&self) {
        let mut current = CURRENT.hold();
        if current.as_ref().is_some_and(|c| c.session == self.shared.session) {
            *current = None;
            self.shared.send(json!({"do": "stop"}));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------- the controls

/// Shows a message over the video, which covers the app's own.
pub fn toast(message: &str) {
    command(&json!({"do": "toast", "text": message}));
}

/// Shows a subtitle line of an addon.
pub fn show_line(text: &str) {
    command(&json!({"do": "cue", "text": text}));
}

/// Tells the native controls what to show. Called while the player screen
/// builds, so it follows every state it reads.
pub fn show_overlay(app: &App) {
    thread_local! {
        static LAST: RefCell<Value> = const { RefCell::new(Value::Null) };
    }
    let color = |[r, g, b]: [u8; 3], opacity: f32| {
        u32::from_be_bytes([(opacity.clamp(0.0, 1.0) * 255.0).round() as u8, r, g, b])
    };
    let (room, in_room, has_unread, waiting) = app.together.state.read(|s| {
        let connected = s.link == crate::together::Link::Connected;
        (
            if connected { format!("{} · {}", s.room, s.members.len()) } else { String::new() },
            s.link != crate::together::Link::Off,
            s.unread > 0,
            s.waiting.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>().join(", "),
        )
    });
    let hide_after = app.profile.read(|p| p.settings.controls_hide_seconds).max(2);
    let fullscreen = app.player.fullscreen.get();
    let fit = match app.profile.read(|p| p.settings.screen_fit) {
        ScreenFit::AvoidNotch => "avoid",
        ScreenFit::Whole => "whole",
        ScreenFit::Fill => "fill",
    };
    let avoids_notch = app.profile.read(|p| p.settings.controls_avoid_notch);
    let hdr = match app.profile.read(|p| p.settings.hdr) {
        HdrMode::Off => "off",
        HdrMode::Auto => "auto",
        HdrMode::On => "on",
    };
    let overlay = app.player.state.read(|s| {
        json!({
            "do": "overlay",
            "title": s.title,
            "subtitle": s.subtitle,
            "live": s.live,
            "panel": s.menu != Menu::None,
            "isSpeedChanged": (s.speed - 1.0).abs() > 0.01,
            "isPictureChanged": (s.brightness - 1.0).abs() > 0.01,
            "brightness": s.brightness,
            "volume": if s.muted { 0.0 } else { s.volume },
            "fullscreen": fullscreen,
            "fit": fit,
            "controlsAvoidNotch": avoids_notch,
            "hdr": hdr,
            "loaded": s.torrent.as_ref().map(|t| {
                t.ranges.iter().flat_map(|&(start, end)| [start, end]).collect::<Vec<f32>>()
            }),
            "inRoom": in_room,
            "unread": has_unread,
            "captions": s.sub_choice != SubChoice::Off,
            "hasNext": s.next.is_some(),
            "nextTitle": s.next.as_ref().map(|next| next.label()).unwrap_or_default(),
            "upNext": s.up_next.unwrap_or(0),
            "network": s.torrent.as_ref().map(|t| format!(
                "{} peers · {}", t.peers, crate::util::format_speed(t.download_speed),
            )).unwrap_or_default(),
            "room": room,
            "waitingFor": if waiting.is_empty() || s.status != Status::Playing {
                String::new()
            } else {
                format!("Waiting for {waiting}")
            },
            "hideAfter": hide_after,
            // The desktop's sizes are for a picture about 520 units high.
            "textSize": s.sub_size / 520.0,
            "textColor": color(s.sub_style.text_color, s.sub_style.text_opacity),
            "backColor": color(s.sub_style.background_color, s.sub_style.background_opacity),
            "bold": s.sub_style.bold,
            "edge": match s.sub_style.edge {
                SubtitleEdge::None => "none",
                SubtitleEdge::DropShadow => "shadow",
                SubtitleEdge::Outline => "outline",
                SubtitleEdge::Raised => "raised",
                SubtitleEdge::Depressed => "depressed",
            },
        })
    });
    LAST.with(|last| {
        if *last.borrow() != overlay {
            command(&overlay);
            *last.borrow_mut() = overlay;
        }
    });
}
