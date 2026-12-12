use std::time::Instant;

use tiny_skia::Pixmap;

use crate::geom::Rect;
use crate::icons::IconCache;
use crate::markdown::MarkdownCache;
use crate::text::TextEngine;
use crate::view::{Body, Frame};

use super::DrawCtx;
use super::canvas::Canvas;
use super::{card, field, footer, list, loading, panel, preview};

pub fn draw(
    pixmap: &mut Pixmap,
    frame: &Frame<'_>,
    text: &mut TextEngine,
    markdown: &mut MarkdownCache,
    icons: &mut IconCache,
    now: Instant,
    full: bool,
) -> (Rect, Rect) {
    let timing = frame.timing;
    let mut marks: Vec<(&str, Instant)> = Vec::new();
    let mut mark = |name: &'static str| {
        if timing {
            marks.push((name, Instant::now()));
        }
    };
    mark("start");
    icons.begin_frame();
    let mut ctx = DrawCtx {
        canvas: Canvas { scale: frame.scale },
        pixmap,
        text,
        icons,
        markdown,
        now,
        frame,
    };

    let surface = ctx.frame.surface;
    let layout = ctx.frame.layout;
    let dim_rgb = ctx.frame.dim_color();
    let card = layout.card_rect(surface, ctx.frame.card_h);

    let dim = ctx.frame.dim_alpha();
    let (repaint, paint) = frame.repaint_bounds(now);
    if full {
        ctx.canvas.fill_all(
            ctx.pixmap,
            [
                dim_rgb[0],
                dim_rgb[1],
                dim_rgb[2],
                (dim * 255.0).round() as u8,
            ],
        );
    } else {
        ctx.canvas.restore_dim(ctx.pixmap, repaint, dim, dim_rgb);
    }
    mark("clear");

    card::draw(&mut ctx);
    mark("card");
    let field_rect = layout.field_rect(surface);
    field::draw_magnifier(&mut ctx, field_rect);
    field::draw_query(&mut ctx, field_rect);
    mark("query");

    match &ctx.frame.body {
        Body::Loading {
            elapsed: Some(elapsed),
        } => loading::draw(&mut ctx, *elapsed),
        Body::Loading { elapsed: None } => {}
        Body::Panel(_) => panel::draw_actions(&mut ctx),
        Body::List(view) if !view.rows.is_empty() => {
            let preview = view.preview;
            list::draw_list(&mut ctx);
            if let Some(preview) = preview {
                preview::draw_preview(&mut ctx, &preview);
            }
        }
        Body::List(_) => {}
    }
    mark("list");

    if !matches!(frame.body, Body::Loading { .. })
        && layout.footer
        && layout.footer_fits(ctx.frame.card_h)
    {
        footer::draw_footer(&mut ctx);
        mark("footer");
    }

    // A growing payload lays rows out immediately while the height animates, so
    // the band below the card's bottom belongs to the backdrop.
    let resting = layout.card_top(surface) + ctx.frame.content_h;
    let bottom = card.y + card.h;
    let mut band = None;
    if bottom < resting {
        if full {
            ctx.canvas
                .restore_dim_below(ctx.pixmap, bottom, surface, dim, dim_rgb);
        } else {
            let overflow = Rect {
                y: bottom,
                h: repaint.bottom() - bottom,
                ..repaint
            };
            ctx.canvas.restore_dim(ctx.pixmap, overflow, dim, dim_rgb);
        }
        band = Some(bottom);
    }

    if timing && marks.len() > 1 {
        let mut previous = marks[0].1;
        let mut line = String::from("wayrun: draw");
        for (name, at) in &marks[1..] {
            line.push_str(&format!(" {}={:?}", name, at.duration_since(previous)));
            previous = *at;
        }
        line.push_str(&format!(
            " total={:?}",
            marks[marks.len() - 1].1.duration_since(marks[0].1)
        ));
        if let Some(bottom) = band {
            line.push_str(&format!(" reflow_band_from={bottom}"));
        }
        eprintln!("{line}");
    }
    (repaint, paint)
}

#[cfg(test)]
mod tests {
    use super::super::canvas::dim_u8;
    use super::*;
    use crate::view::test_frame;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use tiny_skia::Color;

    /// A cache whose queue nobody drains: these frames draw no icons.
    fn idle_icons() -> IconCache {
        let (jobs, _queued) = mpsc::channel();
        IconCache::new(jobs)
    }

    #[test]
    fn a_markdown_preview_paints_structured_text() {
        use crate::view::{ListView, PreviewView, RowView, RowWindow};

        let mut frame = test_frame((1600, 1080));
        let rows = [RowView {
            title: "note",
            ..RowView::default()
        }];
        frame.body = Body::List(ListView {
            rows: RowWindow::new(&rows, 0, &frame.layout, |row| *row),
            motion: &[],
            selected: 0,
            hovered: None,
            preview: Some(PreviewView::Markdown {
                text: "# Title\n\n**bold** and `code`\n\n- one\n- two",
            }),
        });
        frame.card_h = frame.layout.content_h(frame.layout.max_rows);
        frame.content_h = frame.card_h;

        let pixmap = render(&frame);
        let (band_x, band_w) = frame.layout.preview_band(frame.surface);
        let top = frame.layout.rows_top(frame.surface) + 4.0;
        let mut colours = HashSet::new();
        for y in (top as u32)..((top + 100.0) as u32) {
            for x in (band_x as u32)..((band_x + band_w) as u32) {
                let pixel = pixmap.pixel(x, y).unwrap();
                colours.insert((pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()));
            }
        }
        assert!(colours.len() > 10, "the pane painted text over its fill");
    }

    fn render(frame: &Frame<'_>) -> Pixmap {
        let mut pixmap = Pixmap::new(frame.surface.0, frame.surface.1).unwrap();
        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        draw(
            &mut pixmap,
            frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            true,
        );
        pixmap
    }

    #[test]
    fn loading_animates_below_the_field_with_the_footer_hidden() {
        use std::time::Duration;

        let mut frame = test_frame((840, 500));
        frame.layout.footer = false;
        frame.card_h = frame.layout.content_h(2);
        frame.content_h = frame.card_h;
        frame.body = Body::Loading { elapsed: None };
        let waiting = render(&frame);
        frame.body = Body::Loading {
            elapsed: Some(Duration::ZERO),
        };
        let first = render(&frame);
        frame.body = Body::Loading {
            elapsed: Some(Duration::from_millis(430)),
        };
        let next = render(&frame);
        let top = frame.layout.rows_top(frame.surface) as usize * frame.surface.0 as usize;
        assert_eq!(&first.pixels()[..top], &next.pixels()[..top]);
        assert_ne!(&waiting.pixels()[top..], &first.pixels()[top..]);
        assert_ne!(&first.pixels()[top..], &next.pixels()[top..]);
    }

    #[test]
    fn a_hidden_footer_draws_no_hints() {
        use crate::geom::{FOOTER_H, PAD};

        let mut frame = test_frame((1600, 1080));
        frame.card_h = frame.layout.content_h(0);
        frame.content_h = frame.card_h;
        frame.footer.rows = 3;
        frame.footer.query_empty = false;

        let layout = frame.layout;
        let x = (layout.card_x(frame.surface) + PAD + 3.0) as u32;
        let top = layout.card_top(frame.surface) + frame.card_h - PAD - FOOTER_H;
        let y = (top + FOOTER_H / 2.0) as u32;

        let shown = render(&frame).pixel(x, y).unwrap();
        frame.layout.footer = false;
        let hidden = render(&frame).pixel(x, y).unwrap();
        assert_ne!(
            (shown.red(), shown.green(), shown.blue()),
            (hidden.red(), hidden.green(), hidden.blue()),
            "the footer's keycap chip goes with it"
        );
    }

    #[test]
    fn a_compact_card_draws_no_footer() {
        use crate::geom::{FOOTER_H, PAD};

        let mut frame = test_frame((1600, 1080));
        frame.card_h = frame.layout.empty_h();
        frame.content_h = frame.card_h;
        frame.footer.rows = 3;
        frame.footer.query_empty = false;

        // Where the footer would land on the still-compact card.
        let layout = frame.layout;
        let x = (layout.card_x(frame.surface) + PAD + 3.0) as u32;
        let top = layout.card_top(frame.surface) + frame.card_h - PAD - FOOTER_H;
        let y = (top + FOOTER_H / 2.0) as u32;

        let with_hints = render(&frame).pixel(x, y).unwrap();
        frame.footer.rows = 0;
        frame.footer.query_empty = true;
        let bare = render(&frame).pixel(x, y).unwrap();
        assert_eq!(
            (with_hints.red(), with_hints.green(), with_hints.blue()),
            (bare.red(), bare.green(), bare.blue()),
            "the footer waits for the card to grow"
        );
    }

    #[test]
    fn the_base_fill_is_the_dim_with_no_clear_under_it() {
        let frame = test_frame((64, 64));

        let mut pixmap = Pixmap::new(64, 64).unwrap();
        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            true,
        );

        // Above the card only the dim exists; a clear under the dim would show
        // up as alpha 0.
        let pixel = pixmap.pixel(0, 0).unwrap();
        assert_eq!(pixel.alpha(), dim_u8(), "the dim is the base");
        assert_eq!((pixel.red(), pixel.green(), pixel.blue()), (0, 0, 0));
    }

    #[test]
    fn a_wider_hairline_paints_inside_the_card_edge() {
        let mut frame = test_frame((1600, 1080));
        frame.surfaces.hairline = [255, 0, 0, 255];
        frame.surfaces.hairline_width = 4.0;

        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        let mut pixmap = Pixmap::new(1600, 1080).unwrap();
        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            true,
        );

        let x = frame.layout.card_x(frame.surface);
        let y = frame.layout.card_top(frame.surface) + frame.card_h / 2.0;
        let edge = pixmap.pixel((x + 1.0) as u32, y as u32).unwrap();
        assert_eq!((edge.red(), edge.green(), edge.blue()), (255, 0, 0));
        // The fill starts where the ring ends, so the ring is not blended
        // over the translucent card.
        let inside = pixmap.pixel((x + 5.0) as u32, y as u32).unwrap();
        assert_ne!((inside.red(), inside.green(), inside.blue()), (255, 0, 0));
    }

    #[test]
    fn settled_frames_do_not_accumulate_the_hairline() {
        let mut frame = test_frame((1600, 1080));
        // A half-pixel card top puts the hairline's outer rim on the pixel row
        // just above the card rect. A settled repaint must clear that row too.
        frame.layout = frame.layout.shifted(0.5);
        frame.surfaces.hairline = [255, 255, 255, 32];
        frame.surfaces.hairline_width = 0.5;

        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        let mut pixmap = Pixmap::new(1600, 1080).unwrap();
        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            true,
        );
        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            false,
        );

        let x =
            (frame.layout.card_x(frame.surface) + frame.layout.card_w(frame.surface) / 2.0) as u32;
        let y = frame.layout.card_top(frame.surface) as u32;
        let once = pixmap.pixel(x, y).unwrap();

        for _ in 0..7 {
            draw(
                &mut pixmap,
                &frame,
                &mut text,
                &mut markdown,
                &mut icons,
                Instant::now(),
                false,
            );
        }
        let after = pixmap.pixel(x, y).unwrap();
        assert_eq!(
            (after.red(), after.green(), after.blue(), after.alpha()),
            (once.red(), once.green(), once.blue(), once.alpha()),
            "the hairline rim gains alpha on every settled repaint"
        );
    }

    #[test]
    fn a_settled_repaint_only_touches_the_card_rectangle() {
        let frame = test_frame((1600, 1080));

        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        let mut pixmap = Pixmap::new(1600, 1080).unwrap();
        // A sentinel everywhere: a region repaint must leave the backdrop alone.
        pixmap.fill(Color::from_rgba8(255, 0, 255, 255));

        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            false,
        );

        // A point outside the card keeps the sentinel untouched.
        let outside = pixmap.pixel(0, 0).unwrap();
        assert_eq!((outside.red(), outside.blue()), (255, 255), "outside");

        // A point inside the card was restored to the dim and painted over, so
        // it can no longer be the sentinel.
        let inside = pixmap
            .pixel(
                (frame.layout.card_x(frame.surface) + frame.layout.card_w(frame.surface) / 2.0)
                    as u32,
                (frame.layout.card_top(frame.surface) + 10.0) as u32,
            )
            .unwrap();
        assert_ne!((inside.red(), inside.green(), inside.blue()), (255, 0, 255));
    }

    #[test]
    fn a_settled_shrink_erases_the_old_cards_rows() {
        let mut frame = test_frame((1600, 1080));
        let card_h = frame.content_h;
        // The previous card was 200px taller than the current one.
        frame.last_paint = Some(frame.layout.card_rect(frame.surface, card_h + 200.0));

        let mut text = TextEngine::with_family("Source Han Sans CN".to_string());
        let mut markdown = MarkdownCache::default();
        let mut icons = idle_icons();
        let mut pixmap = Pixmap::new(1600, 1080).unwrap();
        pixmap.fill(Color::from_rgba8(255, 0, 255, 255));

        draw(
            &mut pixmap,
            &frame,
            &mut text,
            &mut markdown,
            &mut icons,
            Instant::now(),
            false,
        );

        // Below the current card but inside the old one: the dim, not the
        // sentinel and not a leftover row.
        let y = (frame.layout.card_top(frame.surface) + card_h + 100.0) as u32;
        let pixel = pixmap.pixel(800, y).unwrap();
        assert_ne!(
            (pixel.red(), pixel.green(), pixel.blue()),
            (255, 0, 255),
            "the old card's rows were erased"
        );
    }

    #[test]
    fn regional_animation_frames_match_full_redraws_at_fractional_scale() {
        use std::time::Duration;

        use crate::present::RowMotion;
        use crate::view::{ListView, PreviewView, RowView, RowWindow};

        let now = Instant::now();
        let titles: Vec<_> = (0..5).map(|i| format!("Result {i}")).collect();
        let motion = [252.0, -148.0].map(|offset| {
            Some(RowMotion {
                offset,
                alpha: 0.6,
                started: now,
            })
        });
        for scale in [1.0, 1.25, 1.5] {
            let mut frame = test_frame((1000, 576));
            frame.scale = scale;
            frame.surfaces.dim = [32, 48, 64, 89];
            let new_pixmap =
                || Pixmap::new((1000.0 * scale) as u32, (576.0 * scale) as u32).unwrap();
            let mut retained = new_pixmap();
            let mut full = new_pixmap();
            let mut text = TextEngine::default();
            let mut markdown = MarkdownCache::default();
            let mut icons = idle_icons();
            let tall = frame.layout.content_h(5);
            for (i, (height, count, preview)) in [
                (frame.layout.empty_h(), 0, None),
                (186.3, 5, None),
                (
                    289.7,
                    5,
                    Some(PreviewView::Text {
                        text: "A preview with\nseveral lines.",
                    }),
                ),
                (
                    tall,
                    3,
                    Some(PreviewView::Markdown {
                        text: "# Heading\n\n**Bold**",
                    }),
                ),
                (244.2, 1, None),
                (frame.layout.empty_h(), 0, None),
            ]
            .into_iter()
            .enumerate()
            {
                frame.card_h = height;
                frame.content_h = if preview.is_some() {
                    tall
                } else if count == 0 {
                    height
                } else {
                    frame.layout.content_h(count)
                };
                frame.body = Body::List(ListView {
                    rows: RowWindow::new(&titles[..count], 0, &frame.layout, |title| RowView {
                        title,
                        summary: Some("Result summary"),
                        ..RowView::default()
                    }),
                    motion: &motion,
                    selected: 0,
                    hovered: None,
                    preview,
                });
                let tick = now + Duration::from_millis(i as u64 * 16);
                let (_, paint) = draw(
                    &mut retained,
                    &frame,
                    &mut text,
                    &mut markdown,
                    &mut icons,
                    tick,
                    i == 0,
                );
                draw(
                    &mut full,
                    &frame,
                    &mut text,
                    &mut markdown,
                    &mut icons,
                    tick,
                    true,
                );
                let mismatch = retained
                    .pixels()
                    .iter()
                    .zip(full.pixels())
                    .position(|(a, b)| a != b);
                assert_eq!(
                    mismatch.map(|at| (
                        at % retained.width() as usize,
                        at / retained.width() as usize
                    )),
                    None,
                    "scale {scale}, frame {i}"
                );
                frame.last_paint = Some(paint);
            }
        }
    }
}
