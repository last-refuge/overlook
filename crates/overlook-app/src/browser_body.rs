//! Tiled Chromium document. The native reader scrolls this full-height surface;
//! Chromium only supplies visible tiles and handles live DOM input.
use crate::browser_engine::{BrowserEvent, TileKey, MAX_DOCUMENT_HEIGHT, MAX_DOCUMENT_WIDTH, MAX_VIEW_WIDTH, MIN_ZOOM, TILE_HEIGHT};
use crate::message_renderer::DocumentHandle;
use overlook_core::MessageRenderer;
use gpui_kit::base::AutoScroll;
use gpui_kit::base::InteractiveElementExt as _;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::{prelude::*, *};
use gpui_kit::component::button::Button;
use std::{
    cell::Cell,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// Coalesced async wakeup for `BrowserBody` and `prerender`. Keeps at most one pending
/// wakeup token in the channel and costs zero CPU while idle.
#[derive(Clone)]
struct EventWaker {
    notified: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<()>,
}

impl EventWaker {
    fn new() -> (Self, Arc<AtomicBool>, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let notified = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self { notified: notified.clone(), tx }, notified, rx)
    }

    fn wake(&self) {
        if !self.notified.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(());
        }
    }
}

const VIEWPORT_HEIGHT: u32 = 900;
const MIN_WIDTH: u32 = 160;
const OVERSCAN: u32 = 512;
const BAR_HEIGHT: f32 = 12.;

mod tiles;
use tiles::{CachedTile, EncodedTile, Tiles};

/// A finished render, kept so a message shows instantly when opened again or after it
/// was pre-rendered. Keyed by document, CSS width and device scale.
#[derive(Clone)]
struct FinishedRender {
    key: (u64, u32, u64),
    height: u32,
    zoom: f32,
    document_width: u32,
    tiles: Vec<FinishedTile>,
}

#[derive(Clone)]
struct FinishedTile {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    image: Arc<RenderImage>,
}

impl From<&CachedTile<Arc<RenderImage>>> for FinishedTile {
    fn from(tile: &CachedTile<Arc<RenderImage>>) -> Self {
        Self { left: tile.left, top: tile.top, width: tile.width, height: tile.height, image: tile.image.clone() }
    }
}

/// How many finished renders to keep. Each holds a few decoded tiles of one message.
const FINISHED_LIMIT: usize = 24;

thread_local! {
    static FINISHED: std::cell::RefCell<std::collections::VecDeque<FinishedRender>> = Default::default();
    /// The width and scale of the last message body laid out in the reader, so new ones
    /// (and pre-renders) start at the real pane width.
    static READER_SIZE: Cell<Option<(u32, f64)>> = const { Cell::new(None) };
}

fn render_key(document_hash: u64, size: (u32, f64)) -> (u64, u32, u64) {
    (document_hash, size.0, size.1.to_bits())
}

/// The size message bodies are laid out at, once the reader has shown one.
pub fn reader_size() -> Option<(u32, f64)> {
    READER_SIZE.with(Cell::get)
}

fn finished_render(key: (u64, u32, u64)) -> Option<FinishedRender> {
    FINISHED.with(|f| {
        let mut f = f.borrow_mut();
        let i = f.iter().position(|r| r.key == key)?;
        let render = f.remove(i)?;
        f.push_back(render.clone());
        Some(render)
    })
}

fn remember_render(render: FinishedRender) {
    FINISHED.with(|f| {
        let mut f = f.borrow_mut();
        f.retain(|r| r.key != render.key);
        f.push_back(render);
        while f.len() > FINISHED_LIMIT {
            f.pop_front();
        }
    });
}

/// Whether a document is already rendered at this size (pre-rendering skips it).
pub fn is_rendered(document: &str, allow_remote: bool, dark_paper: Option<u32>, size: (u32, f64)) -> bool {
    let key = render_key(document_hash(document, allow_remote, dark_paper), size);
    FINISHED.with(|f| f.borrow().iter().any(|r| r.key == key))
}

/// Renders a document off-screen at `size` and keeps the first screenful, so opening
/// it later shows it at once. The Chromium process is released when done.
pub fn prerender(document: String, allow_remote: bool, dark_paper: Option<u32>, size: (u32, f64), cx: &mut App) -> Task<()> {
    let key = render_key(document_hash(&document, allow_remote, dark_paper), size);
    let browser = DocumentHandle::new_sized_background(document, allow_remote, dark_paper, Some(size));
    browser.visible_range(0, VIEWPORT_HEIGHT);
    let (waker, notified, mut rx) = EventWaker::new();
    let event_waker = waker.clone();
    browser.on_event(move || event_waker.wake());
    let timed_out = Arc::new(AtomicBool::new(false));
    let timeout_flag = timed_out.clone();
    let timeout_waker = waker;
    let timer = cx.background_executor().timer(Duration::from_secs(10));
    let _timeout = cx.background_executor().spawn(async move {
        timer.await;
        timeout_flag.store(true, Ordering::Release);
        timeout_waker.wake();
    });
    cx.spawn(async move |cx| {
        let _timeout = _timeout;
        let mut height = None;
        let mut zoom = 1.0;
        let mut document_width = size.0;
        let mut encoded: Vec<EncodedTile> = Vec::new();
        let mut revision = None;
        loop {
            notified.store(false, Ordering::SeqCst);
            for event in browser.drain_events() {
                match event {
                    BrowserEvent::Layout { width, height: h, zoom: z, document_width: w } if width == size.0 => {
                        height = Some(h.clamp(1, MAX_DOCUMENT_HEIGHT));
                        zoom = z;
                        document_width = w;
                    }
                    BrowserEvent::Tile { png, view_width, left, width, height, top, revision: r } if view_width == size.0 && height > 0 && height <= TILE_HEIGHT => {
                        // A newer layout replaces older tiles.
                        if revision.is_some_and(|old| r > old) {
                            encoded.clear();
                        }
                        if revision.is_none_or(|old| r >= old) {
                            revision = Some(r);
                            let tile = EncodedTile { bytes: png, view_width, left, width, height, top, revision: r };
                            encoded.retain(|t| t.key() != tile.key());
                            encoded.push(tile);
                        }
                    }
                    BrowserEvent::Error(_) => return,
                    _ => {}
                }
            }
            if let Some(h) = height {
                let want = h.min(VIEWPORT_HEIGHT);
                let covered = (0..want).step_by(16).all(|y| encoded.iter().any(|t| t.left == 0 && t.top <= y && y < t.top + t.height));
                if covered {
                    break;
                }
            }
            if timed_out.load(Ordering::Acquire) {
                return;
            }
            if rx.recv().await.is_none() {
                return;
            }
        }
        drop(_timeout);
        drop(browser);
        let Some(height) = height else { return };
        let decoded = cx
            .background_executor()
            .spawn(async move {
                encoded
                    .into_iter()
                    .filter_map(|t| {
                        let image = decode_frame(&t.bytes).ok()?;
                        Some(FinishedTile { left: t.left, top: t.top, width: t.width, height: t.height, image })
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let _ = cx.update(|_| remember_render(FinishedRender { key, height, zoom, document_width, tiles: decoded }));
    })
}

fn freeze_failure<T>(tiles: &mut Tiles<T>, height: &mut u32) {
    tiles.freeze();
    if tiles.cached.is_empty() { *height = 160; }
}

// Exact allowlist only: never display or log a worker diagnostic (even a
// familiar prefix may have a private URL or document text appended).
fn classify_error(raw: &str, startup: bool) -> &'static str {
    match raw {
        "Chromium is not installed; configure OVERLOOK_BROWSER_BIN" if startup => "missingBinary",
        "Chromium pipe closed" | "Cannot read Chromium pipe" | "Cannot write Chromium pipe" => "pipeClosed",
        "Chromium command timed out" => "timeout",
        "Sandboxed Chromium exited" | "Chromium renderer crashed" => "engineExited",
        "Sandboxed Chromium exited: SIGILL" => "engineSIGILL",
        "Sandboxed Chromium exited: SIGTRAP" => "engineSIGTRAP",
        "Sandboxed Chromium exited: SIGBUS" => "engineSIGBUS",
        "Sandboxed Chromium exited: SIGSEGV" => "engineSIGSEGV",
        "Sandboxed Chromium exited: SIGABRT" => "engineSIGABRT",
        "Sandboxed Chromium exited: SIGKILL" => "engineSIGKILL",
        "Cannot create private browser profile" => "profileFailed",
        "Cannot start sandboxed Chromium" => "launchFailed",
        raw if raw.starts_with("Chromium resident-memory budget exceeded (") => "memoryLimit",
        "Trusted browser DOM operation failed" => "DOMUpdate",
        "Chromium rejected Fetch.fulfillRequest" | "Chromium rejected Fetch.failRequest" => "resourceCompletion",
        "Chromium rejected Page.captureScreenshot" | "Missing Chromium tile" | "Missing Chromium screenshot" => "captureFailed",
        "Invalid Chromium tile" | "Invalid Chromium screenshot" | "Invalid Chromium PNG" => "decodeFailed",
        "Browser HTML exceeds 8 MiB" | "Browser view limit reached" |
        "Browser input queue overflow" | "Chromium protocol size limit exceeded" |
        "Chromium event queue limit exceeded" | "Chromium command size limit exceeded" |
        "Chromium process-tree limit exceeded" | "Browser tile size limit exceeded" |
        "Browser frame size limit exceeded" | "Browser pixel dimensions exceeded" => "limit",
        _ => "engineStopped",
    }
}

fn failure_message(code: &str, retained: bool) -> &'static str {
    if retained {
        "Browser stopped updating. Last rendered content retained. Content is frozen; live interactions are unavailable."
    } else if code == "missingBinary" {
        "No Chromium-based browser was found to show this message. Install Chromium (or Google Chrome, Brave, Microsoft Edge or Vivaldi), or set OVERLOOK_BROWSER_BIN to its absolute path, then retry."
    } else {
        "The isolated browser could not render this message. Retry to try again."
    }
}

fn visible_range(bounds: Bounds<Pixels>, mask: Bounds<Pixels>, height: u32) -> (u32, u32) {
    let top = f32::from(mask.top() - bounds.top())
        .max(0.)
        .min(height as f32);
    let bottom = f32::from(mask.bottom() - bounds.top())
        .max(0.)
        .min(height as f32);
    if mask.right() <= bounds.left() || mask.left() >= bounds.right() || bottom <= top {
        return (0, 0);
    }
    (top.floor() as u32, bottom.ceil() as u32)
}

fn request_range(visible: (u32, u32), height: u32) -> (u32, u32) {
    if visible.0 == visible.1 {
        return (0, 0);
    }
    (
        visible.0.saturating_sub(OVERSCAN),
        visible.1.saturating_add(OVERSCAN).min(height),
    )
}

fn decode_frame(bytes: &[u8]) -> image::ImageResult<Arc<RenderImage>> {
    // The compatibility `png` event field can carry either PNG or CDP JPEG.
    let mut pixels = image::load_from_memory(bytes)?.into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

struct RetryDocument {
    html: Arc<str>,
    allow_remote: bool,
    dark_paper: Option<u32>,
}

impl RetryDocument {
    fn new(html: String, allow_remote: bool, dark_paper: Option<u32>) -> Self {
        Self { html: Arc::from(html), allow_remote, dark_paper }
    }

    fn start(&self, size: Option<(u32, f64)>) -> DocumentHandle {
        DocumentHandle::new_sized(self.html.to_string(), self.allow_remote, self.dark_paper, size)
    }
}

struct ContextMenuReady {
    has_selection: bool,
    has_content: bool,
    link_url: Option<String>,
}

struct PendingContextMenu {
    request_id: u64,
    position: Point<Pixels>,
    ready: Option<ContextMenuReady>,
}

pub struct FitChanged;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Fits,
    Scrolls,
    ScrollsAtSmallest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shrunk {
    pub percent: u32,
    pub overflow: Overflow,
}

impl EventEmitter<FitChanged> for BrowserBody {}

pub struct BrowserBody {
    browser: DocumentHandle,
    waker: EventWaker,
    prepared: RetryDocument,
    document_hash: u64,
    focus: FocusHandle,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    bounds_scroll_y: Rc<Cell<Pixels>>,
    bounds_scroll_x: Rc<Cell<Pixels>>,
    pane_width: Rc<Cell<Pixels>>,
    h_scroll: ScrollHandle,
    scale: Rc<Cell<f64>>,
    last_resize: Option<(u32, f64)>,
    tiles: Tiles<Arc<RenderImage>>,
    visible: Rc<Cell<(u32, u32)>>,
    columns: Rc<Cell<(u32, u32)>>,
    requested: Rc<Cell<Option<(u32, u32)>>>,
    requested_columns: Rc<Cell<Option<(u32, u32)>>>,
    height: u32,
    zoom: f32,
    document_width: u32,
    error: Option<&'static str>,
    has_rendered: bool,
    layout_ready: bool,
    cache_initial_layout: bool,
    pointer_inside: bool,
    buttons: u32,
    native_scroll: Option<ScrollHandle>,
    auto_scroll: AutoScroll,
    /// The message as plain text, shown natively until the first tiles arrive.
    placeholder: Option<SharedString>,
    context_menu_seq: u64,
    pending_context_menu: Option<PendingContextMenu>,
    context_link: Option<String>,
}

impl BrowserBody {
    pub fn new(document: String, allow_remote: bool, dark_paper: Option<u32>, cx: &mut Context<Self>) -> Self {
        Self::new_sized(document, allow_remote, dark_paper, None, None, cx)
    }

    /// Starts the document at `size` (the reader's width and scale) and shows a finished
    /// render of it at once when one is cached. `placeholder` is shown until then.
    pub fn new_sized(
        document: String,
        allow_remote: bool,
        dark_paper: Option<u32>,
        size: Option<(u32, f64)>,
        placeholder: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (waker, notified, mut rx) = EventWaker::new();
        // Event-driven wakeup loop: sleeps with zero wakeups while idle, and exits
        // immediately once `BrowserBody` and its `DocumentHandle` are dropped.
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_some() {
                notified.store(false, Ordering::SeqCst);
                if this.update(cx, |view, cx| view.poll(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let document_hash = document_hash(&document, allow_remote, dark_paper);
        let prepared = RetryDocument::new(document, allow_remote, dark_paper);
        let mut tiles = Tiles::new();
        let mut height = 300;
        let mut zoom = 1.0;
        let mut document_width = 0;
        let finished = size.and_then(|size| finished_render(render_key(document_hash, size)));
        if let Some(render) = &finished {
            height = render.height;
            zoom = render.zoom;
            document_width = render.document_width;
            for tile in &render.tiles {
                tiles.insert(TileKey { left: tile.left, top: tile.top }, tile.width, tile.height, tile.image.clone());
            }
        }
        let browser = DocumentHandle::new_sized(prepared.html.to_string(), allow_remote, dark_paper, size);
        let event_waker = waker.clone();
        browser.on_event(move || event_waker.wake());
        Self {
            document_hash,
            browser,
            waker,
            prepared,
            focus: cx.focus_handle(),
            bounds: Rc::new(Cell::new(Bounds::default())),
            bounds_scroll_y: Rc::new(Cell::new(px(0.))),
            bounds_scroll_x: Rc::new(Cell::new(px(0.))),
            pane_width: Rc::new(Cell::new(px(0.))),
            h_scroll: ScrollHandle::new(),
            scale: Rc::new(Cell::new(1.0)),
            // Started at `size`: no resize (and no throwaway layout) unless the pane differs.
            last_resize: size,
            tiles,
            visible: Rc::new(Cell::new((0, 0))),
            columns: Rc::new(Cell::new((0, u32::MAX))),
            requested: Rc::new(Cell::new(None)),
            requested_columns: Rc::new(Cell::new(None)),
            height,
            zoom,
            document_width,
            error: None,
            has_rendered: finished.is_some(),
            layout_ready: finished.is_some(),
            cache_initial_layout: true,
            pointer_inside: false,
            buttons: 0,
            native_scroll: None,
            auto_scroll: AutoScroll::default(),
            placeholder,
            context_menu_seq: 0,
            pending_context_menu: None,
            context_link: None,
        }
    }

    /// Keeps the current paint as this document's finished render.
    fn remember(&self) {
        // A user's open <details> or nested-scroll position is not the initial
        // state of this HTML. Reopening must not paint it over a fresh closed DOM.
        if !self.cache_initial_layout { return; }
        if let Some(size) = self.last_resize {
            remember_render(FinishedRender {
                key: render_key(self.document_hash, size),
                height: self.height,
                zoom: self.zoom,
                document_width: self.document_width,
                // The opening screenful is what makes a revisit instant; the rest renders live.
                tiles: self
                    .tiles
                    .cached
                    .iter()
                    .filter(|t| t.left == 0 && t.top < VIEWPORT_HEIGHT + OVERSCAN)
                    .map(FinishedTile::from)
                    .collect(),
            });
        }
    }

    fn forget_requests(&self) {
        self.requested.set(None);
        self.requested_columns.set(None);
    }

    pub fn attach_native_scroll(&mut self, scroll: ScrollHandle) {
        self.bounds_scroll_y.set(scroll.offset().y);
        self.native_scroll = Some(scroll);
    }

    pub fn layout_is_ready(&self) -> bool { self.layout_ready || self.error.is_some() }

    pub fn fit(&self) -> Option<Shrunk> {
        let overflow = match (self.scrolls_sideways(), self.zoom <= MIN_ZOOM) {
            (false, _) => Overflow::Fits,
            (true, false) => Overflow::Scrolls,
            (true, true) => Overflow::ScrollsAtSmallest,
        };
        (self.zoom < 1.0).then(|| Shrunk { percent: (self.zoom * 100.0).round() as u32, overflow })
    }

    pub fn scroll_sideways(&mut self, step: Pixels, cx: &mut Context<Self>) -> bool {
        let on_screen = self.scroll_viewport().is_none_or(|viewport| viewport.intersects(&self.effective_bounds()));
        if !self.scrolls_sideways() || !on_screen {
            return false;
        }
        let old = self.h_scroll.offset();
        let x = (old.x - step).min(px(0.)).max(-self.h_scroll.max_offset().x);
        if x == old.x {
            return false;
        }
        self.h_scroll.set_offset(point(x, old.y));
        cx.notify();
        true
    }

    fn scrolls_sideways(&self) -> bool {
        self.last_resize.is_some_and(|size| self.document_width > size.0)
    }

    fn attach_browser_waker(&self) {
        let waker = self.waker.clone();
        self.browser.on_event(move || waker.wake());
    }

    /// Flips remote-content consent on the already-running Chromium without restarting it,
    /// keeping the painted text visible while remote images stream in parallel.
    pub fn set_allow_remote(&mut self, allow_remote: bool, cx: &mut Context<Self>) {
        if self.prepared.allow_remote == allow_remote {
            return;
        }
        let html = self.prepared.html.to_string();
        let dark_paper = self.prepared.dark_paper;
        self.document_hash = document_hash(&html, allow_remote, dark_paper);
        self.prepared.allow_remote = allow_remote;
        self.cache_initial_layout = true;
        if allow_remote && self.error.is_none() {
            // Keep existing painted text tiles visible (zero blank flash) while Chromium
            // reloads the document in-place and fetches remote resources in parallel.
            // Floor revision at >= 1 so an initial allow_remote=false tile from a
            // newly started worker can never overwrite or cache under the remote hash.
            self.tiles.revision = Some(self.tiles.revision.unwrap_or(1));
            self.tiles.freeze();
            self.tiles.awaiting_revision = true;
            self.forget_requests();
            self.browser.enable_remote();
            self.waker.wake();
            cx.notify();
        } else {
            self.retry(cx);
        }
    }

    pub fn set_document(
        &mut self,
        document: String,
        allow_remote: bool,
        dark_paper: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let hash = document_hash(&document, allow_remote, dark_paper);
        if hash == self.document_hash {
            return;
        }
        // Fast path: enabling remote content on the exact same HTML & theme reloads
        // in-place on the running Chromium without spawning a new process or flashing blank.
        if !self.prepared.allow_remote
            && allow_remote
            && dark_paper == self.prepared.dark_paper
            && self.error.is_none()
            && *self.prepared.html == document
        {
            self.set_allow_remote(true, cx);
            return;
        }
        self.document_hash = hash;
        self.layout_ready = false;
        self.cache_initial_layout = true;
        let retain_paint = allow_remote == self.prepared.allow_remote && dark_paper == self.prepared.dark_paper;
        let size = self.last_resize.or_else(reader_size);
        self.prepared = RetryDocument::new(document, allow_remote, dark_paper);
        if retain_paint {
            // CID completion/preview edits replace the same entity's document.
            // Consent or theme changes deliberately use the clearing path below.
            self.tiles.freeze();
            self.tiles.revision = None;
            self.tiles.awaiting_revision = false;
            self.forget_requests();
            self.browser = self.prepared.start(size);
            self.attach_browser_waker();
            self.error = None;
            self.buttons = 0;
            self.auto_scroll.stop();
            self.last_resize = size;
            self.pending_context_menu = None;
            self.context_link = None;
            self.waker.wake();
            cx.notify();
        } else {
            self.retry(cx);
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        let size = self.last_resize.or_else(reader_size);
        self.tiles.reset();
        self.forget_requests();
        self.browser = self.prepared.start(size);
        self.attach_browser_waker();
        self.height = 300;
        self.document_width = 0;
        self.zoom = 1.0;
        self.error = None;
        self.has_rendered = false;
        self.layout_ready = false;
        self.cache_initial_layout = true;
        self.buttons = 0;
        self.auto_scroll.stop();
        self.last_resize = size;
        self.pending_context_menu = None;
        self.context_link = None;
        self.waker.wake();
        cx.notify();
    }

    fn fail(&mut self, code: &'static str, cx: &mut Context<Self>) {
        freeze_failure(&mut self.tiles, &mut self.height);
        self.error = Some(code);
        self.buttons = 0;
        self.auto_scroll.stop();
        self.pending_context_menu = None;
        self.context_link = None;
        cx.notify();
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        crate::watchdog::mark("message body update");
        if self.error.is_some() { return; }
        // Wait for real layout rather than starting a throwaway 160px render.
        if self.pane_width.get() <= px(0.) { return; }
        let width = (f32::from(self.pane_width.get()).round() as u32).max(MIN_WIDTH);
        let size = (width.min(MAX_VIEW_WIDTH), self.scale.get());
        if self.native_scroll.is_some() {
            READER_SIZE.with(|s| s.set(Some(size)));
        }
        let events = self.browser.drain_events();
        // Terminal errors win over queued geometry, preserving the decoded
        // surface without allocating a second tile cache.
        if let Some(raw) = events.iter().find_map(|event| match event {
            BrowserEvent::Error(raw) => Some(raw.as_str()),
            _ => None,
        }) {
            self.fail(classify_error(raw, !self.has_rendered), cx);
            return;
        }
        let resized = self.last_resize != Some(size);
        if resized {
            self.layout_ready = false;
            // Establish a revision floor from everything already queued before
            // resize. None of those geometry events may repopulate the surface.
            for event in &events {
                if let BrowserEvent::TileInvalidate { revision }
                | BrowserEvent::Tile { revision, .. } = event
                {
                    self.tiles.revision = Some(self.tiles.revision.unwrap_or(0).max(*revision));
                }
            }
            self.last_resize = Some(size);
            self.tiles.freeze();
            self.tiles.awaiting_revision = true;
            self.forget_requests();
            self.browser.resize(size.0, VIEWPORT_HEIGHT, size.1);
            cx.notify();
        }
        let columns_moved = self.tiles.columns != self.columns.get();
        if columns_moved {
            self.tiles.columns(self.columns.get());
        }
        if columns_moved || self.tiles.visible != self.visible.get() {
            self.tiles.visible(self.visible.get());
        }
        for event in events {
            if resized
                && matches!(
                    event,
                    BrowserEvent::Layout { .. }
                        | BrowserEvent::Tile { .. }
                        | BrowserEvent::TileInvalidate { .. }
                )
            {
                continue;
            }
            match event {
                BrowserEvent::Layout { width, height, zoom, document_width } => {
                    if width != size.0 {
                        continue;
                    }
                    let height = height.clamp(1, MAX_DOCUMENT_HEIGHT);
                    self.layout_ready = true;
                    if self.document_width != document_width || self.zoom != zoom {
                        self.document_width = document_width;
                        self.zoom = zoom;
                        self.forget_requests();
                        cx.emit(FitChanged);
                        cx.notify();
                    }
                    if self.error.is_none() && self.height != height {
                        self.height = height;
                        self.forget_requests();
                        cx.notify();
                    }
                }
                BrowserEvent::TileInvalidate { revision } => {
                    let generation = self.tiles.generation;
                    if self.tiles.revision(revision) && generation != self.tiles.generation {
                        self.forget_requests();
                        cx.notify();
                    }
                }
                BrowserEvent::Tile {
                    png,
                    view_width,
                    left,
                    width,
                    height,
                    top,
                    revision,
                } => {
                    if self.error.is_some()
                        || view_width != self.last_resize.map_or(view_width, |size| size.0)
                        || height == 0
                        || height > TILE_HEIGHT
                        || top >= MAX_DOCUMENT_HEIGHT
                        || width == 0
                        || left >= MAX_DOCUMENT_WIDTH
                    {
                        continue;
                    }
                    let generation = self.tiles.generation;
                    if let Some(dropped) = self.tiles.offer(EncodedTile {
                        bytes: png,
                        view_width,
                        left,
                        width,
                        height,
                        top,
                        revision,
                    }) {
                        self.browser.forget_tile(dropped, revision);
                    }
                    if generation != self.tiles.generation {
                        cx.notify();
                    }
                }
                // Legacy events deliberately do not drive the production surface.
                BrowserEvent::Frame { .. } | BrowserEvent::Scrollability { .. } => {}
                BrowserEvent::Reveal { top, bottom } => {
                    if let Some(scroll) = &self.native_scroll {
                        let viewport = scroll.bounds();
                        let bounds = self.bounds.get();
                        let top = bounds.top() + px(top as f32);
                        let bottom = bounds.top() + px(bottom as f32);
                        let delta = if top < viewport.top() { viewport.top() - top }
                            else if bottom - top > viewport.size.height {
                                if top >= viewport.bottom() { viewport.top() - top } else { px(0.) }
                            }
                            else if bottom > viewport.bottom() { viewport.bottom() - bottom }
                            else { px(0.) };
                        if delta != px(0.) {
                            let old = scroll.offset();
                            scroll.set_offset(point(old.x, (old.y + delta).min(px(0.)).max(-scroll.max_offset().y)));
                            cx.notify();
                        }
                    }
                }
                BrowserEvent::Selection(text) => {
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                BrowserEvent::Link(url) => {
                    if allowed_url(&url) {
                        cx.open_url(&url);
                    }
                }
                BrowserEvent::ContextMenu {
                    request_id,
                    has_selection,
                    has_content,
                    link_url,
                } => {
                    if let Some(pending) = self
                        .pending_context_menu
                        .as_mut()
                        .filter(|pending| pending.request_id == request_id)
                    {
                        pending.ready = Some(ContextMenuReady {
                            has_selection,
                            has_content,
                            link_url,
                        });
                        cx.notify();
                    }
                }
                BrowserEvent::Error(_) => unreachable!("errors handled before geometry"),
            }
        }
        // Coalesce the entire drained batch before scheduling any image work.
        self.start_decode(cx);
    }

    fn start_decode(&mut self, cx: &mut Context<Self>) {
        let Some((generation, encoded)) = self.tiles.start() else {
            return;
        };
        let decode = cx.background_executor().spawn(async move {
            let result = decode_frame(&encoded.bytes);
            (
                result,
                encoded.key(),
                encoded.width,
                encoded.height,
                encoded.view_width,
                encoded.revision,
            )
        });
        // Neither background work nor delivery retains the view/browser.
        cx.spawn(async move |this, cx| {
            let (result, key, width, height, view_width, revision) = decode.await;
            let _ = this.update(cx, |view, cx| {
                if view.tiles.finish(generation, key, revision)
                    && view.error.is_none()
                    && view.last_resize.is_some_and(|size| size.0 == view_width)
                {
                    match result {
                        Ok(frame) => {
                            view.has_rendered = true;
                            if let Some(evicted) = view.tiles.insert(key, width, height, frame) {
                                view.browser.forget_tile(evicted, revision);
                            }
                            view.remember();
                        }
                        Err(_) => {
                            view.fail("decodeFailed", cx);
                        }
                    }
                    cx.notify();
                }
                view.start_decode(cx);
            });
        })
        .detach();
    }

    fn effective_bounds(&self) -> Bounds<Pixels> {
        let mut bounds = self.bounds.get();
        bounds.origin.x += self.h_scroll.offset().x - self.bounds_scroll_x.get();
        match &self.native_scroll {
            Some(scroll) => shifted_bounds(bounds, self.bounds_scroll_y.get(), scroll.offset().y),
            None => bounds,
        }
    }

    fn scroll_viewport(&self) -> Option<Bounds<Pixels>> {
        self.native_scroll
            .as_ref()
            .map(ScrollHandle::bounds)
            .filter(|bounds| bounds.size.height > px(0.))
    }

    fn position(&self, position: Point<Pixels>) -> (f64, f64) {
        local_position(position, self.effective_bounds())
    }

    fn drag_position(&self, position: Point<Pixels>) -> (f64, f64) {
        drag_local_position(
            position,
            self.effective_bounds(),
            self.scroll_viewport(),
            self.height,
        )
    }

    fn on_window_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.buttons == 0 {
            return;
        }
        if self.error.is_some() {
            self.auto_scroll.stop();
            return;
        }
        if self.buttons & 1 != 0 && event.pressed_button != Some(MouseButton::Left) {
            self.release_mouse_button(MouseButton::Left, event.position, 1);
            return;
        }
        if self.buttons & 1 != 0 {
            self.auto_scroll.last_drag_position = Some(event.position);
            let delta = self
                .scroll_viewport()
                .and_then(|viewport| AutoScroll::compute_delta(event.position.y, viewport));
            self.auto_scroll.set(delta, cx, |delta, this, cx| {
                this.tick_auto_scroll(delta, cx);
            });
            let (x, y) = self.drag_position(event.position);
            self.browser
                .mouse("mouseMoved", x, y, "none", self.buttons, 0);
        } else {
            let (x, y) = self.position(event.position);
            self.browser
                .mouse("mouseMoved", x, y, "none", self.buttons, 0);
        }
    }

    fn tick_auto_scroll(&mut self, delta: Pixels, cx: &mut Context<Self>) {
        if self.error.is_some() || self.buttons & 1 == 0 {
            self.auto_scroll.stop();
            return;
        }
        let Some(scroll) = self.native_scroll.as_ref() else {
            self.auto_scroll.stop();
            return;
        };
        let old = scroll.offset();
        let Some(next_y) = next_scroll_y(old.y, scroll.max_offset().y, delta) else {
            return;
        };
        scroll.set_offset(point(old.x, next_y));
        if let Some(position) = self.auto_scroll.last_drag_position {
            let (x, y) = self.drag_position(position);
            self.browser
                .mouse("mouseMoved", x, y, "none", self.buttons, 0);
        }
        cx.notify();
    }

    fn release_mouse_button(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        click_count: u32,
    ) -> bool {
        let (name, mask) = mouse_button(button);
        // A scrollbar or another native control owns a drag unless
        // this surface received its corresponding press.
        if self.buttons & mask == 0 {
            return false;
        }
        let was_left = mask == 1;
        self.buttons &= !mask;
        if self.buttons & 1 == 0 {
            self.auto_scroll.stop();
        }
        let (x, y) = if was_left {
            self.drag_position(position)
        } else {
            self.position(position)
        };
        self.browser
            .mouse("mouseReleased", x, y, name, self.buttons, click_count);
        true
    }

    fn request_context_menu(&mut self, position: Point<Pixels>, _cx: &mut Context<Self>) {
        self.context_menu_seq = self.context_menu_seq.wrapping_add(1);
        let request_id = self.context_menu_seq;
        let (x, y) = self.position(position);
        self.pending_context_menu = Some(PendingContextMenu {
            request_id,
            position,
            ready: None,
        });
        self.browser.context_menu(x, y, request_id);
    }

    fn keyboard(&mut self, stroke: &Keystroke, down: bool) {
        if down {
            self.cache_initial_layout = false;
            self.pending_context_menu = None;
        }
        if self.error.is_some() { return; }
        if down && (stroke.modifiers.control || stroke.modifiers.platform) {
            match stroke.key.as_str() {
                "c" => {
                    self.browser.copy_selection();
                    return;
                }
                "a" => {
                    self.browser.select_all();
                    return;
                }
                _ => {}
            }
        }
        let (key, code) = browser_key(&stroke.key);
        let text = if down
            && !stroke.modifiers.control
            && !stroke.modifiers.platform
            && !stroke.modifiers.alt
        {
            stroke
                .key_char
                .as_deref()
                .or_else(|| (stroke.key.chars().count() == 1).then_some(stroke.key.as_str()))
        } else {
            None
        };
        let key = if stroke.key.chars().count() == 1 { text.unwrap_or(&key) } else { &key };
        let m = &stroke.modifiers;
        let modifiers = u32::from(m.alt)
            | (u32::from(m.control) << 1)
            | (u32::from(m.platform) << 2)
            | (u32::from(m.shift) << 3);
        self.browser.key(
            if down { "keyDown" } else { "keyUp" },
            key,
            &code,
            modifiers,
            text,
        );
    }
}

impl Focusable for BrowserBody {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for BrowserBody {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self
            .pending_context_menu
            .as_ref()
            .is_some_and(|pending| pending.ready.is_some())
        {
            if let Some(pending) = self.pending_context_menu.take() {
                if let Some(ready) = pending.ready {
                    self.context_link = ready.link_url.clone();
                    let focus = self.focus.clone();
                    let position = pending.position;
                    let menu_state = crate::ui::context_menu::ReadOnlyEmailMenuState {
                        has_selection: ready.has_selection,
                        has_content: ready.has_content,
                        has_link: ready.link_url.is_some(),
                    };
                    window.defer(cx, move |window, cx| {
                        focus.focus(window, cx);
                        menu_state.build().show(position, window, cx);
                    });
                }
            }
        }
        let bounds = self.bounds.clone();
        let bounds_scroll_y = self.bounds_scroll_y.clone();
        let bounds_scroll_x = self.bounds_scroll_x.clone();
        let h_scroll = self.h_scroll.clone();
        let prepaint_scroll = self.native_scroll.clone();
        let scale = self.scale.clone();
        let current_scale = f64::from(window.scale_factor());
        let visible = self.visible.clone();
        let columns = self.columns.clone();
        let requested = self.requested.clone();
        let requested_columns = self.requested_columns.clone();
        let sideways = self.scrolls_sideways();
        if !sideways {
            self.pointer_inside = false;
        }
        let document_width = self.document_width;
        let browser = self.browser.clone();
        let waker = self.waker.clone();
        let height = self.height;
        let live = self.error.is_none();
        let warning = self.error.map(|code| {
            div().p_4().child(failure_message(code, !self.tiles.cached.is_empty()))
                .child(format!(" ({code}) "))
                .child(Button::new("browser-retry").label("Retry")
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))))
        });
        // Until Chromium's first tiles arrive, show the message as plain text rather
        // than a blank surface.
        let placeholder = (!self.has_rendered && self.error.is_none() && self.tiles.cached.is_empty())
            .then(|| self.placeholder.clone())
            .flatten()
            .map(|text| div().absolute().inset_0().px(px(8.)).py(px(8.)).text_size(px(14.)).line_height(px(21.)).child(text));
        let content = {
            div()
                .size_full()
                .children(placeholder)
                .children(self.tiles.cached.iter().map(|tile| {
                    img(tile.image.clone())
                        .absolute()
                        .top(px(tile.top as f32))
                        .left(px(tile.left as f32))
                        .w(px(tile.width as f32))
                        .h(px(tile.height as f32))
                }))
                .into_any_element()
        };
        let mut surface = div()
            .id("browser-body")
            .relative()
            .map(|d| if sideways {
                d.w(px(document_width as f32))
            } else {
                d.w_full().min_w(px(MIN_WIDTH as f32)).max_w(px(MAX_VIEW_WIDTH as f32))
            })
            .h(px(self.height as f32))
            .overflow_hidden()
            .flex_shrink_0()
            .key_context("TextView")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &gpui_kit::component::input::Copy, _, _| {
                if this.error.is_none() {
                    this.browser.copy_selection();
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_kit::component::input::SelectAll, _, _| {
                if this.error.is_none() {
                    this.cache_initial_layout = false;
                    this.browser.select_all();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::ui::context_menu::OpenContextLink, _, cx| {
                if let Some(url) = this.context_link.as_deref().filter(|url| allowed_url(url)) {
                    cx.open_url(url);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::ui::context_menu::CopyContextLink, _, cx| {
                if let Some(url) = this.context_link.clone().filter(|url| allowed_url(url)) {
                    cx.write_to_clipboard(ClipboardItem::new_string(url));
                }
            }))
            .child(content)
            .child(
                canvas(
                    move |actual, window, _| {
                        let prev_width = bounds.get().size.width;
                        let prev_scale = scale.get();
                        let prev_visible = visible.get();
                        let prev_columns = columns.get();
                        bounds.set(actual);
                        bounds_scroll_x.set(h_scroll.offset().x);
                        if let Some(scroll) = &prepaint_scroll {
                            bounds_scroll_y.set(scroll.offset().y);
                        }
                        scale.set(current_scale);
                        let mask = window.content_mask().bounds;
                        let range = visible_range(actual, mask, height);
                        visible.set(range);
                        let req = request_range(range, height);
                        if live && requested.get() != Some(req) {
                            requested.set(Some(req));
                            // Native scroll prepaint sends directly; no polling latency
                            // and no browser wheel/root scrolling or UI image decode.
                            browser.visible_range(req.0, req.1);
                        }
                        let cols = visible_columns(actual, mask);
                        columns.set(cols);
                        if live && requested_columns.get() != Some(cols) {
                            requested_columns.set(Some(cols));
                            browser.visible_columns(cols.0, cols.1);
                        }
                        if live
                            && (actual.size.width != prev_width
                                || current_scale.to_bits() != prev_scale.to_bits()
                                || range != prev_visible
                                || cols != prev_columns)
                        {
                            waker.wake();
                        }
                    },
                    {
                        let view = cx.entity().downgrade();
                        move |_, _, window, _| {
                            let view = view.clone();
                            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble {
                                    let _ = view.update(cx, |this, cx| {
                                        this.on_window_mouse_move(event, cx);
                                    });
                                }
                            });
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if this.error.is_some() { return; }
                this.cache_initial_layout = false;
                this.focus.focus(window, cx);
                if event.button == MouseButton::Right {
                    this.auto_scroll.stop();
                    this.request_context_menu(event.position, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                this.pending_context_menu = None;
                let (button, mask) = mouse_button(event.button);
                this.buttons |= mask;
                let (x, y) = this.position(event.position);
                this.browser.mouse(
                    "mousePressed",
                    x,
                    y,
                    button,
                    this.buttons,
                    event.click_count as u32,
                );
                window.prevent_default();
                cx.stop_propagation();
            }))
            .capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, _, cx| {
                if this.error.is_some() { return; }
                if this.release_mouse_button(event.button, event.position, event.click_count as u32) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, _| {
                if this.error.is_some() { return; }
                // Active drags (including outside the viewport) are tracked at the window level.
                if this.buttons != 0 || event.pressed_button.is_some() { return; }
                // A later opening should not reuse tiles with sender hover styles.
                if this.prepared.dark_paper.is_some() { this.cache_initial_layout = false; }
                let (x, y) = this.position(event.position);
                this.browser
                    .mouse("mouseMoved", x, y, "none", 0, 0);
            }))
            .when(self.prepared.dark_paper.is_some(), |surface| {
                surface.on_hover(cx.listener(|this, hovered: &bool, _, _| {
                    if !hovered && this.buttons == 0 && this.error.is_none() {
                        this.browser.mouse("mouseMoved", -1., -1., "none", 0, 0);
                    }
                }))
            })
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.error.is_some() || !this.focus.contains_focused(window, cx)
                    || !browser_handles_key(&event.keystroke, this.browser.renderer())
                {
                    return;
                }
                this.keyboard(&event.keystroke, true);
                window.prevent_default();
                cx.stop_propagation();
            }))
            .capture_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                if this.error.is_some() || !this.focus.contains_focused(window, cx)
                    || !browser_handles_key(&event.keystroke, this.browser.renderer())
                {
                    return;
                }
                this.keyboard(&event.keystroke, false);
                window.prevent_default();
                cx.stop_propagation();
            }));
        // Selection drags can finish outside the surface. Always release the
        // browser's pressed button instead of leaving a stuck DOM drag.
        for button in MouseButton::all() {
            surface = surface.on_mouse_up_out(
                button,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if this.error.is_some() { return; }
                    if this.release_mouse_button(event.button, event.position, event.click_count as u32) {
                        cx.stop_propagation();
                    }
                }),
            );
        }
        let bar = sideways.then(|| {
            let body = self.effective_bounds();
            let viewport_bottom = self.scroll_viewport().map_or(body.bottom(), |v| v.bottom());
            let bottom = f32::from(viewport_bottom.min(body.top() + px(self.height as f32)) - body.top());
            let top = (bottom - BAR_HEIGHT).clamp(0., (self.height as f32 - BAR_HEIGHT).max(0.));
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(top))
                .h(px(BAR_HEIGHT))
                .child(Scrollbar::horizontal(&self.h_scroll).id("browser-body-hbar").mode(if self.pointer_inside { ScrollbarMode::Always } else { ScrollbarMode::Scrolling }).viewport_from_layout())
        });
        let pane = canvas(
            {
                let pane_width = self.pane_width.clone();
                let waker = self.waker.clone();
                move |actual, _, _| {
                    if pane_width.get() != actual.size.width {
                        pane_width.set(actual.size.width);
                        waker.wake();
                    }
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();
        div().w_full().flex_shrink_0().children(warning).child(
            div()
                .id("browser-body-frame")
                .relative()
                .w_full()
                .when(sideways, |d| {
                    d.on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.pointer_inside = *hovered;
                        cx.notify();
                    }))
                })
                .child(
                    div()
                        .id("browser-body-hscroll")
                        .w_full()
                        .overflow_x_scroll()
                        .lock_scroll_axis()
                        .track_scroll(&self.h_scroll)
                        .child(surface),
                )
                .child(pane)
                .children(bar),
        )
    }
}

fn visible_columns(bounds: Bounds<Pixels>, mask: Bounds<Pixels>) -> (u32, u32) {
    let width = f32::from(bounds.size.width).max(0.);
    let left = f32::from(mask.left() - bounds.left()).clamp(0., width);
    let right = f32::from(mask.right() - bounds.left()).clamp(0., width);
    (left.floor() as u32, right.ceil() as u32)
}

/// A mail surface is read-only. Keep application shortcuts such as Ctrl+R
/// outside Chromium (where they could reload the document or open browser UI).
fn browser_handles_key(stroke: &Keystroke, renderer: MessageRenderer) -> bool {
    if stroke.modifiers.control || stroke.modifiers.platform {
        return matches!(stroke.key.as_str(), "a" | "c");
    }
    if renderer == MessageRenderer::Blitz {
        return false;
    }
    matches!(stroke.key.as_str(), "tab" | "enter" | "escape")
        || (stroke.modifiers.shift
            && matches!(
                stroke.key.as_str(),
                "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
            ))
}

fn document_hash(document: &str, allow_remote: bool, dark_paper: Option<u32>) -> u64 {
    let mut hasher = DefaultHasher::new();
    (document, allow_remote, dark_paper, crate::message_renderer::current()).hash(&mut hasher);
    hasher.finish()
}
fn local_position(position: Point<Pixels>, bounds: Bounds<Pixels>) -> (f64, f64) {
    (
        f64::from(f32::from(position.x - bounds.origin.x)),
        f64::from(f32::from(position.y - bounds.origin.y)),
    )
}
/// Adjusts cached prepaint bounds for scroll offset updates applied before the next frame.
fn shifted_bounds(
    bounds: Bounds<Pixels>,
    prepaint_scroll_y: Pixels,
    current_scroll_y: Pixels,
) -> Bounds<Pixels> {
    let shift = current_scroll_y - prepaint_scroll_y;
    Bounds::new(point(bounds.origin.x, bounds.origin.y + shift), bounds.size)
}
/// Maps a drag pointer in window coordinates to document CSS coordinates clamped to the
/// visible viewport (when known) and the document's bounds, so auto-scroll extends
/// selection smoothly into newly revealed content instead of jumping offscreen.
fn drag_local_position(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    viewport: Option<Bounds<Pixels>>,
    height: u32,
) -> (f64, f64) {
    let min_x = bounds.left();
    let max_x = bounds.right().max(min_x);
    let min_y = bounds.top();
    let max_y = (bounds.top() + px(height as f32)).max(min_y);

    let y = match viewport.filter(|v| v.size.height > px(0.)) {
        Some(v) => position.y.clamp(v.top(), v.bottom()),
        None => position.y,
    }
    .clamp(min_y, max_y);

    // Dragging past the visible end/start of the document selects to the end/start of that line.
    let x = if y == max_y && position.y > max_y {
        max_x
    } else if y == min_y && position.y < min_y {
        min_x
    } else {
        position.x.clamp(min_x, max_x)
    };

    local_position(point(x, y), bounds)
}
/// Applies one auto-scroll delta (`> 0` scrolls down, `< 0` scrolls up) to a GPUI scroll
/// offset (`0` at top, `-max_y` at bottom), returning the new Y offset if it moved.
fn next_scroll_y(current_y: Pixels, max_y: Pixels, delta: Pixels) -> Option<Pixels> {
    let floor = -max_y.max(px(0.));
    let next = (current_y - delta).min(px(0.)).max(floor);
    (next != current_y).then_some(next)
}
fn mouse_button(button: MouseButton) -> (&'static str, u32) {
    match button {
        MouseButton::Left => ("left", 1),
        MouseButton::Right => ("right", 2),
        MouseButton::Middle => ("middle", 4),
        _ => ("none", 0),
    }
}
pub(crate) fn allowed_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => rest
            .strip_prefix("//")
            .is_some_and(|host| !host.is_empty() && !host.starts_with('/')),
        "mailto" => !rest.is_empty(),
        _ => false,
    }
}
fn browser_key(key: &str) -> (String, String) {
    let mapped = match key {
        "tab" => ("Tab", "Tab"),
        "enter" => ("Enter", "Enter"),
        "escape" => ("Escape", "Escape"),
        "left" => ("ArrowLeft", "ArrowLeft"),
        "right" => ("ArrowRight", "ArrowRight"),
        "up" => ("ArrowUp", "ArrowUp"),
        "down" => ("ArrowDown", "ArrowDown"),
        "backspace" => ("Backspace", "Backspace"),
        "delete" => ("Delete", "Delete"),
        "home" => ("Home", "Home"),
        "end" => ("End", "End"),
        "pageup" => ("PageUp", "PageUp"),
        "pagedown" => ("PageDown", "PageDown"),
        "space" => (" ", "Space"),
        _ => {
            let code = if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
                format!("Key{}", key.to_ascii_uppercase())
            } else if key.len() == 1 && key.as_bytes()[0].is_ascii_digit() {
                format!("Digit{key}")
            } else {
                String::new()
            };
            return (key.to_owned(), code);
        }
    };
    (mapped.0.into(), mapped.1.into())
}

#[cfg(test)]
#[path = "browser_body_tests.rs"]
mod tests;
