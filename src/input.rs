use eframe::egui::{Event, Key};

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Previous,
    Next,
    PageJump { forward: bool, full: bool },
    JumpHistory { forward: bool },
    ShiftSpreadBackward,
    ShiftSpreadForward,
    FirstPrefix,
    Last,
    OpenFile,
    OpenFolder,
    Spread,
    Direction,
    SelectOther,
    Move(char),
    Undo,
    Slideshow,
    Top,
    Fullscreen,
    Help,
    Gallery,
    Escape,
    Quit,
    Unbound,
}

impl Action {
    pub(crate) fn for_char(ch: char) -> Option<Self> {
        Some(match ch {
            'h' | 'k' => Self::Previous,
            'j' | 'l' => Self::Next,
            'g' => Self::FirstPrefix,
            'G' => Self::Last,
            'o' => Self::OpenFile,
            'O' => Self::OpenFolder,
            'v' => Self::Spread,
            'r' => Self::Direction,
            'u' => Self::Undo,
            's' => Self::Slideshow,
            't' => Self::Top,
            'f' => Self::Fullscreen,
            'q' => Self::Quit,
            _ => return None,
        })
    }

    pub(crate) fn from_event(event: &Event) -> Option<(Self, bool)> {
        let Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        let action = if modifiers.ctrl {
            if modifiers.alt || modifiers.shift || modifiers.mac_cmd {
                return None;
            }
            match key {
                Key::F => Self::PageJump {
                    forward: true,
                    full: true,
                },
                Key::B => Self::PageJump {
                    forward: false,
                    full: true,
                },
                Key::D => Self::PageJump {
                    forward: true,
                    full: false,
                },
                Key::U => Self::PageJump {
                    forward: false,
                    full: false,
                },
                Key::O => Self::JumpHistory { forward: false },
                Key::I => Self::JumpHistory { forward: true },
                _ => return None,
            }
        } else if modifiers.alt || modifiers.mac_cmd {
            return None;
        } else {
            match key {
                Key::Tab => Self::SelectOther,
                Key::Enter if !modifiers.shift => Self::Gallery,
                Key::OpenBracket if !modifiers.shift => Self::ShiftSpreadBackward,
                Key::CloseBracket if !modifiers.shift => Self::ShiftSpreadForward,
                Key::Escape => Self::Escape,
                Key::F1 => Self::Help,
                Key::Questionmark => Self::Help,
                Key::Slash if modifiers.shift => Self::Help,
                key => match key.name().as_bytes() {
                    [letter] if letter.is_ascii_alphabetic() => {
                        let ch = char::from(if modifiers.shift {
                            letter.to_ascii_uppercase()
                        } else {
                            letter.to_ascii_lowercase()
                        });
                        Self::for_char(ch).unwrap_or(Self::Move(ch))
                    }
                    [digit] if digit.is_ascii_digit() && !modifiers.shift => {
                        Self::Move(char::from(*digit))
                    }
                    _ => Self::Unbound,
                },
            }
        };
        if *repeat && !matches!(action, Self::Next | Self::Previous | Self::PageJump { .. }) {
            return None;
        }
        Some((action, *repeat))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Modifiers;

    fn action(key: Key, modifiers: Modifiers, repeat: bool) -> Option<Action> {
        Action::from_event(&Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        })
        .map(|(action, _)| action)
    }

    #[test]
    fn control_navigation_and_repeat() {
        for command in [false, true] {
            let ctrl = Modifiers {
                ctrl: true,
                command,
                ..Modifiers::NONE
            };
            for (key, forward, full) in [
                (Key::F, true, true),
                (Key::B, false, true),
                (Key::D, true, false),
                (Key::U, false, false),
            ] {
                for repeat in [false, true] {
                    assert!(matches!(action(key, ctrl, repeat),
                        Some(Action::PageJump { forward: f, full: n }) if f == forward && n == full));
                }
            }
            for (key, forward) in [(Key::O, false), (Key::I, true)] {
                assert!(
                    matches!(action(key, ctrl, false), Some(Action::JumpHistory { forward: f }) if f == forward)
                );
                assert!(action(key, ctrl, true).is_none());
            }
            for modified in [
                Modifiers {
                    shift: true,
                    ..ctrl
                },
                Modifiers { alt: true, ..ctrl },
                Modifiers {
                    mac_cmd: true,
                    ..ctrl
                },
            ] {
                assert!(action(Key::F, modified, false).is_none());
            }
            assert!(action(Key::Num1, ctrl, false).is_none());
            assert!(action(Key::Tab, ctrl, false).is_none());
        }
        assert!(action(Key::F, Modifiers::MAC_CMD, false).is_none());
    }

    #[test]
    fn original_bindings_and_repeat() {
        let none = Modifiers::NONE;
        assert!(matches!(
            action(Key::F, none, false),
            Some(Action::Fullscreen)
        ));
        assert!(matches!(action(Key::U, none, false), Some(Action::Undo)));
        assert!(matches!(
            action(Key::O, none, false),
            Some(Action::OpenFile)
        ));
        assert!(matches!(
            action(Key::O, Modifiers::SHIFT, false),
            Some(Action::OpenFolder)
        ));
        assert!(matches!(
            action(Key::G, none, false),
            Some(Action::FirstPrefix)
        ));
        assert!(matches!(
            action(Key::G, Modifiers::SHIFT, false),
            Some(Action::Last)
        ));
        for (key, ch) in [
            (Key::B, 'b'),
            (Key::D, 'd'),
            (Key::I, 'i'),
            (Key::Num1, '1'),
        ] {
            assert!(matches!(action(key, none, false), Some(Action::Move(c)) if c == ch));
            assert!(Action::for_char(ch).is_none());
            assert!(action(key, none, true).is_none());
        }
        assert!(matches!(
            action(Key::Tab, none, false),
            Some(Action::SelectOther)
        ));
        assert!(matches!(action(Key::J, none, true), Some(Action::Next)));
        assert!(matches!(action(Key::K, none, true), Some(Action::Previous)));
        assert!(action(Key::G, none, true).is_none());
    }
}
