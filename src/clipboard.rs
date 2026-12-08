use ratatui::{
    buffer::{Buffer, CellDiffOption, CellWidth},
    layout::{Position, Rect},
    style::Modifier,
};
use std::{
    env,
    io::{self, Write},
    ops::Range,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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

/// Geometry for the source text actually painted in a frame. Rows such as
/// diff controls, gutters and image blocks never enter this list.
#[derive(Default)]
pub(crate) struct SelectableText {
    pub(crate) area: Rect,
    pub(crate) content_x: u16,
    rows: Vec<TextRow>,
    // Contiguous ASCII lets clipboard copy append a whole range at once.
    ascii: String,
}

struct TextRow {
    y: u16,
    end: u16,
    continued: bool,
    ascii_start: Option<usize>,
}

impl SelectableText {
    pub(crate) fn reset(&mut self, area: Rect) {
        self.area = area;
        self.content_x = area.x;
        self.rows.clear();
        self.ascii.clear();
        self.rows.reserve(usize::from(area.height));
    }

    pub(crate) fn push(&mut self, y: u16, end: u16, continued: bool, ascii: Option<&str>) {
        let ascii_start = ascii.map(|text| {
            debug_assert_eq!(text.len(), usize::from(end - self.content_x));
            let start = self.ascii.len();
            self.ascii.push_str(text);
            start
        });
        self.rows.push(TextRow { y, end, continued, ascii_start });
    }

    pub(crate) fn starts_at(&self, pos: Position) -> bool {
        pos.x >= self.content_x && self.rows.binary_search_by_key(&pos.y, |row| row.y)
            .is_ok_and(|idx| pos.x < self.rows[idx].end.max(self.content_x + 1))
    }

    pub(crate) fn endpoint(&self, pos: Position) -> Option<(u16, u16)> {
        let first = self.rows.first()?;
        let last = self.rows.last()?;
        let x = pos.x.clamp(self.content_x, self.area.right() - 1);
        Some(if pos.y < first.y {
            (self.content_x, first.y)
        } else if pos.y > last.y {
            (last.end.saturating_sub(1).max(self.content_x), last.y)
        } else {
            (x, pos.y)
        })
    }

    fn ranges(&self, selection: Selection) -> impl Iterator<Item = (&TextRow, Range<u16>)> {
        let (sx, sy, ex, ey) = selection.normalized();
        let first = self.rows.partition_point(|row| row.y < sy);
        let last = self.rows.partition_point(|row| row.y <= ey);
        self.rows[first..last].iter().map(move |row| {
            let start = if row.y == sy { sx.max(self.content_x) } else { self.content_x };
            let end = if row.y == ey { row.end.min(ex.saturating_add(1)) } else { row.end };
            (row, start..end)
        })
    }

    pub(crate) fn highlight(&self, buffer: &mut Buffer, selection: Selection) {
        for (row, range) in self.ranges(selection) {
            if range.is_empty() {
                continue;
            }
            let range = self.align_to_glyphs(buffer, row.y, range);
            let start = buffer.index_of(range.start, row.y);
            for cell in &mut buffer.content[start..start + range.len()] {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }

    pub(crate) fn copy(&self, buffer: &Buffer, selection: Selection) -> Option<String> {
        let mut text = String::new();
        let mut first = true;
        for (row, range) in self.ranges(selection) {
            if !first && !row.continued {
                text.push('\n');
            }
            first = false;
            if range.is_empty() {
                continue;
            }
            if let Some(start) = row.ascii_start {
                let from = start + usize::from(range.start - self.content_x);
                text.push_str(&self.ascii[from..from + range.len()]);
                continue;
            }
            let range = self.align_to_glyphs(buffer, row.y, range);
            let start = buffer.index_of(range.start, row.y);
            for cell in &buffer.content[start..start + range.len()] {
                if cell.diff_option != CellDiffOption::Skip {
                    text.push_str(cell.symbol());
                }
            }
        }
        (!text.is_empty()).then_some(text)
    }

    fn align_to_glyphs(&self, buffer: &Buffer, y: u16, range: Range<u16>) -> Range<u16> {
        let lead = |mut x| {
            while x > self.content_x && buffer[(x, y)].diff_option == CellDiffOption::Skip {
                x -= 1;
            }
            x
        };
        let start = lead(range.start);
        let last = lead(range.end - 1);
        start..last + buffer[(last, y)].cell_width()
    }
}

pub(crate) fn write_clipboard(text: &[u8]) -> io::Result<()> {
    let tmux = env::var_os("TMUX").is_some_and(|value| !value.is_empty());
    if tmux && write_tmux_clipboard(text)? {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(&osc52_sequence(text, tmux))?;
    out.flush()
}

/// Store the bytes in tmux and ask it to forward OSC 52 to the attached client.
/// Return false if the tmux executable or its clipboard flag is unavailable.
fn write_tmux_clipboard(text: &[u8]) -> io::Result<bool> {
    let mut child = match Command::new("tmux")
        .args(["load-buffer", "-w", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };

    let written = child.stdin.take().expect("piped tmux stdin").write_all(text);
    let output = child.wait_with_output()?;
    if output.status.success() {
        written?;
        return Ok(true);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    // tmux before 3.2 prints the load-buffer usage for the unknown -w flag.
    if stderr.lines().any(|line| line.starts_with("usage: load-buffer ")) {
        return Ok(false);
    }
    let detail = stderr.trim();
    if detail.is_empty() {
        return Err(io::Error::other(format!(
            "tmux load-buffer exited with {}",
            output.status
        )));
    }
    Err(io::Error::other(format!("tmux load-buffer: {detail}")))
}

/// OSC 52 accepts standard padded Base64. In tmux passthrough, double
/// the OSC introducer's ESC and enclose the sequence in DCS.
fn osc52_sequence(text: &[u8], tmux: bool) -> Vec<u8> {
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
    #[ignore = "manual release-mode selection measurement"]
    fn selection_measurement() {
        use std::{hint::black_box, time::Instant};

        let area = Rect::new(0, 0, 168, 48);
        let mut buffer = Buffer::empty(area);
        let mut rows = SelectableText::default();
        let ascii = "a".repeat(128);
        for y in 0..area.height {
            for x in 0..128 {
                buffer[(x, y)].set_symbol("a");
            }
        }
        let mut snapshot = vec![vec![' '; usize::from(area.width)]; usize::from(area.height)];
        let previous = |buffer: &mut Buffer, selection: Selection, snapshot: &mut [Vec<char>]| {
            for (y, row) in snapshot.iter_mut().enumerate() {
                row.fill(' ');
                for (x, cell) in row.iter_mut().enumerate() {
                    *cell = buffer[(x as u16, y as u16)].symbol().chars().next().unwrap_or(' ');
                }
            }
            let (sx, sy, ex, ey) = selection.normalized();
            for y in sy..=ey {
                let row = &snapshot[usize::from(y)];
                let start = if y == sy { sx } else { 0 };
                let end = row.iter().rposition(|&cell| cell != ' ').unwrap() as u16;
                let end = if y == ey { ex.min(end) } else { end };
                for x in start..=end {
                    let cell = &mut buffer[(x, y)];
                    cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
                }
            }
        };
        let previous_copy = |selection: Selection, snapshot: &[Vec<char>]| {
            let (sx, sy, ex, ey) = selection.normalized();
            let mut lines = Vec::new();
            for y in sy..=ey {
                let row = &snapshot[usize::from(y)];
                let start = if y == sy { usize::from(sx) } else { 0 };
                let end = if y == ey { usize::from(ex) } else { row.len() - 1 };
                let line: String = row[start..=end].iter().collect();
                lines.push(line.trim_end().to_string());
            }
            lines.join("\n")
        };
        let iterations = 5_000;
        for selected_rows in [1, 4, 24, 48] {
            let selection = Selection { anchor: (2, 0), end: (31, selected_rows - 1) };
            let start = Instant::now();
            for _ in 0..iterations {
                previous(black_box(&mut buffer), black_box(selection), &mut snapshot);
            }
            let old = start.elapsed().as_secs_f64();
            let start = Instant::now();
            for _ in 0..iterations {
                rows.reset(area);
                for y in 0..area.height {
                    rows.push(y, 128, false, Some(black_box(&ascii)));
                }
                rows.highlight(black_box(&mut buffer), black_box(selection));
            }
            let new = start.elapsed().as_secs_f64();
            eprintln!(
                "{selected_rows:2} selected rows: {:.2} → {:.2} µs per highlight ({:.1}×)",
                old * 1e6 / f64::from(iterations), new * 1e6 / f64::from(iterations), old / new,
            );
            assert_eq!(rows.copy(&buffer, selection).unwrap(), previous_copy(selection, &snapshot));
            let start = Instant::now();
            for _ in 0..iterations {
                black_box(previous_copy(black_box(selection), black_box(&snapshot)));
            }
            let old_copy = start.elapsed().as_secs_f64();
            let start = Instant::now();
            for _ in 0..iterations {
                black_box(rows.copy(black_box(&buffer), black_box(selection)));
            }
            let new_copy = start.elapsed().as_secs_f64();
            eprintln!(
                "   highlight + copy: {:.2} → {:.2} µs ({:.1}×)",
                (old + old_copy) * 1e6 / f64::from(iterations),
                (new + new_copy) * 1e6 / f64::from(iterations),
                (old + old_copy) / (new + new_copy),
            );
        }
    }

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
