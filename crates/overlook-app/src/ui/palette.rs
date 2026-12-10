//! Command palette (Ctrl+K): every action, mailbox and label by typing a few letters,
//! Superhuman-style, so nothing needs the mouse.

use super::calendar::Module;
use super::settings::SettingsPage;
use super::*;
use std::rc::Rc;

/// What a palette entry does when chosen.
#[derive(Clone)]
pub(crate) enum PaletteCommand {
    /// A keyboard action, dispatched as if its shortcut was pressed.
    Action(Rc<dyn Action>),
    Module(Module),
    View(MailboxView),
    AllInboxes,
    MoveTo(MailboxView),
    CreateLabelAndMove { account: AccountId, messages: Vec<MessageId>, initial_name: String },
    Account(AccountId),
    Settings(SettingsPage),
    AddCalendarSubscription,
}

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub title: SharedString,
    pub hint: Option<SharedString>,
    /// A heading drawn above the entry when the one before it belongs to another group.
    pub section: Option<SharedString>,
    /// An icon drawn before the title.
    pub icon: Option<&'static str>,
    pub command: PaletteCommand,
}

/// What the palette lists: every command, or only places mail can be moved to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaletteMode {
    Commands,
    MoveTo,
}

pub(crate) struct CommandPalette {
    pub mode: PaletteMode,
    pub input: Entity<InputState>,
    pub selected: usize,
    pub _subscription: Subscription,
}

/// Entries whose title contains every word of `query` (any case), best first: matches at
/// the start of the title, then at the start of a word, then anywhere.
pub(crate) fn filter_entries(entries: &[PaletteEntry], query: &str) -> Vec<PaletteEntry> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut hits: Vec<(usize, usize, PaletteEntry)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let title = e.title.to_lowercase();
            if !words.iter().all(|w| title.contains(w.as_str())) {
                return None;
            }
            let rank = match words.first() {
                None => 0,
                Some(w) if title.starts_with(w.as_str()) => 0,
                Some(w) if title.split_whitespace().any(|t| t.starts_with(w.as_str())) => 1,
                Some(_) => 2,
            };
            Some((rank, i, e.clone()))
        })
        .collect();
    hits.sort_by_key(|(rank, i, _)| (*rank, *i));
    hits.into_iter().map(|(_, _, e)| e).collect()
}

impl MailWindow {
    pub(crate) fn palette_entries(&self) -> Vec<PaletteEntry> {
        let hint = |a: ShortcutAction| Some(self.shortcut_hint(a));
        let entry = |title: &str, hint: Option<String>, command: PaletteCommand| PaletteEntry {
            title: SharedString::from(title.to_owned()),
            hint: hint.map(SharedString::from),
            section: None,
            icon: None,
            command,
        };
        let action = |a: Box<dyn Action>| PaletteCommand::Action(Rc::from(a));
        let mut out = vec![
            entry("New message", hint(ShortcutAction::Compose), action(Box::new(Compose))),
            entry("Reply", hint(ShortcutAction::Reply), action(Box::new(Reply))),
            entry("Reply all", hint(ShortcutAction::ReplyAll), action(Box::new(ReplyAll))),
            entry("Forward", hint(ShortcutAction::Forward), action(Box::new(Forward))),
            entry("Archive", hint(ShortcutAction::Archive), action(Box::new(ArchiveSelected))),
            entry("Delete", hint(ShortcutAction::Trash), action(Box::new(TrashSelected))),
            entry("Mark read or unread", hint(ShortcutAction::ToggleRead), action(Box::new(ToggleRead))),
            entry("Star or unstar", hint(ShortcutAction::ToggleStar), action(Box::new(ToggleStar))),
            entry("Undo", hint(ShortcutAction::Undo), action(Box::new(UndoLast))),
            entry("Show change history", hint(ShortcutAction::ShowHistory), action(Box::new(ShowHistory))),
            entry("Search mail", hint(ShortcutAction::FocusSearch), action(Box::new(FocusSearch))),
            entry("Sync now", hint(ShortcutAction::SyncNow), action(Box::new(SyncNow))),
            entry("New event", hint(ShortcutAction::NewEvent), action(Box::new(NewEventAction))),
            PaletteEntry {
                title: SharedString::from("Add calendar from URL…".to_owned()),
                hint: None,
                section: None,
                icon: Some("calendar"),
                command: PaletteCommand::AddCalendarSubscription,
            },
            entry("Go to Mail", hint(ShortcutAction::SwitchToMail), PaletteCommand::Module(Module::Mail)),
            entry("Go to Calendar", hint(ShortcutAction::SwitchToCalendar), PaletteCommand::Module(Module::Calendar)),
            entry("Go to Contacts", hint(ShortcutAction::SwitchToContacts), PaletteCommand::Module(Module::Contacts)),
            entry(
                if self.is_sidebar_collapsed() {
                    "Show navigation sidebar"
                } else {
                    "Hide navigation sidebar"
                },
                hint(ShortcutAction::ToggleSidebar),
                action(Box::new(ToggleSidebar)),
            ),
            entry("Quit Overlook", hint(ShortcutAction::Quit), action(Box::new(QuitOverlook))),
        ];
        if !self.is_message_window() && self.renamable_open_folder().is_some() {
            out.push(entry("Rename folder", hint(ShortcutAction::RenameFolder), action(Box::new(RenameFolder))));
        }
        if self.prefs.show_all_inboxes && self.has_account() {
            out.push(entry("Go to All Inboxes", None, PaletteCommand::AllInboxes));
        }
        for (name, kind) in [
            ("Inbox", LabelKind::Inbox),
            ("Starred", LabelKind::Starred),
            ("Snoozed", LabelKind::Snoozed),
            ("Drafts", LabelKind::Drafts),
            ("Outbox", LabelKind::Outbox),
            ("Sent", LabelKind::Sent),
            ("Archive", LabelKind::Archive),
            ("Junk", LabelKind::Spam),
            ("Trash", LabelKind::Trash),
        ] {
            out.push(entry(&format!("Go to {name}"), None, PaletteCommand::View(MailboxView::Kind(kind))));
        }
        let mut user: Vec<&Label> = self.labels.iter().filter(|l| l.kind == LabelKind::User).collect();
        user.sort_by_cached_key(|l| overlook_core::sidebar::folder_title(&l.name).to_lowercase());
        for l in &user {
            out.push(entry(&format!("Go to {}", overlook_core::sidebar::folder_title(&l.name)), Some("label".to_owned()), PaletteCommand::View(MailboxView::Label(l.id.clone()))));
        }
        if self.multi_selected() || !self.thread.is_empty() {
            if !self.offline_active() {
                out.push(entry("Snooze…", None, action(Box::new(SnoozeSelected))));
                let any_snoozed = self.selection_state().any_snoozed
                    || self.active_summary().is_some_and(|s| s.snoozed_until.is_some());
                if any_snoozed {
                    out.push(entry("Unsnooze", None, action(Box::new(UnsnoozeSelected))));
                }
            }
            out.push(entry("Move to…", hint(ShortcutAction::MoveSelected), action(Box::new(MoveSelected))));
            for l in &user {
                out.push(entry(&format!("Move to {}", overlook_core::sidebar::folder_title(&l.name)), Some("label".to_owned()), PaletteCommand::MoveTo(MailboxView::Label(l.id.clone()))));
            }
        }
        for a in self.accounts.iter().filter(|a| a.id != self.account.id) {
            out.push(entry(&format!("Switch to {}", a.email), Some("account".to_owned()), PaletteCommand::Account(a.id.clone())));
        }
        let settings_hint = hint(ShortcutAction::OpenSettings);
        for page in SettingsPage::ALL {
            out.push(entry(&format!("Settings: {}", page.label()), settings_hint.clone(), PaletteCommand::Settings(page)));
        }
        out
    }

    /// The Move picker: the last few destinations first, then every folder, filtered by
    /// what is typed.
    pub(crate) fn move_entries(&self) -> Vec<PaletteEntry> {
        let all = self.move_destinations();
        // Recent rows wear a clock, folder rows the icon the sidebar gives them.
        let entry = |view: &MailboxView, name: &str, recent: bool| PaletteEntry {
            title: SharedString::from(name.to_owned()),
            hint: matches!(view, MailboxView::Label(_)).then(|| SharedString::from("label")),
            section: Some(SharedString::from(if recent { "Recent" } else { "Folders" })),
            icon: Some(match (recent, view) {
                (true, _) => "clock",
                (false, MailboxView::Kind(kind)) => super::sidebar::system_folder(*kind).map(|(_, icon)| icon).unwrap_or("folder"),
                (false, MailboxView::Label(_)) => "folder",
            }),
            command: PaletteCommand::MoveTo(view.clone()),
        };
        let mut out: Vec<PaletteEntry> = self
            .recent_moves
            .iter()
            .filter_map(|r| all.iter().find(|(v, _)| v == r))
            .map(|(v, name)| entry(v, name, true))
            .collect();
        out.extend(all.iter().map(|(v, name)| entry(v, name, false)));
        out
    }

    pub(crate) fn open_move_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_in(PaletteMode::MoveTo, window, cx);
    }

    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_in(PaletteMode::Commands, window, cx);
    }

    fn open_palette_in(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = match mode {
            PaletteMode::Commands => "Type a command, mailbox or label",
            PaletteMode::MoveTo => "Move to…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(&input, window, |this, _state, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                if let Some(p) = this.palette.as_mut() {
                    p.selected = 0;
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.run_palette_selection(window, cx),
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.palette = Some(CommandPalette { mode, input, selected: 0, _subscription: subscription });
        cx.notify();
    }

    pub(crate) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.list_focus.focus(window, cx);
        cx.notify();
    }

    fn palette_matches(&self, cx: &App) -> Vec<PaletteEntry> {
        let Some(p) = &self.palette else { return Vec::new() };
        let query = p.input.read(cx).value().to_string();
        let entries = match p.mode {
            PaletteMode::Commands => self.palette_entries(),
            // A recent destination is listed under Recent and under Folders. Headings go
            // once something is typed, so only the Recent row is kept then.
            PaletteMode::MoveTo if !query.trim().is_empty() => {
                let mut seen: Vec<MailboxView> = Vec::new();
                self.move_entries().into_iter().filter(|e| match &e.command {
                    PaletteCommand::MoveTo(v) if seen.contains(v) => false,
                    PaletteCommand::MoveTo(v) => { seen.push(v.clone()); true }
                    _ => true,
                }).collect()
            }
            PaletteMode::MoveTo => self.move_entries(),
        };
        let mut matches = filter_entries(&entries, &query);
        if p.mode == PaletteMode::MoveTo && !self.offline_active() {
            let targets = self.target_message_ids_by_account();
            let target = (targets.len() == 1).then(|| targets.into_iter().next()).flatten();
            if let Some((account, messages)) = target.filter(|(account, _)| {
                self.manages_folders(account)
                    && self.known_account(account).is_some_and(|a| a.provider == ProviderKind::Gmail)
            }) {
                let trimmed = query.trim().to_owned();
                let entry = PaletteEntry {
                    title: create_label_entry_title(&trimmed).into(),
                    hint: None,
                    section: None,
                    icon: Some("folder"),
                    command: PaletteCommand::CreateLabelAndMove { account, messages, initial_name: trimmed },
                };
                insert_create_label_entry(&mut matches, &query, entry);
            }
        }
        matches
    }

    fn move_palette_selection(&mut self, delta: i32, cx: &mut Context<Self>) {
        let n = self.palette_matches(cx).len().min(PALETTE_ROWS);
        if let Some(p) = self.palette.as_mut() {
            if n > 0 {
                p.selected = (p.selected as i32 + delta).rem_euclid(n as i32) as usize;
            }
        }
        cx.notify();
    }

    fn run_palette_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.palette.as_ref().map(|p| p.selected).unwrap_or(0);
        if let Some(entry) = self.palette_matches(cx).into_iter().nth(selected) {
            self.run_palette_command(entry.command, window, cx);
        }
    }

    pub(crate) fn run_palette_command(&mut self, command: PaletteCommand, window: &mut Window, cx: &mut Context<Self>) {
        self.close_palette(window, cx);
        match command {
            PaletteCommand::Action(action) => window.dispatch_action(action.boxed_clone(), cx),
            PaletteCommand::Module(module) => self.set_module(module, window, cx),
            PaletteCommand::View(view) => {
                if self.is_message_window() {
                    let view = view.clone();
                    if self.in_main_window(cx, move |this, window, cx| {
                        this.set_module(Module::Mail, window, cx);
                        this.all_inboxes = false;
                        this.select_view(view, window, cx);
                    }) {
                        return;
                    }
                }
                self.set_module(Module::Mail, window, cx);
                self.all_inboxes = false;
                self.select_view(view, window, cx);
            }
            PaletteCommand::AllInboxes => {
                if self.is_message_window() {
                    if self.in_main_window(cx, |this, window, cx| {
                        this.set_module(Module::Mail, window, cx);
                        this.open_all_inboxes(window, cx);
                    }) {
                        return;
                    }
                }
                self.set_module(Module::Mail, window, cx);
                self.open_all_inboxes(window, cx);
            }
            PaletteCommand::MoveTo(view) => {
                let drag = ConversationDrag { mail: DraggedMail::Selection, title: String::new(), count: 0 };
                self.drop_on_view(drag, view, window, cx);
            }
            PaletteCommand::CreateLabelAndMove { account, messages, initial_name } => {
                self.open_folder_prompt(account, super::folder_manage::FolderPromptMode::NewLabelAndMove { messages, initial_name }, window, cx);
            }
            PaletteCommand::Account(id) => {
                if self.is_message_window() {
                    let id = id.clone();
                    if self.in_main_window(cx, move |this, window, cx| this.switch_account(id, window, cx)) {
                        return;
                    }
                }
                self.switch_account(id, window, cx);
            }
            PaletteCommand::Settings(page) => self.open_settings(page, window, cx),
            PaletteCommand::AddCalendarSubscription => {
                if self.is_message_window() {
                    if self.in_main_window(cx, |this, window, cx| {
                        this.open_add_subscription_modal(window, cx);
                    }) {
                        return;
                    }
                }
                self.open_add_subscription_modal(window, cx);
            }
        }
    }

    pub(crate) fn render_palette(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let Some(state) = &self.palette else { return div().into_any_element() };
        let matches = self.palette_matches(cx);
        let selected = state.selected.min(matches.len().saturating_sub(1));
        // Headings only while browsing: once filtered, the groups no longer mean much.
        let headings = state.input.read(cx).value().trim().is_empty();
        let mut last_section: Option<SharedString> = None;
        let mut rows: Vec<AnyElement> = Vec::new();
        for (i, e) in matches.into_iter().take(PALETTE_ROWS).enumerate() {
            if headings && e.section.is_some() && e.section != last_section {
                let heading = e.section.clone().expect("checked");
                // A rule closes the group before, so Recent reads as its own block.
                if i > 0 {
                    rows.push(div().mx(px(12.)).mt(px(6.)).h(px(1.)).bg(p.divider).into_any_element());
                }
                rows.push(div().px(px(12.)).pt(px(if i == 0 { 2. } else { 8. })).pb(px(2.)).text_size(crate::ui::ui_px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(heading).into_any_element());
                last_section = e.section.clone();
            }
            let command = e.command.clone();
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("palette-{i}")))
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(12.))
                    .h(px(34.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(crate::ui::ui_px(13.))
                    .when(i == selected, |d| d.bg(p.selection).text_color(p.accent))
                    .when(i != selected, |d| d.hover(|d| d.bg(p.hover)))
                    .children(e.icon.map(|name| crate::assets::icon(name).size(px(15.)).text_color(if i == selected { p.accent } else { p.muted }).into_any_element()))
                    // Folder paths can be long: the name gives way, the hint keeps its place.
                    .child(div().flex_1().min_w_0().truncate().child(e.title.clone()))
                    .children(e.hint.clone().map(|h| div().flex_none().text_size(crate::ui::ui_px(11.)).text_color(p.muted).child(h)))
                    .on_click(cx.listener(move |this, _, window, cx| this.run_palette_command(command.clone(), window, cx)))
                    .into_any_element(),
            );
        }
        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            // Nothing underneath (a message body) may see the clicks meant for this.
            .occlude()
            .flex()
            .justify_center()
            .pt(px(90.))
            .bg(gpui_kit::black().opacity(0.25))
            .on_click(cx.listener(|this, _, window, cx| this.close_palette(window, cx)))
            .child(
                v_flex()
                    .id("palette")
                    .w(px(560.))
                    .max_h(px(470.))
                    .p(px(8.))
                    .gap(px(6.))
                    .rounded(px(10.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.divider)
                    .shadow_lg()
                    // Keep clicks inside from reaching the backdrop.
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| match event.keystroke.key.as_str() {
                        "up" => {
                            this.move_palette_selection(-1, cx);
                            cx.stop_propagation();
                        }
                        "down" => {
                            this.move_palette_selection(1, cx);
                            cx.stop_propagation();
                        }
                        "escape" => {
                            this.close_palette(window, cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }))
                    .child(Input::new(&state.input))
                    .child(v_flex().gap(px(2.)).children(rows)),
            )
            .into_any_element()
    }
}

/// How many matches the palette lists.
const PALETTE_ROWS: usize = 10;

fn create_label_entry_title(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        "Create label and move…".to_owned()
    } else {
        format!("Create label “{trimmed}” and move…")
    }
}

fn insert_create_label_entry(matches: &mut Vec<PaletteEntry>, query: &str, entry: PaletteEntry) {
    let trimmed = query.trim();
    let exact_match = !trimmed.is_empty()
        && matches
            .iter()
            .any(|m| m.title.as_ref().eq_ignore_ascii_case(trimmed));
    if exact_match && matches.len() >= PALETTE_ROWS {
        matches.push(entry);
    } else {
        matches.insert(matches.len().min(PALETTE_ROWS - 1), entry);
    }
}

#[cfg(test)]
mod tests {
    use super::{filter_entries, Module, PaletteCommand, PaletteEntry};
    use gpui_kit::SharedString;

    fn entries(titles: &[&str]) -> Vec<PaletteEntry> {
        titles
            .iter()
            .map(|t| PaletteEntry { title: SharedString::from(t.to_string()), hint: None, section: None, icon: None, command: PaletteCommand::Module(Module::Mail) })
            .collect()
    }

    fn titles(found: Vec<PaletteEntry>) -> Vec<String> {
        found.into_iter().map(|e| e.title.to_string()).collect()
    }

    #[test]
    fn every_word_must_match_and_title_starts_rank_first() {
        let list = entries(&["Go to Archive", "Archive", "Go to Projects", "Move to Projects", "Reply all"]);
        assert_eq!(titles(filter_entries(&list, "arch")), vec!["Archive", "Go to Archive"]);
        assert_eq!(titles(filter_entries(&list, "go proj")), vec!["Go to Projects"]);
        assert_eq!(titles(filter_entries(&list, "PROJ")), vec!["Go to Projects", "Move to Projects"]);
        assert_eq!(filter_entries(&list, "").len(), 5);
        assert!(filter_entries(&list, "zzz").is_empty());
    }

    #[test]
    fn create_label_entry_prefills_title_and_keeps_exact_match_visible() {
        assert_eq!(super::create_label_entry_title(""), "Create label and move…");
        assert_eq!(super::create_label_entry_title("  Receipts  "), "Create label “Receipts” and move…");

        let make_create = |q: &str| PaletteEntry {
            title: SharedString::from(super::create_label_entry_title(q)),
            hint: None,
            section: None,
            icon: None,
            command: PaletteCommand::CreateLabelAndMove {
                account: overlook_core::AccountId::from("gmail:a@example.com"),
                messages: Vec::new(),
                initial_name: q.trim().to_owned(),
            },
        };

        // When no matching labels exist, the create option sits at index 0.
        let mut empty = Vec::new();
        super::insert_create_label_entry(&mut empty, "Receipts", make_create("Receipts"));
        assert_eq!(titles(empty), vec!["Create label “Receipts” and move…"]);

        // When >= 10 entries match without an exact label hit, it sits in the visible 10th slot.
        let mut non_exact = entries(&["F0", "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10"]);
        super::insert_create_label_entry(&mut non_exact, "Tax", make_create("Tax"));
        assert_eq!(non_exact[9].title.as_ref(), "Create label “Tax” and move…");

        // When >= 10 entries include an exact match, existing matches keep priority in the top 10.
        let mut exact = entries(&["Work", "Work 1", "Work 2", "Work 3", "Work 4", "Work 5", "Work 6", "Work 7", "Work 8", "Work 9"]);
        super::insert_create_label_entry(&mut exact, "work", make_create("work"));
        assert_eq!(exact[9].title.as_ref(), "Work 9");
        assert_eq!(exact[10].title.as_ref(), "Create label “work” and move…");
    }
}
