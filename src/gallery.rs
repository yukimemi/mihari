use std::{collections::HashSet, ops::Range};

use eframe::egui::{self, Event, Key};

use crate::{album::Page, gallery_view::View};

pub(crate) const SIZES: [usize; 5] = [96, 128, 160, 224, 320];
const GAP: f32 = 8.;
const OVERSCAN: usize = 2;

pub(crate) fn paint_video_badge(painter: &egui::Painter, bounds: egui::Rect) {
    let painter = painter.with_clip_rect(bounds);
    let text = painter.layout_no_wrap(
        "▶ VIDEO".into(),
        egui::FontId::proportional(12.),
        egui::Color32::WHITE,
    );
    let size = text.size();
    painter.rect_filled(
        egui::Rect::from_center_size(bounds.center(), size + egui::vec2(12., 6.)),
        4.,
        egui::Color32::from_rgb(47, 65, 95),
    );
    painter.galley(bounds.center() - size / 2., text, egui::Color32::WHITE);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GalleryAction {
    Down,
    Up,
    Right,
    Left,
    FirstPrefix,
    Last,
    HalfDown,
    HalfUp,
    Larger,
    Smaller,
    Preview,
    Open,
    Back,
    Help,
    ToggleName,
    ToggleResolution,
    CycleSort,
    Search,
    ToggleSelection,
    RangeSelection,
    SelectAll,
    ClearSelection,
    Move(char),
    Undo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchKey {
    Commit,
    Cancel,
}

impl SearchKey {
    pub(crate) fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::Key {
                key: Key::Enter,
                pressed: true,
                repeat: false,
                ..
            } => Some(Self::Commit),
            Event::Key {
                key: Key::Escape,
                pressed: true,
                repeat: false,
                ..
            } => Some(Self::Cancel),
            _ => None,
        }
    }
}

impl GalleryAction {
    pub(crate) fn from_event(event: &Event) -> Option<Self> {
        let Event::Key {
            key,
            pressed: true,
            modifiers,
            repeat,
            ..
        } = event
        else {
            return None;
        };
        if modifiers.mac_cmd {
            return None;
        }
        if modifiers.alt {
            if modifiers.ctrl || *repeat {
                return None;
            }
            return match key.name().as_bytes() {
                [letter] if letter.is_ascii_alphabetic() => {
                    Some(Self::Move(char::from(if modifiers.shift {
                        letter.to_ascii_uppercase()
                    } else {
                        letter.to_ascii_lowercase()
                    })))
                }
                [digit] if digit.is_ascii_digit() && !modifiers.shift => {
                    Some(Self::Move(char::from(*digit)))
                }
                _ => None,
            };
        }
        if modifiers.ctrl {
            return match (*key, modifiers.shift) {
                (Key::D, false) => Some(Self::HalfDown),
                (Key::U, false) => Some(Self::HalfUp),
                (Key::A, false) if !repeat => Some(Self::SelectAll),
                (Key::A, true) if !repeat => Some(Self::ClearSelection),
                _ => None,
            };
        }
        Some(match (*key, modifiers.shift) {
            (Key::J, false) => Self::Down,
            (Key::K, false) => Self::Up,
            (Key::L, false) => Self::Right,
            (Key::H, false) => Self::Left,
            (Key::G, false) if !repeat => Self::FirstPrefix,
            (Key::G, true) => Self::Last,
            (Key::Plus, _) | (Key::Equals, true) => Self::Larger,
            (Key::Minus, false) => Self::Smaller,
            (Key::P, false) if !repeat => Self::Preview,
            (Key::N, false) if !repeat => Self::ToggleName,
            (Key::R, false) if !repeat => Self::ToggleResolution,
            (Key::S, false) if !repeat => Self::CycleSort,
            (Key::Slash, false) if !repeat => Self::Search,
            (Key::Space, false) if !repeat => Self::ToggleSelection,
            (Key::Space, true) if !repeat => Self::RangeSelection,
            (Key::U, false) if !repeat => Self::Undo,
            (Key::Enter, false) if !repeat => Self::Open,
            (Key::Escape, false) if !repeat => Self::Back,
            (Key::F1 | Key::Questionmark, _) | (Key::Slash, true) if !repeat => Self::Help,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Layout {
    pub(crate) columns: usize,
    pub(crate) cell: f32,
    pub(crate) pitch: f32,
    pub(crate) row_pitch: f32,
    pub(crate) label: f32,
    pub(crate) rows: usize,
    pub(crate) visible_rows: usize,
    full_rows: usize,
    len: usize,
}

impl Layout {
    #[cfg(test)]
    pub(crate) fn new(width: f32, height: f32, size: usize, len: usize) -> Self {
        Self::with_label(width, height, size, len, 0.)
    }

    /// `label` is the height of the text reserved below every cell.
    pub(crate) fn with_label(width: f32, height: f32, size: usize, len: usize, label: f32) -> Self {
        let cell = (size as f32).min(width.max(1.));
        let pitch = cell + GAP;
        let row_pitch = pitch + label;
        let columns = (((width + GAP) / pitch).floor() as usize).max(1);
        Self {
            columns,
            cell,
            pitch,
            row_pitch,
            label,
            rows: len.div_ceil(columns),
            visible_rows: ((height / row_pitch).ceil() as usize).max(1),
            full_rows: (((height + GAP) / row_pitch).floor() as usize).max(1),
            len,
        }
    }

    pub(crate) fn visible(&self, top: usize) -> Range<usize> {
        self.items(top..top.saturating_add(self.visible_rows))
    }

    pub(crate) fn overscan(&self, top: usize) -> Range<usize> {
        self.items(top.saturating_sub(OVERSCAN)..top.saturating_add(self.visible_rows + OVERSCAN))
    }

    fn items(&self, rows: Range<usize>) -> Range<usize> {
        rows.start.saturating_mul(self.columns).min(self.len)
            ..rows.end.saturating_mul(self.columns).min(self.len)
    }
}

pub(crate) struct Gallery {
    pub(crate) focused: usize,
    pub(crate) top: usize,
    pub(crate) size: usize,
    pub(crate) preview: bool,
    pub(crate) view: View,
    focus_anchor: Option<usize>,
    selected_ids: HashSet<usize>,
    selection_anchor: Option<usize>,
    hidden_count: usize,
    search_backup: Option<String>,
    pending: bool,
    last_layout: Option<Layout>,
    reveal_pending: bool,
    wheel_delta: f32,
}

impl Gallery {
    pub(crate) fn new(focused: usize, size: usize) -> Self {
        Self {
            focused,
            top: 0,
            size,
            preview: false,
            view: View::default(),
            focus_anchor: None,
            selected_ids: HashSet::new(),
            selection_anchor: None,
            hidden_count: 0,
            search_backup: None,
            pending: false,
            last_layout: None,
            reveal_pending: true,
            wheel_delta: 0.,
        }
    }

    pub(crate) fn restore(&mut self, focused: usize) {
        self.reveal_pending |= self.focused != focused;
        self.focused = focused;
        self.preview = false;
        self.pending = false;
        self.wheel_delta = 0.;
    }

    pub(crate) fn reset_viewport(&mut self) {
        self.top = 0;
        self.last_layout = None;
        self.reveal_pending = true;
        self.wheel_delta = 0.;
    }

    /// Album index of the focused cell, if the view is not empty.
    pub(crate) fn current(&self, total: usize) -> Option<usize> {
        self.view.album_index(self.focused, total)
    }

    /// Rebuilds the display order after the filter or sort changed, retaining focus
    /// on the same page when it is still shown. Otherwise the nearest later page (in the
    /// previous display order) is focused, then the nearest earlier one, then the first.
    pub(crate) fn refresh(&mut self, pages: &[Page]) {
        let total = pages.len();
        let anchor = self.current(total).or(self.focus_anchor);
        let old = self.view.rebuild(pages);
        self.refocus(anchor, old.as_deref(), self.focused, total);
        self.update_hidden_count(pages);
    }

    /// Rebuilds the display order for a (possibly changed) album, focusing `anchor`
    /// (an album index) when shown, and discarding selections of removed pages.
    pub(crate) fn rebase(&mut self, pages: &[Page], anchor: usize) {
        let (focused, pending) = (self.focused, self.reveal_pending);
        self.view.invalidate();
        self.view.rebuild(pages);
        self.refocus(Some(anchor), None, anchor, pages.len());
        if !self.selected_ids.is_empty() || self.selection_anchor.is_some() {
            let live_ids: HashSet<_> = pages.iter().map(|page| page.id).collect();
            self.selected_ids.retain(|id| live_ids.contains(id));
            if self
                .selection_anchor
                .is_some_and(|id| !live_ids.contains(&id))
            {
                self.selection_anchor = None;
            }
        }
        self.update_hidden_count(pages);
        // Keep a scrolled-away viewport when the same cell is still focused.
        self.reveal_pending = pending || self.focused != focused;
    }

    fn refocus(
        &mut self,
        anchor: Option<usize>,
        old: Option<&[usize]>,
        old_focused: usize,
        total: usize,
    ) {
        let mut position = vec![usize::MAX; total];
        for display in 0..self.view.len(total) {
            if let Some(index) = self.view.album_index(display, total) {
                position[index] = display;
            }
        }
        let lookup = |index: usize| position.get(index).copied().filter(|&at| at != usize::MAX);
        let old_len = old.map_or(total, <[usize]>::len);
        let old_at = |display: usize| old.map_or(display, |order| order[display]);
        let old_focused = old_focused.min(old_len);
        self.focused = anchor
            .and_then(lookup)
            .or_else(|| (old_focused..old_len).find_map(|d| lookup(old_at(d))))
            .or_else(|| (0..old_focused).rev().find_map(|d| lookup(old_at(d))))
            .unwrap_or(0);
        self.focus_anchor = self.view.album_index(self.focused, total).or(anchor);
        if self.view.len(total) == 0 {
            self.preview = false;
        }
        self.reveal_pending = true;
    }

    pub(crate) fn selected_ids(&self) -> &HashSet<usize> {
        &self.selected_ids
    }

    pub(crate) fn hidden_count(&self) -> usize {
        self.hidden_count
    }

    fn update_hidden_count(&mut self, pages: &[Page]) {
        let total = pages.len();
        self.hidden_count = if self.selected_ids.is_empty() || self.view.len(total) == total {
            0
        } else {
            let visible = (0..self.view.len(total))
                .filter_map(|display| self.view.album_index(display, total))
                .filter(|&index| self.selected_ids.contains(&pages[index].id))
                .count();
            self.selected_ids.len() - visible
        };
    }

    pub(crate) fn clear_selection(&mut self) {
        self.selected_ids.clear();
        self.selection_anchor = None;
        self.hidden_count = 0;
        self.pending = false;
    }

    pub(crate) fn selection(&mut self, action: GalleryAction, pages: &[Page]) {
        self.pending = false;
        let total = pages.len();
        match action {
            GalleryAction::ToggleSelection => {
                if let Some(index) = self.current(total) {
                    let id = pages[index].id;
                    if !self.selected_ids.remove(&id) {
                        self.selected_ids.insert(id);
                    }
                    self.selection_anchor = Some(id);
                }
            }
            GalleryAction::RangeSelection => {
                if let Some(index) = self.current(total) {
                    let anchor = self.selection_anchor.and_then(|id| {
                        (0..self.view.len(total)).find(|&display| {
                            self.view
                                .album_index(display, total)
                                .is_some_and(|index| pages[index].id == id)
                        })
                    });
                    let anchor = anchor.unwrap_or_else(|| {
                        self.selection_anchor = Some(pages[index].id);
                        self.focused
                    });
                    let range = anchor.min(self.focused)..=anchor.max(self.focused);
                    self.selected_ids.extend(range.filter_map(|display| {
                        self.view
                            .album_index(display, total)
                            .map(|index| pages[index].id)
                    }));
                }
            }
            GalleryAction::SelectAll => self.selected_ids.extend(
                (0..self.view.len(total))
                    .filter_map(|display| self.view.album_index(display, total))
                    .map(|index| pages[index].id),
            ),
            GalleryAction::ClearSelection => self.clear_selection(),
            _ => {}
        }
        // Only visible IDs are affected by these actions, except clear resets the count.
    }

    pub(crate) fn is_searching(&self) -> bool {
        self.search_backup.is_some()
    }

    pub(crate) fn begin_search(&mut self) {
        self.preview = false;
        self.search_backup = Some(self.view.query.clone());
    }

    pub(crate) fn commit_search(&mut self) {
        self.search_backup = None;
    }

    pub(crate) fn cancel_search(&mut self, pages: &[Page]) {
        if let Some(query) = self.search_backup.take() {
            self.view.query = query;
            self.refresh(pages);
        }
    }

    pub(crate) fn reveal(&mut self, layout: &Layout) {
        self.focused = self.focused.min(layout.len.saturating_sub(1));
        let row = self.focused / layout.columns;
        self.top = self
            .top
            .min(row)
            .max((row + 1).saturating_sub(layout.full_rows));
        self.top = self.top.min(layout.rows.saturating_sub(layout.full_rows));
    }

    pub(crate) fn sync(&mut self, layout: &Layout) {
        if self.reveal_pending || self.last_layout != Some(*layout) {
            self.reveal(layout);
            self.last_layout = Some(*layout);
            self.reveal_pending = false;
            self.wheel_delta = 0.;
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: f32, layout: &Layout) {
        self.wheel_delta += delta;
        let rows = (self.wheel_delta / layout.row_pitch) as isize;
        self.wheel_delta %= layout.row_pitch;
        self.top = self
            .top
            .saturating_add_signed(rows)
            .min(layout.rows.saturating_sub(layout.full_rows));
    }

    pub(crate) fn apply(&mut self, action: GalleryAction, layout: &Layout) {
        use GalleryAction::*;
        let pending = std::mem::take(&mut self.pending);
        let half = (layout.full_rows / 2).max(1) * layout.columns;
        let index = self.focused;
        self.focused = match action {
            Down if index / layout.columns + 1 < layout.rows => {
                index.saturating_add(layout.columns)
            }
            Up if index >= layout.columns => index - layout.columns,
            Right => index.saturating_add(1),
            Left => index.saturating_sub(1),
            HalfDown if index / layout.columns + 1 < layout.rows => index.saturating_add(half),
            HalfUp if index >= layout.columns => {
                index.saturating_sub(half).max(index % layout.columns)
            }
            FirstPrefix if pending => 0,
            FirstPrefix => {
                self.pending = true;
                index
            }
            Last => layout.len.saturating_sub(1),
            Preview => {
                self.preview = !self.preview && layout.len != 0;
                index
            }
            Larger | Smaller => {
                let step = SIZES
                    .iter()
                    .position(|&size| size == self.size)
                    .unwrap_or(2);
                self.size = SIZES[if action == Larger {
                    (step + 1).min(SIZES.len() - 1)
                } else {
                    step.saturating_sub(1)
                }];
                index
            }
            _ => index,
        }
        .min(layout.len.saturating_sub(1));
        self.reveal_pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GalleryAction::*;

    #[test]
    fn navigation_and_partial_row() {
        let layout = Layout::new(504., 336., 160, 8);
        let mut gallery = Gallery::new(2, 160);
        for (action, expected) in [
            (Down, 5),
            (Down, 7),
            (Down, 7),
            (Left, 6),
            (Down, 6),
            (HalfDown, 6),
            (Right, 7),
            (Up, 4),
            (Left, 3),
            (Up, 0),
            (Right, 1),
            (Up, 1),
            (HalfUp, 1),
            (HalfDown, 4),
            (Last, 7),
            (FirstPrefix, 7),
            (FirstPrefix, 0),
        ] {
            gallery.apply(action, &layout);
            assert_eq!(gallery.focused, expected);
        }
    }

    #[test]
    fn wheel_scroll_preserves_selection_until_keyboard_navigation() {
        let layout = Layout::new(504., 336., 160, 100);
        let mut gallery = Gallery::new(1, 160);
        gallery.sync(&layout);
        gallery.scroll_by(layout.pitch * 4., &layout);
        gallery.sync(&layout);
        assert_eq!(gallery.top, 4);
        assert_eq!(gallery.focused, 1);
        gallery.apply(Down, &layout);
        gallery.sync(&layout);
        assert!(layout.visible(gallery.top).contains(&4));
    }

    #[test]
    fn reflow_and_bounded_work() {
        let mut gallery = Gallery::new(9999, 160);
        for (width, height) in [(960., 654.), (320., 214.), (1., 1.), (1920., 1080.)] {
            let layout = Layout::new(width, height, gallery.size, 10_000);
            gallery.reveal(&layout);
            assert_eq!(gallery.focused, 9999);
            assert!(layout.visible(gallery.top).contains(&9999));
            assert!(
                layout.overscan(gallery.top).len() <= (layout.visible_rows + 4) * layout.columns
            );
            gallery.apply(Larger, &layout);
        }
        assert_eq!(gallery.size, 320);
        let empty = Layout::new(1., 1., 320, 0);
        gallery.apply(Last, &empty);
        gallery.reveal(&empty);
        assert_eq!(gallery.focused, 0);
        assert!(empty.overscan(gallery.top).is_empty());
    }

    #[test]
    fn gallery_keys_are_scoped_and_ignore_repeated_enter() {
        use eframe::egui::Modifiers;
        let event = |key, modifiers, repeat| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        for (key, action) in [
            (Key::H, Some(Left)),
            (Key::M, None),
            (Key::J, Some(Down)),
            (Key::K, Some(Up)),
            (Key::L, Some(Right)),
            (Key::ArrowLeft, None),
        ] {
            for repeat in [false, true] {
                assert_eq!(
                    GalleryAction::from_event(&event(key, Modifiers::NONE, repeat)),
                    action
                );
            }
        }
        for modifiers in [Modifiers::SHIFT, Modifiers::CTRL] {
            assert_eq!(
                GalleryAction::from_event(&event(Key::H, modifiers, false)),
                None
            );
        }
        let m = event(Key::M, Modifiers::NONE, false);
        assert!(matches!(
            crate::input::Action::from_event(&m),
            Some((crate::input::Action::Move('m'), false))
        ));
        let u = event(Key::U, Modifiers::CTRL, false);
        assert_eq!(GalleryAction::from_event(&u), Some(HalfUp));
        assert!(matches!(
            crate::input::Action::from_event(&u),
            Some((
                crate::input::Action::PageJump {
                    forward: false,
                    full: false
                },
                false
            ))
        ));
        assert_eq!(
            GalleryAction::from_event(&event(Key::Enter, Modifiers::NONE, true)),
            None
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::Enter, Modifiers::NONE, false)),
            Some(Open)
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::P, Modifiers::NONE, false)),
            Some(Preview)
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::P, Modifiers::NONE, true)),
            None
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::Escape, Modifiers::NONE, false)),
            Some(Back)
        );
        for (key, action) in [
            (Key::N, ToggleName),
            (Key::R, ToggleResolution),
            (Key::S, CycleSort),
            (Key::Slash, Search),
        ] {
            assert_eq!(
                GalleryAction::from_event(&event(key, Modifiers::NONE, false)),
                Some(action)
            );
            assert_eq!(
                GalleryAction::from_event(&event(key, Modifiers::NONE, true)),
                None
            );
        }
        assert_eq!(
            GalleryAction::from_event(&event(Key::Slash, Modifiers::SHIFT, false)),
            Some(Help)
        );
    }

    #[test]
    fn selection_keys_do_not_repeat_or_conflict_with_navigation() {
        use eframe::egui::Modifiers;
        let alt_shift = Modifiers {
            shift: true,
            ..Modifiers::ALT
        };
        let ctrl_shift = Modifiers {
            shift: true,
            ..Modifiers::CTRL
        };
        for (key, modifiers, action) in [
            (Key::Space, Modifiers::NONE, ToggleSelection),
            (Key::Space, Modifiers::SHIFT, RangeSelection),
            (Key::A, Modifiers::CTRL, SelectAll),
            (Key::A, ctrl_shift, ClearSelection),
            (Key::U, Modifiers::NONE, Undo),
            (Key::M, Modifiers::ALT, Move('m')),
            (Key::H, Modifiers::ALT, Move('h')),
            (Key::H, alt_shift, Move('H')),
            (Key::J, alt_shift, Move('J')),
            (Key::Num1, Modifiers::ALT, Move('1')),
        ] {
            let event = |repeat| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat,
                modifiers,
            };
            assert_eq!(GalleryAction::from_event(&event(false)), Some(action));
            assert_eq!(GalleryAction::from_event(&event(true)), None);
        }
        for (key, modifiers) in [
            (Key::Num1, alt_shift),
            (Key::Enter, Modifiers::ALT),
            (
                Key::M,
                Modifiers {
                    ctrl: true,
                    ..Modifiers::ALT
                },
            ),
        ] {
            assert_eq!(
                GalleryAction::from_event(&Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }),
                None
            );
        }
    }

    #[test]
    fn range_selection_uses_current_display_order_and_identity_anchor() {
        use crate::gallery_view::SortMode;
        let pages = crate::gallery_view::tests::pages(&["b.png", "d.png", "a.png", "c.png"]);
        let layout = Layout::new(504., 336., 160, 4);
        let mut gallery = Gallery::new(0, 160);
        gallery.selection(ToggleSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0]));
        gallery.view.sort = SortMode::NameAsc;
        gallery.refresh(&pages);
        assert_eq!(gallery.focused, 1);
        gallery.apply(Right, &layout);
        gallery.apply(Right, &layout);
        assert_eq!(gallery.current(4), Some(1));
        assert_eq!(gallery.selected_ids(), &HashSet::from([0]));
        gallery.selection(RangeSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 3]));
        gallery.view.sort = SortMode::NameDesc;
        gallery.refresh(&pages);
        gallery.apply(Last, &layout);
        gallery.selection(RangeSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 2, 3]));
        gallery.selection(ToggleSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 3]));
        assert_eq!(gallery.current(4), Some(2));
    }

    #[test]
    fn filtered_selection_retains_hidden_ids_and_clear_includes_them() {
        let pages =
            crate::gallery_view::tests::pages(&["cat.png", "dog.png", "bobcat.png", "bird.png"]);
        let mut gallery = Gallery::new(1, 160);
        gallery.selection(ToggleSelection, &pages);
        gallery.view.query = "cat".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.hidden_count(), 1);
        assert_eq!(gallery.current(4), Some(2));
        // The anchor is filtered out. Start a range at the focused page instead.
        gallery.selection(RangeSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([1, 2]));
        gallery.focused = 0;
        gallery.selection(RangeSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 2]));
        gallery.selection(ToggleSelection, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([1, 2]));
        gallery.selection(SelectAll, &pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 2]));
        assert_eq!(gallery.hidden_count(), 1);
        gallery.view.query = "missing".to_owned();
        gallery.refresh(&pages);
        for action in [ToggleSelection, RangeSelection, SelectAll] {
            gallery.selection(action, &pages);
            assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 2]));
            assert_eq!(gallery.hidden_count(), 3);
        }
        gallery.selection(ClearSelection, &pages);
        assert!(gallery.selected_ids().is_empty());
        assert_eq!(gallery.hidden_count(), 0);
    }

    #[test]
    fn restore_and_rebase_keep_surviving_ids_but_not_removed_pages() {
        let mut pages = crate::gallery_view::tests::pages(&["a.png", "b.png", "c.png"]);
        let mut gallery = Gallery::new(1, 160);
        gallery.selection(SelectAll, &pages);
        gallery.selection(ToggleSelection, &pages);
        gallery.selection(ToggleSelection, &pages);
        gallery.top = 3;
        gallery.restore(2);
        assert_eq!(gallery.focused, 2);
        assert_eq!(gallery.top, 3);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 1, 2]));
        gallery.reset_viewport();
        assert_eq!(gallery.top, 0);
        gallery.view.query = "c".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.hidden_count(), 2);
        let removed_b = pages.remove(1);
        gallery.rebase(&pages, 1);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0, 2]));
        assert_eq!(gallery.hidden_count(), 1);
        assert!(gallery.selection_anchor.is_none());
        let removed_c = pages.remove(1);
        gallery.rebase(&pages, 0);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0]));
        assert_eq!(gallery.hidden_count(), 1);
        pages.push(removed_b);
        pages.push(removed_c);
        gallery.view.query.clear();
        gallery.rebase(&pages, 2);
        assert_eq!(gallery.selected_ids(), &HashSet::from([0]));
        assert_eq!(gallery.hidden_count(), 0);
        assert_eq!(gallery.current(3), Some(2));
    }

    #[test]
    fn selection_on_ten_thousand_pages_preserves_bounded_per_cell_work() {
        let pages: Vec<_> = (0..10_000)
            .map(|id| Page {
                id: 10_000 + id,
                path: if id < 5000 { "cat.png" } else { "dog.png" }.into(),
                kind: crate::album::PageKind::Image,
            })
            .collect();
        let mut gallery = Gallery::new(0, 160);
        gallery.selection(ToggleSelection, &pages);
        gallery.focused = 9999;
        gallery.selection(RangeSelection, &pages);
        assert_eq!(gallery.selected_ids().len(), 10_000);
        gallery.view.query = "cat".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.hidden_count(), 5000);
        for display in 0..5000 {
            gallery.focused = display;
            gallery.selection(ToggleSelection, &pages);
            assert_eq!(gallery.hidden_count(), 5000);
        }
        assert_eq!(gallery.selected_ids().len(), 5000);
        gallery.selection(SelectAll, &pages);
        assert_eq!(gallery.selected_ids().len(), 10_000);
        assert_eq!(gallery.hidden_count(), 5000);
        gallery.clear_selection();
        assert!(gallery.selected_ids().is_empty());
        assert_eq!(gallery.hidden_count(), 0);
    }

    #[test]
    fn filtered_gallery_keeps_video_focus_and_local_file_selection() -> std::io::Result<()> {
        use crate::{
            album::{Album, PageKind, PageSource},
            gallery_view::SortMode,
        };

        let dir = tempfile::tempdir()?;
        for name in ["cat2.png", "cat10.mp4", "dog.webm"] {
            std::fs::write(dir.path().join(name), [])?;
        }
        let album = Album::open(dir.path(), false)?;
        let pages = album.pages();
        let mut gallery = Gallery::new(1, 160);
        gallery.view.sort = SortMode::NameDesc;
        gallery.view.query = "CAT".into();
        gallery.refresh(pages);
        assert_eq!(gallery.view.len(pages.len()), 2);
        assert_eq!(gallery.focused, 0);
        let page = &pages[gallery.current(pages.len()).unwrap()];
        assert_eq!(page.kind, PageKind::Video);
        assert!(matches!(
            album.source(page),
            PageSource::File(path) if path.file_name().unwrap() == "cat10.mp4"
        ));
        gallery.selection(ToggleSelection, pages);
        gallery.view.query = "dog".into();
        gallery.refresh(pages);
        assert_eq!(gallery.selected_ids(), &HashSet::from([page.id]));
        assert_eq!(gallery.hidden_count(), 1);
        Ok(())
    }

    #[test]
    fn focus_follows_page_identity_across_sort_and_filter() {
        let pages = crate::gallery_view::tests::pages(&["b.png", "c.png", "a.png", "d.png"]);
        let mut gallery = Gallery::new(1, 160);
        gallery.view.sort = crate::gallery_view::SortMode::NameAsc;
        gallery.refresh(&pages);
        // c.png (album index 1) is third in name order.
        assert_eq!((gallery.focused, gallery.current(4)), (2, Some(1)));
        gallery.view.query = "c".to_owned();
        gallery.refresh(&pages);
        assert_eq!((gallery.focused, gallery.current(4)), (0, Some(1)));
        // Filtered out: the nearest later page in the previous order wins.
        gallery.view.query = "a".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.current(4), Some(2));
        gallery.view.query = "d".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.current(4), Some(3));
        // No later page: fall back to the nearest earlier one.
        gallery.view.query.clear();
        gallery.view.sort = crate::gallery_view::SortMode::Album;
        gallery.refresh(&pages);
        assert_eq!(gallery.current(4), Some(3));
        gallery.view.query = "b".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.current(4), Some(0));
    }

    #[test]
    fn empty_result_keeps_anchor_for_recovery() {
        let pages = crate::gallery_view::tests::pages(&["a.png", "b.png", "c.png"]);
        let mut gallery = Gallery::new(1, 160);
        gallery.preview = true;
        gallery.view.query = "zzz".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.current(3), None);
        assert!(!gallery.preview);
        let layout = Layout::new(504., 336., 160, 0);
        for action in [
            GalleryAction::Down,
            GalleryAction::Last,
            GalleryAction::Preview,
        ] {
            gallery.apply(action, &layout);
        }
        assert!(!gallery.preview);
        gallery.view.query = "b".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.current(3), Some(1));
    }

    #[test]
    fn cancelled_search_restores_previous_filter() {
        let pages = crate::gallery_view::tests::pages(&["a.png", "b.png", "ab.png"]);
        let mut gallery = Gallery::new(0, 160);
        gallery.view.query = "a".to_owned();
        gallery.refresh(&pages);
        gallery.begin_search();
        gallery.view.query = "ab".to_owned();
        gallery.refresh(&pages);
        assert_eq!(gallery.view.len(3), 1);
        gallery.cancel_search(&pages);
        assert_eq!((gallery.view.query.as_str(), gallery.view.len(3)), ("a", 2));
        assert!(!gallery.is_searching());
    }
}
