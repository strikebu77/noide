//! Detect graphics without leaving a timed-out stdin reader behind.

use crossterm::event::{self, Event};
#[cfg(any(test, unix))]
use ratatui_image::picker::cap_parser::{Parser, Response};
use ratatui_image::{
    FontSize,
    picker::{Picker, ProtocolType},
};
use std::{io, time::Duration};

#[derive(Clone, Default)]
struct TerminalHints {
    program: String,
    term: String,
    tmux: bool,
    zellij: bool,
    iterm: bool,
    wezterm: bool,
    konsole: bool,
}

impl TerminalHints {
    fn from_env() -> Self {
        let program = std::env::var("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let term = std::env::var("TERM").unwrap_or_default();
        Self {
            // Match Picker's transport detection, so its encoded output and
            // our capability queries agree on whether tmux wrapping is needed.
            tmux: term.starts_with("tmux") || program == "tmux",
            zellij: std::env::var_os("ZELLIJ").is_some()
                || std::env::var_os("ZELLIJ_SESSION_NAME").is_some(),
            iterm: std::env::var_os("ITERM_SESSION_ID").is_some()
                || std::env::var("LC_TERMINAL").is_ok_and(|s| s == "iTerm2"),
            wezterm: std::env::var_os("WEZTERM_EXECUTABLE").is_some(),
            konsole: std::env::var_os("KONSOLE_VERSION").is_some(),
            program,
            term,
        }
    }

    fn prefer_iterm(&self) -> bool {
        self.wezterm || self.konsole || self.program == "wezterm" || self.program == "rio"
    }

    fn protocol_hint(&self) -> Option<ProtocolType> {
        if self.prefer_iterm()
            || self.iterm
            || matches!(
                self.program.as_str(),
                "iterm.app" | "iterm2" | "vscode" | "mintty" | "tabby" | "bobcat"
            )
        {
            Some(ProtocolType::Iterm2)
        } else if !self.tmux && (self.program == "ghostty" || self.term == "xterm-kitty") {
            Some(ProtocolType::Kitty)
        } else {
            None
        }
    }
}

fn forced_protocol(value: &str) -> Option<ProtocolType> {
    match value.to_ascii_lowercase().as_str() {
        "kitty" => Some(ProtocolType::Kitty),
        "iterm2" => Some(ProtocolType::Iterm2),
        "sixel" => Some(ProtocolType::Sixel),
        "halfblocks" | "none" => Some(ProtocolType::Halfblocks),
        _ => None,
    }
}

#[derive(Default)]
struct TerminalReply {
    kitty: bool,
    sixel: bool,
    font: Option<FontSize>,
    answered: bool,
}

impl TerminalReply {
    #[cfg(any(test, unix))]
    fn accept(&mut self, response: Response) -> bool {
        self.answered = true;
        match response {
            Response::Kitty => self.kitty = true,
            Response::Sixel => self.sixel = true,
            Response::CellSize(Some((w, h))) if w > 0 && h > 0 => {
                self.font = Some(FontSize::new(w, h));
            }
            Response::Status => return true,
            _ => {}
        }
        false
    }

    fn protocol(&self, hints: &TerminalHints) -> ProtocolType {
        // An unanswered passthrough query proves nothing about the outer
        // terminal. In particular, stale inherited env vars are insufficient.
        if hints.tmux && !self.answered {
            return ProtocolType::Halfblocks;
        }
        if self.kitty && !hints.prefer_iterm() {
            ProtocolType::Kitty
        } else if hints.prefer_iterm() {
            ProtocolType::Iterm2
        } else if self.sixel {
            ProtocolType::Sixel
        } else {
            hints.protocol_hint().unwrap_or(ProtocolType::Halfblocks)
        }
    }
}

fn window_font_size() -> Option<FontSize> {
    let size = crossterm::terminal::window_size().ok()?;
    if size.columns == 0 || size.rows == 0 {
        return None;
    }
    let (w, h) = (size.width / size.columns, size.height / size.rows);
    (w > 0 && h > 0).then_some(FontSize::new(w, h))
}

/// Construct from a measured font without invoking the library's detached
/// stdin-reader query. This is the only public constructor accepting a font
/// in ratatui-image 11; the recommended query constructor can leak its reader.
#[allow(deprecated)]
fn picker_with_font(font: FontSize) -> Picker {
    Picker::from_fontsize(font)
}

/// The event loop starts detection when a visible image needs a picker. On
/// Unix the query temporarily owns input on the same thread as crossterm.
#[derive(Default)]
pub(crate) struct PickerProbe {
    #[cfg(unix)]
    pub(crate) last_input_probe: Option<std::time::Instant>,
    #[cfg(unix)]
    query: Option<unix::Query>,
    #[cfg(unix)]
    kitty_replies: Option<unix::KittyReplies>,
    #[cfg(unix)]
    event: Option<Event>,
}

impl PickerProbe {
    pub(crate) fn start(&mut self) -> Option<Picker> {
        #[cfg(unix)]
        if self.query.is_some() {
            return None;
        }

        let hints = TerminalHints::from_env();
        let force = std::env::var("NOIDE_IMG")
            .ok()
            .as_deref()
            .and_then(forced_protocol);
        if force == Some(ProtocolType::Halfblocks) || (hints.zellij && force.is_none()) {
            return Some(Picker::halfblocks());
        }
        let font = window_font_size();
        // Constructing a picker enables tmux passthrough for this pane.
        let mut base = picker_with_font(font.unwrap_or(FontSize::new(10, 20)));
        if let Some(protocol) = force
            && font.is_some()
        {
            base.set_protocol_type(protocol);
            return Some(base);
        }

        #[cfg(unix)]
        if let Some(query) = unix::Query::start(base.clone(), &hints, force) {
            self.query = Some(query);
            self.kitty_replies = (!hints.prefer_iterm()).then(unix::KittyReplies::default);
            return None;
        }
        #[cfg(unix)]
        let reply = TerminalReply::default();
        #[cfg(not(unix))]
        let reply = query_terminal();
        Some(select_picker(base, &hints, force, reply))
    }

    pub(crate) fn poll(
        &mut self,
        timeout: Duration,
        picker: &mut Option<Picker>,
    ) -> io::Result<bool> {
        #[cfg(unix)]
        { self.last_input_probe = Some(std::time::Instant::now()); }
        self.poll_input(timeout, picker)
    }

    pub(crate) fn poll_input(&mut self, timeout: Duration, picker: &mut Option<Picker>) -> io::Result<bool> {
        #[cfg(unix)]
        {
            if self.event.is_some() {
                return Ok(true);
            }
            if self.query.is_some() || self.kitty_replies.is_some() {
                let pending = &mut self.query;
                let mut next_event = |wait| {
                    if let Some(query) = pending {
                        let next = query.poll(wait)?;
                        if query.finished() {
                            *picker = pending.take().map(unix::Query::finish).transpose()?;
                        }
                        Ok(next)
                    } else if event::poll(wait)? {
                        event::read().map(Some)
                    } else {
                        Ok(None)
                    }
                };
                self.event = match &mut self.kitty_replies {
                    Some(replies) => replies.poll(timeout, next_event)?,
                    None => next_event(timeout)?,
                };
                return Ok(self.event.is_some());
            }
        }
        #[cfg(not(unix))]
        let _ = picker;
        event::poll(timeout)
    }

    #[cfg(unix)]
    pub(crate) fn has_input_deadline(&self) -> bool {
        self.query.is_some() || self.kitty_replies.as_ref().is_some_and(|r| r.has_deadline())
    }

    pub(crate) fn read(&mut self) -> io::Result<Event> {
        #[cfg(unix)]
        {
            self.last_input_probe = Some(std::time::Instant::now());
            if let Some(event) = self.event.take() { return Ok(event); }
        }
        event::read()
    }
}

fn select_picker(
    mut picker: Picker,
    hints: &TerminalHints,
    force: Option<ProtocolType>,
    reply: TerminalReply,
) -> Picker {
    if let Some(queried) = reply.font {
        let font = picker.font_size();
        if (queried.width, queried.height) != (font.width, font.height) {
            picker = picker_with_font(queried);
        }
    }
    picker.set_protocol_type(force.unwrap_or_else(|| reply.protocol(hints)));
    picker
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui_image::picker::cap_parser::QueryStdioOptions;
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        fs::{Mode, OFlags, open},
    };
    use std::io::{IsTerminal, Read, Write};
    use std::time::Instant;
    use std::{collections::VecDeque, fs::File};

    const REPLY_TIMEOUT: Duration = Duration::from_millis(500);
    const ESC_TIMEOUT: Duration = Duration::from_millis(10);
    const MAX_REPLY_BYTES: usize = 256;
    const KITTY_REPLY: &[u8] = b"\x1b_Gi=31;";

    pub(super) struct Query {
        tty: File,
        base: Picker,
        hints: TerminalHints,
        force: Option<ProtocolType>,
        deadline: Instant,
        complete: bool,
        reply: TerminalReply,
        pending: Vec<u8>,
        escape_since: Instant,
    }

    impl Query {
        pub(super) fn start(
            base: Picker,
            hints: &TerminalHints,
            force: Option<ProtocolType>,
        ) -> Option<Self> {
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return None;
            }
            let tty = open(
                "/dev/tty",
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
                Mode::empty(),
            )
            .ok()?;
            let options = QueryStdioOptions {
                blacklist_protocols: if hints.prefer_iterm() {
                    vec![ProtocolType::Kitty, ProtocolType::Sixel]
                } else {
                    vec![]
                },
                ..QueryStdioOptions::default()
            };
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(Parser::query(hints.tmux, options).as_bytes())
                .ok()?;
            stdout.flush().ok()?;
            let now = Instant::now();
            Some(Self {
                tty: File::from(tty),
                base,
                hints: hints.clone(),
                force,
                deadline: now + REPLY_TIMEOUT,
                complete: false,
                reply: TerminalReply::default(),
                pending: Vec::new(),
                escape_since: now,
            })
        }

        pub(super) fn finished(&self) -> bool {
            self.complete || Instant::now() >= self.deadline
        }

        pub(super) fn finish(self) -> io::Result<Picker> {
            // If the Kitty query was sent, its reply filter also sees these
            // bytes. This keeps a reply split at the deadline intact.
            if !self.hints.prefer_iterm() || !self.pending.starts_with(KITTY_REPLY) {
                event::buffer_input(&self.pending)?;
            }
            Ok(select_picker(
                self.base,
                &self.hints,
                self.force,
                self.reply,
            ))
        }

        pub(super) fn poll(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
            // try_read only consumes events already queued by buffer_input.
            // Calling crossterm's poll here could read an unfiltered reply.
            if let Some(event) = event::try_read() {
                return Ok(Some(event));
            }
            let now = Instant::now();
            let mut timeout = timeout.min(self.deadline.saturating_duration_since(now));
            if self.pending == b"\x1b" {
                timeout =
                    timeout.min((self.escape_since + ESC_TIMEOUT).saturating_duration_since(now));
            }
            let timeout = Timespec::try_from(timeout).unwrap_or_default();
            let mut fds = [PollFd::new(&self.tty, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(n) if n > 0 => {
                    let mut bytes = [0; 1024];
                    match self.tty.read(&mut bytes) {
                        Ok(0) => self.complete = true,
                        Ok(n) => self.feed(&bytes[..n])?,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => self.complete = true,
                    }
                }
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => self.complete = true,
            }
            if self.pending == b"\x1b" && self.escape_since.elapsed() >= ESC_TIMEOUT {
                self.pending.clear();
                return Ok(Some(Event::Key(event::KeyCode::Esc.into())));
            }
            Ok(event::try_read())
        }

        fn feed(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.pending.extend_from_slice(bytes);
            let mut keys = Vec::new();
            let mut input = self.pending.as_slice();
            let mut parser = Parser::new();
            while let Some(&first) = input.first() {
                match reply_prefix(input) {
                    ReplyPrefix::Complete(len) => {
                        self.reply.answered = true;
                        for &byte in &input[..len] {
                            for response in parser.push(char::from(byte)) {
                                self.complete |= self.reply.accept(response);
                            }
                        }
                        input = &input[len..];
                    }
                    ReplyPrefix::Partial => break,
                    ReplyPrefix::Other => {
                        keys.push(first);
                        input = &input[1..];
                    }
                }
            }
            let consumed = self.pending.len() - input.len();
            self.pending.drain(..consumed);
            self.escape_since = Instant::now();
            event::buffer_input(&keys)
        }
    }

    /// Crossterm decodes a Kitty graphics reply into Alt+_, printable keys,
    /// and Alt+\. Match the probe's image ID in those events so even a late
    /// reply stays out of the app's keyboard shortcuts.
    #[derive(Default)]
    pub(super) struct KittyReplies {
        prefix: Vec<Event>,
        in_payload: bool,
        deadline: Option<Instant>,
        ready: VecDeque<Event>,
    }

    impl KittyReplies {
        pub(super) fn has_deadline(&self) -> bool { self.deadline.is_some() }

        pub(super) fn poll(
            &mut self,
            timeout: Duration,
            mut next_event: impl FnMut(Duration) -> io::Result<Option<Event>>,
        ) -> io::Result<Option<Event>> {
            let until = Instant::now() + timeout;
            // Bound the work even when a stream of replies remains readable.
            for _ in 0..MAX_REPLY_BYTES + KITTY_REPLY.len() {
                if self.in_payload {
                    self.expire();
                }
                if let Some(event) = self.ready.pop_front() {
                    return Ok(Some(event));
                }
                let now = Instant::now();
                let wait = self.deadline.map_or(until, |end| until.min(end));
                let Some(event) = next_event(wait.saturating_duration_since(now))? else {
                    self.expire();
                    break;
                };
                self.receive(event);
            }
            Ok(self.ready.pop_front())
        }

        fn expire(&mut self) {
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                self.ready.extend(self.prefix.drain(..));
                self.in_payload = false;
                self.deadline = None;
            }
        }

        fn receive(&mut self, event: Event) {
            let Event::Key(KeyEvent {
                code: KeyCode::Char(ch),
                kind: KeyEventKind::Press,
                modifiers,
                ..
            }) = event
            else {
                if !self.in_payload {
                    self.ready.extend(self.prefix.drain(..));
                    self.deadline = None;
                }
                self.ready.push_back(event);
                return;
            };
            let printable = (modifiers - KeyModifiers::SHIFT).is_empty() && !ch.is_control();
            if self.in_payload {
                if ch == '\\' && modifiers == KeyModifiers::ALT {
                    self.in_payload = false;
                    self.deadline = None;
                    return;
                }
                if printable {
                    return;
                }
            }

            if !self.prefix.is_empty() {
                if printable && ch == char::from(KITTY_REPLY[self.prefix.len() + 1]) {
                    self.prefix.push(event);
                    if self.prefix.len() + 1 == KITTY_REPLY.len() {
                        self.prefix.clear();
                        self.in_payload = true;
                        self.deadline = Some(Instant::now() + REPLY_TIMEOUT);
                    } else {
                        self.deadline = Some(Instant::now() + ESC_TIMEOUT);
                    }
                    return;
                }
                self.ready.extend(self.prefix.drain(..));
                self.deadline = None;
            }
            if !self.in_payload && ch == '_' && modifiers == KeyModifiers::ALT {
                self.prefix.push(event);
                self.deadline = Some(Instant::now() + ESC_TIMEOUT);
            } else {
                self.ready.push_back(event);
            }
        }
    }

    enum ReplyPrefix {
        Complete(usize),
        Partial,
        Other,
    }

    #[cfg(test)]
    #[test]
    fn preserves_alt_underscore_and_an_unrelated_key() {
        let first = Event::Key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::ALT));
        let second = Event::Key(KeyCode::Down.into());
        let mut input = [first.clone(), second.clone()].into_iter();
        let mut filter = KittyReplies::default();
        assert_eq!(
            filter.poll(Duration::ZERO, |_| Ok(input.next())).unwrap(),
            Some(first)
        );
        assert_eq!(
            filter.poll(Duration::ZERO, |_| Ok(input.next())).unwrap(),
            Some(second)
        );
    }

    // Frame only replies to the queries we sent. The library parser interprets
    // them while crossterm retains all other bytes, including split key sequences.
    fn reply_prefix(input: &[u8]) -> ReplyPrefix {
        const STATUS: &[u8] = b"\x1b[0n";
        const CELL: &[u8] = b"\x1b[6;";
        const ATTRIBUTES: &[u8] = b"\x1b[?";
        if input.first() != Some(&0x1b) {
            return ReplyPrefix::Other;
        }
        if input.starts_with(STATUS) {
            return ReplyPrefix::Complete(STATUS.len());
        }
        if let Some(body) = input.strip_prefix(KITTY_REPLY) {
            let body = &body[..body.len().min(MAX_REPLY_BYTES)];
            return match memchr::memchr(0x1b, body) {
                Some(i) if body.get(i + 1) == Some(&b'\\') => {
                    ReplyPrefix::Complete(KITTY_REPLY.len() + i + 2)
                }
                Some(i) if i + 1 < body.len() => ReplyPrefix::Other,
                _ if body.len() < MAX_REPLY_BYTES => ReplyPrefix::Partial,
                _ => ReplyPrefix::Other,
            };
        }
        for (prefix, end) in [(CELL, b't'), (ATTRIBUTES, b'c')] {
            if let Some(body) = input.strip_prefix(prefix) {
                let body = &body[..body.len().min(MAX_REPLY_BYTES)];
                return match body.iter().position(|b| !b.is_ascii_digit() && *b != b';') {
                    Some(i) if body[i] == end => ReplyPrefix::Complete(prefix.len() + i + 1),
                    None if body.len() < MAX_REPLY_BYTES => ReplyPrefix::Partial,
                    _ => ReplyPrefix::Other,
                };
            }
        }
        if [KITTY_REPLY, STATUS, CELL, ATTRIBUTES]
            .iter()
            .any(|p| p.starts_with(input))
        {
            ReplyPrefix::Partial
        } else {
            ReplyPrefix::Other
        }
    }
}

#[cfg(not(unix))]
fn query_terminal() -> TerminalReply {
    // crossterm's cursor probe is bounded on platforms without pollable TTYs.
    // Keep graphics overrides/env hints available even when it fails.
    if crossterm::cursor::position().is_err() {
        return TerminalReply::default();
    }
    match Picker::from_query_stdio() {
        Ok(picker) => TerminalReply {
            kitty: picker.protocol_type() == ProtocolType::Kitty,
            sixel: picker.protocol_type() == ProtocolType::Sixel,
            font: Some(picker.font_size()),
            answered: true,
        },
        Err(_) => TerminalReply::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_survive_missing_or_invalid_font_reply() {
        let mut parser = Parser::new();
        let mut reply = TerminalReply::default();
        for byte in b"\x1b_Gi=31;OK\x1b\\\x1b[6;0;0t\x1b[0n" {
            for response in parser.push(char::from(*byte)) {
                reply.accept(response);
            }
        }
        assert_eq!(
            reply.protocol(&TerminalHints::default()),
            ProtocolType::Kitty
        );
        assert!(reply.font.is_none());
    }

    #[test]
    fn tmux_uses_confirmed_graphics_but_not_stale_environment() {
        let hints = TerminalHints {
            tmux: true,
            iterm: true,
            ..Default::default()
        };
        assert_eq!(
            TerminalReply::default().protocol(&hints),
            ProtocolType::Halfblocks
        );
        let reply = TerminalReply {
            kitty: true,
            answered: true,
            ..Default::default()
        };
        assert_eq!(reply.protocol(&hints), ProtocolType::Kitty);
    }

    #[test]
    fn known_terminals_use_working_protocols_and_explicit_override_wins() {
        let hints = TerminalHints {
            program: "wezterm".into(),
            ..Default::default()
        };
        let reply = TerminalReply {
            kitty: true,
            sixel: true,
            answered: true,
            ..Default::default()
        };
        assert_eq!(reply.protocol(&hints), ProtocolType::Iterm2);
        assert_eq!(forced_protocol("SiXeL"), Some(ProtocolType::Sixel));
        assert_eq!(forced_protocol("none"), Some(ProtocolType::Halfblocks));
        assert_eq!(forced_protocol("auto"), None);
    }
}
