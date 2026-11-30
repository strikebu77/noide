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

pub(crate) fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Build an OSC 52 clipboard sequence, optionally wrapped in tmux's DCS
/// passthrough envelope. tmux requires every ESC in the inner sequence to be
/// escaped by doubling it.
pub(crate) fn osc52_sequence(encoded: &str, tmux: bool) -> Vec<u8> {
    let mut inner = Vec::with_capacity(8 + encoded.len());
    inner.extend_from_slice(b"\x1b]52;c;");
    inner.extend_from_slice(encoded.as_bytes());
    inner.push(0x07);

    if !tmux {
        return inner;
    }

    let escape_count = inner.iter().filter(|&&byte| byte == 0x1b).count();
    let mut wrapped = Vec::with_capacity(7 + inner.len() + escape_count + 2);
    wrapped.extend_from_slice(b"\x1bPtmux;");
    for byte in inner {
        if byte == 0x1b {
            wrapped.push(0x1b);
        }
        wrapped.push(byte);
    }
    wrapped.extend_from_slice(b"\x1b\\");
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_raw_bytes() {
        assert_eq!(osc52_sequence("YWJj", false), b"\x1b]52;c;YWJj\x07");
    }

    #[test]
    fn osc52_tmux_passthrough_bytes() {
        assert_eq!(
            osc52_sequence("YWJj", true),
            b"\x1bPtmux;\x1b\x1b]52;c;YWJj\x07\x1b\\"
        );
    }
}
