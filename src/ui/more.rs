//! The phone's "More" tab: everything that has no tab of its own.

use super::motion;
use super::widgets::*;
use crate::state::{App, Route};
use crate::theme::*;
use incular::controls::{Button, ButtonStyle};
use incular::prelude::*;

const ROW_ICON: f32 = 40.0;

fn entry(app: &App, glyph: Glyph, label: &str, detail: &str, route: Route) -> Widget {
    let app = app.clone();
    let content = hrow(vec![
        Container::new()
            .width(ROW_ICON)
            .height(ROW_ICON)
            .radius(12.0)
            .color(GLASS_HI)
            .alignment(Alignment::CENTER)
            .child(icon(glyph, 20.0, TEXT))
            .into(),
        hgap(14.0),
        Expanded::new(
            col(vec![
                line(label, 15.0, FontWeight::W600, TEXT),
                gap(2.0),
                text(detail, 12.5, FontWeight::W400, MUTED)
                    .max_lines(Some(2))
                    .overflow(TextOverflow::Ellipsis)
                    .into(),
            ])
            .cross_axis_alignment(CrossAxisAlignment::Stretch),
        )
        .into(),
        hgap(10.0),
        icon(icons::chevron_right(), 18.0, FAINT),
    ])
    .cross_axis_alignment(CrossAxisAlignment::Center);
    Widget::from(
        Button::with_child(content)
            .style(ButtonStyle {
                background: Some(Color::TRANSPARENT),
                foreground: Some(TEXT),
                border: Some(Border::new(0.0, Color::TRANSPARENT)),
                border_radius: Some(18.0),
                padding: Some(EdgeInsets::symmetric(14.0, 0.0)),
                height: Some(scaled(68.0)),
                overlay_color: Some(GLASS_HOVER.into()),
                ..ButtonStyle::default()
            })
            .on_click(move || app.go(route)),
    )
    .accessibility_label(label)
}

fn group(rows: Vec<Widget>) -> Widget {
    glass(18.0)
        .child(col(rows).cross_axis_alignment(CrossAxisAlignment::Stretch))
        .into()
}

pub fn screen(app: &App) -> Widget {
    let app = app.clone();
    Builder::new(move |context| build(&app, super::sideways(context))).into()
}

fn build(app: &App, sideways: bool) -> Widget {
    let (account, addons) =
        app.profile.read(|p| (p.account.as_ref().map(|a| a.name.clone()), p.addons.len()));
    let (name, detail) = match &account {
        Some(name) => (name.as_str(), "Your account"),
        None => ("Sign in", "Watch together with friends"),
    };
    let addons = format!("{addons} installed");
    let account = group(vec![entry(app, icons::log_in(), name, detail, Route::Account)]);
    let watch = group(vec![
            entry(app, icons::download(), "Downloads", "Titles saved on this device", Route::Downloads),
            entry(app, icons::users(), "Watch together", "Join or start a room", Route::Together),
    ]);
    let manage = group(vec![
            entry(app, icons::puzzle(), "Addons", &addons, Route::Addons),
            entry(app, icons::settings(), "Settings", "Home, playback and streaming", Route::Settings),
    ]);
    // Sideways there is no height for all of them, but room for two columns.
    let groups = if sideways {
        let columns = hrow(vec![Expanded::new(watch).into(), hgap(16.0), Expanded::new(manage).into()])
            .cross_axis_alignment(CrossAxisAlignment::Start);
        vec![account, gap(16.0), columns.into()]
    } else {
        vec![account, gap(16.0), watch, gap(16.0), manage]
    };
    let body = col(groups).cross_axis_alignment(CrossAxisAlignment::Stretch);
    page(
        "More",
        vec![],
        SingleChildScrollView::new(Padding::new(PAGE_PADDING, body))
            .physics(motion::APP_SCROLLED)
            .into(),
    )
}
