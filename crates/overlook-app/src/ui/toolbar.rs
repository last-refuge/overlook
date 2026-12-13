//! Customizable command strip and its overflow. Both surfaces execute the same commands.
use super::*;
use super::shell::{header_height, HEADER_CONTROL_HEIGHT};
use crate::assets::{color_icon, color_icon_on_action, ColorIcon as C};
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::button::ButtonCustomVariant;
use gpui_kit::component::{popover::Popover, scroll::ScrollableElement, Disableable};
use overlook_core::toolbar::{
    StripPlan, ToolbarAction as A, ToolbarArea as Area, ToolbarLayout, ToolbarModule as M,
};

/// The room a group separator takes in the strip: the line, its margins and the gaps.
const SEPARATOR_WIDTH: f32 = 13.;
/// The menu half of the split New button.
const SPLIT_WIDTH: f32 = 26.;
const NEW_MESSAGE_LABEL: &str = "New message";
const COMMAND_PADDING: f32 = 8.;
const COMMAND_ICON_SIZE: f32 = 20.;
const COMMAND_LABEL_GAP: f32 = 6.;
const TOOLBAR_GAP: f32 = 2.;
const MAC_BRAND_WIDTH: f32 = 132.;
const SIDEBAR_TOGGLE_SLOT: f32 = 36. + TOOLBAR_GAP + 5. + TOOLBAR_GAP;

/// The other things the split New button can make, beside the module's own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NewItem {
    Message,
    Event,
    Contact,
}

impl From<Module> for M {
    fn from(module: Module) -> Self {
        match module {
            Module::Mail => M::Mail,
            Module::Calendar => M::Calendar,
            Module::Contacts => M::Contacts,
        }
    }
}

#[derive(Clone)]
struct ToolbarDrag {
    module: M,
    action: A,
    label: String,
    glyph: Glyph,
}

impl Render for ToolbarDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        h_flex()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.action)
            .shadow_md()
            .text_size(crate::ui::ui_px(13.))
            .text_color(p.foreground)
            .child(self.glyph.render(&p, false))
            .child(self.label.clone())
    }
}

#[derive(Clone, Copy)]
enum Glyph {
    Color(C),
    Symbol(&'static str),
}
impl Glyph {
    fn render(self, p: &Palette, primary: bool) -> AnyElement {
        match self {
            Self::Color(c) => if primary {
                color_icon_on_action(c, COMMAND_ICON_SIZE, p)
            } else {
                color_icon(c, COMMAND_ICON_SIZE, p)
            }
            .into_any_element(),
            Self::Symbol(name) => icon(name).size(px(18.)).into_any_element(),
        }
    }
}
struct Command {
    label: String,
    glyph: Glyph,
    enabled: bool,
    selected: bool,
    primary: bool,
    hint: String,
}

#[derive(Clone, Copy)]
enum ToolbarEdit {
    Customize,
    Done,
    Reset,
    Nudge(A, Area, bool),
    Move(A, Area),
}

impl MailWindow {
    fn toolbar_command(&self, action: A) -> Command {
        use Glyph::{Color, Symbol};
        let (label, glyph, hint) = match action {
            A::NewMessage => (NEW_MESSAGE_LABEL, Color(C::Compose), self.shortcut_hint(ShortcutAction::Compose)),
            A::Archive => ("Archive", Color(C::Archive), self.shortcut_hint(ShortcutAction::Archive)),
            A::DeleteMail => ("Delete", Color(C::Delete), self.shortcut_hint(ShortcutAction::Trash)),
            A::MoveMail => ("Move to", Color(C::Move), self.shortcut_hint(ShortcutAction::MoveSelected)),
            A::ToggleRead => ("Mark unread", Color(C::Mail), self.shortcut_hint(ShortcutAction::ToggleRead)),
            A::ToggleStar => ("Star", Color(C::Star), self.shortcut_hint(ShortcutAction::ToggleStar)),
            A::Reply => ("Reply", Color(C::Reply), self.shortcut_hint(ShortcutAction::Reply)),
            A::ReplyAll => ("Reply all", Color(C::ReplyAll), self.shortcut_hint(ShortcutAction::ReplyAll)),
            A::Forward => ("Forward", Color(C::Forward), self.shortcut_hint(ShortcutAction::Forward)),
            A::JumpLatest => ("Latest message", Symbol("arrow-down-to-line"), String::new()),
            A::PreviousConversation => ("Previous conversation", Symbol("chevron-left"), self.shortcut_hint(ShortcutAction::PrevConversation)),
            A::NextConversation => ("Next conversation", Symbol("chevron-right"), self.shortcut_hint(ShortcutAction::NextConversation)),
            A::MoveFocus => ("Move to Other", Color(C::Move), String::new()),
            A::AlwaysMoveFocus => ("Always move sender", Color(C::Read), String::new()),
            A::NewEvent => ("New event", Color(C::CalendarAdd), self.shortcut_hint(ShortcutAction::NewEvent)),
            A::Today => ("Today", Color(C::Calendar), self.shortcut_hint(ShortcutAction::CalendarToday)),
            A::PreviousPeriod => ("Previous period", Symbol("chevron-left"), self.shortcut_hint(ShortcutAction::CalendarPrevious)),
            A::NextPeriod => ("Next period", Symbol("chevron-right"), self.shortcut_hint(ShortcutAction::CalendarNext)),
            A::Day => ("Day", Color(C::Day), self.shortcut_hint(ShortcutAction::CalendarDay)),
            A::Week => ("Week", Color(C::Week), self.shortcut_hint(ShortcutAction::CalendarWeek)),
            A::Month => ("Month", Color(C::Month), self.shortcut_hint(ShortcutAction::CalendarMonth)),
            A::Agenda => ("Agenda", Color(C::Agenda), self.shortcut_hint(ShortcutAction::CalendarAgenda)),
            A::EditEvent | A::EditContact => ("Edit", Color(C::Edit), String::new()),
            A::DeleteEvent | A::DeleteContact => ("Delete", Color(C::Delete), String::new()),
            A::NewContact => ("New contact", Color(C::ContactAdd), String::new()),
            A::ContactMessage => (NEW_MESSAGE_LABEL, Color(C::Compose), String::new()),
            A::ContactMail => ("Mail from", Color(C::Mail), String::new()),
            A::Sync => ("Sync", Color(C::Sync), self.shortcut_hint(ShortcutAction::SyncNow)),
            A::Appearance => ("Appearance", Color(C::Appearance), String::new()),
            A::Layout => ("Layout", Color(C::Layout), String::new()),
            A::Unknown => ("Unavailable", Symbol("circle-help"), String::new()),
        };
        let mut command = Command {
            label: label.into(),
            glyph,
            enabled: true,
            selected: false,
            primary: matches!(action, A::NewMessage | A::NewEvent | A::NewContact),
            hint,
        };
        let reading = self.outbox_selected.is_none()
            && (self.composer.is_none() || self.composer_is_inline());
        let multi = self.multi_selected();
        let active = reading && (multi || (self.selected_summary().is_some() && !self.thread.is_empty()));
        let (trash, inbox) = self.removal_state();
        match action {
            A::Archive => {
                // Offline folders have no Inbox or Archive.
                command.enabled = active && !self.offline_active();
                if trash || !inbox {
                    command.label = if trash { "Restore" } else { "To Inbox" }.into();
                    command.glyph = Color(C::Move);
                }
            }
            A::DeleteMail => command.enabled = active && !trash,
            A::MoveMail => command.enabled = active,
            A::Reply | A::ReplyAll | A::Forward => command.enabled = active && !multi,
            A::ToggleRead => {
                command.enabled = active;
                let any_unread = if multi { self.selection_state().any_unread } else { self.thread.iter().any(|m| !m.is_read) };
                if any_unread {
                    command.label = "Mark read".into();
                    command.glyph = Color(C::Read);
                }
            }
            A::ToggleStar => {
                command.enabled = active;
                command.selected = if multi { self.selection_state().all_starred } else { self.selected_summary().is_some_and(|s| s.starred) };
                if command.selected {
                    command.label = "Unstar".into();
                }
            }
            A::JumpLatest => command.enabled = active && !multi && self.thread.len() > 1,
            A::PreviousConversation | A::NextConversation => {
                command.enabled = reading && !self.conversations.is_empty()
            }
            A::MoveFocus | A::AlwaysMoveFocus => {
                command.enabled = active
                    && !multi
                    && self.focused_enabled
                    && self.view == MailboxView::Kind(LabelKind::Inbox);
                if self.inbox_tab != FocusTab::Focused && action == A::MoveFocus {
                    command.label = "Move to Focused".into();
                }
            }
            A::NewEvent => {
                command.enabled =
                    self.new_event.is_none() && self.calendars.iter().any(|c| c.can_edit)
            }
            A::EditEvent | A::DeleteEvent => {
                command.enabled = self.new_event.is_none()
                    && self
                        .cal_selected
                        .as_ref()
                        .and_then(|id| self.cal_events.iter().find(|e| &e.id == id))
                        .is_some_and(|e| self.can_edit_calendar_event(e))
            }
            A::Day | A::Week | A::Month | A::Agenda => {
                command.selected = self.cal_view
                    == match action {
                        A::Day => CalView::Day,
                        A::Week => CalView::Week,
                        A::Month => CalView::Month,
                        _ => CalView::Agenda,
                    }
            }
            A::NewContact => command.enabled = self.contact_form.is_none(),
            A::ContactMessage | A::ContactMail | A::EditContact | A::DeleteContact => {
                let selected = self
                    .contact_selected
                    .as_ref()
                    .and_then(|id| self.contacts.iter().find(|c| &c.id == id));
                command.enabled = self.contact_form.is_none()
                    && selected.is_some_and(|c| match action {
                        A::ContactMessage | A::ContactMail => !c.email.is_empty(),
                        A::DeleteContact => c.is_editable(),
                        _ => true,
                    });
                if action == A::EditContact && !selected.is_some_and(|c| c.is_editable()) {
                    command.label = "Add to contacts".into();
                    command.glyph = Color(C::ContactAdd);
                }
            }
            A::Sync => command.enabled = !self.is_syncing_active(),
            A::Unknown => command.enabled = false,
            _ => {}
        }
        command
    }

    fn run_toolbar_command(&mut self, action: A, window: &mut Window, cx: &mut Context<Self>) {
        if !self.toolbar_command(action).enabled {
            return;
        }
        self.toolbar_more_open = false;
        self.toolbar_editing = false;
        match action {
            A::NewMessage => self.compose_new(window, cx),
            A::Archive => self.on_archive(&ArchiveSelected, window, cx),
            A::DeleteMail => self.on_trash(&TrashSelected, window, cx),
            A::ToggleRead => self.on_toggle_read(&ToggleRead, window, cx),
            A::ToggleStar => self.on_toggle_star(&ToggleStar, window, cx),
            A::Reply => self.reply_default(window, cx),
            A::ReplyAll => self.reply(DraftKind::ReplyAll, window, cx),
            A::Forward => self.reply(DraftKind::Forward, window, cx),
            A::JumpLatest => {
                self.cancel_composer_reveal();
                if let Some(index) = self
                    .selected_summary()
                    .and_then(|s| self.reader_message_index(&s.latest_message_id))
                {
                    self.reader_scroll.scroll_to_top_of_item(index);
                }
            }
            A::PreviousConversation => self.move_selection(-1, window, cx),
            A::NextConversation => self.move_selection(1, window, cx),
            A::MoveFocus | A::AlwaysMoveFocus => self.move_focus(
                self.inbox_tab != FocusTab::Focused,
                action == A::AlwaysMoveFocus,
                window,
                cx,
            ),
            A::NewEvent => self.start_new_event(window, cx),
            A::Today => self.cal_today(cx),
            A::PreviousPeriod => self.cal_step(-1, cx),
            A::NextPeriod => self.cal_step(1, cx),
            A::Day => self.set_cal_view(CalView::Day, cx),
            A::Week => self.set_cal_view(CalView::Week, cx),
            A::Month => self.set_cal_view(CalView::Month, cx),
            A::Agenda => self.set_cal_view(CalView::Agenda, cx),
            A::EditEvent => {
                if let Some(id) = self.cal_selected.clone() {
                    self.request_edit_event(id, window, cx);
                }
            }
            A::DeleteEvent => {
                if let Some(id) = self.cal_selected.clone() {
                    self.request_delete_event(id, window, cx);
                }
            }
            A::NewContact => self.start_new_contact(None, window, cx),
            A::ContactMessage => {
                if let Some(who) = self
                    .contact_selected
                    .as_ref()
                    .and_then(|id| self.contacts.iter().find(|c| &c.id == id))
                    .map(|c| c.address())
                {
                    self.compose_to_contact(who, window, cx);
                }
            }
            A::ContactMail => {
                if let Some(email) = self
                    .contact_selected
                    .as_ref()
                    .and_then(|id| self.contacts.iter().find(|c| &c.id == id))
                    .map(|c| c.email.clone())
                {
                    let query = format!("from:{email}");
                    self.set_module(Module::Mail, window, cx);
                    self.search_input
                        .update(cx, |s, cx| s.set_value(query.clone(), window, cx));
                    self.set_search(query, window, cx);
                }
            }
            A::EditContact => {
                if let Some(contact) = self
                    .contact_selected
                    .as_ref()
                    .and_then(|id| self.contacts.iter().find(|c| &c.id == id))
                    .cloned()
                {
                    if contact.is_editable() {
                        self.start_edit_contact(contact.id, window, cx);
                    } else {
                        self.start_new_contact(Some(contact.address()), window, cx);
                    }
                }
            }
            A::DeleteContact => {
                if let Some(id) = self.contact_selected.clone() {
                    self.delete_contact(id, window, cx);
                }
            }
            A::Sync => self.sync_now(window, cx),
            A::MoveMail => self.open_move_palette(window, cx),
            A::Appearance | A::Layout | A::Unknown => {}
        }
        cx.notify();
    }

    fn toolbar_button(
        &self,
        action: A,
        compact: bool,
        strip_new_width: Option<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let in_more = strip_new_width.is_none();
        let p = *cx.palette();
        let command = self.toolbar_command(action);
        let label: SharedString = command.label.clone().into();
        let only_icon = compact
            || matches!(
                action,
                A::PreviousConversation
                    | A::NextConversation
                    | A::PreviousPeriod
                    | A::NextPeriod
                    | A::Appearance
                    | A::Layout
                    | A::JumpLatest
            );
        let only_icon = !in_more && !command.primary && only_icon;
        let tip = if command.hint.is_empty() {
            command.label.clone()
        } else {
            format!("{} ({})", command.label, command.hint)
        };
        let button = Button::new(SharedString::from(format!("toolbar-{action:?}")))
            .ghost()
            .small()
            .h(px(if in_more { 34. } else { HEADER_CONTROL_HEIGHT }))
            .px(px(COMMAND_PADDING))
            .flex_none()
            .accessibility_label(label.clone())
            .tooltip(format!("{tip} · Drag to rearrange"))
            .disabled(!command.enabled && !self.toolbar_editing)
            .when(!command.enabled && !self.toolbar_editing, |b| {
                b.opacity(0.45)
            })
            .toggled(command.selected)
            .when(command.selected, |b| {
                b.bg(p.selection).text_color(p.selection_text)
            })
            .when_some(strip_new_width.filter(|_| command.primary), |b, width| {
                primary_fill(b.w(width), &p, cx)
            })
            .when(in_more, |b| b.w_full().justify_start())
            .child(
                h_flex()
                    .items_center()
                    .gap(px(COMMAND_LABEL_GAP))
                    .when(in_more || command.primary, |row| row.w_full())
                    .child(command.glyph.render(&p, command.primary && !in_more))
                    .when(!only_icon, |row| row.child(label))
                    // Move to opens a list of folders to pick from.
                    .when(action == A::MoveMail && !only_icon && !in_more, |row| {
                        row.child(icon("chevron-down").size(px(13.)).text_color(p.muted))
                    }),
            );
        if self.toolbar_editing {
            return button.into_any_element();
        }
        match action {
            A::Appearance => self.appearance_menu(button, cx).into_any_element(),
            A::Layout => self.layout_menu(button, cx).into_any_element(),
            _ => {
                let button = button
                    .on_action(cx.listener(move |this, _: &Confirm, window, cx| {
                        cx.stop_propagation();
                        this.run_toolbar_command(action, window, cx);
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_toolbar_command(action, window, cx)
                    }));
                if command.primary && !in_more {
                    self.split_new_button(action, button, cx)
                } else {
                    button.into_any_element()
                }
            }
        }
    }

    /// The module's New button joined to a menu of the other things Overlook can make, so a
    /// message, an event or a contact is one click away from anywhere.
    fn split_new_button(&self, action: A, button: Button, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let items: Vec<NewItem> = match action {
            A::NewEvent => vec![NewItem::Message, NewItem::Contact],
            A::NewContact => vec![NewItem::Message, NewItem::Event],
            _ => vec![NewItem::Event, NewItem::Contact],
        };
        let compose_hint = self.shortcut_hint(ShortcutAction::Compose);
        let event_hint = self.shortcut_hint(ShortcutAction::NewEvent);
        let this = cx.entity().downgrade();
        let menu = primary_fill(Button::new("toolbar-new-more"), &p, cx)
            .small()
            .h(px(HEADER_CONTROL_HEIGHT))
            .w(px(SPLIT_WIDTH))
            .px(px(0.))
            .flex_none()
            .rounded_tl(px(0.))
            .rounded_bl(px(0.))
            .border_l_1()
            .border_color(p.on_action.opacity(0.28))
            .icon(icon("chevron-down").size(px(14.)))
            .accessibility_label("More new items")
            .tooltip("New event, message or contact")
            .dropdown_menu(move |mut menu, _window, _cx| {
                for item in &items {
                    let (label, glyph, hint) = match item {
                        NewItem::Message => (NEW_MESSAGE_LABEL, "square-pen", compose_hint.as_str()),
                        NewItem::Event => ("New event", "calendar-plus", event_hint.as_str()),
                        NewItem::Contact => ("New contact", "user-plus", ""),
                    };
                    let (t, item) = (this.clone(), *item);
                    let label = if hint.is_empty() { label.to_owned() } else { format!("{label}  ·  {hint}") };
                    menu = menu.item(PopupMenuItem::new(label).icon(icon(glyph)).on_click(move |_, window, cx| {
                        let _ = t.update(cx, |this, cx| this.start_new_item(item, window, cx));
                    }));
                }
                menu
            });
        h_flex()
            .flex_none()
            .items_center()
            .child(button.rounded_tr(px(0.)).rounded_br(px(0.)))
            .child(menu)
            .into_any_element()
    }

    /// Opens the module a new item belongs to and starts it there.
    pub(super) fn start_new_item(&mut self, item: NewItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_message_window() && self.in_main_window(cx, move |this, window, cx| this.start_new_item(item, window, cx)) {
            return;
        }
        self.toolbar_more_open = false;
        match item {
            NewItem::Message => {
                self.set_module(Module::Mail, window, cx);
                self.compose_new(window, cx);
            }
            NewItem::Event => {
                self.set_module(Module::Calendar, window, cx);
                self.start_new_event(window, cx);
            }
            NewItem::Contact => {
                self.set_module(Module::Contacts, window, cx);
                self.start_new_contact(None, window, cx);
            }
        }
        cx.notify();
    }

    fn save_toolbar_layout(&mut self, layout: ToolbarLayout, cx: &mut Context<Self>) {
        self.toolbar_layouts.set(self.module.into(), layout);
        self.save_setting("toolbar.layouts", &self.toolbar_layouts);
        cx.notify();
    }

    fn drop_toolbar_action(
        &mut self,
        drag: &ToolbarDrag,
        area: Area,
        before: Option<A>,
        cx: &mut Context<Self>,
    ) {
        if drag.module != M::from(self.module) {
            return;
        }
        let mut layout = self.toolbar_layouts.layout(drag.module);
        if layout.move_action(drag.action, area, before) {
            self.save_toolbar_layout(layout, cx);
        }
        // Keep the editor open for multiple edits; dismiss a regular overflow after a drop.
        if !self.toolbar_editing {
            self.toolbar_more_open = false;
            cx.notify();
        }
    }

    fn draggable_command(
        &self,
        action: A,
        area: Area,
        child: AnyElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = *cx.palette();
        let module = M::from(self.module);
        let command = self.toolbar_command(action);
        let drag = ToolbarDrag {
            module,
            action,
            label: command.label,
            glyph: command.glyph,
        };
        div()
            .id(SharedString::from(format!(
                "toolbar-slot-{area:?}-{action:?}"
            )))
            .flex_none()
            .border_l_2()
            .border_color(gpui_kit::transparent_black())
            .when(area == Area::More, |row| row.w_full())
            .child(
                h_flex()
                    .relative()
                    .items_center()
                    .group("toolbar-command")
                    .child(child)
                    // The grip shows on hover in the gap before the command, taking no room
                    // of its own: the whole command is the drag handle.
                    .when(area == Area::Strip, |row| {
                        row.child(
                            div()
                                .absolute()
                                .left(px(-9.))
                                .top_0()
                                .bottom_0()
                                .w(px(8.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .opacity(0.)
                                .group_hover("toolbar-command", |style| style.opacity(0.75))
                                .child(icon("grip-vertical").size(px(10.)).text_color(p.muted)),
                        )
                    }),
            )
            .can_drop(move |value, _, _| {
                value
                    .downcast_ref::<ToolbarDrag>()
                    .is_some_and(|d| d.module == module)
            })
            .drag_over::<ToolbarDrag>(move |style, _, _, _| {
                style.border_color(p.action).bg(p.hover)
            })
            .on_drag(drag, |d, _, _, cx| cx.new(|_| d.clone()))
            .on_drop(cx.listener(move |this, d: &ToolbarDrag, _, cx| {
                this.drop_toolbar_action(d, area, Some(action), cx)
            }))
    }

    pub(super) fn render_app_toolbar(
        &self,
        width: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = *cx.palette();
        let macos = cfg!(target_os = "macos");
        let command_width = if macos {
            width - px(MAC_BRAND_WIDTH + TOOLBAR_GAP + SIDEBAR_TOGGLE_SLOT)
        } else {
            width - px(SIDEBAR_TOGGLE_SLOT)
        };
        let collapsed = self.is_sidebar_collapsed();
        let sidebar_label = if collapsed {
            "Show navigation sidebar"
        } else {
            "Hide navigation sidebar"
        };
        let sidebar_toggle = Button::new("toolbar-sidebar-toggle")
            .ghost()
            .small()
            .h(px(HEADER_CONTROL_HEIGHT))
            .w(px(36.))
            .toggled(collapsed)
            .when(collapsed, |b| b.bg(p.selection))
            .icon(
                icon(if collapsed {
                    "panel-left-open"
                } else {
                    "panel-left-close"
                })
                .size(px(18.)),
            )
            .accessibility_label(sidebar_label)
            .tooltip(self.tooltip_with_hint(sidebar_label, ShortcutAction::ToggleSidebar))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)));
        let compact = command_width < px(1160.);
        let layout = self.toolbar_layouts.layout(self.module.into());
        // Labels are measured in the buttons' own font, so the strip shows every command
        // that fits and overflows only what doesn't.
        let font = window.text_style().font();
        let label_size = window.rem_size() * 0.875;
        let label_width = |label: &str, font: &Font| {
            let run = TextRun {
                len: label.len(),
                font: font.clone(),
                color: p.foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(SharedString::from(label.to_owned()), label_size, &[run], None)
                    .width,
            )
        };
        const LABELLED_BUTTON_EXTRAS: f32 = COMMAND_PADDING * 2. + COMMAND_ICON_SIZE + COMMAND_LABEL_GAP;
        // Drop edge, gap after the button, and a pixel for rounding.
        const LABELLED_SLOT_EXTRAS: f32 = 2. + TOOLBAR_GAP + 1.;
        const ICON_ONLY: f32 = 2. + COMMAND_PADDING * 2. + COMMAND_ICON_SIZE + TOOLBAR_GAP - 3.;
        // Match Mail's button at the configured interface font and text size.
        let mut new_label_font = font.clone();
        new_label_font.family = SharedString::from(self.prefs.fonts.effective_ui_family().to_owned());
        let new_button_width = label_width(NEW_MESSAGE_LABEL, &new_label_font) + LABELLED_BUTTON_EXTRAS;
        let visible = layout.visible_count(
            f32::from(command_width) - 90.,
            |action| {
                let command = self.toolbar_command(action);
                if command.primary {
                    new_button_width + LABELLED_SLOT_EXTRAS + SPLIT_WIDTH
                } else if compact
                    || matches!(command.glyph, Glyph::Symbol(_))
                    || matches!(action, A::Appearance | A::Layout)
                {
                    ICON_ONLY
                } else {
                    label_width(&command.label, &font) + LABELLED_BUTTON_EXTRAS + LABELLED_SLOT_EXTRAS
                }
            },
            SEPARATOR_WIDTH,
        );
        let overflow = layout.strip[visible..].to_vec();
        let before = overflow.first().copied();
        let module = M::from(self.module);
        // Groups are separated wherever they meet, and the trailing navigation and app
        // commands sit at the far end, whatever order was saved.
        let shown = &layout.strip[..visible];
        let plan = StripPlan::of(shown);
        let mut items: Vec<AnyElement> = Vec::with_capacity(shown.len() * 2);
        for (i, action) in shown.iter().enumerate() {
            if plan.trailing == Some(i) {
                items.push(self.toolbar_gap(*action, cx));
            } else if plan.separators[i] {
                items.push(
                    div()
                        .flex_none()
                        .w(px(1.))
                        .h(px(22.))
                        .mx(px(4.))
                        .bg(p.divider)
                        .into_any_element(),
                );
            }
            let button = self.toolbar_button(*action, compact, Some(px(new_button_width)), cx);
            items.push(
                self.draggable_command(*action, Area::Strip, button, cx)
                    .into_any_element(),
            );
        }
        let trailing = plan.trailing.is_some();
        let toolbar = h_flex()
            .w_full()
            .flex_none()
            .h(px(header_height(self.density)))
            .items_center()
            .gap(px(TOOLBAR_GAP))
            .px(px(8.))
            .rounded(px(8.))
            .bg(p.message_surface())
            .shadow_sm()
            .when(macos, |toolbar| {
                toolbar.child(
                    h_flex()
                        .w(px(MAC_BRAND_WIDTH))
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .font_family("Source Serif 4 Display")
                        .text_size(px(23.))
                        .line_height(px(30.))
                        .child(brand_tile(24.))
                        .child("Overlook"),
                )
            })
            .child(sidebar_toggle)
            .child(
                div()
                    .flex_none()
                    .w(px(1.))
                    .h(px(22.))
                    .mx(px(2.))
                    .bg(p.divider),
            )
            .children(items)
            .child(
                div()
                    .id("toolbar-drop-end")
                    .when(trailing, |d| d.flex_none().w(px(10.)))
                    .when(!trailing, |d| d.flex_1().min_w(px(22.)))
                    .h(px(HEADER_CONTROL_HEIGHT))
                    .rounded(px(5.))
                    .can_drop(move |value, _, _| {
                        value
                            .downcast_ref::<ToolbarDrag>()
                            .is_some_and(|d| d.module == module)
                    })
                    .drag_over::<ToolbarDrag>(move |style, _, _, _| {
                        style.bg(p.selection).border_1().border_color(p.action)
                    })
                    .on_drop(cx.listener(move |this, d: &ToolbarDrag, _, cx| {
                        this.drop_toolbar_action(d, Area::Strip, before, cx)
                    }))
                    .when(layout.strip.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(crate::ui::ui_px(12.))
                                .text_color(p.muted)
                                .child("Drag buttons here from More"),
                        )
                    }),
            )
            .child(self.toolbar_more(overflow, cx));

        // The outer inset replaces inner padding so commands stay aligned with the title.
        div().w_full().flex_none().px(px(4.)).pt(px(3.))
            .bg(p.navigation_palette().sidebar)
            .child(toolbar)
    }

    /// The space before the trailing commands. Dropping a command here puts it first among
    /// them.
    fn toolbar_gap(&self, first: A, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let module = M::from(self.module);
        div()
            .id("toolbar-drop-gap")
            .flex_1()
            .min_w(px(12.))
            .h(px(HEADER_CONTROL_HEIGHT))
            .rounded(px(5.))
            .can_drop(move |value, _, _| {
                value
                    .downcast_ref::<ToolbarDrag>()
                    .is_some_and(|d| d.module == module)
            })
            .drag_over::<ToolbarDrag>(move |style, _, _, _| {
                style.bg(p.selection).border_1().border_color(p.action)
            })
            .on_drop(cx.listener(move |this, d: &ToolbarDrag, _, cx| {
                this.drop_toolbar_action(d, Area::Strip, Some(first), cx)
            }))
            .into_any_element()
    }

    fn toolbar_more(&self, overflow: Vec<A>, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let module = M::from(self.module);
        let this = cx.entity().downgrade();
        let trigger = Button::new("toolbar-more-button")
            .ghost()
            .small()
            .h(px(HEADER_CONTROL_HEIGHT))
            .w(px(36.))
            .icon(icon("ellipsis").size(px(19.)))
            .accessibility_label("More actions and toolbar customization")
            .tooltip("More actions · Drop buttons here to move them into More");
        div()
            .id("toolbar-more-drop")
            .flex_none()
            .rounded(px(6.))
            .can_drop(move |value, _, _| {
                value
                    .downcast_ref::<ToolbarDrag>()
                    .is_some_and(|d| d.module == module)
            })
            .drag_over::<ToolbarDrag>(move |style, _, _, _| {
                style.bg(p.selection).border_1().border_color(p.action)
            })
            .on_drop(cx.listener(|this, d: &ToolbarDrag, _, cx| {
                this.drop_toolbar_action(d, Area::More, None, cx)
            }))
            .child(
                Popover::new("toolbar-more-popover")
                    .anchor(Anchor::TopRight)
                    .open(self.toolbar_more_open)
                    .overlay_closable(!self.toolbar_editing)
                    .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                        this.toolbar_more_open = *open;
                        if !open {
                            this.toolbar_editing = false;
                        }
                        cx.notify();
                    }))
                    .trigger(trigger)
                    .content(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.render_toolbar_more(&overflow, window.viewport_size().height, cx)
                        })
                        .unwrap_or_else(|_| div().into_any_element())
                    }),
            )
    }

    fn render_toolbar_more(
        &self,
        overflow: &[A],
        height: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *cx.palette();
        let layout = self.toolbar_layouts.layout(self.module.into());
        let mut rows = Vec::new();
        let module = M::from(self.module);
        if self.toolbar_editing {
            for (area, title) in [(Area::Strip, "On the toolbar"), (Area::More, "In More")] {
                rows.push(
                    div()
                        .id(SharedString::from(format!("toolbar-area-{area:?}")))
                        .pt(px(10.))
                        .pb(px(5.))
                        .px(px(4.))
                        .rounded(px(4.))
                        .can_drop(move |value, _, _| {
                            value
                                .downcast_ref::<ToolbarDrag>()
                                .is_some_and(|d| d.module == module)
                        })
                        .drag_over::<ToolbarDrag>(move |style, _, _, _| style.bg(p.selection))
                        .on_drop(cx.listener(move |this, d: &ToolbarDrag, _, cx| {
                            this.drop_toolbar_action(d, area, None, cx)
                        }))
                        .text_size(crate::ui::ui_px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child(title)
                        .into_any_element(),
                );
                if layout.actions(area).is_empty() {
                    rows.push(
                        div()
                            .p(px(8.))
                            .text_size(crate::ui::ui_px(12.))
                            .text_color(p.muted)
                            .child("No buttons here")
                            .into_any_element(),
                    );
                }
                for (index, action) in layout.actions(area).iter().enumerate() {
                    rows.push(self.toolbar_editor_row(
                        *action,
                        area,
                        index,
                        layout.actions(area).len(),
                        cx,
                    ));
                }
            }
        } else {
            if !overflow.is_empty() {
                rows.push(
                    div()
                        .pb(px(6.))
                        .text_size(crate::ui::ui_px(11.))
                        .text_color(p.muted)
                        .child("More room needed — your order is saved")
                        .into_any_element(),
                );
            }
            let actions: Vec<_> = overflow.iter().chain(&layout.more).copied().collect();
            if actions.is_empty() {
                rows.push(
                    div()
                        .p(px(8.))
                        .text_size(crate::ui::ui_px(12.))
                        .text_color(p.muted)
                        .child("All buttons are on the toolbar")
                        .into_any_element(),
                );
            }
            for action in actions {
                let button = self.toolbar_button(action, false, None, cx);
                let row = h_flex()
                    .w_full()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(button))
                    .child(icon("grip-vertical").size(px(14.)).text_color(p.muted))
                    .into_any_element();
                rows.push(
                    self.draggable_command(action, Area::More, row, cx)
                        .into_any_element(),
                );
            }
        }
        v_flex()
            .w(px(350.))
            .gap(px(6.))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(
                        if self.toolbar_editing {
                            "Customize toolbar"
                        } else {
                            "More actions"
                        },
                    ))
                    .when(self.toolbar_editing, |row| {
                        row.child(
                            self.bind_toolbar_edit(
                                Button::new("toolbar-customize-done")
                                    .ghost()
                                    .small()
                                    .label("Done"),
                                ToolbarEdit::Done,
                                cx,
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(crate::ui::ui_px(12.))
                    .text_color(p.muted)
                    .w_full()
                    .whitespace_normal()
                    .child("Drag buttons to reorder, or between the toolbar and More."),
            )
            .child(
                v_flex()
                    .id("toolbar-more-scroll")
                    .gap(px(2.))
                    .max_h((height - px(260.)).clamp(px(120.), px(470.)))
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .child(divider(&p))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        self.bind_toolbar_edit(
                            Button::new("toolbar-customize")
                                .ghost()
                                .small()
                                .icon(icon("sliders-horizontal").size(px(15.)))
                                .label(if self.toolbar_editing {
                                    "Reset this toolbar"
                                } else {
                                    "Customize toolbar"
                                }),
                            if self.toolbar_editing {
                                ToolbarEdit::Reset
                            } else {
                                ToolbarEdit::Customize
                            },
                            cx,
                        ),
                    )
                    .child(
                        div()
                            .text_size(crate::ui::ui_px(11.))
                            .text_color(p.muted)
                            .child("Changes save automatically"),
                    ),
            )
            .into_any_element()
    }

    fn apply_toolbar_edit(
        &mut self,
        edit: ToolbarEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match edit {
            ToolbarEdit::Customize => self.toolbar_editing = true,
            ToolbarEdit::Done => {
                self.toolbar_editing = false;
                self.toolbar_more_open = false;
                self.focus_current_module(window, cx);
            }
            ToolbarEdit::Reset => {
                self.toolbar_layouts.reset(self.module.into());
                self.save_setting("toolbar.layouts", &self.toolbar_layouts);
            }
            ToolbarEdit::Nudge(action, area, forward) => {
                let mut layout = self.toolbar_layouts.layout(self.module.into());
                if layout.nudge(action, area, forward) {
                    self.save_toolbar_layout(layout, cx);
                }
            }
            ToolbarEdit::Move(action, area) => {
                let mut layout = self.toolbar_layouts.layout(self.module.into());
                if layout.move_action(action, area, None) {
                    self.save_toolbar_layout(layout, cx);
                }
            }
        }
        cx.notify();
    }

    fn bind_toolbar_edit(
        &self,
        button: Button,
        edit: ToolbarEdit,
        cx: &mut Context<Self>,
    ) -> Button {
        button
            .on_click(
                cx.listener(move |this, _, window, cx| this.apply_toolbar_edit(edit, window, cx)),
            )
            // Popover binds Enter to Confirm; consume it here instead of toggling its trigger.
            .on_action(cx.listener(move |this, _: &Confirm, window, cx| {
                cx.stop_propagation();
                this.apply_toolbar_edit(edit, window, cx);
            }))
    }

    fn toolbar_editor_row(
        &self,
        action: A,
        area: Area,
        index: usize,
        count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *cx.palette();
        let command = self.toolbar_command(action);
        let mut row = h_flex()
            .w_full()
            .h(px(38.))
            .items_center()
            .gap(px(6.))
            .px(px(4.))
            .child(icon("grip-vertical").size(px(12.)).text_color(p.muted))
            .child(command.glyph.render(&p, false))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::ui::ui_px(12.))
                    .child(command.label.clone()),
            );
        for forward in [false, true] {
            let label = format!(
                "Move {} {}",
                command.label,
                if forward { "later" } else { "earlier" }
            );
            let button = Button::new(SharedString::from(format!(
                "toolbar-nudge-{area:?}-{action:?}-{forward}"
            )))
            .ghost()
            .xsmall()
            .w(px(24.))
            .icon(
                icon(if forward {
                    "chevron-down"
                } else {
                    "chevron-up"
                })
                .size(px(14.)),
            )
            .accessibility_label(label.clone())
            .tooltip(label)
            .disabled(if forward {
                index + 1 == count
            } else {
                index == 0
            });
            row = row.child(self.bind_toolbar_edit(
                button,
                ToolbarEdit::Nudge(action, area, forward),
                cx,
            ));
        }
        let to_strip = area == Area::More;
        let label = format!(
            "Move {} to {}",
            command.label,
            if to_strip { "toolbar" } else { "More" }
        );
        let button = Button::new(SharedString::from(format!(
            "toolbar-toggle-{area:?}-{action:?}"
        )))
        .ghost()
        .xsmall()
        .w(px(24.))
        .icon(icon(if to_strip { "plus" } else { "minus" }).size(px(14.)))
        .accessibility_label(label.clone())
        .tooltip(label);
        row = row.child(self.bind_toolbar_edit(
            button,
            ToolbarEdit::Move(action, if to_strip { Area::Strip } else { Area::More }),
            cx,
        ));
        self.draggable_command(action, area, row.into_any_element(), cx)
            .into_any_element()
    }
}

/// Both halves of every New button share the same fill, including Alexander's steel blue.
fn primary_fill(button: Button, p: &Palette, cx: &mut Context<MailWindow>) -> Button {
    if p.resolved == ResolvedTheme::Alexander {
        button
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(rgb(0x3E687E).into())
                    .foreground(p.on_action)
                    .hover(rgb(0x375C6F).into())
                    .active(rgb(0x2F4F60).into()),
            )
            // Custom variants tint the normal fill; this action stays solid.
            .bg(rgb(0x3E687E))
    } else {
        button.primary()
    }
}
