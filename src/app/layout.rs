use ratatui::layout::Rect;

/// Minimum terminal width and height required to render the editor UI.
pub const MIN_TERMINAL_SIZE: u16 = 11;
/// Terminal rows reserved for editor chrome (2 top bar rows + 3 footer rows).
pub const EDITOR_CHROME_ROWS: u16 = 5;
/// Minimum editor area width retained when displaying the explorer sidebar.
pub(super) const MIN_EDITOR_AREA_WITH_EXPLORER: u16 = 12;
/// Minimum content width retained when displaying the explorer beside the init screen.
pub(super) const INIT_MIN_CONTENT_WIDTH: u16 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExplorerVisibility {
    Open,
    Closed,
}

#[must_use]
pub(super) fn explorer_width_for(total_width: u16, min_content_width: u16) -> u16 {
    let explorer_width = (total_width / 3)
        .clamp(20, 38)
        .min(total_width.saturating_sub(min_content_width));
    if explorer_width >= 14 {
        explorer_width
    } else {
        0
    }
}

/// Pure screen-geometry calculation for the editor view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EditorLayout {
    pub(super) top: Rect,
    pub(super) explorer: Option<Rect>,
    pub(super) gutter: Rect,
    pub(super) text: Rect,
    pub(super) footer: Rect,
}

impl EditorLayout {
    /// Gutter width for a document with `line_count` lines.
    ///
    /// The number column grows with the widest line number, with one leading
    /// padding column followed by the separator column. Small files keep the
    /// classic five-column gutter so the layout stays stable across most docs.
    #[must_use]
    pub(super) fn gutter_width_for_line_count(line_count: usize) -> u16 {
        let digits = crate::render::decimal_digits(line_count.max(1)).clamp(3, 10);
        u16::try_from(digits + 2).unwrap_or(12)
    }

    #[must_use]
    pub(super) fn compute(area: Rect, explorer: ExplorerVisibility, line_count: usize) -> Self {
        let top = Rect::new(area.x, area.y, area.width, 2);
        let middle_h = area.height.saturating_sub(EDITOR_CHROME_ROWS);
        let middle = Rect::new(area.x, area.y.saturating_add(2), area.width, middle_h);
        let footer = Rect::new(
            area.x,
            area.y.saturating_add(2).saturating_add(middle_h),
            area.width,
            3,
        );
        let (explorer, editor_area) = match explorer {
            ExplorerVisibility::Open => {
                let explorer_width =
                    explorer_width_for(middle.width, MIN_EDITOR_AREA_WITH_EXPLORER);
                if explorer_width > 0 {
                    (
                        Some(Rect::new(middle.x, middle.y, explorer_width, middle.height)),
                        Rect::new(
                            middle.x.saturating_add(explorer_width),
                            middle.y,
                            middle.width.saturating_sub(explorer_width),
                            middle.height,
                        ),
                    )
                } else {
                    (None, middle)
                }
            }
            ExplorerVisibility::Closed => (None, middle),
        };
        let gutter_width = Self::gutter_width_for_line_count(line_count).min(editor_area.width);
        let gutter = Rect::new(
            editor_area.x,
            editor_area.y,
            gutter_width,
            editor_area.height,
        );
        let text = Rect::new(
            editor_area.x.saturating_add(gutter_width),
            editor_area.y,
            editor_area.width.saturating_sub(gutter_width),
            editor_area.height,
        );
        Self {
            top,
            explorer,
            gutter,
            text,
            footer,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn explorer_width(&self) -> u16 {
        self.explorer.map_or(0, |rect| rect.width)
    }

    #[must_use]
    pub(super) fn editor_area_width(&self) -> u16 {
        self.gutter.width.saturating_add(self.text.width)
    }

    #[must_use]
    pub(super) fn content_width(&self) -> usize {
        usize::from(self.text.width.max(1))
    }

    #[must_use]
    pub(super) fn content_height(&self) -> usize {
        usize::from(self.text.height.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gutter_width_keeps_five_col_minimum_and_expands_with_line_count() {
        assert_eq!(EditorLayout::gutter_width_for_line_count(0), 5);
        assert_eq!(EditorLayout::gutter_width_for_line_count(1), 5);
        assert_eq!(EditorLayout::gutter_width_for_line_count(999), 5);
        assert_eq!(EditorLayout::gutter_width_for_line_count(1_000), 6);
        assert_eq!(EditorLayout::gutter_width_for_line_count(9_999), 6);
        assert_eq!(EditorLayout::gutter_width_for_line_count(10_000), 7);
        assert_eq!(
            EditorLayout::gutter_width_for_line_count(10_000_000_000),
            12
        );
    }

    #[test]
    fn compute_splits_chrome_and_editor_with_explorer_closed() {
        let layout = EditorLayout::compute(Rect::new(0, 0, 80, 24), ExplorerVisibility::Closed, 10);
        assert_eq!(layout.top, Rect::new(0, 0, 80, 2));
        assert_eq!(layout.explorer, None);
        assert_eq!(layout.explorer_width(), 0);
        assert_eq!(layout.editor_area_width(), 80);
        assert_eq!(layout.gutter, Rect::new(0, 2, 5, 19));
        assert_eq!(layout.text, Rect::new(5, 2, 75, 19));
        assert_eq!(layout.footer, Rect::new(0, 21, 80, 3));
        assert_eq!(layout.content_width(), 75);
        assert_eq!(layout.content_height(), 19);
    }

    #[test]
    fn compute_allocates_explorer_and_collapses_below_threshold() {
        let open = EditorLayout::compute(Rect::new(0, 0, 100, 30), ExplorerVisibility::Open, 10);
        assert_eq!(open.explorer, Some(Rect::new(0, 2, 33, 25)));
        assert_eq!(open.explorer_width(), 33);
        assert_eq!(open.editor_area_width(), 67);
        assert_eq!(open.gutter, Rect::new(33, 2, 5, 25));
        assert_eq!(open.text, Rect::new(38, 2, 62, 25));
        assert_eq!(open.content_width(), 62);
        assert_eq!(open.content_height(), 25);

        let exact_threshold =
            EditorLayout::compute(Rect::new(0, 0, 26, 20), ExplorerVisibility::Open, 10);
        assert_eq!(exact_threshold.explorer_width(), 14);
        assert_eq!(exact_threshold.editor_area_width(), 12);
        assert_eq!(exact_threshold.content_width(), 7);

        let collapsed =
            EditorLayout::compute(Rect::new(0, 0, 25, 20), ExplorerVisibility::Open, 10);
        assert_eq!(collapsed.explorer, None);
        assert_eq!(collapsed.explorer_width(), 0);
        assert_eq!(collapsed.editor_area_width(), 25);
        assert_eq!(collapsed.content_width(), 20);
    }

    #[test]
    fn compute_clamps_gutter_and_content_dimensions_on_small_terminals() {
        let tiny = EditorLayout::compute(Rect::new(0, 0, 3, 2), ExplorerVisibility::Closed, 10);
        assert_eq!(tiny.gutter.width, 3);
        assert_eq!(tiny.text.width, 0);
        assert_eq!(tiny.text.height, 0);
        assert_eq!(tiny.content_width(), 1);
        assert_eq!(tiny.content_height(), 1);

        let narrow_large_file = EditorLayout::compute(
            Rect::new(0, 0, 11, 24),
            ExplorerVisibility::Closed,
            1_000_000,
        );
        assert_eq!(narrow_large_file.gutter.width, 9);
        assert_eq!(narrow_large_file.text.width, 2);
        assert_eq!(narrow_large_file.content_width(), 2);

        let overflowing_gutter = EditorLayout::compute(
            Rect::new(0, 0, 11, 24),
            ExplorerVisibility::Closed,
            1_000_000_000,
        );
        assert_eq!(overflowing_gutter.gutter.width, 11);
        assert_eq!(overflowing_gutter.text.width, 0);
        assert_eq!(overflowing_gutter.content_width(), 1);
    }
}
