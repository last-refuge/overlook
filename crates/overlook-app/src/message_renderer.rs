use std::sync::atomic::{AtomicBool, Ordering};

use overlook_core::MessageRenderer;

use crate::blitz_engine::BlitzHandle;
use crate::browser_engine::{BrowserEvent, BrowserHandle, TileKey};

static BLITZ: AtomicBool = AtomicBool::new(false);

pub fn set(renderer: MessageRenderer) {
    BLITZ.store(renderer == MessageRenderer::Blitz, Ordering::Release);
}

pub fn current() -> MessageRenderer {
    if BLITZ.load(Ordering::Acquire) {
        MessageRenderer::Blitz
    } else {
        MessageRenderer::Chromium
    }
}

#[derive(Clone)]
pub enum DocumentHandle {
    Chromium(BrowserHandle),
    Blitz(BlitzHandle),
}

impl DocumentHandle {
    pub fn new_sized(html: String, allow_remote: bool, dark_paper: Option<u32>, size: Option<(u32, f64)>) -> Self {
        match current() {
            MessageRenderer::Chromium => Self::Chromium(BrowserHandle::new_sized(html, allow_remote, dark_paper, size)),
            MessageRenderer::Blitz => Self::Blitz(BlitzHandle::new_sized(html, allow_remote, size)),
        }
    }

    pub fn new_sized_background(html: String, allow_remote: bool, dark_paper: Option<u32>, size: Option<(u32, f64)>) -> Self {
        match current() {
            MessageRenderer::Chromium => {
                Self::Chromium(BrowserHandle::new_sized_background(html, allow_remote, dark_paper, size))
            }
            MessageRenderer::Blitz => Self::Blitz(BlitzHandle::new_sized(html, allow_remote, size)),
        }
    }

    pub fn renderer(&self) -> MessageRenderer {
        match self {
            Self::Chromium(_) => MessageRenderer::Chromium,
            Self::Blitz(_) => MessageRenderer::Blitz,
        }
    }

    pub fn resize(&self, width: u32, max_height: u32, scale: f64) {
        match self {
            Self::Chromium(h) => h.resize(width, max_height, scale),
            Self::Blitz(h) => h.resize(width, max_height, scale),
        }
    }

    pub fn enable_remote(&self) {
        match self {
            Self::Chromium(h) => h.enable_remote(),
            Self::Blitz(h) => h.enable_remote(),
        }
    }

    pub fn forget_tile(&self, key: TileKey, revision: u64) {
        match self {
            Self::Chromium(h) => h.forget_tile(key, revision),
            Self::Blitz(h) => h.forget_tile(key, revision),
        }
    }

    pub fn visible_columns(&self, left: u32, right: u32) {
        match self {
            Self::Chromium(h) => h.visible_columns(left, right),
            Self::Blitz(h) => h.visible_columns(left, right),
        }
    }

    pub fn visible_range(&self, top: u32, bottom: u32) {
        match self {
            Self::Chromium(h) => h.visible_range(top, bottom),
            Self::Blitz(h) => h.visible_range(top, bottom),
        }
    }

    pub fn mouse(&self, kind: &str, x: f64, y: f64, button: &str, buttons: u32, click_count: u32) {
        match self {
            Self::Chromium(h) => h.mouse(kind, x, y, button, buttons, click_count),
            Self::Blitz(h) => h.mouse(kind, x, y, button, buttons, click_count),
        }
    }

    pub fn key(&self, kind: &str, key: &str, code: &str, modifiers: u32, text: Option<&str>) {
        if let Self::Chromium(h) = self {
            h.key(kind, key, code, modifiers, text);
        }
    }

    pub fn copy_selection(&self) {
        match self {
            Self::Chromium(h) => h.copy_selection(),
            Self::Blitz(h) => h.copy_selection(),
        }
    }

    pub fn select_all(&self) {
        match self {
            Self::Chromium(h) => h.select_all(),
            Self::Blitz(h) => h.select_all(),
        }
    }

    pub fn context_menu(&self, x: f64, y: f64, request_id: u64) {
        match self {
            Self::Chromium(h) => h.context_menu(x, y, request_id),
            Self::Blitz(h) => h.context_menu(x, y, request_id),
        }
    }

    pub fn on_event(&self, wake: impl Fn() + Send + Sync + 'static) {
        match self {
            Self::Chromium(h) => h.on_event(wake),
            Self::Blitz(h) => h.on_event(wake),
        }
    }

    pub fn drain_events(&self) -> Vec<BrowserEvent> {
        match self {
            Self::Chromium(h) => h.drain_events(),
            Self::Blitz(h) => h.drain_events(),
        }
    }
}
