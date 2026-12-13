use std::{
    collections::VecDeque,
    panic::{self, AssertUnwindSafe},
    sync::{
        mpsc::{Receiver, Sender},
        Arc, Weak,
    },
};

use blitz_dom::{BaseDocument, DocumentConfig, NodeId};
use blitz_html::HtmlDocument;

use super::{
    paint::{self, Fit},
    resources::MailResources,
    text, Command, MouseKind, Outbox,
};
use crate::browser_engine::{
    safe_link, wanted_tiles, BrowserEvent, TileKey, MAX_DOCUMENT_HEIGHT, MAX_DOCUMENT_WIDTH, MAX_HTML, MAX_VIEW_WIDTH,
    TILE_HEIGHT, TILE_LIMIT, TILE_WIDTH,
};

const INITIAL_ROWS: (u32, u32) = (0, 900);
const INITIAL_COLUMNS: (u32, u32) = (0, 1);
const DRAG_THRESHOLD: f64 = 3.0;
const MAX_SELECTION_BYTES: usize = 1024 * 1024;
const READER_STYLE: &str = "<style>body{overflow-wrap:anywhere}</style>";

struct Drag {
    start: (f64, f64),
    moved: bool,
}

struct Worker {
    html: String,
    resources: Arc<MailResources>,
    resources_loaded: bool,
    document: Option<HtmlDocument>,
    width: u32,
    scale: f64,
    fit: Fit,
    revision: u64,
    visible: (u32, u32),
    visible_x: (u32, u32),
    sent: VecDeque<TileKey>,
    pending: VecDeque<TileKey>,
    drag: Option<Drag>,
}

pub(super) fn run(
    html: String,
    allow_remote: bool,
    size: Option<(u32, f64)>,
    inbox: Receiver<Command>,
    wake: Weak<Sender<Command>>,
    outbox: &Outbox,
) {
    if html.len() > MAX_HTML {
        outbox.emit(BrowserEvent::Error("Browser HTML exceeds 8 MiB".into()));
        return;
    }
    let mut worker = Worker {
        html: with_reader_style(html),
        resources: Arc::new(MailResources::new(allow_remote, wake)),
        resources_loaded: false,
        document: None,
        width: 0,
        scale: 1.0,
        fit: Fit { zoom: 1.0, width: 1, height: 1 },
        revision: 0,
        visible: INITIAL_ROWS,
        visible_x: INITIAL_COLUMNS,
        sent: VecDeque::new(),
        pending: VecDeque::new(),
        drag: None,
    };
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        if let Some((width, scale)) = size {
            worker.layout(width, scale, outbox);
        }
        while let Ok(command) = inbox.recv() {
            worker.handle(command, outbox);
            loop {
                while let Ok(command) = inbox.try_recv() {
                    worker.handle(command, outbox);
                }
                worker.apply_loaded_resources(outbox);
                if !worker.render_next_tile(outbox) {
                    break;
                }
            }
        }
    }));
    if outcome.is_err() {
        outbox.emit(BrowserEvent::Error("Blitz renderer failed".into()));
    }
}

fn with_reader_style(html: String) -> String {
    match html.find("</head>") {
        Some(end) => format!("{}{READER_STYLE}{}", &html[..end], &html[end..]),
        None => format!("{READER_STYLE}{html}"),
    }
}

impl Worker {
    fn handle(&mut self, command: Command, outbox: &Outbox) {
        match command {
            Command::Resize { width, scale } => self.layout(width, scale, outbox),
            Command::EnableRemote => {
                self.resources.allow_remote();
                if self.document.is_some() {
                    self.build_document(outbox);
                }
            }
            Command::ResourcesLoaded => self.resources_loaded = true,
            Command::VisibleRange { top, bottom } => {
                let range = (top.min(MAX_DOCUMENT_HEIGHT), bottom.max(top).min(MAX_DOCUMENT_HEIGHT));
                if range != self.visible {
                    self.visible = range;
                    self.schedule_tiles();
                }
            }
            Command::VisibleColumns { left, right } => {
                let range = (left.min(MAX_DOCUMENT_WIDTH), right.max(left).min(MAX_DOCUMENT_WIDTH));
                if range != self.visible_x {
                    self.visible_x = range;
                    self.schedule_tiles();
                }
            }
            Command::ForgetTile { key, revision } => {
                if revision == self.revision {
                    self.sent.retain(|sent| *sent != key);
                    self.schedule_tiles();
                }
            }
            Command::Mouse { kind, x, y, primary, buttons } => self.mouse(kind, x, y, primary, buttons, outbox),
            Command::CopySelection => outbox.emit(BrowserEvent::Selection(self.selected_text())),
            Command::SelectAll => {
                if self.document.as_mut().is_some_and(|document| text::select_all(document.as_mut())) {
                    self.invalidate(outbox);
                }
            }
            Command::ContextMenu { x, y, request_id } => {
                let has_selection = !self.selected_text().is_empty();
                let has_content = self.document.as_ref().is_some_and(|document| text::has_text(document.as_ref()));
                let link_url = self.link_at(x, y);
                outbox.emit(BrowserEvent::ContextMenu { request_id, has_selection, has_content, link_url });
            }
        }
    }

    fn layout(&mut self, width: u32, scale: f64, outbox: &Outbox) {
        let width = width.clamp(1, MAX_VIEW_WIDTH);
        let scale = if scale.is_finite() { scale.clamp(0.5, 2.0) } else { 1.0 };
        let changed = (width, scale) != (self.width, self.scale);
        self.width = width;
        self.scale = scale;
        match self.document.as_mut() {
            None => self.build_document(outbox),
            Some(document) if changed => {
                self.fit = paint::fit(document.as_mut(), width, scale);
                self.drag = None;
                self.invalidate(outbox);
            }
            Some(_) => self.invalidate(outbox),
        }
    }

    fn build_document(&mut self, outbox: &Outbox) {
        let mut document = HtmlDocument::from_html(
            &self.html,
            DocumentConfig {
                net_provider: Some(self.resources.clone()),
                viewport: Some(paint::viewport(self.width, self.scale, 1.0)),
                ..Default::default()
            },
        );
        self.fit = paint::fit(document.as_mut(), self.width, self.scale);
        self.document = Some(document);
        self.drag = None;
        self.invalidate(outbox);
    }

    fn apply_loaded_resources(&mut self, outbox: &Outbox) {
        if !std::mem::take(&mut self.resources_loaded) {
            return;
        }
        let Some(document) = self.document.as_mut() else { return };
        self.fit = paint::fit(document.as_mut(), self.width, self.scale);
        self.invalidate(outbox);
    }

    fn invalidate(&mut self, outbox: &Outbox) {
        self.revision = self.revision.wrapping_add(1);
        self.sent.clear();
        outbox.emit(BrowserEvent::TileInvalidate { revision: self.revision });
        outbox.emit(BrowserEvent::Layout {
            width: self.width,
            height: self.fit.height,
            zoom: self.fit.zoom,
            document_width: self.fit.width,
        });
        self.schedule_tiles();
    }

    fn column_width(&self) -> u32 {
        self.width.max(TILE_WIDTH)
    }

    fn schedule_tiles(&mut self) {
        self.pending.clear();
        let document = (self.fit.width, self.fit.height);
        for key in wanted_tiles(self.visible, self.visible_x, document, self.column_width()) {
            if let Some(i) = self.sent.iter().position(|sent| *sent == key) {
                self.sent.remove(i);
                self.sent.push_back(key);
            } else {
                self.pending.push_back(key);
            }
        }
    }

    fn render_next_tile(&mut self, outbox: &Outbox) -> bool {
        let Some(key) = self.pending.pop_front() else { return false };
        let height = TILE_HEIGHT.min(self.fit.height.saturating_sub(key.top));
        let width = self.column_width().min(self.fit.width.saturating_sub(key.left));
        if height == 0 || width == 0 {
            return true;
        }
        let Some(document) = self.document.as_mut() else { return false };
        match paint::render_tile(document.as_mut(), key, (width, height), self.scale, self.fit.zoom) {
            Some(png) => {
                self.sent.push_back(key);
                if self.sent.len() > TILE_LIMIT {
                    self.sent.pop_front();
                }
                outbox.emit(BrowserEvent::Tile {
                    png,
                    view_width: self.width,
                    left: key.left,
                    width,
                    height,
                    top: key.top,
                    revision: self.revision,
                });
            }
            None => outbox.emit(BrowserEvent::Error("Invalid Blitz tile".into())),
        }
        true
    }

    fn mouse(&mut self, kind: MouseKind, x: f64, y: f64, primary: bool, buttons: u32, outbox: &Outbox) {
        match kind {
            MouseKind::Pressed if primary => {
                self.drag = Some(Drag { start: (x, y), moved: false });
                let had_selection = self.clear_selection();
                if let Some((node, offset)) = self.text_position(x, y) {
                    if let Some(document) = self.document.as_mut() {
                        document.as_mut().set_text_selection(node, offset, node, offset);
                    }
                }
                if had_selection {
                    self.invalidate(outbox);
                }
            }
            MouseKind::Moved if buttons & 1 != 0 => {
                let Some(drag) = self.drag.as_mut() else { return };
                if !drag.moved && (x - drag.start.0).hypot(y - drag.start.1) < DRAG_THRESHOLD {
                    return;
                }
                drag.moved = true;
                if let Some((node, offset)) = self.text_position(x, y) {
                    if let Some(document) = self.document.as_mut() {
                        document.as_mut().update_selection_focus(node, offset);
                    }
                    self.invalidate(outbox);
                }
            }
            MouseKind::Released if primary => {
                let Some(drag) = self.drag.take() else { return };
                if drag.moved {
                    return;
                }
                if self.clear_selection() {
                    self.invalidate(outbox);
                }
                if let Some(url) = self.link_at(x, y) {
                    outbox.emit(BrowserEvent::Link(url));
                } else if self.toggle_details_at(x, y) {
                    self.invalidate(outbox);
                }
            }
            _ => {}
        }
    }

    fn page_point(&self, x: f64, y: f64) -> (f32, f32) {
        let zoom = f64::from(self.fit.zoom);
        ((x / zoom) as f32, (y / zoom) as f32)
    }

    fn clear_selection(&mut self) -> bool {
        let Some(document) = self.document.as_mut() else { return false };
        let had = !text::selected_text(document.as_ref()).is_empty();
        document.as_mut().clear_text_selection();
        had
    }

    fn text_position(&self, x: f64, y: f64) -> Option<(NodeId, usize)> {
        let (x, y) = self.page_point(x, y);
        self.document.as_ref()?.as_ref().find_text_position(x, y)
    }

    fn link_at(&self, x: f64, y: f64) -> Option<String> {
        let (x, y) = self.page_point(x, y);
        let document: &BaseDocument = self.document.as_ref()?.as_ref();
        let hit = document.hit(x, y)?;
        let mut node = document.get_node(hit.node_id);
        while let Some(current) = node {
            if let Some(element) = current.element_data() {
                if matches!(element.name.local.as_ref(), "a" | "area") {
                    return element.attr(blitz_dom::local_name!("href")).filter(|href| safe_link(href)).map(str::to_owned);
                }
            }
            node = current.parent.and_then(|parent| document.get_node(parent));
        }
        None
    }

    fn toggle_details_at(&mut self, x: f64, y: f64) -> bool {
        let (x, y) = self.page_point(x, y);
        let Some(document) = self.document.as_mut() else { return false };
        let details = {
            let document: &BaseDocument = document.as_ref();
            let Some(hit) = document.hit(x, y) else { return false };
            let mut node = document.get_node(hit.node_id);
            let mut found = None;
            while let Some(current) = node {
                let parent = current.parent.and_then(|parent| document.get_node(parent));
                let is_summary = current.element_data().is_some_and(|e| matches!(e.name.local.as_ref(), "summary"));
                let in_details = parent.and_then(|p| p.element_data()).is_some_and(|e| matches!(e.name.local.as_ref(), "details"));
                if is_summary && in_details {
                    found = current.parent;
                    break;
                }
                node = parent;
            }
            found
        };
        let Some(details) = details else { return false };
        document.as_mut().toggle_details_open(details);
        self.fit = paint::fit(document.as_mut(), self.width, self.scale);
        true
    }

    fn selected_text(&self) -> String {
        let text = self.document.as_ref().map(|document| text::selected_text(document.as_ref())).unwrap_or_default();
        truncate(text, MAX_SELECTION_BYTES)
    }
}

fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}
