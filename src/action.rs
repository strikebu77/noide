use crossterm::event::{self, KeyCode};

#[derive(Clone, Copy)]
pub enum Action {
    Up,
    Down,
    Enter,
    ToggleTree,
    Back,
    Quit,
    QuitCd,
    ScrollUp,
    ScrollDown,
    ScrollPageUp,
    ScrollPageDown,
    ToggleDiff,
    NextHunk,
    PrevHunk,
    EditFile,
    OpenDir,
    CopyPath { absolute: bool },
    StageHunk(usize),
    DiscardHunk(usize),
    UnstageHunk(usize),
    StageFile,
    UnstageFile,
    GitSync,
}

pub fn key_to_action(code: KeyCode, modifiers: event::KeyModifiers) -> Option<Action> {
    let shift = modifiers.contains(event::KeyModifiers::SHIFT);
    match code {
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        KeyCode::Up if shift => Some(Action::ScrollUp),
        KeyCode::Down if shift => Some(Action::ScrollDown),
        KeyCode::PageUp => Some(Action::ScrollPageUp),
        KeyCode::PageDown => Some(Action::ScrollPageDown),
        KeyCode::Up => Some(Action::Up),
        KeyCode::Down => Some(Action::Down),
        KeyCode::Enter => Some(Action::Enter),
        KeyCode::Right => Some(Action::ToggleTree),
        KeyCode::Backspace | KeyCode::Left => Some(Action::Back),
        KeyCode::Char('t') => Some(Action::QuitCd),
        KeyCode::Char('e') => Some(Action::EditFile),
        KeyCode::Char('o') => Some(Action::OpenDir),
        KeyCode::Char('y' | 'Y') if modifiers.is_empty() || modifiers == event::KeyModifiers::SHIFT => {
            Some(Action::CopyPath { absolute: shift || code == KeyCode::Char('Y') })
        }
        KeyCode::Char('d') => Some(Action::ToggleDiff),
        KeyCode::Char('N') => Some(Action::PrevHunk),
        KeyCode::Char('n') if shift => Some(Action::PrevHunk),
        KeyCode::Char('n') => Some(Action::NextHunk),
        _ => None,
    }
}
