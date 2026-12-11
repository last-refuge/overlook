//! Composer: new message, reply, and forward, with durable autosave to the local store.

use super::MailWindow;
use crate::assets::icon;
use crate::theme::ActivePalette;
use gpui_kit::component::button::{Button, ButtonVariants};
use super::mail_highlight::{list_marker_len, MailHighlighter, LANGUAGE};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputHighlighter, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Sizable};
use overlook_core::compose::render_markdown;
use overlook_core::recipients::{inline_suggestion, RecipientField, RecipientQuery};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use gpui_kit::base::{h_flex, v_flex};
use overlook_core::status::draft_state_label;
use overlook_core::time::{format_clock, now};
use overlook_core::*;
use std::time::{Duration, Instant};

/// A bounded opening reveal, not a sticky scroll-to-composer mode.
struct ComposerReveal {
    until: Instant,
    last_layout: Option<(Pixels, Pixels, Pixels)>,
    stable_since: Instant,
    settle_task: Option<Task<()>>,
}

/// Position the whole composer prominently, while keeping its beginning visible
/// when a short pane cannot fit every control. Scroll extents are layout-derived.
fn reveal_offset(offset: Pixels, top: Pixels, height: Pixels, viewport: Pixels, max: Pixels) -> Pixels {
    let target = ((viewport - height) * 0.5).max(px(12.));
    (offset + target - top).min(px(0.)).max(-max)
}

pub struct Composer {
    _edit_guard: overlook_store::DraftEditGuard,
    pub draft: Draft,
    pub to: Entity<InputState>,
    pub cc: Entity<InputState>,
    pub bcc: Entity<InputState>,
    pub subject: Entity<InputState>,
    pub body: Entity<EditorState>,
    /// The message being replied to or forwarded, for the quoted block.
    pub source: Option<Message>,
    pub preview: bool,
    pub quote_shown: bool,
    /// Monotonic counter bumped whenever draft body/signature/attachments/kind change.
    pub content_revision: u64,
    /// Cached resolved preview HTML `(content_revision, font, html)` prepared off `render()`.
    pub preview_cache: Option<(u64, Option<overlook_core::prefs::OutgoingFont>, String)>,
    pub preview_gen: u64,
    /// Cached `history_preview` HTML `(source_id, draft_kind, html)` prepared off `render()`.
    pub quote_cache: Option<(MessageId, DraftKind, String)>,
    pub quote_gen: u64,
    /// The draft's signature as the composer draws it under the editor.
    pub signature_view: Option<SharedString>,
    pub show_cc: bool,
    pub show_bcc: bool,
    pub show_headers: bool,
    pub dirty: bool,
    pub last_saved: Option<i64>,
    pub save_generation: u64,
    pub suggestions: Vec<Address>,
    recipient_query: Option<RecipientQuery>,
    /// The suggestion shown as faint text inside a recipient field, and the field, for Tab.
    ghost: Option<(RecipientField, Address)>,
    pub error: Option<String>,
    /// Attachments of a forwarded message are still being copied into the draft.
    pub attaching: bool,
    pub pending_saves: usize,
    pub _subscriptions: Vec<Subscription>,
    reveal: Option<ComposerReveal>,
    pub(super) scroll: ScrollHandle,
    pub(super) preview_scroll: ScrollHandle,
    focused_header: Option<usize>,
}

impl Composer {
    fn recipient_input(&self, field: RecipientField) -> &Entity<InputState> {
        match field {
            RecipientField::To => &self.to,
            RecipientField::Cc => &self.cc,
            RecipientField::Bcc => &self.bcc,
        }
    }
}

/// A handoff recreates window-bound input subscriptions while retaining raw
/// unfinished address fields, draft identity, selection and presentation choices.
pub(super) struct ComposerTransfer {
    pub draft: Draft,
    headers: [(String, std::ops::Range<usize>); 4],
    focused_header: Option<usize>,
    selection: std::ops::Range<usize>,
    source: Option<Message>,
    preview: bool,
    history: bool,
    show_cc: bool,
    show_bcc: bool,
    show_headers: bool,
}

impl MailWindow {
    pub(super) fn composer_transfer(&self, cx: &App) -> ComposerTransfer {
        let c = self.composer.as_ref().expect("a handoff requires an open composer");
        ComposerTransfer {
            draft: c.draft.clone(),
            headers: [&c.to, &c.cc, &c.bcc, &c.subject].map(|s| (s.read(cx).value().to_string(), s.read(cx).selected_range())),
            focused_header: c.focused_header,
            selection: c.body.read(cx).selected_range(),
            source: c.source.clone(), preview: c.preview, history: c.quote_shown,
            show_cc: c.show_cc, show_bcc: c.show_bcc, show_headers: c.show_headers,
        }
    }

    pub(super) fn restore_composer_transfer(&mut self, transfer: ComposerTransfer, window: &mut Window, cx: &mut Context<Self>) {
        self.open_composer(transfer.draft, window, cx);
        if let Some(c) = &mut self.composer {
            for (input, (value, selection)) in [&c.to, &c.cc, &c.bcc, &c.subject].into_iter().zip(transfer.headers) {
                input.update(cx, |input, cx| { input.set_value(value, window, cx); input.set_selected_range(selection, cx); });
            }
            c.body.update(cx, |body, cx| body.set_selected_range(transfer.selection, cx));
            c.source = transfer.source; c.preview = transfer.preview; c.quote_shown = transfer.history;
            c.show_cc = transfer.show_cc; c.show_bcc = transfer.show_bcc; c.show_headers = transfer.show_headers;
        }
        self.prepare_composer_preview(cx);
        self.prepare_composer_quote(cx);
        self.reveal_current_composer(window, cx);
        if let Some(index) = transfer.focused_header {
            if let Some(c) = &self.composer {
                if let Some(input) = [&c.to, &c.cc, &c.bcc, &c.subject].get(index) {
                    input.update(cx, |input, cx| input.focus(window, cx));
                }
            }
        }
    }

    pub(super) fn toggle_read_receipt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = self.composer.as_mut() {
            c.draft.request_read_receipt = !c.draft.request_read_receipt;
        }
        self.composer_changed(window, cx);
    }

    pub(super) fn toggle_message_history(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self.composer.as_mut().filter(|c| c.source.is_some()) {
            c.quote_shown = !c.quote_shown;
            self.cancel_composer_reveal();
            if self.composer.as_ref().is_some_and(|c| c.quote_shown) {
                self.prepare_composer_quote(cx);
            }
            cx.notify();
        }
    }

    /// Prepares the composer Preview HTML (including markdown + `resolve_draft_images`)
    /// off the UI thread so `render_composer` never reads disk or parses markdown per frame.
    pub(super) fn prepare_composer_preview(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_mut().filter(|c| c.preview) else { return };
        let font = self.prefs.fonts.outgoing_font();
        let rev = c.content_revision;
        if let Some((cached_rev, cached_font, _)) = &c.preview_cache {
            if *cached_rev == rev && *cached_font == font {
                return;
            }
        }
        c.preview_gen = c.preview_gen.wrapping_add(1);
        let gen = c.preview_gen;
        let mut draft = c.draft.clone();
        let draft_id = draft.id.clone();
        cx.spawn(async move |this, cx| {
            let html = cx
                .background_spawn({
                    let font = font.clone();
                    async move {
                        draft.body_html = (!draft.body_text.trim().is_empty()).then(|| render_markdown(&draft.body_text));
                        super::signature::resolve_draft_images(
                            &overlook_core::compose::outgoing_bodies_with_font(&draft, None, font.as_ref()).html,
                            &draft.attachments,
                        )
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id && c.preview_gen == gen) {
                    c.preview_cache = Some((rev, font, html));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Prepares the composer quoted history HTML off the UI thread so `render_quote_block`
    /// never calls `history_preview` on every frame.
    pub(super) fn prepare_composer_quote(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_mut().filter(|c| c.quote_shown) else { return };
        let Some(source) = c.source.clone() else { return };
        let kind = c.draft.kind;
        if let Some((cached_source, cached_kind, _)) = &c.quote_cache {
            if *cached_source == source.id && *cached_kind == kind {
                return;
            }
        }
        c.quote_gen = c.quote_gen.wrapping_add(1);
        let gen = c.quote_gen;
        let draft = c.draft.clone();
        let draft_id = draft.id.clone();
        let source_id = source.id.clone();
        cx.spawn(async move |this, cx| {
            let safe = cx
                .background_spawn(async move {
                    overlook_core::compose::history_preview(&draft, &source, overlook_core::sanitize::RemoteContent::Allowed)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id && c.quote_gen == gen) {
                    c.quote_cache = Some((source_id, kind, safe));
                    cx.notify();
                }
            });
        })
        .detach();
    }
    /// Opens the composer for `draft`, creating the input entities and autosave wiring.
    pub(super) fn open_composer(&mut self, mut draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        crate::watchdog::mark("open composer");
        self.close_composer(window, cx);
        let edit_guard = self.store.edit_draft(&draft.id);
        let saved = self.store.draft(&draft.id).ok().flatten();
        let last_saved = saved.as_ref().map(|d| d.updated_at);
        if let Some(saved) = saved { draft = saved; }
        let join = |list: &[Address]| list.iter().map(Address::to_header).collect::<Vec<_>>().join(", ");
        let to = cx.new(|cx| InputState::new(window, cx).placeholder("Recipients").default_value(join(&draft.to)));
        let cc = cx.new(|cx| InputState::new(window, cx).placeholder("Cc").default_value(join(&draft.cc)));
        let bcc = cx.new(|cx| InputState::new(window, cx).placeholder("Bcc").default_value(join(&draft.bcc)));
        let subject = cx.new(|cx| InputState::new(window, cx).placeholder("Add a subject").default_value(draft.subject.clone()));
        let p = *cx.palette();
        let (accent, muted, code_bg) = (p.accent, p.muted, p.chip);
        let factory: gpui_kit::component::input::InputHighlighterFactory = Rc::new(move |language: &str| {
            (language == LANGUAGE).then(|| Box::new(MailHighlighter::new(accent, muted, code_bg)) as Box<dyn InputHighlighter>)
        });
        let body = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(LANGUAGE)
                .line_number(false)
                .soft_wrap(true)
                .placeholder("Write your message…")
                .default_value(draft.body_text.clone());
            state.set_highlighter_factory(factory, cx);
            state.set_indent_guides(false, window, cx);
            state
        });
        let source = draft.in_reply_to.as_ref().and_then(|id| self.store.message(id).ok().flatten());
        let signature_view = super::signature::signature_view(&draft);

        let mut subs = Vec::new();
        for state in [&to, &cc, &bcc, &subject] {
            subs.push(cx.subscribe_in(state, window, |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.composer_changed(window, cx),
                // Ctrl+Enter sends from any field; plain Enter in a header field moves on.
                InputEvent::PressEnter { secondary: true, .. } => this.send_composer(window, cx),
                InputEvent::PressEnter { .. } => this.focus_next_composer_field(window, cx),
                InputEvent::Focus => {
                    if let Some(c) = &mut this.composer {
                        c.focused_header = [&c.to, &c.cc, &c.bcc, &c.subject].iter().position(|input| input.entity_id() == state.entity_id());
                    }
                    this.refresh_recipient_suggestions(window, cx);
                },
                // Tab on the suggestion shown inside the field.
                InputEvent::AcceptSuggestion => this.accept_inline_suggestion(window, cx),
                _ => {}
            }));
        }
        // Caret movement and selecting existing reply recipients do not emit
        // Change. Observe them too, without dirtying/autosaving the draft.
        for state in [&to, &cc, &bcc] {
            subs.push(cx.observe_in(state, window, |this, state, window, cx| {
                if state.read(cx).focus_handle(cx).is_focused(window) {
                    this.refresh_recipient_suggestions(window, cx);
                }
            }));
        }
        subs.push(cx.subscribe_in(&body, window, |this, _state, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.composer_changed(window, cx),
            InputEvent::PressEnter { secondary: true, .. } => this.send_composer(window, cx),
            InputEvent::PressEnter { .. } => this.continue_list(window, cx),
            InputEvent::Focus => {
                if let Some(c) = &mut this.composer { c.focused_header = None; }
                this.refresh_recipient_suggestions(window, cx);
            },
            _ => {}
        }));

        let show_cc = !draft.cc.is_empty();
        let show_bcc = !draft.bcc.is_empty();
        self.composer = Some(Composer {
            _edit_guard: edit_guard,
            draft,
            to: to.clone(),
            cc,
            bcc,
            subject,
            body: body.clone(),
            source,
            preview: false,
            quote_shown: false,
            content_revision: 1,
            preview_cache: None,
            preview_gen: 0,
            quote_cache: None,
            quote_gen: 0,
            signature_view,
            show_cc,
            show_bcc,
            show_headers: false,
            dirty: false,
            last_saved,
            save_generation: 0,
            suggestions: Vec::new(),
            recipient_query: None,
            ghost: None,
            error: None,
            attaching: false,
            pending_saves: 0,
            _subscriptions: subs,
            reveal: None,
            scroll: ScrollHandle::new(),
            preview_scroll: ScrollHandle::new(),
            focused_header: None,
        });
        self.reveal_current_composer(window, cx);
    }

    pub(super) fn cancel_composer_reveal(&mut self) {
        if let Some(c) = self.composer.as_mut() { c.reveal = None; }
    }

    pub(super) fn composer_is_inline(&self) -> bool {
        self.composer_owner.is_none()
            && self.composer.as_ref().is_some_and(|c| {
                c.draft.kind != DraftKind::New
                    && self.selected.as_ref().is_some_and(|sel| {
                        sel.account_id == c.draft.account_id
                            && c.draft.conversation_id.as_ref() == Some(&sel.id)
                    })
            })
    }

    pub(super) fn reuse_reply(&mut self, kind: DraftKind, source: &Message, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.reuse_local_reply(kind, source, window, cx)
            || self.activate_detached_reply(kind, source, cx)
    }

    /// Reuses an existing reply composer in this window only, without running cross-window
    /// lookup (so callers activating a matched editor from another window never re-enter
    /// the parent window's entity borrow).
    pub(super) fn reuse_local_reply(&mut self, kind: DraftKind, source: &Message, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let replies = |kind| matches!(kind, DraftKind::Reply | DraftKind::ReplyAll);
        let Some(current) = self.composer.as_ref().filter(|c| c.draft.in_reply_to.as_ref() == Some(&source.id)
            && (c.draft.kind == kind || (replies(c.draft.kind) && replies(kind)))) else { return false };
        if current.draft.kind != kind {
            self.sync_composer_fields(cx);
            let reply_acct = self.reply_account_for(source);
            let reply_owner = Address::named(&reply_acct.display_name, &reply_acct.email);
            let targets = Draft::in_response_to_with(reply_acct.id, kind, source, &reply_owner, now(), self.prefs.quote_on_reply);
            let join = |list: &[Address]| list.iter().map(Address::to_header).collect::<Vec<_>>().join(", ");
            let c = self.composer.as_mut().expect("the existing draft is being reused");
            c.draft.kind = kind;
            c.to.update(cx, |input, cx| input.set_value(join(&targets.to), window, cx));
            c.cc.update(cx, |input, cx| input.set_value(join(&targets.cc), window, cx));
            c.show_cc = !targets.cc.is_empty();
            c.quote_cache = None;
            self.composer_changed(window, cx);
            self.prepare_composer_quote(cx);
        }
        self.reveal_current_composer(window, cx);
        true
    }

    fn reader_composer_index(&self) -> usize {
        self.composer.as_ref().and_then(|c| c.draft.in_reply_to.as_ref())
            .and_then(|source| self.thread.iter().position(|m| &m.id == source))
            .map_or(1 + self.thread.len(), |index| 2 + index)
    }

    fn begin_composer_reveal(&mut self) {
        let inline = self.composer_is_inline();
        let Some(c) = self.composer.as_mut() else { return };
        c.reveal = inline.then(|| ComposerReveal {
            until: Instant::now() + Duration::from_secs(8),
            last_layout: None,
            stable_since: Instant::now(),
            settle_task: None,
        });
        if inline { self.reader_scroll.scroll_to_top_of_item(self.reader_composer_index()); }
    }

    pub(super) fn reveal_current_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_composer_reveal();
        let Some(c) = self.composer.as_mut() else { return };
        if c.to.read(cx).value().trim().is_empty() {
            c.to.update(cx, |state, cx| state.focus(window, cx));
        } else {
            c.body.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    /// This anchor lives on the viewport, so it prepaints even when the reply is
    /// thousands of pixels offscreen. The reply is a direct, measured scroll child.
    /// Late browser/history layout is followed only during opening and stops on input.
    /// Repaints are only triggered when the scroll offset or reveal state actually changes,
    /// avoiding a 60+ fps redraw storm during the settle window.
    pub(super) fn composer_reveal_anchor(&self, cx: &Context<Self>) -> AnyElement {
        let Some(c) = self.composer.as_ref().filter(|c| c.reveal.is_some()) else { return div().into_any_element() };
        let body = c.body.entity_id();
        let view = cx.entity().downgrade();
        canvas(move |_, window, _| {
            let view = view.clone();
            window.on_next_frame(move |_, cx| {
                view.update(cx, |this, cx| {
                    let ready = !this.thread_history_pending
                        && this.preparing_docs.borrow().is_empty()
                        && this.browser_bodies.borrow().values().all(|(_, _, body)| body.read(cx).layout_is_ready());
                    let viewport = this.reader_scroll.bounds();
                    let bounds = this.reader_scroll.bounds_for_item(this.reader_composer_index());
                    let Some(c) = this.composer.as_mut().filter(|c| c.body.entity_id() == body) else { return };
                    let Some(reveal) = c.reveal.as_mut() else { return };
                    let mut changed = false;
                    if let Some(bounds) = bounds.filter(|_| viewport.size.height > px(0.)) {
                        let layout = (bounds.top() - viewport.top(), bounds.size.height, viewport.size.height);
                        if reveal.last_layout != Some(layout) {
                            reveal.last_layout = Some(layout);
                            reveal.stable_since = Instant::now();
                            reveal.settle_task = None;
                        }
                        let offset = this.reader_scroll.offset();
                        let top = bounds.top() - viewport.top() + offset.y;
                        let next = reveal_offset(offset.y, top, bounds.size.height, viewport.size.height, this.reader_scroll.max_offset().y);
                        if next != offset.y {
                            this.reader_scroll.set_offset(point(offset.x, next));
                            changed = true;
                        }
                    }
                    let now_inst = Instant::now();
                    if now_inst >= reveal.until || (ready && reveal.last_layout.is_some() && reveal.stable_since.elapsed() >= Duration::from_millis(200)) {
                        c.reveal = None;
                        changed = true;
                    } else if !changed && reveal.settle_task.is_none() {
                        // Schedule a single check at the settle/expiry deadline instead of notifying every frame.
                        let wait = if ready && reveal.last_layout.is_some() {
                            Duration::from_millis(210).saturating_sub(reveal.stable_since.elapsed()).max(Duration::from_millis(20))
                        } else {
                            reveal.until.saturating_duration_since(now_inst).max(Duration::from_millis(50))
                        };
                        reveal.settle_task = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(wait).await;
                            let _ = this.update(cx, |this, cx| {
                                if let Some(r) = this.composer.as_mut().filter(|c| c.body.entity_id() == body).and_then(|c| c.reveal.as_mut()) {
                                    r.settle_task = None;
                                    cx.notify();
                                }
                            });
                        }));
                    }
                    if changed {
                        cx.notify();
                    }
                }).ok();
            });
        }, |_, _, _, _| {}).absolute().inset_0().into_any_element()
    }

    /// Enter in To/Cc/Bcc/Subject moves focus to the next field, ending in the body.
    fn focus_next_composer_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let order: Vec<Entity<InputState>> = {
            let mut v = vec![c.to.clone()];
            if c.show_cc { v.push(c.cc.clone()); }
            if c.show_bcc { v.push(c.bcc.clone()); }
            if !self.composer_is_inline() || c.show_headers { v.push(c.subject.clone()); }
            v
        };
        let focused = order.iter().position(|s| s.read(cx).focus_handle(cx).is_focused(window));
        match focused {
            Some(i) if i + 1 < order.len() => {
                let next = order[i + 1].clone();
                next.update(cx, |s, cx| s.focus(window, cx));
            }
            _ => {
                let body = c.body.clone();
                body.update(cx, |s, cx| s.focus(window, cx));
            }
        }
    }

    /// Reads the inputs back into the draft without running Markdown rendering on every keystroke.
    fn sync_composer_fields_fast(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_mut() else { return };
        c.draft.to = Address::parse_list(&c.to.read(cx).value());
        c.draft.cc = Address::parse_list(&c.cc.read(cx).value());
        c.draft.bcc = Address::parse_list(&c.bcc.read(cx).value());
        c.draft.subject = c.subject.read(cx).value().trim().to_owned();
        c.draft.body_text = c.body.read(cx).value().to_string();
        c.draft.updated_at = now();
        c.content_revision = c.content_revision.wrapping_add(1);
    }

    /// Reads the inputs back into the draft, including rendered Markdown HTML (used on save,
    /// send, pop-out, and preview).
    pub(super) fn sync_composer_fields(&mut self, cx: &mut Context<Self>) {
        self.sync_composer_fields_fast(cx);
        let Some(c) = self.composer.as_mut() else { return };
        c.draft.body_html = (!c.draft.body_text.trim().is_empty()).then(|| render_markdown(&c.draft.body_text));
    }

    fn composer_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_composer_fields_fast(cx);
        let Some(c) = self.composer.as_mut() else { return };
        c.dirty = true;
        c.error = None;
        c.save_generation += 1;
        let generation = c.save_generation;
        let draft_id = c.draft.id.clone();
        let preview_open = c.preview;
        if preview_open {
            self.prepare_composer_preview(cx);
        }

        self.refresh_recipient_suggestions(window, cx);
        cx.notify();

        // Debounced durable autosave.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(700)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.composer.as_ref().is_some_and(|c| c.draft.id == draft_id && c.save_generation == generation && c.dirty) {
                    this.autosave_composer(generation, window, cx);
                }
            });
        })
        .detach();
    }

    fn refresh_recipient_suggestions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let query = [RecipientField::To, RecipientField::Cc, RecipientField::Bcc]
            .into_iter()
            .filter(|field| match field {
                RecipientField::To => true,
                RecipientField::Cc => c.show_cc,
                RecipientField::Bcc => c.show_bcc,
            })
            .find_map(|field| {
                c.recipient_input(field).update(cx, |input, cx| {
                    (input.focus_handle(cx).is_focused(window) && input.marked_text_range(window, cx).is_none())
                        .then(|| RecipientQuery::new(field, &input.value(), input.selected_range()))
                        .flatten()
                })
            });
        // Input notifications include cursor blinking. Only search again when
        // the field, text or selection actually changes.
        if query == c.recipient_query { return; }
        let suggestions = if let Some(query) = &query {
            let token = query.text();
            let draft_account = c.draft.account_id.clone();
            let writer_email = self.account_email(&draft_account);
            // Address book first, then people written to before, without duplicates.
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            // Both from memory: no database read per keystroke.
            let contacts_slice = if draft_account == self.account.id {
                self.contacts.as_slice()
            } else {
                self.other_contacts_by_account
                    .get(&draft_account)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            };
            let contacts = overlook_store::contacts_matching(contacts_slice, token, 5).into_iter().filter(|c| !c.email.is_empty()).map(|c| c.address());
            let known = self
                .index_for(&draft_account)
                .map(|idx| idx.known_recipients(token, 5))
                .unwrap_or_default()
                .into_iter();
            contacts
                .chain(known)
                .filter(|a| !a.email.eq_ignore_ascii_case(&writer_email))
                .filter(|a| !token.eq_ignore_ascii_case(&a.email) && !token.eq_ignore_ascii_case(&a.to_header()))
                .filter(|a| seen.insert(a.email.to_ascii_lowercase()))
                .take(6)
                .collect()
        } else {
            Vec::new()
        };
        let c = self.composer.as_mut().unwrap();
        c.recipient_query = query;
        c.suggestions = suggestions;
        // The first suggestion that continues what was typed is also offered in the field itself,
        // as faint text that Tab accepts. It is set only when the query changes, so one the user
        // dismissed (Escape, Enter, a click) stays dismissed until they type or move again.
        let inline = c.recipient_query.as_ref().and_then(|q| inline_suggestion(q, &c.suggestions).map(|(a, ghost)| (q.field, a.clone(), ghost)));
        c.ghost = inline.as_ref().map(|(field, address, _)| (*field, address.clone()));
        for field in [RecipientField::To, RecipientField::Cc, RecipientField::Bcc] {
            let text = inline.as_ref().filter(|(f, ..)| *f == field).map(|(.., ghost)| ghost.clone());
            c.recipient_input(field).update(cx, |input, cx| input.set_ghost_text(text, cx));
        }
        cx.notify();
    }

    /// Tab on the suggestion shown inside a recipient field: the same as choosing it below.
    fn accept_inline_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_mut() else { return };
        let (Some((_, address)), Some(query)) = (c.ghost.take(), c.recipient_query.clone()) else { return };
        let draft_id = c.draft.id.clone();
        self.accept_suggestion(&draft_id, &query, &address, window, cx);
    }

    /// The idle autosave: the write (a durable transaction that may wait for a sync's
    /// write) runs off the UI thread, so typing never hitches. "Saved" shows only after it
    /// commits, and only if nothing was typed meanwhile.
    fn autosave_composer(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_composer_fields_fast(cx);
        let Some(c) = self.composer.as_ref() else { return };
        if c.draft.is_empty() && c.last_saved.is_none() {
            return;
        }
        let mut draft = c.draft.clone();
        let draft_id = draft.id.clone();
        let draft_account = draft.account_id.clone();
        let outgoing_dir = self.outgoing_dir.clone();
        let unwanted = self.unwanted_drafts.clone();
        self.composer.as_mut().expect("the autosaved composer is open").pending_saves += 1;
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    draft.body_html = (!draft.body_text.trim().is_empty()).then(|| render_markdown(&draft.body_text));
                    save_editing_draft_or_cleanup(&store, &outgoing_dir, &unwanted, &draft)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Retired drafts (closed empty or switched to another From account) already
                // get removed by the background save above; if marked between save and callback,
                // clean up here too. Keep the id listed in case another autosave is still running.
                if matches!(result, Ok(false)) {
                    if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id) {
                        c.pending_saves = c.pending_saves.saturating_sub(1);
                    }
                    this.reload_drafts(cx);
                    this.notify_owner(cx);
                    cx.notify();
                    return;
                }
                if matches!(result, Ok(true)) && this.is_draft_unwanted(&draft_id) {
                    if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id) {
                        c.pending_saves = c.pending_saves.saturating_sub(1);
                    }
                    let _ = this.store.delete_draft(&draft_account, &draft_id);
                    this.forget_staged_files(&draft_id);
                    this.reload_drafts(cx);
                    this.notify_owner(cx);
                    cx.notify();
                    return;
                }
                let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id) else { return };
                c.pending_saves = c.pending_saves.saturating_sub(1);
                match result {
                    Ok(_) if c.save_generation == generation => {
                        c.dirty = false;
                        c.last_saved = Some(now());
                    }
                    Ok(_) => {}
                    Err(e) => c.error = Some(format!("Couldn’t save on this device: {e}")),
                }
                this.reload_drafts(cx);
                this.schedule_draft_sync(window, cx);
                this.notify_owner(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes the draft to the store. Only after this succeeds does the UI say it is saved.
    pub(super) fn save_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.sync_composer_fields(cx);
        self.prepare_composer_preview(cx);
        let Some(c) = self.composer.as_mut() else { return false };
        if c.draft.is_empty() && c.last_saved.is_none() {
            return false;
        }
        match self.store.save_draft(&c.draft) {
            Ok(()) => {
                c.dirty = false;
                c.last_saved = Some(now());
                self.reload_drafts(cx);
                self.schedule_draft_sync(window, cx);
                self.notify_owner(cx);
                cx.notify();
                true
            }
            Err(e) => {
                c.error = Some(format!("Couldn’t save on this device: {e}"));
                cx.notify();
                false
            }
        }
    }

    pub(crate) fn detached_composer_draft_id(&self) -> Option<DraftId> {
        self.composer_owner
            .as_ref()
            .and(self.composer.as_ref())
            .map(|c| c.draft.id.clone())
    }

    /// Deletes the folder a draft's attachments were copied into: its signature's images, and
    /// any files attached. Only for a draft that is gone.
    pub(super) fn forget_staged_files(&self, draft: &DraftId) {
        let _ = std::fs::remove_dir_all(self.outgoing_dir.join(draft.as_str()));
    }

    pub(super) fn close_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_owner.is_some() && self.composer.is_some() {
            if self.prepare_composer_window_close(window, cx) { window.remove_window(); }
            return;
        }
        if self
            .composer
            .as_ref()
            .is_some_and(|c| c.attaching || c.pending_saves > 0)
        {
            return;
        }
        if self.composer.is_some() {
            self.save_composer(window, cx);
            if let Some(c) = self.composer.take() {
                if c.draft.is_empty() && c.last_saved.is_none() {
                    self.mark_draft_unwanted(c.draft.id.clone());
                    self.forget_staged_files(&c.draft.id);
                }
                if c.draft.is_empty() && c.last_saved.is_some() {
                    // Nothing was written; do not leave an empty draft behind.
                    let _ = self.store.delete_draft(&c.draft.account_id, &c.draft.id);
                    self.forget_staged_files(&c.draft.id);
                    self.reload_drafts(cx);
                }
            }
            if self.is_message_window() {
                self.notify_owner(cx);
                if !self.thread.is_empty() || self.outbox_selected.is_some() {
                    self.focus_handle.focus(window, cx);
                } else {
                    window.remove_window();
                }
            } else {
                self.list_focus.focus(window, cx);
            }
            self.schedule_draft_sync(window, cx);
            cx.notify();
        }
    }

    pub(super) fn discard_selected_draft(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.as_ref().is_some_and(|composer| composer.draft.id == id) {
            self.discard_composer(window, cx);
            return;
        }
        if self.store.draft_is_open(&id) {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "Close the draft’s editor before discarding it.");
            return;
        }
        let _editing = self.store.edit_draft(&id);
        let Ok(Some(draft)) = self.store.draft(&id) else { return };
        if draft.account_id != self.account.id || draft.state != DraftState::Editing {
            return;
        }
        if let Err(error) = self.store.delete_draft(&draft.account_id, &id) {
            crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t delete this draft: {error}"));
            return;
        }
        self.forget_staged_files(&id);
        self.reload_drafts(cx);
        self.schedule_draft_sync_for(draft.account_id, window, cx);
        crate::ui::toast(window, cx, crate::notify::Level::Info, "Draft discarded.");
        cx.notify();
    }

    pub(super) fn discard_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        if c.attaching || c.pending_saves > 0 { return; }
        if let Err(e) = self.store.delete_draft(&c.draft.account_id, &c.draft.id) {
            if let Some(c) = &mut self.composer { c.error = Some(format!("Couldn’t delete this draft: {e}")); }
            cx.notify();
            return;
        }
        if let Some(c) = self.composer.take() {
            self.forget_staged_files(&c.draft.id);
            self.reload_drafts(cx);
            self.schedule_draft_sync(window, cx);
            self.notify_owner(cx);
            if self.composer_owner.is_some() { window.remove_window(); }
            else {
                crate::ui::toast(window, cx, crate::notify::Level::Info, "Draft discarded.");
                if self.is_message_window() {
                    if !self.thread.is_empty() || self.outbox_selected.is_some() {
                        self.focus_handle.focus(window, cx);
                    } else {
                        window.remove_window();
                    }
                } else {
                    self.list_focus.focus(window, cx);
                }
            }
            cx.notify();
        }
    }

    /// Wait for a pause in typing before syncing saved drafts. The account's normal
    /// rate-limit/offline backoff and single-flight sync still apply.
    pub(super) fn schedule_draft_sync(&self, window: &mut Window, cx: &mut Context<Self>) {
        let account = self
            .composer
            .as_ref()
            .map(|c| c.draft.account_id.clone())
            .unwrap_or_else(|| self.writing_account().id);
        self.schedule_draft_sync_for(account, window, cx);
    }

    pub(super) fn schedule_draft_sync_for(&self, account: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(writer) = self.known_account(&account) else { return };
        if !matches!(writer.provider, ProviderKind::Gmail | ProviderKind::Imap) { return; }
        if self.sync_through_owner(&account, Duration::from_millis(1500), window, cx) { return; }
        let editor = self.composer.as_ref().map(|c| (c.draft.id.clone(), c.save_generation));
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.connected(&account) || this.next_retry.get(&account).is_some_and(|t| *t > now()) { return; }
                if let (Some((id, generation)), Some(current)) = (&editor, &this.composer) {
                    if current.draft.id == *id && current.save_generation != *generation { return; }
                }
                this.sync_account(account.clone(), window, cx);
            });
        }).detach();
    }

    /// Switches the From account on a new message draft before sending, copying staged
    /// attachments off the UI thread and retiring any draft already saved under the previous account.
    pub(super) fn set_composer_account(&mut self, new_account: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.accounts.iter().find(|a| a.id == new_account).cloned() else { return };
        if self.composer.as_ref().is_none_or(|c| c.draft.kind != DraftKind::New || c.draft.account_id == target.id || c.attaching) {
            return;
        }
        self.sync_composer_fields(cx);
        let (old_account, old_id, mut listed) = {
            let c = self.composer.as_ref().expect("checked above");
            let listed: Vec<DraftAttachment> = c.draft.attachments.iter().filter(|a| a.is_listed()).cloned().collect();
            (c.draft.account_id.clone(), c.draft.id.clone(), listed)
        };
        let new_id = DraftId::generate();
        if listed.is_empty() {
            self.finish_set_composer_account(target, new_id, Vec::new(), window, cx);
            return;
        }
        let new_dir = self.outgoing_dir.join(new_id.as_str());
        if let Some(c) = self.composer.as_mut() {
            c.attaching = true;
            c.error = None;
        }
        cx.notify();
        let copy_dir = new_dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let copied = cx
                .background_spawn(async move {
                    copy_staged_files(&mut listed, &copy_dir).map(|()| listed)
                })
                .await;
            let updated = this.update_in(cx, |this, window, cx| {
                let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == old_id) else {
                    let _ = std::fs::remove_dir_all(&new_dir);
                    return;
                };
                c.attaching = false;
                match copied {
                    Ok(copied_attachments) => {
                        this.finish_set_composer_account(target, new_id, copied_attachments, window, cx);
                    }
                    Err(name) => {
                        let from = this.known_account(&old_account).map(|a| a.email).unwrap_or_default();
                        if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == old_id) {
                            c.error = Some(format!("Couldn’t move “{name}” to the new draft, so this message is still from {from}."));
                        }
                        cx.notify();
                    }
                }
            });
            if updated.is_err() {
                let _ = std::fs::remove_dir_all(&new_dir);
            }
        })
        .detach();
    }

    fn finish_set_composer_account(
        &mut self,
        target: Account,
        new_id: DraftId,
        copied_attachments: Vec<DraftAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_composer_fields(cx);
        let Some((old_account, old_id, had_saved, had_pending, mut draft)) = self.composer.as_ref().map(|c| {
            (
                c.draft.account_id.clone(),
                c.draft.id.clone(),
                c.last_saved.is_some(),
                c.pending_saves > 0,
                c.draft.clone(),
            )
        }) else {
            return;
        };
        if had_pending {
            self.mark_draft_unwanted(old_id.clone());
        }
        if had_saved || had_pending {
            let _ = self.store.delete_draft(&old_account, &old_id);
        }
        let _ = std::fs::remove_dir_all(self.outgoing_dir.join(old_id.as_str()));

        draft.attachments = copied_attachments;
        draft.id = new_id.clone();
        draft.account_id = target.id.clone();
        draft.provider_id = None;
        draft.updated_at = now();
        let default_sig = self.default_signature_id_for(&target.id, false);
        self.apply_signature(&mut draft, default_sig.as_deref());
        let signature_view = super::signature::signature_view(&draft);
        let new_guard = self.store.edit_draft(&new_id);
        let non_empty = !draft.is_empty();

        if let Some(c) = self.composer.as_mut() {
            c._edit_guard = new_guard;
            c.draft = draft;
            c.signature_view = signature_view;
            c.content_revision = c.content_revision.wrapping_add(1);
            c.preview_cache = None;
            c.last_saved = None;
            c.pending_saves = 0;
            c.dirty = non_empty;
            c.error = None;
            c.recipient_query = None;
        }
        if self.composer_owner.is_some() {
            self.account = target.clone();
            if let Some(owner) = self.live_window_owner(cx) {
                owner.parent.update(cx, |main, _| {
                    if let Some(detached) = main.detached_composers.remove(&old_id) {
                        main.detached_composers.insert(new_id.clone(), detached);
                    }
                });
            }
        }
        self.reload_drafts(cx);
        if had_saved {
            self.schedule_draft_sync_for(old_account, window, cx);
        }
        if non_empty {
            self.save_composer(window, cx);
        } else {
            self.prepare_composer_preview(cx);
        }
        self.refresh_recipient_suggestions(window, cx);
        cx.notify();
    }

    pub(super) fn send_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::watchdog::mark("send");
        self.sync_composer_fields(cx);
        let Some(c) = self.composer.as_mut() else { return };
        if c.attaching {
            c.error = Some("Still preparing attachments. Try again in a moment.".into());
            cx.notify();
            return;
        }
        if let Err(e) = c.draft.validate_for_send() {
            c.error = Some(e.to_string());
            let to = c.to.clone();
            to.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        if c.draft.body_text.trim().is_empty() && c.draft.subject.trim().is_empty() {
            c.error = Some("Add a subject or a message before sending.".into());
            cx.notify();
            return;
        }
        let draft = c.draft.clone();
        match self.store.queue_send(&draft) {
            Ok(_) => {
                self.composer = None;
                self.finish_queued_send(&draft, window, cx);
            }
            Err(e) => {
                if let Some(c) = self.composer.as_mut() {
                    c.error = Some(e.to_string());
                }
            }
        }
        cx.notify();
    }

    pub(super) fn announce_queued_send(&mut self, draft: &Draft, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_mail(cx);
        let online = self.connected(&draft.account_id);
        let delay = self.prefs.undo_send_secs;
        let text = match (online, delay) {
            (false, _) => "Waiting for connection. We’ll send this when you’re back online.".to_owned(),
            (true, 0) => "Sending…".to_owned(),
            (true, s) => format!("Sending in {s} seconds."),
        };
        let subject = match draft.subject.trim() {
            "" => "(no subject)".to_owned(),
            s => format!("“{s}”"),
        };
        let reversal = overlook_store::Reversal::CancelSend { draft_id: draft.id.clone() };
        self.record(draft.account_id.clone(), "Sent".into(), subject, reversal, Some(text), window, cx);
        if self.composer_owner.is_none() { self.list_focus.focus(window, cx); }
        if online {
            let account = draft.account_id.clone();
            let wait = if delay == 0 { Duration::ZERO } else { Duration::from_millis(u64::from(delay) * 1000 + 300) };
            if self.sync_through_owner(&account, wait, window, cx) { return; }
            if delay == 0 {
                self.sync_account(account, window, cx);
            } else {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(u64::from(delay) * 1000 + 300)).await;
                    this.update_in(cx, |this, window, cx| this.sync_account(account, window, cx)).ok();
                }).detach();
            }
        }
        cx.notify();
    }

    pub(super) fn attach_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_mut() else { return };
        if c.attaching { return; }
        c.attaching = true;
        let draft_id = c.draft.id.clone();
        cx.notify();
        let receiver = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
        let root_outgoing = self.outgoing_dir.clone();
        let outgoing_dir = root_outgoing.join(draft_id.as_str());
        let store = self.store.clone();
        let unwanted = self.unwanted_drafts.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                this.update(cx, |this, cx| {
                    if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id) { c.attaching = false; }
                    cx.notify();
                }).ok();
                return;
            };
            let Ok(Some(existing)) = this.update(cx, |this, _| {
                this.composer
                    .as_ref()
                    .filter(|c| c.draft.id == draft_id)
                    .map(|c| c.draft.attachments.iter().map(|a| a.size_bytes).sum::<u64>())
            }) else {
                return;
            };
            // Reading, scanning and copying stay off the UI thread.
            let (added, refused) = cx.background_spawn(async move { prepare_attachments(paths, &outgoing_dir, existing) }).await;
            let added_fallback = added.clone();
            let updated = this.update_in(cx, |this, window, cx| {
                if let Some(first) = refused.first() {
                    let more = if refused.len() > 1 { format!(" ({} files not attached.)", refused.len()) } else { String::new() };
                    crate::ui::toast(window, cx, crate::notify::Level::Warning, format!("{first}{more}"));
                }
                match this.composer.as_mut().filter(|c| c.draft.id == draft_id) {
                    Some(c) => {
                        c.attaching = false;
                        c.draft.attachments.extend(added);
                        c.dirty = true;
                        this.save_composer(window, cx);
                    }
                    None => {
                        if reconcile_detached_staged_attachments(
                            &this.store,
                            &this.outgoing_dir,
                            &draft_id,
                            added,
                            this.is_draft_unwanted(&draft_id),
                        ) {
                            this.reload_drafts(cx);
                        }
                    }
                }
                cx.notify();
            });
            if updated.is_err() {
                let is_unwanted = unwanted.lock().unwrap_or_else(|e| e.into_inner()).contains(&draft_id);
                reconcile_detached_staged_attachments(&store, &root_outgoing, &draft_id, added_fallback, is_unwanted);
            }
        })
        .detach();
    }

    /// Copies the attachments of the message being forwarded into the draft, reading each from
    /// its downloaded copy or, failing that, from the provider. Sending waits for it.
    pub(super) fn attach_forwarded(&mut self, draft_id: DraftId, source: Message, window: &mut Window, cx: &mut Context<Self>) {
        if source.attachments.is_empty() {
            return;
        }
        let Some(c) = self.composer.as_mut().filter(|c| c.draft.id == draft_id) else { return };
        c.attaching = true;
        // The files come from wherever the forwarded message is kept: its own account, or
        // an offline folder.
        let provider = self.providers.get(&source.account_id).map(|p| p.mail.clone());
        let account = self.known_account(&source.account_id).unwrap_or_else(|| self.account.clone());
        let outgoing_dir = self.outgoing_dir.join(draft_id.as_str());
        cx.spawn_in(window, async move |this, cx| {
            let (added, skipped) = cx
                .background_spawn(async move {
                    let mut added = Vec::new();
                    let mut skipped = Vec::new();
                    let mut total = 0;
                    // An image the quoted HTML embeds goes along inline; anything else is a file.
                    let quoted = overlook_core::compose::quoted_html(&source);
                    for a in &source.attachments {
                        let content_id = a.content_id.clone().filter(|cid| a.is_inline_image() && overlook_core::compose::embeds_content_id(&quoted, cid));
                        let local = a.local_path.as_deref().and_then(|p| std::fs::read(p).ok());
                        let content = match (local, &provider) {
                            (Some(bytes), _) => Ok(bytes),
                            (None, Some(p)) => p.fetch_attachment(&account, &source, a).await.map_err(|e| format!("Couldn’t get “{}” to forward: {e}", a.filename)),
                            (None, None) => Err(format!("Sign in again to forward “{}”.", a.filename)),
                        };
                        match content.and_then(|bytes| stage_attachment(&a.filename, &bytes, &outgoing_dir, total, content_id, true)) {
                            Ok(att) => {
                                total += att.size_bytes;
                                added.push(att);
                            }
                            Err(reason) => skipped.push(reason),
                        }
                    }
                    (added, skipped)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(first) = skipped.first() {
                    let more = if skipped.len() > 1 { format!(" ({} files not attached.)", skipped.len()) } else { String::new() };
                    crate::ui::toast(window, cx, crate::notify::Level::Warning, format!("{first}{more}"));
                }
                match this.composer.as_mut().filter(|c| c.draft.id == draft_id) {
                    Some(c) => {
                        c.attaching = false;
                        c.draft.attachments.extend(added);
                        c.dirty = true;
                        this.save_composer(window, cx);
                    }
                    // The composer was closed first: the files belong with the saved draft, or
                    // nowhere if it was discarded.
                    None => match this.store.draft(&draft_id) {
                        Ok(Some(mut draft)) if draft.state == DraftState::Editing => {
                            draft.attachments.extend(added);
                            let _ = this.store.save_draft(&draft);
                            this.reload_drafts(cx);
                        }
                        _ => {
                            let _ = std::fs::remove_dir_all(this.outgoing_dir.join(draft_id.as_str()));
                        }
                    },
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let Some(c) = self.composer.as_ref() else { return div().into_any_element() };
        let inline = self.composer_is_inline();
        let extra_headers = (if c.show_headers { 80. } else { 0. })
            + (if c.show_cc { 40. } else { 0. })
            + (if c.show_bcc { 40. } else { 0. });
        let inline_editor_height = (self.reader_scroll.bounds().size.height
            - px(200. + extra_headers + if c.signature_view.is_some() { 100. } else { 0. }))
        .min(px(220.))
        .max(px(96.));
        let saved_text = match (c.dirty || c.pending_saves > 0, c.last_saved) {
            (true, _) => "Saving…".to_owned(),
            (false, Some(ts)) => {
                let (_, time, _) = overlook_core::time::civil_in_zone(ts, &self.time_zone);
                format!("{} · {}", draft_state_label(&c.draft.state), format_clock(time))
            }
            (false, None) => "Not saved yet".to_owned(),
        };
        let owner = self.owner_for(&c.draft.account_id);
        let from_editable = c.draft.kind == DraftKind::New && self.accounts.len() > 1;
        let from_element: AnyElement = if from_editable {
            let current_account = c.draft.account_id.clone();
            let from_choices: Vec<(AccountId, String)> = self
                .sidebar_accounts()
                .into_iter()
                .map(|a| {
                    let addr = Address::named(&a.display_name, &a.email);
                    (a.id, format!("{} <{}>", addr.display_name(), addr.email))
                })
                .collect();
            let mark = self.known_account(&current_account).map(|a| self.account_mark(&a).render(14., &p));
            let this = cx.entity().downgrade();
            Button::new("composer-from")
                .ghost()
                .small()
                .disabled(c.attaching)
                .px(px(6.))
                .dropdown_caret(true)
                .tooltip("Choose which account sends this message")
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(6.))
                        .children(mark)
                        .child(div().text_size(crate::ui::ui_px(13.)).child(format!("{} <{}>", owner.display_name(), owner.email))),
                )
                .dropdown_menu(move |mut menu, _window, _cx| {
                    menu = menu.label("Send from");
                    for (id, label) in &from_choices {
                        let target = id.clone();
                        let t = this.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label.clone())
                                .checked(*id == current_account)
                                .on_click(move |_, window, cx| {
                                    let _ = t.update(cx, |this, cx| this.set_composer_account(target.clone(), window, cx));
                                }),
                        );
                    }
                    menu
                })
                .into_any_element()
        } else {
            div().text_size(crate::ui::ui_px(13.)).child(format!("{} <{}>", owner.display_name(), owner.email)).into_any_element()
        };

        let field_label = |text: &'static str| {
            div().w(px(56.)).flex_none().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(text)
        };
        let field_row = |label: &'static str, input: AnyElement| {
            h_flex()
                .flex_none()
                .items_center()
                .gap(px(8.))
                .px(px(16.))
                .min_h(px(40.))
                .border_b_1()
                .border_color(p.divider)
                .child(field_label(label))
                .child(div().flex_1().min_w_0().child(input))
        };

        let mut suggestions: Option<Div> = c.recipient_query.as_ref().filter(|_| !c.suggestions.is_empty()).map(|query| {
            h_flex()
                .flex_none()
                .flex_wrap()
                .gap(px(6.))
                .px(px(80.))
                .py(px(6.))
                .border_b_1()
                .border_color(p.divider)
                .children(c.suggestions.iter().cloned().map(|a| {
                    let query = query.clone();
                    let draft_id = c.draft.id.clone();
                    Button::new(SharedString::from(format!("suggest-{}", a.email)))
                        .xsmall()
                        .label(if a.name.is_some() { format!("{} · {}", a.display_name(), a.email) } else { a.email.clone() })
                        .on_click(cx.listener(move |this, _, window, cx| this.accept_suggestion(&draft_id, &query, &a, window, cx)))
                }))
        });
        let suggestion_field = c.recipient_query.as_ref().map(|q| q.field);

        let attaching = c.attaching;
        // Images embedded in the quoted original are part of the quote, not files to list.
        let attachments: Option<Div> = (c.draft.attachments.iter().any(DraftAttachment::is_listed) || attaching).then(|| {
            h_flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .px(px(16.))
                .py(px(8.))
                .children(c.draft.attachments.iter().filter(|a| a.is_listed()).map(|a| {
                    let id = a.id.clone();
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(p.divider)
                        .text_size(crate::ui::ui_px(12.))
                        .child(icon("paperclip").size(px(13.)).text_color(p.muted))
                        .child(a.filename.clone())
                        .child(div().text_color(p.muted).child(overlook_core::human_size(a.size_bytes)))
                        .child(
                            Button::new(SharedString::from(format!("rm-att-{}", a.id)))
                                .ghost()
                                .xsmall()
                                .disabled(attaching)
                                .icon(icon("x").size(px(12.)))
                                .on_click(cx.listener(move |this, _, window, cx| this.remove_attachment(id.clone(), window, cx))),
                        )
                }))
                .when(attaching, |d| d.child(div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child("Preparing attachments…")))
        });

        let error = c.error.clone().map(|e| {
            h_flex()
                .items_center()
                .gap(px(8.))
                .px(px(16.))
                .py(px(8.))
                .text_size(crate::ui::ui_px(12.))
                .text_color(p.error)
                .child(icon("circle-alert").size(px(14.)).text_color(p.error))
                .child(e)
        });

        let reply_options: Option<AnyElement> = if matches!(c.draft.kind, DraftKind::Reply | DraftKind::ReplyAll) {
            let draft_id = c.draft.id.clone();
            let this = cx.entity().downgrade();
            Some(Button::new("reply-mode").ghost().small().icon(icon("ellipsis").size(px(16.)))
                .accessibility_label("Reply options").tooltip("Reply options")
                .dropdown_menu(move |mut menu, _, _| {
                    for (label, kind) in [("Reply", DraftKind::Reply), ("Reply all", DraftKind::ReplyAll)] {
                        let this = this.clone(); let draft_id = draft_id.clone();
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                if let Some(source) = this.composer.as_ref().filter(|c| c.draft.id == draft_id).and_then(|c| c.source.clone()) {
                                    this.reuse_reply(kind, &source, window, cx);
                                }
                            }).ok();
                        }));
                    }
                    menu
                }).into_any_element())
        } else { None };

        v_flex()
            .when(inline, |d| d.mx(px(28.)).mt(px(18.)).mb(px(28.)).rounded(px(10.)).border_1().border_color(p.divider))
            .when(!inline, |d| d.size_full().min_h_0())
            .bg(p.message_surface()).overflow_hidden()
            .child(h_flex().flex_none().flex_wrap().items_center().gap(px(6.)).px(px(12.)).py(px(8.))
                .border_b_1().border_color(p.divider)
                .child(Button::new("send").primary().label("Send").icon(icon("send").size(px(15.)))
                    .tooltip(self.tooltip_with_hint("Send", ShortcutAction::SendMessage)).on_click(cx.listener(|this, _, window, cx| this.send_composer(window, cx))))
                .child(Button::new("attach").ghost().small().disabled(c.attaching).icon(icon("paperclip").size(px(16.)))
                    .tooltip("Attach files").accessibility_label("Attach files")
                    .on_click(cx.listener(|this, _, window, cx| this.attach_files(window, cx))))
                .child({
                    let requested = c.draft.request_read_receipt;
                    let label = read_receipt_toggle_label(requested);
                    Button::new("request-read-receipt")
                        .ghost()
                        .small()
                        .when(requested, |b| b.bg(p.accent.opacity(0.14)).text_color(p.accent))
                        .icon(
                            icon("receipt-text")
                                .size(px(16.))
                                .when(requested, |i| i.text_color(p.accent)),
                        )
                        .tooltip(label)
                        .accessibility_label(label)
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_read_receipt(window, cx)))
                })
                .child(div().flex_1())
                .child(h_flex().items_center().gap(px(4.))
                    .when(c.source.is_some(), |d| d.child(Button::new("message-history").ghost().small()
                        .icon(icon("text-quote").size(px(15.))).label(if c.quote_shown { "Hide history" } else { "Show history" })
                        .tooltip(self.tooltip_with_hint("Show or hide message history", ShortcutAction::ToggleMessageHistory))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_message_history(cx)))))
                    .when(self.composer_owner.is_none(), |d| d.child(Button::new("pop-out-composer").ghost().small()
                        .icon(icon("external-link").size(px(16.))).disabled(c.attaching || c.pending_saves > 0)
                        .tooltip(if c.attaching || c.pending_saves > 0 {
                            "Wait for the draft and attachments to finish saving".to_owned()
                        } else {
                            self.tooltip_with_hint("Open draft in its own window", ShortcutAction::PopOutComposer)
                        })
                        .accessibility_label("Pop out draft")
                        .on_click(cx.listener(|this, _, window, cx| this.pop_out_composer(window, cx)))))
                    .children(reply_options)
                    .child(Button::new("discard").ghost().small().disabled(c.attaching || c.pending_saves > 0).icon(icon("trash").size(px(16.))).tooltip("Delete draft")
                        .accessibility_label("Delete draft").on_click(cx.listener(|this, _, window, cx| this.discard_composer(window, cx))))
                    .child(Button::new("close-composer").ghost().small().disabled(c.attaching || c.pending_saves > 0).icon(icon("x").size(px(16.)))
                        .tooltip("Save and close (Esc)").accessibility_label("Save and close draft")
                        .on_click(cx.listener(|this, _, window, cx| this.close_composer(window, cx))))))
            .child(h_flex().flex_none().items_center().gap(px(5.)).px(px(16.)).py(px(5.)).text_size(crate::ui::ui_px(11.))
                .text_color(if c.dirty { p.muted } else { p.success })
                .child(icon(if c.dirty { "loader-circle" } else { "check" }).size(px(13.))).child(saved_text))
            .children(error)
            .child(v_flex().id("composer-content").min_h_0()
                .when(!inline, |d| d.flex_1().overflow_y_scroll().track_scroll(&c.scroll))
                .child(v_flex().w_full().flex_none().h_auto().min_h_full()
            .when(!inline || c.show_headers, |d| d.child(field_row("From", from_element)))
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .px(px(16.))
                    .min_h(px(40.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(field_label("To"))
                    .child(div().relative().flex_1().min_w_0().child(Input::new(&c.to).appearance(false).context_menu(super::context_menu::editable_text_menu(c.to.clone()))))
                    .when(!c.show_cc, |d| {
                        d.child(Button::new("show-cc").ghost().xsmall().label("Cc").on_click(cx.listener(|this, _, _w, cx| {
                            if let Some(c) = this.composer.as_mut() { c.show_cc = true; }
                            cx.notify();
                        })))
                    })
                    .when(!c.show_bcc, |d| {
                        d.child(Button::new("show-bcc").ghost().xsmall().label("Bcc").on_click(cx.listener(|this, _, _w, cx| {
                            if let Some(c) = this.composer.as_mut() { c.show_bcc = true; }
                            cx.notify();
                        })))
                    })
                    .when(inline, |d| d.child(Button::new("compose-details").ghost().xsmall().label(if c.show_headers { "Hide details" } else { "Details" })
                        .tooltip("Show or hide From and Subject")
                        .on_click(cx.listener(|this, _, _window, cx| {
                            if let Some(c) = this.composer.as_mut() { c.show_headers = !c.show_headers; }
                            this.begin_composer_reveal();
                            cx.notify();
                        })))),
            )
            .when(suggestion_field == Some(RecipientField::To), |d| d.children(suggestions.take()))
            .when(c.show_cc, |d| d.child(field_row("Cc", Input::new(&c.cc).appearance(false).context_menu(super::context_menu::editable_text_menu(c.cc.clone())).into_any_element()))
                .when(suggestion_field == Some(RecipientField::Cc), |d| d.children(suggestions.take())))
            .when(c.show_bcc, |d| d.child(field_row("Bcc", Input::new(&c.bcc).appearance(false).context_menu(super::context_menu::editable_text_menu(c.bcc.clone())).into_any_element()))
                .when(suggestion_field == Some(RecipientField::Bcc), |d| d.children(suggestions.take())))
            .when(!inline || c.show_headers, |d| d.child(field_row("Subject", Input::new(&c.subject).appearance(false).context_menu(super::context_menu::editable_text_menu(c.subject.clone())).into_any_element())))
            .child(self.render_format_toolbar(c, &p, cx))
            .child(if c.preview {
                div()
                    .id("composer-preview")
                    .when(inline, |d| {
                        d.flex_none()
                            .h(inline_editor_height)
                            .overflow_y_scroll()
                            .track_scroll(&c.preview_scroll)
                    })
                    .when(!inline, |d| d.flex_1().min_h(px(200.)))
                    .px(px(16.))
                    .py(px(12.))
                    .text_size(crate::ui::ui_px(15.))
                    .line_height(crate::ui::ui_px(24.))
                    .child(match &c.preview_cache {
                        Some((rev, _, html)) => self
                            .browser_message_body(
                                format!("preview-{}", c.draft.id),
                                *rev,
                                || html.clone(),
                                None,
                                self.prefs.remote_images == RemoteImages::Allow,
                                cx,
                            )
                            .0,
                        None => div().min_h(px(120.)).into_any_element(),
                    })
                    .into_any_element()
            } else {
                let compose_family = SharedString::from(self.prefs.fonts.effective_compose_family().to_owned());
                let compose_size = f32::from(self.prefs.fonts.clamped_compose_size());
                let compose_line_height = (compose_size * 1.55).round();
                v_flex()
                    .relative()
                    .when(inline, |d| d.flex_none().h(inline_editor_height))
                    .when(!inline, |d| d.flex_1().min_h(px(200.)))
                    .px(px(10.))
                    .py(px(6.))
                    .child(
                        Editor::new(&c.body)
                            .appearance(false)
                            .bordered(false)
                            .flex_1()
                            .min_h_0()
                            .font_family(compose_family)
                            .text_size(px(compose_size))
                            .line_height(px(compose_line_height))
                            .context_menu(super::context_menu::editable_text_menu(c.body.clone())),
                    )
                    .into_any_element()
            })
            .children(self.render_signature_block(c, &p, cx))
            .children(self.render_quote_block(c, &p, cx))
            .children(attachments)
                ))
            .into_any_element()
    }

    fn render_format_toolbar(&self, c: &Composer, p: &crate::theme::Palette, cx: &mut Context<Self>) -> Div {
        let preview = c.preview;
        let tool = |id: &'static str, icon_name: &'static str, tip: &'static str, cx: &mut Context<Self>, action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(icon(icon_name).size(px(15.)))
                .tooltip(tip)
                .disabled(preview)
                .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
        };
        h_flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .px(px(10.))
            .h(px(36.))
            .border_b_1()
            .border_color(p.divider)
            .child(tool("fmt-bold", "bold", "Bold (Ctrl B)", cx, |t, w, cx| t.format_wrap("**", w, cx)))
            .child(tool("fmt-italic", "italic", "Italic (Ctrl I)", cx, |t, w, cx| t.format_wrap("*", w, cx)))
            .child(tool("fmt-strike", "strikethrough", "Strikethrough (Ctrl Shift X)", cx, |t, w, cx| t.format_wrap("~~", w, cx)))
            .child(tool("fmt-code", "code", "Code (Ctrl Shift C)", cx, |t, w, cx| t.format_wrap("`", w, cx)))
            .child(div().w(px(1.)).h(px(18.)).mx(px(4.)).bg(p.divider))
            .child(tool("fmt-link", "link", "Link (Ctrl K)", cx, |t, w, cx| t.format_link(w, cx)))
            .child(tool("fmt-bullets", "list", "Bulleted list (Ctrl Shift 8)", cx, |t, w, cx| t.format_lines(LinePrefix::Bullet, w, cx)))
            .child(tool("fmt-numbers", "list-ordered", "Numbered list (Ctrl Shift 7)", cx, |t, w, cx| t.format_lines(LinePrefix::Number, w, cx)))
            .child(tool("fmt-quote", "text-quote", "Quote (Ctrl Shift 9)", cx, |t, w, cx| t.format_lines(LinePrefix::Quote, w, cx)))
            .child(div().flex_1())
            .child({
                let ap = self.account_prefs_for(&c.draft.account_id);
                let current = c.draft.signature_id.clone();
                let choices: Vec<(Option<String>, String)> = std::iter::once((None, "None".to_string())).chain(ap.signatures.iter().map(|s| (Some(s.id.clone()), s.name.clone()))).collect();
                let label = current.as_deref().and_then(|id| ap.signature_by_id(id)).map(|s| s.name.clone()).unwrap_or_else(|| "No signature".into());
                let t = cx.entity().downgrade();
                Button::new("fmt-signature")
                    .ghost()
                    .xsmall()
                    .icon(icon("signature").size(px(15.)))
                    .label(label)
                    .dropdown_caret(true)
                    .tooltip("Signature")
                    .dropdown_menu(move |mut menu, _window, _cx| {
                        for (id, name) in &choices {
                            let t = t.clone();
                            let id = id.clone();
                            menu = menu.item(PopupMenuItem::new(name.clone()).checked(id == current).on_click(move |_, window, cx| {
                                let _ = t.update(cx, |this, cx| this.set_signature(id.clone(), window, cx));
                            }));
                        }
                        menu
                    })
            })
            .child(
                Button::new("fmt-preview")
                    .ghost()
                    .xsmall()
                    .icon(icon(if preview { "pencil" } else { "eye" }).size(px(15.)))
                    .label(if preview { "Edit" } else { "Preview" })
                    .tooltip("Show the message as recipients will see it (Ctrl Shift P)")
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_preview(window, cx))),
            )
    }

    /// The collapsed original under the editor of a reply or forward.
    fn render_quote_block(&self, c: &Composer, p: &crate::theme::Palette, cx: &mut Context<Self>) -> Option<Div> {
        if !c.draft.include_quote && !c.quote_shown { return None; }
        let source = c.source.as_ref()?;
        let who = source.from.display_name();
        let when = overlook_core::time::format_full(source.date, &self.time_zone);
        let label = match c.draft.kind {
            DraftKind::Forward => format!("Forwarding the message from {who} · {when}"),
            _ => format!("Quoting {who} · {when}"),
        };
        let shown = c.quote_shown;
        let html = shown.then(|| match &c.quote_cache {
            Some((_, _, safe)) => {
                let allow_remote = self.remote_allowed.contains(&source.id) || self.prefs.remote_images == RemoteImages::Allow;
                self.browser_message_body(
                    format!("quote-{}", c.draft.id),
                    c.quote_gen,
                    || safe.clone(),
                    Some(source),
                    allow_remote,
                    cx,
                )
                .0
            }
            None => div().min_h(px(80.)).into_any_element(),
        });
        Some(
            v_flex()
                .flex_none()
                .px(px(16.))
                .py(px(8.))
                .gap(px(8.))
                .border_t_1()
                .border_color(p.divider)
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child(icon("text-quote").size(px(14.)))
                        .child(div().flex_1().truncate().child(label))
                        .when(c.draft.include_quote, |d| d.child(Button::new("quote-remove").ghost().xsmall().icon(icon("x").size(px(13.))).tooltip("Send without the quoted message").on_click(cx.listener(|this, _, window, cx| {
                            if let Some(c) = this.composer.as_mut() {
                                c.draft.include_quote = false;
                                c.dirty = true;
                            }
                            this.save_composer(window, cx);
                        }))))
                        .when(!c.draft.include_quote, |d| d.child("Not included when sending")),
                )
                .when_some(html, |d, html| {
                    d.child(
                        div()
                            .pl(px(12.))
                            .border_l_2()
                            .border_color(p.divider)
                            .text_size(crate::ui::ui_px(14.))
                            .line_height(crate::ui::ui_px(22.))
                            .text_color(p.muted)
                            .child(html),
                    )
                }),
        )
    }

    /// Gives the message another signature, or none. The message takes a copy of it, so editing
    /// the signature in Settings later does not change this message.
    pub(super) fn set_signature(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut draft) = self.composer.as_ref().map(|c| c.draft.clone()) else { return };
        self.apply_signature(&mut draft, id.as_deref());
        if let Some(c) = self.composer.as_mut() {
            c.signature_view = super::signature::signature_view(&draft);
            c.draft.signature_id = draft.signature_id;
            c.draft.signature_html = draft.signature_html;
            c.draft.attachments = draft.attachments;
        }
        self.composer_changed(window, cx);
    }

    pub(super) fn composer_body_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer.as_ref().is_some_and(|c| !c.preview && c.body.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(super) fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opening = self.composer.as_ref().is_some_and(|c| !c.preview);
        if opening {
            self.sync_composer_fields(cx);
        } else {
            self.sync_composer_fields_fast(cx);
        }
        let Some(c) = self.composer.as_mut() else { return };
        c.preview = !c.preview;
        if c.preview {
            self.prepare_composer_preview(cx);
        } else {
            let body = c.body.clone();
            body.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// Wraps the selection in `mark` (bold, italic, strike, code), or unwraps it when it
    /// already is. With nothing selected the marks are inserted and the cursor sits between.
    pub(super) fn format_wrap(&mut self, mark: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let body = c.body.clone();
        let m = mark.len();
        body.update(cx, |s, cx| {
            let text = s.value().to_string();
            let range = s.selected_range();
            let (start, end) = (range.start.min(text.len()), range.end.min(text.len()));
            let sel = text[start..end].to_string();
            if start >= m && text[..start].ends_with(mark) && text[end..].starts_with(mark) {
                // Marks around the selection: remove them.
                s.set_selected_range(start - m..end + m, cx);
                s.replace(sel.clone(), window, cx);
                s.set_selected_range(start - m..start - m + sel.len(), cx);
            } else if sel.len() >= 2 * m && sel.starts_with(mark) && sel.ends_with(mark) {
                let inner = sel[m..sel.len() - m].to_string();
                s.replace(inner.clone(), window, cx);
                s.set_selected_range(start..start + inner.len(), cx);
            } else {
                s.replace(format!("{mark}{sel}{mark}"), window, cx);
                s.set_selected_range(start + m..start + m + sel.len(), cx);
            }
            s.focus(window, cx);
        });
        self.composer_changed(window, cx);
    }

    /// Inserts a Markdown link around the selection, leaving the URL selected for typing.
    pub(super) fn format_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let body = c.body.clone();
        body.update(cx, |s, cx| {
            let text = s.value().to_string();
            let range = s.selected_range();
            let (start, end) = (range.start.min(text.len()), range.end.min(text.len()));
            let sel = text[start..end].to_string();
            let is_url = sel.starts_with("http://") || sel.starts_with("https://") || sel.starts_with("www.");
            let (label, url) = if sel.is_empty() {
                ("text".to_string(), "https://".to_string())
            } else if is_url {
                (sel.clone(), sel.clone())
            } else {
                (sel.clone(), "https://".to_string())
            };
            s.replace(format!("[{label}]({url})"), window, cx);
            let url_start = start + 1 + label.len() + 2;
            s.set_selected_range(url_start..url_start + url.len(), cx);
            s.focus(window, cx);
        });
        self.composer_changed(window, cx);
    }

    /// Adds or removes a line prefix (bullets, numbers, quote) on every selected line.
    pub(super) fn format_lines(&mut self, prefix: LinePrefix, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let body = c.body.clone();
        body.update(cx, |s, cx| {
            let text = s.value().to_string();
            let range = s.selected_range();
            let (sel_start, sel_end) = (range.start.min(text.len()), range.end.min(text.len()));
            let start = text[..sel_start].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let end = text[sel_end..].find('\n').map(|i| sel_end + i).unwrap_or(text.len());
            let block = &text[start..end];
            let lines: Vec<&str> = block.split('\n').collect();
            let has = |l: &str| match prefix {
                LinePrefix::Quote => l.trim_start().starts_with("> ") || l.trim_start() == ">",
                _ => list_marker_len(l.trim_start()).is_some(),
            };
            let all_have = lines.iter().all(|l| l.trim().is_empty() || has(l));
            let new_block = lines
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let indent_len = l.len() - l.trim_start().len();
                    let (indent, rest) = l.split_at(indent_len);
                    let stripped = match prefix {
                        LinePrefix::Quote => rest.strip_prefix("> ").or_else(|| rest.strip_prefix('>')).unwrap_or(rest),
                        _ => list_marker_len(rest).map(|n| &rest[n..]).unwrap_or(rest),
                    };
                    if all_have {
                        format!("{indent}{stripped}")
                    } else {
                        let mark = match prefix {
                            LinePrefix::Bullet => "- ".to_string(),
                            LinePrefix::Number => format!("{}. ", i + 1),
                            LinePrefix::Quote => "> ".to_string(),
                        };
                        format!("{indent}{mark}{stripped}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            s.set_selected_range(start..end, cx);
            s.replace(new_block.clone(), window, cx);
            s.set_selected_range(start..start + new_block.len(), cx);
            s.focus(window, cx);
        });
        self.composer_changed(window, cx);
    }

    /// After Enter inside a list, carries the marker to the new line; Enter on an empty
    /// item ends the list instead.
    fn continue_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        let body = c.body.clone();
        let changed = body.update(cx, |s, cx| {
            let text = s.value().to_string();
            let cursor = s.cursor().min(text.len());
            // The newline is already inserted; the previous line is the one Enter was pressed on.
            let Some(nl) = text[..cursor].rfind('\n') else { return false };
            let prev_start = text[..nl].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let prev = &text[prev_start..nl];
            let indent_len = prev.len() - prev.trim_start().len();
            let (indent, rest) = prev.split_at(indent_len);
            let Some(n) = list_marker_len(rest) else { return false };
            let marker = &rest[..n];
            if rest[n..].trim().is_empty() {
                // An empty item: Enter ends the list and removes the dangling marker.
                s.set_selected_range(prev_start..cursor, cx);
                s.replace("\n".to_string(), window, cx);
                return true;
            }
            let next = if let Some(dot) = marker.find(|c: char| c == '.' || c == ')') {
                let num: usize = marker[..dot].parse().unwrap_or(0);
                format!("{}{}", num + 1, &marker[dot..])
            } else {
                marker.to_string()
            };
            // Enter in the editor copied the indentation already; add only the marker.
            s.replace(format!("{}{}", if text[cursor..].starts_with(indent) { "" } else { indent }, next), window, cx);
            true
        });
        if changed {
            self.composer_changed(window, cx);
        }
    }

    fn accept_suggestion(&mut self, draft_id: &DraftId, query: &RecipientQuery, address: &Address, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.composer.as_ref() else { return };
        if &c.draft.id != draft_id || c.recipient_query.as_ref() != Some(query) { return; }
        // Use the suggestion's field, not whichever control has focus after a
        // click or keyboard activation. Refuse stale text/selection snapshots.
        let input = c.recipient_input(query.field).clone();
        let state = input.read(cx);
        let Some((range, text)) = query.replacement(&state.value(), state.selected_range(), address) else { return };
        let applied = input.update(cx, |s, cx| {
            if s.marked_text_range(window, cx).is_some() { return false; }
            s.set_selected_range(range, cx);
            // Atomic replacement retains undo/redo history; set_value clears it.
            s.replace(text, window, cx);
            s.focus(window, cx);
            true
        });
        if !applied { return; }
        if let Some(c) = self.composer.as_mut() {
            c.recipient_query = None;
            c.suggestions.clear();
        }
        self.composer_changed(window, cx);
    }

    fn remove_attachment(&mut self, id: AttachmentId, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.as_ref().is_none_or(|c| c.attaching) {
            return;
        }
        if let Some(c) = self.composer.as_mut() {
            if let Some(pos) = c.draft.attachments.iter().position(|a| a.id == id) {
                let att = c.draft.attachments.remove(pos);
                let _ = std::fs::remove_file(&att.local_path);
                c.dirty = true;
            }
        }
        self.save_composer(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::reveal_offset;
    use gpui_kit::px;
    // The parent's GPUI glob also exports a `test` proc macro.
    use std::prelude::v1::test;

    #[test]
    fn long_thread_reveal_brings_the_whole_reply_into_view() {
        let next = reveal_offset(px(0.), px(100_000.), px(480.), px(800.), px(101_000.));
        let top = px(100_000.) + next;
        assert_eq!(top, px(160.));
        assert!(top >= px(0.) && top + px(480.) <= px(800.));
    }

    #[test]
    fn short_panes_keep_the_reply_header_visible_and_respect_scroll_extents() {
        assert_eq!(reveal_offset(px(0.), px(800.), px(2000.), px(600.), px(3000.)), px(-788.));
        assert_eq!(reveal_offset(px(0.), px(800.), px(480.), px(600.), px(300.)), px(-300.));
        assert_eq!(reveal_offset(px(0.), px(0.), px(480.), px(800.), px(300.)), px(0.));
    }

    #[test]
    fn late_browser_layout_keeps_the_reply_visible() {
        let first = reveal_offset(px(0.), px(10_000.), px(480.), px(800.), px(20_000.));
        let next = reveal_offset(first, px(14_000.) + first, px(480.), px(800.), px(20_000.));
        assert_eq!(px(14_000.) + next, px(160.));
    }
}

/// A per-line formatting applied by the toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinePrefix {
    Bullet,
    Number,
    Quote,
}

/// Checks and copies files chosen for a draft. Each accepted file is copied to its own
/// generated folder under the draft's outgoing directory, with a cleaned name and
/// owner-only, non-executable permissions (0600). Returns the attachments and the reasons
/// for any refusals. Blocking.
fn prepare_attachments(paths: Vec<std::path::PathBuf>, dir: &std::path::Path, mut total: u64) -> (Vec<DraftAttachment>, Vec<String>) {
    use overlook_core::attachment_policy::sanitize_filename;
    let mut added = Vec::new();
    let mut refused = Vec::new();
    for path in paths {
        let Some(original) = path.file_name().map(|n| n.to_string_lossy().to_string()) else { continue };
        let Ok(content) = std::fs::read(&path) else {
            refused.push(format!("Couldn’t read “{}”.", sanitize_filename(&original)));
            continue;
        };
        match stage_attachment(&original, &content, dir, total, None, true) {
            Ok(att) => {
                total += att.size_bytes;
                added.push(att);
            }
            Err(reason) => refused.push(reason),
        }
    }
    (added, refused)
}

/// Applies the outgoing attachment policy to one file's `content` and, if it passes, writes
/// it to its own folder under `dir`. `total` is the size already attached to the message.
/// `content_id` marks an image the quoted original embeds, or a signature's. `scan` runs the
/// malware scan on the copy; a signature's images were scanned when they were added to it. The
/// error is the reason to show the user. Blocking.
pub(super) fn stage_attachment(original: &str, content: &[u8], dir: &std::path::Path, total: u64, content_id: Option<String>, scan: bool) -> Result<DraftAttachment, String> {
    use overlook_core::attachment_policy::{check_outgoing, sanitize_filename, within_size_limit, TOO_LARGE};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let name = sanitize_filename(original);
    if !within_size_limit(total + content.len() as u64) {
        return Err(TOO_LARGE.to_owned());
    }
    // Programs, scripts and archives holding them are never attached.
    let mime_type = check_outgoing(&name, content).map_err(|refusal| {
        tracing::info!(target: "overlook::attachments", reason = ?refusal, "outgoing attachment refused");
        refusal.to_string()
    })?;
    let id = AttachmentId::generate();
    let folder = dir.join(id.as_str());
    let dest = folder.join(&name);
    let written = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)
        .and_then(|_| std::fs::write(&dest, content))
        .and_then(|_| std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600)));
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(format!("Couldn’t attach “{name}”."));
    }
    if scan && crate::malware_scan::scan(&dest) == crate::malware_scan::Scan::Infected {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(crate::malware_scan::INFECTED.to_owned());
    }
    Ok(DraftAttachment { id, filename: name, mime_type: mime_type.into(), size_bytes: content.len() as u64, local_path: dest.to_string_lossy().to_string(), content_id })
}

/// Copies a draft's staged files into `new_dir`, each into its own private attachment folder,
/// and points the attachments at the copies. All or nothing: when a file can't be copied,
/// the copies made so far are removed, the attachments are left unchanged and the error is
/// the file's name. The originals are never touched. Blocking.
fn copy_staged_files(attachments: &mut [DraftAttachment], new_dir: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mut copied = Vec::with_capacity(attachments.len());
    for att in attachments.iter() {
        let src = std::path::PathBuf::from(&att.local_path);
        let file_name = src.file_name().map(|n| n.to_owned()).unwrap_or_else(|| std::ffi::OsString::from(&att.filename));
        let folder = new_dir.join(att.id.as_str());
        let dst = folder.join(file_name);
        let ok = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder).is_ok()
            && std::fs::copy(&src, &dst).is_ok()
            && std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600)).is_ok();
        if !ok {
            let _ = std::fs::remove_dir_all(new_dir);
            return Err(att.filename.clone());
        }
        copied.push(dst.to_string_lossy().into_owned());
    }
    for (att, path) in attachments.iter_mut().zip(copied) {
        att.local_path = path;
    }
    Ok(())
}

/// Saves `draft` if it is still active, or deletes any persisted copy and staged files
/// if the draft was marked unwanted (closed empty or retired by a From switch) while saving.
/// Returns `Ok(true)` when saved and still wanted, `Ok(false)` when cleaned up.
pub(super) fn save_editing_draft_or_cleanup(
    store: &overlook_store::Store,
    outgoing_dir: &std::path::Path,
    unwanted_drafts: &Arc<Mutex<HashSet<DraftId>>>,
    draft: &Draft,
) -> overlook_store::Result<bool> {
    let is_unwanted = || unwanted_drafts.lock().unwrap_or_else(|e| e.into_inner()).contains(&draft.id);
    if is_unwanted() {
        let _ = store.delete_draft(&draft.account_id, &draft.id);
        let _ = std::fs::remove_dir_all(outgoing_dir.join(draft.id.as_str()));
        return Ok(false);
    }
    store.save_editing_draft(draft)?;
    if is_unwanted() {
        let _ = store.delete_draft(&draft.account_id, &draft.id);
        let _ = std::fs::remove_dir_all(outgoing_dir.join(draft.id.as_str()));
        return Ok(false);
    }
    Ok(true)
}

fn read_receipt_toggle_label(requested: bool) -> &'static str {
    if requested {
        overlook_core::read_receipt::REQUEST_READ_RECEIPT_ACTIVE_LABEL
    } else {
        overlook_core::read_receipt::REQUEST_READ_RECEIPT_LABEL
    }
}

fn remove_staged_attachment_files(added: &[DraftAttachment]) {
    for att in added {
        let path = std::path::Path::new(&att.local_path);
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn reconcile_detached_staged_attachments(
    store: &overlook_store::Store,
    outgoing_dir: &std::path::Path,
    draft_id: &DraftId,
    added: Vec<DraftAttachment>,
    unwanted: bool,
) -> bool {
    if unwanted {
        remove_staged_attachment_files(&added);
        let _ = std::fs::remove_dir_all(outgoing_dir.join(draft_id.as_str()));
        return false;
    }
    match store.draft(draft_id) {
        Ok(Some(mut draft)) if draft.state == DraftState::Editing => {
            if added.is_empty() {
                return false;
            }
            let backup = added.clone();
            draft.attachments.extend(added);
            if store.save_draft(&draft).is_ok() {
                true
            } else {
                remove_staged_attachment_files(&backup);
                false
            }
        }
        Ok(Some(_)) => {
            remove_staged_attachment_files(&added);
            false
        }
        _ => {
            remove_staged_attachment_files(&added);
            let _ = std::fs::remove_dir_all(outgoing_dir.join(draft_id.as_str()));
            false
        }
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::{copy_staged_files, prepare_attachments, reconcile_detached_staged_attachments, save_editing_draft_or_cleanup, stage_attachment};
    use overlook_core::{AccountId, Draft, DraftId, DraftState};
    use overlook_store::Store;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    #[test]
    fn changing_from_keeps_every_staged_file_when_one_cannot_be_copied() {
        let root = tempfile::tempdir().unwrap();
        let old_dir = root.path().join("old-draft");
        let new_dir = root.path().join("new-draft");
        let first = stage_attachment("notes.txt", b"first", &old_dir, 0, None, false).unwrap();
        let second = stage_attachment("notes.txt", b"second", &old_dir, 0, None, false).unwrap();
        let mut missing = stage_attachment("gone.txt", b"gone", &old_dir, 0, None, false).unwrap();
        std::fs::remove_file(&missing.local_path).unwrap();
        missing.local_path = old_dir.join("nowhere").join("gone.txt").to_string_lossy().into_owned();

        let mut attachments = vec![first.clone(), second.clone(), missing.clone()];
        assert_eq!(copy_staged_files(&mut attachments, &new_dir), Err("gone.txt".to_owned()));
        assert_eq!(attachments.iter().map(|a| &a.local_path).collect::<Vec<_>>(), [&first.local_path, &second.local_path, &missing.local_path]);
        assert_eq!(std::fs::read(&first.local_path).unwrap(), b"first", "the original is kept");
        assert!(!new_dir.exists(), "partial copies are removed");

        // Two files with the same name keep their own folders and private permissions.
        let mut attachments = vec![first.clone(), second.clone()];
        copy_staged_files(&mut attachments, &new_dir).unwrap();
        assert!(attachments.iter().all(|a| a.local_path.starts_with(new_dir.to_str().unwrap())));
        assert_eq!(std::fs::metadata(&attachments[0].local_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&attachments[1].local_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&attachments[0].local_path).unwrap(), b"first");
        assert_eq!(std::fs::read(&attachments[1].local_path).unwrap(), b"second");
    }

    #[test]
    fn attachments_are_copied_privately_with_clean_names_and_limits() {
        let root = std::env::temp_dir().join(format!("overlook-attach-{}", std::process::id()));
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let report = source.join("report\u{202e}fdp.txt");
        std::fs::write(&report, b"quarterly numbers").unwrap();
        std::fs::set_permissions(&report, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = source.join("holiday.jpg");
        std::fs::write(&program, b"\x7fELF\x02").unwrap();
        let (added, refused) = prepare_attachments(vec![report, program], &root.join("draft"), 0);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].filename, "reportfdp.txt");
        assert_eq!(added[0].mime_type, "text/plain");
        let copied = std::path::Path::new(&added[0].local_path);
        assert_eq!(std::fs::metadata(copied).unwrap().permissions().mode() & 0o777, 0o600, "no exec bit carried over");
        assert_eq!(copied.parent().unwrap().file_name().unwrap().to_str().unwrap(), added[0].id.as_str());
        assert_eq!(refused.len(), 1);
        // Already at the limit: nothing more fits.
        let small = source.join("small.txt");
        std::fs::write(&small, b"x").unwrap();
        let (added, refused) = prepare_attachments(vec![small], &root.join("draft"), 19 * 1024 * 1024);
        assert!(added.is_empty());
        assert_eq!(refused, vec![overlook_core::attachment_policy::TOO_LARGE.to_owned()]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn staged_content_gets_the_same_checks_as_a_picked_file() {
        let root = std::env::temp_dir().join(format!("overlook-stage-{}", std::process::id()));
        let ok = stage_attachment("invoice.pdf", b"%PDF-1.7", &root, 0, None, true).unwrap();
        assert_eq!((ok.filename.as_str(), ok.mime_type.as_str(), ok.size_bytes), ("invoice.pdf", "application/pdf", 8));
        assert_eq!(std::fs::read(&ok.local_path).unwrap(), b"%PDF-1.7");
        assert_eq!(std::fs::metadata(&ok.local_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(stage_attachment("setup.exe", b"MZ", &root, 0, None, true).is_err());
        assert!(stage_attachment("photo.jpg", b"\x7fELF\x02", &root, 0, None, true).is_err());
        assert_eq!(stage_attachment("a.txt", b"x", &root, 19 * 1024 * 1024, None, true), Err(overlook_core::attachment_policy::TOO_LARGE.to_owned()));
        // Refusals leave nothing behind.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        // An image the quote embeds keeps its Content-ID and is not listed as a file.
        let logo = stage_attachment("logo.png", b"\x89PNG\r\n\x1a\n", &root, 0, Some("logo@brand.example".into()), true).unwrap();
        assert_eq!((logo.content_id.as_deref(), logo.is_listed(), ok.is_listed()), (Some("logo@brand.example"), false, true));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn read_receipt_toggle_label_and_icon_asset() {
        use gpui_kit::AssetSource;
        assert_eq!(super::read_receipt_toggle_label(false), "Request read receipt");
        assert_eq!(super::read_receipt_toggle_label(true), "Read receipt requested");
        let loaded = crate::assets::Assets.load("icons/receipt-text.svg").unwrap();
        assert!(loaded.is_some(), "Lucide receipt-text.svg icon should be bundled");
    }

    #[test]
    fn retired_draft_autosave_cleans_up_without_a_live_window() {
        let root = tempfile::tempdir().unwrap();
        let outgoing = root.path().join("outgoing");
        let store = Store::open_in_memory().unwrap();
        let acct = AccountId::from("acct");
        store
            .upsert_account(&overlook_core::Account {
                id: acct.clone(),
                display_name: "Test".into(),
                email: "test@example.com".into(),
                provider: overlook_core::ProviderKind::Local,
                created_at: 1,
            })
            .unwrap();
        let unwanted = Arc::new(Mutex::new(HashSet::new()));

        // Active draft saves cleanly and keeps its staged files.
        let mut active = Draft::new(acct.clone(), overlook_core::DraftKind::New, 1_000);
        active.subject = "Active".into();
        let active_dir = outgoing.join(active.id.as_str());
        let att_active = stage_attachment("active.txt", b"ok", &active_dir, 0, None, false).unwrap();
        active.attachments.push(att_active.clone());
        assert!(save_editing_draft_or_cleanup(&store, &outgoing, &unwanted, &active).unwrap());
        assert!(store.draft(&active.id).unwrap().is_some());
        assert!(std::path::Path::new(&att_active.local_path).exists());

        // Draft retired into `unwanted_drafts` (even after being previously saved and with a closed window)
        // removes any persisted row and staged files rather than resurrecting the old-account draft.
        let mut retired = Draft::new(acct, overlook_core::DraftKind::New, 2_000);
        retired.subject = "Old From".into();
        let retired_dir = outgoing.join(retired.id.as_str());
        let att_retired = stage_attachment("old.txt", b"bye", &retired_dir, 0, None, false).unwrap();
        retired.attachments.push(att_retired.clone());
        store.save_editing_draft(&retired).unwrap();
        unwanted.lock().unwrap().insert(retired.id.clone());

        assert!(!save_editing_draft_or_cleanup(&store, &outgoing, &unwanted, &retired).unwrap());
        assert!(store.draft(&retired.id).unwrap().is_none());
        assert!(!retired_dir.exists());
    }

    #[test]
    fn reconcile_detached_staged_attachments_cleans_up_discarded_or_unwanted_drafts() {
        let root = tempfile::tempdir().unwrap();
        let outgoing = root.path().join("outgoing");
        let store = Store::open_in_memory().unwrap();

        // Discarded / missing draft: cleans up newly staged files and draft directory.
        let discarded_id = DraftId::generate();
        let discarded_dir = outgoing.join(discarded_id.as_str());
        let att = stage_attachment("notes.txt", b"hello", &discarded_dir, 0, None, false).unwrap();
        assert!(std::path::Path::new(&att.local_path).exists());
        assert!(!reconcile_detached_staged_attachments(&store, &outgoing, &discarded_id, vec![att.clone()], false));
        assert!(!std::path::Path::new(&att.local_path).exists());
        assert!(!discarded_dir.exists());

        // Saved editing draft: attaches staged files to the persisted draft.
        let acct = AccountId::from("acct");
        store
            .upsert_account(&overlook_core::Account {
                id: acct.clone(),
                display_name: "Test".into(),
                email: "test@example.com".into(),
                provider: overlook_core::ProviderKind::Local,
                created_at: 1,
            })
            .unwrap();
        let mut draft = Draft::new(acct, overlook_core::DraftKind::New, 1_000);
        draft.subject = "Saved".into();
        store.save_draft(&draft).unwrap();
        let saved_dir = outgoing.join(draft.id.as_str());
        let att2 = stage_attachment("notes.txt", b"hello", &saved_dir, 0, None, false).unwrap();
        assert!(reconcile_detached_staged_attachments(&store, &outgoing, &draft.id, vec![att2.clone()], false));
        let loaded = store.draft(&draft.id).unwrap().unwrap();
        assert_eq!(loaded.attachments.len(), 1);
        assert_eq!(loaded.attachments[0].id, att2.id);

        // Already-queued draft: removes only newly staged files without wiping the draft's dir.
        draft.state = DraftState::Queued;
        store.save_draft(&draft).unwrap();
        let extra = stage_attachment("extra.txt", b"extra", &saved_dir, 0, None, false).unwrap();
        assert!(!reconcile_detached_staged_attachments(&store, &outgoing, &draft.id, vec![extra.clone()], false));
        assert!(!std::path::Path::new(&extra.local_path).exists());
        assert!(std::path::Path::new(&att2.local_path).exists());
    }
}
