use std::f32::consts::TAU;
use std::time::Duration;

use cosmic_text::Weight;
use rust_i18n::t;
use tiny_skia::{LineCap, PathBuilder, Stroke, Transform};

use super::DrawCtx;
use super::canvas::Canvas;
use crate::geom::PAD;
use crate::theme::tint;

pub(super) fn draw(ctx: &mut DrawCtx, elapsed: Duration) {
    let frame = ctx.frame;
    let canvas = ctx.canvas;
    let card = frame.layout.card_rect(frame.surface, frame.card_h);
    let top = frame.layout.rows_top(frame.surface);
    let height = card.bottom() - PAD - top;
    let size = frame.font.summary();
    let radius = 8.0;
    let gap = 10.0;
    let label = ctx.text.fit(
        &t!("footer.searching"),
        canvas.px(size),
        Weight::NORMAL,
        canvas.px((card.w - 2.0 * PAD - 2.0 * radius - gap).max(0.0)),
    );
    let label_h = canvas.unpx(label.height);
    if height < label_h.max(20.0) {
        return;
    }
    let x = card.x + (card.w - canvas.unpx(label.width) - gap) / 2.0;
    let y = top + height / 2.0;
    let alpha = ((height - label_h.max(20.0)) / 10.0).min(1.0);
    ctx.text.draw(
        ctx.pixmap,
        &label,
        frame.fade_rgba_scaled(frame.surfaces.muted, alpha),
        canvas.px(x + radius + gap),
        canvas.px(y - label_h / 2.0),
        None,
    );

    let phase = elapsed.as_secs_f32() * TAU / 1.6;
    let sweep = (0.46 - 0.27 * phase.cos()) * TAU;
    let start = phase * 2.0 - sweep / 2.0;
    let mut arc = PathBuilder::new();
    for step in 0..=32 {
        let angle = start + sweep * step as f32 / 32.0;
        let px = canvas.px(x + radius * angle.cos());
        let py = canvas.px(y + radius * angle.sin());
        if step == 0 {
            arc.move_to(px, py);
        } else {
            arc.line_to(px, py);
        }
    }
    let stroke = Stroke {
        width: canvas.px(2.5),
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    let color = frame.fade_rgba(tint(frame.theme.primary, alpha));
    if let Some(path) = arc.finish() {
        ctx.pixmap.stroke_path(
            &path,
            &Canvas::paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}
