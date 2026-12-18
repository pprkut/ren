// SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
// SPDX-License-Identifier: GPL-3.0-or-later

//! The article pane with Blitz: an HTML document laid out and painted on
//! the CPU into an RGBA buffer, which the UI shows as an image, plus input
//! handling (scrolling, text selection, links) and the services Blitz asks
//! the embedder for (clipboard, link clicks, fetching images).
//!
//! No UI toolkit types here; `ui` converts events and pixels.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyrender::ImageRenderer;
use anyrender::recording::RenderCommand;
use anyrender_vello_cpu::{ImageCacheConfig, VelloCpuImageRenderer};
use atomic_refcell::AtomicRefCell;
use blitz_dom::{
    Document, DocumentConfig, FontContext, NodeId, QualName, StyleThreading, local_name, ns,
};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::events::{
    BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta, BlitzWheelEvent, KeyState,
    MouseEventButton, MouseEventButtons, PointerCoords, PointerDetails, UiEvent, UiEventData,
};
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{NetHandler, NetProvider, Request};
use blitz_traits::shell::{ClipboardError, ColorScheme, ShellProvider, Viewport};
use blitz_traits::time::Timestamp;
use cursor_icon::CursorIcon;
use keyboard_types::{Code, Key, Location, Modifiers};

use super::Rgb;
use super::cache::ImageCache;
use super::damage::{self, Damage};
use super::document::CONTENT_WIDTH;
use super::find::{self, Step};
use super::images::{self, Limits};
use super::paint::SelectionPainter;
use crate::http;

/// Largest image (or other resource) fetched for an article.
const RESOURCE_LIMIT: u64 = 20 * 1024 * 1024;

/// Most memory the renderer keeps for images converted for painting (the
/// default is 64 MiB).
const IMAGE_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Threads fetching and decoding images.
const FETCH_THREADS: usize = 2;

/// Most pixels of an image as shown, e.g. 690×5,800 or, at a scale factor
/// of 2, 1,380×2,900: 16 MiB as RGBA, which Blitz holds twice while
/// decoding it. Taller images get fewer pixels than they are shown at.
const MAX_IMAGE_PIXELS: u64 = 4_000_000;

/// Mouse buttons, as far as the article cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    Down(Button),
    Up(Button),
    Move,
}

/// Keyboard modifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub control: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Mods {
    fn blitz(self) -> Modifiers {
        let mut mods = Modifiers::empty();
        mods.set(Modifiers::CONTROL, self.control);
        mods.set(Modifiers::SHIFT, self.shift);
        mods.set(Modifiers::ALT, self.alt);
        mods.set(Modifiers::META, self.meta);
        mods
    }
}

/// The mouse cursor the article wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor {
    Default,
    Pointer,
    Text,
}

/// Blitz's window services: redraw requests (from any thread, e.g. when an
/// image has loaded) and the clipboard.
struct Shell {
    redraw: AtomicBool,
    /// Wakes the UI so it calls [`HtmlView::render`]; may be called from
    /// any thread.
    wake: Box<dyn Fn() + Send + Sync>,
    clipboard: Mutex<Option<arboard::Clipboard>>,
}

impl Shell {
    fn with_clipboard<T>(
        &self,
        f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
    ) -> Result<T, ClipboardError> {
        let mut clipboard = self.clipboard.lock().map_err(|_| ClipboardError)?;
        if clipboard.is_none() {
            *clipboard = Some(arboard::Clipboard::new().map_err(|err| {
                eprintln!("ren: clipboard: {err}");
                ClipboardError
            })?);
        }
        let clipboard = clipboard.as_mut().ok_or(ClipboardError)?;
        f(clipboard).map_err(|err| {
            eprintln!("ren: clipboard: {err}");
            ClipboardError
        })
    }
}

impl ShellProvider for Shell {
    fn request_redraw(&self) {
        if !self.redraw.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    // No `request_clipboard_text`: Blitz reads the clipboard only to paste
    // into a focused text input, and ren passes on no Ctrl+V.
    fn set_clipboard_text(&self, text: String) -> Result<(), ClipboardError> {
        // The clipboard keeps serving the text while `Shell` lives.
        self.with_clipboard(|clipboard| clipboard.set_text(text))
    }
}

/// Collects link clicks; the UI decides what to do with them.
#[derive(Default)]
struct Navigation {
    clicks: Mutex<Vec<String>>,
}

impl NavigationProvider for Navigation {
    fn navigate_to(&self, options: NavigationOptions) {
        if let Ok(mut clicks) = self.clicks.lock() {
            clicks.push(options.url.to_string());
        }
    }
}

struct Job {
    doc_id: usize,
    request: Request,
    handler: Box<dyn NetHandler>,
    /// Fetch it from its server if it isn't in the cache.
    remote: bool,
}

/// Fetches images on a few worker threads: from the cache, or from their
/// servers into the cache. They are scaled down to the size they are shown
/// at (see [`images`]), and Blitz decodes them in the handler, so all of
/// that happens on the workers too.
struct Net {
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    shared: Arc<NetShared>,
}

/// What the workers share with the view.
struct NetShared {
    /// Whether the document shown fetches images from their servers;
    /// `data:` URLs and the cache are always used. Set before a document is
    /// created, so that it applies to all its requests.
    remote: AtomicBool,
    /// Requests of older documents (articles no longer shown) are dropped.
    /// Document ids only grow; a newer document may already be fetching
    /// while it is being created, before its id is stored here.
    current_doc: AtomicUsize,
    /// The last document that had an image to fetch from its server
    /// without `remote`, plus one; 0 for none.
    blocked_doc: AtomicUsize,
    /// Physical pixels per CSS pixel, as `f32` bits.
    scale: AtomicU32,
    cache: Option<ImageCache>,
    /// Asked to render again when an image wasn't loaded, so the UI can
    /// offer to load it.
    shell: Arc<Shell>,
    /// Held while an image is decoded (by `images` and then by Blitz), so
    /// that the workers fetch at the same time but never hold two decoded
    /// images at once: the memory for decoding is the peak of reading
    /// articles.
    decoding: Mutex<()>,
    /// Requests sent to the workers and not done yet. When the last one is
    /// done, the memory freed while decoding is given back to the system.
    queued: AtomicUsize,
    /// Images that the pixel limit made narrower, with the width they come
    /// with, for the view to set on them: (document id, URL, width).
    widths: Mutex<Vec<(usize, String, u32)>>,
    stats: ImageStats,
}

/// What happened to the images of all articles, for measurements.
#[derive(Debug, Default)]
pub struct ImageStats {
    /// Fetched from their servers.
    pub fetched: AtomicUsize,
    /// Read from the cache.
    pub cached: AtomicUsize,
    /// Not loaded, because the article doesn't load images.
    pub blocked: AtomicUsize,
    /// Scaled down before Blitz decoded them.
    pub scaled: AtomicUsize,
    /// Failed to load or refused (e.g. too many pixels).
    pub failed: AtomicUsize,
    /// Times the heap was trimmed after the requests were done.
    pub trims: AtomicUsize,
    /// Bytes of the largest image decoded before it was scaled down.
    pub largest_decoded: AtomicU64,
}

impl std::fmt::Display for ImageStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = |count: &AtomicUsize| count.load(Ordering::Relaxed);
        write!(
            f,
            "{} fetched, {} from the cache, {} not loaded, {} scaled down \
             (the largest decoded at {:.1} MiB first), {} failed; \
             heap trimmed {} times after loading",
            n(&self.fetched),
            n(&self.cached),
            n(&self.blocked),
            n(&self.scaled),
            self.largest_decoded.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
            n(&self.failed),
            n(&self.trims)
        )
    }
}

fn count(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::Relaxed);
}

impl NetShared {
    fn limits(&self) -> Limits {
        let scale = f32::from_bits(self.scale.load(Ordering::Relaxed));
        Limits {
            max_width: (CONTENT_WIDTH as f32 * scale).ceil() as u32,
            max_pixels: MAX_IMAGE_PIXELS,
        }
    }

    fn is_current(&self, doc_id: usize) -> bool {
        doc_id >= self.current_doc.load(Ordering::Acquire)
    }

    /// Fetches, prepares and hands over the resource of `job`.
    fn load(&self, agent: &ureq::Agent, job: Job) {
        if !self.is_current(job.doc_id) {
            return;
        }
        let url = job.request.url.to_string();
        let bytes = match job.request.url.scheme() {
            "data" => decode_data_url(&url),
            "http" | "https" => match self.cache.as_ref().and_then(|cache| cache.get(&url)) {
                Some(bytes) => {
                    count(&self.stats.cached);
                    Ok(bytes)
                }
                None if !job.remote => {
                    count(&self.stats.blocked);
                    self.blocked_doc.store(job.doc_id + 1, Ordering::Release);
                    self.shell.request_redraw();
                    return;
                }
                None => http::fetch(agent, &url, RESOURCE_LIMIT).inspect(|bytes| {
                    count(&self.stats.fetched);
                    if let Some(cache) = &self.cache {
                        cache.put(&url, bytes);
                    }
                }),
            },
            scheme => Err(format!("unsupported scheme {scheme}")),
        };
        // Fetching takes a while; the article may be gone.
        if !self.is_current(job.doc_id) {
            return;
        }
        let _decoding = self.decoding.lock();
        let bytes = bytes.and_then(|bytes| match images::prepare(&bytes, self.limits()) {
            Ok(None) => Ok(bytes),
            Ok(Some(scaled)) => {
                count(&self.stats.scaled);
                self.stats
                    .largest_decoded
                    .fetch_max(scaled.decoded_bytes, Ordering::Relaxed);
                if let Some(width) = scaled.width
                    && let Ok(mut widths) = self.widths.lock()
                {
                    widths.push((job.doc_id, url.clone(), width));
                }
                Ok(scaled.png)
            }
            Err(err) => Err(err),
        });
        match bytes {
            Ok(bytes) => job.handler.bytes(url, bytes.into()),
            Err(err) => {
                count(&self.stats.failed);
                eprintln!("ren: {url}: {err}");
            }
        }
    }
}

impl Net {
    fn new(cache: Option<ImageCache>, shell: Arc<Shell>) -> Self {
        Self {
            jobs: Mutex::new(None),
            shared: Arc::new(NetShared {
                remote: AtomicBool::new(false),
                current_doc: AtomicUsize::new(0),
                blocked_doc: AtomicUsize::new(0),
                scale: AtomicU32::new(1f32.to_bits()),
                cache,
                shell,
                decoding: Mutex::new(()),
                queued: AtomicUsize::new(0),
                widths: Mutex::new(Vec::new()),
                stats: ImageStats::default(),
            }),
        }
    }

    fn start_workers(&self) -> mpsc::Sender<Job> {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        let agent = http::agent();
        for n in 0..FETCH_THREADS {
            let rx = rx.clone();
            let agent = agent.clone();
            let shared = self.shared.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("ren-fetch-{n}"))
                .spawn(move || {
                    loop {
                        let job = match rx.lock() {
                            Ok(rx) => match rx.recv() {
                                Ok(job) => job,
                                Err(_) => return,
                            },
                            Err(_) => return,
                        };
                        shared.load(&agent, job);
                        if shared.queued.fetch_sub(1, Ordering::AcqRel) == 1 {
                            // Decoding freed memory into the heap, which
                            // glibc keeps.
                            if crate::procstat::trim_heap() {
                                count(&shared.stats.trims);
                            }
                        }
                    }
                });
            if let Err(err) = spawned {
                eprintln!("ren: cannot start fetch thread: {err}");
            }
        }
        tx
    }
}

impl NetProvider for Net {
    fn fetch(&self, doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let Ok(mut jobs) = self.jobs.lock() else {
            return;
        };
        let tx = jobs.get_or_insert_with(|| self.start_workers());
        self.shared.queued.fetch_add(1, Ordering::AcqRel);
        let sent = tx.send(Job {
            doc_id,
            request,
            handler,
            remote: self.shared.remote.load(Ordering::Acquire),
        });
        if sent.is_err() {
            self.shared.queued.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// The payload of a `data:` URL.
fn decode_data_url(url: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let rest = url.strip_prefix("data:").ok_or("not a data URL")?;
    let (header, data) = rest.split_once(',').ok_or("data URL without ','")?;
    let data = percent_encoding::percent_decode_str(data).collect::<Vec<u8>>();
    if header.ends_with(";base64") {
        let data: Vec<u8> = data
            .into_iter()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|err| err.to_string())
    } else {
        Ok(data)
    }
}

/// Sets the width they came with on images of `doc` that the pixel limit
/// made narrower ([`images::Scaled::width`]), unless they have one: shown
/// at their own size, they would be narrower than the content.
fn set_image_widths(doc: &mut HtmlDocument, widths: &Mutex<Vec<(usize, String, u32)>>) {
    let widths = match widths.lock() {
        Ok(mut widths) if !widths.is_empty() => std::mem::take(&mut *widths),
        _ => return,
    };
    let id = doc.id();
    let Ok(images) = doc.query_selector_all("img") else {
        return;
    };
    let base = doc.base_url().clone();
    let mut set = Vec::new();
    for (_, url, width) in widths.iter().filter(|(doc_id, ..)| *doc_id == id) {
        for &node in &images {
            let Some(element) = doc.get_node(node).and_then(|n| n.element_data()) else {
                continue;
            };
            let same = element
                .attr(local_name!("src"))
                .and_then(|src| base.join(src).ok())
                .is_some_and(|src| src.as_str() == url);
            if same && element.attr(local_name!("width")).is_none() {
                set.push((node, *width));
            }
        }
    }
    let mut mutator = doc.mutate();
    for (node, width) in set {
        mutator.set_attribute(
            node,
            QualName::new(None, ns!(), local_name!("width")),
            &width.to_string(),
        );
    }
}

/// The article's blocks of text (inline roots) in document order, with
/// the length of their text: through the layout's children, which include
/// anonymous blocks.
fn text_blocks(doc: &HtmlDocument) -> Vec<(NodeId, usize)> {
    let mut blocks = Vec::new();
    let Some(root) = doc.try_root_element() else {
        return blocks;
    };
    let mut stack = vec![root.id];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        let text = node
            .element_data()
            .and_then(|data| data.inline_layout_data.as_ref())
            .map(|layout| layout.text.len());
        if let Some(len) = text {
            blocks.push((id, len));
            continue;
        }
        let children: Vec<_> = match node.layout_children.borrow().as_ref() {
            Some(children) => children.to_vec(),
            None => node.children.to_vec(),
        };
        stack.extend(children.into_iter().rev());
    }
    blocks
}

/// Frames recorded for finding what changed (see [`damage`]): as many as
/// the frame buffers the window takes turns with.
const RECORDED_FRAMES: usize = 2;

/// Blitz's zoom on top of the view's scale (which the document's viewport
/// has already): none.
const NO_ZOOM: f64 = 1.0;

/// The renderer of a view, and the drawing commands of its last frames.
///
/// Besides its buffers for the size it paints, the renderer keeps copies
/// of the images it painted and the outlines of the glyphs: those of
/// glyphs unused for 64 frames are dropped, which can be many articles
/// later. With many glyphs (CJK) that was tens of MiB, so each article gets
/// a new renderer; outlining its glyphs again is cheap.
struct Renderer {
    inner: VelloCpuImageRenderer,
    /// The size `inner` paints: the view's, or the rows painted again.
    target: (u32, u32),
    /// The commands of the last frames painted, the last one first.
    frames: VecDeque<anyrender::Scene>,
}

impl Renderer {
    fn new(width: u32, height: u32) -> Self {
        Self {
            inner: VelloCpuImageRenderer::with_image_cache_config(
                width,
                height,
                ImageCacheConfig {
                    max_bytes: IMAGE_CACHE_BYTES,
                    ..Default::default()
                },
            ),
            target: (width, height),
            frames: VecDeque::with_capacity(RECORDED_FRAMES),
        }
    }

    /// Paints `width`×`height` pixels into `buffer` with `paint`.
    fn paint(
        &mut self,
        width: u32,
        height: u32,
        buffer: &mut [u8],
        paint: impl FnOnce(&mut <VelloCpuImageRenderer as ImageRenderer>::ScenePainter<'_>),
    ) {
        if self.target != (width, height) {
            self.target = (width, height);
            self.inner.resize(width, height);
        }
        // The renderer keeps the commands of earlier frames until reset; they
        // would be painted again and may refer to images already freed.
        self.inner.reset();
        self.inner.render(paint, buffer);
    }

    /// Paints `rows` of `frame`, a view `width` pixels wide, into those
    /// rows of `buffer`; only the commands that reach them.
    fn paint_rows(
        &mut self,
        frame: &anyrender::Scene,
        width: u32,
        rows: Range<u32>,
        buffer: &mut [u8],
    ) {
        let (top, bottom) = (f64::from(rows.start), f64::from(rows.end));
        let reaching = anyrender::Scene {
            tolerance: frame.tolerance,
            commands: frame
                .commands
                .iter()
                .filter(|command| {
                    // Layers stay: what they clip may reach the rows.
                    let drawing = !matches!(
                        command,
                        RenderCommand::PushLayer(_)
                            | RenderCommand::PushClipLayer(_)
                            | RenderCommand::PushMaskLayer(_)
                            | RenderCommand::PopLayer
                    );
                    !drawing
                        || damage::bounds(command)
                            .is_some_and(|bounds| bounds.y1 > top && bounds.y0 < bottom)
                })
                .cloned()
                .collect(),
        };
        let stride = width as usize * 4;
        let pixels = &mut buffer[rows.start as usize * stride..rows.end as usize * stride];
        self.paint(width, rows.end - rows.start, pixels, |scene| {
            reaching.replay(scene, kurbo::Affine::translate((0.0, -top)));
        });
    }
}

/// An article rendered by Blitz.
pub struct HtmlView {
    doc: Option<HtmlDocument>,
    /// Made for the view's size by the next [`Self::render`] when `None`.
    renderer: Option<Renderer>,
    /// Size in physical pixels.
    size: (u32, u32),
    scale: f32,
    color_scheme: ColorScheme,
    /// The background of selected text.
    selection: peniko::Color,
    font_ctx: FontContext,
    shell: Arc<Shell>,
    navigation: Arc<Navigation>,
    net: Arc<Net>,
    buttons: MouseEventButtons,
    /// Last pointer position, logical pixels relative to the view.
    pointer: (f32, f32),
    /// Links Blitz doesn't follow: clicked with the middle button, or to a
    /// fragment of the article that isn't there.
    extra_clicks: Vec<String>,
    /// The link the left button was pressed on.
    pressed_link: Option<String>,
    /// The match the find bar went to last, among all of the article's.
    found: Option<usize>,
    /// The origin of the documents' clock (see [`Self::now`]).
    started: Instant,
}

impl HtmlView {
    /// `wake` is called, possibly from another thread, when the view needs
    /// to be rendered again, e.g. after an image has loaded. Images are
    /// kept in `cache`.
    pub fn new(wake: impl Fn() + Send + Sync + 'static, cache: Option<ImageCache>) -> Self {
        use parley::fontique::{Blob, Collection, CollectionOptions, SourceCache};
        // One font collection for all articles, so the system fonts are
        // scanned only once.
        let mut font_ctx = FontContext {
            source_cache: SourceCache::new_shared(),
            collection: Collection::new(CollectionOptions {
                shared: true,
                system_fonts: true,
            }),
        };
        font_ctx
            .collection
            .register_fonts(Blob::new(Arc::new(blitz_dom::BULLET_FONT) as _), None);

        let shell = Arc::new(Shell {
            redraw: AtomicBool::new(false),
            wake: Box::new(wake),
            clipboard: Mutex::new(None),
        });
        Self {
            doc: None,
            renderer: None,
            size: (1, 1),
            scale: 1.0,
            color_scheme: ColorScheme::Light,
            selection: peniko::Color::from_rgb8(180, 213, 255),
            font_ctx,
            net: Arc::new(Net::new(cache, shell.clone())),
            shell,
            navigation: Arc::new(Navigation::default()),
            buttons: MouseEventButtons::None,
            pointer: (0.0, 0.0),
            extra_clicks: Vec::new(),
            pressed_link: None,
            found: None,
            started: Instant::now(),
        }
    }

    /// The time on the documents' clock: frames and events are stamped
    /// with it, and each document starts at the time it is shown.
    fn now(&self) -> Timestamp {
        Timestamp::from_duration(self.started.elapsed())
    }

    fn viewport(&self) -> Viewport {
        Viewport::new(self.size.0, self.size.1, self.scale, self.color_scheme)
    }

    /// Shows a document; relative URLs resolve against `base_url`. Selected
    /// text is shown on `selection`. Without `load_images`, only images in
    /// `data:` URLs and in the cache are shown.
    pub fn show(
        &mut self,
        html: &str,
        base_url: Option<&str>,
        dark: bool,
        selection: Rgb,
        load_images: bool,
    ) {
        self.selection = peniko::Color::from_rgb8(selection.0, selection.1, selection.2);
        self.color_scheme = if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        };
        let config = DocumentConfig {
            viewport: Some(self.viewport()),
            base_url: base_url.map(str::to_owned),
            net_provider: Some(self.net.clone()),
            navigation_provider: Some(self.navigation.clone()),
            shell_provider: Some(self.shell.clone()),
            html_parser_provider: Some(Arc::new(HtmlProvider)),
            font_ctx: Some(self.font_ctx.clone()),
            // No rayon thread pool for styling one article.
            style_threading: StyleThreading::Sequential,
            time_origin: self.now(),
            ..Default::default()
        };
        // Drop the previous document (and its pending images) first, and
        // the renderer with its copies of the images and the glyphs (see
        // `new_renderer`).
        self.doc = None;
        self.renderer = None;
        self.net.shared.remote.store(load_images, Ordering::Release);
        let doc = HtmlDocument::from_html(html, config);
        self.net
            .shared
            .current_doc
            .store(doc.id(), Ordering::Release);
        self.doc = Some(doc);
        self.buttons = MouseEventButtons::None;
        self.found = None;
        self.shell.request_redraw();
    }

    /// Drops the document, e.g. when no article is selected, and what is
    /// only needed while one is shown: the renderer's buffers for the
    /// view's size and its images.
    pub fn clear(&mut self) {
        if let Some(doc) = self.doc.take() {
            // Drop its pending requests.
            self.net
                .shared
                .current_doc
                .store(doc.id() + 1, Ordering::Release);
        }
        // Sized again by the next `set_size`.
        self.size = (1, 1);
        self.renderer = None;
    }

    /// Drops the renderer, with its buffers for the view's size and its
    /// images, while the view isn't shown; the document stays. The next
    /// [`Self::render`] makes a new one and paints the document again.
    pub fn release_renderer(&mut self) {
        if self.renderer.take().is_some() {
            self.shell.request_redraw();
        }
    }

    /// Sets the size of the view in physical pixels and its scale factor.
    pub fn set_size(&mut self, width: u32, height: u32, scale: f32) {
        let size = (width.max(1), height.max(1));
        if size == self.size && scale == self.scale {
            return;
        }
        self.size = size;
        self.scale = scale;
        // For images fetched from now on.
        self.net
            .shared
            .scale
            .store(scale.to_bits(), Ordering::Relaxed);
        if let Some(renderer) = &mut self.renderer {
            renderer.frames.clear();
        }
        let viewport = self.viewport();
        if let Some(doc) = &mut self.doc {
            doc.set_viewport(viewport);
        }
        self.shell.request_redraw();
    }

    /// Whether the document has images that weren't loaded because it
    /// doesn't load images from their servers.
    pub fn images_blocked(&self) -> bool {
        self.doc
            .as_ref()
            .is_some_and(|doc| self.net.shared.blocked_doc.load(Ordering::Acquire) == doc.id() + 1)
    }

    /// What happened to the images of all articles so far.
    pub fn image_stats(&self) -> &ImageStats {
        &self.net.shared.stats
    }

    /// Whether something changed since the last [`Self::render`].
    pub fn needs_render(&self) -> bool {
        self.shell.redraw.load(Ordering::Acquire)
    }

    /// Lays out and paints the document into `buffer`: RGBA, premultiplied
    /// alpha, `size()` pixels. `age` is how many renders ago this view last
    /// painted `buffer` (1: the last one), if it did: then only the rows
    /// that changed since are painted again. Returns the time spent on
    /// styling and layout, and on painting.
    pub fn render(&mut self, buffer: &mut [u8], age: Option<usize>) -> (Duration, Duration) {
        self.shell.redraw.store(false, Ordering::Release);
        let (width, height) = self.size;
        let now = self.now();
        let Some(doc) = &mut self.doc else {
            buffer.fill(0);
            if let Some(renderer) = &mut self.renderer {
                renderer.frames.clear();
            }
            return Default::default();
        };
        let started = Instant::now();
        set_image_widths(doc, &self.net.shared.widths);
        doc.resolve_frame(now);
        let resolved = started.elapsed();
        let renderer = self
            .renderer
            .get_or_insert_with(|| Renderer::new(width, height));
        let selection = self.selection;
        let mut frame = anyrender::Scene::new();
        let mut painter = SelectionPainter {
            inner: &mut frame,
            selection,
        };
        blitz_paint::paint_scene(&mut painter, doc, NO_ZOOM, width, height, 0, 0);
        let changed = age
            .and_then(|age| renderer.frames.get(age.checked_sub(1)?))
            .map_or(Damage::All, |old| {
                damage::damage(&old.commands, &frame.commands, height)
            });
        match changed {
            Damage::None => {}
            // Replaying most of the recording is slower than painting it all.
            Damage::Rows(rows) if (rows.end - rows.start) * 4 <= height * 3 => {
                renderer.paint_rows(&frame, width, rows, buffer);
            }
            Damage::Rows(_) | Damage::All => renderer.paint(width, height, buffer, |scene| {
                let mut painter = SelectionPainter {
                    inner: scene,
                    selection,
                };
                blitz_paint::paint_scene(&mut painter, doc, NO_ZOOM, width, height, 0, 0);
            }),
        }
        renderer.frames.truncate(RECORDED_FRAMES - 1);
        renderer.frames.push_front(frame);
        (resolved, started.elapsed() - resolved)
    }

    fn coords(&self, x: f32, y: f32) -> PointerCoords {
        let (scroll_x, scroll_y) = self
            .doc
            .as_ref()
            .map(|doc| {
                let scroll = doc.viewport_scroll();
                (scroll.x as f32, scroll.y as f32)
            })
            .unwrap_or_default();
        PointerCoords {
            page_x: x + scroll_x,
            page_y: y + scroll_y,
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
        }
    }

    /// A pointer event at `x`, `y`, in logical pixels relative to the view.
    pub fn pointer(&mut self, kind: PointerKind, x: f32, y: f32, mods: Mods) {
        self.pointer = (x, y);
        if kind == PointerKind::Up(Button::Middle)
            && let Some(url) = self.link_at(x, y)
        {
            self.extra_clicks.push(url);
        }
        if kind == PointerKind::Down(Button::Left) {
            self.pressed_link = self.link_at(x, y);
        }
        let button = match kind {
            PointerKind::Down(b) | PointerKind::Up(b) => match b {
                Button::Left => MouseEventButton::Main,
                Button::Middle => MouseEventButton::Auxiliary,
                Button::Right => MouseEventButton::Secondary,
            },
            PointerKind::Move => MouseEventButton::Main,
        };
        match kind {
            PointerKind::Down(_) => self.buttons |= button.into(),
            PointerKind::Up(_) => self.buttons.remove(button.into()),
            PointerKind::Move => {}
        }
        let event = BlitzPointerEvent {
            id: BlitzPointerId::MOUSE,
            is_primary: true,
            coords: self.coords(x, y),
            button,
            buttons: self.buttons,
            mods: mods.blitz(),
            details: PointerDetails::default(),
            element: Default::default(),
            active_pointers: Arc::new(AtomicRefCell::new(Vec::new())),
        };
        let event = match kind {
            PointerKind::Down(_) => UiEventData::PointerDown(event),
            PointerKind::Up(_) => UiEventData::PointerUp(event),
            PointerKind::Move => UiEventData::PointerMove(event),
        };
        self.handle(event);
        if kind == PointerKind::Up(Button::Left)
            && let Some(url) = self.pressed_link.take()
            && self.link_at(x, y).as_ref() == Some(&url)
        {
            self.follow_fragment(&url);
        }
        if !matches!(kind, PointerKind::Move) {
            self.shell.request_redraw();
        }
    }

    /// After Blitz handled a click on `url`: if it is a link to a fragment
    /// of the article that has no target, scrolls to the heading whose
    /// slug matches, or else opens the page at the fragment. The News
    /// app's sanitiser removes the ids links point to (see [`fragment`]).
    ///
    /// [`fragment`]: super::fragment
    fn follow_fragment(&mut self, url: &str) {
        use url::Position;
        let Some(doc) = &mut self.doc else {
            return;
        };
        let Ok(target) = url::Url::parse(url) else {
            return;
        };
        let Some(fragment) = target.fragment() else {
            return;
        };
        if target[..Position::AfterQuery] != doc.url()[..Position::AfterQuery] {
            return;
        }
        let fragment = percent_encoding::percent_decode_str(fragment)
            .decode_utf8_lossy()
            .into_owned();
        // Blitz found it, or scrolled to the top.
        if fragment.is_empty()
            || fragment.eq_ignore_ascii_case("top")
            || doc.get_fragment_target(&fragment).is_some()
        {
            return;
        }
        let slug = super::fragment::slug(&fragment);
        if !slug.is_empty() && doc.get_fragment_target(&slug).is_some() {
            doc.scroll_to_fragment(&slug);
        } else {
            self.extra_clicks.push(url.to_owned());
        }
    }

    /// Scrolling by `dx`, `dy` logical pixels (positive: towards the top).
    pub fn wheel(&mut self, dx: f32, dy: f32, mods: Mods) {
        let (x, y) = self.pointer;
        let event = BlitzWheelEvent {
            delta: BlitzWheelDelta::Pixels(f64::from(dx), f64::from(dy)),
            // Slint reports neither gestures nor the device.
            phase: Default::default(),
            source: Default::default(),
            coords: self.coords(x, y),
            buttons: self.buttons,
            mods: mods.blitz(),
            element: Default::default(),
        };
        self.handle(UiEventData::Wheel(event));
    }

    /// A key press; `text` is the character for printable keys. Returns
    /// whether the article handled it: only copy (Ctrl+C), which Blitz
    /// handles itself through the shell's clipboard, and select all
    /// (Ctrl+A).
    pub fn key(&mut self, text: &str, mods: Mods) -> bool {
        if !(mods.control || mods.meta) {
            return false;
        }
        if text.eq_ignore_ascii_case("a") {
            self.select_all();
            return true;
        }
        if !text.eq_ignore_ascii_case("c") {
            return false;
        }
        let event = BlitzKeyEvent {
            key: Key::Character(text.into()),
            code: Code::KeyC,
            modifiers: mods.blitz(),
            location: Location::Standard,
            is_auto_repeating: false,
            is_composing: false,
            state: KeyState::Pressed,
            text: Some(text.into()),
        };
        self.handle(UiEventData::KeyDown(event));
        true
    }

    /// The vertical scroll position, in logical pixels: the offset, the
    /// largest offset (0 if the article fits) and the view's height.
    pub fn vertical_scroll(&self) -> (f32, f32, f32) {
        let viewport = self.size.1 as f32 / self.scale;
        let Some(doc) = &self.doc else {
            return (0.0, 0.0, viewport);
        };
        // What Blitz scrolls the viewport over.
        let content = doc.try_root_element().map_or(0.0, |root| {
            let layout = root.final_layout();
            layout
                .size
                .height
                .max(layout.scrollable_overflow_rect.bottom())
        });
        (
            doc.viewport_scroll().y as f32,
            (content - viewport).max(0.0),
            viewport,
        )
    }

    /// Scrolls to `offset` logical pixels from the top.
    pub fn scroll_to(&mut self, offset: f32) {
        let Some(doc) = &mut self.doc else {
            return;
        };
        let by = doc.viewport_scroll().y - f64::from(offset);
        doc.scroll_viewport_by(0.0, by);
        self.shell.request_redraw();
    }

    /// Selects all text of the article: from the start of its first block
    /// of text to the end of its last one. Returns whether it has text.
    pub fn select_all(&mut self) -> bool {
        let Some(doc) = &mut self.doc else {
            return false;
        };
        let blocks = text_blocks(doc);
        let (Some(&(first, _)), Some(&(last, end))) = (blocks.first(), blocks.last()) else {
            return false;
        };
        doc.set_text_selection(first, 0, last, end);
        self.shell.request_redraw();
        true
    }

    /// Goes to a match of `needle` (see [`Step`]): selects it and scrolls
    /// it into view. Matches are within a block of text (a paragraph, a
    /// list item). Returns which match it is (from 1; 0 for none) and how
    /// many there are; an empty `needle` takes the selection away.
    pub fn find(&mut self, needle: &str, match_case: bool, step: Step) -> (usize, usize) {
        let now = self.now();
        let Some(doc) = &mut self.doc else {
            return (0, 0);
        };
        // The blocks of text exist after layout, which a document shown
        // just now hasn't had yet.
        set_image_widths(doc, &self.net.shared.widths);
        doc.resolve_frame(now);
        let mut all = Vec::new();
        for (id, _) in text_blocks(doc) {
            let Some(text) = doc
                .get_node(id)
                .and_then(|node| node.element_data())
                .and_then(|data| data.inline_layout_data.as_ref())
                .map(|layout| layout.text.as_str())
            else {
                continue;
            };
            all.extend(
                find::matches(text, needle, match_case)
                    .into_iter()
                    .map(|range| (id, range)),
            );
        }
        self.found = find::step(self.found, all.len(), step);
        self.shell.request_redraw();
        let Some(index) = self.found else {
            doc.clear_text_selection();
            return (0, all.len());
        };
        let (id, range) = all[index].clone();
        doc.set_text_selection(id, range.start, id, range.end);
        self.scroll_to_text(id, range.start);
        (index + 1, all.len())
    }

    /// Scrolls the line with byte `offset` of a block of text into view,
    /// to a third of the view's height, unless it's in view already.
    fn scroll_to_text(&mut self, block: NodeId, offset: usize) {
        let Some(doc) = &self.doc else {
            return;
        };
        let Some(node) = doc.get_node(block) else {
            return;
        };
        let Some(layout) = node
            .element_data()
            .and_then(|data| data.inline_layout_data.as_ref())
            .map(|text| &text.layout)
        else {
            return;
        };
        // The layout's units are physical pixels.
        let scale = layout.scale();
        let Some((top, bottom)) = layout
            .lines()
            .find(|line| line.text_range().contains(&offset))
            .map(|line| {
                let metrics = line.metrics();
                (
                    metrics.block_min_coord / scale,
                    metrics.block_max_coord / scale,
                )
            })
        else {
            return;
        };
        // From the block's border box to its content box, where the text is.
        let box_layout = node.final_layout();
        let content = node.absolute_position(
            box_layout.border.left + box_layout.padding.left,
            box_layout.border.top + box_layout.padding.top,
        );
        let (top, bottom) = (content.y + top, content.y + bottom);
        let (offset, max, viewport) = self.vertical_scroll();
        if top >= offset && bottom <= offset + viewport {
            return;
        }
        self.scroll_to((top - viewport / 3.0).clamp(0.0, max));
    }

    /// Copies the selected text to the clipboard. Returns whether there
    /// was a selection.
    pub fn copy(&mut self) -> bool {
        let Some(text) = self.doc.as_ref().and_then(|doc| doc.get_selected_text()) else {
            return false;
        };
        self.shell.set_clipboard_text(text).is_ok()
    }

    fn handle(&mut self, data: UiEventData) {
        let event = UiEvent::new(data, self.now());
        if let Some(doc) = &mut self.doc {
            doc.handle_ui_event(event);
        }
    }

    /// The cursor for the current pointer position.
    pub fn cursor(&self) -> Cursor {
        match self.doc.as_ref().and_then(|doc| doc.get_cursor()) {
            Some(CursorIcon::Pointer) => Cursor::Pointer,
            Some(CursorIcon::Text) => Cursor::Text,
            _ => Cursor::Default,
        }
    }

    /// Links clicked (with any button and modifiers) since the last call.
    pub fn take_link_clicks(&mut self) -> Vec<String> {
        let mut clicks = self
            .navigation
            .clicks
            .lock()
            .map(|mut clicks| std::mem::take(&mut *clicks))
            .unwrap_or_default();
        clicks.append(&mut self.extra_clicks);
        clicks
    }

    /// The URL of the link at `x`, `y` (logical pixels relative to the
    /// view), if there is one.
    pub fn link_at(&self, x: f32, y: f32) -> Option<String> {
        let doc = self.doc.as_ref()?;
        let mut id = doc.element_from_point(x, y)?;
        loop {
            let node = doc.get_node(id)?;
            if let Some(element) = node.element_data()
                && element.name.local == local_name!("a")
                && let Some(href) = element.attr(local_name!("href"))
            {
                return doc.url().join(href).ok().map(String::from);
            }
            id = node.parent?;
        }
    }

    /// Puts `text` on the clipboard.
    pub fn copy_text(&self, text: &str) -> bool {
        self.shell.set_clipboard_text(text.to_owned()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 1000;
    const HEIGHT: u32 = 300;
    const PAGE: &str = "https://example.org/post";

    /// A view of 1000×300 pixels showing `body` without margins.
    fn view(body: &str, load_images: bool) -> HtmlView {
        let mut view = HtmlView::new(|| {}, None);
        view.set_size(WIDTH, HEIGHT, 1.0);
        view.show(
            &format!(r#"<html><body style="margin: 0">{body}</body></html>"#),
            Some(PAGE),
            false,
            Rgb(0, 0, 255),
            load_images,
        );
        render(&mut view);
        view
    }

    fn render(view: &mut HtmlView) {
        let mut buffer = vec![0; (WIDTH * HEIGHT * 4) as usize];
        view.render(&mut buffer, None);
    }

    fn click(view: &mut HtmlView, x: f32, y: f32) {
        let mods = Mods::default();
        view.pointer(PointerKind::Move, x, y, mods);
        view.pointer(PointerKind::Down(Button::Left), x, y, mods);
        view.pointer(PointerKind::Up(Button::Left), x, y, mods);
        render(view);
    }

    /// Renders until `done` or a few seconds have passed (images load on
    /// other threads).
    fn wait_for(view: &mut HtmlView, mut done: impl FnMut(&HtmlView) -> bool) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            render(view);
            if done(view) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// At a scale of 2, a box of 25 CSS pixels covers 50 pixels: the
    /// document is painted at the viewport's scale, once.
    #[test]
    fn paints_at_the_scale_once() {
        let (width, height) = (200, 100);
        let mut view = HtmlView::new(|| {}, None);
        view.set_size(width, height, 2.0);
        view.show(
            r#"<html><body style="margin: 0"><div style="width: 25px; height: 25px; background: #c33"></div></body></html>"#,
            Some(PAGE),
            false,
            Rgb(0, 0, 255),
            false,
        );
        let mut buffer = vec![0; (width * height * 4) as usize];
        view.render(&mut buffer, None);
        let pixel = |x: u32, y: u32| {
            let i = ((y * width + x) * 4) as usize;
            buffer[i..i + 4].to_vec()
        };
        let background = pixel(190, 90);
        assert_ne!(pixel(40, 40), background, "inside the box");
        assert_eq!(pixel(60, 10), background, "right of the box");
        assert_eq!(pixel(10, 60), background, "below the box");
    }

    #[test]
    fn select_all_selects_the_article() {
        let mut view = view(
            "<h1>Title</h1><div>Loose <b>text</b><p>Para</p></div><p>End</p>",
            false,
        );
        assert!(view.select_all());
        let text = view.doc.as_ref().unwrap().get_selected_text().unwrap();
        assert!(text.starts_with("Title"), "{text}");
        assert!(text.contains("Para"), "{text}");
        assert!(text.ends_with("End"), "{text}");
    }

    /// A view of 400×200 pixels with boxes that change under the pointer:
    /// their colour, or a blurred shadow. Not text, which needs system
    /// fonts (CI has none). Smaller than [`view`]'s, as it is painted often.
    fn boxes_view() -> HtmlView {
        let boxes = "<div></div><div class=\"s\"></div>".repeat(5);
        let mut view = view(
            &format!(
                "<style>div {{ height: 20px; margin: 0 40px 12px; background: #ddd }} \
                 div:hover {{ background: #c33 }} \
                 div.s:hover {{ box-shadow: 4px 6px 8px #000 }}</style>{boxes}"
            ),
            false,
        );
        view.set_size(SMALL.0, SMALL.1, 1.0);
        view
    }

    const SMALL: (u32, u32) = (400, 200);

    /// The top of the box `n` of [`boxes_view`], from 0.
    fn box_y(n: usize) -> f32 {
        n as f32 * 32.0 + 10.0
    }

    /// Two buffers taking turns, as in the window: each holds the frame
    /// before last.
    struct Frames {
        buffers: [Vec<u8>; 2],
        next: usize,
        painted: [bool; 2],
    }

    impl Frames {
        fn new() -> Self {
            let size = (SMALL.0 * SMALL.1 * 4) as usize;
            Self {
                buffers: [vec![0; size], vec![0; size]],
                next: 0,
                painted: [false; 2],
            }
        }

        /// Renders into the next buffer and returns it.
        fn render(&mut self, view: &mut HtmlView) -> &mut Vec<u8> {
            let slot = self.next;
            self.next = 1 - slot;
            let age = self.painted[slot].then_some(2);
            self.painted[slot] = true;
            view.render(&mut self.buffers[slot], age);
            &mut self.buffers[slot]
        }
    }

    fn full_frame(view: &mut HtmlView) -> Vec<u8> {
        let mut buffer = vec![0; (SMALL.0 * SMALL.1 * 4) as usize];
        view.render(&mut buffer, None);
        buffer
    }

    #[test]
    fn repainting_changed_rows_paints_the_same_as_repainting_all() {
        let (mut view, mut reference) = (boxes_view(), boxes_view());
        let mut frames = Frames::new();
        frames.render(&mut view);
        frames.render(&mut view);
        let mods = Mods::default();
        // Down over the boxes and back up, out of them, then a drag.
        let mut steps: Vec<_> = (0..6)
            .chain((0..6).rev())
            .map(|n| (PointerKind::Move, 100.0, box_y(n)))
            .collect();
        steps.extend([
            (PointerKind::Move, 10.0, box_y(2)),
            (PointerKind::Down(Button::Left), 100.0, box_y(1)),
            (PointerKind::Move, 120.0, box_y(4)),
            (PointerKind::Up(Button::Left), 120.0, box_y(4)),
        ]);
        let mut last = full_frame(&mut reference);
        let mut changes = 0;
        for (i, (kind, x, y)) in steps.into_iter().enumerate() {
            view.pointer(kind, x, y, mods);
            reference.pointer(kind, x, y, mods);
            let expected = full_frame(&mut reference);
            let frame = frames.render(&mut view);
            assert!(*frame == expected, "step {i}: {kind:?} at {x}, {y}");
            changes += usize::from(expected != last);
            last = expected;
        }
        assert!(changes >= 10, "{changes}");
    }

    #[test]
    fn only_the_rows_that_changed_are_painted_again() {
        let mut view = boxes_view();
        let mut frames = Frames::new();
        frames.render(&mut view);
        frames.render(&mut view);
        let mods = Mods::default();
        view.pointer(PointerKind::Move, 100.0, box_y(4), mods);
        // The buffer next painted holds the first frame; its top row is
        // far from the box.
        let row = (SMALL.0 * 4) as usize;
        frames.buffers[frames.next][..row].fill(0xab);
        let before = frames.buffers[frames.next].clone();
        let frame = frames.render(&mut view);
        assert!(frame[..row].iter().all(|&b| b == 0xab));
        assert!(*frame != before);

        // Without the frame before last, everything is painted.
        frames.buffers[frames.next][..row].fill(0xab);
        frames.painted[frames.next] = false;
        view.pointer(PointerKind::Move, 100.0, box_y(3), mods);
        let frame = frames.render(&mut view);
        assert!(frame[..row].iter().any(|&b| b != 0xab));
    }

    #[test]
    fn scroll_position() {
        let mut view = view(&r#"<div style="height: 100px">x</div>"#.repeat(50), false);
        assert_eq!(view.vertical_scroll(), (0.0, 4700.0, 300.0));
        view.scroll_to(1000.0);
        render(&mut view);
        assert_eq!(view.vertical_scroll().0, 1000.0);
        view.scroll_to(1e9);
        render(&mut view);
        assert_eq!(view.vertical_scroll().0, 4700.0);

        let short = self::view("<p>short</p>", false);
        assert_eq!(short.vertical_scroll().1, 0.0);
    }

    #[test]
    fn fragment_links_find_headings_by_their_slug() {
        let link =
            |href: &str| format!(r#"<a href="{href}" style="display: block; height: 20px">x</a>"#);
        let body = format!(
            r#"{}{}{}{}<div style="height: 1000px"></div><h2 id="getting-started" style="margin: 0">Getting started</h2><div style="height: 1000px"></div>"#,
            link("#getting-started"),
            link("#Getting_Started"),
            link("#missing"),
            link(&format!("{PAGE}#getting-started")),
        );
        let heading = 80.0 + 1000.0;
        // Clicks the link at `y` in a new view, and returns where it
        // scrolled to and the links to open.
        let click_at = |y: f32| {
            let mut view = view(&body, false);
            click(&mut view, 5.0, y);
            let doc = view.doc.as_ref().unwrap();
            (doc.viewport_scroll().y, view.take_link_clicks())
        };

        // Blitz finds the id.
        assert_eq!(click_at(5.0), (heading, vec![]));
        // Only the slug matches.
        assert_eq!(click_at(25.0), (heading, vec![]));
        // No target: the page opens at the fragment.
        assert_eq!(click_at(45.0), (0.0, vec![format!("{PAGE}#missing")]));
        // An absolute link to the article's page is a fragment link too.
        assert_eq!(click_at(65.0), (heading, vec![]));
    }

    #[test]
    fn remote_images_can_wait_for_a_request() {
        let mut view = view(r#"<img src="https://example.org/a.png">"#, false);
        assert!(wait_for(&mut view, HtmlView::images_blocked));
        assert_eq!(view.image_stats().blocked.load(Ordering::Relaxed), 1);
        view.clear();
        assert!(!view.images_blocked());
    }

    #[test]
    fn large_images_are_shown_scaled_down() {
        use base64::Engine;
        let image = image::RgbImage::new(2000, 100);
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut view = view(
            &format!(r#"<img id="i" src="data:image/png;base64,{data}">"#),
            false,
        );
        // Shown at its own size in this document, which is the width of the
        // article's content now.
        let width = |view: &HtmlView| {
            let doc = view.doc.as_ref().unwrap();
            let id = doc.get_element_by_id("i").unwrap();
            doc.get_node(id).unwrap().final_layout().size.width
        };
        assert!(wait_for(&mut view, |view| width(view) > 0.0));
        assert_eq!(width(&view), CONTENT_WIDTH as f32);
        assert_eq!(view.image_stats().scaled.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn tall_images_keep_their_width() {
        use base64::Engine;
        // 4.9 million pixels, more than MAX_IMAGE_PIXELS: scaled down to
        // 632×6,325.
        let image = image::RgbImage::new(700, 7000);
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut view = view(
            &format!(
                r#"<img id="i" src="data:image/png;base64,{data}"><img id="j" width="300" src="data:image/png;base64,{data}">"#
            ),
            false,
        );
        let size = |view: &HtmlView, id| {
            let doc = view.doc.as_ref().unwrap();
            let id = doc.get_element_by_id(id).unwrap();
            doc.get_node(id).unwrap().final_layout().size
        };
        assert!(wait_for(&mut view, |view| size(view, "i").height > 0.0
            && size(view, "j").height > 0.0));
        assert_eq!(size(&view, "i").width, 700.0);
        // By the aspect ratio of the scaled image.
        assert!((size(&view, "i").height - 7000.0).abs() < 10.0);
        // Its own width stays.
        assert_eq!(size(&view, "j").width, 300.0);
    }

    #[test]
    fn data_urls() {
        assert_eq!(
            decode_data_url("data:text/plain;base64,aGVs bG8=").unwrap(),
            b"hello"
        );
        assert_eq!(decode_data_url("data:,a%20b").unwrap(), b"a b");
        assert!(decode_data_url("data:nocomma").is_err());
    }
}
