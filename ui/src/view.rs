use std::time::Instant;

use crate::config::FontConfig;
use crate::geom::{AA_PAD, Layout, MAX_ROWS, Rect};
use crate::icons::IconClip;
use crate::present::RowMotion;
use crate::theme::{Surfaces, Theme};

/// What the field draws: the query, its caret and composition state.
pub struct FieldView<'a> {
    pub query: &'a str,
    /// A byte index into `query`, always on a char boundary.
    pub caret: usize,
    pub selection: Option<(usize, usize)>,
    pub preedit: Option<&'a str>,
    pub caret_visible: bool,
}

#[derive(Clone, Copy, Default)]
pub struct RowView<'a> {
    pub title: &'a str,
    pub summary: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub icon_clip: IconClip,
    pub expand: bool,
}

/// Only visible rows are projected. Indices still refer to the full list so
/// selection, motion and hover agree when the window scrolls.
#[derive(Default)]
pub struct RowWindow<'a> {
    first: usize,
    len: usize,
    rows: [RowView<'a>; MAX_ROWS],
}

impl<'a> RowWindow<'a> {
    pub fn new<T>(
        items: &'a [T],
        first: usize,
        layout: &Layout,
        project: impl Fn(&'a T) -> RowView<'a>,
    ) -> Self {
        let len = items
            .len()
            .saturating_sub(first)
            .min(layout.max_rows)
            .min(MAX_ROWS);
        let mut rows = [RowView::default(); MAX_ROWS];
        for (offset, row) in rows[..len].iter_mut().enumerate() {
            *row = project(&items[first + offset]);
        }
        Self { first, len, rows }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, RowView<'a>)> + '_ {
        self.rows[..self.len]
            .iter()
            .copied()
            .enumerate()
            .map(|(offset, row)| (self.first + offset, row))
    }

    pub(crate) fn first(&self) -> usize {
        self.first
    }
}

pub struct ListView<'a> {
    pub rows: RowWindow<'a>,
    pub motion: &'a [Option<RowMotion>],
    pub selected: usize,
    pub hovered: Option<usize>,
    /// The selected row's split-view payload, when there is one.
    pub preview: Option<PreviewView<'a>>,
}

/// What the split view shows beside the list.
#[derive(Clone, Copy)]
pub enum PreviewView<'a> {
    Image { path: &'a str },
    Text { text: &'a str },
    Markdown { text: &'a str },
}

/// The action panel that replaces the list.
pub struct PanelView<'a> {
    pub actions: RowWindow<'a>,
    pub selected: usize,
    pub hovered: Option<usize>,
    /// The entry the row's `Enter` runs, dotted.
    pub marked: Option<usize>,
}

pub enum Body<'a> {
    List(ListView<'a>),
    Panel(PanelView<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendIssue {
    SearchTimeout,
    QueueFull,
}

/// The footer's content and the hints its state selects.
#[derive(Default)]
pub struct FooterView<'a> {
    pub rows: usize,
    pub action_count: usize,
    pub query_empty: bool,
    pub panel: bool,
    /// A search is in flight; the footer holds its no-match note.
    pub searching: bool,
    /// A search has been in flight past the delay; the footer says so.
    pub loading: bool,
    pub backend_issue: Option<BackendIssue>,
    pub has_actions: bool,
    pub can_default: bool,
    pub saving_default: bool,
    pub default_unconfirmed: bool,
    pub is_default: bool,
    pub effective_label: Option<&'a str>,
    /// The open panel's row or group title; the footer draws it at the right.
    pub panel_title: Option<&'a str>,
}

/// One frame, fully resolved: the renderer reads nothing else.
pub struct Frame<'a> {
    pub surface: (u32, u32),
    pub scale: f32,
    pub timing: bool,
    /// The layout a frame draws with, entrance offset included.
    pub layout: Layout,
    pub card_h: f32,
    /// The card's resting height, for the reflow band below a growing card.
    pub content_h: f32,
    pub last_paint: Option<Rect>,
    /// The entrance fade, already eased.
    pub opacity: f32,
    pub theme: Theme,
    pub surfaces: Surfaces,
    pub font: FontConfig,
    pub field: FieldView<'a>,
    pub body: Body<'a>,
    pub footer: FooterView<'a>,
}

impl Frame<'_> {
    pub(crate) fn repaint_bounds(&self, now: Instant) -> (Rect, Rect) {
        let mut paint = self
            .layout
            .card_rect(self.surface, self.card_h.max(self.content_h));
        if let Body::List(list) = &self.body {
            for (index, _) in list.rows.iter() {
                if let Some(Some(motion)) = list.motion.get(index) {
                    let mut row = self.layout.row_rect(
                        self.surface,
                        list.preview.is_some(),
                        index,
                        list.rows.first(),
                    );
                    row.y += motion.sample(now).1;
                    paint = paint.union(row);
                }
            }
        }
        let repaint = self.last_paint.map_or(paint, |last| last.union(paint));
        (repaint.inflate(AA_PAD), paint)
    }

    /// A card-content colour at `alpha`, scaled by the entrance fade: the whole
    /// card arrives as one unit and the first frame really is invisible.
    fn fade(&self, color: [u8; 3], alpha: f32) -> [u8; 4] {
        [
            color[0],
            color[1],
            color[2],
            ((alpha * self.opacity).clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    }

    /// A resolved surface colour, whose own inline alpha rides the entrance.
    pub fn fade_rgba(&self, color: [u8; 4]) -> [u8; 4] {
        self.fade([color[0], color[1], color[2]], color[3] as f32 / 255.0)
    }

    /// [`Self::fade_rgba`] with a per-row alpha on top of the entrance.
    pub fn fade_rgba_scaled(&self, color: [u8; 4], scale: f32) -> [u8; 4] {
        self.fade(
            [color[0], color[1], color[2]],
            color[3] as f32 / 255.0 * scale,
        )
    }

    /// The backdrop dim's alpha (0 → the surface's alpha), not a progress fraction.
    pub fn dim_alpha(&self) -> f32 {
        (self.surfaces.dim[3] as f32 / 255.0) * self.opacity
    }

    /// The backdrop dim's colour, its alpha handled by [`Self::dim_alpha`].
    pub fn dim_color(&self) -> [u8; 3] {
        [
            self.surfaces.dim[0],
            self.surfaces.dim[1],
            self.surfaces.dim[2],
        ]
    }

    /// The muted text alpha, shared by the `fg`-tinted hints and the `primary`
    /// `⏎` markers, which take the same alpha over a different role.
    pub fn muted_alpha(&self) -> f32 {
        self.surfaces.muted[3] as f32 / 255.0
    }
}

#[cfg(test)]
pub(crate) fn test_frame(surface: (u32, u32)) -> Frame<'static> {
    let layout = Layout::default();
    let theme = Theme::default();
    Frame {
        surface,
        scale: 1.0,
        timing: false,
        layout,
        card_h: layout.empty_h(),
        content_h: layout.empty_h(),
        last_paint: None,
        opacity: 1.0,
        theme,
        surfaces: Surfaces::resolve(
            theme,
            &Default::default(),
            &Default::default(),
            crate::config::Mode::Dark,
        ),
        font: FontConfig::default(),
        field: FieldView {
            query: "",
            caret: 0,
            selection: None,
            preedit: None,
            caret_visible: true,
        },
        body: Body::List(ListView {
            rows: RowWindow::default(),
            motion: &[],
            selected: 0,
            hovered: None,
            preview: None,
        }),
        footer: FooterView::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_visible_items_are_projected_even_when_the_list_shrinks() {
        let layout = Layout {
            max_rows: 2,
            ..Layout::default()
        };
        let items = [None, Some("a"), Some("b"), None];
        let project = |item: &Option<&'static str>| RowView {
            title: item.expect("outside the window"),
            ..RowView::default()
        };
        let rows = RowWindow::new(&items, 1, &layout, project);
        let mut visible = rows.iter().map(|(index, row)| (index, row.title));
        assert_eq!(visible.next(), Some((1, "a")));
        assert_eq!(visible.next(), Some((2, "b")));
        assert_eq!(visible.next(), None);
        assert!(RowWindow::new(&items[..1], 2, &layout, project).is_empty());
        assert!(RowWindow::new(&[], 0, &layout, project).is_empty());
    }
}
