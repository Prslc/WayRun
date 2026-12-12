use crate::view::Body;

use super::{DrawCtx, RowBody, draw_row};

pub(super) fn draw_list(ctx: &mut DrawCtx) {
    let Body::List(list) = &ctx.frame.body else {
        return;
    };
    for slot in list
        .rows
        .slots(ctx.frame, list.preview.is_some(), list.motion, ctx.now)
    {
        let row = slot.row;
        let body = RowBody {
            rect: slot.rect,
            alpha: slot.alpha,
            selected: slot.index == list.selected,
            hovered: list.hovered == Some(slot.index),
            icon: row.icon,
            icon_tint: None,
            icon_shape: row.icon_clip,
            title: row.title,
            bold: true,
            summary: row.summary,
            default_marker: false,
            expand: false,
        };
        draw_row(ctx, &body);
    }
}
