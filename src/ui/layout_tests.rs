//! Draws every screen without a window, filled with long names, at many
//! sizes and text scales, and fails when anything does not fit.
//!
//! `cargo test layout_tests` checks the desktop layout and
//! `cargo test --features phone-layout layout_tests` the phone one.

use crate::account::{Account, AuthMode};
use crate::addons::types::{
    Descriptor, LibraryItem, LibraryState, Manifest, Meta, Playlist, Stream, Subtitle, Trailer, Video, WatchStatus,
};
use crate::downloads::{Download, DownloadStatus};
use crate::state::{AddonsTab, App, CatalogRow, Load, Route, StreamGroup};
use crate::theme::MOBILE;
use crate::player::engine::Track;
use crate::player::{Menu, Status};
use crate::streaming::TorrentStats;
use crate::suggest::Suggestion;
use crate::together::{ChatLine, Link, NowPlaying, RoomClock};
use incular::foundation::FlutterError;
use incular::prelude::*;
use incular::runtime::Runtime;
use spoutpeak_protocol::room::{LineId, Role};
use std::cell::RefCell;
use std::rc::Rc;

const LONG: &str = "The Extraordinarily Long and Winding Title of a Film Nobody Could Ever Fit on One Line";
const WORD: &str = "Donaudampfschifffahrtselektrizitätenhauptbetriebswerk";

/// Width and height to draw at. Heights are generous, because only what is
/// on screen is drawn and checked; the short ones are for the parts that
/// must fit a small window.
fn sizes() -> &'static [(f32, f32)] {
    if MOBILE {
        &[(320.0, 4000.0), (320.0, 568.0), (360.0, 4000.0), (411.0, 4000.0), (640.0, 360.0), (915.0, 4000.0), (915.0, 411.0)]
    } else {
        &[(960.0, 4000.0), (960.0, 620.0), (1320.0, 4000.0), (1320.0, 820.0), (2560.0, 4000.0)]
    }
}

const TEXT_SCALES: [f32; 3] = [1.0, 1.3, 2.0];

fn meta(number: usize) -> Meta {
    let episode = |season: u32, episode: u32| Video {
        id: Some(format!("tt{number}:{season}:{episode}")),
        title: Some(if episode == 1 { WORD.into() } else { LONG.into() }),
        released: Some("2026-12-25T00:00:00Z".into()),
        season: Some(season),
        episode: Some(episode),
        ..Video::default()
    };
    Meta {
        id: Some(format!("tt{number}")),
        kind: if number == 1 { "series" } else { "movie" }.into(),
        name: Some(if number.is_multiple_of(2) { WORD.into() } else { LONG.into() }),
        poster: Some("http://localhost/poster.jpg".into()),
        background: Some("http://localhost/art.jpg".into()),
        description: Some(format!("{LONG}. {WORD}. {LONG}. {LONG}. {LONG}.")),
        release_info: Some("2019-2026".into()),
        imdb_rating: Some("9.9".into()),
        runtime: Some("12 h 188 min".into()),
        genres: ["Documentary", "Science Fiction", "Action & Adventure", "Mystery"].map(str::to_owned).into(),
        cast: vec![LONG.into(); 8],
        trailers: vec![Trailer { source: "abc".into(), ..Trailer::default() }],
        videos: if number == 1 {
            (1..=12).flat_map(|season| [episode(season, 1), episode(season, 128)]).collect()
        } else {
            Vec::new()
        },
        ..Meta::default()
    }
}

fn stream(number: usize) -> Stream {
    Stream {
        name: Some(format!("Torrentio 4k DV | HDR10+ | {WORD}")),
        title: Some(format!("{WORD}.2160p.{number}\n👤 12345 💾 188.77 GB ⚙️ ThePirateBay\nMulti Audio / 🇬🇧 / 🇮🇹")),
        url: Some(format!("http://localhost/{number}")),
        ..Stream::default()
    }
}

fn row(number: usize, items: Load<Vec<Meta>>) -> CatalogRow {
    CatalogRow { key: format!("row{number}"), title: LONG.into(), addon_name: WORD.into(), items, on_board: true }
}

fn addon(number: usize) -> Descriptor {
    let mut addon = Descriptor {
        transport_url: format!("http://localhost/{number}/manifest.json"),
        manifest: Manifest {
            id: format!("addon{number}"),
            version: "10.20.30-beta.4".into(),
            name: if number == 0 { LONG.into() } else { WORD.into() },
            description: Some(format!("{LONG}. {LONG}.")),
            types: ["movie", "series", "anime", "channel", "tv"].map(str::to_owned).into(),
            ..Manifest::default()
        },
        ..Descriptor::default()
    };
    addon.manifest.behavior_hints.configurable = true;
    addon.manifest.behavior_hints.p2p = true;
    addon.manifest.behavior_hints.adult = true;
    addon.flags.protected = number == 2;
    addon
}

fn download(id: u64, status: DownloadStatus) -> Download {
    let mut download: Download = serde_json::from_value(serde_json::json!({
        "id": id, "title": LONG, "source": WORD, "poster": null, "stream": stream(1), "stem": "file",
        "file": null, "received": 123_456_789_012_u64, "total": 987_654_321_098_u64, "status": "Paused",
    }))
    .expect("a download");
    download.status = status;
    download.speed = 123_456_789.0;
    download.swarm = Some(crate::streaming::Swarm { peers: 1234, seeders: 1000, connecting: 999, discovered: 98765, limit: Some(2000) });
    download.encoder = Some("NVIDIA GPU");
    download
}

/// An app full of long names. Nothing it holds is read from or written to
/// the real profile.
fn app() -> App {
    let app = App::with_profile(crate::store::Profile::default());
    let metas: Vec<Meta> = (0..8).map(meta).collect();
    app.profile.write(|p| {
        p.addons = (0..3).map(addon).collect();
        p.settings.recent_searches = vec![LONG.into(), WORD.into(), "dune".into()];
    });
    app.library.write(|library| {
        *library = metas
            .iter()
            .map(|m| {
                let mut state = LibraryState::default();
                (state.time_offset, state.duration) = (50.0, 100.0);
                state.video_id = Some("tt1:1:1".into());
                let item = LibraryItem {
                    id: m.id().into(), name: m.title().into(), kind: m.kind.clone(), state,
                    status: Some(WatchStatus::PlanToWatch), ..LibraryItem::default()
                };
                (item.id.clone(), item)
            })
            .collect();
    });
    app.playlists.write(|all| *all = vec![Playlist { id: "p".into(), name: LONG.into(), items: Vec::new() }]);
    app.board.write(|b| {
        b.featured = metas.iter().map(|m| (m.clone(), LONG.to_owned())).collect();
        b.rows = vec![row(1, Load::Ready(metas.clone())), row(2, Load::Loading)];
    });
    app.search.write(|s| s.rows = vec![row(3, Load::Ready(metas.clone())), row(4, Load::Loading)]);
    app.discover.write(|d| d.items = metas.clone());
    app.downloads.write(|all| {
        *all = [
            DownloadStatus::Preparing, DownloadStatus::Converting, DownloadStatus::Downloading, DownloadStatus::Done,
            DownloadStatus::Failed(LONG.into()), DownloadStatus::Paused, DownloadStatus::Cancelled,
        ]
        .into_iter()
        .zip(1..)
        .map(|(status, id)| download(id, status))
        .collect();
    });
    app
}

fn sign_in(app: &App) {
    app.profile.write(|p| {
        p.account = Some(Account {
            token: spoutpeak_protocol::Secret::default(), id: 1,
            email: format!("{WORD}@example.com"), name: LONG.into(),
        });
    });
}

fn open(app: &App, meta: Meta, episode: bool) {
    let streams = StreamGroup { addon_name: LONG.into(), items: Load::Ready((0..9).map(stream).collect()) };
    let waiting = StreamGroup { addon_name: WORD.into(), items: Load::Loading };
    app.detail.write(|d| {
        d.video = if episode { meta.videos.first().cloned() } else { None };
        if meta.videos.is_empty() {
            d.video = Some(Video { id: meta.id.clone(), title: meta.name.clone(), ..Video::default() });
        }
        d.season = meta.videos.first().and_then(|v| v.season);
        d.meta = Load::Ready(meta);
        d.streams = vec![streams, waiting];
    });
    app.route.set(vec![Route::Board, Route::Detail]);
}

fn enter_room(app: &App) {
    app.together.state.write(|s| {
        s.link = Link::Connected;
        s.room = "WWWWWW".into();
        s.now_playing = Some(NowPlaying { title: LONG.into(), episode: LONG.into(), poster: None, facts: LONG.into() });
        s.clock = Some(RoomClock {
            position: 35_000.0, paused: true, speed: 1.25, duration: Some(36_600.0), at: std::time::Instant::now(),
        });
        s.waiting = vec![(s.me, LONG.into())];
        s.voice.joined = true;
        s.role = Role::Host;
        s.password = spoutpeak_protocol::Secret::new("a rather long room password that someone chose".to_owned());
        s.members = (1..4)
            .map(|n| {
                serde_json::from_value(serde_json::json!({
                    "id": n, "name": if n == 1 { LONG } else { WORD }, "role": "cohost",
                    "voice": true, "muted": true, "deafened": true, "mod_muted": true, "mod_deafened": true,
                }))
                .expect("a member")
            })
            .collect();
        s.chat = [Some(LONG.to_owned()), Some(WORD.to_owned()), None]
            .into_iter()
            .map(|from| ChatLine {
                from, role: s.role, text: format!("{WORD} {LONG}"), at: 1_700_000_000, received: std::time::Instant::now(),
                mine: true, mid: Some(LineId(1)), edited: true,
            })
            .collect();
    });
}

/// The player over a series, with `menu` open.
fn play(app: &App, menu: Menu) {
    app.detail.write(|d| d.meta = Load::Ready(meta(1)));
    app.player.state.write(|s| {
        (s.title, s.subtitle, s.stage) = (LONG.into(), format!("{LONG} {WORD}"), LONG.into());
        (s.duration, s.has_video, s.controls_visible, s.menu) = (36_600.0, true, true, menu);
        s.next = meta(1).videos.get(1).cloned();
        s.up_next = Some(30);
        s.status = Status::Playing;
        s.audio_tracks = (0..6)
            .map(|n| Track { language: "eng".into(), title: LONG.into(), codec: "truehd".into(), stream_index: n })
            .collect();
        s.embedded_subs = s.audio_tracks.clone();
        s.addon_subs = (0..6)
            .map(|n| Subtitle { id: Some(WORD.into()), url: format!("http://localhost/{n}.srt"), lang: Some("eng".into()), ..Subtitle::default() })
            .collect();
        s.torrent = Some(TorrentStats {
            peers: 12_345, connecting: 999, discovered: 98_765, seeders: 10_000, tcp_peers: 5000, utp_peers: 5000,
            proxy_peers: 2345, download_speed: 123_456_789.0, progress: 0.5, ranges: vec![(0.0, 0.5)],
        });
    });
    app.route.set(vec![Route::Board, Route::Detail, Route::Player]);
}

fn show(app: &App, route: Route) {
    app.route.set(if route.is_under_more() { vec![Route::More, route] } else { vec![route] });
}

type Scene = (&'static str, fn(&App));

const SCENES: &[Scene] = &[
    ("home", |_| {}),
    ("discover", |a| show(a, Route::Discover)),
    ("library", |a| show(a, Route::Library)),
    ("library playlist", |a| {
        a.library_view.write(|v| v.playlist = Some("p".into()));
        show(a, Route::Library);
    }),
    ("search history", |a| show(a, Route::Search)),
    ("search results", |a| {
        a.search.write(|s| s.query = LONG.into());
        show(a, Route::Search);
    }),
    ("more", |a| { sign_in(a); show(a, Route::More); }),
    ("downloads", |a| show(a, Route::Downloads)),
    ("addons", |a| show(a, Route::Addons)),
    ("addons installing", |a| {
        a.addons.write(|s| { s.busy = true; s.tab = AddonsTab::Community; s.community = Load::Ready((0..6).map(addon).collect()); });
        show(a, Route::Addons);
    }),
    ("settings", |a| show(a, Route::Settings)),
    ("spotlight picker", |a| { a.spotlight_picker.set(true); }),
    ("sign in", |a| show(a, Route::Account)),
    ("sign up", |a| {
        a.auth.write(|s| s.mode = AuthMode::SignUp);
        show(a, Route::Account);
    }),
    ("account", |a| { sign_in(a); show(a, Route::Account); }),
    ("together signed out", |a| show(a, Route::Together)),
    ("together lobby", |a| { sign_in(a); show(a, Route::Together); }),
    ("together connecting", |a| {
        sign_in(a);
        a.together.state.write(|s| s.link = Link::Connecting);
        show(a, Route::Together);
    }),
    ("together room", |a| { sign_in(a); enter_room(a); show(a, Route::Together); }),
    ("movie", |a| open(a, meta(2), false)),
    ("series", |a| open(a, meta(1), false)),
    ("episode", |a| open(a, meta(1), true)),
    ("status picker", |a| { super::detail::open_picker(false); open(a, meta(2), false); }),
    ("playlist picker", |a| { super::detail::open_picker(true); open(a, meta(2), false); }),
    ("title that failed", |a| {
        open(a, meta(1), false);
        a.detail.write(|d| {
            d.preview = Some(meta(3));
            d.meta = Load::Failed(crate::addons::AddonError::NoDetails { addon: LONG.into() });
        });
    }),
    ("title that loads", |a| {
        open(a, meta(1), false);
        a.detail.write(|d| (d.preview, d.meta) = (Some(meta(3)), Load::Loading));
    }),
    ("search dropdown", |a| {
        a.search_suggestions.set((0..8).map(|n| (n, Suggestion { name: LONG.into(), kind: "series".into(), year: Some("2026".into()) })).collect());
        a.search_menu.set(true);
    }),
    ("message", |a| { a.toast.set(Some(format!("{LONG}. {WORD}. {LONG}"))); }),
];

const PLAYER_SCENES: &[Scene] = &[
    ("player", |a| play(a, Menu::None)),
    ("player audio", |a| play(a, Menu::Audio)),
    ("player subtitles", |a| play(a, Menu::Subtitles)),
    ("player speed", |a| play(a, Menu::Speed)),
    ("player sync", |a| play(a, Menu::Sync)),
    ("player subtitle style", |a| play(a, Menu::SubtitleStyle)),
    ("player picture", |a| play(a, Menu::Picture)),
    ("player picture, whole screen", |a| {
        a.profile.write(|p| p.settings.screen_fit = crate::store::ScreenFit::Whole);
        play(a, Menu::Picture);
    }),
    ("player room", |a| { sign_in(a); enter_room(a); play(a, Menu::Together); }),
    ("player more", |a| play(a, Menu::More)),
    ("player peers", |a| play(a, Menu::Peers)),
    ("player opening", |a| { play(a, Menu::None); a.player.state.write(|s| s.status = Status::Opening); }),
    ("player ended", |a| { play(a, Menu::None); a.player.state.write(|s| s.status = Status::Ended); }),
    ("player error", |a| {
        play(a, Menu::None);
        let error = crate::player::engine::PlaybackError::Failed { reason: LONG.into() };
        a.player.state.write(|s| s.status = Status::Error(error.into()));
    }),
];

/// The two lines of a report that tell which part is meant.
fn brief(report: &str) -> String {
    let line = |start: &str| report.lines().find(|l| l.starts_with(start)).unwrap_or_default().to_owned();
    let found = [line("A Render"), line("The specific")].concat();
    if found.is_empty() { report.to_owned() } else { found }
}

fn edges(left: f32, top: f32, bottom: f32) -> EdgeInsets {
    EdgeInsets::only(left, top, 0.0, bottom)
}

/// Draws `scene`, over an on-screen keyboard this tall, and returns what did
/// not fit.
fn problems(scene: Scene, (width, height): (f32, f32), text_scale: f32, keyboard: f32) -> Vec<String> {
    let app = app();
    scene.1(&app);
    crate::state::install_app(app.clone());
    let found = Rc::new(RefCell::new(Vec::new()));
    let sink = found.clone();
    FlutterError::with_error_handler(
        move |details| sink.borrow_mut().push(brief(&details.to_string())),
        || {
            let size = Size::new(width, height);
            // The camera is at the side when the phone is.
            let notch: (f32, f32) = if width > height { (48.0, 24.0) } else { (0.0, 48.0) };
            let root = app.clone();
            let mut runtime = Runtime::new(Builder::new(move |_| super::root(&root)).into()).expect("a runtime");
            runtime.set_environment(RuntimeEnvironment {
                viewport: size,
                text_scale,
                view_insets: edges(0.0, 0.0, keyboard),
                view_padding: if MOBILE { edges(notch.0, notch.1, 24.0) } else { edges(0.0, 0.0, 0.0) },
                safe_insets: if MOBILE { edges(notch.0, notch.1, (24.0 - keyboard).max(0.0)) } else { edges(0.0, 0.0, 0.0) },
                ..RuntimeEnvironment::default()
            });
            for _ in 0..3 {
                runtime.run_frame(Constraints::tight(size)).expect("a frame");
            }
            // An empty page would fit everywhere.
            let drawn = runtime.tree().semantics().iter().filter(|(_, node)| node.label.is_some()).count();
            // A phone's native player draws its own controls.
            let least = if MOBILE && scene.0.starts_with("player") { 0 } else { 5 };
            assert!(drawn >= least, "{} at {width}x{height} drew only {drawn} labels", scene.0);
        },
    );
    found.take()
}

#[test]
fn every_screen_fits_at_every_size() {
    let mut failures = Vec::new();
    // The share of the height an on-screen keyboard takes.
    let keyboards: &[f32] = if MOBILE { &[0.0, 0.5] } else { &[0.0] };
    for scene in SCENES.iter().chain(PLAYER_SCENES) {
        for &size in sizes() {
            for text_scale in TEXT_SCALES {
                for &keyboard in keyboards {
                    let found = problems(*scene, size, text_scale, size.1.min(900.0) * keyboard);
                    if !found.is_empty() {
                        let typing = if keyboard > 0.0 { " typing" } else { "" };
                        failures.push(format!(
                            "{}{typing} at {}x{}, text x{text_scale}: {}",
                            scene.0, size.0, size.1, found.join(" | "),
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} layouts do not fit:\n{}", failures.len(), failures.join("\n"));
}
