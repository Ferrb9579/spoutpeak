//! The window: navigation shell, routing and global keyboard handling.

mod addons;
mod ambient;
mod artwork;
mod browse;
mod chrome;
mod detail;
mod stream_details;
mod downloads;
mod more;
mod motion;
mod player;
mod search_menu;
pub(crate) use player::hide_tooltips as hide_player_tooltips;
mod together;
mod account;
pub mod tooltip;
mod settings;
mod spotlight;
mod widgets;
#[cfg(test)]
mod layout_tests;

use crate::state::{App, Route};
use crate::theme::*;
use incular::controls::{Button, ButtonStyle, ControlThemeScope, StateColor};
use incular::prelude::*;
use incular::widgets::StackFit;
use std::cell::Cell;
use std::time::Duration;

/// Wraps a screen so it rebuilds on its own when the state it reads changes.
fn island(app: &App, build: fn(&App) -> Widget) -> Widget {
    let app = app.clone();
    Builder::new(move |_| build(&app)).into()
}

const NAV_WIDTH: f32 = 196.0;

fn nav_button(app: &App, label: &str, glyph: Glyph, route: Route, active: bool) -> Widget {
    // The open screen is a lit glass pill, as in a segmented control.
    let background = if active { GLASS_HOVER } else { Color::TRANSPARENT };
    let foreground = if active { TEXT } else { MUTED };
    let app = app.clone();
    let content = row(vec![
        hgap(14.0),
        icon(glyph, 19.0, if active { TEXT } else { MUTED }),
        hgap(13.0),
        Flexible::new(line(
            label,
            14.0,
            if active { FontWeight::W600 } else { FontWeight::W500 },
            foreground,
        ))
        .into(),
        hgap(10.0),
    ]);
    Button::with_child(content)
        .style(ButtonStyle {
            background: Some(background),
            background_states: Some(
                StateColor::new(background).hovered(if active { GLASS_HOVER } else { GLASS }),
            ),
            foreground: Some(foreground),
            border: Some(Border::new(0.0, Color::TRANSPARENT)),
            border_radius: Some(12.0),
            padding: Some(EdgeInsets::ZERO),
            fixed_size: Some(Size::new(NAV_WIDTH, 42.0)),
            alignment: Some(Alignment::CENTER_LEFT),
            overlay_color: Some(Color::TRANSPARENT.into()),
            animation_duration: Some(std::time::Duration::ZERO),
            ..ButtonStyle::default()
        })
        .on_click(move || app.go(route))
        .into()
}

/// Phones replace the sidebar with a bottom bar this tall.
const BOTTOM_BAR_HEIGHT: f32 = 64.0;

/// Sideways, a rail this wide on the left replaces the bottom bar.
const RAIL_WIDTH: f32 = 80.0;

/// Whether a phone is held sideways: wide, but with little height.
pub(crate) fn sideways(context: &incular::widgets::BuildContext<'_>) -> bool {
    let size = MediaQuery::size_of(context);
    MOBILE && size.width > size.height && size.width >= 560.0
}

/// The least height that a page's title, tools and some content fit in.
const MIN_PAGE_HEIGHT: f32 = 280.0;

/// Gives `child` the height there is, or lets it scroll when that is less
/// than it needs.
pub(crate) fn at_least(needed: f32, height: f32, child: Widget) -> Widget {
    SingleChildScrollView::new(SizedBox::new().height(height.max(scaled(needed))).child(child))
        .physics(motion::APP_SCROLLED)
        .into()
}

/// Keeps `child` above the on-screen keyboard; `covered` is what already
/// lies between it and the bottom of the screen.
fn above_keyboard(context: &incular::widgets::BuildContext<'_>, covered: f32, child: Widget) -> Widget {
    let keyboard = MediaQuery::view_insets_of(context).bottom;
    // Sideways a keyboard leaves less than a page needs: that then scrolls as
    // a whole. The structure stays the same, so that the field keeps focus.
    let page = LayoutBuilder::new(move |_, constraints| at_least(MIN_PAGE_HEIGHT, constraints.max_height(), child.clone()));
    Padding::new(EdgeInsets::only(0.0, 0.0, 0.0, (keyboard - covered).max(0.0)), page).into()
}

/// Phone layout: the page over a bottom navigation bar, or beside a rail
/// when the phone is held sideways. Both share one structure, so that
/// turning the phone keeps the page as it is.
fn compact_shell(app: &App, current: Route, page: Widget) -> Widget {
    let app = app.clone();
    Builder::new(move |context| {
        let gestures = MediaQuery::view_padding_of(context).bottom;
        let sideways = sideways(context);
        let bar = if sideways { 0.0 } else { scaled(BOTTOM_BAR_HEIGHT) + gestures };
        let none = || SizedBox::shrink().into();
        hrow(vec![
            if sideways { navigation(&app, current, true, gestures) } else { none() },
            Expanded::new(
                Column::new(vec![
                    Expanded::new(above_keyboard(context, bar, page.clone())).into(),
                    if sideways { none() } else { navigation(&app, current, false, gestures) },
                ])
                .cross_axis_alignment(CrossAxisAlignment::Stretch),
            )
            .into(),
        ])
        .cross_axis_alignment(CrossAxisAlignment::Stretch)
        .into()
    })
    .into()
}

/// Tapping the tab that is already open goes back to its first screen, then
/// to the top of it.
fn open_tab(app: &App, route: Route) {
    if app.route.get_untracked() != [route] {
        app.go(route);
        return;
    }
    let controllers = &app.controllers;
    let list = match route {
        Route::Board => &controllers.board,
        Route::Discover => &controllers.discover,
        Route::Search => &controllers.search_results,
        Route::Library => &controllers.library,
        _ => return,
    };
    motion::glide_by(list, -list.offset(), motion::Feel::Page);
}

/// The tabs, as a bottom bar or as a rail. Its background runs under the
/// gesture area; the tabs stay above it.
fn navigation(app: &App, current: Route, rail: bool, gestures: f32) -> Widget {
    let tabs = [
        ("Home", icons::house(), Route::Board),
        ("Discover", icons::compass(), Route::Discover),
        ("Search", icons::search(), Route::Search),
        ("Library", icons::bookmark(), Route::Library),
        ("More", icons::more_horizontal(), Route::More),
    ];
    let items: Vec<Widget> = tabs
        .into_iter()
        .map(|(label, glyph, route)| Expanded::new(tab(app, label, glyph, route, current == route)).into())
        .collect();
    let (size, tabs): (SizedBox, Widget) = if rail {
        (
            SizedBox::new().width(scaled(RAIL_WIDTH)),
            vcol(items).cross_axis_alignment(CrossAxisAlignment::Stretch).into(),
        )
    } else {
        (SizedBox::new().height(scaled(BOTTOM_BAR_HEIGHT) + gestures), hrow(items).into())
    };
    Container::new()
        .color(if rail { Color::TRANSPARENT } else { Color::rgba(8, 8, 8, 235) })
        .child(size.child(Padding::new(EdgeInsets::only(0.0, 0.0, 0.0, gestures), tabs)))
        .into()
}

fn tab(app: &App, label: &str, glyph: Glyph, route: Route, active: bool) -> Widget {
    let color = if active { TEXT } else { MUTED };
    let pill = Container::new()
        .padding(EdgeInsets::symmetric(18.0, 4.0))
        .decoration(
            BoxDecoration::new()
                .color(if active { GLASS_HOVER } else { Color::TRANSPARENT })
                .border_radius(BorderRadius::all(Radius::circular(16.0))),
        )
        .child(icon(glyph, 22.0, color));
    let name = line(label, 11.5, if active { FontWeight::W600 } else { FontWeight::W500 }, color);
    let content =
        Column::new(vec![pill.into(), gap(4.0), name]).main_axis_alignment(MainAxisAlignment::Center);
    let app = app.clone();
    Widget::from(
        GestureDetector::new(Container::new().color(Color::TRANSPARENT).child(content))
            .on_tap(move || open_tab(&app, route)),
    )
    .accessibility_label(label)
}

fn nav_label(label: &str) -> Widget {
    Padding::new(
        EdgeInsets::only(16.0, 0.0, 0.0, 8.0),
        text(label, 10.5, FontWeight::W700, FAINT),
    )
    .into()
}

fn sidebar(app: &App, current: Route) -> Widget {
    let mut items: Vec<Widget> = vec![nav_label("BROWSE")];
    for (label, glyph, route) in [
        ("Home", icons::house(), Route::Board),
        ("Discover", icons::compass(), Route::Discover),
        ("Library", icons::bookmark(), Route::Library),
        ("Search", icons::search(), Route::Search),
        ("Downloads", icons::download(), Route::Downloads),
        ("Watch together", icons::users(), Route::Together),
    ] {
        items.push(nav_button(app, label, glyph, route, route == current));
        items.push(gap(4.0));
    }
    items.push(gap(18.0));
    items.push(nav_label("MANAGE"));
    for (label, glyph, route) in [
        ("Addons", icons::puzzle(), Route::Addons),
        ("Settings", icons::settings(), Route::Settings),
    ] {
        items.push(nav_button(app, label, glyph, route, route == current));
        items.push(gap(4.0));
    }
    // Who is signed in, or the way to sign in.
    let account = app.profile.read(|p| p.account.as_ref().map(|a| a.name.clone()));
    let label = account.unwrap_or_else(|| "Sign in".to_owned());
    items.push(nav_button(app, &label, icons::log_in(), Route::Account, current == Route::Account));

    let footer = {
        let app = app.clone();
        Builder::new(move |_| {
            let (dot, server) = match app.server_online.get() {
                Some(true) => (GOOD, "Torrent engine ready"),
                Some(false) => (DANGER, "Torrent engine stopped"),
                None => (FAINT, "Starting torrent engine"),
            };
            let titles = app.library.read(|l| l.values().filter(|i| !i.removed).count());
            let open = app.clone();
            let hovered = FOOTER_HOVER.with(|h| h.clone());
            let (enter, exit) = (hovered.clone(), hovered.clone());
            let card = GestureDetector::new(
                Container::new()
                    .width(NAV_WIDTH)
                    .padding(EdgeInsets::all(12.0))
                    .decoration(
                        BoxDecoration::new()
                            .color(if hovered.get() { GLASS_HI } else { GLASS })
                            .border_radius(BorderRadius::all(Radius::circular(14.0))),
                    )
                    .child(col(vec![
                        line(
                            format!("{titles} in your library"),
                            12.5,
                            FontWeight::W600,
                            TEXT,
                        ),
                        gap(1.0),
                        line("Saved on this PC", 11.0, FontWeight::W400, FAINT),
                        gap(10.0),
                        row(vec![
                            Container::new().width(7.0).height(7.0).radius(3.5).color(dot).into(),
                            hgap(8.0),
                            text(server, 11.0, FontWeight::W400, MUTED).into(),
                        ])
                        .into(),
                    ])),
            )
            .on_tap(move || open.go(Route::Settings));
            MouseRegion::new(card)
                .on_enter(move |_| {
                    enter.set(true);
                })
                .on_exit(move |_| {
                    exit.set(false);
                })
                .into()
        })
    };
    // In a short window the links scroll and the footer stays in view.
    let links = SingleChildScrollView::new(
        Column::new(items).cross_axis_alignment(CrossAxisAlignment::Start),
    );

    // A floating pane of frosted glass rather than a full-height strip.
    Padding::new(
        EdgeInsets::only(12.0, 12.0, 0.0, 12.0),
        frosted_glass(
            glass(22.0)
                .width(NAV_WIDTH + 24.0)
                .padding(EdgeInsets::only(12.0, 16.0, 12.0, 12.0))
                .child(
                    Column::new(vec![Expanded::new(links).into(), gap(8.0), footer.into()])
                        .cross_axis_alignment(CrossAxisAlignment::Start)
                        .main_axis_size(MainAxisSize::Max),
                ),
            22.0,
            30.0,
        ),
    )
    .into()
}

/// Room under a message: it stays above the bottom bar and the keyboard.
fn toast_lift(context: &incular::widgets::BuildContext<'_>) -> f32 {
    let lift = if MOBILE && !sideways(context) { BOTTOM_BAR_HEIGHT + 44.0 } else { 34.0 };
    lift.max(MediaQuery::view_insets_of(context).bottom + 16.0)
}

fn toast(app: &App) -> Widget {
    let app = app.clone();
    Builder::new(move |context| match app.toast.get() {
        Some(message) => Align::new(
            Alignment::BOTTOM_CENTER,
            Padding::new(
                EdgeInsets::only(16.0, 0.0, 16.0, toast_lift(context)),
                IgnorePointer::new(motion::pop_in(
                    Container::new()
                        .padding(EdgeInsets::symmetric(18.0, 11.0))
                        .decoration(
                            BoxDecoration::new()
                                .color(Color::rgba(242, 242, 242, 255))
                                .border_radius(BorderRadius::all(Radius::circular(12.0))),
                        )
                        .child(text(message, 13.5, FontWeight::W500, Color::rgba(23, 23, 23, 255))),
                    14.0,
                )),
            ),
        )
        .into(),
        None => SizedBox::shrink().into(),
    })
    .into()
}

/// Whether [`handle_key`] has something to close or leave on back.
fn takes_back(app: &App) -> bool {
    // A tab goes back to Home before back leaves the app.
    let nested = app.route.get() != [Route::Board];
    let artwork = app.artwork_view.get().is_some();
    let picker = app.spotlight_picker.get();
    nested || artwork || picker
}

/// [`root`] for phones, to be made once: it answers the system back button.
/// Android only asks an app whose mounted route claims back, so the scope
/// claims it while there is something to go back from. Otherwise back leaves
/// the app.
pub fn mobile_root(app: &App) -> Widget {
    let scope = PopScopeController::new();
    let back = app.clone();
    scope.set_on_pop_invoked(move |popped| {
        if !popped {
            let event =
                KeyboardEvent { state: KeyState::Down, code: Code::BrowserBack, ..KeyboardEvent::default() };
            handle_key(&back, &event);
        }
    });
    let app = app.clone();
    WidgetsApp::new(Builder::new(move |_| {
        PopScope::with_controller(scope.clone(), root(&app)).can_pop(!takes_back(&app)).into()
    }))
    .checked_mode_banner(false)
    .into()
}

pub(super) fn handle_key(app: &App, event: &KeyboardEvent) -> bool {
    if event.state != KeyState::Down {
        return false;
    }
    let stack = app.route.get_untracked();
    let route = stack.last().copied().unwrap_or(Route::Board);
    if matches!(event.code, Code::Escape) && app.search_menu.get_untracked() {
        app.close_search_menu();
        return true;
    }
    if matches!(event.code, Code::Escape | Code::BrowserBack) && app.artwork_view.get_untracked().is_some() {
        app.artwork_view.set(None);
        return true;
    }
    if matches!(event.code, Code::Escape | Code::BrowserBack) && app.spotlight_picker.get_untracked() {
        app.close_spotlight_picker();
        return true;
    }
    let shift = event.modifiers.contains(Modifiers::SHIFT);
    let control = event.modifiers.contains(Modifiers::CONTROL);
    let alt = event.modifiers.contains(Modifiers::ALT);
    if route != Route::Player {
        let target = match event.code {
            Code::Escape | Code::BrowserBack if stack.len() > 1 => {
                if MOBILE && route == Route::Detail {
                    detail::back(app);
                } else {
                    app.back();
                }
                return true;
            }
            Code::BrowserBack if MOBILE && route != Route::Board => Route::Board,
            Code::ArrowLeft if alt && stack.len() > 1 => {
                app.back();
                return true;
            }
            Code::KeyK | Code::KeyF if control => Route::Search,
            Code::Digit1 if control => Route::Board,
            Code::Digit2 if control => Route::Discover,
            Code::Digit3 if control => Route::Library,
            Code::Digit4 if control => Route::Search,
            Code::Digit5 if control => Route::Addons,
            Code::Digit6 if control => Route::Settings,
            Code::Digit7 if control => Route::Downloads,
            Code::Digit8 if control => Route::Together,
            _ => return false,
        };
        app.go(target);
        return true;
    }
    let (seek, seek_shift, volume_step) = app.profile.peek(|p| {
        let s = &p.settings;
        (f64::from(s.seek_step), f64::from(s.seek_step_shift), s.volume_step as f32 / 100.0)
    });
    let step = if shift { seek_shift } else { seek };
    if matches!(event.code, Code::Escape | Code::BrowserBack)
        && app.player.state.peek(|s| s.menu != crate::player::Menu::None)
    {
        app.set_player_menu(crate::player::Menu::None);
        return true;
    }
    // Typing in the room chat: keys belong to the text field.
    if app.player.state.peek(|s| s.menu == crate::player::Menu::Together) {
        return false;
    }
    match event.code {
        Code::Space | Code::KeyK => app.toggle_pause(),
        Code::ArrowLeft | Code::KeyJ => app.seek_by(-step),
        Code::ArrowRight | Code::KeyL => app.seek_by(step),
        Code::ArrowUp => {
            let volume = app.player.state.peek(|s| s.volume);
            app.set_volume(volume + volume_step);
        }
        Code::ArrowDown => {
            let volume = app.player.state.peek(|s| s.volume);
            app.set_volume(volume - volume_step);
        }
        // Frame-ish stepping and speed, as in YouTube / mpv.
        Code::Comma if shift => {
            let speed = app.player.state.peek(|s| s.speed);
            app.set_speed(((speed - 0.25).max(0.25) * 100.0).round() / 100.0);
        }
        Code::Period if shift => {
            let speed = app.player.state.peek(|s| s.speed);
            app.set_speed(((speed + 0.25).min(3.0) * 100.0).round() / 100.0);
        }
        Code::Digit0 | Code::Home => app.seek_to(0.0),
        Code::BracketLeft => app.adjust_audio_delay(-0.05),
        Code::BracketRight => app.adjust_audio_delay(0.05),
        Code::KeyC => app.cycle_subtitles(),
        Code::KeyB => app.adjust_brightness(if shift { -0.01 } else { 0.01 }),
        Code::KeyM => app.toggle_mute(),
        Code::KeyF | Code::F11 => app.toggle_fullscreen(),
        Code::KeyG => app.adjust_subtitle_delay(-0.25),
        Code::KeyH => app.adjust_subtitle_delay(0.25),
        Code::KeyN => {
            if let Some(next) = app.player.state.peek(|s| s.next.clone()) {
                app.play_next(next);
            }
        }
        Code::Escape | Code::BrowserBack => {
            // A phone's player has no other size to go back to.
            if !PHONE_OS && app.player.fullscreen.get_untracked() {
                app.toggle_fullscreen();
            } else {
                app.back();
            }
        }
        _ => return false,
    }
    true
}

const PAGE_ENTRANCE: Duration = Duration::from_millis(220);

thread_local! {
    /// The pointer is over the sidebar's library card.
    static FOOTER_HOVER: Signal<bool> = Signal::new(false);
    /// Fade and rise of the screen that just opened.
    static PAGE: motion::Entrance = motion::Entrance::new();
    static LAST_ROUTE: Cell<Option<Route>> = const { Cell::new(None) };
}

pub fn root(app: &App) -> Widget {
    let app = app.clone();
    Builder::new(move |context| {
        set_text_scale(MediaQuery::text_scaler_of(context).factor());
        MediaQuery::with_clamped_text_scaling(0.8, MAX_TEXT_SCALE, window(&app))
    })
    .into()
}

fn window(app: &App) -> Widget {
    let stack = app.route.get();
    let route = stack.last().copied().unwrap_or(Route::Board);
    let base = stack.first().copied().unwrap_or(Route::Board);

    // Each newly opened screen fades in and rises a little. Compositor-only:
    // the screen itself builds once.
    let page = PAGE.with(|p| p.clone());
    let previous = LAST_ROUTE.with(|last| last.replace(Some(route)));
    if previous.is_some_and(|previous| previous != route) {
        page.play(PAGE_ENTRANCE, if route == Route::Player { 0.0 } else { 10.0 });
    }

    let content: Widget = match route {
        Route::Player => page.wrap(island(app, player::screen)),
        Route::Detail => {
            let screen = page.wrap(island(app, detail::screen));
            Builder::new(move |context| above_keyboard(context, 0.0, screen.clone())).into()
        }
        _ => {
            let screen = match route {
                Route::Board => island(app, browse::board),
                Route::Discover => island(app, browse::discover),
                Route::Library => island(app, browse::library),
                Route::Search => island(app, browse::search),
                Route::Addons => island(app, addons::screen),
                Route::Downloads => island(app, downloads::screen),
                Route::Together => island(app, together::screen),
                Route::Account => island(app, account::screen),
                Route::More => island(app, more::screen),
                _ => island(app, settings::screen),
            };
            if MOBILE {
                compact_shell(app, base, page.wrap(screen))
            } else {
                hrow(vec![sidebar(app, base), Expanded::new(page.wrap(screen)).into()])
                    .cross_axis_alignment(CrossAxisAlignment::Stretch)
                    .into()
            }
        }
    };

    let stacked = vec![
        content,
        search_menu::layer(app),
        spotlight::layer(app),
        artwork::layer(app),
        IgnorePointer::new(toast(app)).into(),
    ];
    let framed = chrome::frame(app, layers(stacked).fit(StackFit::Expand).into());
    let backdrop: Widget = if MOBILE && route == Route::Player {
        // It shows behind the status bar and beside a notch.
        Container::new().color(Color::BLACK).into()
    } else {
        ambient::layer(app)
    };
    let layered = layers(vec![IgnorePointer::new(backdrop).into(), framed]).fit(StackFit::Expand);
    let keys = app.clone();
    let themed = ControlThemeScope::new(
        control_theme(),
        DefaultTextStyle::new(
            style(14.0, FontWeight::W400, TEXT),
            // BG only shows before the ambient layer's first frame.
            Container::new().color(BG).child(layered),
        ),
    );
    // Tap regions (the search dropdown) only learn about taps outside
    // them under a surface; this one spans the window, title bar included.
    let themed = incular::widgets::TapRegionSurface::new(themed);
    Directionality::new(
        TextDirection::Ltr,
        KeyboardListener::new(themed)
            .focus_node(app.controllers.focus.clone())
            .autofocus(true)
            .on_key(move |event| handle_key(&keys, &event)),
    )
    .into()
}
