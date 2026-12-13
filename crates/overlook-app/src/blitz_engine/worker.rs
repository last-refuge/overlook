use std::{
    collections::VecDeque,
    io::Cursor,
    panic::{self, AssertUnwindSafe},
    sync::{
        mpsc::{Receiver, Sender},
        Arc, Weak,
    },
};

use anyrender::{render_to_buffer, AntiAliasing, PaintScene as _};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{util::Color, BaseDocument, DocumentConfig, NodeId, Point};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::{kurbo::Rect, Fill};

use super::{resources::MailResources, text, Command, MouseKind, Outbox};
use crate::browser_engine::{safe_link, BrowserEvent, MAX_HTML};

const TILE: u32 = 512;
const TILE_CACHE: usize = 12;
const LAYOUT_VIEWPORT_HEIGHT: u32 = 900;
const MAX_DOCUMENT_HEIGHT: u32 = 100_000;
const MAX_WIDTH: u32 = 2048;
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
    height: u32,
    revision: u64,
    visible: (u32, u32),
    sent: VecDeque<u32>,
    pending: VecDeque<u32>,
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
        height: 0,
        revision: 0,
        visible: (0, 0),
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
            Command::ForgetTile { top, revision } => {
                if revision == self.revision {
                    self.sent.retain(|t| *t != top);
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
        let width = width.clamp(1, MAX_WIDTH);
        let scale = if scale.is_finite() { scale.clamp(0.5, 2.0) } else { 1.0 };
        let changed = (width, scale) != (self.width, self.scale);
        self.width = width;
        self.scale = scale;
        match self.document.as_mut() {
            None => self.build_document(outbox),
            Some(document) if changed => {
                document.as_mut().set_viewport(viewport(width, scale));
                self.height = relayout_after_resources(document.as_mut());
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
                viewport: Some(viewport(self.width, self.scale)),
                ..Default::default()
            },
        );
        self.height = relayout_after_resources(document.as_mut());
        self.document = Some(document);
        self.drag = None;
        self.invalidate(outbox);
    }

    fn apply_loaded_resources(&mut self, outbox: &Outbox) {
        if !std::mem::take(&mut self.resources_loaded) {
            return;
        }
        let Some(document) = self.document.as_mut() else { return };
        self.height = relayout_after_resources(document.as_mut());
        self.invalidate(outbox);
    }

    fn invalidate(&mut self, outbox: &Outbox) {
        self.revision = self.revision.wrapping_add(1);
        self.sent.clear();
        outbox.emit(BrowserEvent::TileInvalidate { revision: self.revision });
        outbox.emit(BrowserEvent::Layout { width: self.width, height: self.height });
        self.schedule_tiles();
    }

    fn schedule_tiles(&mut self) {
        self.pending.clear();
        let (top, bottom) = self.visible;
        let end = bottom.saturating_add(TILE).min(self.height);
        let start = top.saturating_sub(TILE) / TILE * TILE;
        let mut wanted: Vec<u32> = (start..end).step_by(TILE as usize).collect();
        wanted.sort_by_key(|t| if *t + TILE > top && *t < bottom { 0 } else { 1 });
        for tile in wanted {
            if let Some(i) = self.sent.iter().position(|sent| *sent == tile) {
                self.sent.remove(i);
                self.sent.push_back(tile);
            } else {
                self.pending.push_back(tile);
            }
        }
    }

    fn render_next_tile(&mut self, outbox: &Outbox) -> bool {
        let Some(top) = self.pending.pop_front() else { return false };
        let Some(document) = self.document.as_mut() else { return false };
        let height = TILE.min(self.height.saturating_sub(top));
        if height == 0 {
            return true;
        }
        let png = render_tile(document.as_mut(), self.width, self.scale, top, height);
        match png {
            Some(png) => {
                self.sent.push_back(top);
                if self.sent.len() > TILE_CACHE {
                    self.sent.pop_front();
                }
                outbox.emit(BrowserEvent::Tile { png, width: self.width, height, top, revision: self.revision });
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
                }
            }
            _ => {}
        }
    }

    fn clear_selection(&mut self) -> bool {
        let Some(document) = self.document.as_mut() else { return false };
        let had = !text::selected_text(document.as_ref()).is_empty();
        document.as_mut().clear_text_selection();
        had
    }

    fn text_position(&self, x: f64, y: f64) -> Option<(NodeId, usize)> {
        self.document.as_ref()?.as_ref().find_text_position(x as f32, y as f32)
    }

    fn link_at(&self, x: f64, y: f64) -> Option<String> {
        let document = self.document.as_ref()?.as_ref();
        let hit = document.hit(x as f32, y as f32)?;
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

    fn selected_text(&self) -> String {
        let text = self.document.as_ref().map(|document| text::selected_text(document.as_ref())).unwrap_or_default();
        truncate(text, MAX_SELECTION_BYTES)
    }
}

fn viewport(width: u32, scale: f64) -> Viewport {
    Viewport::new(device_px(width, scale), device_px(LAYOUT_VIEWPORT_HEIGHT, scale), scale as f32, ColorScheme::Light)
}

pub(super) fn relayout_after_resources(document: &mut BaseDocument) -> u32 {
    document.resolve_at_frame_time();
    document_height(document)
}

fn document_height(document: &BaseDocument) -> u32 {
    let height = document.root_element().final_layout().size.height.max(content_bottom(document));
    (height.ceil() as u32).clamp(1, MAX_DOCUMENT_HEIGHT)
}

fn content_bottom(document: &BaseDocument) -> f32 {
    let mut bottom = 0f32;
    let mut stack = vec![(document.root_element().id, 0f32)];
    while let Some((id, parent_top)) = stack.pop() {
        let Some(node) = document.get_node(id) else { continue };
        let layout = node.final_layout();
        let top = parent_top + layout.location.y;
        bottom = bottom.max(top + layout.size.height);
        let page_box = node.element_data().is_some_and(|e| matches!(e.name.local.as_ref(), "html" | "body"));
        if node.is_scroll_container() && !page_box {
            continue;
        }
        match node.layout_children.borrow().as_ref() {
            Some(children) => stack.extend(children.iter().map(|child| (*child, top))),
            None => stack.extend(node.children.iter().map(|child| (*child, top))),
        }
    }
    bottom
}

fn device_px(css: u32, scale: f64) -> u32 {
    (f64::from(css) * scale).round().max(1.0) as u32
}

fn render_tile(document: &mut BaseDocument, width: u32, scale: f64, top: u32, height: u32) -> Option<Vec<u8>> {
    let pixel_width = device_px(width, scale);
    let pixel_height = device_px(height, scale);
    document.set_viewport_scroll(Point { x: 0.0, y: f64::from(top) });
    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| {
            scene.fill(
                Fill::NonZero,
                Default::default(),
                Color::WHITE,
                Default::default(),
                &Rect::new(0.0, 0.0, f64::from(pixel_width), f64::from(pixel_height)),
                AntiAliasing::Enabled,
            );
            paint_scene(scene, document, scale, pixel_width, pixel_height, 0, 0);
        },
        pixel_width,
        pixel_height,
    );
    document.set_viewport_scroll(Point::ZERO);
    let image = image::RgbaImage::from_raw(pixel_width, pixel_height, buffer)?;
    let mut png = Vec::new();
    image.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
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
