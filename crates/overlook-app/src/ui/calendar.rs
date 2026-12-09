//! Calendar module: week, day, and agenda views, event details with responses, and a
//! simple new-event form. Everything reads from the local store; changes are written with
//! their pending operation and reach Google through the sync engine.

use super::sidebar::{sidebar_owner_details, SidebarMetrics, ROW_ICON_SIZE};
use super::widgets::*;
use super::MailWindow;
use crate::assets::icon;
use crate::theme::ActivePalette;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::text::TextView;
use gpui_kit::component::Sizable;
use gpui_kit::prelude::*;
use gpui_kit::*;
use overlook_core::sanitize::{sanitize_html, text_to_html, RemoteContent};
use overlook_core::time::now;
use overlook_core::tz;
use overlook_core::*;
use overlook_store::Store;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const CALENDAR_ENABLED_ACCOUNTS_KEY: &str = "calendar_enabled_accounts";

/// Curated palette of distinct, accessible colors for differentiating accounts in Calendar.
pub const ACCOUNT_CALENDAR_COLORS: &[(&str, &str)] = &[
    ("Blue", "#3B82F6"),
    ("Emerald", "#10B981"),
    ("Violet", "#8B5CF6"),
    ("Amber", "#F59E0B"),
    ("Rose", "#F43F5E"),
    ("Teal", "#14B8A6"),
    ("Orange", "#F97316"),
    ("Indigo", "#6366F1"),
    ("Pink", "#EC4899"),
    ("Slate", "#64748B"),
];

pub(crate) struct LoadedCalendarView {
    pub calendars: Vec<Calendar>,
    pub events: Vec<Event>,
    pub status: SyncState,
    pub caldav_connection: Option<CalendarConnection>,
    pub caldav_cached: bool,
    pub caldav_last_sync: Option<i64>,
    pub caldav_changes: Vec<CalDavChange>,
    pub caldav_uncached_accounts: Vec<AccountId>,
    pub subscriptions: Vec<CalendarSubscription>,
    pub subscription_needs_expansion: Vec<CalendarSubscriptionId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CalendarColorTarget {
    Account(AccountId),
    Subscription(CalendarSubscriptionId),
}

/// Source calendar metadata displayed in event details (side panel and modal).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceCalendarInfo {
    pub calendar_name: String,
    pub account_detail: Option<String>,
    pub color: Option<String>,
}

/// Loads the persisted set of checked calendar accounts. Defaults to ONLY the current active
/// account when unset or when none of the previously saved accounts exist anymore.
pub(crate) fn load_calendar_enabled_accounts(
    store: &Store,
    accounts: &[Account],
    active: &AccountId,
) -> BTreeSet<AccountId> {
    let valid: HashSet<&AccountId> = accounts.iter().map(|a| &a.id).collect();
    if let Some(saved) = store
        .setting::<Vec<AccountId>>(CALENDAR_ENABLED_ACCOUNTS_KEY)
        .ok()
        .flatten()
    {
        let filtered: BTreeSet<AccountId> =
            saved.into_iter().filter(|id| valid.contains(id)).collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    let mut default = BTreeSet::new();
    if valid.contains(active) {
        default.insert(active.clone());
    } else if let Some(first) = accounts.first() {
        default.insert(first.id.clone());
    }
    default
}

pub(crate) fn save_calendar_enabled_accounts(store: &Store, enabled: &BTreeSet<AccountId>) {
    let list: Vec<AccountId> = enabled.iter().cloned().collect();
    let _ = store.set_setting(CALENDAR_ENABLED_ACCOUNTS_KEY, &list);
}

/// Resolves a distinct hex color for every registered account. Accounts with a valid custom
/// `AccountPrefs::calendar_color` keep it; all other accounts receive the first unused color
/// from `ACCOUNT_CALENDAR_COLORS` so different accounts never collide by default.
pub(crate) fn resolve_account_calendar_colors(
    accounts: &[Account],
    account_prefs: &HashMap<AccountId, AccountPrefs>,
) -> HashMap<AccountId, String> {
    let mut colors = HashMap::with_capacity(accounts.len());
    let mut used = HashSet::new();

    for acct in accounts {
        if let Some(hex) = account_prefs
            .get(&acct.id)
            .and_then(|p| p.calendar_color.as_deref())
            .map(str::trim)
            .filter(|h| hex_to_hsla(h).is_some())
        {
            let normalized = hex.to_ascii_uppercase();
            used.insert(normalized.clone());
            colors.insert(acct.id.clone(), normalized);
        }
    }

    let mut fallback_idx = 0usize;
    for acct in accounts {
        if colors.contains_key(&acct.id) {
            continue;
        }
        let chosen = ACCOUNT_CALENDAR_COLORS
            .iter()
            .map(|(_, hex)| *hex)
            .find(|hex| !used.contains(&hex.to_ascii_uppercase()))
            .unwrap_or_else(|| {
                let hex = ACCOUNT_CALENDAR_COLORS[fallback_idx % ACCOUNT_CALENDAR_COLORS.len()].1;
                fallback_idx += 1;
                hex
            });
        let normalized = chosen.to_ascii_uppercase();
        used.insert(normalized.clone());
        colors.insert(acct.id.clone(), normalized);
    }

    colors
}

/// Resolves a distinct hex color for every subscribed calendar. Custom `sub.color` overrides
/// are preserved; remaining subscriptions receive the first unused palette color after accounting
/// for all account colors and other subscriptions.
pub(crate) fn resolve_subscription_calendar_colors(
    subscriptions: &[CalendarSubscription],
    account_colors: &HashMap<AccountId, String>,
) -> HashMap<CalendarSubscriptionId, String> {
    let mut colors = HashMap::with_capacity(subscriptions.len());
    let mut used: HashSet<String> = account_colors
        .values()
        .map(|h| h.to_ascii_uppercase())
        .collect();

    for sub in subscriptions {
        if let Some(hex) = sub
            .color
            .as_deref()
            .and_then(normalize_hex_color)
            .filter(|h| hex_to_hsla(h).is_some())
        {
            used.insert(hex.clone());
            colors.insert(sub.id.clone(), hex);
        }
    }

    let mut fallback_idx = 0usize;
    for sub in subscriptions {
        if colors.contains_key(&sub.id) {
            continue;
        }
        let chosen = ACCOUNT_CALENDAR_COLORS
            .iter()
            .map(|(_, hex)| *hex)
            .find(|hex| !used.contains(&hex.to_ascii_uppercase()))
            .unwrap_or_else(|| {
                let hex = ACCOUNT_CALENDAR_COLORS[fallback_idx % ACCOUNT_CALENDAR_COLORS.len()].1;
                fallback_idx += 1;
                hex
            });
        let normalized = chosen.to_ascii_uppercase();
        used.insert(normalized.clone());
        colors.insert(sub.id.clone(), normalized);
    }

    colors
}

fn combine_calendar_statuses(statuses: &[SyncState]) -> SyncState {
    if statuses.is_empty() {
        return SyncState::UpToDate;
    }
    if statuses.len() == 1 {
        return statuses[0].clone();
    }
    if statuses.iter().any(|s| matches!(s, SyncState::Syncing)) {
        return SyncState::Syncing;
    }
    if statuses.iter().any(|s| matches!(s, SyncState::SignInRequired)) {
        return SyncState::SignInRequired;
    }
    if let Some(failed) = statuses.iter().find(|s| matches!(s, SyncState::SyncFailed(_))) {
        return failed.clone();
    }
    if let Some(paused) = statuses.iter().find(|s| matches!(s, SyncState::Paused(_))) {
        return paused.clone();
    }
    if statuses.iter().any(|s| matches!(s, SyncState::UpToDate)) {
        return SyncState::UpToDate;
    }
    SyncState::Offline
}

/// Loads calendars for ALL registered accounts (so every account appears in the sidebar),
/// while loading events, sync status, and CalDAV metadata only for checked `enabled_accounts`.
pub(crate) fn load_calendar_view(
    store: &Store,
    all_accounts: &[Account],
    enabled_accounts: &BTreeSet<AccountId>,
    from: i64,
    to: i64,
    tz_key: &str,
    show_declined_events: bool,
) -> LoadedCalendarView {
    let mut calendars = Vec::new();
    let mut events = Vec::new();
    let mut statuses = Vec::new();
    let mut caldav_changes = Vec::new();
    let mut caldav_uncached_accounts = Vec::new();
    let mut first_enabled_conn: Option<CalendarConnection> = None;
    let mut latest_caldav_sync: Option<i64> = None;
    let mut enabled_list: Vec<&Account> = Vec::new();

    for acct in all_accounts {
        let conn = store.calendar_connection(&acct.id).ok().flatten();
        let enabled_conn = conn.as_ref().filter(|c| c.enabled);
        let caldav_disabled = conn.as_ref().is_some_and(|c| !c.enabled);

        let mut acct_calendars = store.calendars(&acct.id).unwrap_or_default();
        if caldav_disabled {
            acct_calendars.retain(|c| !c.id.0.starts_with("caldav:"));
        }
        calendars.extend(acct_calendars);

        if !enabled_accounts.contains(&acct.id) {
            continue;
        }
        enabled_list.push(acct);

        let caldav_tz_ok = conn.as_ref().is_none_or(|c| {
            c.enabled && store.caldav_timezone_matches(&c.id, tz_key).unwrap_or(false)
        });
        let mut acct_events = store.events_between(&acct.id, from, to).unwrap_or_default();
        if !caldav_tz_ok {
            acct_events.retain(|e| !e.calendar_id.0.starts_with("caldav:"));
        }
        if !show_declined_events {
            acct_events.retain(|e| e.my_response() != Some(ResponseStatus::Declined));
        }
        events.extend(acct_events);

        statuses.push(crate::sync::calendar_status(store, &acct.id));
        caldav_changes.extend(store.caldav_changes(&acct.id).unwrap_or_default());

        if let Some(c) = enabled_conn {
            if first_enabled_conn.is_none() {
                first_enabled_conn = Some(c.clone());
            }
            if !store.caldav_range_cached(&c.id, from, to, tz_key).unwrap_or(false) {
                caldav_uncached_accounts.push(acct.id.clone());
            }
            if let Some(ts) = store.caldav_last_sync(&c.id).ok().flatten() {
                latest_caldav_sync = Some(latest_caldav_sync.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }

    events.extend(store.subscription_events_between(from, to).unwrap_or_default());

    let subscriptions = store.calendar_subscriptions().unwrap_or_default();
    let mut subscription_needs_expansion = Vec::new();
    for sub in &subscriptions {
        calendars.push(sub.to_calendar());
        if sub.visible && !crate::subscription_sync::window_covers(sub, from, to, tz_key) {
            subscription_needs_expansion.push(sub.id.clone());
        }
    }

    events.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.account_id.cmp(&b.account_id))
            .then_with(|| a.id.cmp(&b.id))
    });

    let (caldav_connection, caldav_cached, caldav_last_sync) = if enabled_list.len() == 1 {
        let conn = store.calendar_connection(&enabled_list[0].id).ok().flatten();
        let cached = conn
            .as_ref()
            .filter(|c| c.enabled)
            .is_some_and(|c| store.caldav_range_cached(&c.id, from, to, tz_key).unwrap_or(false));
        let last = conn
            .as_ref()
            .and_then(|c| store.caldav_last_sync(&c.id).ok().flatten());
        (conn, cached, last)
    } else {
        let cached = first_enabled_conn.is_some() && caldav_uncached_accounts.is_empty();
        (first_enabled_conn, cached, latest_caldav_sync)
    };

    LoadedCalendarView {
        calendars,
        events,
        status: combine_calendar_statuses(&statuses),
        caldav_connection,
        caldav_cached,
        caldav_last_sync,
        caldav_changes,
        caldav_uncached_accounts,
        subscriptions,
        subscription_needs_expansion,
    }
}

pub(crate) fn can_edit_event_for_account(
    event: &Event,
    calendar: Option<&Calendar>,
    owner_email: &str,
) -> bool {
    !CalendarSubscription::is_subscription_calendar_id(&event.calendar_id)
        && calendar.is_some_and(|c| event.editable_by(owner_email, c))
        && (!event.calendar_id.0.starts_with("caldav:") || event.attendees.is_empty())
}

/// Picks the default destination calendar for a new event, preferring the active account's
/// preferred editable calendar before falling back to any other account's editable calendar.
pub(crate) fn default_destination_calendar<'a>(
    active_account: &AccountId,
    calendars: &'a [Calendar],
    account_prefs: &HashMap<AccountId, AccountPrefs>,
) -> Option<&'a Calendar> {
    let preferred_for = |account_id: &AccountId| -> Option<&'a Calendar> {
        let prefs = account_prefs.get(account_id);
        let matches_account = |c: &&Calendar| c.account_id == *account_id && c.can_edit;
        if let Some(default_key) = prefs.and_then(|p| p.default_calendar.as_deref()) {
            if let Some(cal) = calendars.iter().filter(matches_account).find(|c| {
                default_key == c.provider_id.as_ref().map(|id| id.0.as_str()).unwrap_or(&c.id.0)
            }) {
                return Some(cal);
            }
        }
        calendars
            .iter()
            .filter(matches_account)
            .find(|c| c.is_primary)
            .or_else(|| calendars.iter().find(matches_account))
    };

    if let Some(cal) = preferred_for(active_account) {
        return Some(cal);
    }
    let mut seen = Vec::new();
    for c in calendars {
        if !seen.contains(&c.account_id) {
            seen.push(c.account_id.clone());
            if let Some(cal) = preferred_for(&c.account_id) {
                return Some(cal);
            }
        }
    }
    calendars.iter().find(|c| c.can_edit)
}

fn account_short_label(account: &Account, custom_name: Option<&str>) -> String {
    custom_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let d = account.display_name.trim();
            (!d.is_empty()).then(|| d.to_owned())
        })
        .unwrap_or_else(|| account.email.clone())
}

/// Formats the source calendar name, color, and owning account subtitle for event details.
pub(crate) fn source_calendar_info(
    event: &Event,
    calendar: Option<&Calendar>,
    account: Option<&Account>,
    custom_account_name: Option<&str>,
    show_account: bool,
) -> SourceCalendarInfo {
    let calendar_name = calendar
        .map(|c| c.name.trim())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| event.calendar_id.0.clone());
    let color = calendar
        .and_then(|c| c.color.clone())
        .or_else(|| event.color.clone());
    let account_detail = if show_account {
        account.and_then(|acct| {
            let custom = custom_account_name.map(str::trim).filter(|n| !n.is_empty());
            let display = {
                let d = acct.display_name.trim();
                (!d.is_empty() && !d.eq_ignore_ascii_case(&acct.email)).then_some(d)
            };
            let name = custom.or(display);
            if calendar_name.eq_ignore_ascii_case(&acct.email) {
                name.filter(|n| !n.eq_ignore_ascii_case(&calendar_name))
                    .map(str::to_owned)
            } else {
                Some(match name {
                    Some(n) if !n.eq_ignore_ascii_case(&acct.email) && !n.eq_ignore_ascii_case(&calendar_name) => {
                        format!("{n} · {}", acct.email)
                    }
                    _ => acct.email.clone(),
                })
            }
        })
    } else {
        None
    };
    SourceCalendarInfo { calendar_name, account_detail, color }
}

pub(crate) fn source_subscription_info(sub: &CalendarSubscription) -> SourceCalendarInfo {
    let account_detail = Some(
        sub.host_label()
            .map(|h| format!("Subscribed calendar · {h}"))
            .unwrap_or_else(|| "Subscribed calendar".to_owned()),
    );
    SourceCalendarInfo {
        calendar_name: sub.name.clone(),
        account_detail,
        color: sub.color.clone(),
    }
}

/// Formats the destination calendar label shown on the selector button in the event form.
pub(crate) fn destination_calendar_button_label(
    calendar: Option<&Calendar>,
    account: Option<&Account>,
    custom_account_name: Option<&str>,
    show_account: bool,
) -> String {
    let Some(cal) = calendar else { return "Choose…".into() };
    if !show_account {
        return cal.name.clone();
    }
    let Some(acct) = account else {
        return cal.name.clone();
    };
    let short = account_short_label(acct, custom_account_name);
    if cal.name.eq_ignore_ascii_case(&acct.email) {
        if !short.eq_ignore_ascii_case(&acct.email) {
            format!("{} · {}", cal.name, short)
        } else {
            cal.name.clone()
        }
    } else if cal.name.eq_ignore_ascii_case(&short) {
        format!("{} · {}", cal.name, acct.email)
    } else {
        format!("{} · {}", cal.name, short)
    }
}

pub(crate) fn toggle_calendar_visibility_in_store(
    store: &Store,
    account_id: &AccountId,
    calendar_id: &CalendarId,
    visible: bool,
) -> overlook_store::Result<()> {
    store.set_calendar_visible(account_id, calendar_id, visible)
}

pub(crate) fn save_event_edit_in_store(
    store: &Store,
    event: &Event,
    scope: RecurrenceScope,
) -> overlook_store::Result<AccountId> {
    store.apply_series_change(&event.account_id, event, scope)?;
    Ok(event.account_id.clone())
}

pub(crate) fn move_event_in_store(
    store: &Store,
    event: &Event,
) -> overlook_store::Result<AccountId> {
    store.apply_event_change(
        &event.account_id,
        event,
        OperationKind::UpdateEvent { event_id: event.id.clone(), scope: RecurrenceScope::This },
    )?;
    Ok(event.account_id.clone())
}

pub(crate) fn delete_event_in_store(
    store: &Store,
    event: &Event,
    scope: RecurrenceScope,
) -> overlook_store::Result<AccountId> {
    store.delete_event_locally_scoped(&event.account_id, event, scope)?;
    Ok(event.account_id.clone())
}

pub(crate) fn respond_to_event_in_store(
    store: &Store,
    event: &mut Event,
    responder: &Account,
    response: ResponseStatus,
) -> overlook_store::Result<AccountId> {
    let mut found = false;
    for a in &mut event.attendees {
        if a.is_self {
            a.response = response;
            found = true;
        }
    }
    if !found {
        event.attendees.push(Attendee {
            email: responder.email.clone(),
            name: Some(responder.display_name.clone()),
            response,
            is_self: true,
            is_organizer: false,
            optional: false,
        });
    }
    store.apply_event_change(
        &event.account_id,
        event,
        OperationKind::RespondToEvent { event_id: event.id.clone(), response },
    )?;
    Ok(event.account_id.clone())
}

pub(crate) fn create_event_in_store(
    store: &Store,
    calendar: &Calendar,
    owner: &Address,
    event: &mut Event,
) -> overlook_store::Result<AccountId> {
    event.account_id = calendar.account_id.clone();
    event.calendar_id = calendar.id.clone();
    event.organizer = Some(owner.clone());
    store.apply_event_change(
        &calendar.account_id,
        event,
        OperationKind::CreateEvent { event_id: event.id.clone() },
    )?;
    Ok(calendar.account_id.clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Module {
    Mail,
    Calendar,
    Contacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CalView {
    Day,
    Week,
    Month,
    Agenda,
}

const HOUR_PX: f32 = 52.;
const GUTTER_PX: f32 = 56.;
const AGENDA_DAYS: i32 = 14;

pub struct NewEvent {
    /// Keep typed event times in their labeled zone while the system/display zone changes.
    pub time_zone: tz::TimeZone,
    pub title: Entity<InputState>,
    pub date: Entity<InputState>,
    pub end_date: Entity<InputState>,
    pub start: Entity<InputState>,
    pub end: Entity<InputState>,
    pub location: Entity<InputState>,
    pub description: Entity<TextareaState>,
    /// Guest addresses, comma separated.
    pub guests: Entity<InputState>,
    pub add_meet: bool,
    /// Free/busy of each guest for the chosen time, after "Check availability".
    pub availability: Vec<(String, Option<bool>)>,
    pub checking: bool,
    /// Monotonic request id bumped whenever form/guests/times/calendar change so stale free/busy responses are discarded.
    pub availability_request_id: u64,
    pub calendar: Option<CalendarId>,
    pub all_day: bool,
    pub error: Option<String>,
    /// `Some` when editing an existing event.
    pub editing: Option<EventId>,
    /// Preserve the version the editor opened, so a refresh cannot silently rebase it.
    pub original: Option<Event>,
    /// For a repeating event: which occurrences the edit applies to.
    pub scope: RecurrenceScope,
    /// The event this form copies, when it was opened with Duplicate.
    pub duplicate_of: Option<Event>,
    /// The time dragged out in the grid, when the form was opened that way. It then shows as
    /// a modal over the grid instead of beside it, with the time still marked behind it.
    pub dragged: Option<(i64, i64)>,
    /// Enter in the title saves a dragged-out event.
    pub _title_enter: Option<Subscription>,
    /// Input change subscriptions that invalidate pending/shown availability results.
    pub _availability_subs: Vec<Subscription>,
}

/// The question asked before editing or deleting one occurrence of a repeating event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopePrompt {
    pub event_id: EventId,
    pub action: ScopeAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeAction {
    Edit,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragMode {
    Move,
    Resize,
}

/// An event block being dragged in the day or week grid.
#[derive(Clone, Debug)]
pub struct CalDrag {
    pub event_id: EventId,
    pub mode: DragMode,
    pub origin_y: f32,
    pub origin_day: i32,
    pub day_offset: i32,
    pub dy: f32,
    pub start: i64,
    pub end: i64,
    pub moved: bool,
}

impl CalDrag {
    /// The times the drag currently proposes, snapped to 15 minutes.
    pub fn proposed(&self) -> (i64, i64) {
        let minutes = ((self.dy / HOUR_PX * 60.) / 15.).round() as i64 * 15;
        let day_shift = if self.day_offset == 0 { 0 } else {
            let date = tz::local_date(tz::add_days(self.start, self.day_offset));
            tz::local_datetime(date, tz::zoned(self.start).time()) - self.start
        };
        let shift = minutes * 60_000 + day_shift;
        match self.mode {
            DragMode::Move => (self.start + shift, self.end + shift),
            DragMode::Resize => (self.start, (self.end + minutes * 60_000).max(self.start + 15 * 60_000)),
        }
    }
}

/// The event modal's size. Until a height is dragged, the modal fits the event it shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EventModalSize {
    pub width: Pixels,
    pub height: Option<Pixels>,
}

impl Default for EventModalSize {
    fn default() -> Self {
        Self { width: px(480.), height: None }
    }
}

impl EventModalSize {
    /// The size that puts the dragged edge under the pointer. The modal stays centered, so both
    /// of its sides move and it can't be dragged off the window.
    fn dragged_to(self, resize: EventModalResize, pointer: Point<Pixels>, window: Size<Pixels>) -> Self {
        let span = |at: Pixels, whole: Pixels, least: f32, most: f32| {
            let whole = f32::from(whole);
            // In this order, because a window smaller than the minimum still has to contain it.
            px((2. * (f32::from(at) - whole / 2.).abs()).max(least).min(whole * most))
        };
        Self {
            width: if resize.width { span(pointer.x, window.width, MODAL_MIN_WIDTH, MODAL_MAX_WIDTH) } else { self.width },
            height: if resize.height { Some(span(pointer.y, window.height, MODAL_MIN_HEIGHT, MODAL_MAX_HEIGHT)) } else { self.height },
        }
    }
}

/// A drag on one of the event modal's edges or corners: which axes it changes, and the cursor to
/// hold while it runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EventModalResize {
    pub width: bool,
    pub height: bool,
    pub cursor: CursorStyle,
}

/// Empty time being dragged out in the day or week grid, to become a new event. Positions are
/// from the top of the day, so scrolling during the drag doesn't move the anchor.
#[derive(Clone, Copy, Debug)]
pub struct CalRangeDrag {
    pub day: i64,
    pub anchor_y: f32,
    pub y: f32,
}

impl CalRangeDrag {
    /// Whether the pointer went far enough to be a drag rather than a click.
    pub fn moved(&self) -> bool {
        (self.y - self.anchor_y).abs() >= 4.
    }

    /// Minutes into the day of the time covered, out to the 15-minute marks around it.
    fn minutes(&self) -> (i32, i32) {
        let minutes = |y: f32| (y / HOUR_PX * 60.).clamp(0., 24. * 60.);
        let (a, b) = (minutes(self.anchor_y), minutes(self.y));
        let start = ((a.min(b) / 15.).floor() as i32 * 15).min(24 * 60 - 15);
        let end = ((a.max(b) / 15.).ceil() as i32 * 15).max(start + 15).min(24 * 60);
        (start, end)
    }

    pub fn times(&self) -> (i64, i64) {
        let (start, end) = self.minutes();
        (tz::at_minutes(self.day, start), tz::at_minutes(self.day, end))
    }
}

fn clock_text(ts: i64) -> String {
    tz::format_clock(ts)
}

pub(super) fn hex_to_hsla(hex: &str) -> Option<Hsla> {
    let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()?;
    Some(Rgba::from(gpui_kit::rgb(v)).into())
}

impl MailWindow {
    // ------------------------------------------------------------------ state

    pub(crate) fn cal_range(&self) -> (i64, i64) {
        match self.cal_view {
            CalView::Day => (self.cal_anchor, tz::add_days(self.cal_anchor, 1)),
            CalView::Week => {
                let start = tz::week_start(self.cal_anchor, self.prefs.week_starts_monday);
                (start, tz::add_days(start, 7))
            }
            CalView::Month => {
                let start = tz::week_start(tz::month_start(self.cal_anchor), self.prefs.week_starts_monday);
                (start, tz::add_days(start, 42))
            }
            CalView::Agenda => (self.cal_anchor, tz::add_days(self.cal_anchor, AGENDA_DAYS)),
        }
    }

    pub(crate) fn cal_target_accounts(&self) -> Vec<Account> {
        self.sidebar_accounts()
            .into_iter()
            .filter(|a| self.cal_enabled_accounts.contains(&a.id))
            .collect()
    }

    pub(crate) fn cal_filter_includes(&self, account_id: &AccountId) -> bool {
        self.cal_enabled_accounts.contains(account_id)
    }

    pub(crate) fn account_calendar_colors(&self) -> HashMap<AccountId, String> {
        let ordered = self.sidebar_accounts();
        resolve_account_calendar_colors(&ordered, &self.account_prefs)
    }

    pub(crate) fn account_calendar_color(&self, account_id: &AccountId, p: &crate::theme::Palette) -> Hsla {
        self.account_calendar_colors()
            .get(account_id)
            .and_then(|hex| hex_to_hsla(hex))
            .unwrap_or(p.accent)
    }

    pub(crate) fn subscription_calendar_colors(&self) -> HashMap<CalendarSubscriptionId, String> {
        let account_colors = self.account_calendar_colors();
        resolve_subscription_calendar_colors(&self.cal_subscriptions, &account_colors)
    }

    pub(crate) fn event_calendar_color(&self, e: &Event, p: &crate::theme::Palette) -> Hsla {
        if let Some(sub_id) = CalendarSubscription::subscription_id_from_calendar(&e.calendar_id) {
            return self
                .subscription_calendar_colors()
                .get(&sub_id)
                .and_then(|hex| hex_to_hsla(hex))
                .unwrap_or(p.accent);
        }
        self.account_calendar_color(&e.account_id, p)
    }

    pub(crate) fn set_account_calendar_color(
        &mut self,
        account_id: AccountId,
        color: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut prefs = self.account_prefs_for(&account_id);
        prefs.calendar_color = color.filter(|h| hex_to_hsla(h).is_some());
        self.save_account_prefs(&account_id, prefs, cx);
        self.cal_color_picker_open = None;
        cx.notify();
    }

    pub(crate) fn toggle_calendar_account(&mut self, account_id: AccountId, cx: &mut Context<Self>) {
        let acct_cals: Vec<Calendar> = self
            .calendars
            .iter()
            .filter(|c| c.account_id == account_id)
            .cloned()
            .collect();
        let currently_checked = self.cal_enabled_accounts.contains(&account_id)
            && (acct_cals.is_empty() || acct_cals.iter().any(|c| c.visible));

        if currently_checked {
            self.cal_enabled_accounts.remove(&account_id);
        } else {
            self.cal_enabled_accounts.insert(account_id.clone());
            // If all sub-calendars were previously unchecked, turn them back on so checking
            // the account immediately brings its events into view.
            if !acct_cals.is_empty() && acct_cals.iter().all(|c| !c.visible) {
                for c in &acct_cals {
                    let _ = toggle_calendar_visibility_in_store(&self.store, &c.account_id, &c.id, true);
                }
            }
        }
        save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
        self.cal_scope_prompt = None;
        self.cal_contact_card = None;
        self.reload_calendar();
        if self.module == Module::Calendar {
            self.ensure_caldav_range(cx);
        }
        cx.notify();
    }

    pub(crate) fn reload_calendar(&mut self) {
        self.refresh_invite_events(true);
        let all_accounts = self.sidebar_accounts();
        let enabled_accounts = self.cal_target_accounts();
        let (from, to) = self.cal_range();
        let loaded = load_calendar_view(
            &self.store,
            &all_accounts,
            &self.cal_enabled_accounts,
            from,
            to,
            &tz::cache_key(),
            self.prefs.show_declined_events,
        );
        self.calendars = loaded.calendars;
        self.cal_events = loaded.events;
        self.cal_subscriptions = loaded.subscriptions;
        self.cal_sub_needs_expansion = loaded.subscription_needs_expansion;
        self.cal_status = if enabled_accounts.iter().any(|a| self.caldav_syncing.contains_key(&a.id))
            || !self.cal_sub_syncing.is_empty()
        {
            SyncState::Syncing
        } else {
            loaded.status
        };
        self.caldav_connection = loaded.caldav_connection;
        self.caldav_cached = loaded.caldav_cached;
        self.caldav_last_sync = loaded.caldav_last_sync;
        self.caldav_changes = loaded.caldav_changes;
        self.caldav_uncached_accounts = loaded.caldav_uncached_accounts;
        self.caldav_previews = self
            .caldav_changes
            .iter()
            .filter_map(|change| {
                change.remote.as_ref().map(|remote| {
                    (change.id.clone(), overlook_provider::caldav::resource_preview(&remote.icalendar))
                })
            })
            .collect();
        if let Some(sel) = &self.cal_selected {
            let keep = self
                .store
                .event(sel)
                .ok()
                .flatten()
                .is_some_and(|e| {
                    if let Some(sub_id) = CalendarSubscription::subscription_id_from_calendar(&e.calendar_id) {
                        self.cal_subscriptions.iter().any(|s| s.id == sub_id && s.visible)
                    } else {
                        self.cal_enabled_accounts.contains(&e.account_id)
                    }
                });
            if !keep {
                self.cal_selected = None;
                self.cal_event_modal = None;
            }
        }
    }

    pub(crate) fn set_module(&mut self, module: Module, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_message_window() && self.in_main_window(cx, move |this, window, cx| this.set_module(module, window, cx)) {
            return;
        }
        if self.module == module {
            self.focus_current_module(window, cx);
            return;
        }
        if module != Module::Mail {
            // Calendar and Contacts belong to a mail account, not to offline folders.
            self.leave_offline(window, cx);
        }
        let old_module = self.module;
        self.module = module;
        if self.sidebar_collapsed.is_collapsed(old_module) != self.sidebar_collapsed.is_collapsed(module)
            || !self.sidebar_collapsed.is_collapsed(module)
        {
            self.reset_panes(cx);
        }
        self.toolbar_more_open = false;
        self.toolbar_editing = false;
        self.save_setting("last_module", &match module { Module::Calendar => "calendar", Module::Contacts => "contacts", Module::Mail => "mail" });
        match module {
            Module::Calendar => {
                self.reload_calendar();
                self.refresh_other_contacts(cx);
                self.ensure_caldav_range(cx);
                self.ensure_subscription_expansion(cx);
                self.cal_focus.focus(window, cx);
            }
            Module::Contacts => {
                self.reload_contacts();
                let input = self.contact_search.clone();
                input.update(cx, |s, cx| s.focus(window, cx));
            }
            Module::Mail => self.list_focus.focus(window, cx),
        }
        cx.notify();
    }

    pub(crate) fn focus_current_module(&self, window: &mut Window, cx: &mut Context<Self>) {
        // The add-account page and standalone message windows focus their own root handle.
        if !self.has_account() || self.adding_account.is_some() || self.is_message_window() {
            self.focus_handle.focus(window, cx);
            return;
        }
        match self.module {
            Module::Calendar => self.cal_focus.focus(window, cx),
            Module::Contacts => self.contact_search.update(cx, |s, cx| s.focus(window, cx)),
            Module::Mail => self.list_focus.focus(window, cx),
        }
    }

    pub(crate) fn set_cal_view(&mut self, view: CalView, cx: &mut Context<Self>) {
        self.cal_view = view;
        self.reload_calendar();
        self.ensure_caldav_range(cx);
        self.ensure_subscription_expansion(cx);
        cx.notify();
    }

    pub(crate) fn cal_step(&mut self, direction: i32, cx: &mut Context<Self>) {
        self.cal_anchor = match self.cal_view {
            CalView::Day => tz::add_days(self.cal_anchor, direction),
            CalView::Week => tz::add_days(self.cal_anchor, direction * 7),
            CalView::Month => tz::add_months(tz::month_start(self.cal_anchor), direction),
            CalView::Agenda => tz::add_days(self.cal_anchor, direction * AGENDA_DAYS),
        };
        self.reload_calendar();
        self.ensure_caldav_range(cx);
        self.ensure_subscription_expansion(cx);
        cx.notify();
    }

    pub(crate) fn cal_today(&mut self, cx: &mut Context<Self>) {
        self.cal_anchor = tz::day_start(now());
        self.reload_calendar();
        self.ensure_caldav_range(cx);
        self.ensure_subscription_expansion(cx);
        cx.notify();
    }

    pub(crate) fn toggle_calendar_visible(&mut self, account_id: AccountId, id: CalendarId, cx: &mut Context<Self>) {
        if self.cal_enabled_accounts.contains(&account_id) {
            if let Some(c) = self.calendars.iter().find(|c| c.account_id == account_id && c.id == id) {
                let next_visible = !c.visible;
                let _ = toggle_calendar_visibility_in_store(&self.store, &c.account_id, &id, next_visible);
                if !next_visible {
                    let any_other_visible = self
                        .calendars
                        .iter()
                        .any(|other| other.account_id == account_id && other.id != id && other.visible);
                    if !any_other_visible {
                        self.cal_enabled_accounts.remove(&account_id);
                        save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
                    }
                }
            }
        } else {
            // Account was unchecked so all of its calendars appeared unchecked: checking one
            // specific calendar enables the account with just that calendar selected.
            self.cal_enabled_accounts.insert(account_id.clone());
            save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
            let acct_cals: Vec<CalendarId> = self
                .calendars
                .iter()
                .filter(|c| c.account_id == account_id)
                .map(|c| c.id.clone())
                .collect();
            for cal_id in acct_cals {
                let _ = toggle_calendar_visibility_in_store(
                    &self.store,
                    &account_id,
                    &cal_id,
                    cal_id == id,
                );
            }
        }
        self.reload_calendar();
        if self.module == Module::Calendar {
            self.ensure_caldav_range(cx);
        }
        cx.notify();
    }

    fn selected_event(&self) -> Option<&Event> {
        let id = self.cal_selected.as_ref()?;
        self.cal_events.iter().find(|e| &e.id == id)
    }

    /// A click on an event selects it, and a second click on the same event opens its details
    /// in a modal. Opening the side panel narrows the grid, which would move the event out from
    /// under that second click, so a panel that isn't already open waits to see if one comes.
    fn click_event(&mut self, id: EventId, click: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let second_click = is_double_click(click) && self.cal_selected.as_ref() == Some(&id);
        let panel_open = self.new_event.is_some() || (self.selected_event().is_some() && self.cal_panel_wait.is_none() && self.event_in_modal().is_none());
        if second_click || self.cal_selected.as_ref() != Some(&id) {
            self.reset_detail_scroll();
        }
        self.new_event = None;
        self.cal_selected = Some(id.clone());
        if second_click {
            self.cal_panel_wait = None;
            self.cal_event_modal = Some(id);
            self.cal_modal_resize = None;
            self.cal_modal_focus.focus(window, cx);
        } else {
            self.cal_event_modal = None;
            if !panel_open {
                self.cal_panel_wait = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(PANEL_WAIT).await;
                    this.update(cx, |this, cx| {
                        this.cal_panel_wait = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
        cx.notify();
    }

    /// Another event's details start at their top.
    pub(super) fn reset_detail_scroll(&self) {
        self.cal_detail_scroll.set_offset(point(px(0.), px(0.)));
    }

    /// The event whose details are showing in a modal.
    pub(super) fn event_in_modal(&self) -> Option<&Event> {
        let open = self.module == Module::Calendar && self.new_event.is_none() && self.cal_event_modal.is_some() && self.cal_event_modal == self.cal_selected;
        if open { self.selected_event() } else { None }
    }

    /// Closes the modal for one of the event's actions, which keeps the event selected.
    fn leave_event_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cal_event_modal.take().is_some() {
            self.cal_focus.focus(window, cx);
        }
    }

    /// Closes the event's details, wherever they are showing.
    pub(crate) fn close_event_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_event_modal(window, cx);
        self.cal_selected = None;
        self.cal_contact_card = None;
        self.cal_desc_cache.borrow_mut().take();
        cx.notify();
    }

    fn calendar_of(&self, event: &Event) -> Option<&Calendar> {
        self.calendars
            .iter()
            .find(|c| c.account_id == event.account_id && c.id == event.calendar_id)
            .or_else(|| self.calendars.iter().find(|c| c.id == event.calendar_id))
    }

    pub(super) fn can_edit_calendar_event(&self, event: &Event) -> bool {
        let owner_email = self.account_email(&event.account_id);
        can_edit_event_for_account(event, self.calendar_of(event), &owner_email)
    }

    /// Switches to the calendar, moves to the event's day, and selects it.
    pub(crate) fn show_event_in_calendar(&mut self, id: EventId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(event) = self.store.event(&id).ok().flatten() else { return };
        if let Some(sub_id) = CalendarSubscription::subscription_id_from_calendar(&event.calendar_id) {
            let _ = self.store.set_calendar_subscription_visible(&sub_id, true);
        } else if !self.cal_enabled_accounts.contains(&event.account_id) {
            self.cal_enabled_accounts.insert(event.account_id.clone());
            save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
        }
        self.set_module(Module::Calendar, window, cx);
        self.cal_anchor = tz::day_start(event.start);
        if self.cal_view == CalView::Agenda {
            self.cal_view = CalView::Week;
        }
        self.new_event = None;
        self.reload_calendar();
        self.ensure_caldav_range(cx);
        self.ensure_subscription_expansion(cx);
        self.cal_event_modal = None;
        self.reset_detail_scroll();
        self.cal_selected = Some(id);
        cx.notify();
    }

    pub(crate) fn start_edit_event(&mut self, id: EventId, window: &mut Window, cx: &mut Context<Self>) {
        self.start_edit_event_scoped(id, RecurrenceScope::This, window, cx);
    }

    /// Edit or delete on a repeating event asks for the scope first.
    pub(crate) fn request_edit_event(&mut self, id: EventId, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.event(&id).ok().flatten().is_some_and(|e| !self.can_edit_calendar_event(&e)) { return; }
        self.leave_event_modal(window, cx);
        match self.store.event(&id).ok().flatten() {
            Some(e) if e.is_recurring_instance() => {
                self.cal_scope_prompt = Some(ScopePrompt { event_id: id, action: ScopeAction::Edit });
                cx.notify();
            }
            _ => self.start_edit_event(id, window, cx),
        }
    }

    pub(crate) fn request_delete_event(&mut self, id: EventId, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.event(&id).ok().flatten().is_some_and(|e| !self.can_edit_calendar_event(&e)) { return; }
        self.leave_event_modal(window, cx);
        match self.store.event(&id).ok().flatten() {
            Some(e) if e.is_recurring_instance() => {
                self.cal_scope_prompt = Some(ScopePrompt { event_id: id, action: ScopeAction::Delete });
                cx.notify();
            }
            _ => self.confirm_delete_event(id, RecurrenceScope::This, window, cx),
        }
    }

    /// Deletes an event, first asking if that will tell guests: their cancellation can't be
    /// taken back, and a deleted event has no Undo.
    fn confirm_delete_event(&mut self, id: EventId, scope: RecurrenceScope, window: &mut Window, cx: &mut Context<Self>) {
        let Some(event) = self.store.event(&id).ok().flatten() else { return };
        let guests = event.attendees.iter().filter(|a| !a.is_self).count();
        if guests == 0 {
            return self.delete_event_scoped(id, scope, window, cx);
        }
        let (message, detail) = delete_question(&event.display_title(), scope, guests);
        let answer = window.prompt(PromptLevel::Warning, &message, Some(&detail), &["Delete", "Cancel"], cx);
        let account = event.account_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // The prompt was open a while: only delete if the event's owning account is still in view.
                if this.cal_filter_includes(&account)
                    && this.store.event(&id).ok().flatten().is_some_and(|e| e.account_id == account)
                {
                    this.delete_event_scoped(id, scope, window, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn answer_scope_prompt(&mut self, scope: RecurrenceScope, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.cal_scope_prompt.take() else { return };
        match prompt.action {
            ScopeAction::Edit => self.start_edit_event_scoped(prompt.event_id, scope, window, cx),
            ScopeAction::Delete => self.confirm_delete_event(prompt.event_id, scope, window, cx),
        }
    }

    pub(crate) fn start_edit_event_scoped(&mut self, id: EventId, scope: RecurrenceScope, window: &mut Window, cx: &mut Context<Self>) {
        let Some(event) = self.store.event(&id).ok().flatten() else { return };
        if !self.can_edit_calendar_event(&event) { return; }
        let form = Self::form_from_event(&event, guest_text(&event.attendees), window, cx);
        let add_meet = event.conference_url.is_some() || event.wants_conference;
        self.new_event = Some(NewEvent { add_meet, editing: Some(id), original: Some(event), scope, ..form });
        cx.notify();
    }

    /// Opens the event form filled in from `id`. Nothing is created, and no guest hears of it,
    /// until Save. Only your own events bring their guests and Meet link: a copy of an invitation
    /// should not invite everyone on it.
    pub(crate) fn duplicate_event(&mut self, id: EventId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(event) = self.store.event(&id).ok().flatten() else { return };
        if !self.calendars.iter().any(|c| c.can_edit) {
            crate::ui::toast(window, cx, crate::notify::Level::Warning, "No calendar you can write to is connected yet.");
            return;
        }
        let own = self.can_edit_calendar_event(&event);
        let calendar = match self.calendar_of(&event).filter(|c| c.can_edit) {
            Some(c) => Some(c.id.clone()),
            None => default_destination_calendar(
                &event.account_id,
                &self.calendars,
                &self.account_prefs,
            )
            .or_else(|| {
                default_destination_calendar(
                    &self.account.id,
                    &self.calendars,
                    &self.account_prefs,
                )
            })
            .map(|c| c.id.clone()),
        };
        let form = Self::form_from_event(&event, if own { guest_text(&event.attendees) } else { String::new() }, window, cx);
        let add_meet = own && (event.conference_url.is_some() || event.wants_conference);
        self.leave_event_modal(window, cx);
        self.cal_selected = None;
        self.cal_scope_prompt = None;
        self.new_event = Some(NewEvent { add_meet, calendar, duplicate_of: Some(event), ..form });
        cx.notify();
    }

    fn subscribe_availability_invalidation(
        inputs: [&Entity<InputState>; 5],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        inputs
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        if let Some(f) = this.new_event.as_mut() {
                            f.availability_request_id = f.availability_request_id.wrapping_add(1);
                            if f.checking || !f.availability.is_empty() {
                                f.checking = false;
                                f.availability.clear();
                                cx.notify();
                            }
                        }
                    }
                })
            })
            .collect()
    }

    /// The event form with `event`'s fields in it, its title focused.
    fn form_from_event(event: &Event, guests: String, window: &mut Window, cx: &mut Context<Self>) -> NewEvent {
        let guests = cx.new(|cx| InputState::new(window, cx).placeholder("Guests, comma separated").default_value(guests));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Add a title").default_value(event.summary.clone()));
        let date = cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD").default_value(tz::local_date(event.start).to_string()));
        let end_date = cx.new(|cx| InputState::new(window,cx).placeholder("YYYY-MM-DD").default_value(tz::local_date(if event.all_day {tz::add_days(event.end,-1)} else {event.end}).to_string()));
        let start = cx.new(|cx| InputState::new(window, cx).placeholder("9:00 AM").default_value(clock_text(event.start)));
        let end = cx.new(|cx| InputState::new(window, cx).placeholder("10:00 AM").default_value(clock_text(if event.all_day { event.start + 3_600_000 } else { event.end })));
        let location = cx.new(|cx| InputState::new(window, cx).placeholder("Add a location").default_value(event.location.clone().unwrap_or_default()));
        let description = cx.new(|cx| TextareaState::new(window, cx).placeholder("Add a description").default_value(event.description.clone().unwrap_or_default()));
        let availability_subs = Self::subscribe_availability_invalidation([&guests, &date, &end_date, &start, &end], window, cx);
        title.update(cx, |s, cx| s.focus(window, cx));
        NewEvent { time_zone: tz::current_zone(), title, date, end_date, start, end, location, description, guests, add_meet: false, availability: Vec::new(), checking: false, availability_request_id: 0, calendar: Some(event.calendar_id.clone()), all_day: event.all_day, error: None, editing: None, original: None, scope: RecurrenceScope::This, duplicate_of: None, dragged: None, _title_enter: None, _availability_subs: availability_subs }
    }

    /// The right-click menu of an event anywhere in the calendar. Edit and Delete ask the same
    /// questions as the toolbar, and need the event open: that is where a repeating event asks
    /// which occurrences are meant.
    fn event_menu(&self, e: &Event, cx: &mut Context<Self>) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let me = cx.entity().downgrade();
        let id = e.id.clone();
        let can_edit = self.can_edit_calendar_event(e);
        move |menu, _window, _cx| {
            let (t, event) = (me.clone(), id.clone());
            let menu = menu.item(PopupMenuItem::new("Edit…").disabled(!can_edit).on_click(move |_, window, cx| {
                t.update(cx, |this, cx| {
                    this.new_event = None;
                    this.cal_selected = Some(event.clone());
                    this.request_edit_event(event.clone(), window, cx);
                })
                .ok();
            }));
            let (t, event) = (me.clone(), id.clone());
            let menu = menu.item(PopupMenuItem::new("Duplicate…").on_click(move |_, window, cx| {
                t.update(cx, |this, cx| this.duplicate_event(event.clone(), window, cx)).ok();
            }));
            let (t, event) = (me.clone(), id.clone());
            menu.separator().item(PopupMenuItem::new("Delete").disabled(!can_edit).on_click(move |_, window, cx| {
                t.update(cx, |this, cx| {
                    this.new_event = None;
                    this.cal_selected = Some(event.clone());
                    this.request_delete_event(event.clone(), window, cx);
                })
                .ok();
            }))
        }
    }

    /// Asks the provider whether each guest is free at the time in the form.
    /// Tags each request with a monotonic `availability_request_id` and form identity so stale
    /// responses after editing guests/times/calendar or switching accounts are discarded.
    pub(crate) fn check_availability(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.new_event.as_ref() else { return };
        let form_id = form.guests.entity_id();
        let emails: Vec<String> = Address::parse_list(&form.guests.read(cx).value()).into_iter().map(|a| a.email).collect();
        let Some((start, end)) = self.form_times(form, cx) else {
            if let Some(f) = self.new_event.as_mut() {
                f.error = Some("Enter the date and times first.".into());
            }
            cx.notify();
            return;
        };
        let target_account_id = form
            .calendar
            .as_ref()
            .and_then(|id| self.calendars.iter().find(|c| &c.id == id))
            .map(|c| c.account_id.clone())
            .or_else(|| form.original.as_ref().map(|e| e.account_id.clone()))
            .unwrap_or_else(|| self.account.id.clone());
        let Some(account) = self.known_account(&target_account_id) else { return };
        let Some(provider) = self.providers.get(&target_account_id).and_then(|p| p.calendar.clone()) else { return };
        if emails.is_empty() {
            return;
        }
        let req_id = if let Some(f) = self.new_event.as_mut() {
            f.availability_request_id = f.availability_request_id.wrapping_add(1);
            f.checking = true;
            f.error = None;
            f.availability_request_id
        } else {
            return;
        };
        cx.notify();
        let account_id = account.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = super::spawn_blocking_async(async move { provider.free_busy(&account, &emails, start, end).await })
                .await
                .unwrap_or_else(|| Err(overlook_provider::ProviderError::Temporary("availability check cancelled".into())));
            let _ = this.update(cx, |this, cx| {
                if this.known_account(&account_id).is_none() {
                    return;
                }
                if let Some(f) = this
                    .new_event
                    .as_mut()
                    .filter(|f| f.guests.entity_id() == form_id && f.availability_request_id == req_id)
                {
                    f.checking = false;
                    match result {
                        Ok(list) => f.availability = list,
                        Err(e) => f.error = Some(format!("Couldn’t check availability: {e}")),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Start and end from the form's date and clock fields.
    fn form_times(&self, form: &NewEvent, cx: &App) -> Option<(i64, i64)> {
        let date = tz::parse_date(form.date.read(cx).value().trim())?;
        let end_date = tz::parse_date(form.end_date.read(cx).value().trim())?;
        if form.all_day {
            let s = tz::date_start(date);
            let end = tz::add_days(tz::date_start(end_date),1);
            return (end>s).then_some((s,end));
        }
        let st = tz::parse_clock(form.start.read(cx).value().trim())?;
        let et = tz::parse_clock(form.end.read(cx).value().trim())?;
        let (Some(s), Some(e)) = (tz::local_datetime_in(date, st, &form.time_zone), tz::local_datetime_in(end_date, et, &form.time_zone)) else { return None };
        (e > s).then_some((s, e))
    }

    pub(crate) fn respond_to_event(&mut self, id: EventId, response: ResponseStatus, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut event) = self.store.event(&id).ok().flatten() else { return };
        if event.id.0.starts_with("caldav:") { return; }
        let Some(acct) = self.known_account(&event.account_id) else { return };
        match respond_to_event_in_store(&self.store, &mut event, &acct, response) {
            Ok(owner_account) => {
                self.reload_calendar();
                self.refresh_invite_events(true);
                cx.notify();
                if self.connected(&owner_account) {
                    self.sync_account(owner_account, window, cx);
                }
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save your response: {e}")),
        }
    }

    pub(crate) fn delete_event_scoped(&mut self, id: EventId, scope: RecurrenceScope, window: &mut Window, cx: &mut Context<Self>) {
        let Some(event) = self.store.event(&id).ok().flatten() else { return };
        if event.calendar_id.0.starts_with("caldav:") {
            match self.save_caldav_edit(Some(event),None,scope,cx) {
                Ok(_) => { self.cal_selected=None; crate::ui::toast(window,cx,crate::notify::Level::Info,"Deletion saved on this device. It will sync when connected."); },
                Err(e) => crate::ui::toast(window,cx,crate::notify::Level::Error,e),
            }
            cx.notify(); return;
        }
        match delete_event_in_store(&self.store, &event, scope) {
            Ok(owner_account) => {
                self.cal_selected = None;
                self.reload_calendar();
                cx.notify();
                let what = match scope {
                    RecurrenceScope::This => format!("Deleted “{}”.", event.display_title()),
                    RecurrenceScope::Following => format!("Deleted “{}” and the following occurrences.", event.display_title()),
                    RecurrenceScope::All => format!("Deleted every occurrence of “{}”.", event.display_title()),
                };
                crate::ui::toast(window, cx, crate::notify::Level::Info, what);
                if self.connected(&owner_account) {
                    self.sync_account(owner_account, window, cx);
                }
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t delete the event: {e}")),
        }
    }

    pub(crate) fn start_new_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editable: Vec<&Calendar> = self.calendars.iter().filter(|c| c.can_edit).collect();
        if editable.is_empty() {
            crate::ui::toast(window, cx, crate::notify::Level::Warning, "No calendar you can write to is connected yet.");
            return;
        }
        let calendar = default_destination_calendar(
            &self.account.id,
            &self.calendars,
            &self.account_prefs,
        )
        .map(|c| c.id.clone());
        let day = if self.cal_view == CalView::Week { tz::day_start(now()).max(self.cal_range().0).min(tz::add_days(self.cal_range().1, -1)) } else { self.cal_anchor };
        let date_text = tz::local_date(day).to_string();
        let next_hour = {
            let z = tz::zoned(now());
            let h = (z.hour() as i32 + 1).min(23);
            format!("{}:00 {}", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" })
        };
        let end_hour = {
            let z = tz::zoned(now());
            let start_minutes = ((z.hour() as i32 + 1).min(23)) * 60;
            let end_minutes = (start_minutes + self.prefs.default_event_minutes as i32).min(23 * 60 + 59);
            let (h, m) = (end_minutes / 60, end_minutes % 60);
            format!("{}:{:02} {}", if h % 12 == 0 { 12 } else { h % 12 }, m, if h < 12 { "AM" } else { "PM" })
        };
        let form = Self::empty_form(date_text.clone(), date_text, next_hour, end_hour, calendar, window, cx);
        self.cal_selected = None;
        self.cal_scope_prompt = None;
        self.new_event = Some(form);
        cx.notify();
    }

    /// Opens the new-event modal for the time dragged out in the grid.
    fn start_dragged_event(&mut self, start: i64, end: i64, window: &mut Window, cx: &mut Context<Self>) {
        let calendar = default_destination_calendar(
            &self.account.id,
            &self.calendars,
            &self.account_prefs,
        )
        .map(|c| c.id.clone());
        let form = Self::empty_form(tz::local_date(start).to_string(), tz::local_date(end).to_string(), clock_text(start), clock_text(end), calendar, window, cx);
        let enter = cx.subscribe_in(&form.title, window, |this, _state, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_new_event(window, cx);
            }
        });
        self.cal_selected = None;
        self.cal_scope_prompt = None;
        self.new_event = Some(NewEvent { dragged: Some((start, end)), _title_enter: Some(enter), ..form });
        cx.notify();
    }

    /// The event form with only the date and times filled in, its title focused.
    fn empty_form(date: String, end_date: String, start: String, end: String, calendar: Option<CalendarId>, window: &mut Window, cx: &mut Context<Self>) -> NewEvent {
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Add a title"));
        let date = cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD").default_value(date));
        let end_date = cx.new(|cx| InputState::new(window,cx).placeholder("YYYY-MM-DD").default_value(end_date));
        let start = cx.new(|cx| InputState::new(window, cx).placeholder("9:00 AM").default_value(start));
        let end = cx.new(|cx| InputState::new(window, cx).placeholder("10:00 AM").default_value(end));
        let location = cx.new(|cx| InputState::new(window, cx).placeholder("Add a location"));
        let description = cx.new(|cx| TextareaState::new(window, cx).placeholder("Add a description"));
        let guests = cx.new(|cx| InputState::new(window, cx).placeholder("Guests, comma separated"));
        let availability_subs = Self::subscribe_availability_invalidation([&guests, &date, &end_date, &start, &end], window, cx);
        title.update(cx, |s, cx| s.focus(window, cx));
        NewEvent { time_zone: tz::current_zone(), title, date, end_date, start, end, location, description, guests, add_meet: false, availability: Vec::new(), checking: false, availability_request_id: 0, calendar, all_day: false, error: None, editing: None, original: None, scope: RecurrenceScope::This, duplicate_of: None, dragged: None, _title_enter: None, _availability_subs: availability_subs }
    }

    /// A window position as a distance from the top of the day in the time grid.
    fn grid_y(&self, position: Point<Pixels>) -> f32 {
        f32::from(position.y - self.cal_scroll.bounds().top() - self.cal_scroll.offset().y)
    }

    pub(crate) fn cancel_new_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_event = None;
        self.cal_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn save_new_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.new_event.as_ref() else { return };
        let title = form.title.read(cx).value().trim().to_owned();
        let date_text = form.date.read(cx).value().trim().to_owned();
        let end_date_text = form.end_date.read(cx).value().trim().to_owned();
        let start_text = form.start.read(cx).value().trim().to_owned();
        let end_text = form.end.read(cx).value().trim().to_owned();
        let location = form.location.read(cx).value().trim().to_owned();
        let description = form.description.read(cx).value().trim().to_owned();
        let guest_addresses = Address::parse_list(&form.guests.read(cx).value());
        let add_meet = form.add_meet;
        let scope = form.scope;
        let all_day = form.all_day;
        let editing = form.editing.clone();
        let original = form.original.clone();
        let reminders = form.duplicate_of.as_ref().and_then(|e| e.reminders.clone());
        let time_zone = form.time_zone.clone();
        let calendar = form.calendar.clone().and_then(|id| self.calendars.iter().find(|c| c.id == id).cloned());
        let fail = |msg: &str, this: &mut Self, cx: &mut Context<Self>| {
            if let Some(f) = this.new_event.as_mut() {
                f.error = Some(msg.to_owned());
            }
            cx.notify();
        };
        let Some(calendar) = calendar else { return fail("Choose a calendar.", self, cx) };
        if !calendar.can_edit { return fail("This calendar is available for viewing only.", self, cx); }
        let Some(date) = tz::parse_date(&date_text) else { return fail("Enter the date as YYYY-MM-DD.", self, cx) };
        let Some(end_date) = tz::parse_date(&end_date_text) else {return fail("Enter the end date as YYYY-MM-DD.",self,cx)};
        let (start, end) = if all_day {
            let s = tz::date_start(date);
            let end = tz::add_days(tz::date_start(end_date),1);
            if end<=s {return fail("The end date must not precede the start date.",self,cx);}
            (s,end)
        } else {
            let Some(st) = tz::parse_clock(&start_text) else { return fail("Enter a start time like 9:30 AM.", self, cx) };
            let Some(et) = tz::parse_clock(&end_text) else { return fail("Enter an end time like 10:00 AM.", self, cx) };
            let Some(s) = tz::local_datetime_in(date, st, &time_zone) else { return fail("Choose a valid start time in the event’s time zone.", self, cx) };
            let Some(e) = tz::local_datetime_in(end_date, et, &time_zone) else { return fail("Choose a valid end time in the event’s time zone.", self, cx) };
            if e <= s {
                return fail("The end time must be after the start time.", self, cx);
            }
            (s, e)
        };
        if let Some(existing_id) = editing {
            let Some(mut existing) = original.clone().or_else(||self.store.event(&existing_id).ok().flatten()) else { return fail("This event no longer exists.", self, cx) };
            let owner_account = existing.account_id.clone();
            let owner_address = self.owner_for(&owner_account);
            existing.summary = if title.is_empty() { "(No title)".into() } else { title };
            existing.location = if location.is_empty() { None } else { Some(location) };
            existing.description = if description.is_empty() { None } else { Some(description) };
            existing.start = start;
            existing.end = end;
            existing.all_day = all_day;
            if !existing.calendar_id.0.starts_with("caldav:") {
                existing.attendees = merge_guests(&existing.attendees, &guest_addresses, &owner_address);
                existing.wants_conference = add_meet;
            }
            existing.updated = now();
            if existing.calendar_id.0.starts_with("caldav:") {
                match self.save_caldav_edit(original,Some(existing),scope,cx) {
                    Ok(id)=>{self.new_event=None;self.cal_anchor=tz::day_start(start);self.reload_calendar();self.cal_selected=Some(id);self.cal_focus.focus(window,cx);cx.notify();crate::ui::toast(window,cx,crate::notify::Level::Info,"Saved on this device. Changes will sync when connected.");},
                    Err(e)=>fail(&e,self,cx),
                }
                return;
            }
            match save_event_edit_in_store(&self.store, &existing, scope) {
                Ok(owner_account) => {
                    self.new_event = None;
                    self.cal_anchor = tz::day_start(start);
                    self.reload_calendar();
                    self.cal_selected = Some(existing_id);
                    self.cal_focus.focus(window, cx);
                    cx.notify();
                    crate::ui::toast(window, cx, crate::notify::Level::Info, "Saved on this device. Syncing to your calendar…");
                    if self.connected(&owner_account) {
                        self.sync_account(owner_account, window, cx);
                    }
                }
                Err(e) => fail(&format!("Couldn’t save the event: {e}"), self, cx),
            }
            return;
        }
        // The form hides guests and Meet for these calendars, so a copy must not bring them.
        let caldav = calendar.id.0.starts_with("caldav:");
        let target_account = calendar.account_id.clone();
        let owner_address = self.owner_for(&target_account);
        let pid = new_provider_event_id();
        let mut event = Event {
            id: EventId(format!("{}:{pid}", calendar.id.0)),
            account_id: target_account.clone(),
            calendar_id: calendar.id.clone(),
            provider_id: Some(ProviderId(pid)),
            ical_uid: None,
            summary: if title.is_empty() { "(No title)".into() } else { title },
            description: if description.is_empty() { None } else { Some(description) },
            location: if location.is_empty() { None } else { Some(location) },
            start,
            end,
            all_day,
            status: EventStatus::Confirmed,
            organizer: Some(owner_address.clone()),
            attendees: if caldav { Vec::new() } else { merge_guests(&[], &guest_addresses, &owner_address) },
            html_link: None,
            conference_url: None,
            recurring_event_id: None,
            updated: now(),
            event_type: None,
            color: None,
            reminders,
            original_start: None,
            wants_conference: add_meet && !caldav,
            pending: true,
        };
        if caldav {
            match self.save_caldav_edit(None,Some(event),scope,cx) {
                Ok(id)=>{
                    if !self.cal_enabled_accounts.contains(&target_account) {
                        self.cal_enabled_accounts.insert(target_account.clone());
                        save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
                    }
                    if !calendar.visible {
                        let _ = toggle_calendar_visibility_in_store(&self.store, &target_account, &calendar.id, true);
                    }
                    self.new_event=None;self.cal_anchor=tz::day_start(start);self.reload_calendar();self.cal_selected=Some(id);self.cal_focus.focus(window,cx);cx.notify();crate::ui::toast(window,cx,crate::notify::Level::Info,"Saved on this device. Changes will sync when connected.");
                },
                Err(e)=>fail(&e,self,cx),
            }
            return;
        }
        match create_event_in_store(&self.store, &calendar, &owner_address, &mut event) {
            Ok(target_account) => {
                if !self.cal_enabled_accounts.contains(&target_account) {
                    self.cal_enabled_accounts.insert(target_account.clone());
                    save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
                }
                if !calendar.visible {
                    let _ = toggle_calendar_visibility_in_store(&self.store, &target_account, &calendar.id, true);
                }
                self.new_event = None;
                self.cal_anchor = tz::day_start(start);
                self.reload_calendar();
                self.cal_selected = Some(event.id.clone());
                self.cal_focus.focus(window, cx);
                cx.notify();
                crate::ui::toast(window, cx, crate::notify::Level::Info, "Saved on this device. Syncing to your calendar…");
                if self.connected(&target_account) {
                    self.sync_account(target_account, window, cx);
                }
            }
            Err(e) => fail(&format!("Couldn’t save the event: {e}"), self, cx),
        }
    }



    // --------------------------------------------------------------- sidebar

    fn render_calendar_color_picker(
        &self,
        target: CalendarColorTarget,
        current_hex: &str,
        has_custom: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *cx.palette();
        let this = cx.entity().downgrade();
        let target_key = match &target {
            CalendarColorTarget::Account(acct) => format!("acct-{}", acct.0),
            CalendarColorTarget::Subscription(sub) => format!("sub-{}", sub.0),
        };
        let mut swatch_rows = v_flex().gap(px(6.));
        for (row_idx, chunk) in ACCOUNT_CALENDAR_COLORS.chunks(5).enumerate() {
            let mut row = h_flex().items_center().gap(px(6.));
            for &(name, hex) in chunk {
                let swatch_color = hex_to_hsla(hex).unwrap_or(p.accent);
                let selected = current_hex.eq_ignore_ascii_case(hex);
                let target_click = target.clone();
                let hex_owned = hex.to_owned();
                let t = this.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!(
                            "cal-swatch-{target_key}-{row_idx}-{name}"
                        )))
                        .size(px(24.))
                        .rounded_full()
                        .bg(swatch_color)
                        .border_2()
                        .border_color(if selected { p.foreground } else { gpui_kit::transparent_black() })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|d| d.opacity(0.85))
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(name).build(window, cx)
                        })
                        .when(selected, |d| {
                            d.child(icon("check").size(px(12.)).text_color(gpui_kit::white()))
                        })
                        .on_click(move |_, _w, cx| {
                            let _ = t.update(cx, |this, cx| match &target_click {
                                CalendarColorTarget::Account(acct) => {
                                    this.set_account_calendar_color(acct.clone(), Some(hex_owned.clone()), cx);
                                }
                                CalendarColorTarget::Subscription(sub) => {
                                    this.set_subscription_color(sub.clone(), Some(hex_owned.clone()), cx);
                                }
                            });
                        }),
                );
            }
            swatch_rows = swatch_rows.child(row);
        }

        let reset_target = target;
        let reset_this = this;
        v_flex()
            .p(px(10.))
            .gap(px(8.))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(crate::ui::ui_px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("Calendar color"),
                    )
                    .when(has_custom, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("cal-color-reset-{target_key}")))
                                .ghost()
                                .xsmall()
                                .label("Reset")
                                .on_click(move |_, _w, cx| {
                                    let _ = reset_this.update(cx, |this, cx| match &reset_target {
                                        CalendarColorTarget::Account(acct) => {
                                            this.set_account_calendar_color(acct.clone(), None, cx);
                                        }
                                        CalendarColorTarget::Subscription(sub) => {
                                            this.set_subscription_color(sub.clone(), None, cx);
                                        }
                                    });
                                }),
                        )
                    }),
            )
            .child(swatch_rows)
            .into_any_element()
    }

    pub(crate) fn render_calendar_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.palette().navigation_palette();
        let m = SidebarMetrics::for_density(self.density);
        let (dot, text) = match &self.cal_status {
            SyncState::UpToDate => (p.success, "Up to date".to_owned()),
            SyncState::Syncing => (p.accent, "Syncing…".to_owned()),
            SyncState::Paused(_) => (p.accent, "Paused".to_owned()),
            SyncState::Offline => (p.muted, "Offline".to_owned()),
            SyncState::SignInRequired => (p.warning, "Sign-in required".to_owned()),
            SyncState::SyncFailed(r) => (p.warning, format!("Sync failed: {r}")),
        };

        let all_accounts = self.sidebar_accounts();
        let enabled_accounts = self.cal_target_accounts();
        let account_colors = self.account_calendar_colors();
        let sub_colors = self.subscription_calendar_colors();
        let this = cx.entity().downgrade();

        let render_cal_row = |c: &Calendar, acct_enabled: bool, acct_color: Hsla, cx: &mut Context<Self>| {
            let account_id = c.account_id.clone();
            let id = c.id.clone();
            let shown = acct_enabled && c.visible;
            m.row(SharedString::from(format!("cal-{}-{}", c.account_id.0, c.id)))
                .pl(px(26.))
                .text_color(if shown { p.foreground } else { p.muted })
                .hover(|d| d.bg(p.hover))
                .child(
                    h_flex()
                        .w(px(ROW_ICON_SIZE))
                        .flex_none()
                        .justify_center()
                        .child(
                            div()
                                .size(px(13.))
                                .rounded(px(3.5))
                                .border_2()
                                .border_color(if shown { acct_color } else { p.muted.opacity(0.55) })
                                .when(shown, |d| d.bg(acct_color))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(shown, |d| d.child(icon("check").size(px(9.)).text_color(gpui_kit::white()))),
                        ),
                )
                .child(div().flex_1().min_w_0().truncate().child(c.name.clone()))
                .on_click(cx.listener(move |this, _, _w, cx| this.toggle_calendar_visible(account_id.clone(), id.clone(), cx)))
        };

        let mut list = m.rows();
        for (idx, acct) in all_accounts.iter().enumerate() {
            let acct_cals: Vec<&Calendar> = self.calendars.iter().filter(|c| c.account_id == acct.id).collect();
            let acct_enabled = self.cal_enabled_accounts.contains(&acct.id);
            let acct_checked = acct_enabled && (acct_cals.is_empty() || acct_cals.iter().any(|c| c.visible));
            let acct_hex = account_colors
                .get(&acct.id)
                .cloned()
                .unwrap_or_else(|| ACCOUNT_CALENDAR_COLORS[0].1.to_owned());
            let acct_color = hex_to_hsla(&acct_hex).unwrap_or(p.accent);
            let has_custom = self
                .account_prefs
                .get(&acct.id)
                .and_then(|ap| ap.calendar_color.as_ref())
                .is_some();

            let toggle_id = acct.id.clone();
            let picker_target_open = CalendarColorTarget::Account(acct.id.clone());
            let picker_target_content = CalendarColorTarget::Account(acct.id.clone());
            let picker_hex = acct_hex.clone();
            let picker_this = this.clone();
            let picker_open = self.cal_color_picker_open.as_ref() == Some(&picker_target_open);
            let color_trigger = Button::new(SharedString::from(format!("cal-color-btn-{}", acct.id.0)))
                .ghost()
                .small()
                .w(px(22.))
                .h(px(22.))
                .p(px(0.))
                .tooltip("Customize calendar color")
                .accessibility_label("Customize calendar color")
                .child(
                    div()
                        .size(px(11.))
                        .rounded_full()
                        .bg(acct_color)
                        .border_1()
                        .border_color(p.divider),
                );

            let account_header = h_flex()
                .items_center()
                .gap(px(4.))
                .pr(px(4.))
                .when(idx > 0, |d| d.mt(px(8.)))
                .child(
                    m.row(SharedString::from(format!("cal-acct-{}", acct.id.0)))
                        .flex_1()
                        .min_w_0()
                        .pr(px(4.))
                        .text_color(if acct_checked { p.foreground } else { p.muted })
                        .hover(|d| d.bg(p.hover))
                        .child(
                            h_flex()
                                .w(px(ROW_ICON_SIZE))
                                .flex_none()
                                .justify_center()
                                .child(
                                    div()
                                        .size(px(14.))
                                        .rounded(px(4.))
                                        .border_2()
                                        .border_color(if acct_checked { acct_color } else { p.muted.opacity(0.6) })
                                        .when(acct_checked, |d| d.bg(acct_color))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(acct_checked, |d| {
                                            d.child(icon("check").size(px(10.)).text_color(gpui_kit::white()))
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(self.account_name(&acct.id)),
                        )
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.toggle_calendar_account(toggle_id.clone(), cx);
                        })),
                )
                .child(
                    Popover::new(SharedString::from(format!("cal-color-popover-{}", acct.id.0)))
                        .anchor(Anchor::TopLeft)
                        .open(picker_open)
                        .overlay_closable(true)
                        .on_open_change(cx.listener(move |this, open: &bool, _, cx| {
                            this.cal_color_picker_open = if *open {
                                Some(picker_target_open.clone())
                            } else if this.cal_color_picker_open.as_ref() == Some(&picker_target_open) {
                                None
                            } else {
                                this.cal_color_picker_open.clone()
                            };
                            cx.notify();
                        }))
                        .trigger(color_trigger)
                        .content(move |_, _window, cx| {
                            picker_this
                                .update(cx, |this, cx| {
                                    this.render_calendar_color_picker(
                                        picker_target_content.clone(),
                                        &picker_hex,
                                        has_custom,
                                        cx,
                                    )
                                })
                                .unwrap_or_else(|_| div().into_any_element())
                        }),
                );

            list = list.child(account_header);
            if acct_cals.is_empty() {
                list = list.child(
                    div()
                        .pl(px(34.))
                        .pr(px(10.))
                        .py(px(3.))
                        .text_size(crate::ui::ui_px(11.5))
                        .text_color(p.muted)
                        .child("No calendars"),
                );
            } else {
                for c in acct_cals {
                    list = list.child(render_cal_row(c, acct_enabled, acct_color, cx));
                }
            }
        }

        // Subscribed iCalendar (.ics / webcal://) calendars.
        let sub_heading = h_flex()
            .items_center()
            .mt(px(12.))
            .pl(px(18.))
            .pr(px(4.))
            .py(px(2.))
            .child(
                div()
                    .flex_1()
                    .text_size(crate::ui::ui_px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child("Subscribed"),
            )
            .child(
                Button::new("cal-sub-add")
                    .ghost()
                    .small()
                    .w(px(22.))
                    .h(px(22.))
                    .p(px(0.))
                    .icon(icon("plus").size(px(13.)).text_color(p.muted))
                    .tooltip("Add calendar from URL")
                    .accessibility_label("Add calendar from URL")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_add_subscription_modal(window, cx);
                    })),
            );
        list = list.child(sub_heading);

        if self.cal_subscriptions.is_empty() {
            list = list.child(
                m.row("cal-sub-empty")
                    .text_color(p.muted)
                    .hover(|d| d.bg(p.hover))
                    .child(
                        h_flex()
                            .w(px(ROW_ICON_SIZE))
                            .flex_none()
                            .justify_center()
                            .child(icon("plus").size(px(13.)).text_color(p.muted)),
                    )
                    .child(div().flex_1().min_w_0().truncate().child("Add calendar URL…"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_add_subscription_modal(window, cx);
                    })),
            );
        } else {
            for sub in &self.cal_subscriptions {
                let sub_id = sub.id.clone();
                let sub_hex = sub_colors
                    .get(&sub.id)
                    .cloned()
                    .unwrap_or_else(|| ACCOUNT_CALENDAR_COLORS[0].1.to_owned());
                let sub_color = hex_to_hsla(&sub_hex).unwrap_or(p.accent);
                let has_custom = sub.color.is_some();
                let syncing = self.cal_sub_syncing.contains(&sub.id);
                let err_msg = sub.last_error.clone();

                let picker_target_open = CalendarColorTarget::Subscription(sub.id.clone());
                let picker_target_content = CalendarColorTarget::Subscription(sub.id.clone());
                let picker_hex = sub_hex.clone();
                let picker_this = this.clone();
                let picker_open = self.cal_color_picker_open.as_ref() == Some(&picker_target_open);
                let color_trigger = Button::new(SharedString::from(format!("sub-color-btn-{}", sub.id)))
                    .ghost()
                    .small()
                    .w(px(22.))
                    .h(px(22.))
                    .p(px(0.))
                    .tooltip("Customize calendar color")
                    .accessibility_label("Customize calendar color")
                    .child(
                        div()
                            .size(px(11.))
                            .rounded_full()
                            .bg(sub_color)
                            .border_1()
                            .border_color(p.divider),
                    );

                let build_sub_menu = {
                    let me = this.clone();
                    let sub_id = sub.id.clone();
                    let sub_url = sub.url.clone();
                    move |menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>| {
                        let (t1, id1) = (me.clone(), sub_id.clone());
                        let (t2, id2) = (me.clone(), sub_id.clone());
                        let (t3, url3) = (me.clone(), sub_url.clone());
                        let (t4, id4) = (me.clone(), sub_id.clone());
                        menu.item(PopupMenuItem::new("Refresh now").on_click(move |_, _w, cx| {
                            t1.update(cx, |this, cx| this.sync_subscription(id1.clone(), true, cx)).ok();
                        }))
                        .item(PopupMenuItem::new("Edit…").on_click(move |_, window, cx| {
                            t2.update(cx, |this, cx| this.open_edit_subscription_modal(id2.clone(), window, cx)).ok();
                        }))
                        .item(PopupMenuItem::new("Copy URL").on_click(move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(url3.clone()));
                            t3.update(cx, |_, cx| {
                                crate::ui::toast(window, cx, crate::notify::Level::Info, "Calendar URL copied.");
                            }).ok();
                        }))
                        .separator()
                        .item(PopupMenuItem::new("Remove").on_click(move |_, window, cx| {
                            t4.update(cx, |this, cx| this.remove_subscription(id4.clone(), window, cx)).ok();
                        }))
                    }
                };

                let toggle_id = sub_id.clone();
                let row = h_flex()
                    .items_center()
                    .gap(px(2.))
                    .pr(px(4.))
                    .child(
                        m.row(SharedString::from(format!("cal-sub-{}", sub.id)))
                            .flex_1()
                            .min_w_0()
                            .pr(px(4.))
                            .text_color(if sub.visible { p.foreground } else { p.muted })
                            .hover(|d| d.bg(p.hover))
                            .child(
                                h_flex()
                                    .w(px(ROW_ICON_SIZE))
                                    .flex_none()
                                    .justify_center()
                                    .child(
                                        div()
                                            .size(px(13.))
                                            .rounded(px(3.5))
                                            .border_2()
                                            .border_color(if sub.visible { sub_color } else { p.muted.opacity(0.55) })
                                            .when(sub.visible, |d| d.bg(sub_color))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(sub.visible, |d| {
                                                d.child(icon("check").size(px(9.)).text_color(gpui_kit::white()))
                                            }),
                                    ),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(sub.name.clone()))
                            .when_some(err_msg, |d, err| {
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("sub-err-{}", sub.id)))
                                        .flex_none()
                                        .tooltip(move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(err.clone()).build(window, cx)
                                        })
                                        .child(icon("circle-alert").size(px(12.)).text_color(p.warning)),
                                )
                            })
                            .when(sub.last_error.is_none() && syncing, |d| {
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("sub-sync-{}", sub.id)))
                                        .flex_none()
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new("Refreshing…").build(window, cx)
                                        })
                                        .child(icon("refresh-cw").size(px(11.)).text_color(p.muted)),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.toggle_subscription_visible(toggle_id.clone(), cx);
                            }))
                            .context_menu(build_sub_menu.clone()),
                    )
                    .child(
                        Popover::new(SharedString::from(format!("sub-color-popover-{}", sub.id)))
                            .anchor(Anchor::TopLeft)
                            .open(picker_open)
                            .overlay_closable(true)
                            .on_open_change(cx.listener(move |this, open: &bool, _, cx| {
                                this.cal_color_picker_open = if *open {
                                    Some(picker_target_open.clone())
                                } else if this.cal_color_picker_open.as_ref() == Some(&picker_target_open) {
                                    None
                                } else {
                                    this.cal_color_picker_open.clone()
                                };
                                cx.notify();
                            }))
                            .trigger(color_trigger)
                            .content(move |_, _window, cx| {
                                picker_this
                                    .update(cx, |this, cx| {
                                        this.render_calendar_color_picker(
                                            picker_target_content.clone(),
                                            &picker_hex,
                                            has_custom,
                                            cx,
                                        )
                                    })
                                    .unwrap_or_else(|_| div().into_any_element())
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("sub-more-{}", sub.id)))
                            .ghost()
                            .small()
                            .w(px(20.))
                            .h(px(20.))
                            .p(px(0.))
                            .icon(icon("ellipsis").size(px(12.)).text_color(p.muted))
                            .tooltip("Calendar options")
                            .accessibility_label("Calendar options")
                            .dropdown_menu(build_sub_menu),
                    );
                list = list.child(row);
            }
        }

        let visible_subs = self.cal_subscriptions.iter().filter(|s| s.visible).count();
        let footer = if enabled_accounts.len() > 1 || (!enabled_accounts.is_empty() && visible_subs > 0) {
            let acct_count = enabled_accounts.len();
            let summary = match (acct_count, visible_subs) {
                (a, 0) => format!("{a} accounts · {text}"),
                (1, s) => format!("1 account · {s} subscribed · {text}"),
                (a, s) => format!("{a} accounts · {s} subscribed · {text}"),
            };
            m.footer()
                .child(
                    div()
                        .flex_none()
                        .size(px(30.))
                        .rounded_full()
                        .bg(p.chip)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("calendar-days").size(px(15.)).text_color(p.accent)),
                )
                .child(sidebar_owner_details(
                    "Calendars".to_owned(),
                    summary,
                    dot,
                    &p,
                ))
        } else if enabled_accounts.is_empty() && visible_subs > 0 {
            m.footer()
                .child(
                    div()
                        .flex_none()
                        .size(px(30.))
                        .rounded_full()
                        .bg(p.chip)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("calendar-days").size(px(15.)).text_color(p.accent)),
                )
                .child(sidebar_owner_details(
                    "Subscribed calendars".to_owned(),
                    format!("{visible_subs} {} · {text}", if visible_subs == 1 { "calendar" } else { "calendars" }),
                    dot,
                    &p,
                ))
        } else if let Some(acct) = enabled_accounts.first() {
            let owner = self.owner_for(&acct.id);
            m.footer()
                .child(owner_avatar(&owner, 30., &p))
                .child(sidebar_owner_details(owner.display_name(), format!("Calendar · {text}"), dot, &p))
        } else {
            let owner = self.owner();
            m.footer()
                .child(owner_avatar(&owner, 30., &p))
                .child(sidebar_owner_details(owner.display_name(), "No calendars selected".to_owned(), p.muted, &p))
        };

        m.pane(&p)
            .child(m.heading(&p).child("Calendars"))
            .child(v_flex().id("calendar-list").flex_1().min_h_0().child(list).overflow_y_scrollbar())
            .child(footer)
    }

    // ------------------------------------------------------------------ main

    pub(crate) fn render_calendar_main(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let (from, to) = self.cal_range();
        let title = match self.cal_view {
            CalView::Day => tz::zoned(self.cal_anchor).strftime("%A, %B %-d, %Y").to_string(),
            CalView::Week => tz::format_week_range(from),
            CalView::Month => tz::format_month_year(self.cal_anchor),
            CalView::Agenda => format!("{} – {}", tz::format_day(from), tz::format_day(tz::add_days(to, -1))),
        };
        let heading = h_flex().items_center().gap(px(12.)).min_h(px(52.)).px(px(20.))
            .border_b_1().border_color(p.divider)
            .child(div().flex_1().text_size(crate::ui::ui_px(18.)).font_weight(FontWeight::SEMIBOLD).child(title))
            .child(div().text_size(crate::ui::ui_px(11.)).text_color(p.muted).child(tz::zone_label(&self.time_zone)));

        let target_accounts = self.cal_target_accounts();
        let single_account = (target_accounts.len() == 1).then(|| target_accounts[0].clone());
        let banner = if let Some(acct) = single_account {
            let acct_id = acct.id.clone();
            match &self.cal_status {
                SyncState::SignInRequired if acct.provider == ProviderKind::Gmail => {
                    let email = acct.email.clone();
                    Some(
                        h_flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(16.))
                            .h(px(40.))
                            .bg(p.chip)
                            .border_b_1()
                            .border_color(p.divider)
                            .text_size(crate::ui::ui_px(13.))
                            .child(icon("key-round").size(px(16.)).text_color(p.warning))
                            .child(div().flex_1().child(crate::sync::CALENDAR_SIGNIN_WORDING))
                            .child(Button::new("cal-signin").small().label("Sign in again").on_click(cx.listener(move |this, _, window, cx| this.start_google_sign_in(Some(email.clone()), window, cx)))),
                    )
                }
                _ if matches!(acct.provider, ProviderKind::Imap | ProviderKind::Pop3)
                    && (self.caldav_connection.is_none()
                        || !self.caldav_cached
                        || !self.caldav_changes.is_empty()
                        || !matches!(self.cal_status, SyncState::UpToDate | SyncState::Syncing)) => Some(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(16.))
                        .min_h(px(40.))
                        .py(px(8.))
                        .bg(p.chip)
                        .border_b_1()
                        .border_color(p.divider)
                        .text_size(crate::ui::ui_px(13.))
                        .text_color(p.muted)
                        .child(icon("info").size(px(16.)).text_color(p.muted))
                        .child(div().flex_1().child(if self.caldav_connection.is_none() {
                            "Connect Fastmail or another calendar service to see your events here.".to_owned()
                        } else {
                            match &self.cal_status {
                                SyncState::Syncing => "Syncing calendar changes… Saved events remain available.".to_owned(),
                                SyncState::SignInRequired => "Calendar sign-in needs attention. Check the app password and calendar permission in settings.".to_owned(),
                                SyncState::SyncFailed(error) | SyncState::Paused(error) => error.clone(),
                                _ if !self.caldav_cached => "This date range has not been downloaded for your current time zone. Connect to sync it; saved events may be incomplete.".to_owned(),
                                SyncState::Offline => "Offline · Changes are saved on this device and will sync when you reconnect.".to_owned(),
                                _ => "Changes are saved on this device and waiting to sync.".to_owned(),
                            }
                        }))
                        .when(!self.caldav_changes.is_empty(), |d| d.child(Button::new("caldav-review").small().label(format!("Review {} {}",self.caldav_changes.len(),if self.caldav_changes.len()==1 {"change"} else {"changes"})).on_click(cx.listener(|this,_,_,cx|{this.show_caldav_changes = !this.show_caldav_changes;cx.notify();}))))
                        .child(Button::new("caldav-settings").small().label(if self.caldav_connection.is_some() { "Calendar settings" } else { "Connect calendars" })
                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(super::settings::SettingsPage::Accounts, window, cx))))
                        .when(self.caldav_connection.is_some(), |d| d.child(Button::new("caldav-refresh").small().ghost().label("Sync now")
                            .on_click(cx.listener(move |this, _, _, cx| this.sync_caldav_account(acct_id.clone(), true, cx))))),
                ),
                _ if acct.provider == ProviderKind::Sample && self.cal_status != SyncState::UpToDate => Some(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(16.))
                        .h(px(40.))
                        .bg(p.chip)
                        .border_b_1()
                        .border_color(p.divider)
                        .text_size(crate::ui::ui_px(13.))
                        .text_color(p.muted)
                        .child(icon("info").size(px(16.)).text_color(p.muted))
                        .child("Sample calendar with fictional events. Connect the sample account (status bar switch) to load them."),
                ),
                _ => None,
            }
        } else {
            let gmail_signin = target_accounts.iter().find(|a| {
                a.provider == ProviderKind::Gmail
                    && crate::sync::calendar_status(&self.store, &a.id) == SyncState::SignInRequired
            });
            if let Some(acct) = gmail_signin {
                let email = acct.email.clone();
                Some(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(16.))
                        .h(px(40.))
                        .bg(p.chip)
                        .border_b_1()
                        .border_color(p.divider)
                        .text_size(crate::ui::ui_px(13.))
                        .child(icon("key-round").size(px(16.)).text_color(p.warning))
                        .child(div().flex_1().child(format!("Sign in again to connect calendar for {email}. Other calendars keep working.")))
                        .child(Button::new("cal-signin").small().label("Sign in again").on_click(cx.listener(move |this, _, window, cx| this.start_google_sign_in(Some(email.clone()), window, cx)))),
                )
            } else if !self.caldav_changes.is_empty() || !self.caldav_uncached_accounts.is_empty() {
                let sync_ids: Vec<AccountId> = target_accounts
                    .iter()
                    .filter(|a| matches!(a.provider, ProviderKind::Imap | ProviderKind::Pop3))
                    .map(|a| a.id.clone())
                    .collect();
                let message = if !self.caldav_changes.is_empty() {
                    "Calendar changes are saved on this device and waiting to sync.".to_owned()
                } else {
                    "Some CalDAV calendars have not downloaded this date range for your current time zone yet.".to_owned()
                };
                Some(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(16.))
                        .min_h(px(40.))
                        .py(px(8.))
                        .bg(p.chip)
                        .border_b_1()
                        .border_color(p.divider)
                        .text_size(crate::ui::ui_px(13.))
                        .text_color(p.muted)
                        .child(icon("info").size(px(16.)).text_color(p.muted))
                        .child(div().flex_1().child(message))
                        .when(!self.caldav_changes.is_empty(), |d| d.child(Button::new("caldav-review").small().label(format!("Review {} {}",self.caldav_changes.len(),if self.caldav_changes.len()==1 {"change"} else {"changes"})).on_click(cx.listener(|this,_,_,cx|{this.show_caldav_changes = !this.show_caldav_changes;cx.notify();}))))
                        .child(Button::new("caldav-refresh").small().ghost().label("Sync now")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                for id in &sync_ids {
                                    this.sync_caldav_account(id.clone(), true, cx);
                                }
                            }))),
                )
            } else {
                None
            }
        };

        let grid: AnyElement = match self.cal_view {
            CalView::Day => self.render_time_grid(from, 1, cx).into_any_element(),
            CalView::Week => self.render_time_grid(from, 7, cx).into_any_element(),
            CalView::Month => self.render_month_grid(from, cx).into_any_element(),
            CalView::Agenda => self.render_agenda(from, cx).into_any_element(),
        };

        let detail: Option<AnyElement> = match &self.new_event {
            Some(form) if form.dragged.is_some() => None,
            Some(_) => Some(self.render_new_event(cx).into_any_element()),
            None if self.cal_panel_wait.is_some() || self.event_in_modal().is_some() => None,
            None => self.selected_event().map(|e| self.render_event_detail(e, cx).size_full().into_any_element()),
        };

        v_flex()
            .id("calendar-main")
            .key_context(super::CALENDAR_CONTEXT)
            .track_focus(&self.cal_focus)
            .size_full()
            .bg(p.surface)
            .child(heading)
            .children(banner)
            .when(self.show_caldav_changes, |d|d.child(self.render_caldav_changes(cx)))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_w_0().h_full().child(grid))
                    .children(detail.map(|d| div().w(px(360.)).flex_none().h_full().border_l_1().border_color(p.divider).child(d))),
            )
    }

    fn render_time_grid(&self, from: i64, days: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let today = tz::day_start(now());
        let day_starts: Vec<i64> = (0..days as i32).map(|d| tz::add_days(from, d)).collect();

        // Scroll to the working hours the first time a view/period is shown.
        let key = (self.cal_view, from);
        if self.cal_scrolled_for.get() != Some(key) {
            self.cal_scroll.set_offset(point(px(0.), px(-7.5 * HOUR_PX)));
            self.cal_scrolled_for.set(Some(key));
        }

        let header = h_flex()
            .pl(px(GUTTER_PX))
            .border_b_1()
            .border_color(p.divider)
            .children(day_starts.iter().map(|&d| {
                let z = tz::zoned(d);
                let is_today = d == today;
                let next = tz::add_days(d, 1);
                let location: Option<String> = self.cal_events.iter().find(|e| e.is_working_location() && e.overlaps(d, next)).map(|e| e.display_title());
                v_flex()
                    .flex_1()
                    .items_center()
                    .py(px(8.))
                    .gap(px(2.))
                    .child(div().text_size(crate::ui::ui_px(11.)).text_color(if is_today { p.accent } else { p.muted }).child(z.strftime("%a").to_string().to_uppercase()))
                    .child(
                        div()
                            .size(px(28.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(crate::ui::ui_px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(is_today, |d| d.bg(p.action).text_color(p.on_action))
                            .child(z.day().to_string()),
                    )
                    .children(location.map(|l| {
                        h_flex()
                            .items_center()
                            .gap(px(3.))
                            .text_size(crate::ui::ui_px(10.))
                            .text_color(p.muted)
                            .child(icon("map-pin").size(px(10.)).text_color(p.muted))
                            .child(l)
                    }))
            }));

        // All-day and multi-day events.
        let all_day: Vec<&Event> = self.cal_events.iter().filter(|e| !e.is_working_location() && (e.all_day || e.end - e.start >= 86_400_000)).collect();
        let all_day_row = (!all_day.is_empty()).then(|| {
            h_flex()
                .pl(px(GUTTER_PX))
                .min_h(px(28.))
                .border_b_1()
                .border_color(p.divider)
                .children(day_starts.iter().map(|&d| {
                    let next = tz::add_days(d, 1);
                    let here: Vec<&Event> = all_day.iter().copied().filter(|e| e.overlaps(d, next)).collect();
                    v_flex().flex_1().min_w_0().gap(px(2.)).p(px(2.)).children(here.into_iter().map(|e| self.event_chip(e, cx)))
                }))
        });

        let hours = v_flex().w(px(GUTTER_PX)).flex_none().relative().h(px(24. * HOUR_PX)).children((1..24).map(|h| {
            div()
                .absolute()
                .top(px(h as f32 * HOUR_PX - 7.))
                .right(px(8.))
                .text_size(crate::ui::ui_px(10.))
                .text_color(p.muted)
                .child(format!("{} {}", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" }))
        }));

        let now_ms = now();
        // Only clone `cal_events` while actively dragging an event; otherwise borrow directly.
        let dragged_events: Option<Vec<Event>> = self.cal_drag.as_ref().filter(|d| d.moved).map(|d| {
            let (s, en) = d.proposed();
            self.cal_events
                .iter()
                .cloned()
                .map(|mut e| {
                    if e.id == d.event_id {
                        e.start = s;
                        e.end = en;
                    }
                    e
                })
                .collect()
        });
        let previewed: &[Event] = dragged_events.as_deref().unwrap_or(&self.cal_events);
        // The time being dragged out, or the one the open modal was started from.
        let marked = self.cal_range_drag.filter(CalRangeDrag::moved).map(|r| r.times()).or_else(|| self.new_event.as_ref().and_then(|f| f.dragged));
        let columns = day_starts.iter().enumerate().map(|(ci, &d)| {
            let next = tz::add_days(d, 1);
            let timed: Vec<&Event> = previewed.iter().filter(|e| !e.all_day && e.end - e.start < 86_400_000 && e.overlaps(d, next)).collect();
            let lanes = assign_lanes(&timed);
            let mut col = div()
                .id(SharedString::from(format!("cal-col-{ci}")))
                .flex_1()
                .min_w_0()
                .relative()
                .h(px(24. * HOUR_PX))
                .border_l_1()
                .border_color(p.divider)
                // Pressing on an event moves or opens that event; empty time starts a new one.
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, _w, _cx| {
                    if std::mem::take(&mut this.cal_press_on_event) || this.new_event.is_some() || !this.calendars.iter().any(|c| c.can_edit) {
                        return;
                    }
                    let y = this.grid_y(e.position);
                    this.cal_range_drag = Some(CalRangeDrag { day: d, anchor_y: y, y });
                }))
                .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _w, cx| {
                    if let Some(d) = this.cal_drag.as_mut() {
                        if e.dragging() {
                            d.dy = f32::from(e.position.y) - d.origin_y;
                            d.day_offset = ci as i32 - d.origin_day;
                            d.moved = true;
                            cx.notify();
                        }
                    }
                }));
            let (ws, we) = (self.prefs.work_start_hour.min(24) as f32, self.prefs.work_end_hour.min(24) as f32);
            if ws > 0. {
                col = col.child(div().absolute().top_0().left_0().right_0().h(px(ws * HOUR_PX)).bg(p.background));
            }
            if we < 24. {
                col = col.child(div().absolute().top(px(we * HOUR_PX)).left_0().right_0().h(px((24. - we) * HOUR_PX)).bg(p.background));
            }
            for h in 0..24 {
                col = col.child(div().absolute().top(px(h as f32 * HOUR_PX)).left_0().right_0().h(px(1.)).bg(p.divider));
            }
            for (e, (lane, lanes_total)) in timed.iter().zip(lanes) {
                let start_min = if e.start < d { 0 } else { tz::minutes_into_day(e.start) } as f32;
                let end_min = if e.end > next { 24. * 60. } else { tz::minutes_into_day(e.end) as f32 }.max(start_min + 20.);
                let top = start_min / 60. * HOUR_PX;
                let height = (end_min - start_min) / 60. * HOUR_PX;
                let width = 1.0 / lanes_total as f32;
                col = col.child(
                    div()
                        .absolute()
                        .top(px(top))
                        .h(px(height - 2.))
                        .left(relative(lane as f32 * width))
                        .w(relative(width))
                        .pr(px(4.))
                        .child(self.event_block(e, height, ci as i32, cx)),
                );
            }
            if let Some((start, end)) = marked.filter(|(start, _)| tz::day_start(*start) == d) {
                let start_min = tz::minutes_into_day(start) as f32;
                let end_min = if end >= next { 24. * 60. } else { tz::minutes_into_day(end) as f32 };
                let height = (end_min - start_min) / 60. * HOUR_PX;
                col = col.child(
                    div()
                        .absolute()
                        .top(px(start_min / 60. * HOUR_PX))
                        .h(px(height - 2.))
                        .left_0()
                        .right(px(4.))
                        .px(px(6.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .overflow_hidden()
                        .bg(p.accent.opacity(0.2))
                        .border_1()
                        .border_color(p.accent)
                        .text_size(crate::ui::ui_px(11.))
                        .text_color(p.foreground)
                        .when(height >= 36., |d| d.child(div().text_size(crate::ui::ui_px(12.)).font_weight(FontWeight::SEMIBOLD).truncate().child("New event")))
                        .when(height >= 20., |d| d.child(div().truncate().child(format!("{} – {}", tz::format_clock(start), tz::format_clock(end))))),
                );
            }
            if d == today {
                let m = tz::minutes_into_day(now_ms) as f32;
                col = col.child(div().absolute().top(px(m / 60. * HOUR_PX - 1.)).left_0().right_0().h(px(2.)).bg(p.brand_accent));
                col = col.child(div().absolute().top(px(m / 60. * HOUR_PX - 4.)).left(px(-4.)).size(px(8.)).rounded_full().bg(p.brand_accent));
            }
            col
        }).collect::<Vec<_>>();

        v_flex()
            .size_full()
            .child(header)
            .children(all_day_row)
            .child(
                div()
                    .id("cal-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.cal_scroll)
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _w, cx| {
                        if this.cal_range_drag.is_none() {
                            return;
                        }
                        // The button came up outside the window: the drag is over.
                        if !e.dragging() {
                            this.cal_range_drag = None;
                        }
                        let y = this.grid_y(e.position);
                        if let Some(range) = this.cal_range_drag.as_mut() {
                            range.y = y;
                        }
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _, window, cx| this.finish_cal_drag(window, cx)))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, window, cx| this.finish_cal_drag(window, cx)))
                    .child(h_flex().items_start().child(hours).children(columns)),
            )
    }

    /// Ends a drag: a real move or resize is saved, time dragged out opens the new-event modal,
    /// and a click that did not move is ignored.
    pub(crate) fn finish_cal_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(range) = self.cal_range_drag.take() {
            cx.notify();
            if range.moved() {
                let (start, end) = range.times();
                self.start_dragged_event(start, end, window, cx);
            }
            return;
        }
        let Some(drag) = self.cal_drag.take() else { return };
        cx.notify();
        if !drag.moved {
            return;
        }
        let (start, end) = drag.proposed();
        if start == drag.start && end == drag.end {
            return;
        }
        let Some(mut event) = self.store.event(&drag.event_id).ok().flatten() else { return };
        let original = event.clone();
        event.start = start;
        event.end = end;
        event.updated = now();
        if event.calendar_id.0.starts_with("caldav:") {
            if original.start!=drag.start || original.end!=drag.end {crate::ui::toast(window,cx,crate::notify::Level::Warning,"The event changed during the drag. Try again.");return;}
            if let Err(e)=self.save_caldav_edit(Some(original),Some(event),RecurrenceScope::This,cx){crate::ui::toast(window,cx,crate::notify::Level::Error,e);}
            cx.notify();return;
        }
        match move_event_in_store(&self.store, &event) {
            Ok(owner_account) => {
                self.reload_calendar();
                self.cal_selected = Some(event.id.clone());
                let what = if drag.mode == DragMode::Resize {
                    format!("“{}” now ends at {}.", event.display_title(), tz::format_clock(end))
                } else {
                    format!("Moved “{}” to {} {}.", event.display_title(), tz::format_day(start), tz::format_clock(start))
                };
                crate::ui::toast(window, cx, crate::notify::Level::Info, what);
                if self.connected(&owner_account) {
                    self.sync_account(owner_account, window, cx);
                }
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t move the event: {e}")),
        }
    }

    fn event_colors(&self, e: &Event, p: &crate::theme::Palette) -> (Hsla, Hsla) {
        let base = self.event_calendar_color(e, p);
        let mut fill = base;
        fill.a = if p.is_dark() { 0.28 } else { 0.18 };
        let mut edge = base;
        if p.is_dark() {
            edge.l = edge.l.max(0.6);
        } else {
            edge.l = edge.l.min(0.42);
        }
        (fill, edge)
    }

    fn event_block(&self, e: &Event, height: f32, day_index: i32, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let (fill, edge) = self.event_colors(e, &p);
        let selected = self.cal_selected.as_ref() == Some(&e.id);
        let dragging = self.cal_drag.as_ref().is_some_and(|d| d.event_id == e.id && d.moved);
        let declined = e.my_response() == Some(ResponseStatus::Declined);
        let tentative = matches!(e.my_response(), Some(ResponseStatus::NeedsAction) | Some(ResponseStatus::Tentative)) && e.is_invitation();
        let can_edit = self.can_edit_calendar_event(e);
        let id = e.id.clone();
        let (start_ms, end_ms) = (e.start, e.end);
        let begin_drag = move |mode: DragMode, id: EventId, y: f32| CalDrag { event_id: id, mode, origin_y: y, origin_day: day_index, day_offset: 0, dy: 0., start: start_ms, end: end_ms, moved: false };
        let move_id = id.clone();
        let resize_id = id.clone();
        div()
            .id(SharedString::from(format!("ev-{}", e.id)))
            .relative()
            .size_full()
            .rounded(px(6.))
            .when(dragging, |d| d.shadow_md().opacity(0.9))
            // Not stopped here: the press must still reach the window's focus handling. The
            // column under the event reads this instead.
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _w, _cx| this.cal_press_on_event = true))
            .when(can_edit, |d| {
                d.on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _w, _cx| {
                    this.cal_drag = Some(begin_drag(DragMode::Move, move_id.clone(), f32::from(ev.position.y)));
                }))
                .child(
                    div()
                        .id(SharedString::from(format!("ev-resize-{}", e.id)))
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(px(7.))
                        .cursor_ns_resize()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            this.cal_drag = Some(begin_drag(DragMode::Resize, resize_id.clone(), f32::from(ev.position.y)));
                        })),
                )
            })
            .bg(fill)
            .border_l_2()
            .border_color(edge)
            .when(selected, |d| d.border_1().border_color(edge).bg(fill.opacity(1.0)))
            .when(tentative, |d| d.border_dashed())
            .when(declined, |d| d.opacity(0.5))
            .px(px(6.))
            .py(px(3.))
            .overflow_hidden()
            .cursor_pointer()
            .text_size(crate::ui::ui_px(12.))
            .text_color(p.foreground)
            .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(e.display_title()))
            .when(height >= 36., |d| d.child(div().text_size(crate::ui::ui_px(11.)).text_color(p.muted).truncate().child(format!("{} – {}", tz::format_clock(e.start), tz::format_clock(e.end)))))
            .when(height >= 54. && e.location.is_some(), |d| d.child(div().text_size(crate::ui::ui_px(11.)).text_color(p.muted).truncate().child(e.location.clone().unwrap_or_default())))
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| this.click_event(id.clone(), click, window, cx)))
            .context_menu(self.event_menu(e, cx))
    }

    fn event_chip(&self, e: &Event, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let (fill, edge) = self.event_colors(e, &p);
        let id = e.id.clone();
        div()
            .id(SharedString::from(format!("chip-{}", e.id)))
            .px(px(6.))
            .py(px(2.))
            .rounded(px(5.))
            .bg(fill)
            .border_l_2()
            .border_color(edge)
            .text_size(crate::ui::ui_px(11.))
            .truncate()
            .cursor_pointer()
            .child(e.display_title())
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| this.click_event(id.clone(), click, window, cx)))
            .context_menu(self.event_menu(e, cx))
    }

    fn render_month_grid(&self, from: i64, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let today = tz::day_start(now());
        let month = tz::local_date(self.cal_anchor).month();
        let names: [&str; 7] = if self.prefs.week_starts_monday { ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] } else { ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] };
        let header = h_flex().border_b_1().border_color(p.divider).children(names.iter().map(|d| {
            div().flex_1().py(px(6.)).text_size(crate::ui::ui_px(11.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child(div().px(px(8.)).child(d.to_uppercase()))
        }));
        let mut rows = v_flex().flex_1().min_h_0();
        for week in 0..6 {
            let mut row = h_flex().flex_1().min_h_0().border_b_1().border_color(p.divider);
            for dow in 0..7 {
                let day = tz::add_days(from, week * 7 + dow);
                let next = tz::add_days(day, 1);
                let z = tz::zoned(day);
                let in_month = z.month() == month;
                let is_today = day == today;
                let mut events: Vec<&Event> = self.cal_events.iter().filter(|e| !e.is_working_location() && e.overlaps(day, next)).collect();
                events.sort_by_key(|e| (!e.all_day, e.start));
                let shown = events.iter().take(3).copied().collect::<Vec<_>>();
                let more = events.len().saturating_sub(shown.len());
                let day_for_click = day;
                row = row.child(
                    v_flex()
                        .id(SharedString::from(format!("month-{day}")))
                        .flex_1()
                        .min_w_0()
                        .min_h(px(96.))
                        .p(px(4.))
                        .gap(px(2.))
                        .border_l_1()
                        .border_color(p.divider)
                        .when(!in_month, |d| d.bg(p.background))
                        .child(
                            h_flex().justify_end().child(
                                div()
                                    .id(SharedString::from(format!("month-day-{day}")))
                                    .size(px(24.))
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(crate::ui::ui_px(12.))
                                    .cursor_pointer()
                                    .text_color(if in_month { p.foreground } else { p.muted })
                                    .when(is_today, |d| d.bg(p.action).text_color(p.on_action).font_weight(FontWeight::SEMIBOLD))
                                    .hover(|d| d.bg(p.hover))
                                    .child(z.day().to_string())
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.cal_anchor = day_for_click;
                                        this.set_cal_view(CalView::Day, cx);
                                    })),
                            ),
                        )
                        .children(shown.into_iter().map(|e| {
                            let (fill, edge) = self.event_colors(e, &p);
                            let id = e.id.clone();
                            let label = if e.all_day { e.display_title() } else { format!("{} {}", tz::format_clock(e.start), e.display_title()) };
                            div()
                                .id(SharedString::from(format!("mev-{}-{day}", e.id)))
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(fill)
                                .border_l_2()
                                .border_color(edge)
                                .text_size(crate::ui::ui_px(11.))
                                .truncate()
                                .cursor_pointer()
                                .when(self.cal_selected.as_ref() == Some(&e.id), |d| d.bg(fill.opacity(1.0)))
                                .child(label)
                                .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| this.click_event(id.clone(), click, window, cx)))
                                .context_menu(self.event_menu(e, cx))
                        }))
                        .when(more > 0, |d| {
                            d.child(
                                div()
                                    .id(SharedString::from(format!("more-{day}")))
                                    .px(px(5.))
                                    .text_size(crate::ui::ui_px(11.))
                                    .text_color(p.muted)
                                    .cursor_pointer()
                                    .child(format!("+{more} more"))
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.cal_anchor = day_for_click;
                                        this.set_cal_view(CalView::Day, cx);
                                    })),
                            )
                        }),
                );
            }
            rows = rows.child(row);
        }
        v_flex().id("month-grid").size_full().child(header).child(rows).overflow_y_scrollbar()
    }

    fn render_agenda(&self, from: i64, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let today = tz::day_start(now());
        let mut list = v_flex().id("agenda").px(px(20.)).py(px(12.)).gap(px(4.));
        let mut any = false;
        for d in 0..AGENDA_DAYS {
            let day = tz::add_days(from, d);
            let next = tz::add_days(day, 1);
            let events: Vec<&Event> = self.cal_events.iter().filter(|e| !e.is_working_location() && e.overlaps(day, next)).collect();
            if events.is_empty() {
                continue;
            }
            any = true;
            list = list.child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .pt(px(14.))
                    .pb(px(4.))
                    .text_size(crate::ui::ui_px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if day == today { p.accent } else { p.muted })
                    .child(tz::zoned(day).strftime("%A, %B %-d").to_string())
                    .when(day == today, |r| r.child(chip("Today", &p))),
            );
            for e in events {
                let (fill, edge) = self.event_colors(e, &p);
                let id = e.id.clone();
                let selected = self.cal_selected.as_ref() == Some(&e.id);
                let time = if e.all_day { "All day".to_owned() } else { format!("{} – {}", tz::format_clock(e.start), tz::format_clock(e.end)) };
                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("ag-{}", e.id)))
                        .items_center()
                        .gap(px(12.))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .when(selected, |r| r.bg(p.selection))
                        .when(!selected, |r| r.hover(|r| r.bg(p.hover)))
                        .child(div().w(px(4.)).h(px(32.)).rounded(px(2.)).bg(edge))
                        .child(div().w(px(130.)).text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(time))
                        .child(v_flex().flex_1().min_w_0().child(div().text_size(crate::ui::ui_px(13.)).font_weight(FontWeight::MEDIUM).truncate().child(e.display_title())).children(e.location.clone().map(|l| div().text_size(crate::ui::ui_px(11.)).text_color(p.muted).truncate().child(l))))
                        .when(e.pending, |r| r.child(icon("cloud-off").size(px(13.)).text_color(p.warning)))
                        .child(div().size(px(10.)).rounded_full().bg(fill.opacity(1.0)))
                        .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| this.click_event(id.clone(), click, window, cx)))
                        .context_menu(self.event_menu(e, cx)),
                );
            }
        }
        if !any {
            list = list.child(v_flex().items_center().pt(px(72.)).gap(px(6.)).text_color(p.muted).child(icon("calendar").size(px(28.)).text_color(p.divider)).child(div().text_size(crate::ui::ui_px(14.)).font_weight(FontWeight::MEDIUM).text_color(p.foreground).child("Nothing scheduled")).child(div().text_size(crate::ui::ui_px(12.)).child("The next two weeks are clear.")));
        }
        list.overflow_y_scrollbar()
    }

    fn render_event_detail(&self, e: &Event, cx: &mut Context<Self>) -> Div {
        let p = *cx.palette();
        let (fill, edge) = self.event_colors(e, &p);
        let calendar = self.calendar_of(e);
        let is_subscription = CalendarSubscription::is_subscription_calendar_id(&e.calendar_id);
        let sub = CalendarSubscription::subscription_id_from_calendar(&e.calendar_id)
            .and_then(|id| self.cal_subscriptions.iter().find(|s| s.id == id));
        let owner_account = self.accounts.iter().find(|a| a.id == e.account_id);
        let custom_account_name = self.account_prefs.get(&e.account_id).map(|p| p.name.as_str());
        let source = if let Some(sub) = sub {
            source_subscription_info(sub)
        } else {
            source_calendar_info(e, calendar, owner_account, custom_account_name, self.accounts.len() > 1)
        };
        let source_color = self.event_calendar_color(e, &p);
        let when = if e.all_day {
            let single_day = tz::local_date(e.end) <= tz::local_date(tz::add_days(e.start, 1));
            if single_day { format!("{} · All day", tz::format_day(e.start)) } else { format!("{} – {} · All day", tz::format_day(e.start), tz::format_day(tz::add_days(e.end, -1))) }
        } else if tz::day_start(e.start) == tz::day_start(e.end) || e.end == tz::add_days(tz::day_start(e.start), 1) {
            format!("{} · {} – {}", tz::zoned(e.start).strftime("%A, %B %-d"), tz::format_clock(e.start), tz::format_clock(e.end))
        } else {
            format!("{} {} – {} {}", tz::format_day(e.start), tz::format_clock(e.start), tz::format_day(e.end), tz::format_clock(e.end))
        };
        let my = e.my_response();
        let id = e.id.clone();
        let fallback = self.prefs.default_reminder_minutes as i32;
        let defaults: Vec<i32> = calendar.map(|c| c.default_reminders.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| if fallback > 0 { vec![fallback] } else { Vec::new() });
        let reminders: Vec<i32> = e.effective_reminders(&defaults).to_vec();
        let reminder_text = if reminders.is_empty() || e.all_day {
            None
        } else {
            Some(reminders.iter().map(|m| match *m {
                0 => "at start".to_owned(),
                m if m % 1440 == 0 => format!("{} day{} before", m / 1440, if m == 1440 { "" } else { "s" }),
                m if m % 60 == 0 => format!("{} hour{} before", m / 60, if m == 60 { "" } else { "s" }),
                m => format!("{m} minutes before"),
            }).collect::<Vec<_>>().join(", "))
        };
        let response_button = |label: &'static str, response: ResponseStatus, icon_name: &'static str, cx: &mut Context<Self>| {
            let id = id.clone();
            Button::new(SharedString::from(format!("rsvp-{label}")))
                .small()
                .icon(icon(icon_name).size(px(14.)))
                .label(label)
                .toggled(my == Some(response))
                .when(my == Some(response), |b| b.primary())
                .on_click(cx.listener(move |this, _, window, cx| this.respond_to_event(id.clone(), response, window, cx)))
        };
        let description_html = e.description.as_deref().map(|d| {
            let mut cache = self.cal_desc_cache.borrow_mut();
            if let Some((cid, raw, html)) = cache.as_ref() {
                if cid == &e.id && raw == d {
                    return html.clone();
                }
            }
            let html = if d.contains('<') { sanitize_html(d, RemoteContent::Blocked).html } else { text_to_html(d) };
            *cache = Some((e.id.clone(), d.to_owned(), html.clone()));
            html
        });

        let prompt = self.cal_scope_prompt.clone().filter(|p| p.event_id == e.id);
        let scope_card = prompt.map(|prompt| {
            let verb = match prompt.action { ScopeAction::Edit => "Edit", ScopeAction::Delete => "Delete" };
            let choice = |label: &'static str, scope: RecurrenceScope, cx: &mut Context<Self>| {
                Button::new(SharedString::from(format!("scope-{label}")))
                    .small()
                    .label(label)
                    .when(scope == RecurrenceScope::This, |b| b.primary())
                    .on_click(cx.listener(move |this, _, window, cx| this.answer_scope_prompt(scope, window, cx)))
            };
            v_flex()
                .gap(px(8.))
                .p(px(12.))
                .rounded(px(8.))
                .bg(p.chip)
                .border_1()
                .border_color(p.divider)
                .child(div().text_size(crate::ui::ui_px(13.)).font_weight(FontWeight::MEDIUM).child(format!("This event repeats. {verb}:")))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(choice("This event", RecurrenceScope::This, cx))
                        .when(!e.calendar_id.0.starts_with("caldav:"),|d|d.child(choice("This and following", RecurrenceScope::Following, cx)))
                        .when(!e.calendar_id.0.starts_with("caldav:") || matches!(prompt.action,ScopeAction::Delete),|d|d.child(choice("All events", RecurrenceScope::All, cx)))
                        .child(Button::new("scope-cancel").ghost().small().label("Cancel").on_click(cx.listener(|this, _, _w, cx| {
                            this.cal_scope_prompt = None;
                            cx.notify();
                        }))),
                )
        });
        let body = v_flex()
            .flex_none()
            .w_full()
            .p(px(20.))
            .gap(px(14.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(10.))
                    .child(div().mt(px(5.)).size(px(12.)).rounded(px(3.)).bg(fill.opacity(1.0)).border_1().border_color(edge))
                    // Without `min_w_0` a long title stays on one line and pushes the close button out.
                    .child(div().flex_1().min_w_0().text_size(crate::ui::ui_px(20.)).line_height(crate::ui::ui_px(26.)).font_weight(FontWeight::SEMIBOLD).child(e.display_title()))
                    .child(Button::new("close-detail").ghost().xsmall().icon(icon("x").size(px(14.))).on_click(cx.listener(|this, _, window, cx| this.close_event_details(window, cx)))),
            )
            .child(v_flex().gap(px(6.)).text_size(crate::ui::ui_px(13.))
                .child(h_flex().gap(px(8.)).items_center().child(icon("clock").size(px(15.)).text_color(p.muted)).child(when))
                .children(e.location.clone().map(|l| h_flex().gap(px(8.)).items_center().child(icon("map-pin").size(px(15.)).text_color(p.muted)).child(div().flex_1().min_w_0().child(l))))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_start()
                        .child(div().pt(px(2.)).child(icon("calendar").size(px(15.)).text_color(p.muted)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(div().flex_none().size(px(8.)).rounded_full().bg(source_color))
                                        .child(div().flex_1().min_w_0().truncate().child(source.calendar_name)),
                                )
                                .children(source.account_detail.map(|acct| {
                                    div()
                                        .text_size(crate::ui::ui_px(11.5))
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(acct)
                                })),
                        ),
                )
                .children(reminder_text.map(|t| h_flex().gap(px(8.)).items_center().child(icon("bell").size(px(15.)).text_color(p.muted)).child(format!("Reminder {t}"))))
                .when(e.pending, |d| d.child(h_flex().gap(px(8.)).items_center().text_color(p.warning).child(icon("cloud-off").size(px(15.)).text_color(p.warning)).child("Saved on this device, waiting to sync"))))
            .when(e.is_invitation() && !e.id.0.starts_with("caldav:") && !is_subscription, |d| {
                d.child(
                    v_flex()
                        .gap(px(8.))
                        .child(div().text_size(crate::ui::ui_px(12.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child(match my {
                            Some(ResponseStatus::NeedsAction) | None => "Respond".to_owned(),
                            Some(r) => format!("Your response: {}", r.label()),
                        }))
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .child(response_button("Accept", ResponseStatus::Accepted, "check", cx))
                                .child(response_button("Tentative", ResponseStatus::Tentative, "circle-question-mark", cx))
                                .child(response_button("Decline", ResponseStatus::Declined, "x", cx)),
                        ),
                )
            })
            .when(e.conference_url.is_some() || e.html_link.is_some(), |d| {
                let conf = e.conference_url.clone();
                let link = e.html_link.clone();
                let link_label = if is_subscription { "Open link" } else { "Open in Google Calendar" };
                d.child(
                    h_flex()
                        .gap(px(6.))
                        .children(conf.map(|url| Button::new("join").small().icon(icon("video").size(px(14.))).label("Join").on_click(move |_, _w, cx| cx.open_url(&url))))
                        .children(link.map(|url| Button::new("open-gcal").ghost().small().icon(icon("external-link").size(px(14.))).label(link_label).on_click(move |_, _w, cx| cx.open_url(&url)))),
                )
            })
            .when(!e.attendees.is_empty(), |d| {
                let total = e.attendees.len();
                let expanded = self.cal_guests_expanded.as_ref() == Some(&e.id);
                let shown = visible_guests(total, expanded);
                let event_id = e.id.clone();
                let summary = guest_summary_label(&e.attendees);
                d.child(
                    v_flex()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(crate::ui::ui_px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .pb(px(2.))
                                .child(summary),
                        )
                        .children(e.attendees.iter().take(shown).enumerate().map(|(i, a)| {
                            let contact = self.contact_for(&a.email);
                            let guest = resolved_guest(a, e.organizer.as_ref(), contact, &self.accounts);
                            let (ic, color) = match a.response {
                                ResponseStatus::Accepted => ("circle-check", p.success),
                                ResponseStatus::Declined => ("circle-x", p.error),
                                ResponseStatus::Tentative => ("circle-question-mark", p.warning),
                                ResponseStatus::NeedsAction => ("circle", p.muted),
                            };
                            let is_me = a.is_self || self.accounts.iter().any(|acct| acct.email.eq_ignore_ascii_case(&a.email));
                            let pinned = self
                                .cal_contact_card
                                .as_ref()
                                .is_some_and(|(ev, em)| ev == &e.id && em.eq_ignore_ascii_case(&a.email));
                            let photo = match contact.and_then(|c| c.photo_url.clone()) {
                                Some(url) => div()
                                    .flex_none()
                                    .size(px(26.))
                                    .rounded_full()
                                    .overflow_hidden()
                                    .bg(p.avatar)
                                    .child(img(SharedUri::from(url)).size_full().object_fit(ObjectFit::Cover))
                                    .into_any_element(),
                                None if is_me => owner_avatar(&guest.address, 26., &p).into_any_element(),
                                None => avatar(&guest.address, 26., &p).into_any_element(),
                            };
                            let mut meta_parts: Vec<String> = Vec::new();
                            if let Some(email) = &guest.secondary_email {
                                meta_parts.push(email.clone());
                            }
                            if let Some(role) = guest.role {
                                meta_parts.push(role.to_owned());
                            } else if is_me {
                                meta_parts.push("You".to_owned());
                            }
                            if guest.secondary_email.is_none() || meta_parts.len() == 1 {
                                meta_parts.push(guest.response_label.to_owned());
                            }
                            let meta = meta_parts.join(" · ");
                            let row = h_flex()
                                .id(SharedString::from(format!("cal-guest-{}-{i}", e.id)))
                                .items_center()
                                .gap(px(9.))
                                .px(px(6.))
                                .py(px(5.))
                                .mx(px(-6.))
                                .rounded(px(7.))
                                .when(pinned, |d| d.bg(p.selection))
                                .when(!pinned, |d| d.hover(|d| d.bg(p.hover)))
                                .child(photo)
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .text_size(crate::ui::ui_px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if pinned { p.selection_text } else { p.foreground })
                                                .whitespace_normal()
                                                .child(guest.primary.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(crate::ui::ui_px(11.))
                                                .text_color(if pinned { p.selection_text.opacity(0.8) } else { p.muted })
                                                .truncate()
                                                .child(meta),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("cal-guest-status-{}-{i}", e.id)))
                                        .flex_none()
                                        .tooltip(move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(guest.response_label).build(window, cx)
                                        })
                                        .child(icon(ic).size(px(14.)).text_color(color)),
                                );
                            let trigger = self.calendar_contact_trigger(&format!("guest-{i}"), &e.id, &guest.address, row, cx);
                            let pinned_card = self.pinned_calendar_contact_card(&e.id, &guest.address, cx);
                            v_flex()
                                .gap(px(6.))
                                .child(trigger)
                                .children(pinned_card)
                        }))
                        .when(total > GUESTS_SHOWN + 1, |d| {
                            let text = if expanded { "show fewer".to_owned() } else { format!("+{} more", total - shown) };
                            d.child(div().id("guests-more").w_full().cursor_pointer().pt(px(2.)).text_size(crate::ui::ui_px(12.)).text_color(p.accent).child(text).on_click(cx.listener(move |this, _, _w, cx| {
                                this.cal_guests_expanded = (!expanded).then(|| event_id.clone());
                                cx.notify();
                            })))
                        }),
                )
            })
            .when_some(
                e.organizer.as_ref().filter(|org| {
                    !org.email.trim().is_empty()
                        && !e.attendees.iter().any(|a| a.email.eq_ignore_ascii_case(&org.email))
                }),
                |d, org| {
                    let contact = self.contact_for(&org.email);
                    let synthetic = Attendee {
                        email: org.email.clone(),
                        name: org.name.clone(),
                        response: ResponseStatus::Accepted,
                        is_self: self.accounts.iter().any(|a| a.email.eq_ignore_ascii_case(&org.email)),
                        is_organizer: true,
                        optional: false,
                    };
                    let guest = resolved_guest(&synthetic, Some(org), contact, &self.accounts);
                    let pinned = self
                        .cal_contact_card
                        .as_ref()
                        .is_some_and(|(ev, em)| ev == &e.id && em.eq_ignore_ascii_case(&org.email));
                    let photo = match contact.and_then(|c| c.photo_url.clone()) {
                        Some(url) => div()
                            .flex_none()
                            .size(px(26.))
                            .rounded_full()
                            .overflow_hidden()
                            .bg(p.avatar)
                            .child(img(SharedUri::from(url)).size_full().object_fit(ObjectFit::Cover))
                            .into_any_element(),
                        None if synthetic.is_self => owner_avatar(&guest.address, 26., &p).into_any_element(),
                        None => avatar(&guest.address, 26., &p).into_any_element(),
                    };
                    let row = h_flex()
                        .id(SharedString::from(format!("cal-organizer-{}", e.id)))
                        .items_center()
                        .gap(px(9.))
                        .px(px(6.))
                        .py(px(5.))
                        .mx(px(-6.))
                        .rounded(px(7.))
                        .when(pinned, |d| d.bg(p.selection))
                        .when(!pinned, |d| d.hover(|d| d.bg(p.hover)))
                        .child(photo)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(crate::ui::ui_px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if pinned { p.selection_text } else { p.foreground })
                                        .whitespace_normal()
                                        .child(guest.primary.clone()),
                                )
                                .when_some(guest.secondary_email.clone(), |col, email| {
                                    col.child(
                                        div()
                                            .text_size(crate::ui::ui_px(11.))
                                            .text_color(if pinned { p.selection_text.opacity(0.8) } else { p.muted })
                                            .truncate()
                                            .child(email),
                                    )
                                }),
                        );
                    let trigger = self.calendar_contact_trigger("organizer", &e.id, &guest.address, row, cx);
                    let pinned_card = self.pinned_calendar_contact_card(&e.id, &guest.address, cx);
                    d.child(
                        v_flex()
                            .gap(px(4.))
                            .child(div().text_size(crate::ui::ui_px(12.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child("Organizer"))
                            .child(trigger)
                            .children(pinned_card),
                    )
                },
            )
            .children(description_html.map(|html| div().text_size(crate::ui::ui_px(13.)).line_height(crate::ui::ui_px(20.)).child(TextView::html(SharedString::from(format!("evdesc-{}", e.id)), html).selectable(true))));
        // The scope question stays above the scrolling details, so it is seen from any scroll
        // position. This is a plain scroll area because `overflow_y_scrollbar` collapses to no
        // height in the modal, whose height comes from its content.
        let scroll = &self.cal_detail_scroll;
        v_flex()
            .children(scope_card.map(|card| div().flex_none().px(px(20.)).pt(px(20.)).child(card)))
            .child(v_flex().id("event-detail").min_h_0().child(body).overflow_y_scroll().track_scroll(scroll).vertical_scrollbar(scroll))
    }

    fn render_new_event(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let Some(form) = self.new_event.as_ref() else { return div().into_any_element() };
        let caldav = form.calendar.as_ref().is_some_and(|id| id.0.starts_with("caldav:"));
        let selected_cal = form
            .calendar
            .as_ref()
            .and_then(|id| self.calendars.iter().find(|c| &c.id == id));
        let selected_account = selected_cal.and_then(|c| self.accounts.iter().find(|a| a.id == c.account_id));
        let selected_custom = selected_cal
            .and_then(|c| self.account_prefs.get(&c.account_id))
            .map(|ap| ap.name.as_str());
        let show_account_label = self.accounts.len() > 1;
        let calendar_label = destination_calendar_button_label(
            selected_cal,
            selected_account,
            selected_custom,
            show_account_label,
        );
        let selected_cal_color = selected_cal
            .map(|c| self.account_calendar_color(&c.account_id, &p))
            .unwrap_or(p.accent);
        let selected_cal_id = form.calendar.clone();

        let all_accounts = self.sidebar_accounts();
        let mut editable_groups: Vec<(String, Vec<(CalendarId, String)>)> = Vec::new();
        let mut total_editable = 0usize;
        for acct in &all_accounts {
            let cals: Vec<(CalendarId, String)> = self
                .calendars
                .iter()
                .filter(|c| c.account_id == acct.id && c.can_edit)
                .map(|c| (c.id.clone(), c.name.clone()))
                .collect();
            if !cals.is_empty() {
                total_editable += cals.len();
                editable_groups.push((self.account_menu_label(acct), cals));
            }
        }
        let group_menu = editable_groups.len() > 1 || self.accounts.len() > 1;
        let this = cx.entity().downgrade();
        let field = |label: &'static str, input: AnyElement| {
            v_flex().gap(px(4.)).child(div().text_size(crate::ui::ui_px(11.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child(label)).child(input)
        };
        let calendar_control: AnyElement = if form.editing.is_none() && total_editable >= 2 {
            Button::new("pick-calendar")
                .small()
                .w_full()
                .justify_start()
                .dropdown_caret(true)
                .tooltip("Choose the destination calendar")
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(7.))
                        .child(div().flex_none().size(px(8.)).rounded_full().bg(selected_cal_color))
                        .child(div().flex_1().min_w_0().truncate().child(calendar_label)),
                )
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for (idx, (acct_heading, cals)) in editable_groups.iter().enumerate() {
                        if group_menu {
                            if idx > 0 {
                                menu = menu.separator();
                            }
                            menu = menu.label(acct_heading.clone());
                        }
                        for (id, name) in cals {
                            let t = this.clone();
                            let id = id.clone();
                            let checked = selected_cal_id.as_ref() == Some(&id);
                            menu = menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(checked)
                                    .on_click(move |_, _w, cx| {
                                        let _ = t.update(cx, |this, cx| {
                                            if let Some(f) = this.new_event.as_mut() {
                                                f.calendar = Some(id.clone());
                                                f.availability_request_id = f.availability_request_id.wrapping_add(1);
                                                f.checking = false;
                                                f.availability.clear();
                                            }
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                    }
                    menu
                })
                .into_any_element()
        } else {
            h_flex()
                .items_center()
                .gap(px(7.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(6.))
                .bg(p.chip)
                .border_1()
                .border_color(p.divider)
                .text_size(crate::ui::ui_px(12.5))
                .text_color(p.foreground)
                .child(div().flex_none().size(px(8.)).rounded_full().bg(selected_cal_color))
                .child(div().flex_1().min_w_0().truncate().child(calendar_label))
                .into_any_element()
        };
        let heading = h_flex().flex_none().items_center().px(px(20.)).pt(px(20.)).pb(px(12.)).child(div().flex_1().text_size(crate::ui::ui_px(16.)).font_weight(FontWeight::SEMIBOLD).child(if form.editing.is_some() { "Edit event" } else if form.duplicate_of.is_some() { "Duplicate event" } else { "New event" })).child(Button::new("cancel-new-event").ghost().xsmall().icon(icon("x").size(px(14.))).on_click(cx.listener(|this, _, window, cx| this.cancel_new_event(window, cx))));
        let fields = v_flex()
            .id("new-event")
            .flex_1()
            .min_h_0()
            .px(px(20.))
            .pb(px(16.))
            .gap(px(12.))
            .child(field("Title", Input::new(&form.title).aria_label("Event title").into_any_element()))
            .child(field("Calendar", calendar_control))
            .child(h_flex().gap(px(8.)).child(div().flex_1().min_w_0().child(field("Starts on", Input::new(&form.date).aria_label("Event start date").into_any_element())))
                .child(div().flex_1().min_w_0().child(field("Ends on",Input::new(&form.end_date).aria_label("Event end date").into_any_element()))))
            .child(h_flex().items_center().gap(px(10.)).child(Switch::new("all-day").checked(form.all_day).label("All day").on_click(cx.listener(|this, checked: &bool, _w, cx| {
                if let Some(f) = this.new_event.as_mut() {
                    f.all_day = *checked;
                    f.availability_request_id = f.availability_request_id.wrapping_add(1);
                    f.checking = false;
                    f.availability.clear();
                }
                cx.notify();
            }))))
            .when(!form.all_day, |d| d.child(h_flex().gap(px(10.)).child(div().flex_1().child(field("Start", Input::new(&form.start).aria_label("Event start time").into_any_element()))).child(div().flex_1().child(field("End", Input::new(&form.end).aria_label("Event end time").into_any_element())))))
            .when(!form.all_day, |d| d.child(div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(format!("Times in {}", tz::zone_label(&form.time_zone)))))
            .child(field("Location", Input::new(&form.location).aria_label("Event location").into_any_element()))
            .when(!caldav,|d|d.child(field(
                "Guests",
                v_flex()
                    .gap(px(6.))
                    .child(Input::new(&form.guests))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .children(form.availability.iter().map(|(email, busy)| {
                                let (label, color, ic) = match busy {
                                    Some(true) => ("busy", p.error, "circle-x"),
                                    Some(false) => ("free", p.success, "circle-check"),
                                    None => ("unknown", p.muted, "circle"),
                                };
                                h_flex().items_center().gap(px(4.)).px(px(7.)).py(px(2.)).rounded(px(5.)).bg(p.chip).text_size(crate::ui::ui_px(11.)).child(icon(ic).size(px(12.)).text_color(color)).child(format!("{email} · {label}"))
                            }))
                            .child(
                                Button::new("check-availability")
                                    .ghost()
                                    .xsmall()
                                    .icon(icon("calendar-search").size(px(13.)))
                                    .label(if form.checking { "Checking…" } else { "Check availability" })
                                    .on_click(cx.listener(|this, _, window, cx| this.check_availability(window, cx))),
                            ),
                    )
                    .into_any_element(),
            )))
            .when(!caldav,|d|d.child(h_flex().items_center().gap(px(10.)).child(Switch::new("add-meet").checked(form.add_meet).label("Add a Google Meet link").on_click(cx.listener(|this, checked: &bool, _w, cx| {
                if let Some(f) = this.new_event.as_mut() {
                    f.add_meet = *checked;
                }
                cx.notify();
            })))))
            .when(form.editing.is_some() && form.scope != RecurrenceScope::This, |d| {
                d.child(h_flex().items_center().gap(px(6.)).text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(icon("repeat").size(px(13.))).child(format!("Applies to: {}", form.scope.label().to_lowercase())))
            })
            .when(form.duplicate_of.as_ref().is_some_and(|e| e.is_recurring_instance()), |d| {
                d.child(h_flex().items_center().gap(px(6.)).text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(icon("repeat").size(px(13.))).child("Copies this occurrence. The copy won’t repeat."))
            })
            .child(field("Description", div().h(px(120.)).child(Textarea::new(&form.description).h_full()).into_any_element()))
            .overflow_y_scrollbar();
        // Outside the scrolling part, so Save and a save error are always in view.
        let footer = v_flex()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(14.))
            .border_t_1()
            .border_color(p.divider)
            .children(form.error.clone().map(|e| h_flex().gap(px(6.)).items_center().text_size(crate::ui::ui_px(12.)).text_color(p.error).child(icon("circle-alert").size(px(14.)).text_color(p.error)).child(e)))
            .child(h_flex().gap(px(8.)).child(Button::new("save-event").primary().label("Save").tooltip(self.tooltip_with_hint("Save event", ShortcutAction::SaveCalendarEvent)).on_click(cx.listener(|this, _, window, cx| this.save_new_event(window, cx)))).child(Button::new("discard-event").ghost().label("Cancel").on_click(cx.listener(|this, _, window, cx| this.cancel_new_event(window, cx)))));
        v_flex().size_full().child(heading).child(fields).child(footer).into_any_element()
    }

    /// The event form as a modal, for an event dragged out in the grid. A click outside does
    /// nothing, so a stray click can't lose what was typed; Esc, Cancel and the close button do.
    pub(crate) fn render_event_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        div()
            .id("new-event-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui_kit::black().opacity(if p.is_dark() { 0.55 } else { 0.3 }))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("new-event-modal")
                    .w(px(480.))
                    .max_w(relative(0.94))
                    .h(px(760.))
                    .max_h(relative(0.92))
                    .rounded(px(12.))
                    .overflow_hidden()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.divider)
                    .shadow_lg()
                    .child(self.render_new_event(cx)),
            )
            .into_any_element()
    }

    /// An event's details as a modal, opened by double-clicking it. It covers the toolbar, so it
    /// carries the event's actions itself. Nothing can be lost here, so a click outside closes it.
    pub(crate) fn render_event_details_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let Some(e) = self.event_in_modal() else { return div().into_any_element() };
        let can_edit = self.can_edit_calendar_event(e);
        let action = |name: &'static str, label: &'static str, run: fn(&mut MailWindow, EventId, &mut Window, &mut Context<MailWindow>), cx: &mut Context<Self>| {
            let id = e.id.clone();
            Button::new(name).small().ghost().label(label).on_click(cx.listener(move |this, _, window, cx| run(this, id.clone(), window, cx)))
        };
        let footer = h_flex()
            .flex_none()
            .justify_end()
            .gap(px(6.))
            .px(px(20.))
            .py(px(12.))
            .border_t_1()
            .border_color(p.divider)
            .when(can_edit, |d| d.child(action("modal-delete-event", "Delete", Self::request_delete_event, cx)))
            .child(action("modal-duplicate-event", "Duplicate…", Self::duplicate_event, cx))
            .when(can_edit, |d| d.child(action("modal-edit-event", "Edit…", Self::request_edit_event, cx)));
        let size = self.cal_modal_size;
        // A press here is not a press on the overlay, so letting go outside the modal doesn't
        // count as a click outside it.
        let handle = |name: &'static str, width: bool, height: bool, cursor: CursorStyle, cx: &mut Context<Self>| {
            div().id(name).absolute().occlude().cursor(cursor).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.cal_modal_resize = Some(EventModalResize { width, height, cursor });
                    cx.notify();
                }),
            )
        };
        let (out, thick, corner) = (px(-4.), px(6.), px(12.));
        div()
            .id("event-details-overlay")
            .track_focus(&self.cal_modal_focus)
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui_kit::black().opacity(if p.is_dark() { 0.55 } else { 0.3 }))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, window, cx| this.close_event_details(window, cx)))
            .child(
                v_flex()
                    .id("event-details-modal")
                    .relative()
                    .w(size.width)
                    .max_w(relative(MODAL_MAX_WIDTH))
                    .when_some(size.height, |d, height| d.h(height))
                    .max_h(relative(MODAL_MAX_HEIGHT))
                    .rounded(px(12.))
                    .occlude()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.divider)
                    .shadow_lg()
                    .child(self.render_event_detail(e, cx).when(size.height.is_some(), |d| d.flex_1()).min_h_0().overflow_hidden())
                    .child(footer)
                    // The handles reach past the modal's edge, so it can't clip its overflow, and
                    // they barely overlap the scrollbar. Corners come last, to sit above the edges.
                    .child(handle("modal-resize-top", false, true, CursorStyle::ResizeUpDown, cx).top(out).left_0().right_0().h(thick))
                    .child(handle("modal-resize-bottom", false, true, CursorStyle::ResizeUpDown, cx).bottom(out).left_0().right_0().h(thick))
                    .child(handle("modal-resize-left", true, false, CursorStyle::ResizeLeftRight, cx).left(out).top_0().bottom_0().w(thick))
                    .child(handle("modal-resize-right", true, false, CursorStyle::ResizeLeftRight, cx).right(out).top_0().bottom_0().w(thick))
                    .child(handle("modal-resize-top-left", true, true, CursorStyle::ResizeUpLeftDownRight, cx).top(out).left(out).size(corner))
                    .child(handle("modal-resize-top-right", true, true, CursorStyle::ResizeUpRightDownLeft, cx).top(out).right(out).size(corner))
                    .child(handle("modal-resize-bottom-left", true, true, CursorStyle::ResizeUpRightDownLeft, cx).bottom(out).left(out).size(corner))
                    .child(handle("modal-resize-bottom-right", true, true, CursorStyle::ResizeUpLeftDownRight, cx).bottom(out).right(out).size(corner)),
            )
            // Moves only reach what's under the pointer, and shrinking brings it inside the modal.
            // This covers the window for the length of the drag, and holds the resize cursor.
            .when_some(self.cal_modal_resize, |d, resize| {
                d.child(
                    div()
                        .id("event-modal-resizing")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .cursor(resize.cursor)
                        .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, window, cx| {
                            if e.dragging() {
                                this.cal_modal_size = this.cal_modal_size.dragged_to(resize, e.position, window.viewport_size());
                            } else {
                                // The button came up outside the window: the drag is over.
                                this.cal_modal_resize = None;
                            }
                            cx.notify();
                        }))
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.cal_modal_resize = None;
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }
}

/// The event modal's limits. Its details scroll, so the minimums only need to keep the title, the
/// close button and the footer in view. The maximums are fractions of the window.
const MODAL_MIN_WIDTH: f32 = 360.;
const MODAL_MIN_HEIGHT: f32 = 240.;
const MODAL_MAX_WIDTH: f32 = 0.94;
const MODAL_MAX_HEIGHT: f32 = 0.88;

/// How long a first click holds the side panel back. Linux counts a second press within 400 ms of
/// the first as a double click, and this runs from the release of the first.
const PANEL_WAIT: std::time::Duration = std::time::Duration::from_millis(350);

/// A second click in place. Pressing a second time and dragging is a move, not a double click.
pub(super) fn is_double_click(click: &ClickEvent) -> bool {
    let in_place = match click {
        ClickEvent::Mouse(m) => {
            let moved = m.up.position - m.down.position;
            f32::from(moved.x).abs() <= 4. && f32::from(moved.y).abs() <= 4.
        }
        _ => true,
    };
    click.click_count() >= 2 && in_place
}

/// What to ask before deleting an event that has guests.
fn delete_question(title: &str, scope: RecurrenceScope, guests: usize) -> (String, String) {
    let message = match scope {
        RecurrenceScope::This => format!("Delete “{title}”?"),
        RecurrenceScope::Following => format!("Delete “{title}” and the following occurrences?"),
        RecurrenceScope::All => format!("Delete every occurrence of “{title}”?"),
    };
    let told = if guests == 1 { "Its guest will be emailed a cancellation.".to_owned() } else { format!("Its {guests} guests will be emailed a cancellation.") };
    (message, format!("{told} This can’t be undone."))
}

/// An event's guests as the form's guest field shows them, without you.
/// How many guests the event details list before "+N more".
const GUESTS_SHOWN: usize = 12;

/// How many of `total` guests to list. One more than the limit is listed rather than replaced
/// by "+1 more", which would take the same room.
fn visible_guests(total: usize, expanded: bool) -> usize {
    if expanded || total <= GUESTS_SHOWN + 1 {
        total
    } else {
        GUESTS_SHOWN
    }
}

fn guest_text(attendees: &[Attendee]) -> String {
    attendees.iter().filter(|a| !a.is_self).map(|a| a.email.clone()).collect::<Vec<_>>().join(", ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedGuest {
    address: Address,
    primary: String,
    secondary_email: Option<String>,
    role: Option<&'static str>,
    response_label: &'static str,
}

fn non_email_name(candidate: Option<&str>, email: &str) -> Option<String> {
    let trimmed = candidate?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(email.trim()) {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Resolves a calendar guest's full name and email from Contacts, the event attendee/organizer
/// records, and the user's own accounts — falling back to the full email address rather than
/// truncating to the local-part before `@`.
fn resolved_guest(
    attendee: &Attendee,
    organizer: Option<&Address>,
    contact: Option<&Contact>,
    accounts: &[Account],
) -> ResolvedGuest {
    let email = attendee.email.trim().to_owned();
    let full_name = contact
        .and_then(Contact::known_name)
        .and_then(|n| non_email_name(Some(&n), &email))
        .or_else(|| non_email_name(attendee.name.as_deref(), &email))
        .or_else(|| {
            organizer
                .filter(|o| o.email.eq_ignore_ascii_case(&email))
                .and_then(|o| non_email_name(o.name.as_deref(), &email))
        })
        .or_else(|| {
            accounts
                .iter()
                .find(|a| a.email.eq_ignore_ascii_case(&email))
                .and_then(|a| non_email_name(Some(&a.display_name), &email))
        });
    let (primary, secondary_email) = match &full_name {
        Some(name) => (name.clone(), (!email.is_empty()).then(|| email.clone())),
        None => (email.clone(), None),
    };
    let role = if attendee.is_organizer {
        Some("Organizer")
    } else if attendee.optional {
        Some("Optional")
    } else {
        None
    };
    let response_label = match attendee.response {
        ResponseStatus::Accepted => "Accepted",
        ResponseStatus::Declined => "Declined",
        ResponseStatus::Tentative => "Tentative",
        ResponseStatus::NeedsAction => "Awaiting response",
    };
    ResolvedGuest {
        address: Address { name: full_name, email },
        primary,
        secondary_email,
        role,
        response_label,
    }
}

/// Heading for the guest section: total count plus a concise response breakdown.
fn guest_summary_label(attendees: &[Attendee]) -> String {
    let total = attendees.len();
    let noun = if total == 1 { "guest" } else { "guests" };
    let mut accepted = 0usize;
    let mut tentative = 0usize;
    let mut declined = 0usize;
    let mut awaiting = 0usize;
    for a in attendees {
        match a.response {
            ResponseStatus::Accepted => accepted += 1,
            ResponseStatus::Tentative => tentative += 1,
            ResponseStatus::Declined => declined += 1,
            ResponseStatus::NeedsAction => awaiting += 1,
        }
    }
    let mut parts = Vec::new();
    if accepted > 0 { parts.push(format!("{accepted} accepted")); }
    if tentative > 0 { parts.push(format!("{tentative} tentative")); }
    if declined > 0 { parts.push(format!("{declined} declined")); }
    if awaiting > 0 { parts.push(format!("{awaiting} awaiting")); }
    if parts.is_empty() {
        format!("{total} {noun}")
    } else {
        format!("{total} {noun} · {}", parts.join(", "))
    }
}

/// Greedy lane assignment for overlapping timed events (sorted by start). Returns
/// `(lane, lanes_in_cluster)` per event.
fn assign_lanes(events: &[&Event]) -> Vec<(usize, usize)> {
    let mut result = vec![(0usize, 1usize); events.len()];
    let mut i = 0;
    while i < events.len() {
        // Find the cluster of transitively overlapping events starting at i.
        let mut cluster_end = events[i].end;
        let mut j = i + 1;
        while j < events.len() && events[j].start < cluster_end {
            cluster_end = cluster_end.max(events[j].end);
            j += 1;
        }
        let mut lane_ends: Vec<i64> = Vec::new();
        for k in i..j {
            let e = events[k];
            let lane = match lane_ends.iter().position(|&end| end <= e.start) {
                Some(l) => {
                    lane_ends[l] = e.end;
                    l
                }
                None => {
                    lane_ends.push(e.end);
                    lane_ends.len() - 1
                }
            };
            result[k].0 = lane;
        }
        for k in i..j {
            result[k].1 = lane_ends.len();
        }
        i = j;
    }
    result
}

/// The attendee list after editing the guest field: known guests keep their responses, new
/// ones start as "needs action", and the owner is listed as organizer when there are guests.
fn merge_guests(existing: &[Attendee], guests: &[Address], owner: &Address) -> Vec<Attendee> {
    let mut out: Vec<Attendee> = Vec::new();
    for g in guests {
        if g.email.eq_ignore_ascii_case(&owner.email) {
            continue;
        }
        match existing.iter().find(|a| a.email.eq_ignore_ascii_case(&g.email)) {
            Some(a) => out.push(a.clone()),
            None => out.push(Attendee { email: g.email.clone(), name: g.name.clone(), response: ResponseStatus::NeedsAction, is_self: false, is_organizer: false, optional: false }),
        }
    }
    if out.is_empty() {
        return existing.iter().filter(|a| a.is_self).cloned().collect();
    }
    let me = existing.iter().find(|a| a.is_self).cloned().unwrap_or(Attendee { email: owner.email.clone(), name: owner.name.clone(), response: ResponseStatus::Accepted, is_self: true, is_organizer: true, optional: false });
    out.insert(0, me);
    out
}

#[cfg(test)]
mod calendar_drag_tests {
    use super::{delete_question, guest_summary_label, guest_text, is_double_click, resolved_guest, visible_guests, CalDrag, CalRangeDrag, DragMode, EventModalResize, EventModalSize, HOUR_PX};
    use gpui_kit::{point, px, size, ClickEvent, CursorStyle, MouseClickEvent, MouseDownEvent, MouseUpEvent};
    use overlook_core::{tz, Account, AccountId, Attendee, Contact, EventId, ProviderKind, RecurrenceScope, ResponseStatus};

    fn click(count: usize, moved: f32) -> ClickEvent {
        ClickEvent::Mouse(MouseClickEvent {
            down: MouseDownEvent { position: point(px(100.), px(100.)), click_count: count, ..Default::default() },
            up: MouseUpEvent { position: point(px(100.), px(100. + moved)), click_count: count, ..Default::default() },
        })
    }

    #[test]
    fn a_dragged_modal_edge_follows_the_pointer_within_limits() {
        let window = size(px(1000.), px(800.));
        let sides = EventModalResize { width: true, height: false, cursor: CursorStyle::ResizeLeftRight };
        let corner = EventModalResize { width: true, height: true, cursor: CursorStyle::ResizeUpLeftDownRight };
        let start = EventModalSize::default();

        let wider = start.dragged_to(sides, point(px(850.), px(1.)), window);
        assert_eq!(wider, EventModalSize { width: px(700.), height: None }, "the height keeps fitting the event");
        assert_eq!(start.dragged_to(sides, point(px(150.), px(1.)), window).width, px(700.), "the left edge works the same");

        let both = start.dragged_to(corner, point(px(800.), px(600.)), window);
        assert_eq!(both, EventModalSize { width: px(600.), height: Some(px(400.)) });

        let smallest = start.dragged_to(corner, point(px(500.), px(400.)), window);
        assert_eq!(smallest, EventModalSize { width: px(360.), height: Some(px(240.)) });
        let largest = start.dragged_to(corner, point(px(5000.), px(5000.)), window);
        assert_eq!(largest, EventModalSize { width: px(940.), height: Some(px(704.)) });

        let tiny = start.dragged_to(corner, point(px(100.), px(100.)), size(px(200.), px(200.)));
        assert_eq!(tiny, EventModalSize { width: px(188.), height: Some(px(176.)) }, "it still fits a tiny window");
    }

    #[test]
    fn only_a_second_click_in_place_is_a_double_click() {
        assert!(!is_double_click(&click(1, 0.)));
        assert!(is_double_click(&click(2, 0.)));
        assert!(is_double_click(&click(2, 3.)), "a hand isn't perfectly still");
        assert!(!is_double_click(&click(2, 30.)), "a second press that drags moves the event");
    }

    #[test]
    fn long_guest_lists_stop_at_twelve_unless_expanded() {
        assert_eq!(visible_guests(5, false), 5);
        assert_eq!(visible_guests(13, false), 13, "one more is listed rather than '+1 more'");
        assert_eq!(visible_guests(14, false), 12);
        assert_eq!(visible_guests(20, false), 12);
        assert_eq!(visible_guests(20, true), 20);
    }

    #[test]
    fn deleting_with_guests_says_what_will_happen() {
        let (message, detail) = delete_question("Standup", RecurrenceScope::This, 1);
        assert_eq!(message, "Delete “Standup”?");
        assert_eq!(detail, "Its guest will be emailed a cancellation. This can’t be undone.");
        let (message, detail) = delete_question("Standup", RecurrenceScope::All, 3);
        assert_eq!(message, "Delete every occurrence of “Standup”?");
        assert!(detail.starts_with("Its 3 guests"));
        assert_eq!(delete_question("Standup", RecurrenceScope::Following, 2).0, "Delete “Standup” and the following occurrences?");
    }

    #[test]
    fn dragging_out_time_covers_the_quarter_hours_it_touches() {
        let at = |minutes: f32| minutes / 60. * HOUR_PX;
        let range = |from: f32, to: f32| CalRangeDrag { day: 0, anchor_y: at(from), y: at(to) }.minutes();
        assert_eq!(range(545., 610.), (540, 615));
        assert_eq!(range(610., 545.), (540, 615), "upward drags too");
        assert_eq!(range(540., 600.), (540, 600), "exact marks stay");
        assert_eq!(range(541., 542.), (540, 555), "at least one quarter hour");
        assert_eq!(range(1430., 2000.), (1425, 1440), "stops at the end of the day");
        assert_eq!(range(1440., 1440.), (1425, 1440));
        assert_eq!(range(-50., 20.), (0, 30), "stops at the start of the day");
    }

    #[test]
    fn a_press_without_movement_is_not_a_drag() {
        assert!(!CalRangeDrag { day: 0, anchor_y: 100., y: 102. }.moved());
        assert!(CalRangeDrag { day: 0, anchor_y: 100., y: 96. }.moved());
    }

    #[test]
    fn the_guest_field_leaves_you_out() {
        let attendee = |email: &str, is_self| Attendee { email: email.into(), name: None, response: ResponseStatus::Accepted, is_self, is_organizer: is_self, optional: false };
        assert_eq!(guest_text(&[attendee("me@example.com", true), attendee("a@example.com", false), attendee("b@example.com", false)]), "a@example.com, b@example.com");
        assert_eq!(guest_text(&[attendee("me@example.com", true)]), "");
    }

    #[test]
    fn dragging_between_days_preserves_wall_clock_time_across_dst() {
        // Also run in a separate TZ=Europe/Berlin process to exercise both transitions.
        for date in ["2026-03-28", "2026-10-24"] {
            let start = tz::date_start(tz::parse_date(date).unwrap()) + 9 * 3_600_000;
            let mut drag = CalDrag { event_id: EventId::from("drag-test"), mode: DragMode::Move,
                origin_y: 0., origin_day: 0, day_offset: 1, dy: 0., start,
                end: start + 3_600_000, moved: true };
            let (moved, end) = drag.proposed();
            assert_eq!(tz::minutes_into_day(moved), tz::minutes_into_day(start));
            assert_eq!(tz::local_date(moved), tz::local_date(tz::add_days(start, 1)));
            assert_eq!(end - moved, 3_600_000);
            drag.start = moved;
            drag.end = end;
            drag.day_offset = -1;
            assert_eq!(drag.proposed(), (start, start + 3_600_000));
        }
    }

    #[test]
    fn resolved_guest_prefers_full_name_and_keeps_full_email_fallback() {
        let attendee = |email: &str, name: Option<&str>, response| Attendee {
            email: email.into(),
            name: name.map(str::to_owned),
            response,
            is_self: false,
            is_organizer: false,
            optional: false,
        };
        let contact = Contact {
            id: "c1".into(),
            name: Some("Maya Chen".into()),
            email: "mchen@northstar.example".into(),
            in_address_book: true,
            ..Default::default()
        };
        let acct = Account {
            id: AccountId::from("a1"),
            provider: ProviderKind::Sample,
            display_name: "Jason Alexander".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };

        // Contact full name wins over bare email (even when attendee.name is None).
        let from_contact = resolved_guest(
            &attendee("mchen@northstar.example", None, ResponseStatus::Accepted),
            None,
            Some(&contact),
            &[acct.clone()],
        );
        assert_eq!(from_contact.primary, "Maya Chen");
        assert_eq!(from_contact.secondary_email.as_deref(), Some("mchen@northstar.example"));
        assert_eq!(from_contact.address.name.as_deref(), Some("Maya Chen"));
        assert_eq!(from_contact.response_label, "Accepted");

        // Unknown guest with no name (or name == email) keeps full email, not vague local-part.
        let unknown = resolved_guest(
            &attendee("jsmith@acme.example", Some("jsmith@acme.example"), ResponseStatus::NeedsAction),
            None,
            None,
            &[acct.clone()],
        );
        assert_eq!(unknown.primary, "jsmith@acme.example");
        assert_eq!(unknown.secondary_email, None);
        assert_eq!(unknown.response_label, "Awaiting response");

        // Own account resolves full display name even if not in contacts.
        let self_guest = resolved_guest(
            &attendee("jason@example.com", None, ResponseStatus::Accepted),
            None,
            None,
            &[acct],
        );
        assert_eq!(self_guest.primary, "Jason Alexander");
        assert_eq!(self_guest.secondary_email.as_deref(), Some("jason@example.com"));

        // Guest summary gives clear count + breakdown.
        assert_eq!(
            guest_summary_label(&[
                attendee("a@x.test", None, ResponseStatus::Accepted),
                attendee("b@x.test", None, ResponseStatus::Tentative),
                attendee("c@x.test", None, ResponseStatus::NeedsAction),
            ]),
            "3 guests · 1 accepted, 1 tentative, 1 awaiting"
        );
    }
}

#[cfg(test)]
mod calendar_multi_account_tests {
    use super::{
        can_edit_event_for_account, create_event_in_store, default_destination_calendar,
        delete_event_in_store, destination_calendar_button_label, load_calendar_enabled_accounts,
        load_calendar_view, move_event_in_store, resolve_account_calendar_colors,
        resolve_subscription_calendar_colors, respond_to_event_in_store,
        save_calendar_enabled_accounts, save_event_edit_in_store, source_calendar_info,
        source_subscription_info, toggle_calendar_visibility_in_store, ACCOUNT_CALENDAR_COLORS,
    };
    use overlook_core::*;
    use overlook_store::Store;
    use std::collections::{BTreeSet, HashMap};
    use std::path::PathBuf;

    fn temp_db(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "overlook-cal-multi-{label}-{}.sqlite",
            CalendarConnectionId::generate()
        ))
    }

    fn make_account(id: &str, provider: ProviderKind, name: &str, email: &str) -> Account {
        Account {
            id: AccountId::from(id),
            provider,
            display_name: name.into(),
            email: email.into(),
            created_at: 1,
        }
    }

    fn make_calendar(id: &str, account: &AccountId, name: &str, color: &str, primary: bool, can_edit: bool, visible: bool) -> Calendar {
        Calendar {
            id: CalendarId(id.into()),
            account_id: account.clone(),
            provider_id: Some(ProviderId(id.into())),
            name: name.into(),
            color: Some(color.into()),
            is_primary: primary,
            can_edit,
            visible,
            sort_order: 0,
            default_reminders: vec![10],
        }
    }

    fn make_event(id: &str, account: &AccountId, calendar: &CalendarId, title: &str, start: i64, end: i64, organizer: Option<Address>) -> Event {
        Event {
            id: EventId(id.into()),
            account_id: account.clone(),
            calendar_id: calendar.clone(),
            provider_id: Some(ProviderId(format!("pid-{id}"))),
            ical_uid: None,
            summary: title.into(),
            description: None,
            location: None,
            start,
            end,
            all_day: false,
            status: EventStatus::Confirmed,
            organizer,
            attendees: Vec::new(),
            html_link: None,
            conference_url: None,
            recurring_event_id: None,
            updated: 1,
            event_type: None,
            color: None,
            reminders: None,
            original_start: None,
            wants_conference: false,
            pending: false,
        }
    }

    fn install_caldav(
        store: &Store,
        account: &Account,
        cal_name: &str,
        event_title: &str,
        start: i64,
        end: i64,
        tz_key: &str,
    ) -> (CalendarConnection, CalendarId, EventId) {
        let conn = CalendarConnection {
            id: CalendarConnectionId::generate(),
            account_id: account.id.clone(),
            settings: CalDavSettings {
                server_url: "https://caldav.fastmail.com/".into(),
                username: account.email.clone(),
                credential_source: CalendarCredentialSource::Separate,
            },
            enabled: true,
            generation: 1,
        };
        let cal_id = CalendarId(format!("caldav:{}:primary", conn.id));
        let ev_id = EventId(format!("{}:ev-1", cal_id.0));
        let cal = make_calendar(&cal_id.0, &account.id, cal_name, "#7bd148", true, true, true);
        let ev = make_event(&ev_id.0, &account.id, &cal_id, event_title, start, end, None);
        let snapshot = CalDavSnapshot {
            from: start - 7_200_000,
            to: end + 7_200_000,
            timezone: tz_key.into(),
            calendars: vec![CalDavCalendarSnapshot {
                calendar: cal,
                resources: vec![CalDavResource {
                    href: "/cal/ev-1.ics".into(),
                    etag: "etag-1".into(),
                    icalendar: "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-1@test\r\nSUMMARY:Fastmail Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n".into(),
                    events: vec![ev],
                }],
            }],
        };
        store.reserve_caldav_setup(&account.id, &conn.id).unwrap();
        store.install_caldav_connection(&conn, None, &snapshot).unwrap();
        (conn, cal_id, ev_id)
    }

    #[test]
    fn calendar_enabled_accounts_defaults_to_active_and_persists() {
        let path = temp_db("enabled-persist");
        let work = make_account("acct-work", ProviderKind::Gmail, "Work", "work@example.com");
        let personal = make_account("acct-personal", ProviderKind::Gmail, "Personal", "me@example.com");
        let accounts = vec![work.clone(), personal.clone()];

        {
            let store = Store::open(&path).unwrap();
            // Default checks ONLY the current active account.
            assert_eq!(
                load_calendar_enabled_accounts(&store, &accounts, &work.id),
                BTreeSet::from([work.id.clone()])
            );

            // Persist checking both accounts.
            save_calendar_enabled_accounts(&store, &BTreeSet::from([work.id.clone(), personal.id.clone()]));
        }

        {
            let store = Store::open(&path).unwrap();
            assert_eq!(
                load_calendar_enabled_accounts(&store, &accounts, &work.id),
                BTreeSet::from([work.id.clone(), personal.id.clone()])
            );

            // Persist checking only personal; if personal is later removed, falls back to active.
            save_calendar_enabled_accounts(&store, &BTreeSet::from([personal.id.clone()]));
        }

        {
            let store = Store::open(&path).unwrap();
            assert_eq!(
                load_calendar_enabled_accounts(&store, &accounts, &work.id),
                BTreeSet::from([personal.id.clone()])
            );
            assert_eq!(
                load_calendar_enabled_accounts(&store, &[work.clone()], &work.id),
                BTreeSet::from([work.id.clone()])
            );
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn account_calendar_colors_assign_distinct_defaults_and_respect_custom_overrides() {
        let a1 = make_account("acct-1", ProviderKind::Gmail, "Work", "work@example.com");
        let a2 = make_account("acct-2", ProviderKind::Gmail, "Personal", "me@example.com");
        let a3 = make_account("acct-3", ProviderKind::Imap, "Fastmail", "me@fastmail.com");
        let accounts = vec![a1.clone(), a2.clone(), a3.clone()];

        // Out of the box, each account gets a distinct default color from the palette.
        let defaults = resolve_account_calendar_colors(&accounts, &HashMap::new());
        assert_eq!(defaults[&a1.id], ACCOUNT_CALENDAR_COLORS[0].1);
        assert_eq!(defaults[&a2.id], ACCOUNT_CALENDAR_COLORS[1].1);
        assert_eq!(defaults[&a3.id], ACCOUNT_CALENDAR_COLORS[2].1);
        assert_ne!(defaults[&a1.id], defaults[&a2.id]);
        assert_ne!(defaults[&a2.id], defaults[&a3.id]);

        // If account 1 picks account 2's default color, account 2 automatically avoids colliding.
        let mut prefs = HashMap::new();
        prefs.insert(
            a1.id.clone(),
            AccountPrefs {
                calendar_color: Some(ACCOUNT_CALENDAR_COLORS[1].1.to_lowercase()),
                ..Default::default()
            },
        );
        let customized = resolve_account_calendar_colors(&accounts, &prefs);
        assert_eq!(customized[&a1.id], ACCOUNT_CALENDAR_COLORS[1].1);
        assert_ne!(customized[&a2.id], customized[&a1.id]);
        assert_ne!(customized[&a3.id], customized[&a1.id]);
        assert_ne!(customized[&a3.id], customized[&a2.id]);
    }

    #[test]
    fn all_calendars_combines_visible_google_and_enabled_caldav_and_respects_toggles() {
        let path = temp_db("combined-visibility");
        let store = Store::open(&path).unwrap();
        let gmail = make_account("acct-gmail", ProviderKind::Gmail, "Work", "work@gmail.com");
        let fastmail = make_account("acct-fm", ProviderKind::Imap, "Fastmail", "me@fastmail.com");
        let disabled_imap = make_account("acct-disabled", ProviderKind::Imap, "Old", "old@imap.example");
        store.upsert_account(&gmail).unwrap();
        store.upsert_account(&fastmail).unwrap();
        store.upsert_account(&disabled_imap).unwrap();

        let t0 = 1_700_000_000_000i64;
        let t1 = t0 + 3_600_000;
        let t2 = t0 + 7_200_000;
        let from = t0 - 3_600_000;
        let to = t2 + 3_600_000;
        let tz_key = "UTC";

        // Gmail: 1 visible calendar, 1 hidden calendar.
        let g_vis = make_calendar("g-vis", &gmail.id, "Work Primary", "#4285f4", true, true, true);
        let g_hid = make_calendar("g-hid", &gmail.id, "Hidden Holidays", "#f6bf26", false, false, false);
        store.replace_calendars(&gmail.id, &[g_vis.clone(), g_hid.clone()]).unwrap();
        store.upsert_events(&[
            make_event("ev-g-1", &gmail.id, &g_vis.id, "Gmail Standup", t0, t1, Some(Address::named("Work", "work@gmail.com"))),
            make_event("ev-g-hidden", &gmail.id, &g_hid.id, "Hidden Holiday", t0, t1, None),
        ]).unwrap();

        // Fastmail: enabled CalDAV connection + visible calendar.
        let (_conn, fm_cal_id, fm_ev_id) = install_caldav(&store, &fastmail, "Personal CalDAV", "Dentist", t1, t2, tz_key);

        // Disabled CalDAV account: install then disable connection -> must NOT appear!
        let (disabled_conn, _, _) = install_caldav(&store, &disabled_imap, "Disabled CalDAV", "Ghost Event", t0, t1, tz_key);
        store
            .save_calendar_connection(&disabled_imap.id, &disabled_conn.settings, false, Some(disabled_conn.generation))
            .unwrap();

        let all_accounts = vec![gmail.clone(), fastmail.clone(), disabled_imap.clone()];

        // Only the active account (gmail) checked -> sidebar still lists ALL registered accounts'
        // calendars (gmail + fastmail), while events come ONLY from gmail!
        let only_gmail = load_calendar_view(
            &store,
            &all_accounts,
            &BTreeSet::from([gmail.id.clone()]),
            from,
            to,
            tz_key,
            true,
        );
        assert_eq!(only_gmail.calendars.len(), 3);
        assert!(only_gmail.calendars.iter().any(|c| c.id == g_vis.id));
        assert!(only_gmail.calendars.iter().any(|c| c.id == g_hid.id));
        assert!(only_gmail.calendars.iter().any(|c| c.id == fm_cal_id));
        assert_eq!(
            only_gmail.events.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(),
            vec!["Gmail Standup"]
        );

        // Checking Fastmail too brings its events into the view alongside Gmail's!
        let both_enabled = BTreeSet::from([gmail.id.clone(), fastmail.id.clone(), disabled_imap.id.clone()]);
        let combined = load_calendar_view(&store, &all_accounts, &both_enabled, from, to, tz_key, true);
        let titles: Vec<&str> = combined.events.iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(titles, vec!["Gmail Standup", "Dentist"]);
        assert!(combined.caldav_uncached_accounts.is_empty());

        // Toggle visibility of Fastmail's calendar off: persists and hides ONLY Fastmail's event!
        toggle_calendar_visibility_in_store(&store, &fastmail.id, &fm_cal_id, false).unwrap();
        let after_hide = load_calendar_view(&store, &all_accounts, &both_enabled, from, to, tz_key, true);
        assert_eq!(after_hide.events.len(), 1);
        assert_eq!(after_hide.events[0].summary, "Gmail Standup");
        assert!(!after_hide.calendars.iter().find(|c| c.id == fm_cal_id).unwrap().visible);

        // Toggle back on and verify reopening store preserves visibility.
        toggle_calendar_visibility_in_store(&store, &fastmail.id, &fm_cal_id, true).unwrap();
        let reopened = Store::open(&path).unwrap();
        let reloaded = load_calendar_view(&reopened, &all_accounts, &both_enabled, from, to, tz_key, true);
        assert!(reloaded.events.iter().any(|e| e.id == fm_ev_id));

        // CalDAV timezone mismatch hides ONLY that account's CalDAV events, keeping Gmail events intact!
        let tz_mismatch = load_calendar_view(&reopened, &all_accounts, &both_enabled, from, to, "America/New_York", true);
        assert_eq!(tz_mismatch.events.len(), 1);
        assert_eq!(tz_mismatch.events[0].summary, "Gmail Standup");
        assert_eq!(tz_mismatch.caldav_uncached_accounts, vec![fastmail.id.clone()]);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn owning_account_routing_for_edit_move_delete_rsvp_and_create() {
        let path = temp_db("owning-account-routing");
        let store = Store::open(&path).unwrap();
        let acct_a = make_account("acct-a", ProviderKind::Gmail, "Alice Work", "alice@work.example");
        let acct_b = make_account("acct-b", ProviderKind::Gmail, "Alice Personal", "alice@personal.example");
        store.upsert_account(&acct_a).unwrap();
        store.upsert_account(&acct_b).unwrap();

        let cal_a = make_calendar("cal-a", &acct_a.id, "Work", "#4285f4", true, true, true);
        let cal_b = make_calendar("cal-b", &acct_b.id, "Personal", "#0b8043", true, true, true);
        store.replace_calendars(&acct_a.id, &[cal_a.clone()]).unwrap();
        store.replace_calendars(&acct_b.id, &[cal_b.clone()]).unwrap();

        let t0 = 1_700_000_000_000i64;
        let t1 = t0 + 3_600_000;
        let mut ev_b = make_event(
            "ev-b-1",
            &acct_b.id,
            &cal_b.id,
            "Personal Dinner",
            t0,
            t1,
            Some(Address::named("Alice Personal", "alice@personal.example")),
        );
        let mut invite_b = make_event(
            "ev-b-invite",
            &acct_b.id,
            &cal_b.id,
            "Book Club",
            t0 + 7_200_000,
            t1 + 7_200_000,
            Some(Address::named("Host", "host@club.example")),
        );
        invite_b.attendees.push(Attendee {
            email: acct_b.email.clone(),
            name: Some(acct_b.display_name.clone()),
            response: ResponseStatus::NeedsAction,
            is_self: true,
            is_organizer: false,
            optional: false,
        });
        store.upsert_events(&[ev_b.clone(), invite_b.clone()]).unwrap();

        // Even if acct_a is the "active" account, acct_b's event is editable under acct_b's email.
        assert!(can_edit_event_for_account(&ev_b, Some(&cal_b), &acct_b.email));
        assert!(!can_edit_event_for_account(&ev_b, Some(&cal_b), &acct_a.email));
        assert!(!can_edit_event_for_account(&invite_b, Some(&cal_b), &acct_b.email));

        // 1. Edit acct_b's event -> routed to acct_b, 0 ops on acct_a.
        ev_b.summary = "Personal Dinner (Updated)".into();
        let edited_acct = save_event_edit_in_store(&store, &ev_b, RecurrenceScope::This).unwrap();
        assert_eq!(edited_acct, acct_b.id);
        assert_eq!(store.event(&ev_b.id).unwrap().unwrap().summary, "Personal Dinner (Updated)");
        assert!(store.pending_operations(&acct_a.id).unwrap().is_empty());
        assert_eq!(store.pending_operations(&acct_b.id).unwrap().len(), 1);

        // 2. Drag-move acct_b's event -> routed to acct_b, 0 ops on acct_a.
        ev_b.start += 1_800_000;
        ev_b.end += 1_800_000;
        let moved_acct = move_event_in_store(&store, &ev_b).unwrap();
        assert_eq!(moved_acct, acct_b.id);
        assert_eq!(store.event(&ev_b.id).unwrap().unwrap().start, t0 + 1_800_000);
        assert!(store.pending_operations(&acct_a.id).unwrap().is_empty());
        assert_eq!(store.pending_operations(&acct_b.id).unwrap().len(), 2);

        // 3. RSVP on acct_b's invitation -> routed to acct_b, 0 ops on acct_a.
        let rsvp_acct = respond_to_event_in_store(&store, &mut invite_b, &acct_b, ResponseStatus::Accepted).unwrap();
        assert_eq!(rsvp_acct, acct_b.id);
        assert_eq!(store.event(&invite_b.id).unwrap().unwrap().my_response(), Some(ResponseStatus::Accepted));
        assert!(store.pending_operations(&acct_a.id).unwrap().is_empty());
        assert_eq!(store.pending_operations(&acct_b.id).unwrap().len(), 3);

        // 4. Delete acct_b's event -> routed to acct_b, 0 ops on acct_a.
        let deleted_acct = delete_event_in_store(&store, &ev_b, RecurrenceScope::This).unwrap();
        assert_eq!(deleted_acct, acct_b.id);
        assert!(store.event(&ev_b.id).unwrap().is_none());
        assert!(store.pending_operations(&acct_a.id).unwrap().is_empty());
        assert_eq!(store.pending_operations(&acct_b.id).unwrap().len(), 4);

        // 5. Create new event choosing acct_b's calendar -> written to acct_b with acct_b as organizer.
        let owner_b = Address::named(&acct_b.display_name, &acct_b.email);
        let mut new_ev = make_event("cal-b:new-1", &acct_a.id, &cal_a.id, "New Personal Event", t0, t1, None);
        let created_acct = create_event_in_store(&store, &cal_b, &owner_b, &mut new_ev).unwrap();
        assert_eq!(created_acct, acct_b.id);
        let stored_new = store.event(&new_ev.id).unwrap().unwrap();
        assert_eq!(stored_new.account_id, acct_b.id);
        assert_eq!(stored_new.calendar_id, cal_b.id);
        assert_eq!(stored_new.organizer.as_ref().map(|o| o.email.as_str()), Some("alice@personal.example"));
        assert!(store.pending_operations(&acct_a.id).unwrap().is_empty());
        assert_eq!(store.pending_operations(&acct_b.id).unwrap().len(), 5);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn default_destination_calendar_prefers_active_account_then_fallback() {
        let a1 = AccountId::from("a1");
        let a2 = AccountId::from("a2");
        let c1_ro = make_calendar("c1-ro", &a1, "Read Only", "#888888", true, false, true);
        let c1_ed = make_calendar("c1-ed", &a1, "Team", "#4285f4", false, true, true);
        let c2_prim = make_calendar("c2-prim", &a2, "Personal", "#0b8043", true, true, true);
        let c2_alt = make_calendar("c2-alt", &a2, "Side Project", "#d50000", false, true, true);

        let mut prefs = HashMap::new();
        prefs.insert(a2.clone(), AccountPrefs { default_calendar: Some("c2-alt".into()), ..Default::default() });

        let all = vec![c1_ro.clone(), c1_ed.clone(), c2_prim.clone(), c2_alt.clone()];

        // With active = a1, picks a1's editable calendar.
        assert_eq!(
            default_destination_calendar(&a1, &all, &prefs).map(|c| &c.id),
            Some(&c1_ed.id)
        );
        // With active = a2, respects a2's preferred default_calendar.
        assert_eq!(
            default_destination_calendar(&a2, &all, &prefs).map(|c| &c.id),
            Some(&c2_alt.id)
        );
        // When active account has no editable calendars, falls back to another account's preferred editable calendar.
        let a1_readonly_only = vec![c1_ro, c2_prim, c2_alt.clone()];
        assert_eq!(
            default_destination_calendar(&a1, &a1_readonly_only, &prefs).map(|c| &c.id),
            Some(&c2_alt.id)
        );
    }

    #[test]
    fn source_calendar_and_destination_labels_show_account_when_multi_account() {
        let work = make_account("work", ProviderKind::Gmail, "Jason Work", "jason@work.example");
        let personal = make_account("personal", ProviderKind::Gmail, "Jason", "jason@gmail.com");
        let work_team = make_calendar("c-team", &work.id, "Team", "#4285f4", false, true, true);
        let personal_email_cal = make_calendar("c-pers", &personal.id, "jason@gmail.com", "#0b8043", true, true, true);
        let ev_team = make_event("e1", &work.id, &work_team.id, "Sync", 0, 1, None);
        let ev_pers = make_event("e2", &personal.id, &personal_email_cal.id, "Gym", 0, 1, None);

        // Single-account mode omits redundant account subtitle.
        let single = source_calendar_info(&ev_team, Some(&work_team), Some(&work), Some("Work"), false);
        assert_eq!(single.calendar_name, "Team");
        assert_eq!(single.account_detail, None);

        // Multi-account mode shows calendar name AND owning account details.
        let multi = source_calendar_info(&ev_team, Some(&work_team), Some(&work), Some("Work"), true);
        assert_eq!(multi.calendar_name, "Team");
        assert_eq!(multi.account_detail.as_deref(), Some("Work · jason@work.example"));

        // When Google primary calendar name equals the email, avoids repeating email twice.
        let multi_email_cal = source_calendar_info(&ev_pers, Some(&personal_email_cal), Some(&personal), None, true);
        assert_eq!(multi_email_cal.calendar_name, "jason@gmail.com");
        assert_eq!(multi_email_cal.account_detail.as_deref(), Some("Jason"));

        // Destination calendar button labels disambiguate account cleanly.
        assert_eq!(
            destination_calendar_button_label(Some(&work_team), Some(&work), Some("Work"), false),
            "Team"
        );
        assert_eq!(
            destination_calendar_button_label(Some(&work_team), Some(&work), Some("Work"), true),
            "Team · Work"
        );
        assert_eq!(
            destination_calendar_button_label(Some(&personal_email_cal), Some(&personal), None, true),
            "jason@gmail.com · Jason"
        );
    }

    #[test]
    fn subscribed_calendar_colors_load_and_read_only_guards() {
        let store = Store::open_in_memory().unwrap();
        let acct = make_account("acct-1", ProviderKind::Gmail, "Work", "work@example.com");
        store.upsert_account(&acct).unwrap();
        let work_cal = make_calendar("c-work", &acct.id, "Work", "#4285f4", true, true, true);
        store.replace_calendars(&acct.id, &[work_cal.clone()]).unwrap();

        let t0 = 1_700_000_000_000i64;
        let t1 = t0 + 3_600_000;
        let from = t0 - 3_600_000;
        let to = t1 + 3_600_000;
        let work_ev = make_event("ev-work", &acct.id, &work_cal.id, "Standup", t0, t1, None);
        store.upsert_events(&[work_ev]).unwrap();

        let sub1 = CalendarSubscription {
            id: CalendarSubscriptionId::from("apple-fam"),
            url: "https://p12-caldav.icloud.com/published/2/secret".into(),
            name: "Family".into(),
            color: None,
            visible: true,
            sort_order: 0,
            etag: None,
            last_modified: None,
            expanded_from: Some(from),
            expanded_to: Some(to),
            expanded_tz: Some("UTC".into()),
            last_synced_at: Some(t0),
            last_error: None,
            created_at: t0,
        };
        let sub2 = CalendarSubscription {
            id: CalendarSubscriptionId::from("us-hol"),
            url: "https://calendars.icloud.com/holidays/us.ics".into(),
            name: "US Holidays".into(),
            color: Some(ACCOUNT_CALENDAR_COLORS[1].1.to_owned()),
            visible: false,
            sort_order: 1,
            etag: None,
            last_modified: None,
            expanded_from: Some(from),
            expanded_to: Some(to),
            expanded_tz: Some("UTC".into()),
            last_synced_at: Some(t0),
            last_error: None,
            created_at: t0,
        };
        let sub1_ev = Event {
            id: EventId::from("sub:apple-fam:e1"),
            account_id: CalendarSubscription::account_id(),
            calendar_id: sub1.calendar_id(),
            provider_id: None,
            ical_uid: Some("fam-1".into()),
            summary: "Soccer".into(),
            description: None,
            location: None,
            start: t0 + 1_800_000,
            end: t1 + 1_800_000,
            all_day: false,
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: Vec::new(),
            html_link: None,
            conference_url: None,
            recurring_event_id: None,
            updated: t0,
            event_type: None,
            color: None,
            reminders: Some(vec![]),
            original_start: None,
            wants_conference: false,
            pending: false,
        };
        let sub2_ev = Event {
            id: EventId::from("sub:us-hol:e1"),
            calendar_id: sub2.calendar_id(),
            summary: "Holiday".into(),
            ..sub1_ev.clone()
        };

        store.create_calendar_subscription(&sub1, "RAW1", &[sub1_ev.clone()]).unwrap();
        store.create_calendar_subscription(&sub2, "RAW2", &[sub2_ev]).unwrap();

        let account_colors = resolve_account_calendar_colors(std::slice::from_ref(&acct), &HashMap::new());
        let sub_colors = resolve_subscription_calendar_colors(&[sub1.clone(), sub2.clone()], &account_colors);
        assert_eq!(sub_colors[&sub2.id], ACCOUNT_CALENDAR_COLORS[1].1);
        assert_ne!(sub_colors[&sub1.id], account_colors[&acct.id]);
        assert_ne!(sub_colors[&sub1.id], sub_colors[&sub2.id]);

        let view = load_calendar_view(
            &store,
            std::slice::from_ref(&acct),
            &BTreeSet::from([acct.id.clone()]),
            from,
            to,
            "UTC",
            true,
        );
        assert_eq!(view.subscriptions.len(), 2);
        assert!(view.subscription_needs_expansion.is_empty());
        assert_eq!(
            view.events.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(),
            vec!["Standup", "Soccer"]
        );

        let view_tz = load_calendar_view(
            &store,
            std::slice::from_ref(&acct),
            &BTreeSet::from([acct.id.clone()]),
            from,
            to,
            "America/Denver",
            true,
        );
        assert_eq!(view_tz.subscription_needs_expansion, vec![sub1.id.clone()]);

        let sub1_cal = sub1.to_calendar();
        assert!(!can_edit_event_for_account(&sub1_ev, Some(&sub1_cal), &acct.email));
        assert_eq!(
            default_destination_calendar(&acct.id, &[sub1_cal, work_cal.clone()], &HashMap::new()).map(|c| &c.id),
            Some(&work_cal.id)
        );

        let info = source_subscription_info(&sub1);
        assert_eq!(info.calendar_name, "Family");
        assert_eq!(info.account_detail.as_deref(), Some("Subscribed calendar · icloud.com"));
    }
}
