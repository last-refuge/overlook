//! Reading pane: conversation header, collapsed history, expanded message, attachments.

use super::widgets::*;
use super::MailWindow;
use crate::assets::{color_icon, icon, ColorIcon as C};
use crate::theme::{ActivePalette, EmailBodyAppearance};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::base::InteractiveElementExt as _;
use gpui_kit::component::{Disableable, Sizable, StyledExt};
use gpui_kit::prelude::*;
use gpui_kit::*;
use gpui_kit::base::{h_flex, v_flex};
use overlook_core::sanitize::text_to_html;
use overlook_core::time::format_full;
use overlook_core::*;

mod wide_mail;
pub(crate) use wide_mail::{sideways_step, ARROW_STEP};

const MESSAGE_KEY: &str = "message-";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PreparedDocKey {
    pub content_rev: u64,
    pub allow_remote: bool,
    pub appearance: EmailBodyAppearance,
    pub fonts: FontPrefs,
    pub inline_rev: u64,
}

pub(crate) struct PreparedDoc {
    pub key: PreparedDocKey,
    pub html: String,
    pub remote_resources: usize,
    pub placeholder: Option<SharedString>,
}

/// Cached prepared HTML produced by background pre-rendering, keyed by message id and
/// content/appearance/font fingerprint so opening a pre-rendered email hits on frame 0.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PrerenderedDocKey {
    pub message_id: MessageId,
    pub html_len: usize,
    pub inline_count: usize,
    pub appearance: EmailBodyAppearance,
    pub fonts: FontPrefs,
}

pub(crate) struct PrerenderedDoc {
    pub key: PrerenderedDocKey,
    pub html: String,
    pub remote_resources: usize,
    pub placeholder: Option<SharedString>,
}

pub(super) struct OutboxPreview {
    pub draft_id: DraftId,
    pub updated_at: i64,
    pub font: Option<overlook_core::prefs::OutgoingFont>,
    pub allow_remote_pref: bool,
    pub source: Option<Message>,
    pub html: String,
    pub allow_remote: bool,
    pub revision: u64,
}

impl MailWindow {
    pub(super) fn prepare_thread_history(&mut self, cx: &mut Context<Self>) {
        use overlook_core::thread_history::{HistoryBody, HistoryMessage, MAX_MESSAGES, MAX_THREAD_BYTES};
        self.thread_history_task = None;
        if !self.thread_history.is_empty() {
            self.thread_history.clear();
            self.thread_history_revision = self.thread_history_revision.wrapping_add(1);
        }
        self.thread_history_pending = false;
        let generation = self.thread_history_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let token = self.thread_history_generation.clone();
        let mut bytes = 0;
        let mut input = Vec::new();
        for message in self.thread.iter().rev().take(MAX_MESSAGES) {
            let size = message.body.html.as_ref().or(message.body.text.as_ref()).map_or(0, String::len);
            if size > overlook_core::browser::MAX_SOURCE_BYTES || bytes + size > MAX_THREAD_BYTES { continue; }
            let body = if let Some(html) = &message.body.html { HistoryBody::Html(html.clone()) }
                else if let Some(text) = &message.body.text { HistoryBody::Text(text.clone()) }
                else { continue };
            bytes += size;
            input.push(HistoryMessage { id: message.id.clone(), subject: message.subject.clone(), body });
        }
        input.reverse();
        if input.len() < 2 { return; }
        self.thread_history_pending = true;
        self.thread_history_task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move {
                overlook_core::thread_history::prepare(&input, || token.load(std::sync::atomic::Ordering::Relaxed) == generation)
            }).await;
            this.update(cx, |this, cx| {
                if this.thread_history_generation.load(std::sync::atomic::Ordering::Relaxed) == generation {
                    this.thread_history = result;
                    this.thread_history_revision = this.thread_history_revision.wrapping_add(1);
                    this.thread_history_pending = false;
                    cx.notify();
                }
            }).ok();
        }));
    }

    pub(super) fn prune_browser_bodies(&self) {
        let mut active = std::collections::HashSet::new();
        let reserved = self.composer.as_ref().map_or(0, |c| usize::from(c.preview) + usize::from(c.quote_shown));
        let reading = self.outbox_selected.is_none() && (self.composer.is_none() || self.composer_is_inline());
        // Also releases other windows' reading browsers when another window enables plain text.
        if let Some(summary) = self.active_summary().filter(|_| reading && !self.reading_plain_text()) {
            active.insert(format!("{MESSAGE_KEY}{}", summary.latest_message_id));
            if let Some(source) = self.composer.as_ref().and_then(|c| c.draft.in_reply_to.as_ref()).filter(|id| self.expanded.contains(id)) {
                active.insert(format!("{MESSAGE_KEY}{source}"));
            }
            for message in self.thread.iter().rev().filter(|m| self.expanded.contains(&m.id)) {
                if active.len() >= 4 - reserved { break; }
                active.insert(format!("{MESSAGE_KEY}{}", message.id));
            }
        }
        *self.live_browser_messages.borrow_mut() = active.clone();
        if let Some(c) = &self.composer {
            if c.preview { active.insert(format!("preview-{}", c.draft.id)); }
            if c.quote_shown { active.insert(format!("quote-{}", c.draft.id)); }
        }
        if let Some(id) = &self.outbox_selected { active.insert(format!("outbox-{id}")); }
        self.browser_bodies.borrow_mut().retain(|key, _| active.contains(key));
        self.prepared_docs.borrow_mut().retain(|key, _| active.contains(key));
        self.preparing_docs.borrow_mut().retain(|key, _| active.contains(key));
    }

    /// Browser layout starts from stored original HTML, not the lossy native
    /// presentation projection. Sanitized documents are prepared off the UI thread
    /// and cached in memory keyed by cheap metadata so `render()` never hashes,
    /// clones, sanitizes, or reads inline images synchronously.
    pub(super) fn browser_message_body(
        &self,
        key: String,
        content_rev: u64,
        source_fn: impl FnOnce() -> String,
        original: Option<&Message>,
        allow_remote: bool,
        cx: &mut Context<Self>,
    ) -> (AnyElement, usize) {
        let reading = key.starts_with(MESSAGE_KEY);
        let appearance = cx.palette().email_body_appearance(reading && self.prefs.dark_message_body_active());
        if reading && !self.live_browser_messages.borrow().contains(&key) {
            return (self.message_text_fallback(original, &key, appearance, cx), 0);
        }
        let mut fonts = self.prefs.fonts.clone();
        // Compose and Outbox previews represent authored outgoing mail, not received messages:
        // do not let the reading override replace the compose font and size.
        if key.starts_with("preview-") || key.starts_with("outbox-") {
            fonts.override_email_fonts = false;
        }
        let inline_rev = if original.is_some() { self.inline_images_revision } else { 0 };
        let doc_key = PreparedDocKey {
            content_rev,
            allow_remote,
            appearance,
            fonts: fonts.clone(),
            inline_rev,
        };
        {
            let mut cache = self.browser_bodies.borrow_mut();
            if let Some((old, count, view)) = cache.get_mut(&key) {
                if *old == doc_key {
                    return (email_paper(view.clone(), appearance, cx).into_any_element(), *count);
                }
                // Enabling remote content on an already-prepared document does not change the
                // sanitized HTML: flip consent directly on the running Chromium on this frame
                // with zero HTML re-sanitization, zero process restart, and zero blank flash.
                if !old.allow_remote
                    && allow_remote
                    && old.content_rev == doc_key.content_rev
                    && old.appearance == doc_key.appearance
                    && old.fonts == doc_key.fonts
                    && old.inline_rev == doc_key.inline_rev
                {
                    old.allow_remote = true;
                    let view = view.clone();
                    let count = *count;
                    drop(cache);
                    view.update(cx, |body, cx| body.set_allow_remote(true, cx));
                    return (email_paper(view, appearance, cx).into_any_element(), count);
                }
            }
        }
        // Check if background preparation already produced this exact document, or if
        // `schedule_prerender` already prepared it for an unopened single-message thread.
        let mut ready = self
            .prepared_docs
            .borrow_mut()
            .remove_entry(&key)
            .and_then(|(_, doc)| (doc.key == doc_key).then_some(doc));
        if ready.is_none() && reading {
            if let Some(m) = original.filter(|m| !self.thread_history.contains_key(&m.id)) {
                let pre_key = PrerenderedDocKey {
                    message_id: m.id.clone(),
                    html_len: m.body.html.as_ref().map_or(0, String::len),
                    inline_count: m
                        .attachments
                        .iter()
                        .filter(|a| a.is_inline_image() && a.local_path.is_some())
                        .count(),
                    appearance,
                    fonts: fonts.clone(),
                };
                let mut pre_cache = self.prerendered_docs.borrow_mut();
                if let Some(pos) = pre_cache.iter().position(|d| d.key == pre_key) {
                    let hit = pre_cache.remove(pos).unwrap();
                    ready = Some(PreparedDoc {
                        key: doc_key.clone(),
                        html: hit.html.clone(),
                        remote_resources: hit.remote_resources,
                        placeholder: hit.placeholder.clone(),
                    });
                    pre_cache.push_back(hit);
                }
            }
        }
        if let Some(doc) = ready {
            let mut cache = self.browser_bodies.borrow_mut();
            if let Some((old, count, view)) = cache.get_mut(&key) {
                *count = doc.remote_resources;
                *old = doc_key;
                view.update(cx, |body, cx| body.set_document(doc.html, allow_remote, appearance.dark_paper(), cx));
                return (email_paper(view.clone(), appearance, cx).into_any_element(), *count);
            }
            if cache.len() >= 4 {
                return (self.message_text_fallback(original, &key, appearance, cx), 0);
            }
            let native_scroll = if reading || key.starts_with("outbox-") {
                Some(self.reader_scroll.clone())
            } else if key.starts_with("preview-") {
                if self.composer_is_inline() {
                    self.composer.as_ref().map(|c| c.preview_scroll.clone())
                } else {
                    self.composer.as_ref().map(|c| c.scroll.clone())
                }
            } else if key.starts_with("quote-") {
                if self.composer_is_inline() {
                    Some(self.reader_scroll.clone())
                } else {
                    self.composer.as_ref().map(|c| c.scroll.clone())
                }
            } else {
                None
            };
            let count = doc.remote_resources;
            let html = doc.html;
            let placeholder = doc.placeholder;
            let view = cx.new(|cx| {
                let mut body = if reading {
                    crate::browser_body::BrowserBody::new_sized(html, allow_remote, appearance.dark_paper(), crate::browser_body::reader_size(), placeholder, cx)
                } else {
                    crate::browser_body::BrowserBody::new(html, allow_remote, appearance.dark_paper(), cx)
                };
                if let Some(scroll) = native_scroll { body.attach_native_scroll(scroll); }
                body
            });
            if reading {
                cx.subscribe(&view, |_, _, _: &crate::browser_body::FitChanged, cx| cx.notify()).detach();
            }
            cache.insert(key, (doc_key, count, view.clone()));
            return (email_paper(view, appearance, cx).into_any_element(), count);
        }

        // Not prepared yet: kick off background preparation (deduped by doc_key).
        let already_preparing = self.preparing_docs.borrow().get(&key) == Some(&doc_key);
        if !already_preparing {
            self.preparing_docs.borrow_mut().insert(key.clone(), doc_key.clone());
            let source = source_fn();
            let mut inline_pairs: Vec<(String, String)> = Vec::new();
            let mut missing_inline: Vec<(String, String, std::path::PathBuf)> = Vec::new();
            if let Some(m) = original {
                for a in m.attachments.iter().filter(|a| a.is_inline_image()) {
                    let Some(cid) = a.content_id.as_deref() else { continue };
                    if let Some(cached) = self.inline_images.get(&a.id) {
                        if let Some(url) = cached {
                            inline_pairs.push((cid.to_owned(), url.clone()));
                        }
                    } else if let Some(path) = a.local_path.as_deref() {
                        missing_inline.push((cid.to_owned(), a.mime_type.clone(), std::path::PathBuf::from(path)));
                    }
                }
            }
            let task_key = key.clone();
            let task_doc_key = doc_key.clone();
            // Prefer the message's existing plain-text part as the loading placeholder so
            // multipart emails skip an extra full HTML5 `html_to_text` parse before Chromium loads.
            let plain_placeholder: Option<SharedString> = reading
                .then(|| {
                    original
                        .and_then(|m| m.body.text.as_deref())
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(|t| SharedString::from(t.to_owned()))
                })
                .flatten();
            cx.spawn(async move |this, cx| {
                let prepared = cx
                    .background_spawn(async move {
                        let mut doc = appearance.prepare_document(&source, &fonts);
                        if !missing_inline.is_empty() && doc.html.contains("cid:") {
                            for (cid, mime_type, path) in missing_inline {
                                if let Some(url) = encode_inline_image_file(&path, &mime_type) {
                                    inline_pairs.push((cid, url));
                                }
                            }
                        }
                        if !inline_pairs.is_empty() {
                            doc.html = apply_inline_image_urls(doc.html, &inline_pairs);
                        }
                        let placeholder = if reading {
                            plain_placeholder.or_else(|| Some(SharedString::from(placeholder_text(&source))))
                        } else {
                            None
                        };
                        PreparedDoc {
                            key: task_doc_key,
                            html: doc.html,
                            remote_resources: doc.remote_resources,
                            placeholder,
                        }
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    let still_wanted = this.preparing_docs.borrow().get(&task_key) == Some(&prepared.key);
                    if still_wanted {
                        this.preparing_docs.borrow_mut().remove(&task_key);
                        this.prepared_docs.borrow_mut().insert(task_key, prepared);
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        // While waiting a few milliseconds for background preparation, keep the existing
        // browser view visible (zero flicker) or show a lightweight paper placeholder.
        let cache = self.browser_bodies.borrow();
        if let Some((_, count, view)) = cache.get(&key) {
            return (email_paper(view.clone(), appearance, cx).into_any_element(), *count);
        }
        if cache.len() >= 4 {
            return (self.message_text_fallback(original, &key, appearance, cx), 0);
        }
        let hint = original.map(|m| m.snippet.clone()).unwrap_or_default();
        (email_paper(div().min_h(px(120.)).px(px(8.)).py(px(8.)).text_size(crate::ui::ui_px(14.)).child(hint), appearance, cx).into_any_element(), 0)
    }

    fn message_text_fallback(
        &self, message: Option<&Message>, key: &str, appearance: EmailBodyAppearance, cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(message) = message {
            // Expanding a long thread must never replace readable content with
            // a browser-process limit. Keep the full text and its files available.
            if message.body.text.is_some() { return self.native_text_body(message, appearance, cx); }
            let id = message.id.clone();
            let fallback = v_flex().gap(px(8.)).child(message.snippet.clone())
                .child(Button::new(SharedString::from(format!("read-{key}"))).small().label("Read message")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_composer_reveal();
                        this.expanded.clear();
                        this.expanded.insert(id.clone());
                        if let Some(index) = this.reader_message_index(&id) { this.reader_scroll.scroll_to_top_of_item(index); }
                        cx.notify();
                    })));
            return email_paper(fallback, appearance, cx).into_any_element();
        }
        email_paper(div().child("Close an open preview, then try again."), appearance, cx).into_any_element()
    }

    pub(super) fn reader_message_index(&self, id: &MessageId) -> Option<usize> {
        let index = self.thread.iter().position(|m| &m.id == id)?;
        let composer_before = self.composer_is_inline() && self.composer.as_ref().and_then(|c| c.draft.in_reply_to.as_ref())
            .and_then(|source| self.thread.iter().position(|m| &m.id == source)).is_some_and(|source| source < index);
        Some(1 + index + usize::from(composer_before))
    }

    /// The HTML Chromium is given for a message (plain text is converted).
    pub(super) fn message_source(m: &Message) -> String {
        match (&m.body.html, &m.body.text) {
            (Some(h), _) => h.clone(),
            (None, Some(t)) => text_to_html(t),
            (None, None) => String::new(),
        }
    }

    fn native_text_body(&self, m: &Message, appearance: EmailBodyAppearance, cx: &mut Context<Self>) -> AnyElement {
        let text = m.body.text.as_deref().filter(|t| !t.trim().is_empty());
        let fp = body_fingerprint(&m.body);
        let cached = self.plain_text_html_cache.borrow().get(&m.id).filter(|view| view.fp == fp).cloned();
        let view = cached.unwrap_or_else(|| {
            let interim = NativeText::new(fp, text.unwrap_or(&m.snippet), false);
            self.plain_text_html_cache.borrow_mut().insert(m.id.clone(), interim.clone());
            if let Some(html) = m.body.html.as_deref() {
                self.convert_html_text(&m.id, fp, text, html, &m.snippet, cx);
            }
            interim
        });
        let body = NativeTextBody {
            id: SharedString::from(format!("text-{}", m.id)),
            html: view.html,
            has_content: view.has_content,
            font_family: SharedString::from(self.prefs.fonts.effective_native_reading_family().to_owned()),
            font_size: self.prefs.fonts.native_reading_size(),
            appearance,
        };
        let content = v_flex()
            .when(view.too_large, |d| {
                d.child(
                    div()
                        .px(px(8.))
                        .pt(px(8.))
                        .text_size(crate::ui::ui_px(12.))
                        .opacity(0.75)
                        .child("This message is too large to show as plain text, so only its preview is shown."),
                )
            })
            .child(body);
        email_paper(content, appearance, cx).into_any_element()
    }

    fn convert_html_text(&self, id: &MessageId, fp: u64, text: Option<&str>, html: &str, snippet: &str, cx: &mut Context<Self>) {
        // Checked before anything is copied: the body may be megabytes.
        if self.plain_text_converting.borrow().get(id) == Some(&fp) {
            return;
        }
        self.plain_text_converting.borrow_mut().insert(id.clone(), fp);
        let (id, text, html, snippet) = (id.clone(), text.map(str::to_owned), html.to_owned(), snippet.to_owned());
        cx.spawn(async move |this, cx| {
            let view = cx
                .background_spawn(async move {
                    use overlook_core::sanitize::{reading_text, ReadingText};
                    match reading_text(text.as_deref(), &html) {
                        ReadingText::Authored => NativeText::new(fp, text.as_deref().unwrap_or_default(), false),
                        ReadingText::Converted(converted) => NativeText::new(fp, &converted, false),
                        ReadingText::TooLarge => NativeText::new(fp, &snippet, true),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if this.plain_text_converting.borrow().get(&id) == Some(&fp) {
                    this.plain_text_converting.borrow_mut().remove(&id);
                    this.plain_text_html_cache.borrow_mut().insert(id, view);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn reading_plain_text(&self) -> bool {
        self.prefs.prefer_plain_text
            || (self.prefs.message_renderer == overlook_core::MessageRenderer::Chromium
                && !crate::browser_engine::browser_available())
    }

    pub(super) fn toggle_plain_text(&mut self, cx: &mut Context<Self>) {
        self.prefs.prefer_plain_text = !self.prefs.prefer_plain_text;
        // A pre-render already under way would otherwise still start Chromium.
        self.prerender = None;
        self.save_prefs(cx);
        cx.notify();
    }

    fn toggle_message_body_appearance(&mut self, cx: &mut Context<Self>) {
        self.prefs.dark_message_body = !self.prefs.dark_message_body;
        self.save_prefs(cx);
    }

    pub(super) fn render_reader(&self, cx: &mut Context<Self>) -> impl IntoElement {
        self.prune_browser_bodies();
        let p = *cx.palette();
        let container = v_flex().size_full().bg(p.message_surface()).min_w_0();

        if self.composer.is_some() && !self.composer_is_inline() {
            return container.child(self.render_composer(cx)).into_any_element();
        }

        if let Some(item) = self.outbox_selected.as_ref().and_then(|id| self.outbox.iter().find(|d| &d.id == id)) {
            return container.child(
                v_flex().id("outbox-reader-scroll").relative().flex_1().min_h_0().overflow_hidden()
                    .child(v_flex().id("outbox-scroll-area").size_full().overflow_y_scroll()
                        .lock_scroll_axis().track_scroll(&self.reader_scroll)
                        .child(v_flex().w_full().flex_none().h_auto().min_h_full().child(self.render_outbox_item(item, cx))))
                    .vertical_scrollbar(&self.reader_scroll)
            ).into_any_element();
        }

        if self.multi_selected() {
            let n = self.marked.len();
            return container
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .child(svg().path("overlook/symbolic.svg").size(px(44.)).text_color(p.divider))
                        .child(div().text_size(crate::ui::ui_px(15.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child(format!("{n} conversations selected")))
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .text_size(crate::ui::ui_px(12.))
                                .text_color(p.muted)
                                .child(kbd(self.shortcut_hint(ShortcutAction::Archive), &p))
                                .child("archive")
                                .child(kbd(self.shortcut_hint(ShortcutAction::Trash), &p))
                                .child("delete")
                                .child(kbd(self.shortcut_hint(ShortcutAction::ToggleRead), &p))
                                .child("mark read")
                                .child(kbd("Esc", &p))
                                .child("clear"),
                        ),
                )
                .into_any_element();
        }

        let Some(summary) = self.active_summary() else {
            return container
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .child(svg().path("overlook/symbolic.svg").size(px(44.)).text_color(p.divider))
                        .child(div().text_size(crate::ui::ui_px(15.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child("Select a conversation to read it here."))
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .text_size(crate::ui::ui_px(12.))
                                .text_color(p.muted)
                                .child(kbd(self.shortcut_hint(ShortcutAction::NextConversation), &p))
                                .child(kbd(self.shortcut_hint(ShortcutAction::PrevConversation), &p))
                                .child("move")
                                .child(kbd(self.shortcut_hint(ShortcutAction::Archive), &p))
                                .child("archive")
                                .child(kbd(self.shortcut_hint(ShortcutAction::Compose), &p))
                                .child("new message"),
                        ),
                )
                .into_any_element();
        };

        let account_labels = self.labels_for_account(&summary.account_id);
        let labels: Vec<(String, Option<Hsla>)> = summary
            .label_ids
            .iter()
            .filter_map(|id| account_labels.iter().find(|l| &l.id == id))
            .filter(|l| l.kind == LabelKind::User)
            .map(|l| (overlook_core::sidebar::folder_title(&l.name).to_owned(), p.label_color(l.color.as_deref())))
            .collect();
        let newest = self.thread.iter().max_by_key(|m| m.date).cloned();
        let dark_body = p.email_body_appearance(self.prefs.dark_message_body_active()).dark;
        let body_theme_label = if dark_body { "Use light message body" } else { "Use dark message body" };

        let header = v_flex()
            .px(px(28.))
            .pt(px(22.))
            .pb(px(14.))
            .gap(px(10.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(crate::ui::ui_px(24.))
                            .line_height(crate::ui::ui_px(32.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(summary.subject.clone()),
                    )
                    .when(p.is_dark() && newest.is_some() && self.prefs.message_renderer == MessageRenderer::Chromium, |d| {
                        d.child(
                            Button::new("message-body-appearance")
                                .ghost()
                                .small()
                                .size(px(32.))
                                .p(px(0.))
                                .child(icon(if dark_body { "sun" } else { "moon" }).size(px(17.)).text_color(p.muted))
                                .accessibility_label(body_theme_label)
                                .tooltip(body_theme_label)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_message_body_appearance(cx))),
                        )
                    })
                    .when(newest.is_some(), |d| {
                        let plain = self.prefs.prefer_plain_text;
                        let forced = !plain
                            && self.prefs.message_renderer == overlook_core::MessageRenderer::Chromium
                            && !crate::browser_engine::browser_available();
                        let label = if forced {
                            "Plain text: no Chromium-based browser was found"
                        } else if plain {
                            "Show formatted messages"
                        } else {
                            "Show messages as plain text"
                        };
                        d.child(
                            Button::new("message-plain-text")
                                .ghost()
                                .small()
                                .size(px(32.))
                                .p(px(0.))
                                .disabled(forced)
                                .child(icon("type").size(px(17.)).text_color(if plain || forced { p.accent } else { p.muted }))
                                .accessibility_label(label)
                                .tooltip(label)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_plain_text(cx))),
                        )
                    })
                    .when(self.can_snooze_account(&summary.account_id), |d| {
                        let snooze_ref = super::ConversationRef::of(&summary);
                        let tip = if summary.snoozed_until.is_some() {
                            "Change snooze time…"
                        } else {
                            "Snooze…"
                        };
                        d.child(
                            Button::new("reader-snooze")
                                .ghost()
                                .small()
                                .size(px(32.))
                                .p(px(0.))
                                .child(
                                    icon("clock")
                                        .size(px(17.))
                                        .text_color(if summary.snoozed_until.is_some() { p.accent } else { p.muted }),
                                )
                                .accessibility_label(tip)
                                .tooltip(tip)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_snooze_modal(vec![snooze_ref.clone()], window, cx);
                                })),
                        )
                    })
                    // The conversation as printed: its newest message, with the history it quotes.
                    // Inside a standalone message window, Print lives in the window's top toolbar instead.
                    .children((!self.is_message_window()).then_some(newest).flatten().map(|m| {
                        Button::new("print-conversation")
                            .ghost()
                            .small()
                            .size(px(32.))
                            .p(px(0.))
                            .child(icon("printer").size(px(17.)).text_color(p.muted))
                            .accessibility_label("Print")
                            .tooltip("Print…")
                            .on_click(cx.listener(move |this, _, window, cx| this.print_message(m.clone(), window, cx)))
                    })),
            )
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.muted)
                    .children(labels.into_iter().map(|(name, color)| {
                        h_flex()
                            .flex_none()
                            .items_center()
                            .gap(px(6.))
                            .h(px(22.))
                            .px(px(9.))
                            .rounded(px(11.))
                            .bg(p.chip)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                            .children(color.map(|color| div().size(px(7.)).rounded_full().bg(color)))
                            .child(name)
                    }))
                    .child(format!(
                        "{} message{}",
                        summary.message_count,
                        if summary.message_count == 1 { "" } else { "s" }
                    ))
                    .child("·")
                    .child(format!("You and {}", summary.participant_line()))
                    .when(self.thread.len() > 1, |d| {
                        let all_ids: Vec<MessageId> = self.thread.iter().map(|m| m.id.clone()).collect();
                        let all_open = all_ids.iter().all(|id| self.expanded.contains(id) || *id == summary.latest_message_id);
                        d.child("·").child(
                            Button::new("expand-all")
                                .ghost()
                                .xsmall()
                                .icon(icon(if all_open { "chevrons-down-up" } else { "chevrons-up-down" }).size(px(13.)))
                                .label(if all_open { "Collapse all" } else { "Expand all" })
                                .on_click(cx.listener(move |this, _, _w, cx| {
                                    if all_open {
                                        this.expanded.clear();
                                    } else {
                                        this.expanded.extend(all_ids.iter().cloned());
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .when(summary.pending, |d| {
                        d.child("·").child(
                            h_flex()
                                .gap(px(4.))
                                .items_center()
                                .text_color(p.warning)
                                .child(icon("cloud-off").size(px(12.)).text_color(p.warning))
                                .child("Changes saved on this device, waiting to sync"),
                        )
                    }),
            )
            .children(self.render_reader_snooze_banner(&summary, cx))
            .child(divider(&p));

        let latest_id = summary.latest_message_id.clone();
        let composing = self.composer_is_inline();
        let mut reply = composing.then(|| self.render_composer(cx).into_any_element());
        let source = self.composer.as_ref().and_then(|c| c.draft.in_reply_to.as_ref());
        let mut messages = Vec::with_capacity(self.thread.len() + 1);
        // Folded messages next to each other join into one bordered stack.
        let folded: Vec<bool> = self.thread.iter().map(|m| m.id != latest_id && !self.expanded.contains(&m.id)).collect();
        for (i, m) in self.thread.iter().enumerate() {
            let expanded = !folded[i];
            let first = i == 0 || !folded[i - 1];
            let last = i + 1 == folded.len() || !folded[i + 1];
            messages.push(div().flex_none().mx(px(24.))
                .when(expanded || first, |d| d.mt(px(4.)))
                .when(expanded || last, |d| d.mb(px(4.)))
                .child(if expanded {
                    self.render_message_expanded(m, cx).into_any_element()
                } else {
                    self.render_message_collapsed(m, first, last, cx).into_any_element()
                }).into_any_element());
            if source == Some(&m.id) {
                if let Some(reply) = reply.take() { messages.push(div().flex_none().w_full().child(reply).into_any_element()); }
            }
        }
        // A saved draft can outlive its source message. Keep it accessible below
        // the remaining conversation in that case.
        if let Some(reply) = reply.take() { messages.push(div().flex_none().w_full().child(reply).into_any_element()); }
        let reply_space = if composing { (self.reader_scroll.bounds().size.height * 0.3).max(px(28.)) } else { px(20.) };
        // Waiting under the conversation while no reply is open: one click starts one.
        let reply_bar = (self.composer.is_none() && !self.thread.is_empty()).then(|| self.render_reply_bar(cx));

        container
            .child(
                v_flex()
                    .id("reader-scroll")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        v_flex().id("reader-scroll-area").size_full()
                            .overflow_y_scroll().lock_scroll_axis().track_scroll(&self.reader_scroll)
                            // Direct scroll children give GPUI real, measurable targets
                            // even when a long browser body is completely offscreen.
                            .child(header.flex_none())
                            .children(messages)
                            .child(div().flex_none().h(reply_space))
                    )
                    .vertical_scrollbar(&self.reader_scroll)
                    .child(self.composer_reveal_anchor(cx))
                    // Capture before the inner scroller/editor consumes input.
                    .child(canvas(|_, _, _| {}, {
                        let view = cx.entity().downgrade();
                        move |bounds, _, window, _| {
                            let view = view.clone();
                            window.on_mouse_event(move |event: &ScrollWheelEvent, phase, _, cx| {
                                if phase == DispatchPhase::Capture && bounds.contains(&event.position) {
                                    let _ = view.update(cx, |this, _| this.cancel_composer_reveal());
                                }
                            });
                        }
                    }).absolute().inset_0())
                    .capture_any_mouse_down(cx.listener(|this, _, _, _| this.cancel_composer_reveal()))
                    .capture_key_down(cx.listener(|this, _, _, _| this.cancel_composer_reveal()))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let stroke = &event.keystroke;
                        if stroke.modifiers.control || stroke.modifiers.platform || stroke.modifiers.alt || stroke.modifiers.shift { return; }
                        if let Some(step) = sideways_step(&stroke.key) {
                            if this.scroll_bodies_sideways(step, cx) {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                            return;
                        }
                        let old = this.reader_scroll.offset();
                        let page = this.reader_scroll.bounds().size.height * 0.9;
                        let next = match stroke.key.as_str() {
                            "pageup" => old.y + page,
                            "pagedown" => old.y - page,
                            "home" => px(0.),
                            "end" => -this.reader_scroll.max_offset().y,
                            "up" => old.y + ARROW_STEP,
                            "down" => old.y - ARROW_STEP,
                            _ => return,
                        };
                        this.cancel_composer_reveal();
                        this.reader_scroll.set_offset(point(old.x, next.min(px(0.)).max(-this.reader_scroll.max_offset().y)));
                        window.prevent_default();
                        cx.stop_propagation();
                        cx.notify();
                    })),
            )
            .children(reply_bar)
            .into_any_element()
    }

    /// The bar at the foot of the reader that starts a reply, the way the preference says
    /// (to the sender, or to everyone), to the newest message.
    fn render_reply_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let newest = self.thread.iter().max_by_key(|m| m.date);
        let to = newest.and_then(|m| if m.is_outgoing { m.to.first().cloned() } else { Some(m.reply_to.clone().unwrap_or_else(|| m.from.clone())) });
        let all = self.prefs.reply_all_by_default;
        let text = match (&to, all) {
            (_, true) => "Reply all…".to_owned(),
            (Some(who), false) => format!("Reply to {}…", who.display_name()),
            (None, false) => "Reply…".to_owned(),
        };
        div()
            .flex_none()
            .px(px(28.))
            .pt(px(10.))
            .pb(px(16.))
            .child(
                h_flex()
                    .id("reply-bar")
                    .w_full()
                    .h(px(44.))
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.control_border.opacity(0.45))
                    .bg(p.message_surface())
                    .shadow_xs()
                    .cursor_text()
                    .text_size(crate::ui::ui_px(14.))
                    .text_color(p.muted)
                    .hover(|d| d.border_color(p.control_border))
                    .child(icon(if all { "reply-all" } else { "reply" }).size(px(16.)).text_color(p.accent))
                    .child(div().flex_1().min_w_0().truncate().child(text))
                    .child(kbd(self.shortcut_hint(ShortcutAction::Reply), &p))
                    .on_click(cx.listener(|this, _, window, cx| this.reply_default(window, cx))),
            )
            .into_any_element()
    }

    /// A folded message: one line with who wrote it, the start of what they wrote, and when.
    /// `first` and `last` say where it sits in a stack of folded messages, which share one
    /// border with lines between them.
    fn render_message_collapsed(&self, m: &Message, first: bool, last: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let id = m.id.clone();
        let full_date = format_full(m.date, &self.time_zone);
        let who = if m.is_outgoing { Address::named("You", &self.account_email(&m.account_id)) } else { m.from.clone() };
        let owner = self.owner();
        div()
            .id(SharedString::from(format!("collapsed-{}", m.id)))
            .h_flex()
            .items_center()
            .gap(px(12.))
            .px(px(14.))
            .py(px(10.))
            .border_x_1()
            .border_b_1()
            .when(first, |d| d.border_t_1().rounded_t(px(8.)))
            .when(last, |d| d.rounded_b(px(8.)))
            .border_color(p.divider)
            .bg(crate::theme::mix(p.message_surface(), p.hover, 0.25))
            .cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .child(if m.is_outgoing { owner_avatar(&owner, 28., &p) } else { avatar(&who, 28., &p) })
            .child(
                div()
                    .flex_none()
                    .w(px(130.))
                    .truncate()
                    .text_size(crate::ui::ui_px(13.))
                    .font_weight(if m.is_read { FontWeight::MEDIUM } else { FontWeight::BOLD })
                    .child(who.display_name()),
            )
            .child(div().flex_1().min_w_0().truncate().text_size(crate::ui::ui_px(13.)).text_color(p.muted).child(m.snippet.clone()))
            .when(m.attachments.iter().any(|a| !embedded_in_body(a, &m.body)), |d| d.child(icon("paperclip").size(px(13.)).text_color(p.muted)))
            .when(m.is_starred, |d| d.child(icon("star").size(px(13.)).text_color(p.warning)))
            .child(div().id(SharedString::from(format!("message-date-{}", m.id))).flex_none().text_size(crate::ui::ui_px(11.)).text_color(p.muted).child(format!("{} · {}", overlook_core::tz::zoned(m.date).strftime("%b %-d"), overlook_core::tz::format_clock(m.date))).tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(full_date.clone()).build(window, cx)))
            .on_click(cx.listener(move |this, _, _window, cx| {
                if !this.expanded.insert(id.clone()) {
                    this.expanded.remove(&id);
                }
                cx.notify();
            }))
    }

    fn render_message_expanded(&self, m: &Message, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let plain_text = self.reading_plain_text();
        let body_key = format!("{MESSAGE_KEY}{}", m.id);
        let rich_body = self.live_browser_messages.borrow().contains(&body_key);
        let attachments: Vec<&Attachment> = m.attachments.iter().filter(|a| !rich_body || !embedded_in_body(a, &m.body)).collect();
        let who = if m.is_outgoing { Address::named("You", &self.account_email(&m.account_id)) } else { m.from.clone() };
        let owner = self.owner();
        let allow_remote = self.remote_allowed.contains(&m.id) || self.prefs.remote_images == RemoteImages::Allow;
        let (body_view, remote_resources) = if plain_text || (m.body.html.is_none() && m.body.text.as_deref().is_some_and(|t| !t.trim().is_empty())) {
            (self.native_text_body(m, p.email_body_appearance(self.prefs.dark_message_body), cx), 0)
        } else {
            let content_rev = self.thread_revision.wrapping_mul(31) ^ self.thread_history_revision;
            self.browser_message_body(
                body_key.clone(),
                content_rev,
                || self.thread_history.get(&m.id).cloned().unwrap_or_else(|| Self::message_source(m)),
                Some(m),
                allow_remote,
                cx,
            )
        };
        let shrunk = self
            .browser_bodies
            .borrow()
            .get(&body_key)
            .and_then(|(_, _, body)| body.read(cx).fit());
        let sender_email = if m.is_outgoing { self.account_email(&m.account_id) } else { m.from.email.clone() };
        let mid = m.id.clone();
        let is_latest = self.active_summary().is_some_and(|s| s.latest_message_id == m.id);
        let header_open = self.header_expanded.contains(&m.id);
        let toggle_header_id = m.id.clone();
        let toggle_btn_id = m.id.clone();
        let menu_header_id = m.id.clone();
        let menu_collapse_id = m.id.clone();
        let collapse_btn_id = m.id.clone();
        let menu_message = m.clone();
        let t = cx.entity().downgrade();

        v_flex()
            .px(px(16.))
            .py(px(14.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.divider)
            .bg(p.message_surface())
            .gap(px(14.))
            .child(
                h_flex()
                    .id(SharedString::from(format!("mhead-{}", m.id)))
                    .items_start()
                    .flex_wrap()
                    .gap(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        if !this.header_expanded.remove(&toggle_header_id) {
                            this.header_expanded.insert(toggle_header_id.clone());
                        }
                        cx.notify();
                    }))
                    .child(if m.is_outgoing { owner_avatar(&owner, 34., &p) } else { avatar(&who, 34., &p) })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(160.))
                            .child({
                                let sender = div()
                                    .id(SharedString::from(format!("sender-{}", m.id)))
                                    .flex()
                                    .flex_wrap()
                                    .items_baseline()
                                    .gap(px(6.))
                                    .text_size(crate::ui::ui_px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .hover(|d| d.text_color(p.accent))
                                    .child(who.display_name())
                                    .when(!sender_email.eq_ignore_ascii_case(&who.display_name()), |d| d.child(div().text_size(crate::ui::ui_px(12.)).font_weight(FontWeight::NORMAL).text_color(p.muted).child(format!("<{sender_email}>"))));
                                self.contact_trigger("from", &m.id, &who, sender, cx)
                            })
                            .when(!header_open, |d| d.child(self.render_recipients(m, cx)))
                            .when(header_open, |d| {
                                d.child(
                                    div()
                                        .text_size(crate::ui::ui_px(11.))
                                        .text_color(p.muted)
                                        .child("Full header · click to collapse"),
                                )
                            }),
                    )
                    // When it was sent, over the message's own commands: reply, reply all,
                    // forward, and the rest in a menu, joined in one segmented group.
                    .child(v_flex().items_end().gap(px(6.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(4.))
                                .children(shrunk.map(|shrunk| wide_mail::shrunk_badge(&m.id, shrunk, p.muted)))
                                .child(div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(format!("{} · {}", overlook_core::tz::zoned(m.date).strftime("%b %-d, %Y"), overlook_core::tz::format_clock(m.date))))
                                .child(
                                    Button::new(SharedString::from(format!("hdr-toggle-{}", m.id)))
                                        .ghost()
                                        .xsmall()
                                        .size(px(22.))
                                        .p(px(0.))
                                        .child(icon(if header_open { "chevron-up" } else { "chevron-down" }).size(px(14.)).text_color(p.muted))
                                        .accessibility_label(if header_open { "Show compact header" } else { "Show full header" })
                                        .tooltip(if header_open { "Show compact header" } else { "Show full header" })
                                        .on_click(cx.listener(move |this, _, _w, cx| {
                                            cx.stop_propagation();
                                            if !this.header_expanded.remove(&toggle_btn_id) {
                                                this.header_expanded.insert(toggle_btn_id.clone());
                                            }
                                            cx.notify();
                                        })),
                                )
                                .when(!is_latest, |d| {
                                    d.child(
                                        Button::new(SharedString::from(format!("msg-collapse-{}", m.id)))
                                            .ghost()
                                            .xsmall()
                                            .size(px(22.))
                                            .p(px(0.))
                                            .child(icon("chevrons-down-up").size(px(13.)).text_color(p.muted))
                                            .accessibility_label("Collapse message")
                                            .tooltip("Collapse message")
                                            .on_click(cx.listener(move |this, _, _w, cx| {
                                                cx.stop_propagation();
                                                this.expanded.remove(&collapse_btn_id);
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .child(h_flex()
                            .id(SharedString::from(format!("macts-{}", m.id)))
                            .items_center()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(p.control_border.opacity(0.45))
                            .overflow_hidden()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(self.message_reply_actions(m, true, cx))
                            .child(
                        Button::new(SharedString::from(format!("mmenu-{}", m.id)))
                            .ghost()
                            .small()
                            .w(px(32.))
                            .h(px(28.))
                            .p(px(0.))
                            .rounded(px(0.))
                            .child(icon("ellipsis").size(px(16.)).text_color(p.muted))
                            .accessibility_label("More actions for this message")
                            .tooltip("More actions for this message")
                            .dropdown_menu(move |menu, _window, _cx| {
                                let m = menu_message.clone();
                                let item = |menu: gpui_kit::component::menu::PopupMenu, label: &str, t: WeakEntity<MailWindow>, m: Message, f: fn(&mut MailWindow, Message, &mut Window, &mut Context<MailWindow>)| {
                                    menu.item(PopupMenuItem::new(label.to_owned()).on_click(move |_, window, cx| {
                                        let _ = t.update(cx, |this, cx| f(this, m.clone(), window, cx));
                                    }))
                                };
                                let menu = item(menu, "Reply", t.clone(), m.clone(), |this, m, w, cx| this.reply_to(DraftKind::Reply, m, w, cx));
                                let menu = item(menu, "Reply all", t.clone(), m.clone(), |this, m, w, cx| this.reply_to(DraftKind::ReplyAll, m, w, cx));
                                let menu = item(menu, "Forward", t.clone(), m.clone(), |this, m, w, cx| this.reply_to(DraftKind::Forward, m, w, cx));
                                let menu = menu.separator();
                                let th = t.clone();
                                let hid = menu_header_id.clone();
                                let menu = menu.item(PopupMenuItem::new(if header_open { "Show compact header" } else { "Show full header" }).on_click(move |_, _w, cx| {
                                    let _ = th.update(cx, |this, cx| {
                                        if !this.header_expanded.remove(&hid) {
                                            this.header_expanded.insert(hid.clone());
                                        }
                                        cx.notify();
                                    });
                                }));
                                let menu = if !is_latest {
                                    let tc = t.clone();
                                    let cid = menu_collapse_id.clone();
                                    menu.item(PopupMenuItem::new("Collapse message").on_click(move |_, _w, cx| {
                                        let _ = tc.update(cx, |this, cx| {
                                            this.expanded.remove(&cid);
                                            cx.notify();
                                        });
                                    }))
                                } else {
                                    menu
                                };
                                let menu = item(menu, if m.is_read { "Mark as unread" } else { "Mark as read" }, t.clone(), m.clone(), |this, m, w, cx| {
                                    let read = !m.is_read;
                                    this.set_read_for(&m.account_id, vec![m.id.clone()], read, w, cx)
                                });
                                let menu = menu.separator();
                                let menu = item(menu, "Print…", t.clone(), m.clone(), |this, m, w, cx| this.print_message(m, w, cx));
                                let menu = item(menu, "Save as .eml…", t.clone(), m.clone(), |this, m, w, cx| this.save_message_eml(m, w, cx));
                                item(menu, "View source", t.clone(), m, |this, m, w, cx| this.view_message_source(m, w, cx))
                            }),
                            )),
                    ),
            )
            .when(header_open, |d| d.child(self.render_expanded_header_panel(m, cx)))
            .children(self.pinned_contact_card(m, cx))
            .when(!m.body.is_cached(), |d| {
                d.child(
                    div()
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(8.))
                        .bg(p.chip)
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child(if self.bodies_loading.contains(&m.id) {
                            "Downloading this message…"
                        } else if self.connected(&m.account_id) {
                            "This message hasn’t been downloaded yet. It’s in the download queue."
                        } else {
                            "This message hasn’t been downloaded. Connect to read it."
                        }),
                )
            })
            .children(m.invitation.as_ref().map(|inv| self.render_invitation_card(&m.account_id, inv, cx)))
            .children(m.read_receipt.as_ref().map(|receipt| self.render_read_receipt_banner(receipt, &m.from, cx)))
            .children(
                self.thread_read_receipts
                    .get(&m.id)
                    .filter(|receipts| !receipts.is_empty())
                    .map(|receipts| self.render_sent_receipts_banner(receipts, cx)),
            )
            .when(!allow_remote && remote_resources > 0, |d| {
                d.child(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .bg(p.chip)
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child(icon("image-off").size(px(14.)).text_color(p.muted))
                        .child(format!(
                            "{} remote resource{} blocked to protect your privacy.",
                            remote_resources,
                            if remote_resources == 1 { "" } else { "s" }
                        ))
                        .child(div().flex_1())
                        .child(
                            Button::new(SharedString::from(format!("allow-remote-{}", m.id)))
                                .ghost()
                                .xsmall()
                                .label("Load remote content")
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    this.allow_remote_for(mid.clone());
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(plain_text && m.body.html.is_some(), |d| {
                let missing = !self.prefs.prefer_plain_text;
                let text = if !missing {
                    "Shown as plain text. Formatting, images and layout are not displayed."
                } else if self.browser_retry_missed {
                    "Still no Chromium-based browser found. Install Chromium (or Google Chrome, Brave, Microsoft Edge or Vivaldi), \
                     or set OVERLOOK_BROWSER_BIN to its absolute path, then retry."
                } else {
                    "Simplified plain-text view: no Chromium-based browser was found to show this message's formatting. \
                     Install Chromium (or Google Chrome, Brave, Microsoft Edge or Vivaldi), or set OVERLOOK_BROWSER_BIN to its absolute path."
                };
                d.child(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .bg(p.chip)
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child(icon(if missing { "circle-alert" } else { "type" }).flex_none().size(px(14.)).text_color(p.muted))
                        .child(div().flex_1().min_w_0().child(text))
                        .child(if missing {
                            Button::new(SharedString::from(format!("browser-retry-{}", m.id)))
                                .ghost()
                                .xsmall()
                                .label("Retry")
                                .on_click(cx.listener(|_this, _, _window, cx| {
                                    cx.spawn(async move |this, cx| {
                                        let found = cx.background_spawn(async { crate::browser_engine::detect_browser() }).await;
                                        this.update(cx, |this, cx| {
                                            this.browser_retry_missed = !found;
                                            cx.notify();
                                        })
                                        .ok();
                                    })
                                    .detach();
                                }))
                        } else {
                            Button::new(SharedString::from(format!("show-formatted-{}", m.id)))
                                .ghost()
                                .xsmall()
                                .label("Show formatted")
                                .on_click(cx.listener(|this, _, _window, cx| this.toggle_plain_text(cx)))
                        }),
                )
            })
            .child(div().w_full().min_w_0().child(body_view))
            .when(!attachments.is_empty(), |d| {
                let total: u64 = attachments.iter().map(|a| a.size_bytes).sum();
                let all: Vec<Attachment> = attachments.iter().map(|a| (*a).clone()).collect();
                d.child(
                    v_flex()
                        .gap(px(10.))
                        .pt(px(6.))
                        // How many files, how big together, and Save all for more than one.
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(10.))
                                .text_size(crate::ui::ui_px(12.))
                                .text_color(p.muted)
                                .child(div().font_weight(FontWeight::MEDIUM).text_color(p.foreground).child(format!("{} attachment{}", attachments.len(), if attachments.len() == 1 { "" } else { "s" })))
                                .child(human_size(total))
                                .child(div().flex_1())
                                .when(all.len() > 1, |row| {
                                    row.child(
                                        Button::new(SharedString::from(format!("save-all-{}", m.id)))
                                            .ghost()
                                            .small()
                                            .child(h_flex().items_center().gap(px(5.)).text_color(p.accent).font_weight(FontWeight::MEDIUM).child(icon("download").size(px(14.)).text_color(p.accent)).child("Save all"))
                                            .accessibility_label("Save all")
                                            .tooltip("Save every file to a folder")
                                            .on_click(cx.listener(move |this, _, window, cx| this.save_all_attachments(all.clone(), window, cx))),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .flex_wrap()
                                .gap(px(10.))
                                .children(attachments.into_iter().map(|a| self.render_attachment(a, cx))),
                        ),
                )
            })
            .child(self.message_reply_actions(m, false, cx))
    }

    fn header_addr_trigger(
        &self,
        msg_id: &MessageId,
        group: &str,
        idx: usize,
        addr: &Address,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *cx.palette();
        let text = format_header_address(addr);
        let label = div()
            .id(SharedString::from(format!("hdr-{group}-{msg_id}-{idx}")))
            .text_size(crate::ui::ui_px(12.))
            .text_color(p.foreground)
            .hover(|d| d.text_color(p.accent))
            .child(text);
        self.contact_trigger(&format!("hdr-{group}-{idx}"), msg_id, addr, label, cx)
    }

    fn header_addr_list(
        &self,
        msg_id: &MessageId,
        group: &str,
        addrs: &[Address],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *cx.palette();
        let last = addrs.len().saturating_sub(1);
        h_flex()
            .flex_wrap()
            .items_baseline()
            .gap_x(px(6.))
            .gap_y(px(2.))
            .children(addrs.iter().enumerate().map(|(i, a)| {
                h_flex()
                    .items_baseline()
                    .child(self.header_addr_trigger(msg_id, group, i, a, cx))
                    .when(i < last, |d| d.child(div().text_color(p.muted).child(",")))
            }))
            .into_any_element()
    }

    /// Full multi-row header panel shown when clicking a compact message header:
    /// full `From`, optional `Reply-To`, untruncated `To`/`Cc`/`Bcc` with email addresses,
    /// full date/time, subject, and optional account/labels.
    fn render_expanded_header_panel(&self, m: &Message, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let account = self.known_account(&m.account_id);
        let owner = account
            .as_ref()
            .map(|a| Address::named(&a.display_name, &a.email))
            .unwrap_or_else(|| self.owner());
        let details = MessageHeaderDetails::from_message(m, &owner, self.accounts.len(), &self.time_zone);
        let account_labels = self.labels_for_account(&m.account_id);
        let user_labels: Vec<(String, Option<Hsla>)> = m
            .label_ids
            .iter()
            .filter_map(|id| account_labels.iter().find(|l| &l.id == id))
            .filter(|l| l.kind == LabelKind::User)
            .map(|l| {
                (
                    overlook_core::sidebar::folder_title(&l.name).to_owned(),
                    p.label_color(l.color.as_deref()),
                )
            })
            .collect();

        let row = |label: &'static str, value: AnyElement| -> AnyElement {
            h_flex()
                .items_baseline()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(64.))
                        .flex_none()
                        .text_size(crate::ui::ui_px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.muted)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
                .into_any_element()
        };

        let from_el = self.header_addr_trigger(&m.id, "from", 0, &details.from, cx);
        let reply_to_el = details
            .reply_to
            .as_ref()
            .map(|rt| self.header_addr_trigger(&m.id, "reply-to", 0, rt, cx));
        let to_el = self.header_addr_list(&m.id, "to", &details.to, cx);
        let cc_el = (!details.cc.is_empty()).then(|| self.header_addr_list(&m.id, "cc", &details.cc, cx));
        let bcc_el = (!details.bcc.is_empty()).then(|| self.header_addr_list(&m.id, "bcc", &details.bcc, cx));

        let collapse_id = m.id.clone();
        v_flex()
            .id(SharedString::from(format!("mhead-full-{}", m.id)))
            .w_full()
            .px(px(12.))
            .py(px(10.))
            .gap(px(6.))
            .rounded(px(8.))
            .bg(p.chip.opacity(0.55))
            .border_1()
            .border_color(p.divider)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _w, cx| {
                this.header_expanded.remove(&collapse_id);
                cx.notify();
            }))
            .child(row("From", from_el))
            .children(reply_to_el.map(|el| row("Reply-To", el)))
            .child(row("To", to_el))
            .children(cc_el.map(|el| row("Cc", el)))
            .children(bcc_el.map(|el| row("Bcc", el)))
            .child(row(
                "Date",
                div()
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.foreground)
                    .child(details.full_date)
                    .into_any_element(),
            ))
            .when(!details.subject.is_empty(), |d| {
                d.child(row(
                    "Subject",
                    div()
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.foreground)
                        .child(details.subject)
                        .into_any_element(),
                ))
            })
            .children(details.account.map(|acct| {
                row(
                    "Account",
                    div()
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child(acct)
                        .into_any_element(),
                )
            }))
            .when(!user_labels.is_empty(), |d| {
                d.child(row(
                    "Labels",
                    h_flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(user_labels.into_iter().map(|(name, color)| {
                            h_flex()
                                .items_center()
                                .gap(px(5.))
                                .h(px(20.))
                                .px(px(8.))
                                .rounded(px(10.))
                                .bg(p.message_surface())
                                .border_1()
                                .border_color(p.divider)
                                .text_size(crate::ui::ui_px(11.))
                                .text_color(p.foreground)
                                .children(color.map(|c| div().size(px(6.)).rounded_full().bg(c)))
                                .child(name)
                        }))
                        .into_any_element(),
                ))
            })
            .into_any_element()
    }

    /// Reply, reply all and forward for one message: icon segments in its header
    /// (`compact`), labelled buttons under it.
    fn message_reply_actions(&self, message: &Message, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        h_flex().items_center().when(!compact, |d| d.flex_wrap().gap(px(6.))).children([
            ("reply", "Reply", DraftKind::Reply),
            ("reply-all", "Reply all", DraftKind::ReplyAll),
            ("forward", "Forward", DraftKind::Forward),
        ].into_iter().map(|(glyph, label, kind)| {
            let source_id = message.id.clone();
            let two_tone = match kind {
                DraftKind::ReplyAll => C::ReplyAll,
                DraftKind::Forward => C::Forward,
                _ => C::Reply,
            };
            Button::new(SharedString::from(format!("message-{glyph}-{}-{compact}", message.id)))
                .small()
                // The header's segments draw Overlook's two-tone glyphs at full size; a
                // button's own icon slot would shrink them to its size.
                .when(compact, |b| b.ghost().w(px(32.)).h(px(28.)).p(px(0.)).rounded(px(0.)).border_r_1().border_color(p.divider).child(color_icon(two_tone, 16., &p)))
                .when(!compact, |b| b.icon(icon(glyph).size(px(15.)).text_color(if glyph == "forward" { p.brand_accent } else { p.accent })).label(label))
                .tooltip(format!("{label} to this message")).accessibility_label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    if let Some(source) = this.thread.iter().find(|m| m.id == source_id).cloned() {
                        this.reply_to(kind, source, window, cx);
                    }
                }))
        })).into_any_element()
    }

    /// Loads and base64-encodes downloaded inline images for the open thread off the UI thread.
    pub(super) fn prepare_inline_images(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<(AttachmentId, String, std::path::PathBuf)> = self
            .thread
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter(|a| a.is_inline_image() && !self.inline_images.contains_key(&a.id) && !self.inline_images_loading.contains(&a.id))
            .filter_map(|a| {
                let path = a.local_path.as_deref().map(std::path::PathBuf::from)?;
                Some((a.id.clone(), a.mime_type.clone(), path))
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        for (id, _, _) in &wanted {
            self.inline_images_loading.insert(id.clone());
        }
        cx.spawn(async move |this, cx| {
            let loaded: Vec<(AttachmentId, Option<String>)> = cx
                .background_spawn(async move {
                    wanted
                        .into_iter()
                        .map(|(id, mime_type, path)| (id, encode_inline_image_file(&path, &mime_type)))
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut any_url = false;
                for (id, url) in loaded {
                    this.inline_images_loading.remove(&id);
                    if let Some(u) = &url {
                        any_url = true;
                        let current_bytes: usize = this.inline_images.values().filter_map(|s| s.as_ref()).map(String::len).sum();
                        if current_bytes + u.len() > 16 * 1024 * 1024 {
                            this.inline_images.clear();
                        }
                    }
                    this.inline_images.insert(id, url);
                }
                if any_url {
                    this.inline_images_revision = this.inline_images_revision.wrapping_add(1);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Prepares the selected Outbox item's source message and resolved HTML off the UI thread
    /// so `render_outbox_item` never touches SQLite or disk on every frame.
    pub(super) fn prepare_outbox_preview(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.outbox_selected.as_ref().and_then(|id| self.outbox.iter().find(|d| &d.id == id)).cloned() else {
            self.outbox_preview = None;
            return;
        };
        let font = self.prefs.fonts.outgoing_font();
        let allow_remote_pref = self.prefs.remote_images == RemoteImages::Allow;
        if let Some(cached) = self.outbox_preview.as_mut() {
            if cached.draft_id == draft.id && cached.updated_at == draft.updated_at && cached.font == font && cached.allow_remote_pref == allow_remote_pref {
                cached.allow_remote = allow_remote_pref || cached.source.as_ref().is_some_and(|m| self.remote_allowed.contains(&m.id));
                return;
            }
        }
        self.outbox_preview_gen = self.outbox_preview_gen.wrapping_add(1);
        let gen = self.outbox_preview_gen;
        let store = self.store.clone();
        let draft_id = draft.id.clone();
        let updated_at = draft.updated_at;
        cx.spawn(async move |this, cx| {
            let (source, html) = cx
                .background_spawn({
                    let font = font.clone();
                    async move {
                        let source = draft.in_reply_to.as_ref().and_then(|id| store.message(id).ok().flatten());
                        let html = super::signature::resolve_draft_images(
                            &overlook_core::compose::outgoing_bodies_with_font(&draft, source.as_ref(), font.as_ref()).html,
                            &draft.attachments,
                        );
                        (source, html)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.outbox_preview_gen == gen && this.outbox_selected.as_ref() == Some(&draft_id) {
                    let allow_remote = allow_remote_pref || source.as_ref().is_some_and(|m| this.remote_allowed.contains(&m.id));
                    this.outbox_preview = Some(OutboxPreview {
                        draft_id,
                        updated_at,
                        font,
                        allow_remote_pref,
                        source,
                        html,
                        allow_remote,
                        revision: gen,
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The image attachment shown over the window, with Open and Save.
    pub(super) fn render_quick_look(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(ql) = self.quick_look.clone() else { return div().into_any_element() };
        let a = ql.attachment.clone();
        let open = a.clone();
        let save = a.clone();
        let is_pdf = a.is_pdf();
        let page_count = ql.pages.len();
        let content: AnyElement = if ql.rendering {
            div().text_color(gpui_kit::white()).text_size(crate::ui::ui_px(14.)).child("Rendering pages…").into_any_element()
        } else if let Some(e) = &ql.error {
            div().text_color(gpui_kit::white()).text_size(crate::ui::ui_px(14.)).child(e.clone()).into_any_element()
        } else if is_pdf {
            div()
                .id("quick-look-pages")
                .size_full()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(16.))
                .children(ql.pages.iter().enumerate().map(|(i, page)| {
                    div()
                        .w(px(900.))
                        .max_w_full()
                        .bg(gpui_kit::white())
                        .rounded(px(4.))
                        .shadow_lg()
                        .child(img(page.clone()).w_full().object_fit(ObjectFit::Contain))
                        .id(SharedString::from(format!("pdf-page-{i}")))
                }))
                .when(page_count >= crate::pdf_preview::MAX_PAGES, |d| d.child(div().text_color(gpui_kit::white()).text_size(crate::ui::ui_px(12.)).opacity(0.7).child(format!("Showing the first {page_count} pages. Open the file for the rest."))))
                .into_any_element()
        } else {
            match ql.pages.first() {
                Some(path) => img(path.clone()).max_w_full().max_h_full().object_fit(ObjectFit::Contain).rounded(px(6.)).into_any_element(),
                None => div().into_any_element(),
            }
        };
        let mut backdrop: Hsla = gpui_kit::black();
        backdrop.a = 0.86;
        div()
            .id("quick-look")
            .absolute()
            .inset_0()
            // Nothing underneath (a message body) may see the clicks meant for this.
            .occlude()
            .bg(backdrop)
            .flex()
            .flex_col()
            .on_click(cx.listener(|this, _, _w, cx| {
                this.quick_look = None;
                cx.notify();
            }))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(20.))
                    .h(px(52.))
                    .text_color(gpui_kit::white())
                    .child(icon(if is_pdf { "file-text" } else { "image" }).size(px(16.)).text_color(gpui_kit::white()))
                    .child(div().flex_1().truncate().text_size(crate::ui::ui_px(14.)).font_weight(FontWeight::MEDIUM).child(a.filename.clone()))
                    .child(div().text_size(crate::ui::ui_px(12.)).opacity(0.7).child(if is_pdf && page_count > 0 { format!("{} · {} page{}", a.human_size(), page_count, if page_count == 1 { "" } else { "s" }) } else { a.human_size() }))
                    .child(Button::new("ql-open").ghost().small().icon(icon("external-link").size(px(15.))).label("Open").on_click(cx.listener(move |_this, _, window, cx| {
                        cx.stop_propagation();
                        if let Some(path) = open.local_path.as_deref() {
                            super::open_received_attachment(std::path::Path::new(path), &open.filename, window, cx);
                        }
                    })))
                    .child(Button::new("ql-save").ghost().small().icon(icon("download").size(px(15.))).label("Save as…").on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.save_attachment(save.clone(), window, cx);
                    })))
                    .child(Button::new("ql-close").ghost().small().icon(icon("x").size(px(16.))).tooltip("Close (Esc)").on_click(cx.listener(|this, _, _w, cx| {
                        this.quick_look = None;
                        cx.notify();
                    }))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(content),
            )
            .into_any_element()
    }

    fn render_attachment(&self, a: &Attachment, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let downloading = self.downloading.contains(&a.id);
        let downloaded = self.downloaded_attachments.contains(&a.id);
        let open = a.clone();
        let save = a.clone();
        let thumb = if a.is_image() {
            downloaded.then(|| a.local_path.as_deref().map(std::path::PathBuf::from)).flatten()
        } else {
            self.pdf_thumbs.get(&a.id).cloned()
        };
        let tip: SharedString = attachment_tooltip(a).into();
        attachment_card(a, &p, downloading, downloaded, thumb)
            .id(SharedString::from(format!("att-{}", a.id)))
            .cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
            .child(
                Button::new(SharedString::from(format!("save-{}", a.id)))
                    .ghost()
                    .xsmall()
                    .icon(icon("download").size(px(14.)))
                    .tooltip("Save as…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.save_attachment(save.clone(), window, cx);
                    })),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.open_attachment(open.clone(), window, cx)))
    }

    /// Banner shown when viewing an incoming RFC 8098 MDN receipt message.
    /// Explicitly describes the confirmation as a receipt from the recipient's mail client.
    fn render_read_receipt_banner(&self, receipt: &ReadReceipt, sender: &Address, cx: &Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let (title, detail) = read_receipt_banner_copy(receipt, Some(sender));
        let accent = if receipt.is_displayed() { p.success } else { p.muted };
        v_flex()
            .gap(px(4.))
            .px(px(14.))
            .py(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(p.divider)
            .bg(p.chip)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon("mail-check").size(px(16.)).text_color(accent))
                    .child(
                        div()
                            .text_size(crate::ui::ui_px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .pl(px(24.))
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.muted)
                    .child(detail),
            )
    }

    /// Banner shown on a sent message when one or more incoming RFC 8098 MDN receipts
    /// matched its `Message-ID`.
    fn render_sent_receipts_banner(&self, receipts: &[ConfirmedReadReceipt], cx: &Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let title = sent_receipts_banner_title(receipts);
        let any_displayed = receipts.iter().any(|r| r.receipt.is_displayed());
        let accent = if any_displayed { p.success } else { p.muted };
        v_flex()
            .gap(px(4.))
            .px(px(14.))
            .py(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(p.divider)
            .bg(p.chip)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon("mail-check").size(px(16.)).text_color(accent))
                    .child(
                        div()
                            .text_size(crate::ui::ui_px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    ),
            )
            .children(receipts.iter().map(|entry| {
                let line = format_sent_receipt_row(entry, &self.time_zone);
                div()
                    .pl(px(24.))
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.muted)
                    .child(line)
            }))
    }

    /// Invitation card for messages that carry a `text/calendar` part.
    /// Reads the resolved event from `self.invite_events` (populated off `render()`).
    fn render_invitation_card(&self, account: &AccountId, inv: &overlook_core::ics::Invitation, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let event = self.invite_events.get(&(account.clone(), inv.uid.clone())).and_then(|e| e.clone());
        let title = event.as_ref().map(|e| e.display_title()).or_else(|| inv.summary.clone()).unwrap_or_else(|| "Invitation".into());
        let when = match &event {
            Some(e) if e.all_day => format!("{} · All day", overlook_core::tz::format_day(e.start)),
            Some(e) => format!("{} · {} – {}", overlook_core::tz::zoned(e.start).strftime("%A, %B %-d"), overlook_core::tz::format_clock(e.start), overlook_core::tz::format_clock(e.end)),
            None => match inv.start_in_zone(&self.time_zone) {
                Some(s) if inv.all_day => format!("{} · All day", overlook_core::tz::format_day(s)),
                Some(s) => format!("{} · {}", overlook_core::tz::zoned(s).strftime("%A, %B %-d"), overlook_core::tz::format_clock(s)),
                None => String::new(),
            },
        };
        let my = event.as_ref().and_then(|e| e.my_response());
        let status_line = if inv.is_cancellation() {
            Some(("This event was cancelled.".to_owned(), p.error))
        } else if event.is_none() {
            Some(("Not on your calendar yet. It will appear after the next calendar sync.".to_owned(), p.muted))
        } else {
            my.filter(|r| *r != ResponseStatus::NeedsAction).map(|r| (format!("You {} this invitation.", r.label().to_lowercase()), p.success))
        };
        let event_id = event.as_ref().map(|e| e.id.clone());
        let can_respond = !inv.is_cancellation() && event.as_ref().is_some_and(|e| e.is_invitation());
        let response_button = |label: &'static str, response: ResponseStatus, icon_name: &'static str, cx: &mut Context<Self>| {
            let id = event_id.clone();
            Button::new(SharedString::from(format!("inv-{label}")))
                .small()
                .icon(icon(icon_name).size(px(14.)))
                .label(label)
                .when(my == Some(response), |b| b.primary())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(id) = id.clone() {
                        this.respond_to_event(id, response, window, cx);
                    }
                }))
        };
        v_flex()
            .gap(px(10.))
            .px(px(14.))
            .py(px(12.))
            .rounded(px(10.))
            .border_1()
            .border_color(p.divider)
            .bg(p.chip)
            .child(
                h_flex()
                    .items_start()
                    .gap(px(10.))
                    .child(icon("calendar").size(px(18.)).text_color(p.accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_size(crate::ui::ui_px(14.)).font_weight(FontWeight::SEMIBOLD).child(title))
                            .when(!when.is_empty(), |d| d.child(div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(when)))
                            .children(event.as_ref().and_then(|e| e.location.clone()).map(|l| div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(l))),
                    ),
            )
            .children(status_line.map(|(text, color)| div().text_size(crate::ui::ui_px(12.)).text_color(color).child(text)))
            .child(
                h_flex()
                    .gap(px(6.))
                    .when(can_respond, |r| {
                        r.child(response_button("Accept", ResponseStatus::Accepted, "check", cx))
                            .child(response_button("Tentative", ResponseStatus::Tentative, "circle-question-mark", cx))
                            .child(response_button("Decline", ResponseStatus::Declined, "x", cx))
                    })
                    .children(event_id.clone().map(|id| {
                        Button::new("show-in-calendar")
                            .ghost()
                            .small()
                            .icon(icon("calendar-days").size(px(14.)))
                            .label("Show in calendar")
                            .on_click(cx.listener(move |this, _, window, cx| this.show_event_in_calendar(id.clone(), window, cx)))
                    })),
            )
    }

    fn render_outbox_item(&self, d: &Draft, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let state = overlook_core::status::draft_state_label(&d.state);
        let id = d.id.clone();
        let cancellable = matches!(d.state, DraftState::Queued | DraftState::Failed(_));
        let undecided = matches!(d.state, DraftState::Uncertain | DraftState::Failed(_));
        let (resend_id, discard_id) = (d.id.clone(), d.id.clone());
        v_flex()
            .size_full()
            .px(px(28.))
            .pt(px(22.))
            .gap(px(14.))
            .child(div().text_size(crate::ui::ui_px(24.)).font_weight(FontWeight::SEMIBOLD).child(d.display_subject()))
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.muted)
                    .child(format!("To {}", d.to.iter().map(Address::to_header).collect::<Vec<_>>().join(", ")))
                    .when(d.request_read_receipt, |row| {
                        row.child("·").child(
                            h_flex()
                                .items_center()
                                .gap(px(4.))
                                .text_color(p.accent)
                                .child(icon("mail-check").size(px(13.)).text_color(p.accent))
                                .child("Read receipt requested"),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(p.chip)
                    .text_size(crate::ui::ui_px(13.))
                    .child(icon("clock").size(px(15.)).text_color(p.accent))
                    .child(state)
                    .child(div().flex_1())
                    .when(undecided, |row| {
                        row.child(
                            Button::new("outbox-resend")
                                .small()
                                .label("Send again")
                                .on_click(cx.listener(move |this, _, window, cx| this.resend_draft(resend_id.clone(), window, cx))),
                        )
                        .child(
                            Button::new("outbox-discard")
                                .small()
                                .label("Discard")
                                .on_click(cx.listener(move |this, _, window, cx| this.discard_send(discard_id.clone(), window, cx))),
                        )
                    })
                    .when(cancellable, |row| {
                        row.child(
                            Button::new("outbox-edit")
                                .small()
                                .label("Edit message")
                                .on_click(cx.listener(move |this, _, window, cx| this.cancel_send(id.clone(), window, cx))),
                        )
                    }),
            )
            .child(divider(&p))
            .child(
                div()
                    .text_size(crate::ui::ui_px(15.))
                    .line_height(crate::ui::ui_px(24.))
                    .max_w(px(760.))
                    .child(match self.outbox_preview.as_ref().filter(|p| p.draft_id == d.id) {
                        Some(preview) => self
                            .browser_message_body(
                                format!("outbox-{}", d.id),
                                preview.revision,
                                || preview.html.clone(),
                                preview.source.as_ref(),
                                preview.allow_remote,
                                cx,
                            )
                            .0,
                        None => div().min_h(px(120.)).into_any_element(),
                    }),
            )
    }
}

fn read_receipt_banner_copy(receipt: &ReadReceipt, sender: Option<&Address>) -> (&'static str, String) {
    (receipt.summary_banner(), receipt.detail_summary(sender))
}

fn sent_receipts_banner_title(receipts: &[ConfirmedReadReceipt]) -> &'static str {
    if receipts.len() == 1 {
        receipts[0].receipt.summary_banner()
    } else if receipts.iter().any(|r| r.receipt.is_displayed()) {
        overlook_core::read_receipt::CONFIRMED_READ_RECEIPTS_PLURAL_LABEL
    } else {
        "Disposition receipts from recipients' mail clients"
    }
}

fn format_sent_receipt_row(entry: &ConfirmedReadReceipt, zone: &overlook_core::tz::TimeZone) -> String {
    let when = format_full(entry.received_at, zone);
    let detail = entry.receipt.detail_summary(Some(&entry.sender));
    format!("{detail} Received {when}.")
}

fn safe_inline_image_mime(mime_type: &str) -> Option<&'static str> {
    let base = mime_type.split(';').next().unwrap_or("").trim();
    if base.eq_ignore_ascii_case("image/png") {
        Some("image/png")
    } else if base.eq_ignore_ascii_case("image/jpeg") {
        Some("image/jpeg")
    } else if base.eq_ignore_ascii_case("image/gif") {
        Some("image/gif")
    } else if base.eq_ignore_ascii_case("image/webp") {
        Some("image/webp")
    } else if base.eq_ignore_ascii_case("image/bmp") {
        Some("image/bmp")
    } else if base.eq_ignore_ascii_case("image/avif") {
        Some("image/avif")
    } else {
        None
    }
}

fn is_safe_inline_data_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("data:") else {
        return false;
    };
    let Some((mime, payload)) = rest.split_once(";base64,") else {
        return false;
    };
    safe_inline_image_mime(mime).is_some()
        && payload
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Replaces `cid:` image references with already-encoded `data:` URLs.
fn apply_inline_image_urls(html: String, pairs: &[(String, String)]) -> String {
    if !html.contains("cid:") {
        return html;
    }
    let mut out = html;
    for (cid, url) in pairs {
        if !is_safe_inline_data_url(url) {
            continue;
        }
        let needle = format!("src=\"cid:{cid}\"");
        if !out.contains(&needle) {
            continue;
        }
        let replacement = format!("src=\"{url}\"");
        let count = out.matches(&needle).count();
        let growth = replacement.len().saturating_sub(needle.len()).checked_mul(count);
        if growth.and_then(|n| out.len().checked_add(n)).is_some_and(|n| n <= 8 * 1024 * 1024) {
            out = out.replace(&needle, &replacement);
        }
    }
    out
}

/// Reads a single inline image attachment from disk (up to 3 MiB) and base64-encodes it.
/// Blocking: call only on background threads.
fn encode_inline_image_file(path: &std::path::Path, mime_type: &str) -> Option<String> {
    use std::io::Read;
    const MAX_INLINE_BYTES: usize = 3 * 1024 * 1024;
    let mime = safe_inline_image_mime(mime_type)?;
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_INLINE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_INLINE_BYTES + 1) as u64).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_INLINE_BYTES {
        return None;
    }
    Some(format!("data:{mime};base64,{}", base64_encode(&bytes)))
}

/// Resolves `cid:` inline images directly from disk. Blocking: call only off the UI thread
/// (e.g. from `print_message` or `schedule_prerender`).
pub(super) fn resolve_inline_images_blocking(m: &Message, html: String) -> String {
    if !html.contains("cid:") {
        return html;
    }
    let pairs: Vec<(String, String)> = m
        .attachments
        .iter()
        .filter(|a| a.is_inline_image())
        .filter_map(|a| {
            let cid = a.content_id.as_deref()?;
            let path = a.local_path.as_deref().map(std::path::Path::new)?;
            let url = encode_inline_image_file(path, &a.mime_type)?;
            Some((cid.to_owned(), url))
        })
        .collect();
    apply_inline_image_urls(html, &pairs)
}

/// Keep actual files and orphaned inline parts available. A referenced logo is
/// already drawn in the body and should not become a duplicate attachment card.
fn embedded_in_body(attachment: &Attachment, body: &Body) -> bool {
    if !attachment.is_inline_image() { return false; }
    let (Some(cid), Some(html)) = (attachment.content_id.as_deref(), body.html.as_deref()) else { return false };
    ["\"", "'"].iter().any(|quote| html.contains(&format!("src={quote}cid:{cid}{quote}")))
}

fn attachment_card(a: &Attachment, p: &crate::theme::Palette, downloading: bool, downloaded: bool, thumbnail: Option<std::path::PathBuf>) -> Div {
    use overlook_core::attachment_policy::{risk, Risk};
    let risk = risk(&a.filename);
    let badge_bg = p.file_badge(&a.filename);
    let ext_color = match risk {
        Risk::Dangerous => Some(p.error),
        Risk::Caution => Some(p.warning),
        Risk::Safe => None,
    };
    h_flex()
        .items_center()
        .gap(px(12.))
        .w(px(300.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(8.))
        .border_1()
        .border_color(p.divider)
        .bg(p.surface)
        .child(match thumbnail {
            Some(path) => div().flex_none().size(px(36.)).rounded(px(6.)).overflow_hidden().bg(p.chip).child(img(path).size_full().object_fit(ObjectFit::Cover)),
            None => div()
                .flex_none()
                .size(px(36.))
                .rounded(px(6.))
                .bg(badge_bg.0)
                .text_color(badge_bg.1)
                .flex()
                .items_center()
                .justify_center()
                .text_size(crate::ui::ui_px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(a.badge()),
        })
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child({
                    // Keep the extension visible however long the name is: the stem
                    // shrinks with an ellipsis while the ".ext" tail never does.
                    let (stem, ext) = split_extension(&a.filename);
                    h_flex()
                        .min_w_0()
                        .text_size(crate::ui::ui_px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(div().min_w_0().truncate().child(stem.to_owned()))
                        .when(!ext.is_empty(), |d| {
                            d.child(div().flex_none().when_some(ext_color, |d, color| d.text_color(color).font_weight(FontWeight::SEMIBOLD)).child(ext.to_owned()))
                        })
                })
                .child(
                    div()
                        .text_size(crate::ui::ui_px(11.))
                        .text_color(p.muted)
                        .child(if downloading {
                            format!("{} · Downloading…", a.human_size())
                        } else if downloaded {
                            format!("{} · {}", a.human_size(), if a.is_image() || (a.is_pdf() && crate::pdf_preview::available()) { "Preview" } else { "Open" })
                        } else {
                            format!("{} · Click to download", a.human_size())
                        }),
                ),
        )
}

/// Hover text for an attachment card: the full name (the card truncates long ones) plus
/// a warning line for risky types.
fn attachment_tooltip(a: &Attachment) -> String {
    use overlook_core::attachment_policy::{risk, Risk};
    match risk(&a.filename) {
        Risk::Dangerous => format!("{}\nProgram or script. Overlook won’t open it; only save it if you trust the sender.", a.filename),
        Risk::Caution => format!("{}\nCan carry hidden programs or macros, or lead to a fake sign-in page. Check the sender before opening.", a.filename),
        Risk::Safe => a.filename.clone(),
    }
}

/// Splits `report.final.pdf` into (`report.final`, `.pdf`) so the extension can be
/// pinned while the stem truncates. Dotfiles and names without a short extension
/// return an empty tail.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 12 && !name[i + 1..].contains(' ') => name.split_at(i),
        _ => (name, ""),
    }
}

/// Standard base64 with padding, enough for `data:` URLs.
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

/// The first part of a body as plain text, for the placeholder shown while Chromium renders.
fn placeholder_text(source: &str) -> String {
    let text = overlook_core::sanitize::html_to_text(source);
    let mut out: String = text.chars().take(4000).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    out
}

#[derive(Clone)]
pub(super) struct NativeText {
    fp: u64,
    html: SharedString,
    has_content: bool,
    too_large: bool,
}

impl NativeText {
    fn new(fp: u64, text: &str, too_large: bool) -> Self {
        Self { fp, html: plain_text_html(text).into(), has_content: !text.trim().is_empty(), too_large }
    }
}

fn body_fingerprint(body: &Body) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for part in [&body.text, &body.html] {
        let part = part.as_deref();
        part.is_some().hash(&mut h);
        let part = part.unwrap_or_default();
        part.len().hash(&mut h);
        part.as_bytes().get(..256).hash(&mut h);
        part.as_bytes().get(part.len().saturating_sub(256)..).hash(&mut h);
    }
    h.finish()
}

/// Plain text as simple HTML for the native text view: lines kept, links clickable.
fn plain_text_html(text: &str) -> String {
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }
    let mut out = String::new();
    for paragraph in text.replace("\r\n", "\n").split("\n\n") {
        out.push_str("<p>");
        for (i, line) in paragraph.split('\n').enumerate() {
            if i > 0 {
                out.push_str("<br>");
            }
            for (j, word) in line.split(' ').enumerate() {
                if j > 0 {
                    out.push(' ');
                }
                let inner = word.trim_start_matches(['(', '<', '[', '"', '\'']);
                let lead = &word[..word.len() - inner.len()];
                let bare = inner.trim_end_matches(['.', ',', ')', ';', ':', '!', '?', '>', ']', '"', '\'']);
                if bare.starts_with("https://") || bare.starts_with("http://") {
                    out.push_str(&format!("{2}<a href=\"{0}\">{0}</a>{1}", escape(bare), escape(&inner[bare.len()..]), escape(lead)));
                } else {
                    out.push_str(&escape(word));
                }
            }
        }
        out.push_str("</p>");
    }
    out
}

#[derive(IntoElement)]
struct NativeTextBody {
    id: SharedString,
    html: SharedString,
    has_content: bool,
    font_family: SharedString,
    font_size: f32,
    appearance: EmailBodyAppearance,
}

impl RenderOnce for NativeTextBody {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let initial_html = self.html.clone();
        let initial_last = self.html.clone();
        let state = window.use_keyed_state(
            SharedString::from(format!("{}/state", self.id)),
            cx,
            move |_, cx| gpui_kit::base::text::TextViewState::html(initial_html.as_str(), cx),
        );
        let last_html = window.use_keyed_state(
            SharedString::from(format!("{}/last-html", self.id)),
            cx,
            move |_, _| initial_last,
        );
        if *last_html.read(cx) != self.html {
            let next = self.html.clone();
            last_html.update(cx, |slot, _| *slot = next);
            state.update(cx, |s, cx| s.set_text(self.html.as_str(), cx));
        }
        let context_link = window.use_keyed_state(
            SharedString::from(format!("{}/context-link", self.id)),
            cx,
            |_, _| None::<String>,
        );
        let has_content = self.has_content;
        let menu_state = state.clone();
        let menu_link = context_link.clone();
        let open_link = context_link.clone();
        let copy_link = context_link;
        let line_height = (self.font_size * 1.5).round();
        let mut style = gpui_kit::base::text::TextViewStyle::default()
            .with_foreground(rgb(self.appearance.ink).into());
        if self.appearance.dark {
            let palette = cx.palette();
            style = style.with_link(palette.accent).with_selection(palette.selection);
        }
        div()
            .id(SharedString::from(format!("{}/wrap", self.id)))
            .px(px(8.))
            .py(px(8.))
            .font_family(self.font_family)
            .text_size(px(self.font_size))
            .line_height(px(line_height))
            .on_action(move |_: &super::context_menu::OpenContextLink, _, cx| {
                if let Some(url) = open_link
                    .read(cx)
                    .as_deref()
                    .filter(|u| crate::browser_body::allowed_url(u))
                {
                    cx.open_url(url);
                }
            })
            .on_action(move |_: &super::context_menu::CopyContextLink, _, cx| {
                if let Some(url) = copy_link.read(cx).as_deref() {
                    cx.write_to_clipboard(ClipboardItem::new_string(url.to_owned()));
                }
            })
            .on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, window, cx| {
                let (focus, link) = {
                    let view = menu_state.read(cx);
                    let link = view
                        .link_at(event.position)
                        .map(|u| u.to_string())
                        .filter(|u| crate::browser_body::allowed_url(u));
                    (view.focus_handle().clone(), link)
                };
                let has_link = link.is_some();
                menu_link.update(cx, |slot, _| *slot = link);
                let position = event.position;
                let has_selection = !gpui_kit::base::TextSelection::selected_text(window, cx)
                    .trim()
                    .is_empty();
                let menu = super::context_menu::ReadOnlyEmailMenuState {
                    has_selection,
                    has_content,
                    has_link,
                };
                window.defer(cx, move |window, cx| {
                    focus.focus(window, cx);
                    menu.build().show(position, window, cx);
                });
                window.prevent_default();
                cx.stop_propagation();
            })
            .child(
                gpui_kit::base::text::TextView::new(&state)
                    .style(style)
                    .selectable(true)
                    .on_link_click(|url, _, _, cx| {
                        if crate::browser_body::allowed_url(url) {
                            cx.open_url(url);
                        }
                    }),
            )
    }
}

fn email_paper(body: impl IntoElement, appearance: EmailBodyAppearance, cx: &App) -> Div {
    // Native gutters also supply the colors for loading text and render errors.
    div().w_full().min_w_0().px(px(20.)).pt(px(6.)).pb(px(12.)).rounded(px(6.))
        .bg(rgb(appearance.paper)).text_color(rgb(appearance.ink))
        // The dark panel meets a similarly colored card. An inset outline marks the
        // same rounded edge the white surface provides, without shifting the content.
        .when(appearance.dark, |d| {
            d.shadow(vec![BoxShadow {
                color: cx.palette().divider,
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(1.),
                inset: true,
            }])
        })
        .child(body)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MessageHeaderDetails {
    from: Address,
    reply_to: Option<Address>,
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
    full_date: String,
    subject: String,
    account: Option<String>,
}

impl MessageHeaderDetails {
    fn from_message(
        m: &Message,
        owner: &Address,
        account_count: usize,
        zone: &overlook_core::tz::TimeZone,
    ) -> Self {
        let from = if m.is_outgoing { owner.clone() } else { m.from.clone() };
        let reply_to = m
            .reply_to
            .as_ref()
            .filter(|rt| !rt.email.eq_ignore_ascii_case(&from.email))
            .cloned();
        let to = if m.to.is_empty() {
            vec![owner.clone()]
        } else {
            m.to.clone()
        };
        let base_date = overlook_core::time::format_full(m.date, zone);
        let tz_abbr = overlook_core::tz::in_zone(m.date, zone)
            .strftime("%Z")
            .to_string();
        let full_date = if !tz_abbr.is_empty() && !base_date.contains(&tz_abbr) {
            format!("{base_date} {tz_abbr}")
        } else {
            base_date
        };
        let account = (account_count > 1).then(|| format_header_address(owner));
        Self {
            from,
            reply_to,
            to,
            cc: m.cc.clone(),
            bcc: m.bcc.clone(),
            full_date,
            subject: m.subject.trim().to_owned(),
            account,
        }
    }
}

fn format_header_address(addr: &Address) -> String {
    match &addr.name {
        Some(name) if !name.trim().is_empty() && !name.trim().eq_ignore_ascii_case(&addr.email) => {
            format!("{} <{}>", name.trim(), addr.email)
        }
        _ => addr.email.clone(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_text_links_keep_surrounding_punctuation_outside() {
        let html = super::plain_text_html("Reset password (https://example.test/reset?token=a&b=1). Or <https://example.test/>");
        assert!(html.contains(r#"(<a href="https://example.test/reset?token=a&amp;b=1">https://example.test/reset?token=a&amp;b=1</a>)."#), "{html}");
        assert!(html.contains(r#"&lt;<a href="https://example.test/">https://example.test/</a>&gt;"#), "{html}");
        assert!(super::plain_text_html("<b>(https://x.test/\"><img>)").contains("&lt;b&gt;"));
    }

    #[test]
    fn body_fingerprint_tracks_each_part() {
        use overlook_core::Body;
        let body = |text: Option<&str>, html: Option<&str>| Body { text: text.map(str::to_owned), html: html.map(str::to_owned) };
        let fp = |b: &Body| super::body_fingerprint(b);
        assert_eq!(fp(&body(Some("a"), Some("<p>a</p>"))), fp(&body(Some("a"), Some("<p>a</p>"))));
        assert_ne!(fp(&body(Some("a"), None)), fp(&body(None, Some("a"))));
        assert_ne!(fp(&body(Some("a"), Some("<p>a</p>"))), fp(&body(Some("a"), Some("<p>b</p>"))));
        assert_ne!(fp(&body(None, None)), fp(&body(Some(""), None)));
    }

    #[test]
    fn split_extension_pins_the_real_extension() {
        assert_eq!(super::split_extension("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx.txt"), ("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", ".txt"));
        assert_eq!(super::split_extension("report.final.pdf"), ("report.final", ".pdf"));
        assert_eq!(super::split_extension("archive.tar.gz"), ("archive.tar", ".gz"));
        assert_eq!(super::split_extension("README"), ("README", ""));
        assert_eq!(super::split_extension(".bashrc"), (".bashrc", ""));
        assert_eq!(super::split_extension("Notes from the meeting. Final"), ("Notes from the meeting. Final", ""));
    }

    #[test]
    fn inline_images_are_not_duplicated_but_orphans_remain_accessible() {
        let image = overlook_core::Attachment { id: "image".into(), message_id: "message".into(), filename: "logo.png".into(), mime_type: "image/png".into(), size_bytes: 12, local_path: None, provider_id: None, content_id: Some("logo@example.test".into()) };
        for html in ["<img src=\"cid:logo@example.test\">", "<img src='cid:logo@example.test'>"] {
            assert!(super::embedded_in_body(&image, &overlook_core::Body { html: Some(html.into()), text: None }));
        }
        assert!(!super::embedded_in_body(&image, &overlook_core::Body { html: Some("<p>No logo here.</p>".into()), text: None }));
        assert!(!super::embedded_in_body(&image, &overlook_core::Body::default()));
    }

    #[test]
    fn plain_text_keeps_lines_escapes_markup_and_links_urls() {
        let html = super::plain_text_html("Hi <b>&\nSee https://example.com/a?b=1&c=2.\n\nBye");
        assert_eq!(
            html,
            "<p>Hi &lt;b&gt;&amp;<br>See <a href=\"https://example.com/a?b=1&amp;c=2\">https://example.com/a?b=1&amp;c=2</a>.</p><p>Bye</p>"
        );
    }

    #[test]
    fn placeholder_is_plain_text_and_bounded() {
        assert_eq!(super::placeholder_text("<p>Hello <b>there</b></p>").trim(), "Hello there");
        assert!(super::placeholder_text(&"x".repeat(10_000)).chars().count() <= 4001);
    }

    #[test]
    fn read_receipt_banners_describe_confirmation_as_recipient_client_receipt() {
        let receipt = overlook_core::read_receipt::parse_mdn(
            "Reporting-UA: mail.northstar.example; Mozilla Thunderbird 128.0\r\n\
             Final-Recipient: rfc822; maya@northstar.example\r\n\
             Original-Message-ID: <sent-1@overlook.example>\r\n\
             Disposition: manual-action/MDN-sent-manually; displayed\r\n",
        )
        .unwrap();
        let sender = overlook_core::Address::named("Maya Chen", "maya@northstar.example");
        let (title, detail) = super::read_receipt_banner_copy(&receipt, Some(&sender));
        assert_eq!(title, "Read receipt from the recipient's mail client");
        assert!(detail.contains("maya@northstar.example"), "{detail}");
        assert!(detail.contains("Mozilla Thunderbird 128.0"), "{detail}");

        let confirmed = overlook_core::ConfirmedReadReceipt {
            receipt_message_id: overlook_core::MessageId::from("mdn-1"),
            received_at: overlook_core::tz::parse_rfc3339("2026-10-14T10:02:00-07:00").unwrap(),
            sender,
            receipt: receipt.clone(),
        };
        assert_eq!(
            super::sent_receipts_banner_title(std::slice::from_ref(&confirmed)),
            "Read receipt from the recipient's mail client"
        );
        let row = super::format_sent_receipt_row(&confirmed, &overlook_core::tz::TimeZone::UTC);
        assert!(row.contains("maya@northstar.example"), "{row}");
        assert!(row.contains("Received "), "{row}");
        assert_eq!(
            super::sent_receipts_banner_title(&[confirmed.clone(), confirmed]),
            "Read receipts from recipients' mail clients"
        );
    }

    #[test]
    fn expanded_header_details_show_all_recipients_and_dedup_reply_to() {
        let owner = overlook_core::Address::named("Jason", "jason@example.com");
        let m = overlook_core::Message {
            id: overlook_core::MessageId::from("m1"),
            account_id: overlook_core::AccountId::from("acct"),
            conversation_id: overlook_core::ConversationId::from("c1"),
            provider_id: None,
            from: overlook_core::Address::named("Alice Chen", "alice@example.com"),
            to: (0..8)
                .map(|i| overlook_core::Address::named(&format!("Recip {i}"), &format!("r{i}@example.com")))
                .collect(),
            cc: vec![overlook_core::Address::named("Escrow", "escrow@example.com")],
            bcc: vec![overlook_core::Address::new(None, "audit@example.com")],
            reply_to: Some(overlook_core::Address::named("Alice Reply", "reply@example.com")),
            subject: "Full Header Subject".into(),
            snippet: String::new(),
            body: overlook_core::Body::default(),
            date: overlook_core::tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap(),
            is_read: true,
            is_starred: false,
            is_outgoing: false,
            label_ids: std::collections::BTreeSet::new(),
            attachments: Vec::new(),
            rfc_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        };
        let details = super::MessageHeaderDetails::from_message(&m, &owner, 2, &overlook_core::tz::TimeZone::UTC);
        assert_eq!(details.to.len(), 8);
        assert_eq!(details.cc.len(), 1);
        assert_eq!(details.bcc.len(), 1);
        assert_eq!(details.reply_to.as_ref().map(|a| a.email.as_str()), Some("reply@example.com"));
        assert_eq!(details.account.as_deref(), Some("Jason <jason@example.com>"));
        assert!(details.full_date.contains("2026") && details.full_date.contains("UTC"), "{}", details.full_date);
        assert_eq!(super::format_header_address(&details.from), "Alice Chen <alice@example.com>");
        assert_eq!(super::format_header_address(&details.bcc[0]), "audit@example.com");

        // Reply-To matching From is omitted; single-account hides Account row.
        let mut same_rt = m;
        same_rt.reply_to = Some(overlook_core::Address::named("Alice", "ALICE@example.com"));
        let compact_acct = super::MessageHeaderDetails::from_message(&same_rt, &owner, 1, &overlook_core::tz::TimeZone::UTC);
        assert_eq!(compact_acct.reply_to, None);
        assert_eq!(compact_acct.account, None);
    }

    #[test]
    fn encode_inline_image_file_allows_only_safe_raster_mimes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.bin");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();

        for (input, expected) in [
            ("image/png", "data:image/png;base64,"),
            ("IMAGE/JPEG; charset=utf-8", "data:image/jpeg;base64,"),
            (" image/gif ; name=\"a.gif\"", "data:image/gif;base64,"),
            ("Image/WebP", "data:image/webp;base64,"),
            ("image/bmp", "data:image/bmp;base64,"),
            ("image/avif", "data:image/avif;base64,"),
        ] {
            let encoded = super::encode_inline_image_file(&path, input)
                .unwrap_or_else(|| panic!("expected {input} to be allowed"));
            assert!(encoded.starts_with(expected), "{input} -> {encoded}");
        }

        for rejected in [
            "image/svg+xml",
            "image/svg+xml; charset=utf-8",
            "text/html",
            "application/javascript",
            "",
            "   ;charset=utf-8",
            "image/png\" onload=\"alert(1)",
            "image/png<script>alert(1)</script>",
            "image/png\nX-Injected: 1",
        ] {
            assert_eq!(
                super::encode_inline_image_file(&path, rejected),
                None,
                "expected {rejected:?} to be rejected"
            );
        }
    }

    #[test]
    fn apply_inline_image_urls_replaces_safe_urls_and_skips_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logo.png");
        std::fs::write(&path, b"PNGDATA").unwrap();
        let encoded = super::encode_inline_image_file(&path, "IMAGE/PNG; name=logo.png").unwrap();

        let html = r#"<img src="cid:safe@img"><img src="cid:bad@img">"#.to_owned();
        let pairs = vec![
            ("safe@img".to_owned(), encoded.clone()),
            ("bad@img".to_owned(), "data:image/svg+xml;base64,PHN2Zz4=".to_owned()),
            ("bad@img".to_owned(), r#"data:image/png;base64,AAA" onerror="alert(1)"#.to_owned()),
        ];
        let out = super::apply_inline_image_urls(html, &pairs);
        assert_eq!(
            out,
            format!(r#"<img src="{encoded}"><img src="cid:bad@img">"#)
        );
    }
}
