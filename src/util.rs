use crate::TAB_WIDTH;
use ratatui::buffer::CellWidth;
use unicode_segmentation::UnicodeSegmentation;

/// Passive list rebuilds keep the selected item on the same screen row when
/// entries are inserted/removed above it. Offsets, like selection, index rows.
pub(crate) fn reselect_with_scroll(state: &mut ratatui::widgets::ListState, selected: Option<usize>) {
    let previous = state.selected();
    let offset = state.offset();
    state.select(selected);
    if let (Some(old), Some(new)) = (previous, selected) {
        *state.offset_mut() = if new >= old {
            offset.saturating_add(new - old)
        } else {
            offset.saturating_sub(old - new)
        };
    }
}

/// Opening with NONBLOCK keeps a file replaced by a FIFO between stat and
/// open from blocking either the UI or the worker. The opened fd is checked
/// by the caller before reading it.
pub(crate) fn open_nonblocking(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::fs::File;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(Into::into)
    }
    #[cfg(not(unix))]
    File::open(path)
}

pub(crate) fn platform_opener() -> &'static str {
    if cfg!(target_os = "macos") { "open" } else { "xdg-open" }
}

/// Use a text editor even when the file's desktop association executes it.
pub(crate) fn default_editor_command(path: &std::path::Path) -> std::process::Command {
    use std::process::Command;
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg("-t");
        cmd
    };
    #[cfg(windows)]
    let mut cmd = {
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        Command::new(std::path::PathBuf::from(windows).join("System32/notepad.exe"))
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = Command::new("vi");
    cmd.arg(path);
    cmd
}

pub(crate) fn spawn_detached(program: &str, path: &std::path::Path) -> std::io::Result<()> {
    let mut child = std::process::Command::new(program)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(())
}

pub(crate) fn editor_command(editor: &std::ffi::OsStr, path: &std::path::Path) -> std::io::Result<std::process::Command> {
    use std::ffi::OsString;
    use std::io::{Error, ErrorKind};
    use std::process::Command;

    // An existing absolute executable can contain unquoted spaces. Never
    // probe the checkout for an executable named after a whole command line.
    let literal = std::path::Path::new(editor);
    if literal.is_absolute() && literal.is_file() {
        let mut command = Command::new(literal);
        command.arg(path);
        return Ok(command);
    }

    #[cfg(unix)]
    let words = {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        shlex::bytes::split(editor.as_bytes())
            .map(|words| words.into_iter().map(OsString::from_vec).collect::<Vec<_>>())
    };
    #[cfg(not(unix))]
    let words = editor.to_str().and_then(shlex::split)
        .map(|words| words.into_iter().map(OsString::from).collect::<Vec<_>>());
    let words = words.ok_or_else(|| Error::new(ErrorKind::InvalidInput, "invalid editor command"))?;
    let (program, args) = words.split_first().filter(|(program, _)| !program.is_empty())
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "missing editor executable"))?;
    let mut command = Command::new(program);
    command.args(args).arg(path);
    Ok(command)
}

/// The first grapheme of a nonempty preview string. Ordinary ASCII needs no
/// Unicode segmentation, but an ASCII base can still have combining marks.
#[inline]
pub(crate) fn preview_glyph(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes[0].is_ascii() && bytes.get(1).is_none_or(u8::is_ascii) {
        &text[..1]
    } else {
        text.graphemes(true).next().unwrap()
    }
}

/// Keep terminal controls inert and give isolated zero-width graphemes and
/// glyphs too wide for the entire pane a visible, single-column replacement.
#[inline]
pub(crate) fn preview_symbol(glyph: &str, width: usize) -> (&str, usize) {
    if let [byte] = glyph.as_bytes() {
        return if byte.is_ascii_control() { ("�", 1) } else { (glyph, 1) };
    }
    if glyph.chars().next().is_some_and(char::is_control) {
        return ("�", 1);
    }
    let cells = usize::from(glyph.cell_width());
    if cells == 0 || cells > width { ("�", 1) } else { (glyph, cells) }
}

/// Count wrapped display rows using the same glyph widths as the renderer.
pub(crate) fn visual_row_count(mut text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    if text.is_ascii() && memchr::memchr(b'\t', text.as_bytes()).is_none() {
        return text.len().div_ceil(width).max(1);
    }
    let tab_width = usize::from(TAB_WIDTH);
    let mut rows = 1;
    let mut column = 0;
    while !text.is_empty() {
        let glyph = preview_glyph(text);
        text = &text[glyph.len()..];
        if glyph == "\t" {
            let end = column + tab_width - column % tab_width;
            rows += (end - 1) / width;
            column = (end - 1) % width + 1;
        } else {
            let (_, cells) = preview_symbol(glyph, width);
            if column + cells > width {
                rows += 1;
                column = 0;
            }
            column += cells;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::visual_row_count;

    #[test]
    fn wrapped_row_count_preserves_tab_columns_and_counts_terminal_cells() {
        assert_eq!(visual_row_count("abc\tz", 3), 2);
        assert_eq!(visual_row_count("é\t字\tz", 2), 5);
        assert_eq!(visual_row_count("ae\u{301}👩‍💻", 3), 2);
        assert_eq!(visual_row_count("abc", 3), 1);
        assert_eq!(visual_row_count("", 3), 1);
    }
}
