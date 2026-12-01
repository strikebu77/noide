#[derive(Clone)]
pub(crate) struct Selection {
    /// Screen coordinate where mouse was pressed.
    pub(crate) anchor: (u16, u16),
    /// Current screen coordinate (drag endpoint).
    pub(crate) end: (u16, u16),
}

impl Selection {
    /// Returns (start_x, start_y, end_x, end_y) in reading order.
    pub(crate) fn normalized(&self) -> (u16, u16, u16, u16) {
        let (ax, ay) = self.anchor;
        let (ex, ey) = self.end;
        if ay < ey || (ay == ey && ax <= ex) {
            (ax, ay, ex, ey)
        } else {
            (ex, ey, ax, ay)
        }
    }
}

/// OSC 52 accepts standard padded Base64. In tmux passthrough, double
/// the OSC introducer's ESC and enclose the sequence in DCS.
pub(crate) fn osc52_sequence(text: &[u8], tmux: bool) -> Vec<u8> {
    let mut sequence = if tmux {
        String::from("\x1bPtmux;\x1b\x1b]52;c;")
    } else {
        String::from("\x1b]52;c;")
    };
    base64_simd::STANDARD.encode_append(text, &mut sequence);
    sequence.push('\x07');
    if tmux {
        sequence.push_str("\x1b\\");
    }
    sequence.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_raw_bytes() {
        assert_eq!(osc52_sequence(b"abc", false), b"\x1b]52;c;YWJj\x07");
        assert_eq!(osc52_sequence(b"\x1b", false), b"\x1b]52;c;Gw==\x07");
    }

    #[test]
    fn osc52_tmux_passthrough_bytes() {
        assert_eq!(
            osc52_sequence(b"abc", true),
            b"\x1bPtmux;\x1b\x1b]52;c;YWJj\x07\x1b\\"
        );
    }
}
