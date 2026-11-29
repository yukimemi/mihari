use std::ops::Range;

use eframe::egui::{Event, Key};

pub(crate) const SIZES: [usize; 5] = [96, 128, 160, 224, 320];
const GAP: f32 = 8.;
const OVERSCAN: usize = 2;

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
    Open,
    Back,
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
        if modifiers.alt || modifiers.mac_cmd {
            return None;
        }
        if modifiers.ctrl {
            return match (*key, modifiers.shift) {
                (Key::D, false) => Some(Self::HalfDown),
                (Key::U, false) => Some(Self::HalfUp),
                _ => None,
            };
        }
        Some(match (*key, modifiers.shift) {
            (Key::J, false) => Self::Down,
            (Key::K, false) => Self::Up,
            (Key::L, false) => Self::Right,
            (Key::M, false) => Self::Left,
            (Key::G, false) if !repeat => Self::FirstPrefix,
            (Key::G, true) => Self::Last,
            (Key::Plus, _) | (Key::Equals, true) => Self::Larger,
            (Key::Minus, false) => Self::Smaller,
            (Key::Enter, false) if !repeat => Self::Open,
            (Key::Escape, false) if !repeat => Self::Back,
            _ => return None,
        })
    }
}

pub(crate) struct Layout {
    pub(crate) columns: usize,
    pub(crate) cell: f32,
    pub(crate) pitch: f32,
    pub(crate) rows: usize,
    pub(crate) visible_rows: usize,
    full_rows: usize,
    len: usize,
}

impl Layout {
    pub(crate) fn new(width: f32, height: f32, size: usize, len: usize) -> Self {
        let cell = (size as f32).min(width.max(1.));
        let pitch = cell + GAP;
        let columns = (((width + GAP) / pitch).floor() as usize).max(1);
        Self {
            columns,
            cell,
            pitch,
            rows: len.div_ceil(columns),
            visible_rows: ((height / pitch).ceil() as usize).max(1),
            full_rows: (((height + GAP) / pitch).floor() as usize).max(1),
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
    pub(crate) selected: usize,
    pub(crate) top: usize,
    pub(crate) size: usize,
    pending: bool,
}

impl Gallery {
    pub(crate) fn new(selected: usize, size: usize) -> Self {
        Self {
            selected,
            top: 0,
            size,
            pending: false,
        }
    }

    pub(crate) fn reveal(&mut self, layout: &Layout) {
        self.selected = self.selected.min(layout.len.saturating_sub(1));
        let row = self.selected / layout.columns;
        self.top = self
            .top
            .min(row)
            .max((row + 1).saturating_sub(layout.full_rows));
        self.top = self.top.min(layout.rows.saturating_sub(layout.full_rows));
    }

    pub(crate) fn apply(&mut self, action: GalleryAction, layout: &Layout) {
        use GalleryAction::*;
        let pending = std::mem::take(&mut self.pending);
        let half = (layout.full_rows / 2).max(1) * layout.columns;
        let index = self.selected;
        self.selected = match action {
            Down => index.saturating_add(layout.columns),
            Up => index.saturating_sub(layout.columns),
            Right => index.saturating_add(1),
            Left => index.saturating_sub(1),
            HalfDown => index.saturating_add(half),
            HalfUp => index.saturating_sub(half),
            FirstPrefix if pending => 0,
            FirstPrefix => {
                self.pending = true;
                index
            }
            Last => layout.len.saturating_sub(1),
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
            Open | Back => index,
        }
        .min(layout.len.saturating_sub(1));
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
            (Right, 7),
            (Up, 4),
            (Left, 3),
            (HalfUp, 0),
            (HalfDown, 3),
            (Last, 7),
            (FirstPrefix, 7),
            (FirstPrefix, 0),
        ] {
            gallery.apply(action, &layout);
            assert_eq!(gallery.selected, expected);
        }
    }

    #[test]
    fn reflow_and_bounded_work() {
        let mut gallery = Gallery::new(9999, 160);
        for (width, height) in [(960., 654.), (320., 214.), (1., 1.), (1920., 1080.)] {
            let layout = Layout::new(width, height, gallery.size, 10_000);
            gallery.reveal(&layout);
            assert_eq!(gallery.selected, 9999);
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
        assert_eq!(gallery.selected, 0);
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
        let m = event(Key::M, Modifiers::NONE, false);
        assert_eq!(GalleryAction::from_event(&m), Some(Left));
        assert!(matches!(
            crate::input::Action::from_event(&m),
            Some((crate::input::Action::Move('m'), false))
        ));
        let u = event(Key::U, Modifiers::CTRL, false);
        assert_eq!(GalleryAction::from_event(&u), Some(HalfUp));
        assert!(crate::input::Action::from_event(&u).is_none());
        assert_eq!(
            GalleryAction::from_event(&event(Key::Enter, Modifiers::NONE, true)),
            None
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::Enter, Modifiers::NONE, false)),
            Some(Open)
        );
        assert_eq!(
            GalleryAction::from_event(&event(Key::Escape, Modifiers::NONE, false)),
            Some(Back)
        );
    }
}
