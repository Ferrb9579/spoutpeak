//! Shared visual pieces: network images, poster cards, catalog rows.

use super::motion::{self, Feel, WheelAxis};
use crate::images::{self, Picture};
use crate::state::{App, CatalogRow, Load};
use crate::addons::types::Meta;
use crate::theme::*;
use incular::controls::{Button, ButtonStyle, StateColor, TextField, TextFieldStyle};
use incular::prelude::*;
use std::rc::Rc;

fn placeholder(width: f32, height: f32, radius: f32, label: &str) -> Widget {
    let initials: String = label
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    Container::new()
        .width(width)
        .height(height)
        .alignment(Alignment::CENTER)
        .decoration(
            BoxDecoration::new()
                .color(GLASS_HI)
                .border_radius(BorderRadius::all(Radius::circular(radius))),
        )
        .child(text(
            initials,
            (height * 0.16).clamp(12.0, 34.0),
            FontWeight::W700,
            FAINT,
        ))
        .into()
}

/// An image from the network, cropped to fill `width` x `height`. Only this
/// widget rebuilds when the download finishes.
pub fn net_image(
    url: Option<&str>,
    width: f32,
    height: f32,
    radius: f32,
    max_pixels: u32,
    label: &str,
) -> Widget {
    let label = label.to_owned();
    let Some(url) = url.filter(|u| u.starts_with("http")) else {
        return placeholder(width, height, radius, &label);
    };
    let shape = Some(images::Shape { width, height });
    let picture = images::shaped(url, max_pixels, shape);
    // Fade in over the placeholder only when the download finishes while
    // this is on screen; cached images appear straight away.
    let waited = std::cell::Cell::new(false);
    Builder::new(move |_| match picture.get() {
        Picture::Ready(handle) => {
            let image: Widget = Image::new(handle)
                .width(width)
                .height(height)
                .fit(BoxFit::Cover)
                .into();
            let image = if waited.replace(false) {
                let fade = motion::Entrance::new();
                fade.play(std::time::Duration::from_millis(260), 0.0);
                layers(vec![placeholder(width, height, radius, &label), fade.wrap(image)]).into()
            } else {
                image
            };
            let image: Widget = SizedBox::new().width(width).height(height).child(image).into();
            if radius > 0.0 { ClipRRect::new(radius, image).into() } else { image }
        }
        _ => {
            waited.set(true);
            placeholder(width, height, radius, &label)
        }
    })
    .into()
}

/// An addon logo: shown whole (never cropped) on a rounded tile.
pub fn logo_image(url: Option<&str>, size: f32, label: &str) -> Widget {
    let Some(url) = url.filter(|u| u.starts_with("http")) else {
        return placeholder(size, size, 14.0, label);
    };
    let picture = images::picture(url, 192);
    let label = label.to_owned();
    Builder::new(move |_| match picture.get() {
        Picture::Ready(handle) => Container::new()
            .width(size)
            .height(size)
            .padding(EdgeInsets::all(8.0))
            .decoration(
                BoxDecoration::new()
                    .color(GLASS_HI)
                    .border_radius(BorderRadius::all(Radius::circular(14.0))),
            )
            .child(
                Image::new(handle)
                    .width(size - 16.0)
                    .height(size - 16.0)
                    .fit(BoxFit::Contain),
            )
            .into(),
        _ => placeholder(size, size, 14.0, &label),
    })
    .into()
}

#[derive(Clone, Copy)]
pub struct CardSize {
    pub width: f32,
    pub height: f32,
}

pub const POSTER_HEIGHT: f32 = 222.0;
/// Between two cards, besides the [`CARD_INSET`] inside each.
pub const CARD_GAP: f32 = if MOBILE { 4.0 } else { 14.0 };
/// Room around a card's picture, where its highlight shows.
const CARD_INSET: f32 = 4.0;
/// Room under a poster for its title and caption.
pub fn card_text() -> f32 {
    scaled(46.0)
}

pub fn card_size(shape: Option<&str>) -> CardSize {
    match shape {
        Some("landscape") => CardSize {
            width: POSTER_HEIGHT * 16.0 / 9.0,
            height: POSTER_HEIGHT,
        },
        Some("square") => CardSize {
            width: POSTER_HEIGHT,
            height: POSTER_HEIGHT,
        },
        _ => CardSize {
            width: POSTER_HEIGHT * 2.0 / 3.0,
            height: POSTER_HEIGHT,
        },
    }
}

fn card_button(child: Widget, size: Size, on_click: impl Fn() + 'static) -> Widget {
    Button::with_child(child)
        .style(ButtonStyle {
            background: Some(Color::TRANSPARENT),
            background_states: Some(StateColor::new(Color::TRANSPARENT).hovered(GLASS_HI)),
            foreground: Some(TEXT),
            border: Some(Border::new(0.0, Color::TRANSPARENT)),
            border_radius: Some(12.0),
            padding: Some(EdgeInsets::ZERO),
            fixed_size: Some(size),
            alignment: Some(Alignment::TOP_LEFT),
            overlay_color: Some(Color::TRANSPARENT.into()),
            animation_duration: Some(std::time::Duration::ZERO),
            ..ButtonStyle::default()
        })
        .on_click(on_click)
        .into()
}

/// Poster with title and a caption; `progress` draws a watched bar.
pub fn poster_card(
    app: &App,
    meta: &Meta,
    size: CardSize,
    caption: Option<String>,
    progress: Option<f32>,
) -> Widget {
    let title = meta.title().to_owned();
    let inner_width = size.width - CARD_INSET * 2.0;
    let inner_height = size.height - CARD_INSET * 2.0;
    let image = net_image(
        meta.poster.as_deref(),
        inner_width,
        inner_height,
        10.0,
        342,
        &title,
    );
    let art: Widget = match progress {
        Some(fraction) => layers(vec![
            image,
            Positioned::new(
                Container::new()
                    .width(inner_width - 16.0)
                    .height(4.0)
                    .radius(2.0)
                    .color(Color::rgba(0, 0, 0, 170)),
            )
            .left(8.0)
            .bottom(8.0)
            .into(),
            Positioned::new(
                Container::new()
                    .width(((inner_width - 16.0) * fraction.clamp(0.02, 1.0)).max(4.0))
                    .height(4.0)
                    .radius(2.0)
                    .color(ACCENT),
            )
            .left(8.0)
            .bottom(8.0)
            .into(),
        ])
        .into(),
        None => image,
    };
    let caption = caption
        .or_else(|| meta.release_line())
        .unwrap_or_default();
    let content = Padding::all(
        CARD_INSET,
        col(vec![
            art,
            gap(7.0),
            SizedBox::new()
                .width(inner_width)
                .child(line(title.clone(), 13.0, FontWeight::W600, TEXT))
                .into(),
            gap(2.0),
            SizedBox::new()
                .width(inner_width)
                .child(line(caption.clone(), 11.5, FontWeight::W400, MUTED))
                .into(),
        ]),
    );
    let full = if caption.is_empty() { title.clone() } else { format!("{title}
{caption}") };
    let (app, meta) = (app.clone(), meta.clone());
    // Inside the button: wrapped around it, a MouseRegion keeps the button
    // from seeing the pointer at all.
    card_button(
        super::tooltip::tooltip(full, content),
        Size::new(size.width, size.height + card_text()),
        move || app.open_detail(meta.clone()),
    )
}

/// Phones let sideways strips run to both edges of the screen: the strip
/// spans the whole width, and starts this far in. Elsewhere strips stay
/// inside the page's margins.
pub const EDGE: f32 = if MOBILE { GUTTER } else { 0.0 };

/// Puts what stands around such strips inside the page's margins.
pub fn inset(child: impl Into<Widget>) -> Widget {
    Padding::new(EdgeInsets::symmetric(EDGE, 0.0), child).into()
}

/// Chips in one line that scrolls sideways, see [`EDGE`].
pub fn chip_strip(app: &App, key: &str, height: f32, spacing: f32, chips: Vec<Widget>) -> Widget {
    let mut spaced = vec![hgap(EDGE)];
    for (index, chip) in chips.into_iter().enumerate() {
        if index > 0 {
            spaced.push(hgap(spacing));
        }
        spaced.push(chip);
    }
    spaced.push(hgap(EDGE));
    SizedBox::new().height(height).child(horizontal_scroller(&app.controllers.row(key), row(spaced))).into()
}

/// A sideways-scrolling strip with smooth wheel scrolling that also follows
/// a regular (vertical) mouse wheel.
fn horizontal_scroller(controller: &ScrollController, child: impl Into<Widget>) -> Widget {
    motion::wheel(
        controller,
        WheelAxis::HorizontalOrVertical,
        SingleChildScrollView::new(child)
            .scroll_direction(Axis::Horizontal)
            .physics(motion::APP_SCROLLED)
            .controller(controller.clone()),
    )
}

/// A vertical page or list that scrolls with a smooth, spring-driven wheel.
/// `view` must set `motion::APP_SCROLLED` physics.
pub fn smooth(controller: &ScrollController, view: impl Into<Widget>) -> Widget {
    motion::wheel(controller, WheelAxis::Vertical, view)
}

/// A spinner over a caption, centred in the space it is given: for a page
/// or panel whose content is still on its way.
pub fn loading_page(message: impl Into<String>) -> Widget {
    let message = message.into();
    Align::new(
        Alignment::CENTER,
        Padding::new(
            EdgeInsets::symmetric(0.0, 48.0),
            Column::new(vec![
                spinner(30.0),
                gap(14.0),
                text(message, 13.5, FontWeight::W500, MUTED).align(TextAlign::Center).into(),
            ])
            .main_axis_size(MainAxisSize::Min)
            .cross_axis_alignment(CrossAxisAlignment::Center),
        ),
    )
    .into()
}

/// A small spinner before a caption, for a part of a page still loading.
/// The caption is lifted a little: its line box has more room below the
/// letters than above, which left it looking lower than the spinner.
pub fn loading_line(message: impl Into<String>) -> Widget {
    row(vec![
        spinner(16.0),
        hgap(10.0),
        Transform::translation(Offset::new(0.0, -1.0), text(message, 13.0, FontWeight::W400, MUTED)).into(),
    ])
    .into()
}

/// A status line for loading / empty / failed states.
/// What an empty page shows: what belongs there, and how to fill it.
pub fn empty_page(glyph: Glyph, title: &str, hint: &str, action: Option<Widget>) -> Widget {
    let mut children: Vec<Widget> = vec![
        Container::new()
            .width(64.0)
            .height(64.0)
            .radius(32.0)
            .color(GLASS_HI)
            .alignment(Alignment::CENTER)
            .child(icon(glyph, 26.0, TEXT))
            .into(),
        gap(16.0),
        text(title, 17.0, FontWeight::W600, TEXT).align(TextAlign::Center).into(),
        gap(6.0),
        ConstrainedBox::new(
            Constraints::new(0.0, 320.0, 0.0, f32::INFINITY),
            text(hint, 13.5, FontWeight::W400, MUTED).align(TextAlign::Center),
        )
        .into(),
    ];
    if let Some(action) = action {
        children.extend([gap(18.0), action]);
    }
    let content: Widget = Padding::new(
        EdgeInsets::symmetric(GUTTER, 16.0),
        Column::new(children)
            .main_axis_size(MainAxisSize::Min)
            .main_axis_alignment(MainAxisAlignment::Center)
            .cross_axis_alignment(CrossAxisAlignment::Center),
    )
    .into();
    // Centred, or scrolling where the height is too small for it.
    LayoutBuilder::new(move |_, constraints| {
        let (width, height) = (constraints.max_width(), constraints.max_height());
        SingleChildScrollView::new(ConstrainedBox::new(
            Constraints::new(width, width, height, f32::INFINITY),
            content.clone(),
        ))
        .physics(motion::APP_SCROLLED)
        .into()
    })
    .into()
}

/// A search field: a magnifier in front, and an X that empties it while it
/// has text. `field` comes from [`input`], with its usual callbacks.
pub fn search_field(
    controller: &TextEditingController,
    field: TextField,
    on_clear: impl Fn() + 'static,
) -> Widget {
    const SIDE: f32 = 40.0;
    let style = TextFieldStyle { padding: Some(EdgeInsets::only(SIDE - 6.0, 0.0, SIDE - 6.0, 0.0)), ..field_style() };
    let on_clear = Rc::new(on_clear);
    let text = controller.clone();
    let clear = Builder::new(move |_| {
        if text.text().is_empty() {
            return SizedBox::shrink().into();
        }
        let (text, on_clear) = (text.clone(), on_clear.clone());
        icon_button(icon(icons::x(), 16.0, MUTED), 32.0, move || {
            text.set_text("");
            on_clear();
        })
        .accessibility_label("Clear search")
    });
    layers(vec![
        field.style(style).into(),
        Positioned::new(IgnorePointer::new(Center::new(icon(icons::search(), 16.0, MUTED))))
            .left(0.0).top(0.0).bottom(0.0).width(SIDE).into(),
        Positioned::new(Center::new(clear)).right(0.0).top(0.0).bottom(0.0).width(SIDE).into(),
    ])
    .into()
}

pub fn notice(message: impl Into<String>, color: Color) -> Widget {
    Container::new()
        .padding(EdgeInsets::symmetric(0.0, 18.0))
        .child(text(message, 13.5, FontWeight::W400, color))
        .into()
}

fn row_header(app: &App, title: &str, subtitle: &str, key: &str, scrollable: bool) -> Widget {
    let mut children: Vec<Widget> = vec![
        Expanded::new(row(vec![
            Flexible::new(line(title, 17.0, FontWeight::W600, TEXT)).flex(3).into(),
            hgap(10.0),
            Flexible::new(line(subtitle, 12.0, FontWeight::W400, FAINT)).into(),
        ]))
        .into(),
        hgap(10.0),
    ];
    // A finger scrolls the row itself.
    if scrollable && !MOBILE {
        for (glyph, direction) in [(icons::chevron_left(), -1.0_f32), (icons::chevron_right(), 1.0)] {
            let controller = app.controllers.row(key);
            children.push(small_icon_button(glyph, None, Tone::Neutral, move || {
                // Most of a row's visible width, so one card stays in view
                // for context.
                let width = controller.viewport_extent();
                let page = if width > 0.0 { width * 0.8 } else { 720.0 };
                motion::glide_by(&controller, direction * page, Feel::Page);
            }));
            children.push(hgap(6.0));
        }
    }
    Row::new(children)
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .into()
}

/// A horizontally scrolling, lazily built row of `count` equal-width items.
/// It follows a sideways wheel or trackpad; a vertical wheel passes through
/// to the page around it.
pub fn sideways_row(
    controller: &ScrollController,
    count: usize,
    item_extent: f32,
    height: f32,
    item: impl Fn(usize) -> Widget + 'static,
) -> Widget {
    motion::wheel(
        controller,
        WheelAxis::Horizontal,
        SizedBox::new().height(height).child(
            ListView::builder(count, item)
                .scroll_direction(Axis::Horizontal)
                .item_extent(item_extent)
                // A card's picture lines up with the title over the row.
                .padding(EdgeInsets::symmetric((EDGE - CARD_INSET).max(0.0), 0.0))
                .physics(motion::APP_SCROLLED)
                .controller(controller.clone()),
        ),
    )
}

/// A horizontally scrolling, lazily built strip of poster cards.
pub fn poster_strip(app: &App, key: &str, items: Rc<Vec<Meta>>, size: CardSize) -> Widget {
    let app_for_items = app.clone();
    sideways_row(
        &app.controllers.row(key),
        items.len(),
        size.width + CARD_GAP,
        size.height + card_text(),
        move |index| {
            let Some(item) = items.get(index) else { return SizedBox::shrink().into() };
            Padding::new(
                EdgeInsets::only(0.0, 0.0, CARD_GAP, 0.0),
                poster_card(&app_for_items, item, size, None, None),
            )
            .into()
        },
    )
}

/// One catalog on the Board / Search: header plus strip or status.
pub fn catalog_section(app: &App, row: &CatalogRow) -> Option<Widget> {
    if !row.on_board {
        return None;
    }
    let body: Widget = match &row.items {
        Load::Ready(items) => {
            let size = card_size(items.first()?.poster_shape.as_deref());
            poster_strip(app, &row.key, Rc::new(items.clone()), size)
        }
        Load::Failed(error) => inset(notice(format!("Couldn't load: {error}"), FAINT)),
        // Wider than a small window: cut off at the edge, like the strip it
        // stands in for.
        _ => SingleChildScrollView::new(Row::new((0..7).map(|index| {
            Padding::new(
                // As tall as a card with its text, so that nothing moves later.
                EdgeInsets::only(
                    if index == 0 { EDGE } else { 0.0 },
                    CARD_INSET,
                    CARD_GAP + CARD_INSET * 2.0,
                    CARD_INSET + card_text(),
                ),
                Container::new()
                    .width(POSTER_HEIGHT * 2.0 / 3.0 - 8.0)
                    .height(POSTER_HEIGHT - 8.0)
                    .radius(10.0)
                    .color(GLASS),
            )
        }))
        .main_axis_size(MainAxisSize::Min))
        .scroll_direction(Axis::Horizontal)
        .physics(ScrollPhysics::NEVER_SCROLLABLE)
        .into(),
    };
    let scrollable = matches!(row.items, Load::Ready(_));
    Some(
        col(vec![
            inset(row_header(app, &row.title, &row.addon_name, &row.key, scrollable)),
            gap(10.0),
            body,
            gap(22.0),
        ])
        .cross_axis_alignment(CrossAxisAlignment::Stretch)
        .into(),
    )
}

/// Page frame: title bar on top, scrolling content underneath.
pub fn page(title: &str, trailing: Vec<Widget>, content: Widget) -> Widget {
    let mut title: Widget = text(title, 26.0, FontWeight::W700, TEXT)
        .max_lines(Some(2))
        .overflow(TextOverflow::Ellipsis)
        .into();
    // Phones have no sidebar to leave a nested screen by.
    crate::state::with_app(|app| {
        if MOBILE && app.route.get_untracked().len() > 1 {
            let app = app.clone();
            let back = icon_button(icon(icons::arrow_left(), 20.0, TEXT), 40.0, move || app.back())
                .accessibility_label("Back");
            title = hrow(vec![back, hgap(8.0), Expanded::new(title.clone()).into()])
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .into();
        }
    });
    let header = LayoutBuilder::new(move |_, constraints| {
        if trailing.is_empty() {
            return title.clone();
        }
        let actions = Wrap::new(trailing.clone())
            .run_spacing(8.0)
            .cross_axis_alignment(WrapCrossAlignment::Center);
        // Phones: the actions get their own line.
        if constraints.max_width() < STACKED_HEADER_WIDTH {
            return col(vec![title.clone(), gap(12.0), actions.into()])
            .cross_axis_alignment(CrossAxisAlignment::Stretch)
            .into();
        }
        Row::new(vec![
            Flexible::new(title.clone()).into(),
            hgap(16.0),
            Expanded::new(actions.alignment(WrapAlignment::End)).flex(3).into(),
        ])
        // What a short title leaves over goes between the two.
        .main_axis_alignment(MainAxisAlignment::SpaceBetween)
        .cross_axis_alignment(CrossAxisAlignment::Center).into()
    });
    vcol(vec![
        Container::new()
            .padding(EdgeInsets::only(GUTTER, if MOBILE { 14.0 } else { 26.0 }, GUTTER, 14.0))
            .child(header)
            .into(),
        Expanded::new(content).into(),
    ])
    .cross_axis_alignment(CrossAxisAlignment::Stretch)
    .into()
}

/// Narrower than this, a page's header actions go under its title.
const STACKED_HEADER_WIDTH: f32 = 560.0;

/// Space left and right of a page's content.
pub const GUTTER: f32 = if MOBILE { 16.0 } else { 32.0 };

pub const PAGE_PADDING: EdgeInsets = EdgeInsets::only(GUTTER, 6.0, GUTTER, 32.0);

/// Lazily built poster grid that asks for more when the end comes near.
pub fn poster_grid(
    app: &App,
    items: Rc<Vec<Meta>>,
    controller: &ScrollController,
    caption: impl Fn(&Meta) -> Option<String> + 'static,
    progress: impl Fn(&Meta) -> Option<f32> + 'static,
    near_end: impl Fn() + 'static,
) -> Widget {
    let size = card_size(items.first().and_then(|m| m.poster_shape.as_deref()));
    let app = app.clone();
    let controller = controller.clone();
    let (caption, progress, near_end) = (Rc::new(caption), Rc::new(progress), Rc::new(near_end));
    LayoutBuilder::new(move |_, constraints| {
        let (app, items) = (app.clone(), items.clone());
        let (caption, progress, near_end) = (caption.clone(), progress.clone(), near_end.clone());
        // Phones: the cards grow or shrink to fill the width.
        let (size, cell, padding) = if MOBILE {
            let margin = GUTTER - CARD_INSET;
            let width = constraints.max_width() - margin * 2.0;
            let cell = width / (width / (size.width + CARD_GAP)).round().max(2.0);
            let scale = cell / size.width;
            let size = CardSize { width: cell, height: size.height * scale };
            (size, cell, EdgeInsets::only(margin, 2.0, margin, 32.0))
        } else {
            (size, size.width + CARD_GAP, PAGE_PADDING)
        };
        grid(&app, items, &controller, size, cell, padding, move |meta| (caption(meta), progress(meta)), move || near_end())
    })
    .into()
}

#[allow(clippy::too_many_arguments)]
fn grid(
    app: &App,
    items: Rc<Vec<Meta>>,
    controller: &ScrollController,
    size: CardSize,
    cell: f32,
    padding: EdgeInsets,
    state: impl Fn(&Meta) -> (Option<String>, Option<f32>) + 'static,
    near_end: impl Fn() + 'static,
) -> Widget {
    let app = app.clone();
    let count = items.len();
    smooth(controller, GridView::builder(
        count,
        // A little over, so that rounding never adds a column.
        SliverGridDelegate::max_cross_axis_extent(cell + 0.1)
            .main_axis_extent(size.height + card_text() + CARD_GAP),
        move |index| {
            if index + 12 >= count {
                near_end();
            }
            let card = items.get(index).map(|meta| {
                let (caption, progress) = state(meta);
                poster_card(&app, meta, size, caption, progress)
            });
            Align::new(Alignment::TOP_LEFT, card.unwrap_or_else(|| SizedBox::shrink().into()))
        },
    )
    .controller(controller.clone())
    .physics(motion::APP_SCROLLED)
    .padding(padding))
}
