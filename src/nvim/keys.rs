use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Convert a crossterm `KeyEvent` into Neovim `nvim_input` key notation.
///
/// Returns `None` for key release events and non-character/unsupported keys
/// such as standalone modifier presses or media keys.
pub fn key_event_to_nvim(event: KeyEvent) -> Option<String> {
    if !matches!(event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }

    let has_ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let has_alt = event.modifiers.contains(KeyModifiers::ALT);
    let has_shift = event.modifiers.contains(KeyModifiers::SHIFT);

    match event.code {
        KeyCode::Char(c) => Some(format_char_key(c, has_ctrl, has_alt, has_shift)),
        KeyCode::BackTab => Some(format_special_key("Tab", has_ctrl, has_alt, true)),
        KeyCode::Esc => Some(format_special_key("Esc", has_ctrl, has_alt, has_shift)),
        KeyCode::Enter => Some(format_special_key("CR", has_ctrl, has_alt, has_shift)),
        KeyCode::Backspace => Some(format_special_key("BS", has_ctrl, has_alt, has_shift)),
        KeyCode::Tab => Some(format_special_key("Tab", has_ctrl, has_alt, has_shift)),
        KeyCode::Up => Some(format_special_key("Up", has_ctrl, has_alt, has_shift)),
        KeyCode::Down => Some(format_special_key("Down", has_ctrl, has_alt, has_shift)),
        KeyCode::Left => Some(format_special_key("Left", has_ctrl, has_alt, has_shift)),
        KeyCode::Right => Some(format_special_key("Right", has_ctrl, has_alt, has_shift)),
        KeyCode::Home => Some(format_special_key("Home", has_ctrl, has_alt, has_shift)),
        KeyCode::End => Some(format_special_key("End", has_ctrl, has_alt, has_shift)),
        KeyCode::PageUp => Some(format_special_key("PageUp", has_ctrl, has_alt, has_shift)),
        KeyCode::PageDown => Some(format_special_key("PageDown", has_ctrl, has_alt, has_shift)),
        KeyCode::Delete => Some(format_special_key("Del", has_ctrl, has_alt, has_shift)),
        KeyCode::Insert => Some(format_special_key("Insert", has_ctrl, has_alt, has_shift)),
        KeyCode::F(n) => Some(format_special_key(&format!("F{n}"), has_ctrl, has_alt, has_shift)),
        _ => None,
    }
}

fn format_char_key(c: char, has_ctrl: bool, has_alt: bool, has_shift: bool) -> String {
    if !has_ctrl && !has_alt {
        return match c {
            '<' => "<lt>".to_string(),
            ' ' if has_shift => "<S-Space>".to_string(),
            ' ' => " ".to_string(),
            _ if has_shift && c.is_ascii_lowercase() => c.to_ascii_uppercase().to_string(),
            _ => c.to_string(),
        };
    }

    let key_name = match c {
        '<' => "lt".to_string(),
        ' ' => "Space".to_string(),
        '\\' => "Bslash".to_string(),
        '|' => "Bar".to_string(),
        _ => c.to_string(),
    };

    // For punctuation whose character itself already reflects Shift (like '|' or '<'),
    // omit redundant S- when Ctrl/Alt is pressed unless it is Space or an ASCII letter.
    let include_shift = has_shift && (c == ' ' || c.is_ascii_alphabetic());
    format_special_key(&key_name, has_ctrl, has_alt, include_shift)
}

fn format_special_key(name: &str, has_ctrl: bool, has_alt: bool, has_shift: bool) -> String {
    let mut prefix = String::new();
    if has_ctrl {
        prefix.push_str("C-");
    }
    if has_alt {
        prefix.push_str("M-");
    }
    if has_shift {
        prefix.push_str("S-");
    }
    format!("<{prefix}{name}>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventState, MediaKeyCode};

    fn make_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn plain_and_shifted_chars() {
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some("a".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char(' '), KeyModifiers::NONE)),
            Some(" ".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('\\'), KeyModifiers::NONE)),
            Some("\\".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('|'), KeyModifiers::NONE)),
            Some("|".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            Some("A".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('a'), KeyModifiers::SHIFT)),
            Some("A".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('!'), KeyModifiers::SHIFT)),
            Some("!".to_string())
        );
    }

    #[test]
    fn enter_and_special_keys() {
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            Some("<CR>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Enter, KeyModifiers::SHIFT)),
            Some("<S-CR>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Enter, KeyModifiers::ALT)),
            Some("<M-CR>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some("<C-CR>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Esc, KeyModifiers::NONE)),
            Some("<Esc>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Backspace, KeyModifiers::NONE)),
            Some("<BS>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Tab, KeyModifiers::NONE)),
            Some("<Tab>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Some("<S-Tab>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Up, KeyModifiers::NONE)),
            Some("<Up>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::PageDown, KeyModifiers::CONTROL)),
            Some("<C-PageDown>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::F(5), KeyModifiers::ALT)),
            Some("<M-F5>".to_string())
        );
    }

    #[test]
    fn control_and_escaped_sequences() {
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some("<C-p>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            Some("<C-n>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            Some("<C-v>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('\\'), KeyModifiers::CONTROL)),
            Some("<C-Bslash>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('|'), KeyModifiers::CONTROL)),
            Some("<C-Bar>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('<'), KeyModifiers::NONE)),
            Some("<lt>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('<'), KeyModifiers::SHIFT)),
            Some("<lt>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char('<'), KeyModifiers::ALT)),
            Some("<M-lt>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            Some("<C-Space>".to_string())
        );
        assert_eq!(
            key_event_to_nvim(make_key(KeyCode::Char(' '), KeyModifiers::SHIFT)),
            Some("<S-Space>".to_string())
        );
    }

    #[test]
    fn release_and_repeat_handling() {
        let release = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };
        assert_eq!(key_event_to_nvim(release), None);

        let repeat = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Repeat,
            state: KeyEventState::NONE,
        };
        assert_eq!(key_event_to_nvim(repeat), Some("a".to_string()));

        assert_eq!(
            key_event_to_nvim(make_key(
                KeyCode::Media(MediaKeyCode::Play),
                KeyModifiers::NONE
            )),
            None
        );
    }
}
