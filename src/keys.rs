//! Keys as the bytes a terminal would send. Copied from tetron-bmctui.

use crossterm::event::{KeyCode, KeyModifiers};

/// The byte a Ctrl key combination stands for, if it has one. Terminals send
/// 0x1c to 0x1f for Ctrl with `\ ] ^ _`, which crossterm reports as Ctrl with
/// `4 5 6 7`.
pub fn ctrl_byte(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
        ' ' | '@' => Some(0),
        '[' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' => Some(0x1f),
        _ => None,
    }
}

/// What to send to the machine for a key press, in the encoding of a VT100 or
/// xterm. `app_cursor` is the cursor key mode the host has asked for.
pub fn encode_key(code: KeyCode, mods: KeyModifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let arrow = |c: u8| vec![0x1b, if app_cursor { b'O' } else { b'[' }, c];
    let seq = |s: &str| s.as_bytes().to_vec();
    let mut out = match code {
        KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL) => vec![ctrl_byte(c)?],
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => seq("\x1b[Z"),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => arrow(b'A'),
        KeyCode::Down => arrow(b'B'),
        KeyCode::Right => arrow(b'C'),
        KeyCode::Left => arrow(b'D'),
        KeyCode::Home => arrow(b'H'),
        KeyCode::End => arrow(b'F'),
        KeyCode::Insert => seq("\x1b[2~"),
        KeyCode::Delete => seq("\x1b[3~"),
        KeyCode::PageUp => seq("\x1b[5~"),
        KeyCode::PageDown => seq("\x1b[6~"),
        KeyCode::F(n @ 1..=4) => vec![0x1b, b'O', b'P' + n - 1],
        KeyCode::F(n @ 5..=12) => {
            let number = [15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)];
            format!("\x1b[{number}~").into_bytes()
        }
        _ => return None,
    };
    // Alt is sent as an escape in front.
    if mods.contains(KeyModifiers::ALT) {
        out.insert(0, 0x1b);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        let none = KeyModifiers::NONE;
        assert_eq!(encode_key(KeyCode::Enter, none, false), Some(b"\r".to_vec()));
        assert_eq!(encode_key(KeyCode::Char('c'), KeyModifiers::CONTROL, false), Some(vec![3]));
        assert_eq!(encode_key(KeyCode::Char('5'), KeyModifiers::CONTROL, false), Some(vec![0x1d]));
        assert_eq!(encode_key(KeyCode::Up, none, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode_key(KeyCode::Up, none, true), Some(b"\x1bOA".to_vec()));
        assert_eq!(encode_key(KeyCode::F(2), none, false), Some(b"\x1bOQ".to_vec()));
        assert_eq!(encode_key(KeyCode::F(12), none, false), Some(b"\x1b[24~".to_vec()));
        assert_eq!(encode_key(KeyCode::Char('x'), KeyModifiers::ALT, false), Some(b"\x1bx".to_vec()));
        assert_eq!(encode_key(KeyCode::CapsLock, none, false), None);
    }
}
