// SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
// SPDX-License-Identifier: GPL-3.0-or-later

//! Which rows of the article view changed between two frames, from the
//! drawing commands Blitz recorded for each.
//!
//! Painting the whole view takes most of a frame's time at large sizes,
//! and nearly all of it is the renderer's, not Blitz's: recording the
//! commands is cheap. So each frame is recorded, and when the frame
//! buffer still holds an earlier frame, only the rows between the first
//! and the last command that differ are painted again.
//!
//! The same commands paint the same pixels, and a command paints only
//! within its bounds (below); a layer only within its clip. Filters (a
//! blur, say) reach beyond them, so a frame with a filtered layer is
//! painted whole.

use std::ops::Range;

use anyrender::recording::RenderCommand;
use kurbo::{Rect, Shape};

/// What changed between two frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    /// Nothing visible.
    None,
    /// The rows in the range, in physical pixels.
    Rows(Range<u32>),
    /// Possibly everything.
    All,
}

/// What changed from `old` to `new` in a view `height` pixels high.
pub fn damage(old: &[RenderCommand], new: &[RenderCommand], height: u32) -> Damage {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return Damage::None;
    }
    if has_filters(old) || has_filters(new) {
        return Damage::All;
    }
    let (old, new) = (&old[prefix..], &new[prefix..]);
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old, new) = (&old[..old.len() - suffix], &new[..new.len() - suffix]);
    let mut changed: Option<Rect> = None;
    for command in old.iter().chain(new) {
        if let Some(bounds) = bounds(command) {
            changed = Some(changed.map_or(bounds, |c| c.union(bounds)));
        }
    }
    // Only layers popped: unexpected, as their pushes would differ too.
    let Some(changed) = changed else {
        return Damage::All;
    };
    // A pixel more on each side for anti-aliasing.
    let top = (changed.y0.floor() - 1.0).clamp(0.0, f64::from(height)) as u32;
    let bottom = (changed.y1.ceil() + 1.0).clamp(0.0, f64::from(height)) as u32;
    if top >= bottom {
        Damage::None
    } else {
        Damage::Rows(top..bottom)
    }
}

/// Whether `commands` has a layer with a filter, which can spread a
/// change beyond its bounds.
fn has_filters(commands: &[RenderCommand]) -> bool {
    commands.iter().any(|command| {
        matches!(command, RenderCommand::PushLayer(layer)
            if layer.filter.is_some() || layer.backdrop_filter.is_some())
    })
}

/// The area `command` can paint in, in the view's pixels; `None` for
/// popping a layer.
pub fn bounds(command: &RenderCommand) -> Option<Rect> {
    let (transform, local) = match command {
        RenderCommand::PushLayer(layer) => (layer.transform, layer.clip.bounding_box()),
        RenderCommand::PushClipLayer(clip) => (clip.transform, clip.clip.bounding_box()),
        RenderCommand::PushMaskLayer(mask) => (mask.transform, mask.clip.bounding_box()),
        RenderCommand::PopLayer => return None,
        RenderCommand::Fill(fill) => (fill.transform, fill.shape.bounding_box()),
        RenderCommand::Stroke(stroke) => {
            // A miter can reach `miter_limit` half widths out.
            let reach = stroke.style.width / 2.0 * stroke.style.miter_limit.max(1.0);
            (
                stroke.transform,
                stroke.shape.bounding_box().inflate(reach, reach),
            )
        }
        RenderCommand::GlyphRun(run) => (run.transform, glyph_bounds(run)?),
        RenderCommand::BoxShadow(shadow) => {
            let reach = shadow.spread.max(0.0) + 3.0 * shadow.std_dev;
            let rect = shadow.box_shape.rect;
            (
                shadow.transform,
                rect.union(rect.inflate(reach, reach) + shadow.offset),
            )
        }
    };
    Some(transform.transform_rect_bbox(local))
}

/// The glyphs' positions with an em and a half around them: enough for
/// ascenders, descenders and accents, slanted or emboldened.
fn glyph_bounds(run: &anyrender::recording::GlyphRunCommand) -> Option<Rect> {
    let mut glyphs = run.glyphs.iter();
    let first = glyphs.next()?;
    let start = Rect::new(
        f64::from(first.x),
        f64::from(first.y),
        f64::from(first.x),
        f64::from(first.y),
    );
    let rect = glyphs.fold(start, |rect, glyph| {
        rect.union_pt(kurbo::Point::new(f64::from(glyph.x), f64::from(glyph.y)))
    });
    let reach = f64::from(run.font_size) * 1.5;
    Some(rect.inflate(reach, reach))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::filters::FilterEffect;
    use anyrender::recording::{FillCommand, LayerCommand};
    use anyrender::{AntiAliasing, Filter, Paint};
    use kurbo::Affine;
    use peniko::{BlendMode, Color, Fill};
    use std::sync::Arc;

    fn fill(y0: f64, y1: f64, color: Color) -> RenderCommand {
        RenderCommand::Fill(FillCommand {
            fill: Fill::NonZero,
            transform: Affine::IDENTITY,
            brush: Paint::Solid(color),
            brush_transform: None,
            shape: Rect::new(10.0, y0, 20.0, y1).into_path(0.1),
            anti_aliasing: AntiAliasing::Enabled,
        })
    }

    fn layer(filter: Option<Arc<Filter>>) -> RenderCommand {
        RenderCommand::PushLayer(LayerCommand {
            fill: Fill::NonZero,
            blend: BlendMode::default(),
            alpha: 1.0,
            transform: Affine::IDENTITY,
            clip: Rect::new(0.0, 0.0, 100.0, 100.0).into_path(0.1),
            filter,
            backdrop_filter: None,
        })
    }

    const RED: Color = Color::from_rgb8(255, 0, 0);
    const BLUE: Color = Color::from_rgb8(0, 0, 255);

    #[test]
    fn the_same_commands_change_nothing() {
        let frame = [fill(0.0, 10.0, RED), fill(50.0, 60.0, BLUE)];
        assert_eq!(damage(&frame, &frame, 100), Damage::None);
    }

    #[test]
    fn a_changed_command_damages_its_rows() {
        let old = [
            fill(0.0, 10.0, RED),
            fill(50.0, 60.0, RED),
            fill(80.0, 90.0, RED),
        ];
        let new = [
            fill(0.0, 10.0, RED),
            fill(50.0, 60.0, BLUE),
            fill(80.0, 90.0, RED),
        ];
        assert_eq!(damage(&old, &new, 100), Damage::Rows(49..61));
    }

    #[test]
    fn added_and_removed_commands_damage_their_rows() {
        let old = [fill(0.0, 10.0, RED), fill(80.0, 90.0, RED)];
        let new = [
            fill(0.0, 10.0, RED),
            fill(30.0, 40.0, BLUE),
            fill(80.0, 90.0, RED),
        ];
        assert_eq!(damage(&old, &new, 100), Damage::Rows(29..41));
        assert_eq!(damage(&new, &old, 100), Damage::Rows(29..41));
    }

    #[test]
    fn everything_between_the_first_and_last_change_is_damaged() {
        let old = [
            fill(0.0, 10.0, RED),
            fill(40.0, 50.0, RED),
            fill(80.0, 90.0, RED),
        ];
        let new = [
            fill(0.0, 10.0, BLUE),
            fill(40.0, 50.0, RED),
            fill(80.0, 90.0, BLUE),
        ];
        assert_eq!(damage(&old, &new, 100), Damage::Rows(0..91));
    }

    #[test]
    fn rows_are_limited_to_the_view() {
        let old = [fill(-20.0, 10.0, RED)];
        let new = [fill(-20.0, 10.0, BLUE)];
        assert_eq!(damage(&old, &new, 100), Damage::Rows(0..11));
        let old = [fill(200.0, 210.0, RED)];
        let new = [fill(200.0, 210.0, BLUE)];
        assert_eq!(damage(&old, &new, 100), Damage::None);
    }

    #[test]
    fn a_change_in_a_frame_with_a_filter_damages_everything() {
        let blur = Some(Arc::new(Filter::single(
            FilterEffect::blur(4.0),
            Rect::new(0.0, 0.0, 100.0, 100.0),
        )));
        let old = [
            layer(blur.clone()),
            fill(0.0, 10.0, RED),
            RenderCommand::PopLayer,
        ];
        let new = [layer(blur), fill(0.0, 10.0, BLUE), RenderCommand::PopLayer];
        assert_eq!(damage(&old, &new, 100), Damage::All);
        assert_eq!(damage(&new, &new, 100), Damage::None);
    }

    #[test]
    fn a_changed_layer_damages_its_clip() {
        let old = [layer(None), fill(0.0, 10.0, RED), RenderCommand::PopLayer];
        let mut new = old.clone();
        if let RenderCommand::PushLayer(layer) = &mut new[0] {
            layer.alpha = 0.5;
        }
        assert_eq!(damage(&old, &new, 200), Damage::Rows(0..101));
    }
}
