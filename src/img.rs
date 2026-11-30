//! Inline image preview: format whitelist, bounded decoding with an MRU
//! cache, and terminal-graphics protocol state.
//!
//! Rendering goes through `ratatui-image` (kitty unicode-placeholders /
//! iTerm2 / sixel, with unicode half-blocks as the floor that works in every
//! terminal). The terminal protocol is detected on the first visible image,
//! and a terminal with no graphics support gets a labeled text preview. Work is
//! *lazy and asynchronous*: selection/diff
//! builds only stash the raw bytes, and an idle slice starts at most one
//! background decode or render. Navigation never queues obsolete work, so
//! decode, quality downscale and encoding cannot stall input or pile up CPU work.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::Path,
    sync::{Arc, mpsc},
};

use image::{DynamicImage, ImageDecoder, imageops::FilterType};
use ratatui::layout::{Rect, Size};
use ratatui_image::{picker::Picker, protocol::Protocol, sliced::SlicedProtocol};

pub(crate) mod terminal;

/// Files/blobs larger than this are never decoded — the preview shows a
/// size placeholder instead. Bounds both the background decode CPU cost and
/// the bytes retained on diff views.
pub(crate) const IMG_MAX_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn read_image_file(path: &Path) -> Result<Vec<u8>, &'static str> {
    let file = crate::util::open_nonblocking(path).map_err(|_| "(cannot read file)")?;
    let metadata = file.metadata().map_err(|_| "(cannot read file)")?;
    if !metadata.is_file() {
        return Err("(not a regular file)");
    }
    read_image_bytes(file, metadata.len())
}

fn read_image_bytes(reader: impl Read, size: u64) -> Result<Vec<u8>, &'static str> {
    if size > IMG_MAX_BYTES {
        return Err("(image too large to preview)");
    }
    let mut bytes = Vec::with_capacity(size as usize + 1);
    // A regular file can grow after fstat. Read one extra byte to detect it.
    reader.take(IMG_MAX_BYTES + 1).read_to_end(&mut bytes)
        .map_err(|_| "(cannot read file)")?;
    if bytes.len() as u64 > IMG_MAX_BYTES {
        return Err("(image too large to preview)");
    }
    Ok(bytes)
}

/// Retain enough detail for large / high-density displays. The cache is also
/// bounded in bytes, so four large images cannot multiply this allocation.
pub(crate) const IMG_DECODE_BOUND: u32 = 4096;
const IMG_CACHE_BYTES: usize = 64 * 1024 * 1024;
const IMG_DECODE_BYTES: u64 = 128 * 1024 * 1024;

/// Decoded-image MRU cache entries (each ≤ IMG_DECODE_BOUND² pixels).
const IMG_CACHE_CAP: usize = 4;

/// Rows reserved for each image side inside a *combined* (many-file) diff
/// view, and the fallback when the pane geometry isn't known yet. Fixed so a
/// stack of files stays scannable — a single-file diff instead gives each
/// block the full pane height ([`ImgLayout`]), like the plain file view.
pub(crate) const IMG_DIFF_ROWS: u16 = 12;

/// Pane geometry a single-file diff's image blocks are sized for, captured
/// at build time. Every side's block reserves the full row budget — the
/// pane height minus the label row — so a single-file image diff presents
/// like the plain file view: the image fits and centers in a full-pane
/// field (`Resize::Fit` never enlarges past native size), and a modified
/// image pages cleanly between its old and new side. Compared against the
/// live geometry after every draw (`App::relayout_images_if_needed`), so
/// the first draw and later height changes rebuild the diff with the right
/// row count; row indices stay stable in between, which is what the scroll
/// math needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ImgLayout {
    /// Row budget per block: pane height minus the label row.
    pub(crate) max_rows: u16,
}

/// Whether the preview should treat this filename as an image. Extension
/// whitelist matching the decoders compiled into the `image` dependency —
/// conservative like the syntax `ext_alias` list: formats we can't decode
/// (svg, tiff, heic, …) keep the plain binary placeholder rather than a
/// misleading decode error.
pub(crate) fn is_image_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("gif")
        || ext.eq_ignore_ascii_case("webp")
        || ext.eq_ignore_ascii_case("bmp")
}

/// Content key for the decode cache: hash + length of the encoded bytes.
fn img_key(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish() ^ (bytes.len() as u64).rotate_left(32)
}

/// The preview pane's image (file view). `Pending` holds the raw bytes until
/// an idle slice starts the worker; `Ready` keeps the decoded image
/// plus a protocol built in the worker for the pane's current cell size (rebuilt
/// on resize; a failed encode settles into
/// `Failed` rather than retrying on every frame).
pub(crate) enum PaneImg {
    Pending {
        bytes: Arc<[u8]>,
    },
    /// The encoded bytes are being decoded by the single image worker. The
    /// job id prevents a result from an image we navigated away from being
    /// painted into the new selection.
    Loading {
        job_id: u64,
    },
    Ready {
        /// Shared with the decode cache, so a pane preview doesn't duplicate
        /// a potentially multi-megabyte pixel buffer merely to keep it hot.
        img: Arc<DynamicImage>,
        /// Original pixel dimensions (pre-downscale), for the footer label.
        dims: (u32, u32),
        /// Encoded protocol + the (cols, rows) pane size it was built for.
        proto: Option<(Protocol, u16, u16)>,
        /// Resize/encode in flight; a stale viewport never installs its result.
        render_job: Option<u64>,
    },
    Failed(&'static str),
}

/// Image-preview state owned by App (`app.img`), including the terminal picker
/// and the decoded-image MRU cache.
pub(crate) struct ImgState {
    pub(crate) picker: Option<Picker>,
    /// MRU cache of decoded (and bound-downscaled) images keyed by
    /// [`img_key`] of the *encoded* bytes, carrying the source's original
    /// pixel dimensions. Front = most recent.
    cache: Vec<(u64, Arc<DynamicImage>, (u32, u32))>,
    /// At most one decoder runs at once. Navigation never queues more work:
    /// the newly selected image remains `Pending` until this job lands, then
    /// starts on the next idle pass. This bounds CPU/memory while keeping the
    /// event loop responsive.
    decode_job: Option<DecodeJob>,
    render_job: Option<RenderJob>,
    next_job_id: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum RenderKind {
    Pane,
    Diff,
}

pub(crate) enum RenderedImage {
    Pane(Protocol),
    Diff(SlicedProtocol),
}

struct RenderJob {
    id: u64,
    size: Size,
    rx: mpsc::Receiver<Result<RenderedImage, &'static str>>,
}

pub(crate) struct RenderResult {
    pub(crate) job_id: u64,
    pub(crate) size: Size,
    pub(crate) rendered: Result<RenderedImage, &'static str>,
}

pub(crate) fn pane_image_size(area: Rect) -> Size {
    Size::new(area.width.saturating_sub(2), area.height.saturating_sub(1))
}

struct DecodeJob {
    id: u64,
    key: u64,
    rx: mpsc::Receiver<DecodeOutcome>,
}

pub(crate) type DecodedImage = (Arc<DynamicImage>, (u32, u32));
pub(crate) type DecodeOutcome = Result<DecodedImage, &'static str>;

/// Outcome of looking up or starting one decode request.
pub(crate) enum DecodeStart {
    Ready(Arc<DynamicImage>, (u32, u32)),
    Started(u64),
    /// Another image is already decoding. Call again after it completes; the
    /// request is deliberately not queued so rapid navigation cannot build a
    /// backlog of obsolete photos.
    Busy,
    Failed(&'static str),
}

pub(crate) struct DecodeResult {
    pub(crate) job_id: u64,
    pub(crate) decoded: DecodeOutcome,
}

impl ImgState {
    pub(crate) fn new() -> Self {
        Self {
            picker: None,
            cache: Vec::new(),
            decode_job: None,
            render_job: None,
            next_job_id: 1,
        }
    }

    pub(crate) fn caption(&self, dims: (u32, u32)) -> String {
        let text = self.picker.as_ref().is_none_or(|picker| {
            picker.protocol_type() == ratatui_image::picker::ProtocolType::Halfblocks
        });
        let suffix = if text { " · text preview" } else { "" };
        format!("{}×{}{suffix}", dims.0, dims.1)
    }

    /// Return cached pixels or start one background decode. Cache hits remain
    /// immediate; cache misses move all format decoding and downscaling off
    /// the event thread. Only one worker is allowed at a time.
    pub(crate) fn cached_or_start(&mut self, bytes: Arc<[u8]>) -> DecodeStart {
        if bytes.is_empty() {
            return DecodeStart::Failed("(empty image file)");
        }
        if bytes.len() as u64 > IMG_MAX_BYTES {
            return DecodeStart::Failed("(image too large to preview)");
        }
        let key = img_key(&bytes);
        if let Some(pos) = self.cache.iter().position(|(k, _, _)| *k == key) {
            let entry = self.cache.remove(pos);
            self.cache.insert(0, entry);
            let (_, img, dims) = &self.cache[0];
            return DecodeStart::Ready(Arc::clone(img), *dims);
        }
        if self.work_running() {
            return DecodeStart::Busy;
        }

        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("noide-image-decode".to_string())
            .spawn(move || {
                let _ = tx.send(decode_bounded(&bytes));
            })
            .is_err()
        {
            return DecodeStart::Failed("(cannot decode image)");
        }
        self.decode_job = Some(DecodeJob { id, key, rx });
        DecodeStart::Started(id)
    }

    /// Drain the single decoder without blocking. Successful pixels enter the
    /// MRU even when their view has gone stale, so navigating back is instant.
    pub(crate) fn try_finish_decode(&mut self) -> Option<DecodeResult> {
        let job = self.decode_job.as_ref()?;
        let decoded = match job.rx.try_recv() {
            Ok(decoded) => decoded,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("(cannot decode image)"),
        };
        let job = self.decode_job.take().expect("decode job disappeared");
        if let Ok((img, dims)) = &decoded {
            self.cache.insert(0, (job.key, Arc::clone(img), *dims));
            self.trim_cache();
        }
        Some(DecodeResult {
            job_id: job.id,
            decoded,
        })
    }

    pub(crate) fn decode_running(&self) -> bool {
        self.decode_job.is_some()
    }

    pub(crate) fn work_running(&self) -> bool {
        self.decode_running() || self.render_job.is_some()
    }

    fn trim_cache(&mut self) {
        let mut bytes = 0;
        let keep = self
            .cache
            .iter()
            .take(IMG_CACHE_CAP)
            .take_while(|(_, img, _)| {
                bytes += img.as_bytes().len();
                bytes <= IMG_CACHE_BYTES
            })
            .count();
        self.cache.truncate(keep);
    }

    /// Decode and encode share a single work slot. There is no queue: the
    /// latest visible request claims it once the previous result is drained.
    pub(crate) fn start_render(
        &mut self,
        img: Arc<DynamicImage>,
        size: Size,
        kind: RenderKind,
    ) -> Result<Option<u64>, &'static str> {
        if self.work_running() || size.width == 0 || size.height == 0 {
            return Ok(None);
        }
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        let picker = self.picker.get_or_insert_with(Picker::halfblocks).clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("noide-image-render".into())
            .spawn(move || {
                let _ = tx.send(encode_image(&picker, &img, size, kind));
            })
            .map_err(|_| "(cannot render image)")?;
        self.render_job = Some(RenderJob { id, size, rx });
        Ok(Some(id))
    }

    pub(crate) fn try_finish_render(&mut self) -> Option<RenderResult> {
        let job = self.render_job.as_ref()?;
        let rendered = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("(cannot render image)"),
        };
        let job = self.render_job.take().expect("render job disappeared");
        Some(RenderResult {
            job_id: job.id,
            size: job.size,
            rendered,
        })
    }
}

/// Decode and bound one image. This is intentionally free of application
/// state so it can run on the image worker. Protocol creation is a subsequent
/// worker job after the result is matched to the current view.
fn decode_bounded(bytes: &[u8]) -> DecodeOutcome {
    if bytes.is_empty() {
        return Err("(empty image file)");
    }
    if bytes.len() as u64 > IMG_MAX_BYTES {
        return Err("(image too large to preview)");
    }
    let decode_error = |err| match err {
        image::ImageError::Limits(_) => "(image too large to preview)",
        _ => "(cannot decode image)",
    };
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "(cannot decode image)")?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(IMG_DECODE_BYTES);
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(decode_error)?;
    if decoder.total_bytes() > IMG_DECODE_BYTES {
        return Err("(image too large to preview)");
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    img.apply_orientation(orientation);
    let dims = (img.width(), img.height());
    let img = if img.width() > IMG_DECODE_BOUND || img.height() > IMG_DECODE_BOUND {
        resize_quality(&img, IMG_DECODE_BOUND, IMG_DECODE_BOUND)
    } else {
        DynamicImage::ImageRgba8(img.into_rgba8())
    };
    Ok((Arc::new(img), dims))
}

/// Fit the actual pixel viewport, never enlarge a source or clone a large
/// buffer just to discard it. Called exclusively by the background encoder.
pub(crate) fn shrink_to_area(picker: &Picker, img: &DynamicImage, size: Size) -> DynamicImage {
    let font = picker.font_size();
    let w = size.width as u32 * font.width as u32;
    let h = size.height as u32 * font.height as u32;
    if w > 0 && h > 0 && (img.width() > w || img.height() > h) {
        resize_quality(img, w, h)
    } else {
        img.clone()
    }
}

/// Lanczos preserves fine detail without nearest-neighbour aliasing. Filter
/// premultiplied colors so invisible RGB cannot bleed into transparent edges.
/// For large reductions an area-average pass first bounds the Lanczos work.
fn resize_quality(img: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    let has_alpha = img.as_rgba8().map_or_else(
        || img.color().has_alpha(),
        |pixels| pixels.pixels().any(|p| p[3] != 255),
    );
    if !has_alpha {
        return resample(img, w, h);
    }
    let mut pixels = img.to_rgba8();
    for p in pixels.pixels_mut() {
        let alpha = p[3] as u16;
        for channel in &mut p.0[..3] {
            *channel = ((*channel as u16 * alpha + 127) / 255) as u8;
        }
    }
    let mut pixels = resample(&DynamicImage::ImageRgba8(pixels), w, h).into_rgba8();
    for p in pixels.pixels_mut() {
        let alpha = p[3] as u32;
        for channel in &mut p.0[..3] {
            *channel = if alpha == 0 {
                0
            } else {
                ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8
            };
        }
    }
    DynamicImage::ImageRgba8(pixels)
}

fn resample(img: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    let (iw, ih) = (w.saturating_mul(3), h.saturating_mul(3));
    if img.width() > iw || img.height() > ih {
        img.thumbnail(iw, ih).resize(w, h, FilterType::Lanczos3)
    } else {
        img.resize(w, h, FilterType::Lanczos3)
    }
}

fn encode_image(
    picker: &Picker,
    img: &DynamicImage,
    size: Size,
    kind: RenderKind,
) -> Result<RenderedImage, &'static str> {
    let shrunk = shrink_to_area(picker, img, size);
    let font = picker.font_size();
    let natural = ratatui_image::Resize::natural_size(&shrunk, font);
    // Pad to complete cells. In particular, the iTerm2 sliced encoder in
    // ratatui-image otherwise unconditionally enlarges small images to fill
    // their reserved diff block, using Nearest regardless of Resize::Fit.
    let (w, h) = (
        natural.width as u32 * font.width as u32,
        natural.height as u32 * font.height as u32,
    );
    let prepared = if (shrunk.width(), shrunk.height()) == (w, h) {
        shrunk
    } else {
        let mut padded = image::RgbaImage::new(w, h);
        image::imageops::replace(&mut padded, &shrunk.into_rgba8(), 0, 0);
        DynamicImage::ImageRgba8(padded)
    };
    let fit = ratatui_image::Resize::Fit(Some(FilterType::Lanczos3));
    match kind {
        RenderKind::Pane => picker
            .new_protocol(prepared, natural, fit)
            .map(RenderedImage::Pane),
        RenderKind::Diff => {
            SlicedProtocol::new_with_resize(picker, prepared, natural, fit).map(RenderedImage::Diff)
        }
    }
    .map_err(|_| "(cannot render image)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_reader_stops_at_the_limit_even_when_the_file_grows() {
        let limit = IMG_MAX_BYTES as usize;
        let source = vec![0; limit + 128];
        assert_eq!(read_image_bytes(&source[..limit], IMG_MAX_BYTES).unwrap().len(), limit);
        let mut growing = source.as_slice();
        assert_eq!(read_image_bytes(&mut growing, 0).unwrap_err(), "(image too large to preview)");
        assert_eq!(growing.len(), 127);
    }

    #[test]
    fn image_name_whitelist() {
        assert!(is_image_name("photo.png"));
        assert!(is_image_name("PHOTO.JPG"));
        assert!(is_image_name("a.b.jpeg"));
        assert!(is_image_name("anim.gif"));
        assert!(is_image_name("pic.webp"));
        assert!(is_image_name("old.BMP"));
        assert!(!is_image_name("vector.svg"));
        assert!(!is_image_name("scan.tiff"));
        assert!(!is_image_name("main.rs"));
        assert!(!is_image_name("png"));
        assert!(!is_image_name("archive.png.gz"));
    }

    fn finish_decode(st: &mut ImgState) -> DecodeResult {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(result) = st.try_finish_decode() {
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "image decoder timed out"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn shrink_to_area_downscales_only_oversized_sources() {
        let picker = Picker::halfblocks();
        let font = picker.font_size();
        let area = Size::new(10, 10); // 10×10 cells → 10fw × 10fh px
        let (bound_w, bound_h) = (10 * font.width as u32, 10 * font.height as u32);

        // Exceeds the area: scaled to fit inside it, aspect preserved.
        let big = DynamicImage::ImageRgba8(image::RgbaImage::new(1000, 500));
        let shrunk = shrink_to_area(&picker, &big, area);
        assert!(shrunk.width() <= bound_w && shrunk.height() <= bound_h);
        assert_eq!(shrunk.height(), shrunk.width() / 2);

        // Fits natively: handed on unchanged (the picker encodes it as-is).
        let small = DynamicImage::ImageRgba8(image::RgbaImage::new(8, 6));
        let kept = shrink_to_area(&picker, &small, area);
        assert_eq!((kept.width(), kept.height()), (8, 6));

        // A degenerate area never downscales (callers guard, but stay safe).
        let zero = shrink_to_area(&picker, &big, Size::new(0, 10));
        assert_eq!((zero.width(), zero.height()), (1000, 500));
    }

    #[test]
    fn quality_resize_filters_fine_patterns_instead_of_aliasing() {
        let input = DynamicImage::ImageRgb8(image::RgbImage::from_fn(300, 300, |x, y| {
            let v = if (x + y) % 2 == 0 { 0 } else { 255 };
            image::Rgb([v, v, v])
        }));
        for side in [100, 20] {
            let output = resize_quality(&input, side, side).to_rgb8();
            for p in output.pixels() {
                assert!((115..=140).contains(&p[0]), "checkerboard aliased: {p:?}");
            }
        }
    }

    #[test]
    fn quality_resize_does_not_leak_invisible_colors_into_edges() {
        let input = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(300, 90, |x, _| {
            image::Rgba(if x < 150 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 0]
            })
        }));
        for width in [100, 20] {
            let output = resize_quality(&input, width, 30).to_rgba8();
            assert!(output.pixels().any(|p| p[3] > 0 && p[3] < 255));
            for p in output.pixels().filter(|p| p[3] > 0) {
                assert_eq!(p[0], 255, "edge darkened: {p:?}");
                assert_eq!(p[1], 0, "transparent green bled into edge: {p:?}");
            }
        }
    }

    #[test]
    fn protocols_preserve_small_images_in_large_panes_and_diff_blocks() {
        use ratatui_image::picker::ProtocolType;
        let input = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            32,
            16,
            image::Rgba([200, 50, 30, 255]),
        ));
        let mut picker = Picker::halfblocks();
        let natural = ratatui_image::Resize::natural_size(&input, picker.font_size());
        for protocol in [
            ProtocolType::Halfblocks,
            ProtocolType::Kitty,
            ProtocolType::Iterm2,
            ProtocolType::Sixel,
        ] {
            picker.set_protocol_type(protocol);
            for kind in [RenderKind::Pane, RenderKind::Diff] {
                let rendered = encode_image(&picker, &input, Size::new(80, 30), kind).unwrap();
                let size = match rendered {
                    RenderedImage::Pane(p) => p.size(),
                    RenderedImage::Diff(p) => p.size(),
                };
                assert_eq!(size, natural, "{protocol:?} enlarged a native-size image");
            }
        }
    }

    #[test]
    fn decoding_keeps_large_display_detail_and_honors_exif_orientation() {
        let mut png = Vec::new();
        DynamicImage::new_rgb8(2000, 8)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (decoded, dims) = decode_bounded(&png).unwrap();
        assert_eq!(dims, (2000, 8));
        assert_eq!(
            decoded.width(),
            2000,
            "must not discard detail at the old 1600px cap"
        );

        let mut jpeg = Vec::new();
        DynamicImage::new_rgb8(30, 20)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        // EXIF Orientation=6 (rotate 90 degrees clockwise), little-endian TIFF.
        let exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut oriented = jpeg[..2].to_vec();
        oriented.extend_from_slice(b"\xff\xe1");
        oriented.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        oriented.extend_from_slice(exif);
        oriented.extend_from_slice(&jpeg[2..]);
        let (decoded, dims) = decode_bounded(&oriented).unwrap();
        assert_eq!(dims, (20, 30));
        assert_eq!((decoded.width(), decoded.height()), dims);
    }

    #[test]
    #[ignore = "manual release-mode image performance measurement"]
    fn image_render_measurement() {
        use ratatui_image::picker::ProtocolType;
        use std::time::Instant;
        let input = DynamicImage::ImageRgb8(image::RgbImage::from_fn(3840, 2160, |x, y| {
            image::Rgb([(x / 15) as u8, (y / 9) as u8, ((x + y) / 24) as u8])
        }));
        let mut picker = Picker::halfblocks();
        for protocol in [
            ProtocolType::Kitty,
            ProtocolType::Iterm2,
            ProtocolType::Sixel,
        ] {
            picker.set_protocol_type(protocol);
            let started = Instant::now();
            let rendered =
                encode_image(&picker, &input, Size::new(120, 45), RenderKind::Pane).unwrap();
            eprintln!(
                "3840x2160 -> 1200x900 {protocol:?}: {:?}",
                started.elapsed()
            );
            std::hint::black_box(rendered);
        }
    }

    #[test]
    fn decode_worker_roundtrip_cache_and_limits() {
        use DecodeStart::{Busy, Failed, Ready, Started};

        let mut st = ImgState::new();

        // A real 2×1 PNG via the image crate's encoder.
        let mut png: Vec<u8> = Vec::new();
        let img = image::RgbaImage::from_fn(2, 1, |x, _| {
            image::Rgba(if x == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            })
        });
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let png: Arc<[u8]> = png.into();
        let job_id = match st.cached_or_start(Arc::clone(&png)) {
            Started(id) => id,
            _ => panic!("cache miss must start the decoder"),
        };
        // A second miss is not queued while the first job is outstanding,
        // even if its worker happened to finish before we polled the channel.
        assert!(matches!(
            st.cached_or_start(Arc::from(&b"not an image"[..])),
            Busy
        ));
        let result = finish_decode(&mut st);
        assert_eq!(result.job_id, job_id);
        let (decoded, dims) = result.decoded.unwrap();
        assert_eq!(dims, (2, 1));
        assert_eq!(decoded.width(), 2);
        // Cache hit shares the exact pixel allocation; no multi-megabyte
        // DynamicImage clone is made for a pane preview.
        let (again, dims2) = match st.cached_or_start(Arc::clone(&png)) {
            Ready(img, dims) => (img, dims),
            _ => panic!("decoded image must hit the cache"),
        };
        assert_eq!(dims2, (2, 1));
        assert!(Arc::ptr_eq(&again, &decoded));
        assert_eq!(again.to_rgba8().as_raw(), decoded.to_rgba8().as_raw());

        assert!(matches!(
            st.cached_or_start(Arc::from([])),
            Failed("(empty image file)")
        ));
        let huge: Arc<[u8]> = vec![0u8; IMG_MAX_BYTES as usize + 1].into();
        assert!(matches!(
            st.cached_or_start(huge),
            Failed("(image too large to preview)")
        ));

        assert!(matches!(
            st.cached_or_start(Arc::from(&b"not an image"[..])),
            Started(_)
        ));
        assert_eq!(
            finish_decode(&mut st).decoded.unwrap_err(),
            "(cannot decode image)"
        );
    }
}
