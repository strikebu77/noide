use std::cmp::Reverse;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::SystemTime;

use crate::{BINARY_CHECK_BYTES, TAB_WIDTH};

const BLOCK_BYTES: usize = 64 * 1024;
// Leave lookahead at a block boundary for multi-codepoint glyphs.
const GLYPH_LOOKAHEAD: usize = 256;
const HISTORY_ROWS: usize = 64;
const MAX_CHECKPOINTS: usize = 4096;

pub(super) const READ_ERROR: &str = "(cannot read file)";

#[derive(PartialEq, Eq)]
struct FileVersion {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl From<&Metadata> for FileVersion {
    fn from(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Anchor {
    pub(super) line: usize,
    byte_in_line: u64,
    tab: usize,
}

impl Anchor {
    pub(super) fn line(line: usize) -> Self {
        Self {
            line,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
pub(crate) struct TextRow {
    pub(crate) line_number: Option<usize>,
    pub(crate) text: Arc<str>,
}

struct Page {
    anchor: Anchor,
    rows: Vec<TextRow>,
}

struct Request {
    width: usize,
    height: usize,
    scroll: Vec<isize>,
}

struct Worker {
    request: mpsc::Sender<Request>,
    reply: mpsc::Receiver<Result<Page, &'static str>>,
    canceled: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Relaxed);
    }
}

/// A streamed preview holds at most one worker request and one visible page.
/// Input and drawing are independent of opening, reading, or seeking the file.
pub(crate) struct TextStream {
    path: PathBuf,
    version: FileVersion,
    worker: Option<Worker>,
    anchor: Anchor,
    geometry: (usize, usize),
    scroll: Vec<isize>,
    sent_scroll: Vec<isize>,
    pending: bool,
    pub(crate) rows: Vec<TextRow>,
    pub(crate) error: Option<&'static str>,
}

impl TextStream {
    pub(crate) fn new(path: PathBuf, metadata: &Metadata) -> Self {
        Self {
            path,
            version: metadata.into(),
            worker: None,
            anchor: Anchor::default(),
            geometry: (0, 0),
            scroll: Vec::new(),
            sent_scroll: Vec::new(),
            pending: false,
            rows: Vec::new(),
            error: None,
        }
    }

    pub(super) fn same_file_version(&self, other: &Self) -> bool {
        self.path == other.path
            && self.version.modified.is_some()
            && self.version == other.version
            && other.error != Some(READ_ERROR)
    }

    pub(super) fn anchor(&self) -> Anchor {
        self.anchor
    }

    pub(super) fn seek(&mut self, anchor: Anchor) {
        self.anchor = anchor;
        self.worker = None;
        self.pending = false;
        self.geometry = (0, 0);
        self.scroll.clear();
        self.sent_scroll.clear();
        self.error = None;
    }

    pub(super) fn restore(&mut self, mut old: Self) {
        self.anchor = old.anchor;
        self.rows = std::mem::take(&mut old.rows);
        self.scroll = std::mem::take(&mut old.sent_scroll);
        self.scroll.append(&mut old.scroll);
    }

    pub(crate) fn gutter(&self) -> usize {
        // The byte length is an upper bound on logical lines. Reserve a
        // stable width without first scanning for the actual line count.
        self.version.len.max(1).ilog10() as usize + 2
    }

    pub(crate) fn scroll(&mut self, steps: isize) {
        if steps == 0 || self.error.is_some() {
            return;
        }
        if let Some(last) = self.scroll.last_mut()
            && last.signum() == steps.signum()
        {
            *last = last.saturating_add(steps);
        } else {
            self.scroll.push(steps);
        }
    }

    pub(crate) fn request_page(&mut self, width: usize, height: usize) {
        if self.pending
            || self.error.is_some()
            || width == 0
            || height == 0
            || (self.geometry == (width, height) && self.scroll.is_empty())
        {
            return;
        }
        let request = Request {
            width,
            height,
            scroll: std::mem::take(&mut self.scroll),
        };
        self.sent_scroll.clone_from(&request.scroll);
        if self.worker.is_none() {
            self.worker = Worker::spawn(self.path.clone(), self.anchor).ok();
        }
        self.geometry = (width, height);
        self.pending = self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.request.send(request).is_ok());
        if !self.pending {
            self.error = Some(READ_ERROR);
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    pub(crate) fn poll(&mut self) -> bool {
        if !self.pending {
            return false;
        }
        let reply = match self.worker.as_ref().unwrap().reply.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err(READ_ERROR),
        };
        self.pending = false;
        self.sent_scroll.clear();
        match reply {
            Ok(page) => {
                self.anchor = page.anchor;
                self.rows = page.rows;
            }
            Err(message) => {
                self.rows.clear();
                self.error = Some(message);
                self.worker = None;
            }
        }
        true
    }
}

impl Worker {
    fn spawn(path: PathBuf, anchor: Anchor) -> io::Result<Self> {
        let (request, requests) = mpsc::channel::<Request>();
        let (replies, reply) = mpsc::channel();
        let canceled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&canceled);
        std::thread::Builder::new()
            .name("file preview".into())
            .spawn(move || {
                let Ok(first) = requests.recv() else { return };
                let mut viewport = match Viewport::open(&path, stop) {
                    Ok(viewport) => viewport,
                    Err(error) => {
                        let _ = replies.send(Err(error));
                        return;
                    }
                };
                let mut request = first;
                loop {
                    let page = viewport.render(request, anchor).map_err(|_| READ_ERROR);
                    let failed = page.is_err();
                    if replies.send(page).is_err() || failed {
                        break;
                    }
                    let Ok(next) = requests.recv() else { break };
                    request = next;
                }
            })?;
        Ok(Self {
            request,
            reply,
            canceled,
        })
    }
}

/// A row boundary in the source. Tabs can straddle rows at narrow widths,
/// so several successive boundaries can share a byte offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Position {
    byte: u64,
    line_start: u64,
    line: usize,
    tab: usize,
}

impl Position {
    fn start(byte: u64, line: usize) -> Self {
        Self {
            byte,
            line_start: byte,
            line,
            tab: 0,
        }
    }

    fn order(self) -> (u64, Reverse<usize>) {
        (self.byte, Reverse(self.tab))
    }

    fn anchor(self) -> Anchor {
        Anchor {
            line: self.line,
            byte_in_line: self.byte - self.line_start,
            tab: self.tab,
        }
    }
}

struct CachedRow {
    start: Position,
    next: Position,
    text: TextRow,
}

struct Viewport {
    file: FileBlocks,
    width: usize,
    top: usize,
    rows: VecDeque<CachedRow>,
    // Ordinary lines can be recovered by finding the previous newline.
    // For very long wrapped lines, remember sparse row boundaries so
    // scrolling backwards doesn't have to replay the whole line each time.
    checkpoints: BTreeMap<u64, Position>,
    checkpoint_spacing: u64,
}

impl Viewport {
    fn open(path: &Path, canceled: Arc<AtomicBool>) -> Result<Self, &'static str> {
        let file = crate::util::open_nonblocking(path).map_err(|_| READ_ERROR)?;
        let metadata = file.metadata().map_err(|_| READ_ERROR)?;
        if !metadata.is_file() {
            return Err("(not a regular file)");
        }
        let mut file = FileBlocks::new(file, metadata.len(), canceled);
        let prefix = file.bytes_at(0).map_err(|_| READ_ERROR)?;
        if memchr::memchr(0, &prefix[..prefix.len().min(BINARY_CHECK_BYTES)]).is_some() {
            return Err("(binary file)");
        }
        Ok(Self {
            file,
            width: 0,
            top: 0,
            rows: VecDeque::new(),
            checkpoints: BTreeMap::new(),
            checkpoint_spacing: BLOCK_BYTES as u64,
        })
    }

    fn render(&mut self, request: Request, anchor: Anchor) -> io::Result<Page> {
        if self.width != request.width {
            let (start, anchor) = if let Some(row) = self.rows.get(self.top) {
                (
                    Position::start(row.start.line_start, row.start.line),
                    row.start.anchor(),
                )
            } else {
                (self.file.find_line(anchor.line)?, anchor)
            };
            self.width = request.width;
            self.top = 0;
            self.rows.clear();
            self.checkpoints.clear();
            self.checkpoint_spacing = BLOCK_BYTES as u64;
            let mut at = start;
            while let Some(row) = self.read_row(at)? {
                at = row.next;
                let found = at.line != start.line
                    || (at.byte - start.byte, Reverse(at.tab))
                        > (anchor.byte_in_line, Reverse(anchor.tab));
                self.rows.push_back(row);
                if found {
                    break;
                }
                if self.rows.len() > HISTORY_ROWS + 1 {
                    self.rows.pop_front();
                }
            }
            self.top = self.rows.len().saturating_sub(1);
        }

        for steps in request.scroll {
            for _ in 0..steps.unsigned_abs() {
                if steps > 0 {
                    if !self.fill(self.top + 2)? {
                        break;
                    }
                    self.top += 1;
                    if self.top > HISTORY_ROWS {
                        self.rows.pop_front();
                        self.top -= 1;
                    }
                } else {
                    if self.top == 0 && !self.prepend()? {
                        break;
                    }
                    self.top -= 1;
                }
            }
        }
        let end = self.top + request.height;
        self.rows.truncate(end + HISTORY_ROWS);
        self.fill(end)?;
        Ok(Page {
            anchor: self
                .rows
                .get(self.top)
                .map_or(Anchor::default(), |row| row.start.anchor()),
            rows: self
                .rows
                .iter()
                .skip(self.top)
                .take(request.height)
                .map(|row| row.text.clone())
                .collect(),
        })
    }

    fn fill(&mut self, len: usize) -> io::Result<bool> {
        while self.rows.len() < len {
            let Some(last) = self.rows.back() else {
                return Ok(false);
            };
            let Some(row) = self.read_row(last.next)? else {
                return Ok(false);
            };
            self.rows.push_back(row);
        }
        Ok(true)
    }

    fn prepend(&mut self) -> io::Result<bool> {
        let Some(first) = self.rows.front().map(|row| row.start) else {
            return Ok(false);
        };
        if first.byte == 0 {
            return Ok(false);
        }
        let line = first.line - usize::from(first.byte == first.line_start);
        let checkpoint = self
            .checkpoints
            .range(..first.byte)
            .next_back()
            .map(|(_, position)| *position)
            .filter(|position| position.line == line);
        let mut at = match checkpoint {
            Some(position) => position,
            None if line == first.line => Position::start(first.line_start, line),
            None => Position::start(self.file.previous_line(first.byte)?, line),
        };

        let mut prior = VecDeque::new();
        while at.order() < first.order() {
            let Some(row) = self.read_row(at)? else {
                return Ok(false);
            };
            at = row.next;
            prior.push_back(row);
            if prior.len() > HISTORY_ROWS {
                prior.pop_front();
            }
        }
        if at != first || prior.is_empty() {
            return Ok(false); // The file changed during a read.
        }
        self.top = prior.len();
        while let Some(row) = prior.pop_back() {
            self.rows.push_front(row);
        }
        Ok(true)
    }

    fn read_row(&mut self, start: Position) -> io::Result<Option<CachedRow>> {
        self.file.check_canceled()?;
        if start.tab == 0 && self.file.bytes_at(start.byte)?.is_empty() {
            return Ok(None);
        }
        let mut at = start;
        let mut text = String::new();
        let mut column = 0;
        loop {
            if at.tab != 0 {
                let spaces = at.tab.min(self.width - column);
                text.extend(std::iter::repeat_n(' ', spaces));
                at.tab -= spaces;
                column += spaces;
                if at.tab > 0 {
                    break;
                }
            }
            let bytes = self.file.bytes_at(at.byte)?;
            match bytes {
                [b'\r', b'\n', ..] => {
                    at = Position::start(at.byte + 2, at.line + 1);
                    break;
                }
                [b'\n', ..] => {
                    at = Position::start(at.byte + 1, at.line + 1);
                    break;
                }
                [] => break,
                [b'\t', ..] => {
                    at.tab = TAB_WIDTH as usize - column % TAB_WIDTH as usize;
                    at.byte += 1;
                }
                _ if column == self.width => break,
                _ => {
                    let prefix = &bytes[..bytes.len().min(self.width - column)];
                    let end = memchr::memchr3(b'\r', b'\n', b'\t', prefix).unwrap_or(prefix.len());
                    let prefix = &prefix[..end];
                    let mut ascii = if prefix.is_ascii() {
                        prefix.len()
                    } else {
                        prefix.iter().take_while(|byte| byte.is_ascii()).count()
                    };
                    if ascii > 0 && bytes.get(ascii).is_some_and(|byte| !byte.is_ascii()) {
                        ascii -= 1; // The last ASCII byte may have a combining mark.
                    }
                    if ascii > 0 {
                        text.push_str(std::str::from_utf8(&prefix[..ascii]).unwrap());
                        at.byte += ascii as u64;
                        column += ascii;
                        continue;
                    }
                    let lookahead = &bytes[..bytes.len().min(GLYPH_LOOKAHEAD)];
                    let valid = match std::str::from_utf8(lookahead) {
                        Ok(valid) => valid,
                        Err(error) => std::str::from_utf8(&lookahead[..error.valid_up_to()]).unwrap(),
                    };
                    let mut char_buf = [0; 4];
                    let (glyph, len) = if valid.is_empty() {
                        let (ch, len) = decode_char(bytes);
                        (&*ch.encode_utf8(&mut char_buf), len)
                    } else {
                        let glyph = crate::util::preview_glyph(valid);
                        (glyph, glyph.len())
                    };
                    let (symbol, cells) = crate::util::preview_symbol(glyph, self.width);
                    if column + cells > self.width {
                        break;
                    }
                    text.push_str(symbol);
                    at.byte += len as u64;
                    column += cells;
                }
            }
        }
        self.remember(start);
        Ok(Some(CachedRow {
            start,
            next: at,
            text: TextRow {
                line_number: (start.byte == start.line_start).then_some(start.line + 1),
                text: text.into(),
            },
        }))
    }

    fn remember(&mut self, at: Position) {
        if at.byte - at.line_start < self.checkpoint_spacing {
            return;
        }
        let block = at.byte / self.checkpoint_spacing * self.checkpoint_spacing;
        if self.checkpoints.range(block..=at.byte).next().is_none() {
            self.checkpoints.insert(at.byte, at);
        }
        if self.checkpoints.len() > MAX_CHECKPOINTS {
            self.checkpoint_spacing *= 2;
            let mut previous = None;
            self.checkpoints.retain(|&byte, _| {
                let block = byte / self.checkpoint_spacing;
                previous.replace(block) != Some(block)
            });
        }
    }
}

/// Cache one aligned block and up to three overlapping
/// bytes, enough to decode UTF-8 and CRLF across a block boundary.
struct FileBlocks {
    file: File,
    len: u64,
    start: u64,
    valid: usize,
    data: Box<[u8]>,
    canceled: Arc<AtomicBool>,
}

impl FileBlocks {
    fn new(file: File, len: u64, canceled: Arc<AtomicBool>) -> Self {
        Self {
            file,
            len,
            start: 0,
            valid: 0,
            data: vec![0; BLOCK_BYTES + GLYPH_LOOKAHEAD].into_boxed_slice(),
            canceled,
        }
    }

    fn check_canceled(&self) -> io::Result<()> {
        if self.canceled.load(Ordering::Relaxed) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(())
    }

    fn bytes_at(&mut self, byte: u64) -> io::Result<&[u8]> {
        if byte >= self.len {
            return Ok(&[]);
        }
        let start = byte / BLOCK_BYTES as u64 * BLOCK_BYTES as u64;
        if self.start != start || self.valid == 0 {
            self.check_canceled()?;
            self.file.seek(SeekFrom::Start(start))?;
            let wanted = (self.len - start).min(self.data.len() as u64) as usize;
            self.valid = 0;
            while self.valid < wanted {
                match self.file.read(&mut self.data[self.valid..wanted]) {
                    Ok(0) => {
                        self.len = start + self.valid as u64;
                        break;
                    }
                    Ok(n) => self.valid += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            self.start = start;
        }
        let index = ((byte - start) as usize).min(self.valid);
        Ok(&self.data[index..self.valid])
    }

    fn find_line(&mut self, target: usize) -> io::Result<Position> {
        let mut at = Position::default();
        let mut byte = 0;
        while at.line < target {
            let end = self.len;
            let bytes = self.bytes_at(byte)?;
            let count = bytes.len().min(BLOCK_BYTES - byte as usize % BLOCK_BYTES);
            if count == 0 {
                break;
            }
            for newline in memchr::memchr_iter(b'\n', &bytes[..count]) {
                let next = byte + newline as u64 + 1;
                if next >= end {
                    return Ok(at);
                }
                at = Position::start(next, at.line + 1);
                if at.line == target {
                    return Ok(at);
                }
            }
            byte += count as u64;
        }
        Ok(at)
    }

    fn previous_line(&mut self, byte: u64) -> io::Result<u64> {
        let mut end = byte - 1; // Skip the separator immediately before this line.
        while end > 0 {
            let start = (end - 1) / BLOCK_BYTES as u64 * BLOCK_BYTES as u64;
            let bytes = self.bytes_at(start)?;
            let prefix = &bytes[..bytes.len().min((end - start) as usize)];
            if let Some(index) = memchr::memrchr(b'\n', prefix) {
                return Ok(start + index as u64 + 1);
            }
            end = start;
        }
        Ok(0)
    }
}

fn decode_char(bytes: &[u8]) -> (char, usize) {
    let first = bytes[0];
    let width = match first {
        0..=0x7f => return (first as char, 1),
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return ('�', 1),
    };
    let bytes = &bytes[..bytes.len().min(width)];
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.chars().next().unwrap(), width),
        Err(error) => ('�', error.error_len().unwrap_or(bytes.len())),
    }
}
