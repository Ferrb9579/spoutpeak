//! Original MingCute and Solar geometry; see assets/icons/README.md for sources.

use super::{Glyph, IconGlyph, IconLayer, to_path};
use incular::prelude::*;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

#[derive(Deserialize)]
struct SourceGlyph {
    paths: Vec<SourcePath>,
}

#[derive(Deserialize)]
struct SourcePath {
    d: String,
    even_odd: bool,
    #[serde(default)]
    stroke_width: Option<f32>,
    #[serde(default)]
    round_cap: bool,
    #[serde(default)]
    round_join: bool,
}

/// The geometry of every icon, as JSON.
pub const SOURCE: &str = include_str!("../../assets/icons/glyphs.json");

/// The bundled glyphs that parse. A bad one is left out, and draws nothing
/// where it is used; a test checks there are none.
fn library() -> &'static HashMap<String, Glyph> {
    static GLYPHS: OnceLock<HashMap<String, Glyph>> = OnceLock::new();
    GLYPHS.get_or_init(|| {
        let source: HashMap<String, SourceGlyph> =
            serde_json::from_str(SOURCE)
                .inspect_err(|error| tracing::error!(%error, "Could not read the bundled icons"))
                .unwrap_or_default();
        source
            .into_iter()
            .filter_map(|(name, glyph)| {
                let layers = glyph.paths.into_iter().map(layer).collect::<Result<_, _>>();
                let layers = layers
                    .inspect_err(|error| tracing::error!(%name, %error, "Could not read a bundled icon"))
                    .ok()?;
                Some((name, Arc::new(IconGlyph { layers })))
            })
            .collect()
    })
}

fn layer(part: SourcePath) -> Result<IconLayer, kurbo::SvgParseError> {
    let bez = kurbo::BezPath::from_svg(&part.d)?;
    let stroke = part.stroke_width.map(|width| {
        let mut stroke = Stroke { width, ..Stroke::default() };
        if part.round_cap {
            stroke.cap = LineCap::Round;
        }
        if part.round_join {
            stroke.join = LineJoin::Round;
        }
        stroke
    });
    Ok(IconLayer {
        path: Arc::new(to_path(&bez)),
        fill_rule: if part.even_odd { FillRule::EvenOdd } else { FillRule::NonZero },
        stroke,
    })
}

fn glyph(name: &str) -> Glyph {
    library().get(name).cloned().unwrap_or_else(|| Arc::new(IconGlyph { layers: Vec::new() }))
}

macro_rules! glyphs {
    ($($name:ident),+ $(,)?) => {
        $(pub fn $name() -> Glyph { glyph(stringify!($name)) })+

        #[cfg(test)]
        const NAMES: &[&str] = &[$(stringify!($name)),+];
    };
}

glyphs! {
    house, compass, bookmark, users, search, puzzle, settings,
    arrow_left, chevron_left, chevron_right, chevron_up, chevron_down,
    play, pause, rewind, fast_forward, skip_forward, volume_2, volume_x,
    maximize, minimize, audio_lines, captions, gauge, sun, type_,
    download, trash_2, folder_open, rotate_ccw, check, x, plus, minus,
    log_in, message_square, window_maximize, window_restore, more_horizontal,
    copy, eye, eye_closed, lock, crown, eraser, playlist, check_circle,
    close_circle, pause_circle, play_circle, clock_circle,
    microphone, headphones, pen, phone, end_call,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_is_bundled_and_draws_something() {
        for name in NAMES {
            assert!(library().get(*name).is_some_and(|glyph| !glyph.layers.is_empty()), "{name}");
        }
    }
}
