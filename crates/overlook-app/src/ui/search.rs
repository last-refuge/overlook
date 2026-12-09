//! Structured mail search bar autocomplete dropdown, inline ghost completion, and
//! active filter chips.

use super::*;
use overlook_core::search::{
    completion_context, format_completion_replacement, inline_ghost_suffix,
    matching_filter_specs, parse_query, remove_filter_span, SearchCompletion, SearchPrefix,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SearchSuggestion {
    pub label: String,
    pub detail: String,
    pub insert: String,
    pub append_space: bool,
    pub icon: &'static str,
    pub section: &'static str,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SearchAutocompleteState {
    pub open: bool,
    pub selected: usize,
    pub user_navigated: bool,
    pub context: Option<SearchCompletion>,
    pub suggestions: Vec<SearchSuggestion>,
    pub snapshot_value: String,
    pub snapshot_selection: std::ops::Range<usize>,
}

const MAX_SUGGESTIONS: usize = 10;

impl MailWindow {
    /// Recomputes search prefix/value suggestions and inline ghost text from current input
    /// text and caret position, using only in-memory data.
    pub(super) fn refresh_search_suggestions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.module != Module::Mail || !self.search_autocomplete.open {
            self.search_input.update(cx, |s, cx| s.set_ghost_text(None, cx));
            return;
        }
        let (value, selection, has_marked, focused) = self.search_input.update(cx, |s, cx| {
            (
                s.value().to_string(),
                s.selected_range(),
                s.marked_text_range(window, cx).is_some(),
                s.focus_handle(cx).is_focused(window),
            )
        });
        if !focused || has_marked {
            self.close_search_autocomplete(cx);
            return;
        }
        if value == self.search_autocomplete.snapshot_value
            && selection == self.search_autocomplete.snapshot_selection
            && self.search_autocomplete.context.is_some()
        {
            return;
        }

        let ctx = completion_context(&value, selection.clone());
        let suggestions = ctx
            .as_ref()
            .map(|c| self.build_search_suggestions(c))
            .unwrap_or_default();

        self.search_autocomplete.context = ctx.clone();
        self.search_autocomplete.suggestions = suggestions;
        self.search_autocomplete.snapshot_value = value.clone();
        self.search_autocomplete.snapshot_selection = selection.clone();
        if self.search_autocomplete.selected >= self.search_autocomplete.suggestions.len() {
            self.search_autocomplete.selected = 0;
        }
        self.search_autocomplete.user_navigated = false;
        self.update_search_ghost_text(cx);
        cx.notify();
    }

    pub(super) fn close_search_autocomplete(&mut self, cx: &mut Context<Self>) {
        let was_open = self.search_autocomplete.open || !self.search_autocomplete.suggestions.is_empty();
        self.search_autocomplete.open = false;
        self.search_autocomplete.selected = 0;
        self.search_autocomplete.user_navigated = false;
        self.search_autocomplete.context = None;
        self.search_autocomplete.suggestions.clear();
        self.search_input.update(cx, |s, cx| s.set_ghost_text(None, cx));
        if was_open {
            cx.notify();
        }
    }

    pub(super) fn move_search_suggestion(&mut self, delta: i32, cx: &mut Context<Self>) {
        let count = self.search_autocomplete.suggestions.len();
        if count == 0 {
            return;
        }
        self.search_autocomplete.selected =
            (self.search_autocomplete.selected as i32 + delta).rem_euclid(count as i32) as usize;
        self.search_autocomplete.user_navigated = true;
        self.update_search_ghost_text(cx);
        cx.notify();
    }

    fn update_search_ghost_text(&mut self, cx: &mut Context<Self>) {
        let ghost = self.search_autocomplete.context.as_ref().and_then(|ctx| {
            let item = self.search_autocomplete.suggestions.get(self.search_autocomplete.selected)?;
            inline_ghost_suffix(
                &self.search_autocomplete.snapshot_value,
                self.search_autocomplete.snapshot_selection.clone(),
                ctx,
                &item.insert,
                item.append_space,
            )
        });
        self.search_input.update(cx, |s, cx| s.set_ghost_text(ghost, cx));
    }

    /// Applies the chosen suggestion into the search bar and triggers search + next-step
    /// autocomplete (e.g. picking `to:` immediately lists recipient suggestions).
    pub(super) fn accept_search_suggestion(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let idx = index.unwrap_or(self.search_autocomplete.selected);
        let Some(item) = self.search_autocomplete.suggestions.get(idx).cloned() else {
            return false;
        };
        let Some(ctx) = self.search_autocomplete.context.clone() else {
            return false;
        };
        let (range, text) = format_completion_replacement(&ctx, &item.insert, item.append_space);
        let (applied, new_value) = self.search_input.update(cx, |s, cx| {
            if s.marked_text_range(window, cx).is_some() {
                return (false, String::new());
            }
            if s.value().as_str() != self.search_autocomplete.snapshot_value
                || s.selected_range() != self.search_autocomplete.snapshot_selection
            {
                return (false, String::new());
            }
            s.set_ghost_text(None, cx);
            s.set_selected_range(range, cx);
            s.replace(text, window, cx);
            s.focus(window, cx);
            (true, s.value().to_string())
        });
        if !applied {
            return false;
        }
        self.search_autocomplete.snapshot_value.clear();
        self.search_autocomplete.open = true;
        self.set_search(new_value, window, cx);
        self.refresh_search_suggestions(window, cx);
        true
    }

    pub(super) fn remove_search_filter(
        &mut self,
        span: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let updated = remove_filter_span(&self.search_query, span);
        self.search_autocomplete.snapshot_value.clear();
        self.set_search(updated.clone(), window, cx);
        self.search_input.update(cx, |s, cx| {
            s.set_ghost_text(None, cx);
            s.set_value(updated, window, cx);
        });
        self.refresh_search_suggestions(window, cx);
    }

    fn build_search_suggestions(&self, ctx: &SearchCompletion) -> Vec<SearchSuggestion> {
        match ctx {
            SearchCompletion::QuickFilters { .. } => matching_filter_specs("")
                .into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|spec| SearchSuggestion {
                    label: format!("{}:", spec.canonical),
                    detail: spec.description.to_owned(),
                    insert: format!("{}:", spec.canonical),
                    append_space: false,
                    icon: spec.icon,
                    section: "Filter by",
                })
                .collect(),
            SearchCompletion::Prefix { typed, .. } => matching_filter_specs(typed)
                .into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|spec| SearchSuggestion {
                    label: format!("{}:", spec.canonical),
                    detail: format!("{} · {}", spec.description, spec.example),
                    insert: format!("{}:", spec.canonical),
                    append_space: false,
                    icon: spec.icon,
                    section: "Filters",
                })
                .collect(),
            SearchCompletion::Value { prefix, typed, .. } => {
                self.value_suggestions(*prefix, typed)
            }
        }
    }

    fn value_suggestions(&self, prefix: SearchPrefix, typed: &str) -> Vec<SearchSuggestion> {
        let needle = typed.trim().to_ascii_lowercase();
        let mut out: Vec<SearchSuggestion> = Vec::new();
        match prefix {
            SearchPrefix::From
            | SearchPrefix::To
            | SearchPrefix::Cc
            | SearchPrefix::Bcc
            | SearchPrefix::Participant => {
                if needle.is_empty() || "me".starts_with(&needle) {
                    if !needle.eq_ignore_ascii_case("me") {
                        out.push(SearchSuggestion {
                            label: "me".to_owned(),
                            detail: format!("Your address ({})", self.account.email),
                            insert: "me".to_owned(),
                            append_space: true,
                            icon: "mail",
                            section: "People",
                        });
                    }
                }
                let candidates = self.search_people_candidates(typed);
                for addr in candidates {
                    if !needle.is_empty() && needle.eq_ignore_ascii_case(&addr.email) {
                        continue;
                    }
                    let label = match &addr.name {
                        Some(name) if !name.trim().is_empty() => name.trim().to_owned(),
                        _ => addr.email.clone(),
                    };
                    let detail = if label.eq_ignore_ascii_case(&addr.email) {
                        "Address".to_owned()
                    } else {
                        addr.email.clone()
                    };
                    out.push(SearchSuggestion {
                        label,
                        detail,
                        insert: addr.email,
                        append_space: true,
                        icon: "mail",
                        section: "People",
                    });
                    if out.len() >= MAX_SUGGESTIONS {
                        break;
                    }
                }
            }
            SearchPrefix::Has => {
                for (val, desc, ic) in [
                    ("attachment", "Messages with file attachments", "paperclip"),
                    ("star", "Starred messages", "star"),
                    ("invite", "Messages with calendar invitations", "calendar"),
                ] {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: ic,
                            section: "Attributes",
                        });
                    }
                }
            }
            SearchPrefix::Is => {
                for (val, desc, ic) in [
                    ("unread", "Unread conversations", "mail"),
                    ("read", "Already read messages", "mail-open"),
                    ("starred", "Starred messages", "star"),
                    ("important", "Marked important by provider", "shield-alert"),
                    ("sent", "Messages you sent", "send"),
                    ("snoozed", "Currently snoozed conversations", "clock"),
                ] {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: ic,
                            section: "Status",
                        });
                    }
                }
            }
            SearchPrefix::In => {
                for (val, desc, ic) in [
                    ("inbox", "Messages in Inbox", "inbox"),
                    ("sent", "Sent messages", "send"),
                    ("archive", "Archived mail", "inbox"),
                    ("starred", "Starred messages", "star"),
                    ("drafts", "Drafts", "pen-line"),
                    ("snoozed", "Snoozed mail", "clock"),
                    ("trash", "Trash", "trash"),
                    ("spam", "Spam", "shield-alert"),
                    ("anywhere", "Every folder including Trash & Spam", "search"),
                ] {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: ic,
                            section: "Mailboxes",
                        });
                    }
                }
                let mut seen_labels: HashSet<String> = HashSet::new();
                let all_labels = self.labels.iter().chain(
                    self.all_inboxes_active()
                        .then(|| self.other_indexes.values().flat_map(|idx| idx.labels().iter()))
                        .into_iter()
                        .flatten(),
                );
                for lbl in all_labels {
                    if lbl.kind == LabelKind::User && !lbl.name.trim().is_empty() {
                        let key = lbl.name.to_ascii_lowercase();
                        if matches_option(&needle, &lbl.name) && seen_labels.insert(key) {
                            out.push(SearchSuggestion {
                                label: lbl.name.clone(),
                                detail: "Folder / label".to_owned(),
                                insert: lbl.name.clone(),
                                append_space: true,
                                icon: "folder-input",
                                section: "Folders & Labels",
                            });
                            if out.len() >= MAX_SUGGESTIONS {
                                break;
                            }
                        }
                    }
                }
            }
            SearchPrefix::After | SearchPrefix::Before | SearchPrefix::On => {
                let today_iso = overlook_core::tz::local_date(overlook_core::time::now()).to_string();
                let items = [
                    ("today", "Messages from today"),
                    ("yesterday", "Messages from yesterday"),
                    ("thisweek", "This week (since Monday)"),
                    ("thismonth", "This calendar month"),
                    (today_iso.as_str(), "Specific date (YYYY-MM-DD)"),
                ];
                for (val, desc) in items {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: "calendar",
                            section: "Dates",
                        });
                    }
                }
            }
            SearchPrefix::NewerThan | SearchPrefix::OlderThan => {
                for (val, desc) in [
                    ("7d", "7 days"),
                    ("14d", "2 weeks"),
                    ("30d", "30 days"),
                    ("3m", "3 months (~90 days)"),
                    ("1y", "1 year"),
                ] {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: "clock",
                            section: "Relative time",
                        });
                    }
                }
            }
            SearchPrefix::Larger | SearchPrefix::Smaller => {
                for (val, desc) in [
                    ("500k", "At least / at most 500 KB"),
                    ("1m", "1 MB"),
                    ("5m", "5 MB"),
                    ("10m", "10 MB"),
                    ("25m", "25 MB"),
                ] {
                    if matches_option(&needle, val) {
                        out.push(SearchSuggestion {
                            label: val.to_owned(),
                            detail: desc.to_owned(),
                            insert: val.to_owned(),
                            append_space: true,
                            icon: "hard-drive",
                            section: "Message size",
                        });
                    }
                }
            }
            SearchPrefix::Filename => {
                let mut seen = HashSet::new();
                for name in self.conversations.iter().flat_map(|c| c.attachment_names.iter()) {
                    if matches_option(&needle, name) && seen.insert(name.to_ascii_lowercase()) {
                        out.push(SearchSuggestion {
                            label: name.clone(),
                            detail: "Attachment in loaded conversations".to_owned(),
                            insert: name.clone(),
                            append_space: true,
                            icon: "paperclip",
                            section: "Files",
                        });
                        if out.len() >= 6 {
                            break;
                        }
                    }
                }
                for (ext, desc) in [
                    ("pdf", "PDF documents"),
                    ("docx", "Word documents"),
                    ("xlsx", "Excel spreadsheets"),
                    ("csv", "CSV files"),
                    ("png", "PNG images"),
                    ("zip", "ZIP archives"),
                ] {
                    if matches_option(&needle, ext) && seen.insert(ext.to_owned()) {
                        out.push(SearchSuggestion {
                            label: ext.to_owned(),
                            detail: desc.to_owned(),
                            insert: ext.to_owned(),
                            append_space: true,
                            icon: "paperclip",
                            section: "File types",
                        });
                        if out.len() >= MAX_SUGGESTIONS {
                            break;
                        }
                    }
                }
            }
            SearchPrefix::Subject => {}
        }
        out.truncate(MAX_SUGGESTIONS);
        out
    }

    fn search_people_candidates(&self, typed: &str) -> Vec<Address> {
        let needle = typed.trim().to_ascii_lowercase();
        let mut seen: HashSet<String> = HashSet::new();
        let mut out: Vec<Address> = Vec::new();
        let push_addr = |addr: Address, seen: &mut HashSet<String>, out: &mut Vec<Address>| {
            if out.len() >= MAX_SUGGESTIONS {
                return true;
            }
            let key = addr.email.trim().to_ascii_lowercase();
            if !key.is_empty() && seen.insert(key) {
                out.push(addr);
            }
            out.len() >= MAX_SUGGESTIONS
        };

        if !needle.is_empty() {
            for c in overlook_store::contacts_matching(&self.contacts, &needle, MAX_SUGGESTIONS) {
                if !c.email.is_empty() && push_addr(c.address(), &mut seen, &mut out) {
                    return out;
                }
            }
            if self.all_inboxes_active() {
                for (_, c) in &self.other_contacts {
                    if c.email.is_empty() {
                        continue;
                    }
                    let name = c.display_name().to_ascii_lowercase();
                    let email = c.email.to_ascii_lowercase();
                    if (email.starts_with(&needle)
                        || name.split_whitespace().any(|w| w.starts_with(&needle))
                        || name.starts_with(&needle))
                        && push_addr(c.address(), &mut seen, &mut out)
                    {
                        return out;
                    }
                }
            }
        }

        for addr in self.mail_index.known_recipients(&needle, MAX_SUGGESTIONS) {
            if push_addr(addr, &mut seen, &mut out) {
                return out;
            }
        }
        if self.all_inboxes_active() {
            for idx in self.other_indexes.values() {
                for addr in idx.known_recipients(&needle, MAX_SUGGESTIONS) {
                    if push_addr(addr, &mut seen, &mut out) {
                        return out;
                    }
                }
            }
        }

        // Substring fallback on address/domain or full display name (e.g. `to:rouse` or
        // `to:mortgageautomator`) when prefix matching leaves room.
        if !needle.is_empty() && out.len() < MAX_SUGGESTIONS {
            for c in &self.contacts {
                if c.email.is_empty() {
                    continue;
                }
                if (c.email.to_ascii_lowercase().contains(&needle)
                    || c.display_name().to_ascii_lowercase().contains(&needle))
                    && push_addr(c.address(), &mut seen, &mut out)
                {
                    return out;
                }
            }
            for addr in self.mail_index.known_recipients("", 80) {
                if (addr.email.to_ascii_lowercase().contains(&needle)
                    || addr.display_name().to_ascii_lowercase().contains(&needle))
                    && push_addr(addr, &mut seen, &mut out)
                {
                    return out;
                }
            }
        }

        out.truncate(MAX_SUGGESTIONS);
        out
    }

    pub(super) fn render_search_dropdown(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.search_autocomplete.open || self.search_autocomplete.suggestions.is_empty() {
            return None;
        }
        let p = *cx.palette();
        let selected = self
            .search_autocomplete
            .selected
            .min(self.search_autocomplete.suggestions.len().saturating_sub(1));
        let mut last_section: Option<&'static str> = None;
        let mut rows: Vec<AnyElement> = Vec::new();
        for (i, item) in self.search_autocomplete.suggestions.iter().enumerate() {
            if Some(item.section) != last_section {
                if i > 0 {
                    rows.push(div().mx(px(8.)).my(px(4.)).h(px(1.)).bg(p.divider).into_any_element());
                }
                rows.push(
                    div()
                        .px(px(10.))
                        .pt(px(if i == 0 { 2. } else { 4. }))
                        .pb(px(2.))
                        .text_size(ui_px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child(item.section)
                        .into_any_element(),
                );
                last_section = Some(item.section);
            }
            let active = i == selected;
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("search-suggest-{i}")))
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(10.))
                    .h(px(32.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(ui_px(13.))
                    .when(active, |d| d.bg(p.selection).text_color(p.accent))
                    .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                icon(item.icon)
                                    .size(px(14.))
                                    .text_color(if active { p.accent } else { p.muted }),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(item.label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .truncate()
                            .text_size(ui_px(11.))
                            .text_color(p.muted)
                            .child(item.detail.clone()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.accept_search_suggestion(Some(i), window, cx);
                        }),
                    )
                    .into_any_element(),
            );
        }

        Some(
            v_flex()
                .id("mail-search-autocomplete")
                .w(px(580.))
                .max_w(px(620.))
                .p(px(6.))
                .gap(px(2.))
                .rounded(px(10.))
                .bg(p.surface)
                .border_1()
                .border_color(p.divider)
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .child(
                    v_flex()
                        .id("mail-search-autocomplete-rows")
                        .max_h(px(330.))
                        .overflow_y_scroll()
                        .gap(px(1.))
                        .children(rows),
                )
                .child(
                    h_flex()
                        .px(px(10.))
                        .pt(px(6.))
                        .pb(px(2.))
                        .mt(px(2.))
                        .border_t_1()
                        .border_color(p.divider.opacity(0.6))
                        .justify_between()
                        .text_size(ui_px(11.))
                        .text_color(p.muted)
                        .child("Tab to complete · ↑↓ choose · Space to combine filters")
                        .child("Use -prefix to exclude, OR to alternate"),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_active_search_chips(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.search_query.trim().is_empty() {
            return None;
        }
        let parsed = parse_query(&self.search_query);
        if parsed.chips.is_empty() {
            return None;
        }
        let p = *cx.palette();
        Some(
            h_flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .px(px(18.))
                .pt(px(8.))
                .children(parsed.chips.into_iter().enumerate().map(|(i, chip)| {
                    let span = chip.span;
                    h_flex()
                        .id(SharedString::from(format!("search-chip-{i}")))
                        .items_center()
                        .gap(px(5.))
                        .h(px(22.))
                        .pl(px(8.))
                        .pr(px(4.))
                        .rounded(px(11.))
                        .bg(p.chip)
                        .border_1()
                        .border_color(p.divider.opacity(0.8))
                        .text_size(ui_px(11.))
                        .text_color(p.foreground)
                        .child(
                            div()
                                .max_w(px(260.))
                                .truncate()
                                .child(chip.label),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("search-chip-x-{i}")))
                                .size(px(16.))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|d| d.bg(p.hover))
                                .child(icon("x").size(px(11.)).text_color(p.muted))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.remove_search_filter(span.clone(), window, cx);
                                })),
                        )
                }))
                .into_any_element(),
        )
    }
}

pub(super) fn should_apply_search_input_change(current_query: &str, input_value: &str) -> bool {
    current_query != input_value
}

fn matches_option(needle: &str, option: &str) -> bool {
    let opt = option.to_ascii_lowercase();
    needle.is_empty() || (opt.contains(needle) && opt != needle)
}

#[cfg(test)]
mod tests {
    use super::should_apply_search_input_change;

    #[test]
    fn programmatic_search_updates_do_not_retrigger_search() {
        // After accept_search_suggestion / remove_search_filter / on_escape already applied
        // the new query, the deferred InputEvent::Change carries the same string.
        assert!(!should_apply_search_input_change("from:alice@example.com ", "from:alice@example.com "));
        assert!(!should_apply_search_input_change("", ""));
        // Genuine user edits differ from the previously active search_query.
        assert!(should_apply_search_input_change("from:", "from:a"));
        assert!(should_apply_search_input_change("from:alice", "from:alice "));
        assert!(should_apply_search_input_change("foo", ""));
        assert!(should_apply_search_input_change("", "f"));
    }
}
