use std::{
    io::Cursor,
    thread,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{Rgba, RgbaImage};

use super::BlitzHandle;
use crate::browser_engine::BrowserEvent;

const WIDTH: u32 = 400;
const TIMEOUT: Duration = Duration::from_secs(20);

fn page(body: &str) -> String {
    overlook_core::browser::prepare_document(body).html
}

fn start(body: &str) -> BlitzHandle {
    let handle = BlitzHandle::new_sized(page(body), false, Some((WIDTH, 1.0)));
    handle.visible_range(0, 900);
    handle
}

fn wait_for(handle: &BlitzHandle, mut done: impl FnMut(&BrowserEvent) -> bool) -> Vec<BrowserEvent> {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    loop {
        for event in handle.drain_events() {
            let finished = done(&event);
            seen.push(event);
            if finished {
                return seen;
            }
        }
        assert!(Instant::now() < deadline, "timed out; events so far: {}", seen.len());
        thread::sleep(Duration::from_millis(10));
    }
}

fn first_tile(handle: &BlitzHandle) -> (RgbaImage, Vec<BrowserEvent>) {
    let events = wait_for(handle, |e| matches!(e, BrowserEvent::Tile { top: 0, .. }));
    let Some(BrowserEvent::Tile { png, width, height, .. }) = events.last() else { unreachable!() };
    assert_eq!(*width, WIDTH);
    let image = image::load_from_memory(png).expect("tile is a PNG").to_rgba8();
    assert_eq!((image.width(), image.height()), (WIDTH, *height));
    (image, events)
}

fn red_png() -> String {
    let image = RgbaImage::from_pixel(20, 20, Rgba([255, 0, 0, 255]));
    let mut png = Vec::new();
    image.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).expect("encode test PNG");
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

#[test]
fn lays_out_and_renders_the_first_tile() {
    let handle = start("<p style='color:#000'>Quarterly notes for the team</p>");
    let (image, events) = first_tile(&handle);
    let layout = events.iter().find_map(|e| match e {
        BrowserEvent::Layout { width, height, .. } => Some((*width, *height)),
        _ => None,
    });
    let (width, height) = layout.expect("layout before tiles");
    assert_eq!(width, WIDTH);
    assert!(height > 0 && height < 900, "height {height}");
    assert!(image.pixels().any(|p| p.0[0] < 128), "text was painted");
}

#[test]
fn inline_data_images_render_and_remote_ones_do_not_load() {
    let body = format!(
        "<img src='{}' width='20' height='20' style='display:block'><img src='https://example.invalid/pixel.png' width='20' height='20'>",
        red_png()
    );
    let handle = start(&body);
    let (image, _) = first_tile(&handle);
    let pixel = image.get_pixel(10, 10).0;
    assert!(pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60, "inline image pixel {pixel:?}");
}

#[test]
fn clicking_a_link_emits_only_safe_urls() {
    let body = "<a href='https://example.com/report' style='display:block;height:40px'>Report</a>\
                <a href='javascript:alert(1)' style='display:block;height:40px'>Bad</a>";
    let handle = start(body);
    first_tile(&handle);
    handle.mouse("mousePressed", 10.0, 60.0, "left", 1, 1);
    handle.mouse("mouseReleased", 10.0, 60.0, "left", 0, 1);
    handle.mouse("mousePressed", 10.0, 10.0, "left", 1, 1);
    handle.mouse("mouseReleased", 10.0, 10.0, "left", 0, 1);
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Link(_)));
    let links: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BrowserEvent::Link(url) => Some(url.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(links, ["https://example.com/report"]);
}

#[test]
fn select_all_copies_rendered_lines_without_styles_or_hidden_text() {
    let handle = start(
        "<style>p{color:#123456}</style><div style='display:none'>Preheader</div><p>First line</p>\n   <p>Second line</p>",
    );
    first_tile(&handle);
    handle.select_all();
    handle.copy_selection();
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Selection(_)));
    let Some(BrowserEvent::Selection(text)) = events.last() else { unreachable!() };
    assert_eq!(text, "First line\nSecond line");
}

fn layout_height(events: &[BrowserEvent]) -> u32 {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            BrowserEvent::Layout { height, .. } => Some(*height),
            _ => None,
        })
        .expect("a layout event")
}

#[test]
fn resizing_rewraps_text_in_place() {
    let handle = start(&"<p>Words that wrap when the column narrows.</p>".repeat(20));
    let wide = layout_height(&wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { .. })));
    handle.resize(150, 900, 1.0);
    let narrow = layout_height(&wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { width: 150, .. })));
    assert!(narrow > wide, "wide {wide}, narrow {narrow}");
}

#[test]
fn overflowing_content_counts_toward_the_document_height() {
    let handle = start("<div style='height:200px'><div style='height:800px;background:#0000ff'></div></div>");
    let height = layout_height(&wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { .. })));
    assert!(height >= 800, "height {height}");
}

#[test]
fn deeply_nested_mail_renders_without_crashing() {
    let depth = 5_000;
    let body = format!("{}deep{}", "<div>".repeat(depth), "</div>".repeat(depth));
    let handle = start(&body);
    first_tile(&handle);
}

#[test]
fn dragging_selects_text_and_context_menu_reports_it() {
    let handle = start("<p style='margin:0;font-size:20px'>Drag across these words</p>");
    first_tile(&handle);
    handle.mouse("mousePressed", 2.0, 10.0, "left", 1, 1);
    handle.mouse("mouseMoved", 150.0, 10.0, "none", 1, 0);
    handle.mouse("mouseReleased", 150.0, 10.0, "left", 0, 1);
    handle.copy_selection();
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Selection(_)));
    let Some(BrowserEvent::Selection(text)) = events.last() else { unreachable!() };
    assert!(text.starts_with("Drag"), "{text:?}");
    handle.context_menu(10.0, 10.0, 7);
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::ContextMenu { .. }));
    let Some(BrowserEvent::ContextMenu { request_id, has_selection, has_content, link_url }) = events.last() else {
        unreachable!()
    };
    assert_eq!((*request_id, *has_selection, *has_content, link_url.as_deref()), (7, true, true, None));
}

fn latest_revision(events: &[BrowserEvent]) -> u64 {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            BrowserEvent::TileInvalidate { revision } => Some(*revision),
            _ => None,
        })
        .expect("a tile invalidation")
}

#[test]
fn enabling_remote_content_starts_a_new_revision() {
    let handle = start("<p>Consent changes</p>");
    let (_, events) = first_tile(&handle);
    let before = latest_revision(&events);
    handle.enable_remote();
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Tile { top: 0, .. }));
    assert!(latest_revision(&events) > before);
}

#[test]
fn every_resize_answers_even_when_the_clamped_size_is_unchanged() {
    let handle = start("<p>Scale clamps at two</p>");
    handle.resize(WIDTH, 900, 2.5);
    wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { .. }));
    handle.resize(WIDTH, 900, 3.0);
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { .. }));
    assert!(events.iter().any(|e| matches!(e, BrowserEvent::TileInvalidate { .. })));
}

#[derive(Default)]
struct Deferred(std::sync::Mutex<Vec<(String, Box<dyn blitz_traits::net::NetHandler>)>>);

impl blitz_traits::net::NetProvider for Deferred {
    fn fetch(&self, _doc_id: usize, request: blitz_traits::net::Request, handler: Box<dyn blitz_traits::net::NetHandler>) {
        self.0.lock().expect("deferred lock").push((request.url.to_string(), handler));
    }
}

#[test]
fn a_late_image_grows_the_document() {
    use blitz_traits::shell::{ColorScheme, Viewport};
    use std::sync::Arc;

    let deferred = Arc::new(Deferred::default());
    let html = page(
        "<table width='100%'><tr><td><p>Header</p><img src='https://example.com/chart.png'></td></tr></table><p>Footer</p>",
    );
    let mut document = blitz_html::HtmlDocument::from_html(
        &html,
        blitz_dom::DocumentConfig {
            net_provider: Some(deferred.clone()),
            viewport: Some(Viewport::new(WIDTH, 900, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    let before = super::paint::fit(document.as_mut(), WIDTH, 1.0).height;
    let image = RgbaImage::from_pixel(100, 300, Rgba([0, 128, 0, 255]));
    let mut png = Vec::new();
    image.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).expect("encode test PNG");
    for (url, handler) in deferred.0.lock().expect("deferred lock").drain(..) {
        handler.bytes(url, blitz_traits::net::Bytes::from(png.clone()));
    }
    let after = super::paint::fit(document.as_mut(), WIDTH, 1.0).height;
    assert!(after >= before + 250, "before {before}, after {after}");
}

#[test]
fn lower_tiles_show_the_content_below_the_first_tile() {
    let handle = start("<div style='height:600px'></div><div style='height:100px;background:#ff0000'></div>");
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Tile { top: 512, .. }));
    let Some(BrowserEvent::Tile { png, .. }) = events.last() else { unreachable!() };
    let tile = image::load_from_memory(png).expect("tile is a PNG").to_rgba8();
    let red = tile.get_pixel(10, 150).0;
    assert!(red[0] > 200 && red[1] < 60 && red[2] < 60, "pixel at document y=662: {red:?}");
    let blank = tile.get_pixel(10, 10).0;
    assert!(blank[1] > 200, "pixel at document y=522 should be page background: {blank:?}");
}

#[test]
fn wide_mail_zooms_out_and_scrolls_sideways_past_the_minimum() {
    let handle = start("<table width='800' style='width:800px'><tr><td>Wide newsletter column</td></tr></table>");
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Tile { top: 0, left: 0, .. }));
    let (zoom, document_width) = events
        .iter()
        .rev()
        .find_map(|e| match e {
            BrowserEvent::Layout { zoom, document_width, .. } => Some((*zoom, *document_width)),
            _ => None,
        })
        .expect("a layout event");
    assert_eq!(zoom, crate::browser_engine::MIN_ZOOM);
    assert!(document_width > WIDTH, "document width {document_width}");
    let Some(BrowserEvent::Tile { width, view_width, .. }) = events.last() else { unreachable!() };
    assert_eq!((*width, *view_width), (document_width, WIDTH));
}

#[test]
fn narrow_mail_keeps_full_size() {
    let handle = start("<p>Short note</p>");
    let events = wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { .. }));
    let Some(BrowserEvent::Layout { zoom, document_width, .. }) = events.last() else { unreachable!() };
    assert_eq!((*zoom, *document_width), (1.0, WIDTH));
}

#[test]
fn clicking_a_summary_opens_message_history() {
    let handle = start("<details><summary style='display:block;height:30px'>Message history</summary><p style='height:400px'>Earlier reply</p></details>");
    let (_, events) = first_tile(&handle);
    let closed = layout_height(&events);
    handle.mouse("mousePressed", 10.0, 10.0, "left", 1, 1);
    handle.mouse("mouseReleased", 10.0, 10.0, "left", 0, 1);
    let opened = layout_height(&wait_for(&handle, |e| matches!(e, BrowserEvent::Layout { height, .. } if *height > closed)));
    assert!(opened >= closed + 400, "closed {closed}, opened {opened}");
}
