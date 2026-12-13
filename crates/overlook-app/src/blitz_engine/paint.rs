use std::io::Cursor;

use anyrender::{render_to_buffer, AntiAliasing, PaintScene as _};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{util::Color, BaseDocument, Point};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::{kurbo::Rect, Fill};

use crate::browser_engine::{TileKey, MAX_DOCUMENT_HEIGHT, MAX_DOCUMENT_WIDTH, MIN_ZOOM, OVERFLOW_SLACK};

const LAYOUT_VIEWPORT_HEIGHT: u32 = 900;
const ZOOM_STEP: f32 = 1000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Fit {
    pub(super) zoom: f32,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) fn viewport(view_width: u32, scale: f64, zoom: f32) -> Viewport {
    Viewport::new(
        device_px(view_width, scale),
        device_px(LAYOUT_VIEWPORT_HEIGHT, scale),
        (scale * f64::from(zoom)) as f32,
        ColorScheme::Light,
    )
}

pub(super) fn fit(document: &mut BaseDocument, view_width: u32, scale: f64) -> Fit {
    let view = view_width as f32;
    let natural = lay_out(document, view_width, scale, 1.0);
    if natural.right <= view + OVERFLOW_SLACK as f32 {
        return finish(1.0, view, natural.bottom, view_width);
    }
    let zoom = ((view / natural.right).max(MIN_ZOOM) * ZOOM_STEP).floor() / ZOOM_STEP;
    let zoomed = lay_out(document, view_width, scale, zoom);
    let after = zoomed.right * zoom;
    if after - view.max(natural.right * zoom) > (natural.right - view) / 2.0 {
        let natural = lay_out(document, view_width, scale, 1.0);
        return finish(1.0, natural.right, natural.bottom, view_width);
    }
    let width = if after > view + OVERFLOW_SLACK as f32 { after } else { view };
    finish(zoom, width, zoomed.bottom * zoom, view_width)
}

fn finish(zoom: f32, width: f32, height: f32, view_width: u32) -> Fit {
    Fit {
        zoom,
        width: (width.ceil() as u32).clamp(view_width, MAX_DOCUMENT_WIDTH),
        height: (height.ceil() as u32).clamp(1, MAX_DOCUMENT_HEIGHT),
    }
}

#[derive(Debug, Clone, Copy)]
struct Extent {
    right: f32,
    bottom: f32,
}

fn lay_out(document: &mut BaseDocument, view_width: u32, scale: f64, zoom: f32) -> Extent {
    document.set_viewport(viewport(view_width, scale, zoom));
    document.resolve_at_frame_time();
    extent(document)
}

fn extent(document: &BaseDocument) -> Extent {
    let root = document.root_element();
    let mut right = root.final_layout().size.width;
    let mut bottom = root.final_layout().size.height;
    let mut stack = vec![(root.id, 0f32, 0f32)];
    while let Some((id, parent_left, parent_top)) = stack.pop() {
        let Some(node) = document.get_node(id) else { continue };
        let layout = node.final_layout();
        let left = parent_left + layout.location.x;
        let top = parent_top + layout.location.y;
        right = right.max(left + layout.size.width);
        bottom = bottom.max(top + layout.size.height);
        let page_box = node.element_data().is_some_and(|e| matches!(e.name.local.as_ref(), "html" | "body"));
        if node.is_scroll_container() && !page_box {
            continue;
        }
        match node.layout_children.borrow().as_ref() {
            Some(children) => stack.extend(children.iter().map(|child| (*child, left, top))),
            None => stack.extend(node.children.iter().map(|child| (*child, left, top))),
        }
    }
    Extent { right, bottom }
}

pub(super) fn device_px(css: u32, scale: f64) -> u32 {
    (f64::from(css) * scale).round().max(1.0) as u32
}

pub(super) fn render_tile(
    document: &mut BaseDocument,
    key: TileKey,
    size: (u32, u32),
    scale: f64,
    zoom: f32,
) -> Option<Vec<u8>> {
    let pixel_width = device_px(size.0, scale);
    let pixel_height = device_px(size.1, scale);
    let zoom = f64::from(zoom);
    document.set_viewport_scroll(Point { x: f64::from(key.left) / zoom, y: f64::from(key.top) / zoom });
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
            paint_scene(scene, document, scale * zoom, pixel_width, pixel_height, 0, 0);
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
