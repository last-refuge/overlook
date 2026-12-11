use super::{MailWindow, MESSAGE_KEY};
use crate::assets::icon;
use crate::browser_body::{Overflow, Shrunk};
use gpui_kit::base::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::*;
use overlook_core::MessageId;

pub(crate) const ARROW_STEP: Pixels = px(40.);

pub(crate) fn sideways_step(key: &str) -> Option<Pixels> {
    match key {
        "left" => Some(-ARROW_STEP),
        "right" => Some(ARROW_STEP),
        _ => None,
    }
}

pub(super) fn shrunk_badge(message_id: &MessageId, shrunk: Shrunk, muted: Hsla) -> impl IntoElement {
    let Shrunk { percent, overflow } = shrunk;
    h_flex()
        .id(SharedString::from(format!("shrunk-{message_id}")))
        .items_center()
        .gap(px(3.))
        .mr(px(6.))
        .text_size(crate::ui::ui_px(12.))
        .text_color(muted)
        .child(icon("shrink").size(px(12.)).text_color(muted))
        .child(format!("{percent}%"))
        .tooltip(move |window, cx| {
            let tip = match overflow {
                Overflow::Fits => format!("Shrunk to {percent}% to fit the reading pane"),
                Overflow::Scrolls => format!("Shrunk to {percent}%. Scroll sideways to see the rest"),
                Overflow::ScrollsAtSmallest => format!("Shrunk to {percent}%, the smallest size. Scroll sideways to see the rest"),
            };
            gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
        })
}

impl MailWindow {
    pub(crate) fn scroll_bodies_sideways(&self, step: Pixels, cx: &mut Context<Self>) -> bool {
        let bodies: Vec<_> = self
            .browser_bodies
            .borrow()
            .iter()
            .filter(|(key, _)| key.starts_with(MESSAGE_KEY))
            .map(|(_, (_, _, body))| body.clone())
            .collect();
        let mut moved = false;
        for body in bodies {
            moved |= body.update(cx, |body, cx| body.scroll_sideways(step, cx));
        }
        moved
    }
}
