use crate::view::Body;

use super::row;
use super::{DrawCtx, RowBody, draw_row};

/// The action panel (Shift+Enter): the row's secondary commands in the list
/// band. The parent row or group title is drawn by the footer.
pub(super) fn draw_actions(ctx: &mut DrawCtx) {
    let Body::Panel(panel) = &ctx.frame.body else {
        return;
    };
    let icon_tint = row::action_icon_tint(ctx.frame);

    // The dot marks the entry the row's Enter runs: the remembered default, or
    // the row's own command while none is remembered.
    for slot in panel.actions.slots(ctx.frame, false, &[], ctx.now) {
        let action = slot.row;
        let body = RowBody {
            rect: slot.rect,
            alpha: slot.alpha,
            selected: slot.index == panel.selected,
            hovered: panel.hovered == Some(slot.index),
            icon: action.icon,
            icon_tint: Some(icon_tint),
            icon_shape: action.icon_clip,
            title: action.title,
            bold: false,
            summary: None,
            default_marker: panel.marked == Some(slot.index),
            expand: action.expand,
        };
        draw_row(ctx, &body);
    }
}
