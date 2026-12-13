//! App navigation and contextual commands, independent of the reading panes.

use super::*;
use crate::assets::{color_icon, ColorIcon as C};

pub(super) const RAIL_WIDTH: f32 = 48.;
/// The title bar and the command toolbar share one control size and one vertical inset so
/// their contents sit on the same rhythm; the inset follows the density setting.
pub(super) const HEADER_CONTROL_HEIGHT: f32 = 36.;

pub(super) fn header_height(density: Density) -> f32 {
    let inset = match density {
        Density::Comfortable => 8.,
        Density::Compact => 4.,
    };
    HEADER_CONTROL_HEIGHT + inset * 2.
}

impl MailWindow {
    pub(super) fn render_app_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        v_flex()
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_none()
            .items_center()
            .bg(p.chrome())
            .border_r_1()
            .border_color(p.divider.opacity(0.6))
            .when(!cfg!(target_os = "macos"), |rail| {
                rail.child(
                    div()
                        .h(px(header_height(self.density)))
                        .w_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(brand_tile(24.)),
                )
            })
            .child(
                v_flex().gap(px(4.)).pt(px(8.)).children(
                    [
                        ("rail-mail", "Mail", self.tooltip_with_hint("Mail", ShortcutAction::SwitchToMail), Module::Mail, C::Mail),
                        (
                            "rail-calendar",
                            "Calendar",
                            self.tooltip_with_hint("Calendar", ShortcutAction::SwitchToCalendar),
                            Module::Calendar,
                            C::Calendar,
                        ),
                        (
                            "rail-contacts",
                            "Contacts",
                            self.tooltip_with_hint("Contacts", ShortcutAction::SwitchToContacts),
                            Module::Contacts,
                            C::Contacts,
                        ),
                    ]
                    .into_iter()
                    .map(|(id, label, tip, module, glyph)| {
                        let selected = self.module == module;
                        div()
                            .relative()
                            .w(px(RAIL_WIDTH))
                            .h(px(44.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(selected, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(12.))
                                        .w(px(2.))
                                        .h(px(20.))
                                        .rounded_r(px(3.))
                                        .bg(p.action),
                                )
                            })
                            .child(
                                Button::new(id)
                                    .ghost()
                                    .w(px(38.))
                                    .h(px(40.))
                                    .p(px(4.))
                                    .rounded(px(8.))
                                    .toggled(selected)
                                    .when(selected, |b| b.bg(p.selection))
                                    .accessibility_label(label)
                                    .tooltip(tip)
                                    .child(color_icon(glyph, 21., &p))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_module(module, window, cx)
                                    })),
                            )
                    }),
                ),
            )
            .child(div().flex_1())
            .child(
                Button::new("rail-history")
                    .ghost()
                    .w(px(38.))
                    .h(px(40.))
                    .p(px(4.))
                    .mb(px(4.))
                    .toggled(self.history.is_some())
                    .when(self.history.is_some(), |b| b.bg(p.selection))
                    .accessibility_label("Change history")
                    .tooltip(self.tooltip_with_hint("Change history", ShortcutAction::ShowHistory))
                    .child(color_icon(C::History, 20., &p))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.history.is_some() {
                            this.close_history(window, cx)
                        } else {
                            this.open_history(window, cx)
                        }
                    })),
            )
            .child(
                Button::new("rail-settings")
                    .ghost()
                    .w(px(38.))
                    .h(px(40.))
                    .p(px(4.))
                    .mb(px(10.))
                    .accessibility_label("Settings")
                    .tooltip(self.tooltip_with_hint("Settings", ShortcutAction::OpenSettings))
                    .child(color_icon(C::Settings, 20., &p))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings(SettingsPage::General, window, cx)
                    })),
            )
    }

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let active_acct = self.writing_account();
        let owner = Address::named(&active_acct.display_name, &active_acct.email);
        let mark = self.has_account().then(|| self.account_mark(&active_acct));
        let header_accounts: Vec<(AccountId, String)> = self
            .sidebar_accounts()
            .into_iter()
            .map(|a| {
                let label = self.account_menu_label(&a);
                (a.id, label)
            })
            .collect();
        let active_account = active_acct.id;
        let this_header = cx.entity().downgrade();
        let search_hint = self.shortcut_hint(ShortcutAction::FocusSearch);
        let search_autocomplete_open = self.search_autocomplete.open;
        let has_search_suggestions = !self.search_autocomplete.suggestions.is_empty();
        let search_dropdown = self.render_search_dropdown(cx);
        let search: AnyElement = match self.module {
            Module::Mail => gpui_kit::base::Popup::new(
                "mail-search-popup",
                div()
                    .w_full()
                    .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if !search_autocomplete_open {
                            return;
                        }
                        match event.keystroke.key.as_str() {
                            "down" if has_search_suggestions => {
                                this.move_search_suggestion(1, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                            "up" if has_search_suggestions => {
                                this.move_search_suggestion(-1, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                            "tab" if has_search_suggestions => {
                                if this.accept_search_suggestion(None, window, cx) {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                }
                            }
                            "escape" => {
                                this.close_search_autocomplete(cx);
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }))
                    .child(
                        Input::new(&self.search_input)
                            .prefix(icon("search").size(px(16.)).text_color(p.muted))
                            .suffix(kbd(search_hint, &p))
                            .cleanable(true),
                    ),
            )
            .w_full()
            .anchor(Anchor::TopLeft)
            .offset(px(6.))
            .when_some(search_dropdown, |popup, content| popup.content(content))
            .into_any_element(),
            Module::Contacts => Input::new(&self.contact_search)
                .prefix(icon("search").size(px(16.)).text_color(p.muted))
                .suffix(kbd(search_hint, &p))
                .cleanable(true)
                .into_any_element(),
            Module::Calendar => Button::new("calendar-commands")
                .ghost()
                .w_full()
                .h(px(HEADER_CONTROL_HEIGHT))
                .justify_start()
                .bg(p.message_surface())
                .icon(icon("search").size(px(16.)))
                .label("Search commands")
                .tooltip(self.tooltip_with_hint("Search commands", ShortcutAction::OpenCommandPalette))
                .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx)))
                .into_any_element(),
        };
        TitleBar::new().h(px(header_height(self.density))).bg(p.chrome()).child(
            h_flex()
                .size_full()
                .items_center()
                .gap(px(24.))
                .pl(px(12.))
                .pr(px(20.))
                .when(!cfg!(target_os = "macos"), |bar| {
                    bar.child(
                        div()
                            .w(px(152.))
                            .flex_none()
                            .font_family("Source Serif 4 Display")
                            .text_size(px(23.))
                            .line_height(px(30.))
                            .child("Overlook"),
                    )
                })
                // Centre search in the space the title and account leave for it.
                .child(
                    div()
                        .flex_1()
                        .min_w(px(140.))
                        .flex()
                        .justify_center()
                        .child(div().w_full().max_w(px(620.)).child(search)),
                )
                // Whose mail this is: the account's name beside its avatar, and the
                // service it is with on the avatar's corner.
                .when(mark.is_some(), |row| {
                    row.child(
                        div()
                            .flex_shrink(1.)
                            .min_w(px(0.))
                            .max_w(px(220.))
                            .mr(px(-14.))
                            .truncate()
                            .text_size(crate::ui::ui_px(12.))
                            .text_color(p.muted)
                            .child(owner.display_name()),
                    )
                })
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .child(
                            Button::new("account-settings")
                                .ghost()
                                .size(px(HEADER_CONTROL_HEIGHT))
                                .p(px(3.))
                                .rounded_full()
                                .accessibility_label("Accounts")
                                .tooltip(format!("{} · {}", owner.display_name(), owner.email))
                                .child(owner_avatar(&owner, 29., &p))
                                .dropdown_menu(move |mut menu, _window, _cx| {
                                    if !header_accounts.is_empty() {
                                        menu = menu.label("Accounts");
                                        for (id, label) in &header_accounts {
                                            let target = id.clone();
                                            let t = this_header.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label.clone())
                                                    .checked(*id == active_account)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = t.update(cx, |this, cx| {
                                                            this.switch_account(target.clone(), window, cx)
                                                        });
                                                    }),
                                            );
                                        }
                                        menu = menu.separator();
                                    }
                                    let t = this_header.clone();
                                    menu.item(PopupMenuItem::new("Manage accounts").on_click(
                                        move |_, window, cx| {
                                            let _ = t.update(cx, |this, cx| {
                                                this.open_settings(SettingsPage::Accounts, window, cx)
                                            });
                                        },
                                    ))
                                }),
                        )
                        // Painted over the button's corner; it has no hitbox, so a click
                        // on it still reaches the button.
                        .children(mark.map(|mark| {
                            div()
                                .absolute()
                                .right(px(-3.))
                                .bottom(px(-3.))
                                .p(px(1.5))
                                .rounded_full()
                                .bg(p.chrome())
                                .child(mark.render(13., &p))
                        })),
                ),
        )
    }

    pub(super) fn appearance_menu(
        &self,
        button: Button,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let appearance = self.appearance;
        let this = cx.entity().downgrade();
        button.dropdown_menu(move |menu, window, _cx| {
            let system = theme::system_appearance(window.appearance());
            let mut menu = menu.label("Appearance");
            for pref in AppearancePreference::ALL {
                let this = this.clone();
                let label = if pref == AppearancePreference::FollowSystem {
                    match (theme::desktop_theme_name(), system) {
                        (Some(name), _) => format!("Follow system (currently {name})"),
                        (None, SystemAppearance::Dark) => "Follow system (currently Dark)".to_owned(),
                        (None, SystemAppearance::Light) => "Follow system (currently Light)".to_owned(),
                        (None, SystemAppearance::Unknown) => "Follow system".to_owned(),
                    }
                } else {
                    pref.label().to_owned()
                };
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(pref == appearance)
                        .on_click(move |_, window, cx| {
                            let _ =
                                this.update(cx, |this, cx| this.set_appearance(pref, window, cx));
                        }),
                );
            }
            menu
        })
    }

    pub(super) fn layout_menu(&self, button: Button, cx: &mut Context<Self>) -> impl IntoElement {
        let reading_pane = self.reading_pane;
        let density = self.density;
        let focused_enabled = self.focused_enabled;
        let show_all_inboxes = self.prefs.show_all_inboxes;
        let reminders_enabled = self.prefs.event_reminders;
        let sidebar_visible = !self.is_sidebar_collapsed();
        let this2 = cx.entity().downgrade();
        button.dropdown_menu(move |menu, _window, _cx| {
            let s = this2.clone();
            let a = this2.clone();
            let b = this2.clone();
            let c = this2.clone();
            let d = this2.clone();
            let e = this2.clone();
            let r = this2.clone();
            menu.label("Navigation")
                .item(
                    PopupMenuItem::new("Navigation sidebar")
                        .checked(sidebar_visible)
                        .on_click(move |_, _w, cx| {
                            let _ = s.update(cx, |this, cx| this.toggle_sidebar(cx));
                        }),
                )
                .separator()
                .label("Reading pane")
                .item(
                    PopupMenuItem::new("On the right")
                        .checked(reading_pane == ReadingPane::Right)
                        .on_click(move |_, _w, cx| {
                            let _ = a.update(cx, |this, cx| {
                                this.set_reading_pane(ReadingPane::Right, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("Below the list")
                        .checked(reading_pane == ReadingPane::Bottom)
                        .on_click(move |_, _w, cx| {
                            let _ = b.update(cx, |this, cx| {
                                this.set_reading_pane(ReadingPane::Bottom, cx)
                            });
                        }),
                )
                .separator()
                .label("Density")
                .item(
                    PopupMenuItem::new(if density == Density::Compact {
                        "Comfortable"
                    } else {
                        "Compact"
                    })
                    .on_click(move |_, window, cx| {
                        let _ = c.update(cx, |this, cx| this.toggle_density(window, cx));
                    }),
                )
                .separator()
                .label("Inbox")
                .item(
                    PopupMenuItem::new("Focused Inbox")
                        .checked(focused_enabled)
                        .on_click(move |_, _w, cx| {
                            let _ = d.update(cx, |this, cx| this.toggle_focused_inbox(cx));
                        }),
                )
                .item(
                    PopupMenuItem::new("All Inboxes")
                        .checked(show_all_inboxes)
                        .on_click(move |_, window, cx| {
                            let _ = e.update(cx, |this, cx| {
                                this.set_show_all_inboxes(!show_all_inboxes, window, cx)
                            });
                        }),
                )
                .separator()
                .label("Calendar")
                .item(PopupMenuItem::new("Open reminders").on_click(|_, _, cx| {
                    cx.defer(|cx| crate::lifecycle::show_reminders(crate::single_instance::LaunchEnv::default(), cx));
                }))
                .item(
                    PopupMenuItem::new("Event reminders")
                        .checked(reminders_enabled)
                        .on_click(move |_, _w, cx| {
                            let _ = r.update(cx, |this, cx| {
                                this.prefs.event_reminders = !this.prefs.event_reminders;
                                this.save_prefs(cx);
                            });
                        }),
                )
        })
    }
}
