//! Google Calendar through the Calendar API, sharing the account's OAuth client.

use super::api::{ApiError, GmailClient};
use super::oauth::{url_encode, CALENDAR_SCOPE_MARKER};
use crate::{BoxFuture, CalendarProvider, EventChanges, ProviderError};
use overlook_core::time::Timestamp;
use overlook_core::tz;
use overlook_core::*;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::info;

pub const CALENDAR_BASE: &str = "https://www.googleapis.com/calendar/v3";
/// Window for the first download: 60 days back, one year ahead.
pub const PAST_DAYS: i32 = 60;
pub const FUTURE_DAYS: i32 = 366;

pub struct GoogleCalendarProvider {
    client: Arc<GmailClient>,
    calendar_base: String,
}

impl GoogleCalendarProvider {
    pub fn new(client: Arc<GmailClient>) -> Self {
        Self { client, calendar_base: CALENDAR_BASE.to_owned() }
    }

    #[cfg(test)]
    pub(crate) fn with_calendar_base(mut self, base: String) -> Self {
        self.calendar_base = base;
        self
    }

    fn events_url(&self, calendar: &Calendar, suffix: &str) -> String {
        let cal_id = calendar.provider_id.as_ref().map(|p| p.0.as_str()).unwrap_or("primary");
        format!("{}/calendars/{}/events{suffix}", self.calendar_base, url_encode(cal_id))
    }
}

pub fn local_calendar_id(account: &AccountId, gcal_id: &str) -> CalendarId {
    CalendarId(format!("{}:cal:{gcal_id}", account.0))
}

pub fn local_event_id(calendar: &CalendarId, gevent_id: &str) -> EventId {
    EventId(format!("{}:{gevent_id}", calendar.0))
}

pub fn calendar_from_json(account: &AccountId, v: &Value, sort_order: i32) -> Option<Calendar> {
    let id = v.get("id")?.as_str()?;
    let role = v.get("accessRole").and_then(|r| r.as_str()).unwrap_or("reader");
    Some(Calendar {
        id: local_calendar_id(account, id),
        account_id: account.clone(),
        provider_id: Some(ProviderId(id.to_owned())),
        name: v.get("summaryOverride").or_else(|| v.get("summary")).and_then(|s| s.as_str()).unwrap_or(id).to_owned(),
        color: v.get("backgroundColor").and_then(|c| c.as_str()).map(str::to_owned),
        is_primary: v.get("primary").and_then(|p| p.as_bool()).unwrap_or(false),
        can_edit: matches!(role, "owner" | "writer"),
        visible: v.get("selected").and_then(|s| s.as_bool()).unwrap_or(true),
        sort_order,
        default_reminders: popup_minutes(v.get("defaultReminders")),
    })
}

/// Popup reminder offsets from a Google `reminders` array.
fn popup_minutes(v: Option<&Value>) -> Vec<i32> {
    v.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("method").and_then(|m| m.as_str()).is_none_or(|m| m == "popup"))
                .filter_map(|r| r.get("minutes").and_then(|m| m.as_i64()).map(|m| m as i32))
                .collect()
        })
        .unwrap_or_default()
}

/// Google's fixed event color palette (`colorId` 1–11).
pub fn event_color_hex(color_id: &str) -> Option<&'static str> {
    Some(match color_id {
        "1" => "#7986cb",
        "2" => "#33b679",
        "3" => "#8e24aa",
        "4" => "#e67c73",
        "5" => "#f6c026",
        "6" => "#f5511d",
        "7" => "#039be5",
        "8" => "#616161",
        "9" => "#3f51b5",
        "10" => "#0b8043",
        "11" => "#d60000",
        _ => return None,
    })
}

fn parse_when_in_zone(v: Option<&Value>, zone: &tz::TimeZone) -> Option<(Timestamp, bool)> {
    let v = v?;
    if let Some(dt) = v.get("dateTime").and_then(|d| d.as_str()) {
        return tz::parse_rfc3339(dt).map(|t| (t, false));
    }
    let date = v.get("date").and_then(|d| d.as_str())?;
    let date = tz::parse_date(date)?.to_zoned(zone.clone()).ok()?;
    Some((tz::to_millis(&date), true))
}

pub fn event_from_json(account: &Account, calendar: &Calendar, v: &Value) -> Option<Event> {
    event_from_json_in_zone(account, calendar, v, &tz::current_zone())
}

fn event_from_json_in_zone(account: &Account, calendar: &Calendar, v: &Value, zone: &tz::TimeZone) -> Option<Event> {
    let id = v.get("id")?.as_str()?;
    let status = match v.get("status").and_then(|s| s.as_str()).unwrap_or("confirmed") {
        "cancelled" => EventStatus::Cancelled,
        "tentative" => EventStatus::Tentative,
        _ => EventStatus::Confirmed,
    };
    let local_id = local_event_id(&calendar.id, id);
    if status == EventStatus::Cancelled {
        // Cancelled instances carry no times; the caller deletes them by id.
        return Some(Event {
            id: local_id,
            account_id: account.id.clone(),
            calendar_id: calendar.id.clone(),
            provider_id: Some(ProviderId(id.to_owned())),
            ical_uid: v.get("iCalUID").and_then(|s| s.as_str()).map(str::to_owned),
            summary: String::new(),
            description: None,
            location: None,
            start: 0,
            end: 0,
            all_day: false,
            status,
            organizer: None,
            attendees: Vec::new(),
            html_link: None,
            conference_url: None,
            recurring_event_id: None,
            updated: 0,
            event_type: None,
            color: None,
            reminders: None,
            original_start: None,
            wants_conference: false,
            pending: false,
        });
    }
    let (start, all_day) = parse_when_in_zone(v.get("start"), zone)?;
    let reminders = match v.get("reminders") {
        Some(r) if r.get("useDefault").and_then(|u| u.as_bool()) == Some(false) => Some(popup_minutes(r.get("overrides"))),
        _ => None,
    };
    let (end, _) = parse_when_in_zone(v.get("end"), zone).unwrap_or((start + 3_600_000, all_day));
    let attendees: Vec<Attendee> = v
        .get("attendees")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(Attendee {
                        email: a.get("email")?.as_str()?.to_owned(),
                        name: a.get("displayName").and_then(|n| n.as_str()).map(str::to_owned),
                        response: match a.get("responseStatus").and_then(|r| r.as_str()).unwrap_or("needsAction") {
                            "accepted" => ResponseStatus::Accepted,
                            "tentative" => ResponseStatus::Tentative,
                            "declined" => ResponseStatus::Declined,
                            _ => ResponseStatus::NeedsAction,
                        },
                        is_self: a.get("self").and_then(|s| s.as_bool()).unwrap_or(false),
                        is_organizer: a.get("organizer").and_then(|s| s.as_bool()).unwrap_or(false),
                        optional: a.get("optional").and_then(|s| s.as_bool()).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let organizer = v.get("organizer").and_then(|o| {
        Some(Address { name: o.get("displayName").and_then(|n| n.as_str()).map(str::to_owned), email: o.get("email")?.as_str()?.to_owned() })
    });
    let conference_url = v
        .get("hangoutLink")
        .and_then(|h| h.as_str())
        .map(str::to_owned)
        .or_else(|| {
            v.get("conferenceData")
                .and_then(|c| c.get("entryPoints"))
                .and_then(|e| e.as_array())
                .and_then(|arr| arr.iter().find(|p| p.get("entryPointType").and_then(|t| t.as_str()) == Some("video")))
                .and_then(|p| p.get("uri"))
                .and_then(|u| u.as_str())
                .map(str::to_owned)
        });
    Some(Event {
        id: local_id,
        account_id: account.id.clone(),
        calendar_id: calendar.id.clone(),
        provider_id: Some(ProviderId(id.to_owned())),
        ical_uid: v.get("iCalUID").and_then(|s| s.as_str()).map(str::to_owned),
        summary: v.get("summary").and_then(|s| s.as_str()).unwrap_or("").to_owned(),
        description: v.get("description").and_then(|s| s.as_str()).map(str::to_owned),
        location: v.get("location").and_then(|s| s.as_str()).map(str::to_owned),
        start,
        end,
        all_day,
        status,
        organizer,
        attendees,
        html_link: v.get("htmlLink").and_then(|s| s.as_str()).map(str::to_owned),
        conference_url,
        recurring_event_id: v.get("recurringEventId").and_then(|s| s.as_str()).map(str::to_owned),
        original_start: parse_when_in_zone(v.get("originalStartTime"), zone).map(|(t, _)| t),
        wants_conference: false,
        updated: v.get("updated").and_then(|s| s.as_str()).and_then(tz::parse_rfc3339).unwrap_or(0),
        event_type: v.get("eventType").and_then(|t| t.as_str()).map(|t| match t {
            "workingLocation" => "working-location".to_owned(),
            "outOfOffice" => "out-of-office".to_owned(),
            "focusTime" => "focus-time".to_owned(),
            other => other.to_owned(),
        }),
        color: v.get("colorId").and_then(|c| c.as_str()).and_then(event_color_hex).map(str::to_owned),
        reminders,
        pending: false,
    })
}

/// Event body for insert/patch.
pub fn event_to_json(event: &Event) -> Value {
    event_to_json_in_zone(event, &tz::current_zone())
}

fn event_to_json_in_zone(event: &Event, zone: &tz::TimeZone) -> Value {
    let when = |ts: Timestamp| -> Value {
        if event.all_day {
            json!({ "date": tz::in_zone(ts, zone).date().to_string() })
        } else {
            json!({ "dateTime": tz::to_rfc3339(ts) })
        }
    };
    let mut body = json!({
        "summary": event.summary,
        "start": when(event.start),
        "end": when(event.end),
        "description": event.description.as_deref().unwrap_or(""),
        "location": event.location.as_deref().unwrap_or(""),
        "attendees": event.attendees.iter().map(attendee_to_json).collect::<Vec<_>>(),
        "reminders": match &event.reminders {
            Some(r) => json!({ "useDefault": false, "overrides": r.iter().map(|m| json!({"method": "popup", "minutes": m})).collect::<Vec<_>>() }),
            None => json!({ "useDefault": true }),
        },
    });
    if event.wants_conference && event.conference_url.is_none() {
        body["conferenceData"] = json!({ "createRequest": { "requestId": format!("ovl-{}", event.id.0.replace([':', '/', '@', '.'], "-")), "conferenceSolutionKey": { "type": "hangoutsMeet" } } });
    }
    body
}

/// Recurrence lines with every RRULE ended at `until` (COUNT dropped, since it no longer
/// adds up). EXDATE/RDATE lines are kept.
pub fn recurrence_until(recurrence: &[String], until: Timestamp) -> Vec<String> {
    recurrence_until_in_zone(recurrence, until, false, &tz::current_zone())
}

/// Same as [`recurrence_until`], formatting `UNTIL` as `YYYYMMDD` (`VALUE=DATE`,
/// RFC 5545 §3.3.10) when `all_day` is true, or `YYYYMMDDTHHMMSSZ` otherwise.
pub fn recurrence_until_in_zone(recurrence: &[String], until: Timestamp, all_day: bool, zone: &tz::TimeZone) -> Vec<String> {
    let stamp = if all_day {
        let d = tz::in_zone(until, zone).date();
        format!("{:04}{:02}{:02}", d.year(), d.month(), d.day())
    } else {
        tz::utc_basic(until)
    };
    recurrence
        .iter()
        .map(|line| {
            if !line.to_ascii_uppercase().starts_with("RRULE:") {
                return line.clone();
            }
            let parts: Vec<&str> = line[6..].split(';').filter(|p| !p.to_ascii_uppercase().starts_with("UNTIL=") && !p.to_ascii_uppercase().starts_with("COUNT=")).collect();
            format!("RRULE:{};UNTIL={stamp}", parts.join(";"))
        })
        .collect()
}

/// Recurrence lines for the new series after a split: COUNT dropped (it belonged to the
/// original run), UNTIL kept.
pub fn recurrence_for_split(recurrence: &[String]) -> Vec<String> {
    recurrence
        .iter()
        .map(|line| {
            if !line.to_ascii_uppercase().starts_with("RRULE:") {
                return line.clone();
            }
            let parts: Vec<&str> = line[6..].split(';').filter(|p| !p.to_ascii_uppercase().starts_with("COUNT=")).collect();
            format!("RRULE:{}", parts.join(";"))
        })
        .collect()
}

fn attendee_to_json(a: &Attendee) -> Value {
    let mut v = json!({ "email": a.email, "responseStatus": match a.response {
        ResponseStatus::NeedsAction => "needsAction",
        ResponseStatus::Accepted => "accepted",
        ResponseStatus::Tentative => "tentative",
        ResponseStatus::Declined => "declined",
    }});
    if let Some(n) = &a.name {
        v["displayName"] = Value::String(n.clone());
    }
    if a.optional {
        v["optional"] = Value::Bool(true);
    }
    v
}

impl CalendarProvider for GoogleCalendarProvider {
    fn has_calendar_access(&self) -> bool {
        self.client.has_scope(CALENDAR_SCOPE_MARKER)
    }

    fn list_calendars(&self, account: &Account) -> BoxFuture<'_, Result<Vec<Calendar>, ProviderError>> {
        let account = account.clone();
        Box::pin(async move {
            let v = self.client.get_url(&format!("{}/users/me/calendarList?maxResults=250", self.calendar_base))?;
            let mut calendars: Vec<Calendar> = v
                .get("items")
                .and_then(|i| i.as_array())
                .map(|arr| arr.iter().enumerate().filter_map(|(i, c)| calendar_from_json(&account.id, c, i as i32)).collect())
                .unwrap_or_default();
            calendars.sort_by(|a, b| b.is_primary.cmp(&a.is_primary).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
            Ok(calendars)
        })
    }

    fn fetch_events(&self, account: &Account, calendar: &Calendar, sync_token: Option<&str>) -> BoxFuture<'_, Result<EventChanges, ProviderError>> {
        let account = account.clone();
        let calendar = calendar.clone();
        let sync_token = sync_token.map(str::to_owned);
        Box::pin(async move {
            let zone = tz::current_zone();
            let mut changes = EventChanges::default();
            let mut page: Option<String> = None;
            let mut seen_pages = std::collections::HashSet::new();
            let now = overlook_core::time::now();
            let time_min = tz::to_rfc3339(tz::add_days(now, -PAST_DAYS));
            let time_max = tz::to_rfc3339(tz::add_days(now, FUTURE_DAYS));
            loop {
                let mut query: Vec<(&str, &str)> = vec![("singleEvents", "true"), ("maxResults", "250"), ("showDeleted", "true")];
                match (&sync_token, &page) {
                    (Some(t), None) => query.push(("syncToken", t.as_str())),
                    (Some(t), Some(p)) => {
                        query.push(("syncToken", t.as_str()));
                        query.push(("pageToken", p.as_str()));
                    }
                    (None, p) => {
                        query.push(("timeMin", time_min.as_str()));
                        query.push(("timeMax", time_max.as_str()));
                        if let Some(p) = p {
                            query.push(("pageToken", p.as_str()));
                        }
                    }
                }
                let url = self.events_url(&calendar, &GmailClient::query_string(&query));
                let v = match self.client.get_url(&url) {
                    Ok(v) => v,
                    Err(ApiError::Gone) => return Err(ProviderError::CheckpointExpired),
                    Err(e) => return Err(e.into()),
                };
                for item in v.get("items").and_then(|i| i.as_array()).into_iter().flatten() {
                    if let Some(event) = event_from_json_in_zone(&account, &calendar, item, &zone) {
                        if event.status == EventStatus::Cancelled {
                            changes.deleted.push(event.id);
                        } else {
                            changes.upserts.push(event);
                        }
                    }
                }
                page = v.get("nextPageToken").and_then(|t| t.as_str()).filter(|t| !t.is_empty()).map(str::to_owned);
                match &page {
                    None => {
                        changes.next_sync_token = v.get("nextSyncToken").and_then(|t| t.as_str()).map(str::to_owned);
                        break;
                    }
                    Some(p) if !seen_pages.insert(p.clone()) => {
                        return Err(ProviderError::Temporary("Google Calendar repeated an events page".into()));
                    }
                    Some(_) => {}
                }
            }
            info!("calendar {}: {} changes, {} removed", calendar.name, changes.upserts.len(), changes.deleted.len());
            Ok(changes)
        })
    }

    fn respond(&self, _account: &Account, calendar: &Calendar, event: &Event, response: ResponseStatus) -> BoxFuture<'_, Result<(), ProviderError>> {
        let calendar = calendar.clone();
        let mut event = event.clone();
        Box::pin(async move {
            let Some(pid) = event.provider_id.clone() else { return Err(ProviderError::Rejected("event has no Google id".into())) };
            for a in &mut event.attendees {
                if a.is_self {
                    a.response = response;
                }
            }
            let body = json!({ "attendees": event.attendees.iter().map(attendee_to_json).collect::<Vec<_>>() });
            let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all", url_encode(&pid.0)));
            self.client.patch_url(&url, &body)?;
            Ok(())
        })
    }

    fn create_event(&self, account: &Account, calendar: &Calendar, event: &Event) -> BoxFuture<'_, Result<Event, ProviderError>> {
        self.create_event_in_zone(account, calendar, event, &tz::current_zone())
    }

    fn create_event_in_zone(&self, account: &Account, calendar: &Calendar, event: &Event, zone: &tz::TimeZone) -> BoxFuture<'_, Result<Event, ProviderError>> {
        let account = account.clone();
        let calendar = calendar.clone();
        let event = event.clone();
        let zone = zone.clone();
        Box::pin(async move {
            let mut body = event_to_json_in_zone(&event, &zone);
            if let Some(pid) = &event.provider_id {
                body["id"] = Value::String(pid.0.clone());
            }
            let url = self.events_url(&calendar, "?sendUpdates=all&conferenceDataVersion=1");
            let v = match self.client.post_url(&url, &body) {
                Ok(v) => v,
                // Already created by an earlier attempt: fetch it instead of duplicating.
                Err(ApiError::Client(409, _)) => {
                    let pid = event.provider_id.as_ref().map(|p| p.0.clone()).unwrap_or_default();
                    self.client.get_url(&self.events_url(&calendar, &format!("/{}", url_encode(&pid))))?
                }
                Err(e) => return Err(e.into()),
            };
            event_from_json_in_zone(&account, &calendar, &v, &zone).ok_or_else(|| ProviderError::Rejected("Google returned an unreadable event".into()))
        })
    }

    fn update_event(&self, account: &Account, calendar: &Calendar, event: &Event) -> BoxFuture<'_, Result<Event, ProviderError>> {
        self.update_event_scoped_in_zone(account, calendar, event, RecurrenceScope::This, &tz::current_zone())
    }

    fn delete_event(&self, _account: &Account, calendar: &Calendar, provider_id: &ProviderId) -> BoxFuture<'_, Result<(), ProviderError>> {
        let calendar = calendar.clone();
        let pid = provider_id.clone();
        Box::pin(async move {
            let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all", url_encode(&pid.0)));
            match self.client.delete_url(&url) {
                Ok(_) | Err(ApiError::NotFound) | Err(ApiError::Gone) => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn update_event_scoped(&self, account: &Account, calendar: &Calendar, event: &Event, scope: RecurrenceScope) -> BoxFuture<'_, Result<Event, ProviderError>> {
        self.update_event_scoped_in_zone(account, calendar, event, scope, &tz::current_zone())
    }

    fn update_event_scoped_in_zone(&self, account: &Account, calendar: &Calendar, event: &Event, scope: RecurrenceScope, zone: &tz::TimeZone) -> BoxFuture<'_, Result<Event, ProviderError>> {
        let master_id = event.recurring_event_id.clone().filter(|_| scope != RecurrenceScope::This);
        let account = account.clone();
        let calendar = calendar.clone();
        let event = event.clone();
        let zone = zone.clone();
        Box::pin(async move {
            let Some(master_id) = master_id else {
                let Some(pid) = event.provider_id.clone() else { return Err(ProviderError::Rejected("event has no Google id".into())) };
                let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all&conferenceDataVersion=1", url_encode(&pid.0)));
                let v = self.client.patch_url(&url, &event_to_json_in_zone(&event, &zone))?;
                return event_from_json_in_zone(&account, &calendar, &v, &zone).ok_or_else(|| ProviderError::Rejected("Google returned an unreadable event".into()));
            };
            let master_url = self.events_url(&calendar, &format!("/{}", url_encode(&master_id)));
            let master = self.client.get_url(&master_url)?;
            let recurrence: Vec<String> = master.get("recurrence").and_then(|r| r.as_array()).map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_owned)).collect()).unwrap_or_default();
            // Texts and settings come from the edited occurrence; times keep the series'
            // own schedule shifted by however much this occurrence moved.
            let delta = event.start - event.split_point();
            let duration = event.end - event.start;
            let mut body = event_to_json_in_zone(&event, &zone);
            match scope {
                RecurrenceScope::All => {
                    if event.all_day {
                        use jiff::ToSpan;
                        let orig_start = tz::in_zone(event.split_point(), &zone).date();
                        let new_start = tz::in_zone(event.start, &zone).date();
                        let new_end = tz::in_zone(event.end, &zone).date();
                        let day_shift = orig_start.until(new_start).map(|s| s.get_days()).unwrap_or(0);
                        let day_span = new_start.until(new_end).map(|s| s.get_days()).unwrap_or(1).max(1);
                        let master_start_date = master
                            .get("start")
                            .and_then(|s| s.get("date"))
                            .and_then(|d| d.as_str())
                            .and_then(tz::parse_date)
                            .unwrap_or_else(|| {
                                let (ms, _) = parse_when_in_zone(master.get("start"), &zone).unwrap_or((event.start, true));
                                tz::in_zone(ms, &zone).date()
                            });
                        let shifted_start = master_start_date.checked_add(day_shift.days()).unwrap_or(master_start_date);
                        let shifted_end = shifted_start.checked_add(day_span.days()).unwrap_or(shifted_start);
                        body["start"] = json!({ "date": shifted_start.to_string() });
                        body["end"] = json!({ "date": shifted_end.to_string() });
                    } else {
                        let (master_start, _) = parse_when_in_zone(master.get("start"), &zone).unwrap_or((event.start, event.all_day));
                        let start = master_start + delta;
                        let shifted = Event { start, end: start + duration, ..event.clone() };
                        let when = event_to_json_in_zone(&shifted, &zone);
                        body["start"] = when["start"].clone();
                        body["end"] = when["end"].clone();
                    }
                    let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all&conferenceDataVersion=1", url_encode(&master_id)));
                    self.client.patch_url(&url, &body)?;
                }
                RecurrenceScope::Following => {
                    // Create the new series first so a POST failure never truncates the old master.
                    body["recurrence"] = json!(recurrence_for_split(&recurrence));
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("id");
                    }
                    let create_url = self.events_url(&calendar, "?sendUpdates=all&conferenceDataVersion=1");
                    let created = self.client.post_url(&create_url, &body)?;

                    let master_all_day = master.get("start").and_then(|s| s.get("date")).is_some();
                    let until = recurrence_until_in_zone(&recurrence, event.split_point() - 1_000, master_all_day, &zone);
                    let patch_url = self.events_url(&calendar, &format!("/{}?sendUpdates=all", url_encode(&master_id)));
                    if let Err(err) = self.client.patch_url(&patch_url, &json!({ "recurrence": until })) {
                        if let Some(created_id) = created.get("id").and_then(|v| v.as_str()) {
                            let rollback_url = self.events_url(&calendar, &format!("/{}?sendUpdates=none", url_encode(created_id)));
                            let _ = self.client.delete_url(&rollback_url);
                        }
                        return Err(err.into());
                    }
                }
                RecurrenceScope::This => unreachable!(),
            }
            // The occurrence itself: the next incremental sync brings every instance back
            // from Google; until then the local copy stands.
            let _ = account;
            Ok(Event { pending: false, ..event })
        })
    }

    fn delete_event_scoped(
        &self,
        account: &Account,
        calendar: &Calendar,
        provider_id: &ProviderId,
        scope: RecurrenceScope,
        recurring_event_id: Option<&str>,
        split_at: Option<Timestamp>,
    ) -> BoxFuture<'_, Result<(), ProviderError>> {
        let (Some(master_id), true) = (recurring_event_id.map(str::to_owned), scope != RecurrenceScope::This) else {
            return self.delete_event(account, calendar, provider_id);
        };
        let calendar = calendar.clone();
        Box::pin(async move {
            match scope {
                RecurrenceScope::All => {
                    let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all", url_encode(&master_id)));
                    match self.client.delete_url(&url) {
                        Ok(_) | Err(ApiError::NotFound) | Err(ApiError::Gone) => Ok(()),
                        Err(e) => Err(e.into()),
                    }
                }
                RecurrenceScope::Following => {
                    let master_url = self.events_url(&calendar, &format!("/{}", url_encode(&master_id)));
                    let master = self.client.get_url(&master_url)?;
                    let recurrence: Vec<String> = master.get("recurrence").and_then(|r| r.as_array()).map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                    let master_all_day = master.get("start").and_then(|s| s.get("date")).is_some();
                    let split = split_at.unwrap_or(overlook_core::time::now());
                    let url = self.events_url(&calendar, &format!("/{}?sendUpdates=all", url_encode(&master_id)));
                    let until = recurrence_until_in_zone(&recurrence, split - 1_000, master_all_day, &tz::current_zone());
                    self.client.patch_url(&url, &json!({ "recurrence": until }))?;
                    Ok(())
                }
                RecurrenceScope::This => unreachable!(),
            }
        })
    }

    fn free_busy(&self, _account: &Account, emails: &[String], start: Timestamp, end: Timestamp) -> BoxFuture<'_, Result<Vec<(String, Option<bool>)>, ProviderError>> {
        let emails = emails.to_vec();
        Box::pin(async move {
            if emails.is_empty() {
                return Ok(Vec::new());
            }
            let body = json!({
                "timeMin": tz::to_rfc3339(start),
                "timeMax": tz::to_rfc3339(end),
                "items": emails.iter().map(|e| json!({ "id": e })).collect::<Vec<_>>(),
            });
            let v = self.client.post_url(&format!("{}/freeBusy", self.calendar_base), &body)?;
            Ok(emails
                .into_iter()
                .map(|e| {
                    let entry = v.get("calendars").and_then(|c| c.get(&e));
                    let known = entry.is_some_and(|c| c.get("errors").is_none());
                    let busy = entry.and_then(|c| c.get("busy")).and_then(|b| b.as_array()).is_some_and(|b| !b.is_empty());
                    (e, known.then_some(busy))
                })
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account { id: AccountId::from("g1"), provider: ProviderKind::Gmail, display_name: "Jason".into(), email: "jason@example.com".into(), created_at: 0 }
    }

    #[test]
    fn recurrence_rules_end_and_split_cleanly() {
        let rec = vec!["RRULE:FREQ=WEEKLY;COUNT=10;BYDAY=TU".to_string(), "EXDATE;TZID=America/Phoenix:20261020T090000".to_string()];
        let until = recurrence_until(&rec, 1_792_000_000_000);
        assert!(until[0].starts_with("RRULE:FREQ=WEEKLY;BYDAY=TU;UNTIL=2026"), "{}", until[0]);
        assert!(until[0].ends_with('Z') && !until[0].contains("COUNT"));
        assert_eq!(until[1], rec[1]);
        let split = recurrence_for_split(&["RRULE:FREQ=DAILY;COUNT=5;UNTIL=20270101T000000Z".to_string()]);
        assert_eq!(split, vec!["RRULE:FREQ=DAILY;UNTIL=20270101T000000Z".to_string()]);
    }

    #[test]
    fn conference_request_only_when_asked() {
        let mut e = Event {
            id: EventId::from("c:1"), account_id: AccountId::from("a"), calendar_id: CalendarId::from("c"), provider_id: None, ical_uid: None,
            summary: "x".into(), description: None, location: None, start: 0, end: 3_600_000, all_day: false, status: EventStatus::Confirmed,
            organizer: None, attendees: vec![], html_link: None, conference_url: None, recurring_event_id: None, updated: 0, event_type: None,
            color: None, reminders: None, original_start: None, wants_conference: false, pending: false,
        };
        assert!(event_to_json(&e).get("conferenceData").is_none());
        e.wants_conference = true;
        assert_eq!(event_to_json(&e)["conferenceData"]["createRequest"]["conferenceSolutionKey"]["type"], "hangoutsMeet");
    }

    #[test]
    fn maps_calendar_and_events() {
        let cal = calendar_from_json(&account().id, &json!({"id":"jason@example.com","summary":"Jason","primary":true,"accessRole":"owner","backgroundColor":"#9fe1e7","selected":true}), 0).unwrap();
        assert!(cal.is_primary && cal.can_edit && cal.visible);
        assert_eq!(cal.id.as_str(), "g1:cal:jason@example.com");
        let timed = event_from_json(&account(), &cal, &json!({
            "id":"abc","iCalUID":"abc@google.com","summary":"Design review","status":"confirmed","htmlLink":"https://calendar.google.com/x",
            "start":{"dateTime":"2026-10-14T09:00:00-07:00"},"end":{"dateTime":"2026-10-14T09:30:00-07:00"},
            "organizer":{"email":"maya@northstar.example","displayName":"Maya Chen"},
            "attendees":[{"email":"maya@northstar.example","organizer":true,"responseStatus":"accepted"},{"email":"jason@example.com","self":true,"responseStatus":"needsAction"}],
            "hangoutLink":"https://meet.google.com/abc"
        })).unwrap();
        assert_eq!(timed.duration_minutes(), 30);
        assert!(timed.is_invitation());
        assert_eq!(timed.my_response(), Some(ResponseStatus::NeedsAction));
        assert_eq!(timed.conference_url.as_deref(), Some("https://meet.google.com/abc"));
        assert_eq!(timed.reminders, None);
        let colored = event_from_json(&account(), &cal, &json!({"id":"k","summary":"x","colorId":"7","start":{"dateTime":"2026-10-14T09:00:00-07:00"},"end":{"dateTime":"2026-10-14T09:30:00-07:00"},"reminders":{"useDefault":false,"overrides":[{"method":"popup","minutes":30},{"method":"email","minutes":60}]}})).unwrap();
        assert_eq!(colored.color.as_deref(), Some("#039be5"));
        assert_eq!(colored.reminders, Some(vec![30]));
        let all_day = event_from_json(&account(), &cal, &json!({"id":"d1","summary":"Offsite","start":{"date":"2026-10-20"},"end":{"date":"2026-10-22"}})).unwrap();
        assert!(all_day.all_day);
        assert_eq!(all_day.end - all_day.start, 2 * 86_400_000);
        let cancelled = event_from_json(&account(), &cal, &json!({"id":"c1","status":"cancelled"})).unwrap();
        assert_eq!(cancelled.status, EventStatus::Cancelled);
        let body = event_to_json(&all_day);
        assert_eq!(body["start"]["date"], "2026-10-20");
        let body = event_to_json(&timed);
        assert!(body["start"]["dateTime"].as_str().unwrap().contains("2026-10-14T16:00:00"));
    }

    #[test]
    fn an_all_day_request_and_response_use_the_saved_zone() {
        let calendar = calendar_from_json(&account().id, &json!({"id":"primary","summary":"Test"}), 0).unwrap();
        let tokyo = tz::TimeZone::get("Asia/Tokyo").unwrap();
        let phoenix = tz::TimeZone::get("America/Phoenix").unwrap();
        let response = json!({"id":"day","start":{"date":"2026-11-02"},"end":{"date":"2026-11-03"},"originalStartTime":{"date":"2026-11-02"}});
        let saved = event_from_json_in_zone(&account(), &calendar, &response, &tokyo).unwrap();
        let body = event_to_json_in_zone(&saved, &tokyo);
        assert_eq!(body["start"]["date"], "2026-11-02");
        assert_eq!(body["end"]["date"], "2026-11-03");
        // Reading the same timestamp in the new display zone would send the wrong date.
        assert_eq!(event_to_json_in_zone(&saved, &phoenix)["start"]["date"], "2026-11-01");
        let returned = event_from_json_in_zone(&account(), &calendar, &response, &tokyo).unwrap();
        assert_eq!(returned.start, saved.start);
        assert_eq!(returned.original_start, saved.original_start);
    }

    #[test]
    fn event_to_json_emits_explicit_cleared_fields_and_until_respects_all_day() {
        let e = Event {
            id: EventId::from("c:1"),
            account_id: AccountId::from("a"),
            calendar_id: CalendarId::from("c"),
            provider_id: Some(ProviderId("ev1".into())),
            ical_uid: None,
            summary: "Cleared".into(),
            description: None,
            location: None,
            start: 1_792_000_000_000,
            end: 1_792_003_600_000,
            all_day: false,
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: vec![],
            html_link: None,
            conference_url: None,
            recurring_event_id: None,
            updated: 0,
            event_type: None,
            color: None,
            reminders: None,
            original_start: None,
            wants_conference: false,
            pending: false,
        };
        let body = event_to_json(&e);
        assert_eq!(body["description"], "");
        assert_eq!(body["location"], "");
        assert_eq!(body["attendees"], json!([]));
        assert_eq!(body["reminders"], json!({ "useDefault": true }));

        let phoenix = tz::TimeZone::get("America/Phoenix").unwrap();
        let split = tz::local_datetime_in(tz::parse_date("2026-10-20").unwrap(), jiff::civil::Time::midnight(), &phoenix).unwrap();
        let all_day_until = recurrence_until_in_zone(&["RRULE:FREQ=WEEKLY;COUNT=5".into()], split - 1_000, true, &phoenix);
        assert_eq!(all_day_until, vec!["RRULE:FREQ=WEEKLY;UNTIL=20261019".to_string()]);
        let timed_until = recurrence_until_in_zone(&["RRULE:FREQ=WEEKLY;COUNT=5".into()], split - 1_000, false, &phoenix);
        assert!(timed_until[0].ends_with('Z') && timed_until[0].contains('T'), "{}", timed_until[0]);
    }

    fn poll_ready<F: std::future::Future>(f: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable = RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("expected synchronous mock future to resolve immediately"),
        }
    }

    fn serve_requests(
        responses: Vec<(u16, Value)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<(String, String, Value)>>>, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec_clone = recorded.clone();
        let handle = std::thread::spawn(move || {
            for (status, resp_body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut buf = vec![0u8; length];
                if length > 0 {
                    reader.read_exact(&mut buf).unwrap();
                }
                let body_val = serde_json::from_slice::<Value>(&buf).unwrap_or(Value::Null);
                rec_clone.lock().unwrap().push((method, path, body_val));
                let body_str = serde_json::to_string(&resp_body).unwrap();
                let reason = if status < 300 { "OK" } else { "Error" };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                    body_str.len()
                )
                .unwrap();
            }
        });
        (endpoint, recorded, handle)
    }

    #[test]
    fn update_event_scoped_all_day_across_dst_spring_forward_moves_master_date() {
        let ny = tz::TimeZone::get("America/New_York").unwrap();
        let acct = account();
        let cal = calendar_from_json(&acct.id, &json!({"id":"primary","summary":"Test"}), 0).unwrap();
        // Master starts 2026-03-01 (EST); occurrence on 2026-03-08 (23h spring-forward day) moves to 2026-03-09.
        let orig_start = tz::local_datetime_in(tz::parse_date("2026-03-08").unwrap(), jiff::civil::Time::midnight(), &ny).unwrap();
        let new_start = tz::local_datetime_in(tz::parse_date("2026-03-09").unwrap(), jiff::civil::Time::midnight(), &ny).unwrap();
        let new_end = tz::local_datetime_in(tz::parse_date("2026-03-10").unwrap(), jiff::civil::Time::midnight(), &ny).unwrap();
        assert_eq!(new_start - orig_start, 23 * 3_600_000, "23-hour DST spring-forward day");

        let event = Event {
            id: local_event_id(&cal.id, "master_20260308"),
            account_id: acct.id.clone(),
            calendar_id: cal.id.clone(),
            provider_id: Some(ProviderId("master_20260308".into())),
            ical_uid: None,
            summary: "All-day DST".into(),
            description: None,
            location: None,
            start: new_start,
            end: new_end,
            all_day: true,
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: vec![],
            html_link: None,
            conference_url: None,
            recurring_event_id: Some("master".into()),
            updated: 0,
            event_type: None,
            color: None,
            reminders: None,
            original_start: Some(orig_start),
            wants_conference: false,
            pending: true,
        };

        let master_json = json!({
            "id": "master",
            "start": { "date": "2026-03-01" },
            "end": { "date": "2026-03-02" },
            "recurrence": ["RRULE:FREQ=WEEKLY"]
        });
        let (endpoint, recorded, handle) = serve_requests(vec![(200, master_json), (200, json!({"id": "master"}))]);
        let now = overlook_core::time::now();
        let client = Arc::new(
            GmailClient::new(
                super::super::oauth::ClientConfig { client_id: "synthetic".into(), client_secret: None },
                super::super::oauth::OAuthTokens { access_token: "tok".into(), refresh_token: None, expires_at: now + 3_600_000, scope: None, signed_in_at: now },
                Box::new(|_| {}),
            )
            .with_test_endpoint(endpoint.clone()),
        );
        let provider = GoogleCalendarProvider::new(client).with_calendar_base(endpoint);
        poll_ready(provider.update_event_scoped_in_zone(&acct, &cal, &event, RecurrenceScope::All, &ny)).unwrap();
        handle.join().unwrap();

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].0, "GET");
        assert_eq!(reqs[1].0, "PATCH");
        assert_eq!(reqs[1].2["start"]["date"], "2026-03-02");
        assert_eq!(reqs[1].2["end"]["date"], "2026-03-03");
        assert_eq!(reqs[1].2["description"], "");
        assert_eq!(reqs[1].2["location"], "");
        assert_eq!(reqs[1].2["attendees"], json!([]));
        assert_eq!(reqs[1].2["reminders"], json!({ "useDefault": true }));
    }

    #[test]
    fn update_event_scoped_following_posts_before_patching_and_leaves_master_intact_on_post_error() {
        let ny = tz::TimeZone::get("America/New_York").unwrap();
        let acct = account();
        let cal = calendar_from_json(&acct.id, &json!({"id":"primary","summary":"Test"}), 0).unwrap();
        let split_start = tz::local_datetime_in(tz::parse_date("2026-10-20").unwrap(), jiff::civil::Time::midnight(), &ny).unwrap();
        let split_end = tz::local_datetime_in(tz::parse_date("2026-10-21").unwrap(), jiff::civil::Time::midnight(), &ny).unwrap();
        let event = Event {
            id: local_event_id(&cal.id, "master_20261020"),
            account_id: acct.id.clone(),
            calendar_id: cal.id.clone(),
            provider_id: Some(ProviderId("master_20261020".into())),
            ical_uid: None,
            summary: "All-day Split".into(),
            description: Some("Updated".into()),
            location: None,
            start: split_start,
            end: split_end,
            all_day: true,
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: vec![],
            html_link: None,
            conference_url: None,
            recurring_event_id: Some("master".into()),
            updated: 0,
            event_type: None,
            color: None,
            reminders: None,
            original_start: Some(split_start),
            wants_conference: false,
            pending: true,
        };
        let master_json = json!({
            "id": "master",
            "start": { "date": "2026-10-13" },
            "end": { "date": "2026-10-14" },
            "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=10"]
        });

        // Case 1: POST fails -> master is never PATCHed.
        let (endpoint, recorded, handle) = serve_requests(vec![
            (200, master_json.clone()),
            (500, json!({"error":{"message":"backend failure"}})),
        ]);
        let now = overlook_core::time::now();
        let client = Arc::new(
            GmailClient::new(
                super::super::oauth::ClientConfig { client_id: "synthetic".into(), client_secret: None },
                super::super::oauth::OAuthTokens { access_token: "tok".into(), refresh_token: None, expires_at: now + 3_600_000, scope: None, signed_in_at: now },
                Box::new(|_| {}),
            )
            .with_test_endpoint(endpoint.clone()),
        );
        let provider = GoogleCalendarProvider::new(client).with_calendar_base(endpoint);
        assert!(poll_ready(provider.update_event_scoped_in_zone(&acct, &cal, &event, RecurrenceScope::Following, &ny)).is_err());
        handle.join().unwrap();
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["GET", "POST"]);

        // Case 2: POST succeeds -> PATCH truncates master afterwards with DATE UNTIL.
        let (endpoint, recorded, handle) = serve_requests(vec![
            (200, master_json),
            (200, json!({"id": "new_master"})),
            (200, json!({"id": "master"})),
        ]);
        let client = Arc::new(
            GmailClient::new(
                super::super::oauth::ClientConfig { client_id: "synthetic".into(), client_secret: None },
                super::super::oauth::OAuthTokens { access_token: "tok".into(), refresh_token: None, expires_at: now + 3_600_000, scope: None, signed_in_at: now },
                Box::new(|_| {}),
            )
            .with_test_endpoint(endpoint.clone()),
        );
        let provider = GoogleCalendarProvider::new(client).with_calendar_base(endpoint);
        poll_ready(provider.update_event_scoped_in_zone(&acct, &cal, &event, RecurrenceScope::Following, &ny)).unwrap();
        handle.join().unwrap();
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["GET", "POST", "PATCH"]);
        assert_eq!(reqs[1].2["recurrence"], json!(["RRULE:FREQ=WEEKLY"]));
        assert_eq!(reqs[2].2["recurrence"], json!(["RRULE:FREQ=WEEKLY;UNTIL=20261019"]));
    }
}
