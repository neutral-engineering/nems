//! Keys to [`Action`]s. Which list an action applies to is `update`'s
//! business; here only the mode matters, because typing a filter turns
//! every printable key into text.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::app::{Mode, Tab};

pub const VOLUME_STEP: i8 = 2;
pub const SEEK_STEP: i64 = 10;
/// Lines per wheel notch / arrow press.
const LINE: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Up(usize),
    Down(usize),
    PageUp,
    PageDown,
    HalfUp,
    HalfDown,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Help,
    CloseHelp,
    GoTab(Tab),
    NextTab,
    PrevTab,
    PlayPause,
    Stop,
    Next,
    Prev,
    Volume(i8),
    Mute,
    Seek(i64),
    Move(Motion),
    /// Enter: open a container, play an item or preset, switch device.
    Activate,
    /// l / →: open a container; never plays.
    Descend,
    Back,
    /// `a`: the selected container, or the whole listing.
    PlayAll,
    Refresh,
    /// `w`: the web remote in the default browser.
    OpenWeb,
    FilterStart,
    FilterType(char),
    FilterErase,
    FilterKill,
    /// Enter while filtering: keep the filter, back to moving.
    FilterAccept,
    /// Esc while filtering: drop it.
    FilterCancel,
    /// Esc otherwise: drop a kept filter.
    ClearFilter,
}

pub fn action(key: KeyEvent, mode: Mode) -> Option<Action> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Some(Action::Quit);
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match mode {
        Mode::Help => help_key(key),
        Mode::Filter => filter_key(key, ctrl),
        Mode::Normal if ctrl => ctrl_key(key),
        Mode::Normal => normal_key(key),
    }
}

fn help_key(key: KeyEvent) -> Option<Action> {
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q') => Some(Action::CloseHelp),
        _ => None,
    }
}

fn filter_key(key: KeyEvent, ctrl: bool) -> Option<Action> {
    Some(match key.code {
        KeyCode::Esc => Action::FilterCancel,
        KeyCode::Enter => Action::FilterAccept,
        KeyCode::Backspace => Action::FilterErase,
        KeyCode::Up => Action::Move(Motion::Up(LINE)),
        KeyCode::Down => Action::Move(Motion::Down(LINE)),
        KeyCode::PageUp => Action::Move(Motion::PageUp),
        KeyCode::PageDown => Action::Move(Motion::PageDown),
        KeyCode::Char('u') if ctrl => Action::FilterKill,
        KeyCode::Char(c) if !ctrl => Action::FilterType(c),
        _ => return None,
    })
}

fn ctrl_key(key: KeyEvent) -> Option<Action> {
    Some(match key.code {
        KeyCode::Char('d') => Action::Move(Motion::HalfDown),
        KeyCode::Char('u') => Action::Move(Motion::HalfUp),
        KeyCode::Char('f') => Action::Move(Motion::PageDown),
        KeyCode::Char('b') => Action::Move(Motion::PageUp),
        _ => return None,
    })
}

fn normal_key(key: KeyEvent) -> Option<Action> {
    Some(match key.code {
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Char('?') => Action::Help,
        KeyCode::Char('1') => Action::GoTab(Tab::Library),
        KeyCode::Char('2') => Action::GoTab(Tab::Presets),
        KeyCode::Char('3') => Action::GoTab(Tab::Devices),
        KeyCode::Tab => Action::NextTab,
        KeyCode::BackTab => Action::PrevTab,

        KeyCode::Char(' ') => Action::PlayPause,
        KeyCode::Char('s') => Action::Stop,
        KeyCode::Char('n') => Action::Next,
        KeyCode::Char('p') => Action::Prev,
        KeyCode::Char('+' | '=') => Action::Volume(VOLUME_STEP),
        KeyCode::Char('-') => Action::Volume(-VOLUME_STEP),
        KeyCode::Char('m') => Action::Mute,
        KeyCode::Char(',' | '[') => Action::Seek(-SEEK_STEP),
        KeyCode::Char('.' | ']') => Action::Seek(SEEK_STEP),

        KeyCode::Char('j') | KeyCode::Down => Action::Move(Motion::Down(LINE)),
        KeyCode::Char('k') | KeyCode::Up => Action::Move(Motion::Up(LINE)),
        KeyCode::Char('g') | KeyCode::Home => Action::Move(Motion::Top),
        KeyCode::Char('G') | KeyCode::End => Action::Move(Motion::Bottom),
        KeyCode::PageUp => Action::Move(Motion::PageUp),
        KeyCode::PageDown => Action::Move(Motion::PageDown),

        KeyCode::Enter => Action::Activate,
        KeyCode::Char('l') | KeyCode::Right => Action::Descend,
        KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => Action::Back,
        KeyCode::Char('a') => Action::PlayAll,
        KeyCode::Char('r') => Action::Refresh,
        KeyCode::Char('w') => Action::OpenWeb,
        KeyCode::Char('/') => Action::FilterStart,
        KeyCode::Esc => Action::ClearFilter,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn typing_a_filter_is_not_commands() {
        let space = key(KeyCode::Char(' '));
        assert_eq!(action(space, Mode::Normal), Some(Action::PlayPause));
        assert_eq!(action(space, Mode::Filter), Some(Action::FilterType(' ')));
        assert_eq!(
            action(key(KeyCode::Char('q')), Mode::Filter),
            Some(Action::FilterType('q'))
        );
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        for mode in [Mode::Normal, Mode::Filter, Mode::Help] {
            assert_eq!(action(ctrl_c, mode), Some(Action::Quit));
        }
    }

    #[test]
    fn help_swallows_everything_but_closing() {
        assert_eq!(action(key(KeyCode::Char('n')), Mode::Help), None);
        assert_eq!(
            action(key(KeyCode::Char('?')), Mode::Help),
            Some(Action::CloseHelp)
        );
        assert_eq!(
            action(key(KeyCode::Char('q')), Mode::Help),
            Some(Action::CloseHelp)
        );
    }

    #[test]
    fn shifted_letters_arrive_as_capitals() {
        let g = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(action(g, Mode::Normal), Some(Action::Move(Motion::Bottom)));
        let plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::SHIFT);
        assert_eq!(action(plus, Mode::Normal), Some(Action::Volume(2)));
    }
}
